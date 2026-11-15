use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wp_content_type_manager_v1, Constants, NewId, WaylandId, WpContentTypeManagerV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay, wl_surface::WlSurface, wp_content_type_v1::WpContentTypeV1,
    },
};

#[derive(Debug)]
pub struct WpContentTypeManagerV1Global;

impl WpContentTypeManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for WpContentTypeManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (WpContentTypeManagerV1::INTERFACE_NAME, WpContentTypeManagerV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, WpContentTypeManagerV1 { id: id.into() });
    }
}

#[derive(Debug)]
pub struct WpContentTypeManagerV1 {
    id: WpContentTypeManagerV1Id,
}

impl Object for WpContentTypeManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wp_content_type_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetSurfaceContentType { id, surface } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                if surface.rref(state).has_content_type_object() {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wp_content_type_manager_v1::Error::AlreadyConstructed as u32,
                        "wl_surface already has a wp_content_type_v1 object",
                    );
                    return Ok(());
                }
                let (content_type, _) =
                    client.insert_object(state, WpContentTypeV1::new(id, surface));
                surface.ref_mut(state).set_content_type_object(content_type);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{Client, RawEvent, Resolved},
        globals::Globals,
        io_uring::model::IoUringAction,
        object::{IdToObject, Object, RequestResult},
        protocol_generated::{
            wl_display, wp_content_type_v1, NewId, WaylandId, WlRegionId, WlSubsurfaceId,
            WlSurfaceId, WpContentTypeManagerV1Id, WpContentTypeV1Id,
        },
        runner::Dispatcher,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            wl_region::WlRegion,
            wl_subsurface::WlSubsurface,
            wl_surface::WlSurface,
            wp_content_type_v1::{ContentType, WpContentTypeV1},
        },
    };

    use super::*;

    fn request(
        object: WaylandId,
        opcode: u16,
        args: &[u32],
    ) -> crate::clients::RawRequest<'static> {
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
        K::Object: Object,
    {
        let wire: WaylandId = id.into();
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire);
        let mut object = client.grab_object(id, state);
        let result = object.on(client, state, request(wire, opcode, args), &mut client_dispatcher);
        client_dispatcher.drain_post_actions(client, state);
        result
    }

    fn display_error(dispatcher: &Dispatcher) -> Option<(u32, u32)> {
        let mut found = None;
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() < 16 {
                return;
            }
            let object = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            if object != 1 {
                return;
            }
            let target = u32::from_ne_bytes(buffer[8..12].try_into().unwrap());
            let code = u32::from_ne_bytes(buffer[12..16].try_into().unwrap());
            found = Some((target, code));
        });
        found
    }

    fn closed(dispatcher: &Dispatcher, client: &Client) -> bool {
        dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(|action| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client.client_id())
        })
    }

    /// Manager 3 and surface 4, both inserted. The surface is not yet a root.
    fn fixture(state: &mut State, client: &mut Client) -> (WpContentTypeManagerV1Id, WlSurfaceId) {
        let manager = WpContentTypeManagerV1Id::from(3);
        let surface = WlSurfaceId::from(4);
        client.insert_object(state, WpContentTypeManagerV1 { id: manager });
        client.insert_object(state, WlSurface::new(surface, client.client_id(), 6));
        (manager, surface)
    }

    fn committed(state: &State, client: &Client, surface: WlSurfaceId) -> ContentType {
        client
            .resolve(surface, state)
            .unwrap()
            .rref(state)
            .committed_content_type()
    }

    fn commit(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        surface: WlSurfaceId,
    ) {
        dispatch(client, state, dispatcher, surface, 6, &[]).unwrap();
    }

    fn get(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        manager: WpContentTypeManagerV1Id,
        id: u32,
        surface: WlSurfaceId,
    ) -> RequestResult {
        dispatch(client, state, dispatcher, manager, 1, &[id, u32::from(surface)])
    }

    fn set(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        content: WpContentTypeV1Id,
        value: u32,
    ) -> RequestResult {
        dispatch(client, state, dispatcher, content, 1, &[value])
    }

    #[test]
    fn the_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(WpContentTypeManagerV1::INTERFACE_NAME));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut global = WpContentTypeManagerV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(WpContentTypeManagerV1Id::from(6), &state));
        assert_eq!(WpContentTypeManagerV1Global.interface(), ("wp_content_type_manager_v1", 1));
    }

    #[test]
    fn a_second_object_on_the_same_surface_is_already_constructed() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(2);
        let (manager, surface) = fixture(&mut state, &mut client);
        get(&mut client, &mut state, &mut dispatcher, manager, 5, surface).unwrap();
        assert!(client.contains_object(WpContentTypeV1Id::from(5), &state));

        get(&mut client, &mut state, &mut dispatcher, manager, 6, surface).unwrap();
        assert!(!client.contains_object(WpContentTypeV1Id::from(6), &state));
        assert_eq!(
            display_error(&dispatcher),
            Some((
                u32::from(manager),
                wp_content_type_manager_v1::Error::AlreadyConstructed as u32
            ))
        );
        assert!(closed(&dispatcher, &client));
    }

    #[test]
    fn get_rejects_a_non_surface() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(3);
        let manager = WpContentTypeManagerV1Id::from(3);
        let region = WlRegionId::from(4);
        client.insert_object(&mut state, WpContentTypeManagerV1 { id: manager });
        client.insert_object(&mut state, WlRegion::new(region));

        let rejected =
            dispatch(&mut client, &mut state, &mut dispatcher, manager, 1, &[5, u32::from(region)]);
        assert!(rejected.is_err());
        assert!(!client.contains_object(WpContentTypeV1Id::from(5), &state));
        assert!(closed(&dispatcher, &client));
    }

    #[test]
    fn the_type_applies_on_commit_and_stays_until_changed() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(4);
        let (manager, surface) = fixture(&mut state, &mut client);
        get(&mut client, &mut state, &mut dispatcher, manager, 5, surface).unwrap();
        let content = WpContentTypeV1Id::from(5);

        set(
            &mut client,
            &mut state,
            &mut dispatcher,
            content,
            wp_content_type_v1::Type::Game as u32,
        )
        .unwrap();
        assert_eq!(committed(&state, &client, surface), ContentType::None);
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::Game);
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::Game);

        set(
            &mut client,
            &mut state,
            &mut dispatcher,
            content,
            wp_content_type_v1::Type::Video as u32,
        )
        .unwrap();
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::Video);
    }

    #[test]
    fn an_unknown_type_disconnects_and_keeps_the_pending_type() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(5);
        let (manager, surface) = fixture(&mut state, &mut client);
        get(&mut client, &mut state, &mut dispatcher, manager, 5, surface).unwrap();
        let content = WpContentTypeV1Id::from(5);
        set(
            &mut client,
            &mut state,
            &mut dispatcher,
            content,
            wp_content_type_v1::Type::Game as u32,
        )
        .unwrap();

        set(&mut client, &mut state, &mut dispatcher, content, 9).unwrap();
        assert_eq!(display_error(&dispatcher), Some((5, wl_display::Error::InvalidMethod as u32)));
        assert!(closed(&dispatcher, &client));
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::Game);
    }

    #[test]
    fn destroy_reverts_to_none_on_the_next_commit() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(6);
        let (manager, surface) = fixture(&mut state, &mut client);
        get(&mut client, &mut state, &mut dispatcher, manager, 5, surface).unwrap();
        let content = WpContentTypeV1Id::from(5);
        set(
            &mut client,
            &mut state,
            &mut dispatcher,
            content,
            wp_content_type_v1::Type::Game as u32,
        )
        .unwrap();
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::Game);

        dispatch(&mut client, &mut state, &mut dispatcher, content, 0, &[]).unwrap();
        assert!(!client.contains_object(content, &state));
        let surface_resolved = client.resolve(surface, &state).unwrap();
        assert!(!surface_resolved.rref(&state).has_content_type_object());
        assert_eq!(committed(&state, &client, surface), ContentType::Game);
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::None);

        get(&mut client, &mut state, &mut dispatcher, manager, 7, surface).unwrap();
        assert!(client.contains_object(WpContentTypeV1Id::from(7), &state));
        assert!(!closed(&dispatcher, &client));
    }

    #[test]
    fn a_synchronized_subsurface_applies_the_type_when_the_parent_commits() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let parent = WlSurfaceId::from(4);
        let child = WlSurfaceId::from(5);
        let content = WpContentTypeV1Id::from(6);
        let (parent_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(parent, client.client_id(), 6));
        state.register_root_surface(parent_resolved);
        let (child_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(child, client.client_id(), 6));
        let (subsurface, _) = client.insert_object(
            &mut state,
            WlSubsurface::new(WlSubsurfaceId::from(8), child_resolved, parent_resolved),
        );
        child_resolved
            .grab(&mut state)
            .assign_subsurface(subsurface, parent_resolved);
        parent_resolved
            .grab(&mut state)
            .add_pending_child(child_resolved);
        client.insert_object(&mut state, WpContentTypeV1::new(content, child_resolved));
        child_resolved
            .grab(&mut state)
            .set_content_type_object(client.resolve(content, &state).unwrap());

        set(
            &mut client,
            &mut state,
            &mut dispatcher,
            content,
            wp_content_type_v1::Type::Game as u32,
        )
        .unwrap();
        commit(&mut client, &mut state, &mut dispatcher, child);
        assert_eq!(committed(&state, &client, child), ContentType::None);
        commit(&mut client, &mut state, &mut dispatcher, parent);
        assert_eq!(committed(&state, &client, child), ContentType::Game);
    }

    #[test]
    fn destroying_the_surface_makes_the_object_inert() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(8);
        let (manager, surface) = fixture(&mut state, &mut client);
        get(&mut client, &mut state, &mut dispatcher, manager, 5, surface).unwrap();
        let surface_resolved = client.resolve(surface, &state).unwrap();
        {
            let mut surface_object = state
                .objects
                .grab_object::<WlSurface>(surface_resolved.object_id());
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            surface_object.delete_self(&mut client, &mut state, &mut client_dispatcher);
            client_dispatcher.drain_post_actions(&mut client, &mut state);
        }

        let content = WpContentTypeV1Id::from(5);
        set(
            &mut client,
            &mut state,
            &mut dispatcher,
            content,
            wp_content_type_v1::Type::Game as u32,
        )
        .unwrap();
        assert!(!closed(&dispatcher, &client));
        dispatch(&mut client, &mut state, &mut dispatcher, content, 0, &[]).unwrap();
        assert!(!client.contains_object(content, &state));
        assert!(!closed(&dispatcher, &client));
    }

    #[test]
    fn destroying_the_manager_keeps_the_object() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        let (manager, surface) = fixture(&mut state, &mut client);
        get(&mut client, &mut state, &mut dispatcher, manager, 5, surface).unwrap();
        dispatch(&mut client, &mut state, &mut dispatcher, manager, 0, &[]).unwrap();
        assert!(!client.contains_object(manager, &state));

        let content = WpContentTypeV1Id::from(5);
        set(
            &mut client,
            &mut state,
            &mut dispatcher,
            content,
            wp_content_type_v1::Type::Game as u32,
        )
        .unwrap();
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::Game);
    }

    #[test]
    fn client_disconnect_clears_the_surface_link() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(10);
        let surface = WlSurfaceId::from(4);
        let content = WpContentTypeV1Id::from(5);
        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(surface, client.client_id(), 6));
        client.insert_object(&mut state, WpContentTypeV1::new(content, surface_resolved));
        let content_resolved = client.resolve(content, &state).unwrap();
        surface_resolved
            .grab(&mut state)
            .set_content_type_object(content_resolved);
        surface_resolved
            .grab(&mut state)
            .set_pending_content_type(ContentType::Game);

        {
            let mut content_object = client.grab_object(content, &mut state);
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            content_object.on_client_disconnect(&mut client, &mut state, &mut client_dispatcher);
        }
        assert!(!surface_resolved.rref(&state).has_content_type_object());
        commit(&mut client, &mut state, &mut dispatcher, surface);
        assert_eq!(committed(&state, &client, surface), ContentType::None);
    }
}
