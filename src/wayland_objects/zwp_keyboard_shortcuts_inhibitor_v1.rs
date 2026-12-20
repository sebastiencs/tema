//! `zwp_keyboard_shortcuts_inhibitor_v1`. One per surface and seat. The inhibitor belongs to the seat of its `wl_seat` argument.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_keyboard_shortcuts_inhibitor_v1, WaylandId, WlSurfaceId,
        ZwpKeyboardShortcutsInhibitorV1Id,
    },
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

/// Surface destruction drops the association and leaves this object inert until
/// the client destroys it (same model as `ZwpIdleInhibitorV1`).
#[derive(Debug)]
pub struct ZwpKeyboardShortcutsInhibitorV1 {
    id: ZwpKeyboardShortcutsInhibitorV1Id,
    surface: Option<Resolved<WlSurfaceId>>,
    /// Protocol "active" state. Flipped only by the user toggle; never by focus.
    user_enabled: bool,
    /// Seat of the `wl_seat` the inhibitor was requested on.
    seat: SeatId,
}

impl ZwpKeyboardShortcutsInhibitorV1 {
    pub(crate) fn new(
        id: ZwpKeyboardShortcutsInhibitorV1Id,
        surface: Resolved<WlSurfaceId>,
        user_enabled: bool,
    ) -> Self {
        Self {
            id,
            surface: Some(surface),
            user_enabled,
            seat: SeatId::SEAT0,
        }
    }

    pub(crate) fn on_seat(mut self, seat: SeatId) -> Self {
        self.seat = seat;
        self
    }

    pub(crate) fn seat(&self) -> SeatId {
        self.seat
    }

    /// Only tests read it; production code goes through the surface.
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

    pub(crate) fn send_state(&self, active: bool, dispatcher: &mut ClientDispatcher) {
        let event = if active {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active
        } else {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive
        };
        self.send_event(event, dispatcher);
    }

    fn detach(this: Resolved<ZwpKeyboardShortcutsInhibitorV1Id>, state: &mut State) {
        let Some(surface) = this.ref_mut(state).surface.take() else {
            return;
        };
        if let Some(surface) = surface.try_ref_mut(state) {
            surface.clear_shortcuts_inhibitor(this);
        }
    }
}

/// The surface is going away: drop the association, keep the client-owned object.
pub(crate) fn detach_destroyed_surface(
    inhibitor: Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>>,
    state: &mut State,
) {
    if let Some(inhibitor) = inhibitor.and_then(|i| i.try_ref_mut(state)) {
        inhibitor.surface = None;
    }
}

/// Inhibitor attached to the current keyboard-focus surface, enabled or not.
/// The focus must be the root of a live window: after `xdg_toplevel.destroy`,
/// focus can still sit on the role-less surface until the successor search runs.
pub(crate) fn focused_inhibitor(
    state: &State,
    seat: SeatId,
) -> Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>> {
    let focus = state.seats.get(seat)?.keyboard_focus?;
    state.window_for_root(focus.surface)?;
    let inhibitor = focus.surface.try_ref(state)?.shortcuts_inhibitor(seat)?;
    inhibitor
        .try_ref(state)
        .is_some_and(|object| object.seat() == seat)
        .then_some(inhibitor)
}

/// True when compositor bindings must be skipped for the focused surface of `seat`.
pub(crate) fn shortcuts_inhibited(state: &State, seat: SeatId) -> bool {
    focused_inhibitor(state, seat)
        .and_then(|inhibitor| inhibitor.try_ref(state))
        .is_some_and(|inhibitor| inhibitor.user_enabled())
}

/// `toggle-shortcuts-inhibit`: flip the focused surface's inhibitor of `seat`. The state
/// flips now, so the next key already uses it; the client gets the event when
/// it processes the queued `ClientAction`.
pub(crate) fn toggle_focused(
    state: &mut State,
    dispatcher: &mut crate::runner::Dispatcher,
    seat: SeatId,
) {
    let Some(resolved) = focused_inhibitor(state, seat) else {
        log::debug!("toggle-shortcuts-inhibit ignored; focused surface has no inhibitor");
        return;
    };
    let Some(inhibitor) = resolved.try_ref_mut(state) else { return };
    let active = !inhibitor.user_enabled();
    inhibitor.set_user_enabled(active);
    // `focused_inhibitor` returned Some, so the focus surface exists.
    if let Some(focus) = state.seats[seat].keyboard_focus {
        if let Some(surface) = focus.surface.try_ref_mut(state) {
            surface.set_shortcuts_inhibit_denied(seat, !active);
        }
    }
    log::info!("keyboard shortcuts inhibitor {:?} active={}", resolved, active);
    dispatcher.dispatch_to(
        resolved.client_id(),
        crate::clients::ClientAction::ShortcutsInhibitorState { inhibitor: resolved, active },
    );
}

impl WaylandObject for ZwpKeyboardShortcutsInhibitorV1 {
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
            zwp_keyboard_shortcuts_inhibitor_v1::Request::Destroy => {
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

crate::object::impl_object_for_wayland!(ZwpKeyboardShortcutsInhibitorV1);
