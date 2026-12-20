use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_display, zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1, Constants, NewId,
        WaylandId, XdgToplevelId, ZxdgDecorationManagerV1Id, ZxdgToplevelDecorationV1Id,
    },
    state::State,
    wayland_objects::{
        wl_display::WlDisplay, wl_surface::WlSurface, xdg_surface::xdg_toplevel::XdgToplevel,
        zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
    },
};

#[derive(Debug)]
pub struct ZxdgDecorationManagerV1Global;

impl ZxdgDecorationManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZxdgDecorationManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZxdgDecorationManagerV1::INTERFACE_NAME, ZxdgDecorationManagerV1::INTERFACE_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = ZxdgDecorationManagerV1Id::from(id);
        let version = version.min(ZxdgDecorationManagerV1::INTERFACE_VERSION);
        client.insert_object(state, ZxdgDecorationManagerV1 { id, version });
    }
}

#[derive(Debug)]
pub struct ZxdgDecorationManagerV1 {
    id: ZxdgDecorationManagerV1Id,
    version: u32,
}

impl WaylandObject for ZxdgDecorationManagerV1 {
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
        use zxdg_decoration_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            GetToplevelDecoration { id, toplevel } => {
                let id = ZxdgToplevelDecorationV1Id::from(id);
                let toplevel = client.resolve_or_disconnect(toplevel, state, dispatcher)?;
                let version = this.rref(state).version;
                let retain_previous_mode = version >= 2
                    && toplevel
                        .try_ref(state)
                        .is_some_and(|toplevel| toplevel.decoration_revert_on_commit());
                let wl_surface_object = {
                    let toplevel_ref = toplevel.rref(state);
                    if toplevel_ref.has_decoration_object() {
                        client.send_protocol_error(
                            dispatcher,
                            this.wayland_id().into(),
                            zxdg_toplevel_decoration_v1::Error::AlreadyConstructed as u32,
                            "xdg_toplevel already has a zxdg_toplevel_decoration_v1 object",
                        );
                        return Ok(());
                    }
                    let Some(xdg_surface_ref) = toplevel_ref.xdg_surface().try_ref(state) else {
                        client.protocol_violation_disconnect(
                            dispatcher,
                            this.wayland_id().into(),
                            wl_display::Error::InvalidObject as u32,
                            "get_toplevel_decoration requires a live xdg_surface",
                        );
                        return Ok(());
                    };
                    xdg_surface_ref.wl_surface()
                };
                if version < 2
                    && wl_surface_object
                        .try_ref(state)
                        .is_some_and(WlSurface::has_attached_or_committed_buffer)
                {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        zxdg_toplevel_decoration_v1::Error::UnconfiguredBuffer as u32,
                        "xdg_toplevel_decoration must not have a buffer at creation",
                    );
                    return Ok(());
                }

                let decoration = ZxdgToplevelDecorationV1::new(id, toplevel, version);
                let (decoration_resolved, _) = client.insert_object(state, decoration);
                assert!(toplevel
                    .ref_mut(state)
                    .set_decoration_object(decoration_resolved));
                if retain_previous_mode {
                    let mode = toplevel.rref(state).decoration_mode();
                    decoration_resolved
                        .rref(state)
                        .send_configure_mode(mode, dispatcher);
                } else {
                    ZxdgToplevelDecorationV1::initialize_negotiation(
                        decoration_resolved,
                        client,
                        state,
                        dispatcher,
                    );
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZxdgDecorationManagerV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{Client, ClientId, RawEvent},
            protocol_generated::{WlBufferId, WlSurfaceId, XdgSurfaceId, XdgWmBaseId},
            runner::Dispatcher,
            state::{ObjectId, State},
            test_support::{insert_test_shm_buffer, state_for_tests},
            wayland_objects::{wl_surface::Role, xdg_surface::XdgSurface},
        },
    };

    fn get_toplevel_decoration_request(
        manager_id: ZxdgDecorationManagerV1Id,
        decoration_id: ZxdgToplevelDecorationV1Id,
        toplevel_id: XdgToplevelId,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(manager_id.into(), 1, 2);
        event.id(decoration_id);
        event.id(toplevel_id);
        (&*event.into_bytes()).try_into().unwrap()
    }

    #[test]
    fn get_toplevel_decoration_rejects_surfaces_with_existing_buffer() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(8));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let manager_id = ZxdgDecorationManagerV1Id::from(1u32);
        let wl_surface_id = WlSurfaceId::from(2u32);
        let xdg_surface_id = XdgSurfaceId::from(3u32);
        let toplevel_id = XdgToplevelId::from(4u32);
        let decoration_id = ZxdgToplevelDecorationV1Id::from(5u32);

        client.insert_object(&mut state, ZxdgDecorationManagerV1 { id: manager_id, version: 1 });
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
                Resolved::new(client.client_id(), XdgWmBaseId::from(6), ObjectId::from(6usize)),
                Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                7,
            ),
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        {
            let mut surface = state.objects.grab_object::<WlSurface>(surface_object_id);
            surface.set_xdg_surface_impl(Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
            let buffer_object_id =
                insert_test_shm_buffer(&mut state, client.client_id(), WlBufferId::from(40), 2, 2);
            surface.test_map(buffer_object_id, 0, 0, 2, 2);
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

        let _ = client.dispatch_request_for_tests(
            manager_id,
            &mut state,
            get_toplevel_decoration_request(manager_id, decoration_id, toplevel_id),
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        assert!(!client.contains_object(decoration_id, &state));
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn get_toplevel_decoration_version_two_allows_existing_buffer() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(8));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let manager_id = ZxdgDecorationManagerV1Id::from(1u32);
        let wl_surface_id = WlSurfaceId::from(2u32);
        let xdg_surface_id = XdgSurfaceId::from(3u32);
        let toplevel_id = XdgToplevelId::from(4u32);
        let decoration_id = ZxdgToplevelDecorationV1Id::from(5u32);

        client.insert_object(&mut state, ZxdgDecorationManagerV1 { id: manager_id, version: 2 });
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
                Resolved::new(client.client_id(), XdgWmBaseId::from(6), ObjectId::from(6usize)),
                Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                7,
            ),
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        {
            let mut surface = state.objects.grab_object::<WlSurface>(surface_object_id);
            surface.set_xdg_surface_impl(Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
            let buffer_object_id =
                insert_test_shm_buffer(&mut state, client.client_id(), WlBufferId::from(40), 2, 2);
            surface.test_map(buffer_object_id, 0, 0, 2, 2);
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
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());

        let _ = client.dispatch_request_for_tests(
            manager_id,
            &mut state,
            get_toplevel_decoration_request(manager_id, decoration_id, toplevel_id),
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        assert!(client.contains_object(decoration_id, &state));
    }
}
