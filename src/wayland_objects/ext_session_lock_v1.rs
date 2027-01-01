//! Accepted `ext_session_lock_v1`. `locked` is sent by [`confirm_lock`] after presentation.

use crate::{
    clients::{Client, ClientDispatcher, ClientId, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_session_lock_v1, Constants, ExtSessionLockSurfaceV1Id, ExtSessionLockV1Id, WaylandId,
        WlOutputId, WlSurfaceId,
    },
    seats::SeatId,
    session_lock::{PreLockFocus, SessionLockPhase},
    state::State,
    wayland_objects::{
        ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, wl_display::WlDisplay,
        wl_output::WlOutput, wl_surface::WlSurface,
    },
};

#[derive(Debug)]
pub struct ExtSessionLockV1 {
    id: ExtSessionLockV1Id,
    client_id: ClientId,
    finished: bool,
    locked_notified: bool,
    locked_event_sent: bool,
}

impl ExtSessionLockV1 {
    pub fn new(id: ExtSessionLockV1Id, client_id: ClientId) -> Self {
        Self {
            id,
            client_id,
            finished: false,
            locked_notified: false,
            locked_event_sent: false,
        }
    }

    pub fn finished_sent(&self) -> bool {
        self.finished
    }

    pub fn locked_notified(&self) -> bool {
        self.locked_notified
    }

    pub fn mark_locked_sent(&mut self) {
        self.locked_notified = true;
    }

    pub fn deny(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.send_event(ext_session_lock_v1::Event::Finished, dispatcher);
    }

    pub fn locked_event_sent(&self) -> bool {
        self.locked_event_sent
    }

    pub fn send_locked(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.locked_event_sent {
            return;
        }
        self.locked_event_sent = true;
        self.locked_notified = true;
        self.send_event(ext_session_lock_v1::Event::Locked, dispatcher);
    }
}

impl WaylandObject for ExtSessionLockV1 {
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
        use ext_session_lock_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                if this.rref(state).locked_notified {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_session_lock_v1::Error::InvalidDestroy as u32,
                        "ext_session_lock_v1.destroy after locked",
                    );
                    return Ok(());
                }
                release_lock(client, state, dispatcher, this.wayland_id(), false);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            GetLockSurface { id, surface, output } => {
                create_lock_surface(this, client, state, dispatcher, id, surface, output);
            }
            UnlockAndDestroy => {
                if !this.rref(state).locked_notified {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_session_lock_v1::Error::InvalidUnlock as u32,
                        "ext_session_lock_v1.unlock_and_destroy before locked",
                    );
                    return Ok(());
                }
                release_lock(client, state, dispatcher, this.wayland_id(), true);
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
        dispatcher: &mut ClientDispatcher,
    ) {
        let (finished, client_id, locked_notified) = {
            let lock = this.rref(state);
            (lock.finished, lock.client_id, lock.locked_notified)
        };
        if finished {
            return;
        }
        let surfaces = state.session_lock.surfaces();
        let owns_session = state.session_lock.lock().is_some_and(|lock| {
            lock.wayland_id() == this.wayland_id() && lock.client_id() == client_id
        });
        if !owns_session && !locked_notified {
            return;
        }
        let saved_focus = state.session_lock.pre_lock_focus();
        let outputs = state.session_lock.covered_outputs();
        inert_surfaces(state, surfaces);
        if locked_notified {
            state.session_lock.abandon();
        } else {
            state.session_lock.cancel_pending();
            if state.session_lock.phase() == SessionLockPhase::Unlocked {
                restore_seats_after_unlock(state, dispatcher, saved_focus.keyboard);
            }
        }
        publish_locked_hint(state, dispatcher);
        crate::drm::request_outputs(state, outputs, dispatcher);
    }
}

crate::object::impl_object_for_wayland!(ExtSessionLockV1);

/// Send `locked` once every output that was active at acceptance has presented.
pub fn confirm_lock(state: &mut State, dispatcher: &mut ClientDispatcher) -> bool {
    let Some(lock) = state.session_lock.confirm_if_presented() else {
        return false;
    };
    let Some(mut lock) = lock.try_ref_mut(state) else {
        return false;
    };
    lock.mark_locked_sent();
    lock.send_locked(dispatcher);
    true
}

/// A protected frame finished its page flip. Queuing the frame does not reach this.
pub fn on_protected_frame_presented(
    state: &mut State,
    output_id: crate::state::OutputId,
    dispatcher: &mut crate::runner::Dispatcher,
) {
    state.session_lock.mark_output_presented(output_id);
    let Some(lock) = state.session_lock.confirm_if_presented() else {
        return;
    };
    let client_id = lock.client_id();
    if let Some(mut lock) = lock.try_ref_mut(state) {
        lock.mark_locked_sent();
    }
    dispatcher.dispatch_to(client_id, crate::clients::ClientAction::SendSessionLockLocked);
}

/// An output was powered off while locking. It no longer has to present.
pub(crate) fn on_output_powered_off(
    state: &mut State,
    output_id: crate::state::OutputId,
    dispatcher: &mut crate::runner::Dispatcher,
) {
    if !state.session_lock.release_unpowered_output(output_id) {
        return;
    }
    let Some(lock) = state.session_lock.confirm_if_presented() else {
        return;
    };
    let client_id = lock.client_id();
    if let Some(mut lock) = lock.try_ref_mut(state) {
        lock.mark_locked_sent();
    }
    dispatcher.dispatch_to(client_id, crate::clients::ClientAction::SendSessionLockLocked);
}

fn restore_seats_after_unlock(
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    saved_seat0_keyboard: Option<crate::input::types::SurfaceFocus>,
) {
    for seat in state.seats.ids() {
        let previous_cursor_owner = state.seats[seat].cursor_owner_client_id();
        let changed = state.seats[seat].reset_default_cursor();
        if changed {
            if let Some(prev_owner) = previous_cursor_owner {
                dispatcher
                    .dispatch_to(prev_owner, crate::clients::ClientAction::RefreshSurfaceOutputs);
            }
        }
    }
    crate::input::focus::restore_keyboard_focus_after_unlock(
        state,
        dispatcher,
        SeatId::SEAT0,
        saved_seat0_keyboard,
    );
    for seat in state.seats.ids() {
        if seat == SeatId::SEAT0 {
            continue;
        }
        let saved = state.seats[seat].pre_lock_keyboard_focus.take();
        crate::input::focus::restore_keyboard_focus_after_unlock(state, dispatcher, seat, saved);
    }
}

fn release_lock(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    lock_id: ExtSessionLockV1Id,
    unlock: bool,
) {
    let owns_session = state
        .session_lock
        .lock()
        .is_some_and(|lock| lock.wayland_id() == lock_id && lock.client_id() == client.client_id());
    if !owns_session {
        return;
    }
    let saved_focus = state.session_lock.pre_lock_focus();
    let outputs = state.session_lock.covered_outputs();
    let surfaces = state.session_lock.surfaces();
    inert_surfaces(state, surfaces);
    if unlock {
        state.session_lock.unlock();
        restore_seats_after_unlock(state, dispatcher, saved_focus.keyboard);
    } else {
        state.session_lock.cancel_pending();
        if state.session_lock.phase() == SessionLockPhase::Unlocked {
            restore_seats_after_unlock(state, dispatcher, saved_focus.keyboard);
        }
    }
    publish_locked_hint(state, dispatcher);
    crate::drm::request_outputs(state, outputs, dispatcher);
}

fn inert_surfaces(state: &mut State, surfaces: Vec<Resolved<ExtSessionLockSurfaceV1Id>>) {
    for surface in surfaces {
        let Some(mut surface) = surface.try_ref_mut(state) else {
            continue;
        };
        surface.make_inert();
    }
}

fn create_lock_surface(
    lock: Resolved<ExtSessionLockV1Id>,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    id: ExtSessionLockSurfaceV1Id,
    surface: WlSurfaceId,
    output: WlOutputId,
) {
    if lock.rref(state).finished {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            ext_session_lock_v1::Error::Role as u32,
            "ext_session_lock_v1.get_lock_surface on a finished lock",
        );
        return;
    }
    let Some(surface) = client.resolve(surface, state) else {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            crate::protocol_generated::wl_display::Error::InvalidObject as u32,
            "ext_session_lock_v1.get_lock_surface requires a live wl_surface",
        );
        return;
    };
    let Some(output) = client.resolve(output, state) else {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            crate::protocol_generated::wl_display::Error::InvalidObject as u32,
            "ext_session_lock_v1.get_lock_surface requires a live wl_output",
        );
        return;
    };
    let Some(output_id) = output.rref(state).output_id() else {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            crate::protocol_generated::wl_display::Error::InvalidObject as u32,
            "ext_session_lock_v1.get_lock_surface output is gone",
        );
        return;
    };
    if state.session_lock.surface_for_output(output_id).is_some() {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            ext_session_lock_v1::Error::DuplicateOutput as u32,
            "ext_session_lock_v1.get_lock_surface output already has a lock surface",
        );
        return;
    }
    let (has_role, has_buffer) = {
        let wl_surface = surface.rref(state);
        (
            wl_surface.role() != crate::wayland_objects::wl_surface::Role::None,
            wl_surface.has_attached_or_committed_buffer(),
        )
    };
    if has_role {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            ext_session_lock_v1::Error::Role as u32,
            "ext_session_lock_v1.get_lock_surface surface already has a role",
        );
        return;
    }
    if has_buffer {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            ext_session_lock_v1::Error::AlreadyConstructed as u32,
            "ext_session_lock_v1.get_lock_surface surface already has a buffer",
        );
        return;
    }
    let (width, height) = state
        .outputs
        .try_get(output_id)
        .map(|output| output.logical_size())
        .unwrap_or((0, 0));
    let width = u32::try_from(width).unwrap_or(0);
    let height = u32::try_from(height).unwrap_or(0);
    let serial = state.seats.next_serial();
    if !surface.ref_mut(state).assign_lock_surface_role() {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            ext_session_lock_v1::Error::Role as u32,
            "ext_session_lock_v1.get_lock_surface surface already has a role",
        );
        return;
    }
    state.unregister_root_surface(surface);
    let (surface_resolved, _) =
        client.insert_object(state, ExtSessionLockSurfaceV1::new(id, lock, surface, output_id));
    surface.ref_mut(state).set_lock_surface(surface_resolved);
    if !state
        .session_lock
        .assign_surface(output_id, surface_resolved)
    {
        client.protocol_violation_disconnect(
            dispatcher,
            lock.wayland_id().into(),
            ext_session_lock_v1::Error::DuplicateOutput as u32,
            "ext_session_lock_v1.get_lock_surface output already has a lock surface",
        );
        return;
    }
    surface_resolved
        .ref_mut(state)
        .configure(serial, width, height, dispatcher);
}

pub(crate) fn capture_focus(state: &State) -> PreLockFocus {
    PreLockFocus {
        keyboard: state.seats.seat0.keyboard_focus(),
        pointer: state.seats.seat0.pointer_focus.map(|focus| focus.target),
    }
}

pub(crate) fn enabled_outputs(state: &State) -> Vec<crate::state::OutputId> {
    state
        .outputs
        .iter()
        .filter(|(_, output)| output.enabled)
        .map(|(output_id, _)| output_id)
        .collect()
}

pub(crate) fn publish_locked_hint(state: &mut State, dispatcher: &mut crate::runner::Dispatcher) {
    dispatcher.dispatch(crate::dbus::DbusAction::SetLockedHint {
        locked: state.session_lock.input_gated(),
    });
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::SESSION_LOCK | crate::ipc::TopicMask::ANR,
    );
}

/// Mode, scale, and enable changes. A disabled output leaves the barrier without
/// counting as a flip. An enabled output is covered and its lock surface is resized.
pub(crate) fn on_output_state_changed(
    state: &mut State,
    dispatcher: &mut crate::runner::Dispatcher,
    output_id: crate::state::OutputId,
) {
    if !state.session_lock.input_gated() {
        return;
    }
    let Some(output) = state.outputs.try_get(output_id) else {
        return;
    };
    if !output.enabled {
        if let Some(surface) = state.session_lock.detach_output(output_id) {
            if let Some(mut surface) = surface.try_ref_mut(state) {
                surface.make_inert();
            }
        }
        let outputs = state.session_lock.covered_outputs();
        crate::drm::request_outputs(state, outputs, dispatcher);
        return;
    }
    state.session_lock.cover_output(output_id);
    if let Some(lock) = state.session_lock.lock() {
        dispatcher.dispatch_to(
            lock.client_id(),
            crate::clients::ClientAction::ReconfigureLockOutput { output_id },
        );
    }
    crate::drm::request_output(state, output_id, dispatcher);
}

pub(crate) fn accept_lock(
    state: &mut State,
    client_id: ClientId,
    lock: Resolved<ExtSessionLockV1Id>,
) -> bool {
    if !state.session_lock.accepts_new_lock() {
        return false;
    }
    let keep_focus = state.session_lock.phase() == SessionLockPhase::Abandoned;
    let focus = capture_focus(state);
    let outputs = enabled_outputs(state);
    let unpowered = outputs
        .iter()
        .copied()
        .filter(|output_id| !state.output_powered(*output_id))
        .collect::<Vec<_>>();
    state
        .session_lock
        .install(client_id, lock, keep_focus, focus, outputs);
    if !keep_focus {
        for seat in state.seats.ids() {
            if seat != SeatId::SEAT0 {
                state.seats[seat].pre_lock_keyboard_focus = state.seats[seat].keyboard_focus();
            }
        }
    }
    for output_id in unpowered {
        state.session_lock.release_unpowered_output(output_id);
    }
    true
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{Client, ClientAction, ClientId, RawEvent},
            cursor::{CursorImage, CursorSourceRef},
            input::types::SurfaceFocus,
            object::IdToObject,
            protocol_generated::{ExtSessionLockManagerV1Id, ExtSessionLockV1Id, WlSurfaceId},
            runner::{Dispatcher, Model},
            test_support::state_for_tests,
            wayland_objects::ext_session_lock_manager_v1::ExtSessionLockManagerV1,
        },
    };

    const MANAGER_ID: u32 = 8;
    const LOCK_ID: u32 = 9;
    const REPLACEMENT_LOCK_ID: u32 = 10;

    fn request(object: u32, opcode: u16, words: u16) -> RawEvent {
        RawEvent::new(WaylandId::from(object), opcode, words.into())
    }

    fn dispatch<K>(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        object: K,
        event: RawEvent,
    ) where
        K: IdToObject + Into<WaylandId> + Copy,
    {
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(object.into());
        let _ = client.dispatch_request_for_tests(
            object,
            state,
            (&*event.into_bytes()).try_into().unwrap(),
            &mut client_dispatcher,
        );
    }

    fn seed_default_cursor(state: &mut State) {
        state.seats.seat0.test_cache_cursor_icon(
            "default",
            CursorImage::new("default".to_string(), 16, 16, 1, 1, 16, vec![0xff; 16 * 16 * 4]),
        );
    }

    fn start_lock(client: &mut Client, state: &mut State, dispatcher: &mut Dispatcher, id: u32) {
        if client
            .resolve(ExtSessionLockManagerV1Id::from(MANAGER_ID), state)
            .is_none()
        {
            client.insert_object(
                state,
                ExtSessionLockManagerV1::new(ExtSessionLockManagerV1Id::from(MANAGER_ID)),
            );
        }
        let mut event = request(MANAGER_ID, 1, 1);
        event.id(ExtSessionLockV1Id::from(id));
        dispatch(client, state, dispatcher, ExtSessionLockManagerV1Id::from(MANAGER_ID), event);
    }

    #[test]
    fn unlock_after_lock_client_hid_cursor_restores_default_cursor() {
        // 1. Confirmed lock: client hides cursor, then unlocks via unlock_and_destroy.
        let mut state = state_for_tests();
        seed_default_cursor(&mut state);
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        start_lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        state.session_lock.mark_locked_for_tests();
        client
            .resolve(ExtSessionLockV1Id::from(LOCK_ID), &state)
            .unwrap()
            .ref_mut(&mut state)
            .mark_locked_sent();
        assert!(state.seats.seat0.clear_cursor());
        assert!(!state.seats.seat0.cursor_is_visible());

        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(LOCK_ID),
            request(LOCK_ID, 2, 0),
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Unlocked);
        assert!(state.seats.seat0.cursor_is_visible());
        assert!(matches!(
            state.seats.seat0.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, name: "default", .. })
        ));

        // 2. (a) Pending lock destroyed before locked returns to Unlocked and restores default cursor.
        let mut state = state_for_tests();
        seed_default_cursor(&mut state);
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        start_lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locking);
        assert!(state.seats.seat0.clear_cursor());
        assert!(!state.seats.seat0.cursor_is_visible());

        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(LOCK_ID),
            request(LOCK_ID, 0, 0),
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Unlocked);
        assert!(state.seats.seat0.cursor_is_visible());
        assert!(matches!(
            state.seats.seat0.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, name: "default", .. })
        ));

        // 3. (b) Pending lock client disconnect before locked returns to Unlocked and restores default cursor.
        let mut state = state_for_tests();
        seed_default_cursor(&mut state);
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        start_lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locking);
        assert!(state.seats.seat0.clear_cursor());
        assert!(!state.seats.seat0.cursor_is_visible());

        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Unlocked);
        assert!(state.seats.seat0.cursor_is_visible());
        assert!(matches!(
            state.seats.seat0.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, name: "default", .. })
        ));

        // 4. Abandoned replacement destroyed/disconnected before locked returns to Abandoned and does NOT restore cursor or desktop focus.
        let mut state = state_for_tests();
        seed_default_cursor(&mut state);
        let mut desktop_client = Client::new_for_tests(ClientId::from_raw(2));
        let (desktop_surface, _) = desktop_client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(20), desktop_client.client_id(), 6),
        );
        state.register_root_surface(desktop_surface);
        desktop_surface.ref_mut(&mut state).test_map(
            crate::state::ObjectId::from(100usize),
            0,
            0,
            100,
            100,
        );
        let saved_desktop_focus = SurfaceFocus::new(desktop_surface);
        state.seats.seat0.keyboard_focus = Some(saved_desktop_focus);

        let mut locker1 = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        start_lock(&mut locker1, &mut state, &mut dispatcher, LOCK_ID);
        state.session_lock.mark_locked_for_tests();
        locker1
            .resolve(ExtSessionLockV1Id::from(LOCK_ID), &state)
            .unwrap()
            .ref_mut(&mut state)
            .mark_locked_sent();
        locker1
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Abandoned);

        let mut locker2 = Client::new_for_tests(ClientId::from_raw(3));
        start_lock(&mut locker2, &mut state, &mut dispatcher, REPLACEMENT_LOCK_ID);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locking);
        assert!(state.seats.seat0.clear_cursor());
        assert!(!state.seats.seat0.cursor_is_visible());

        dispatch(
            &mut locker2,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(REPLACEMENT_LOCK_ID),
            request(REPLACEMENT_LOCK_ID, 0, 0),
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Abandoned);
        assert!(!state.seats.seat0.cursor_is_visible());
        assert!(state.seats.seat0.keyboard_focus().is_none());
    }
}
