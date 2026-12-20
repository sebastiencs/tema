use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, PostAction, RequestResult, WaylandObject},
    protocol_generated::{
        zxdg_toplevel_decoration_v1, Constants, WaylandId, XdgSurfaceId, XdgToplevelId,
        ZxdgToplevelDecorationV1Id,
    },
    state::State,
    wayland_objects::{
        wl_display::WlDisplay,
        xdg_surface::{
            xdg_toplevel::{ToplevelDecorationMode, XdgToplevel},
            XdgSurface,
        },
    },
};

#[derive(Debug)]
pub struct ZxdgToplevelDecorationV1 {
    id: ZxdgToplevelDecorationV1Id,
    toplevel: Resolved<XdgToplevelId>,
    requested_mode: Option<ToplevelDecorationMode>,
    version: u32,
}

impl ZxdgToplevelDecorationV1 {
    pub fn new(
        id: ZxdgToplevelDecorationV1Id,
        toplevel: Resolved<XdgToplevelId>,
        version: u32,
    ) -> Self {
        Self { id, toplevel, requested_mode: None, version }
    }

    pub fn requested_mode(&self) -> Option<ToplevelDecorationMode> {
        self.requested_mode
    }

    pub(crate) fn send_configure_mode(
        &self,
        mode: ToplevelDecorationMode,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            zxdg_toplevel_decoration_v1::Event::Configure { mode: encode_mode(mode) as u32 },
            dispatcher,
        );
    }

    fn update_effective_mode(
        this: Resolved<ZxdgToplevelDecorationV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        force_xdg_configure: bool,
        send_xdg_configure: bool,
    ) {
        let toplevel_id = this.rref(state).toplevel;
        let effective_mode = state.xdg_decoration_mode_for_surface(true);
        let Some(xdg_surface) = toplevel_id.try_ref_mut(state).map(|toplevel| {
            toplevel.schedule_decoration_mode(effective_mode);
            toplevel.xdg_surface()
        }) else {
            return;
        };
        if !send_xdg_configure {
            return;
        }
        let (configure_bounds, initial_commit_complete) = {
            let xdg_surface_ref = xdg_surface.rref(state);
            (
                XdgToplevel::configure_bounds_for_xdg_surface(client, state, xdg_surface_ref),
                xdg_surface_ref.initial_commit_complete(),
            )
        };
        if !initial_commit_complete {
            return;
        }
        let should_configure = {
            let toplevel = toplevel_id.rref(state);
            force_xdg_configure
                || toplevel.decoration_mode_for_configure() != toplevel.decoration_mode()
        };
        if !should_configure {
            return;
        }
        XdgToplevel::schedule_configure(
            toplevel_id,
            state,
            configure_bounds,
            xdg_surface,
            dispatcher,
        );
    }

    pub fn initialize_negotiation(
        this: Resolved<ZxdgToplevelDecorationV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        Self::update_effective_mode(this, client, state, dispatcher, true, true);
    }

    fn revert_to_unnegotiated_mode(
        this: Resolved<ZxdgToplevelDecorationV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let toplevel_id = this.rref(state).toplevel;
        let target_mode = state.xdg_decoration_mode_for_surface(false);
        let Some((changed, xdg_surface)) = toplevel_id.try_ref_mut(state).map(|toplevel| {
            let changed = toplevel.schedule_decoration_mode(target_mode);
            (changed, toplevel.xdg_surface())
        }) else {
            return;
        };
        if !changed {
            return;
        }
        let (configure_bounds, initial_commit_complete) = {
            let xdg_surface_ref = xdg_surface.rref(state);
            (
                XdgToplevel::configure_bounds_for_xdg_surface(client, state, xdg_surface_ref),
                xdg_surface_ref.initial_commit_complete(),
            )
        };
        if !initial_commit_complete {
            return;
        }
        XdgToplevel::schedule_configure(
            toplevel_id,
            state,
            configure_bounds,
            xdg_surface,
            dispatcher,
        );
    }
}

pub(crate) fn queue_deferred_decoration_revert(
    xdg_surface: Option<Resolved<XdgSurfaceId>>,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
) {
    let Some(xdg_surface) = xdg_surface else {
        return;
    };
    let Some(toplevel_id) = xdg_surface
        .try_ref(state)
        .and_then(|xdg| xdg.toplevel_role())
    else {
        return;
    };
    let pending = toplevel_id.try_ref(state).is_some_and(|toplevel| {
        toplevel.decoration_revert_on_commit() && !toplevel.has_decoration_object()
    });
    if !pending {
        return;
    }
    if let Some(mut toplevel) = toplevel_id.try_ref_mut(state) {
        toplevel.clear_decoration_revert_on_commit();
    }
    dispatcher.dispatch_post_action(RevertUnnegotiatedDecoration { toplevel: toplevel_id });
}

struct RevertUnnegotiatedDecoration {
    toplevel: Resolved<XdgToplevelId>,
}

impl PostAction for RevertUnnegotiatedDecoration {
    fn execute(
        self: Box<Self>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        {
            let Some(toplevel) = self.toplevel.try_ref(state) else {
                return;
            };
            if toplevel.has_decoration_object() {
                return;
            }
        }
        let target_mode = state.xdg_decoration_mode_for_surface(false);
        let Some((changed, xdg_surface)) = self.toplevel.try_ref_mut(state).map(|toplevel| {
            if toplevel.has_decoration_object() {
                return (false, toplevel.xdg_surface());
            }
            let changed = toplevel.schedule_decoration_mode(target_mode);
            (changed, toplevel.xdg_surface())
        }) else {
            return;
        };
        if !changed {
            return;
        }
        let (configure_bounds, initial_commit_complete) = {
            let xdg_surface_ref = xdg_surface.rref(state);
            (
                XdgToplevel::configure_bounds_for_xdg_surface(client, state, xdg_surface_ref),
                xdg_surface_ref.initial_commit_complete(),
            )
        };
        if !initial_commit_complete {
            return;
        }
        XdgToplevel::schedule_configure(
            self.toplevel,
            state,
            configure_bounds,
            xdg_surface,
            dispatcher,
        );
    }
}

fn decode_mode(raw_mode: u32) -> Option<ToplevelDecorationMode> {
    match raw_mode {
        value if value == zxdg_toplevel_decoration_v1::Mode::ClientSide as u32 => {
            Some(ToplevelDecorationMode::ClientSide)
        }
        value if value == zxdg_toplevel_decoration_v1::Mode::ServerSide as u32 => {
            Some(ToplevelDecorationMode::ServerSide)
        }
        _ => None,
    }
}

fn encode_mode(mode: ToplevelDecorationMode) -> zxdg_toplevel_decoration_v1::Mode {
    match mode {
        ToplevelDecorationMode::ClientSide => zxdg_toplevel_decoration_v1::Mode::ClientSide,
        ToplevelDecorationMode::ServerSide => zxdg_toplevel_decoration_v1::Mode::ServerSide,
    }
}

impl WaylandObject for ZxdgToplevelDecorationV1 {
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
        use zxdg_toplevel_decoration_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                let (version, toplevel_id) = {
                    let decoration = this.rref(state);
                    (decoration.version, decoration.toplevel)
                };
                if let Some(toplevel) = toplevel_id.try_ref_mut(state) {
                    toplevel.clear_decoration_object(this);
                    if version >= 2 {
                        toplevel.mark_decoration_revert_on_commit();
                    }
                }
                if version < 2 {
                    Self::revert_to_unnegotiated_mode(this, client, state, dispatcher);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetMode { mode } => {
                let Some(mode) = decode_mode(mode) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        zxdg_toplevel_decoration_v1::Error::InvalidMode as u32,
                        "invalid zxdg_toplevel_decoration_v1 mode",
                    );
                    return Ok(());
                };
                this.ref_mut(state).requested_mode = Some(mode);
                Self::update_effective_mode(this, client, state, dispatcher, true, true);
            }
            UnsetMode => {
                this.ref_mut(state).requested_mode = None;
                Self::update_effective_mode(this, client, state, dispatcher, true, true);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let toplevel_id = this.rref(state).toplevel;
        if let Some(toplevel) = toplevel_id.try_ref_mut(state) {
            toplevel.clear_decoration_object(this);
        }
    }
}

crate::object::impl_object_for_wayland!(ZxdgToplevelDecorationV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{Client, ClientId, RawEvent},
            protocol_generated::{WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            runner::Dispatcher,
            state::{ObjectId, State},
            test_support::state_for_tests,
            wayland_objects::wl_surface::{Role, WlSurface},
        },
    };

    fn set_mode_request(
        decoration_id: ZxdgToplevelDecorationV1Id,
        mode: zxdg_toplevel_decoration_v1::Mode,
    ) -> RawRequest<'static> {
        let mut event = RawEvent::new(decoration_id.into(), 1, 1);
        event.uint(mode as u32);
        (&*event.into_bytes()).try_into().unwrap()
    }

    #[test]
    fn set_mode_after_initial_configure_queues_xdg_configure_when_policy_is_unchanged() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(90));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let wl_surface_id = WlSurfaceId::from(10u32);
        let xdg_surface_id = XdgSurfaceId::from(11u32);
        let toplevel_id = XdgToplevelId::from(12u32);
        let decoration_id = ZxdgToplevelDecorationV1Id::from(13u32);

        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        {
            let mut surface = state.objects.grab_object::<WlSurface>(surface_object_id);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
        }
        let (xdg_surface_resolved, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                xdg_surface_id,
                crate::clients::Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1usize),
                ),
                crate::clients::Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                7,
            ),
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        state
            .objects
            .get_mut(surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(crate::clients::Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
        {
            let xdg_surface = state
                .objects
                .get_mut(xdg_surface_object_id)
                .downcast_mut::<XdgSurface>()
                .unwrap();
            xdg_surface.test_set_initial_commit_complete(true);
        }
        let window = state.allocate_window_id();
        let (toplevel_resolved, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                toplevel_id,
                Resolved::new(client.client_id(), xdg_surface_id, xdg_surface_object_id),
                7,
                window,
            ),
        );
        let toplevel_object_id = toplevel_resolved.object_id();
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());
        let (decoration_resolved, _) = client.insert_object(
            &mut state,
            ZxdgToplevelDecorationV1::new(decoration_id, toplevel_resolved, 1),
        );
        let decoration_object_id = decoration_resolved.object_id();
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            assert!(toplevel.set_decoration_object(Resolved::new(
                client.client_id(),
                decoration_id,
                decoration_object_id,
            )));
        }

        let _ = client.dispatch_request_for_tests(
            decoration_id,
            &mut state,
            set_mode_request(decoration_id, zxdg_toplevel_decoration_v1::Mode::ClientSide),
            &mut client_dispatcher,
        );

        {
            let xdg_surface = state
                .objects
                .try_ref_object::<XdgSurface>(xdg_surface_object_id)
                .unwrap();
            assert_eq!(xdg_surface.test_pending_configure_count(), 1);
            assert_eq!(
                xdg_surface.test_latest_pending_decoration_mode(),
                Some(ToplevelDecorationMode::ServerSide)
            );
        }
        {
            let toplevel = state
                .objects
                .try_ref_object::<XdgToplevel>(toplevel_object_id)
                .unwrap();
            assert_eq!(
                toplevel.decoration_mode_for_configure(),
                ToplevelDecorationMode::ServerSide
            );
        }
        {
            let decoration = state
                .objects
                .try_ref_object::<ZxdgToplevelDecorationV1>(decoration_object_id)
                .unwrap();
            assert_eq!(decoration.requested_mode(), Some(ToplevelDecorationMode::ClientSide));
        }
    }

    #[test]
    fn unset_mode_after_initial_configure_queues_xdg_configure_when_policy_is_unchanged() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(91));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let wl_surface_id = WlSurfaceId::from(20u32);
        let xdg_surface_id = XdgSurfaceId::from(21u32);
        let toplevel_id = XdgToplevelId::from(22u32);
        let decoration_id = ZxdgToplevelDecorationV1Id::from(23u32);

        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        {
            let mut surface = state.objects.grab_object::<WlSurface>(surface_object_id);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
        }
        let (xdg_surface_resolved, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                xdg_surface_id,
                crate::clients::Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1usize),
                ),
                crate::clients::Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                7,
            ),
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        state
            .objects
            .get_mut(surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(crate::clients::Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
        {
            let xdg_surface = state
                .objects
                .get_mut(xdg_surface_object_id)
                .downcast_mut::<XdgSurface>()
                .unwrap();
            xdg_surface.test_set_initial_commit_complete(true);
        }
        let window = state.allocate_window_id();
        let (toplevel_resolved, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                toplevel_id,
                Resolved::new(client.client_id(), xdg_surface_id, xdg_surface_object_id),
                7,
                window,
            ),
        );
        let toplevel_object_id = toplevel_resolved.object_id();
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());
        let (decoration_resolved, _) = client.insert_object(
            &mut state,
            ZxdgToplevelDecorationV1::new(decoration_id, toplevel_resolved, 1),
        );
        let decoration_object_id = decoration_resolved.object_id();
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            assert!(toplevel.set_decoration_object(Resolved::new(
                client.client_id(),
                decoration_id,
                decoration_object_id,
            )));
        }

        let _ = client.dispatch_request_for_tests(
            decoration_id,
            &mut state,
            (&*RawEvent::new(decoration_id.into(), 2, 0).into_bytes())
                .try_into()
                .unwrap(),
            &mut client_dispatcher,
        );

        let xdg_surface = state
            .objects
            .try_ref_object::<XdgSurface>(xdg_surface_object_id)
            .unwrap();
        assert_eq!(xdg_surface.test_pending_configure_count(), 1);
    }
}
