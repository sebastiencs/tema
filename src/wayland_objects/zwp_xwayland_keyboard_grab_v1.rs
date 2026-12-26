use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_xwayland_keyboard_grab_v1, WaylandId, WlSurfaceId, ZwpXwaylandKeyboardGrabV1Id,
    },
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwpXwaylandKeyboardGrabV1 {
    id: ZwpXwaylandKeyboardGrabV1Id,
    surface: Option<Resolved<WlSurfaceId>>,
    user_enabled: bool,
    seat: SeatId,
}

impl ZwpXwaylandKeyboardGrabV1 {
    pub(crate) fn new(
        id: ZwpXwaylandKeyboardGrabV1Id,
        surface: Option<Resolved<WlSurfaceId>>,
        user_enabled: bool,
        seat: SeatId,
    ) -> Self {
        Self { id, surface, user_enabled, seat }
    }

    pub(crate) fn seat(&self) -> SeatId {
        self.seat
    }

    #[cfg(test)]
    pub(crate) fn surface(&self) -> Option<Resolved<WlSurfaceId>> {
        self.surface
    }

    pub(crate) fn user_enabled(&self) -> bool {
        self.user_enabled
    }

    pub(crate) fn set_user_enabled(&mut self, enabled: bool) {
        self.user_enabled = enabled;
    }

    fn detach(this: Resolved<ZwpXwaylandKeyboardGrabV1Id>, state: &mut State) {
        let Some(surface) = this.ref_mut(state).surface.take() else {
            return;
        };
        if let Some(surface) = surface.try_ref_mut(state) {
            surface.clear_xwayland_keyboard_grab(this);
        }
    }
}

/// The surface is going away (or a newer grab replaced this one): drop the
/// association while keeping the client-owned object inert until destroyed.
pub(crate) fn detach_destroyed_surface(
    grab: Option<Resolved<ZwpXwaylandKeyboardGrabV1Id>>,
    state: &mut State,
) {
    if let Some(grab) = grab.and_then(|g| g.try_ref_mut(state)) {
        grab.surface = None;
    }
}

/// Grab attached to the current keyboard-focus surface, enabled or not.
/// The focus must be the root of a live window.
pub(crate) fn focused_grab(
    state: &State,
    seat: SeatId,
) -> Option<Resolved<ZwpXwaylandKeyboardGrabV1Id>> {
    let focus = state.seats.get(seat)?.keyboard_focus?;
    state.window_for_root(focus.surface)?;
    let grab = focus.surface.try_ref(state)?.xwayland_keyboard_grab(seat)?;
    grab.try_ref(state)
        .is_some_and(|object| object.seat() == seat)
        .then_some(grab)
}

/// True when compositor bindings must be skipped for the focused surface of `seat`.
pub(crate) fn keyboard_grabbed(state: &State, seat: SeatId) -> bool {
    focused_grab(state, seat)
        .and_then(|grab| grab.try_ref(state))
        .is_some_and(|grab| grab.user_enabled())
}

/// `toggle-shortcuts-inhibit`: flip the focused surface's XWayland keyboard grab of `seat`.
pub(crate) fn toggle_focused(state: &mut State, seat: SeatId) -> bool {
    let Some(resolved) = focused_grab(state, seat) else {
        return false;
    };
    let Some(grab) = resolved.try_ref_mut(state) else {
        return false;
    };
    let active = !grab.user_enabled();
    grab.set_user_enabled(active);
    if let Some(focus) = state.seats[seat].keyboard_focus {
        if let Some(surface) = focus.surface.try_ref_mut(state) {
            surface.set_shortcuts_inhibit_denied(seat, !active);
        }
    }
    log::info!("xwayland keyboard grab {:?} active={}", resolved, active);
    true
}

impl WaylandObject for ZwpXwaylandKeyboardGrabV1 {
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
        match client.parse::<Self>(req, dispatcher)? {
            zwp_xwayland_keyboard_grab_v1::Request::Destroy => {
                Self::detach(this, state);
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
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        Self::detach(this, state);
    }
}

crate::object::impl_object_for_wayland!(ZwpXwaylandKeyboardGrabV1);

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest, Resolved},
        config::{CompositorAction, RuntimeConfig},
        input::SurfaceFocus,
        object::RequestResult,
        protocol_generated::{
            WaylandId, WlSeatId, WlSurfaceId, ZwpXwaylandKeyboardGrabManagerV1Id,
            ZwpXwaylandKeyboardGrabV1Id,
        },
        runner::Dispatcher,
        seat::handle_keyboard_key,
        seats::SeatId,
        state::State,
        test_support::{insert_window, state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            wl_seat::WlSeat, wl_surface::WlSurface,
            zwp_xwayland_keyboard_grab_manager_v1::ZwpXwaylandKeyboardGrabManagerV1,
        },
    };

    use super::*;

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        surface: Resolved<WlSurfaceId>,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (surface, _) = client
            .insert_object(&mut state, WlSurface::new(WlSurfaceId::from(5), client.client_id(), 6));
        insert_window(&mut state, surface);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(surface));
        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(3)));
        client.insert_object(
            &mut state,
            ZwpXwaylandKeyboardGrabManagerV1::new_for_tests(
                ZwpXwaylandKeyboardGrabManagerV1Id::from(6),
            ),
        );
        Fixture { state, client, dispatcher, surface }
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
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let req = request(wire_id, request_id, words);
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.client.dispatch_request_for_tests(
            WaylandId::from(wire_id),
            &mut fixture.state,
            req,
            &mut client_dispatcher,
        )
    }

    fn grab_keyboard(fixture: &mut Fixture, id: u32, surface: u32, seat: u32) -> RequestResult {
        dispatch(fixture, 6, 1, &[id, surface, seat])
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    #[test]
    fn xwayland_grab_inhibits_compositor_shortcuts_only_when_focused() {
        let mut fixture = new_fixture();
        fixture.state.config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Return" { quit; }
            }
            "#,
            &fixture.state.xkb,
        )
        .unwrap();

        grab_keyboard(&mut fixture, 7, 5, 3).unwrap();
        assert!(keyboard_grabbed(&fixture.state, SeatId::SEAT0));

        // Super+Return is forwarded instead of triggering quit while grabbed surface is focused.
        handle_keyboard_key(&mut fixture.state, &mut fixture.dispatcher, SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut fixture.state, &mut fixture.dispatcher, SeatId::SEAT0, 28, 1, 20);
        handle_keyboard_key(&mut fixture.state, &mut fixture.dispatcher, SeatId::SEAT0, 28, 0, 30);
        handle_keyboard_key(&mut fixture.state, &mut fixture.dispatcher, SeatId::SEAT0, 125, 0, 40);
        assert!(!fixture.dispatcher.shutdown_requested());

        // Focus another window: grab on the unfocused surface no longer inhibits bindings.
        let (other_surface, _) = fixture.client.insert_object(
            &mut fixture.state,
            WlSurface::new(WlSurfaceId::from(12), fixture.client.client_id(), 6),
        );
        insert_window(&mut fixture.state, other_surface);
        fixture.state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(other_surface));
        assert!(!keyboard_grabbed(&fixture.state, SeatId::SEAT0));

        handle_keyboard_key(&mut fixture.state, &mut fixture.dispatcher, SeatId::SEAT0, 125, 1, 50);
        handle_keyboard_key(&mut fixture.state, &mut fixture.dispatcher, SeatId::SEAT0, 28, 1, 60);
        assert!(fixture.dispatcher.shutdown_requested());
    }

    #[test]
    fn xwayland_grab_toggle_shortcuts_inhibit_toggles_and_persists_denial() {
        let mut fixture = new_fixture();
        grab_keyboard(&mut fixture, 7, 5, 3).unwrap();
        assert!(keyboard_grabbed(&fixture.state, SeatId::SEAT0));

        // Toggle via CompositorAction::ToggleShortcutsInhibit disables the grab and sets denial.
        crate::config::execute_action_with_mods(
            &mut fixture.state,
            &mut fixture.dispatcher,
            SeatId::SEAT0,
            CompositorAction::ToggleShortcutsInhibit,
            0,
        );
        assert!(!keyboard_grabbed(&fixture.state, SeatId::SEAT0));
        assert!(fixture
            .surface
            .rref(&fixture.state)
            .shortcuts_inhibit_denied(SeatId::SEAT0));

        // A new grab created while denied starts disabled.
        grab_keyboard(&mut fixture, 8, 5, 3).unwrap();
        let new_grab = fixture
            .client
            .resolve(ZwpXwaylandKeyboardGrabV1Id::from(8), &fixture.state)
            .unwrap();
        assert!(!new_grab.rref(&fixture.state).user_enabled());
        assert!(!keyboard_grabbed(&fixture.state, SeatId::SEAT0));

        // Toggling again re-enables the grab and clears denial.
        assert!(toggle_focused(&mut fixture.state, SeatId::SEAT0));
        assert!(keyboard_grabbed(&fixture.state, SeatId::SEAT0));
        assert!(!fixture
            .surface
            .rref(&fixture.state)
            .shortcuts_inhibit_denied(SeatId::SEAT0));

        // Focusing a window without a grab returns false.
        let (other_surface, _) = fixture.client.insert_object(
            &mut fixture.state,
            WlSurface::new(WlSurfaceId::from(12), fixture.client.client_id(), 6),
        );
        insert_window(&mut fixture.state, other_surface);
        fixture.state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(other_surface));
        assert!(!toggle_focused(&mut fixture.state, SeatId::SEAT0));
    }

    #[test]
    fn xwayland_grab_detaches_on_grab_destroy_and_surface_destroy() {
        let mut fixture = new_fixture();

        // Destroying the grab clears WlSurface::xwayland_keyboard_grab.
        grab_keyboard(&mut fixture, 7, 5, 3).unwrap();
        assert_eq!(
            fixture
                .surface
                .rref(&fixture.state)
                .xwayland_keyboard_grab(SeatId::SEAT0),
            fixture
                .client
                .resolve(ZwpXwaylandKeyboardGrabV1Id::from(7), &fixture.state)
        );
        dispatch(&mut fixture, 7, 0, &[]).unwrap();
        assert!(fixture
            .surface
            .rref(&fixture.state)
            .xwayland_keyboard_grab(SeatId::SEAT0)
            .is_none());
        assert!(!fixture
            .client
            .contains_object(ZwpXwaylandKeyboardGrabV1Id::from(7), &fixture.state));
        assert!(!keyboard_grabbed(&fixture.state, SeatId::SEAT0));

        // Client disconnect on an attached grab also clears WlSurface::xwayland_keyboard_grab.
        grab_keyboard(&mut fixture, 8, 5, 3).unwrap();
        let grab8 = fixture
            .client
            .resolve(ZwpXwaylandKeyboardGrabV1Id::from(8), &fixture.state)
            .unwrap();
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            fixture.client.dispatch_disconnect_for_tests(
                grab8.wayland_id(),
                &mut fixture.state,
                &mut client_dispatcher,
            );
        }
        assert!(fixture
            .surface
            .rref(&fixture.state)
            .xwayland_keyboard_grab(SeatId::SEAT0)
            .is_none());

        // Destroying the surface leaves the grab inert (surface == None) and safe to destroy later.
        grab_keyboard(&mut fixture, 9, 5, 3).unwrap();
        dispatch(&mut fixture, 5, 0, &[]).unwrap();
        let grab9 = fixture
            .client
            .resolve(ZwpXwaylandKeyboardGrabV1Id::from(9), &fixture.state)
            .expect("grab stays alive until client destroys it");
        assert!(grab9.rref(&fixture.state).surface().is_none());
        assert!(!keyboard_grabbed(&fixture.state, SeatId::SEAT0));

        dispatch(&mut fixture, 9, 0, &[]).unwrap();
        assert!(!fixture
            .client
            .contains_object(ZwpXwaylandKeyboardGrabV1Id::from(9), &fixture.state));
        assert!(!closed(&fixture));
    }

    #[test]
    fn xwayland_grab_replaces_existing_grab_cleanly() {
        let mut fixture = new_fixture();
        grab_keyboard(&mut fixture, 7, 5, 3).unwrap();
        let first = fixture
            .client
            .resolve(ZwpXwaylandKeyboardGrabV1Id::from(7), &fixture.state)
            .unwrap();

        grab_keyboard(&mut fixture, 8, 5, 3).unwrap();
        let second = fixture
            .client
            .resolve(ZwpXwaylandKeyboardGrabV1Id::from(8), &fixture.state)
            .unwrap();
        assert!(!closed(&fixture));
        assert!(first.rref(&fixture.state).surface().is_none());
        assert_eq!(second.rref(&fixture.state).surface(), Some(fixture.surface));
        assert!(second.rref(&fixture.state).user_enabled());
        assert_eq!(
            fixture
                .surface
                .rref(&fixture.state)
                .xwayland_keyboard_grab(SeatId::SEAT0),
            Some(second)
        );
        assert!(keyboard_grabbed(&fixture.state, SeatId::SEAT0));

        // Destroying the replaced inert grab must not disturb the active second grab.
        dispatch(&mut fixture, 7, 0, &[]).unwrap();
        assert_eq!(
            fixture
                .surface
                .rref(&fixture.state)
                .xwayland_keyboard_grab(SeatId::SEAT0),
            Some(second)
        );

        // SeatId::TOMBSTONE produces an inert grab without attaching to the surface.
        fixture.client.insert_object(
            &mut fixture.state,
            WlSeat::new_on(WlSeatId::from(4), SeatId::TOMBSTONE),
        );
        grab_keyboard(&mut fixture, 9, 5, 4).unwrap();
        let tombstone_grab = fixture
            .client
            .resolve(ZwpXwaylandKeyboardGrabV1Id::from(9), &fixture.state)
            .unwrap();
        assert!(tombstone_grab.rref(&fixture.state).surface().is_none());
        assert!(!tombstone_grab.rref(&fixture.state).user_enabled());
        assert_eq!(tombstone_grab.rref(&fixture.state).seat(), SeatId::TOMBSTONE);
        assert!(fixture
            .surface
            .rref(&fixture.state)
            .xwayland_keyboard_grab(SeatId::TOMBSTONE)
            .is_none());
        assert_eq!(
            fixture
                .surface
                .rref(&fixture.state)
                .xwayland_keyboard_grab(SeatId::SEAT0),
            Some(second)
        );
        assert!(!closed(&fixture));
    }
}
