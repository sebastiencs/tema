use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{RequestResult, WaylandObject},
    protocol_generated::{wp_pointer_warp_v1, Constants, NewId, WaylandId, WpPointerWarpV1Id},
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

/// Advertised at version 1. Hidden from sandboxed clients (`security_context.rs`).
#[derive(Debug)]
pub struct WpPointerWarpV1Global;

impl WpPointerWarpV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for WpPointerWarpV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (WpPointerWarpV1::INTERFACE_NAME, WpPointerWarpV1::INTERFACE_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, WpPointerWarpV1 { id: WpPointerWarpV1Id::from(id) });
    }
}

#[derive(Debug)]
pub struct WpPointerWarpV1 {
    id: WpPointerWarpV1Id,
}

impl WaylandObject for WpPointerWarpV1 {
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
        use wp_pointer_warp_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            WarpPointer { surface, pointer, x, y, serial } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                let pointer = client.resolve_or_disconnect(pointer, state, dispatcher)?;
                let Some(seat) = crate::seats::seat_of_wl_pointer(state, pointer) else {
                    return Ok(());
                };
                let scale = dispatcher.wire_scale();
                let local =
                    (scale.to_logical_f64(f64::from(x)), scale.to_logical_f64(f64::from(y)));
                if let Err(refusal) = crate::input::pointer_warp::warp_pointer_for_client(
                    state, dispatcher, seat, surface, local, serial,
                ) {
                    log::debug!(
                        "pointer warp refused client={:?} surface={:?} local=({:.2}, {:.2}) serial={} reason={:?}",
                        client.client_id(),
                        surface,
                        local.0,
                        local.1,
                        serial,
                        refusal
                    );
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpPointerWarpV1);

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest},
        globals::{Global, Globals},
        input::SurfaceRect,
        object::RequestResult,
        protocol_generated::{Constants, NewId, WlPointerId, WlSurfaceId, WpPointerWarpV1Id},
        runner::Model,
        state::ObjectId,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{wl_pointer::WlPointer, wl_surface::WlSurface},
    };

    use super::{WpPointerWarpV1, WpPointerWarpV1Global};

    struct Fixture {
        state: crate::state::State,
        client: Client,
        dispatcher: crate::runner::Dispatcher,
        manager: crate::clients::Resolved<WpPointerWarpV1Id>,
        rect: SurfaceRect,
    }

    /// Client 1 with a mapped 100x80 root surface (`WlSurfaceId 5`) and a
    /// `wl_pointer` (id 7). The pointer is on the surface, with an enter serial 11
    /// sent to the client. The manager is `WpPointerWarpV1Id 6`.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (surface, _) = client
            .insert_object(&mut state, WlSurface::new(WlSurfaceId::from(5), client.client_id(), 6));
        surface
            .try_ref_mut(&mut state)
            .unwrap()
            .test_map(ObjectId::from(41usize), 0, 0, 100, 80);
        state.register_root_surface(surface);
        crate::test_support::mark_test_xwayland_shown(&mut state, surface);
        let (manager, _) =
            client.insert_object(&mut state, WpPointerWarpV1 { id: WpPointerWarpV1Id::from(6) });
        client.insert_object(&mut state, WlPointer::new(WlPointerId::from(7), 9));
        state.seats.seat0.pointer_pos = (10.0, 10.0);
        let focus = crate::input::pick::surface_focus_pick_at(
            &state,
            crate::seats::SeatId::SEAT0,
            (10.0, 10.0),
        )
        .expect("a surface is under the pointer");
        assert_eq!(focus.target.surface, surface);
        state.seats.seat0.pointer_focus = Some(focus);
        state
            .seats
            .seat0
            .record_pointer_enter(client.client_id(), 11);
        Fixture { state, client, dispatcher, manager, rect: focus.rect }
    }

    fn request(object_id: u32, request_id: u16, words: &[u32]) -> RawRequest<'static> {
        RawRequest {
            object_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        }
    }

    fn dispatch(
        fixture: &mut Fixture,
        _object: ObjectId,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = request(wire_id, request_id, words);
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.client.dispatch_request_for_tests(
            wire_id,
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    /// Wire `fixed`: 24.8 fixed point.
    fn fixed(v: i32) -> u32 {
        (v * 256) as u32
    }

    fn warp_request(fixture: &mut Fixture, x: u32, y: u32, serial: u32) -> RequestResult {
        let manager = fixture.manager.object_id();
        dispatch(fixture, manager, 6, 1, &[5, 7, x, y, serial])
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    #[test]
    fn the_warp_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(WpPointerWarpV1::INTERFACE_NAME));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let global = WpPointerWarpV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(WpPointerWarpV1Id::from(6), &state));
        assert_eq!(WpPointerWarpV1Global.interface(), ("wp_pointer_warp_v1", 1));
    }

    #[test]
    fn a_valid_request_moves_the_pointer() {
        let mut fixture = new_fixture();
        let rect = fixture.rect;
        assert!(warp_request(&mut fixture, fixed(30), fixed(40), 11).is_ok());
        assert_eq!(
            fixture.state.seats.seat0.pointer_pos,
            (rect.x as f64 + 30.0, rect.y as f64 + 40.0)
        );
        assert!(!closed(&fixture));
    }

    #[test]
    fn wire_scaled_coordinates_are_converted_to_logical() {
        let mut fixture = new_fixture();
        let rect = fixture.rect;
        fixture
            .client
            .set_wire_scale_for_tests(crate::wire_scale::WireScale::new(2));
        assert!(warp_request(&mut fixture, fixed(60), fixed(80), 11).is_ok());
        assert_eq!(
            fixture.state.seats.seat0.pointer_pos,
            (rect.x as f64 + 30.0, rect.y as f64 + 40.0)
        );
    }

    #[test]
    fn a_refused_request_is_silent() {
        let mut fixture = new_fixture();
        assert!(warp_request(&mut fixture, fixed(30), fixed(40), 12).is_ok());
        assert_eq!(fixture.state.seats.seat0.pointer_pos, (10.0, 10.0));
        assert!(!closed(&fixture));
        assert!(fixture
            .client
            .contains_object(WpPointerWarpV1Id::from(6), &fixture.state));
    }

    #[test]
    fn an_unknown_surface_or_pointer_disconnects() {
        let mut fixture = new_fixture();
        let manager = fixture.manager.object_id();
        assert!(dispatch(&mut fixture, manager, 6, 1, &[99, 7, fixed(1), fixed(1), 11]).is_err());
        assert!(closed(&fixture));
        assert_eq!(fixture.state.seats.seat0.pointer_pos, (10.0, 10.0));

        let mut fixture = new_fixture();
        let manager = fixture.manager.object_id();
        assert!(dispatch(&mut fixture, manager, 6, 1, &[5, 99, fixed(1), fixed(1), 11]).is_err());
        assert!(closed(&fixture));
        assert_eq!(fixture.state.seats.seat0.pointer_pos, (10.0, 10.0));
    }

    #[test]
    fn destroy_removes_the_manager() {
        let mut fixture = new_fixture();
        let manager = fixture.manager.object_id();
        assert!(dispatch(&mut fixture, manager, 6, 0, &[]).is_ok());
        assert!(!fixture
            .client
            .contains_object(WpPointerWarpV1Id::from(6), &fixture.state));
        assert!(!closed(&fixture));
    }
}
