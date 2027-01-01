//! `wp_content_type_v1`: the double-buffered content type of one surface.
//! See `CONTENT_TYPE_PLAN.md`.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_display, wp_content_type_v1, WaylandId, WlSurfaceId, WpContentTypeV1Id,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

/// Double-buffered `wp_content_type_v1` type of a surface. `None` is the protocol default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ContentType {
    #[default]
    None,
    Photo,
    Video,
    Game,
}

impl ContentType {
    /// `None` for a value the protocol does not define.
    pub(crate) fn from_wire(value: u32) -> Option<Self> {
        use wp_content_type_v1::Type;
        match value {
            v if v == Type::None as u32 => Some(Self::None),
            v if v == Type::Photo as u32 => Some(Self::Photo),
            v if v == Type::Video as u32 => Some(Self::Video),
            v if v == Type::Game as u32 => Some(Self::Game),
            _ => None,
        }
    }

    /// `DRM_MODE_CONTENT_TYPE_*` for the connector `content type` property.
    /// `None` is 0 "No Data", the kernel default (Hyprland sends 1 "Graphics").
    pub(crate) fn drm_value(self) -> u64 {
        match self {
            Self::None => 0,
            Self::Photo => 2,
            Self::Video => 3,
            Self::Game => 4,
        }
    }

    /// Lowercase protocol name, used by IPC.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Photo => "photo",
            Self::Video => "video",
            Self::Game => "game",
        }
    }
}

/// One `wp_content_type_v1`. Inert once its surface is destroyed.
#[derive(Debug)]
pub struct WpContentTypeV1 {
    id: WpContentTypeV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl WpContentTypeV1 {
    pub(crate) fn new(id: WpContentTypeV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl WaylandObject for WpContentTypeV1 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wp_content_type_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetContentType { content_type } => {
                let Some(content_type) = ContentType::from_wire(content_type) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::InvalidMethod as u32,
                        format!("unknown wp_content_type_v1 content type {content_type}"),
                    );
                    return Ok(());
                };
                // The surface may already be gone. The protocol makes this object inert then.
                let surface_id = this.rref(state).surface;
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    return Ok(());
                };
                surface.set_pending_content_type(content_type);
            }
            Destroy => {
                let surface_id = this.rref(state).surface;
                if let Some(surface) = surface_id.try_ref_mut(state) {
                    surface.clear_content_type_object(this);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        id: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let Some(surface) = id.try_ref(state).map(|obj| obj.surface) else {
            return;
        };
        if let Some(surface) = surface.try_ref_mut(state) {
            surface.clear_content_type_object(id);
        }
    }
}

crate::object::impl_object_for_wayland!(WpContentTypeV1);

/// A surface's committed content type changed. Outputs showing it as their
/// fullscreen root redraw in full, so the next frame commits the connector
/// content type and the VRR state even when the commit had no damage.
pub(crate) fn content_type_applied(
    state: &mut State,
    dispatcher: &mut crate::runner::Dispatcher,
    surface: Resolved<WlSurfaceId>,
) {
    if state.window_for_root(surface).is_some() {
        crate::ipc::mark_dirty_topics(
            state,
            dispatcher,
            crate::ipc::TopicMask::FOCUSED_WINDOW | crate::ipc::TopicMask::WINDOWS,
        );
    }
    let outputs: Vec<_> = state
        .outputs
        .iter()
        .map(|(output_id, _)| output_id)
        .filter(|output_id| state.output_fullscreen_root(*output_id) == Some(surface))
        .collect();
    for output_id in outputs {
        state.force_output_redraw(output_id);
        crate::drm::request_output(state, output_id, dispatcher);
    }
}

#[cfg(test)]
mod tests {
    use super::ContentType;

    #[test]
    fn from_wire_knows_the_four_protocol_values() {
        assert_eq!(ContentType::from_wire(0), Some(ContentType::None));
        assert_eq!(ContentType::from_wire(1), Some(ContentType::Photo));
        assert_eq!(ContentType::from_wire(2), Some(ContentType::Video));
        assert_eq!(ContentType::from_wire(3), Some(ContentType::Game));
        assert_eq!(ContentType::from_wire(4), None);
        assert_eq!(ContentType::from_wire(u32::MAX), None);
        assert_eq!(ContentType::None.name(), "none");
        assert_eq!(ContentType::Photo.name(), "photo");
        assert_eq!(ContentType::Video.name(), "video");
        assert_eq!(ContentType::Game.name(), "game");
    }

    use {
        super::{content_type_applied, WpContentTypeV1},
        crate::{
            clients::{Client, RawEvent, RawRequest, Resolved},
            object::{IdToObject, RequestResult},
            protocol_generated::{WaylandId, WlSurfaceId, WpContentTypeV1Id},
            runner::Dispatcher,
            state::{BackendOutputRef, DrmId, OutputId, State},
            test_support::{
                make_fullscreen_root, state_for_tests, test_client_and_dispatcher, test_output,
            },
            wayland_objects::wl_surface::WlSurface,
        },
    };

    fn output_frame_requested(dispatcher: &Dispatcher, output: OutputId) -> bool {
        dispatcher.test_has_queued_action_for(
            crate::scheduler::output_scheduler::output_scheduler_id(output),
            |action: &crate::scheduler::output_scheduler::OutputSchedulerAction| {
                matches!(
                    action,
                    crate::scheduler::output_scheduler::OutputSchedulerAction::RequestFrame { .. }
                )
            },
        )
    }

    fn insert_output(state: &mut State) -> OutputId {
        state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            100,
            100,
            "DP-1",
        ))
    }

    fn insert_root(state: &mut State, client: &mut Client, raw: u32) -> Resolved<WlSurfaceId> {
        client
            .insert_object(state, WlSurface::new(WlSurfaceId::from(raw), client.client_id(), 6))
            .0
    }

    fn set_committed(state: &mut State, surface: Resolved<WlSurfaceId>, content_type: ContentType) {
        surface
            .ref_mut(state)
            .test_set_committed_content_type(content_type);
    }

    fn request(object: WaylandId, opcode: u16, args: &[u32]) -> RawRequest<'static> {
        let mut event = RawEvent::new(object, opcode, args.len());
        for arg in args {
            event.uint(*arg);
        }
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn dispatch<K>(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        id: K,
        opcode: u16,
        args: &[u32],
    ) -> RequestResult
    where
        K: IdToObject + Copy + Into<WaylandId>,
    {
        let wire: WaylandId = id.into();
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire);
        let result = client.dispatch_request_for_tests(
            id,
            state,
            request(wire, opcode, args),
            &mut client_dispatcher,
        );
        result
    }

    #[test]
    fn drm_values_follow_the_kernel_enum() {
        assert_eq!(ContentType::None.drm_value(), 0);
        assert_eq!(ContentType::Photo.drm_value(), 2);
        assert_eq!(ContentType::Video.drm_value(), 3);
        assert_eq!(ContentType::Game.drm_value(), 4);
    }

    #[test]
    fn the_fullscreen_root_gives_the_output_its_content_type() {
        let mut state = state_for_tests();
        let (mut client, _) = test_client_and_dispatcher(1);
        let output = insert_output(&mut state);
        let root = insert_root(&mut state, &mut client, 41);
        set_committed(&mut state, root, ContentType::Game);
        assert_eq!(state.output_fullscreen_content_type(output), ContentType::None);

        make_fullscreen_root(&mut state, root);
        assert_eq!(state.output_fullscreen_root(output), Some(root));
        assert_eq!(state.output_fullscreen_content_type(output), ContentType::Game);
    }

    #[test]
    fn a_session_lock_hides_the_content_type() {
        let mut state = state_for_tests();
        let (mut client, _) = test_client_and_dispatcher(1);
        let output = insert_output(&mut state);
        let root = insert_root(&mut state, &mut client, 41);
        set_committed(&mut state, root, ContentType::Game);
        make_fullscreen_root(&mut state, root);
        state
            .session_lock
            .set_phase_for_tests(crate::session_lock::SessionLockPhase::Locked);
        assert_eq!(state.output_fullscreen_content_type(output), ContentType::None);
    }

    #[test]
    fn a_change_on_the_fullscreen_root_requests_its_output() {
        let mut state = state_for_tests();
        let (mut client, _) = test_client_and_dispatcher(1);
        let output = insert_output(&mut state);
        let fullscreen = insert_root(&mut state, &mut client, 41);
        make_fullscreen_root(&mut state, fullscreen);
        let other = insert_root(&mut state, &mut client, 42);
        state.register_root_surface(other);

        let mut dispatcher = Dispatcher::default();
        content_type_applied(&mut state, &mut dispatcher, other);
        assert!(!output_frame_requested(&dispatcher, output));

        let mut dispatcher = Dispatcher::default();
        content_type_applied(&mut state, &mut dispatcher, fullscreen);
        assert!(output_frame_requested(&dispatcher, output));
    }

    #[test]
    fn a_commit_that_changes_the_type_requests_the_output() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let output = insert_output(&mut state);
        let surface = insert_root(&mut state, &mut client, 4);
        make_fullscreen_root(&mut state, surface);
        let content = WpContentTypeV1Id::from(5);
        client.insert_object(&mut state, WpContentTypeV1::new(content, surface));
        let content_resolved = client.resolve(content, &state).unwrap();
        surface
            .ref_mut(&mut state)
            .set_content_type_object(content_resolved);

        // Wire value 2 is `video`.
        dispatch(&mut client, &mut state, &mut dispatcher, content, 1, &[2]).unwrap();
        dispatch(&mut client, &mut state, &mut dispatcher, WlSurfaceId::from(4), 6, &[]).unwrap();
        assert_eq!(surface.rref(&state).committed_content_type(), ContentType::Video);
        assert!(output_frame_requested(&dispatcher, output));

        let mut dispatcher = Dispatcher::default();
        dispatch(&mut client, &mut state, &mut dispatcher, WlSurfaceId::from(4), 6, &[]).unwrap();
        assert!(!output_frame_requested(&dispatcher, output));
    }

    #[test]
    fn vrr_auto_follows_the_fullscreen_content_type() {
        use crate::config::VrrMode;
        let mut state = state_for_tests();
        let (mut client, _) = test_client_and_dispatcher(1);
        let output = insert_output(&mut state);
        state.config.general.vrr = VrrMode::Auto;
        assert!(!state.output_vrr_allowed(output));

        let root = insert_root(&mut state, &mut client, 41);
        make_fullscreen_root(&mut state, root);
        for (content_type, allowed) in [
            (ContentType::None, false),
            (ContentType::Photo, false),
            (ContentType::Video, true),
            (ContentType::Game, true),
        ] {
            set_committed(&mut state, root, content_type);
            assert_eq!(state.output_vrr_allowed(output), allowed, "{content_type:?}");
        }
        state
            .session_lock
            .set_phase_for_tests(crate::session_lock::SessionLockPhase::Locked);
        assert!(!state.output_vrr_allowed(output));
    }

    #[test]
    fn vrr_on_and_off_ignore_the_content_type() {
        use crate::config::{RuntimeConfig, VrrMode};
        let mut state = state_for_tests();
        let (mut client, _) = test_client_and_dispatcher(1);
        let output = insert_output(&mut state);
        let root = insert_root(&mut state, &mut client, 41);
        make_fullscreen_root(&mut state, root);
        set_committed(&mut state, root, ContentType::Game);

        state.config.general.vrr = VrrMode::On;
        assert!(state.output_vrr_allowed(output));
        state.config.general.vrr = VrrMode::Off;
        assert!(!state.output_vrr_allowed(output));

        state.config =
            RuntimeConfig::parse_for_test("output \"DP-1\" { vrr \"off\"; }\n", &state.xkb)
                .unwrap();
        assert!(!state.output_vrr_allowed(output));
    }

    #[test]
    fn a_change_on_a_window_root_marks_ipc_dirty_topics() {
        let mut state = state_for_tests();
        let (mut client, _) = test_client_and_dispatcher(1);
        insert_output(&mut state);
        let root = insert_root(&mut state, &mut client, 41);
        state.register_root_surface(root);
        crate::test_support::insert_window(&mut state, root);
        assert!(state.window_for_root(root).is_some());
        let bare = insert_root(&mut state, &mut client, 42);

        state.ipc_enabled = true;
        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();
        let mut dispatcher = Dispatcher::default();
        content_type_applied(&mut state, &mut dispatcher, bare);
        assert!(state.ipc_dirty_topics.is_empty());
        content_type_applied(&mut state, &mut dispatcher, root);
        assert_eq!(
            state.ipc_dirty_topics,
            crate::ipc::TopicMask::FOCUSED_WINDOW | crate::ipc::TopicMask::WINDOWS
        );
    }
}
