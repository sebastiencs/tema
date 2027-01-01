//! Seat ids and the seat container. `seat0` always exists; other seats are
//! created by config, IPC or ext-transient-seat (see `MULTI_SEAT_PLAN.md`).

use std::{
    cell::Cell,
    collections::{BTreeMap, VecDeque},
    ops::{Index, IndexMut},
    rc::Rc,
};

use crate::{
    clients::{ClientId, Resolved},
    protocol_generated::{
        WlDataOfferId, WlKeyboardId, WlPointerId, WlSeatId, XdgToplevelDragV1Id,
        ZwpInputMethodKeyboardGrabV2Id, ZwpInputMethodV2Id, ZwpInputPopupSurfaceV2Id,
        ZwpTextInputV3Id,
    },
    runner::Dispatcher,
    seat::SeatState,
    state::{ObjectId, State},
};

// New names only: `ClientId` (Phase 5) and `Dispatcher` (Phase 9a) are
// already imported in this file. Never import a name twice (E0252).
use std::collections::BTreeSet;

use crate::{
    clients::{ClientAction, ClientManagerAction},
    drm::{request_cursor_outputs_for_points, request_outputs_for_points},
};

use crate::{config::InputDeviceInfo, state::InputId};

/// Name of the default seat. Devices no `[[seat]]` rule matches go here.
pub const SEAT0_NAME: &str = "seat0";

/// Names of ext-transient-seat seats start with this. Config and IPC may not use it.
pub const TRANSIENT_SEAT_PREFIX: &str = "transient-";

/// Live transient seats one client may hold. wayvnc makes one per viewer.
pub const MAX_TRANSIENT_SEATS_PER_CLIENT: usize = 8;

/// Live transient seats over every client. Each one is a `wl_seat` global
/// announced to every client, plus an xkb state and a cursor.
pub const MAX_TRANSIENT_SEATS: usize = 32;

/// Owner of a transient seat: either a Wayland `ext_transient_seat_v1` client
/// or an EIS session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum TransientSeatOwner {
    Wayland(ClientId),
    Eis(u64),
}

/// `true` for names reserved for transient seats.
pub(crate) fn is_reserved_seat_name(name: &str) -> bool {
    name.starts_with(TRANSIENT_SEAT_PREFIX)
}

/// Why `ext_transient_seat_manager_v1.create` got `denied`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransientSeatDenied {
    /// `State::client_allows_transient_seat` refused the client.
    NotAllowed,
    /// The client already holds `MAX_TRANSIENT_SEATS_PER_CLIENT` live transient seats.
    ClientLimit,
    /// `MAX_TRANSIENT_SEATS` live transient seats exist.
    GlobalLimit,
    /// `create_seat` refused the name.
    Create(CreateSeatError),
}

/// Stable id of one seat. Ids are never reused while the compositor runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeatId(u32);

impl SeatId {
    pub const SEAT0: SeatId = SeatId(0);
    /// Never live. `Seats` indexes it (and any other dead id) to an inert
    /// seat, so a request on an object of a removed seat cannot panic.
    pub const TOMBSTONE: SeatId = SeatId(u32::MAX);

    pub fn as_u32(self) -> u32 {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn from_raw(raw: u32) -> SeatId {
        SeatId(raw)
    }
}

pub struct Seats {
    /// The default seat. Never removed. A plain field so that code which only
    /// ever means seat0 (Xwayland, borders) can borrow it like any field.
    pub seat0: SeatState,
    others: BTreeMap<SeatId, SeatState>,
    /// Removed seats whose queued client events are not written yet.
    retired: BTreeMap<SeatId, SeatState>,
    /// Retired ids in removal order; each `PurgeRetiredSeats` drops the oldest.
    purge_order: VecDeque<SeatId>,
    /// Dead-id `Index`/`IndexMut` accesses (tests assert it stays 0).
    #[cfg(test)]
    tombstone_touches: Cell<u32>,
    next_id: u32,
    /// One serial counter for every seat: a serial never means two things.
    serial: Rc<Cell<u32>>,
    /// What `seats[id]` returns for an id that is neither live nor retired.
    /// Never in `ids()`, never registered on purpose; whatever code writes
    /// into it is ignored (no event is ever sent from it).
    tombstone: SeatState,
    /// IPC `move_device` choices: (sysname, libinput name) -> seat name. They
    /// survive a device re-open (VT switch, resume, replug) and config reloads
    /// that leave `[[seat]]` unchanged; a change of `[[seat]]` clears them.
    pub(crate) device_overrides: BTreeMap<(String, String), String>,
    /// Owner of every transient seat created through ext-transient-seat or EIS.
    /// Entries of seats that are no longer live are ignored and removed by
    /// `remove_transient_seat` / `remove_eis_transient_seat`.
    transient_owners: BTreeMap<SeatId, TransientSeatOwner>,
    /// Number of the next transient seat name. Starts at 1, never reused.
    next_transient: u32,
}

impl Seats {
    pub(crate) fn new(
        keyboard: crate::xkb::KeyboardState,
        tombstone_keyboard: crate::xkb::KeyboardState,
    ) -> Self {
        let serial = Rc::new(Cell::new(1));
        let seat0 =
            SeatState::new(SeatId::SEAT0, SEAT0_NAME.to_string(), Rc::clone(&serial), keyboard);
        let tombstone = SeatState::new(
            SeatId::TOMBSTONE,
            "(removed seat)".to_string(),
            Rc::clone(&serial),
            tombstone_keyboard,
        );
        Self {
            seat0,
            others: BTreeMap::new(),
            retired: BTreeMap::new(),
            purge_order: VecDeque::new(),
            #[cfg(test)]
            tombstone_touches: Cell::new(0),
            next_id: 1,
            serial,
            tombstone,
            device_overrides: BTreeMap::new(),
            transient_owners: BTreeMap::new(),
            next_transient: 1,
        }
    }

    /// A serial that belongs to no seat (configure serials of lock surfaces
    /// and similar). Same counter as every seat.
    pub(crate) fn next_serial(&self) -> u32 {
        let serial = self.serial.get();
        self.serial.set(serial.wrapping_add(1).max(1));
        serial
    }

    /// Live seats without allocating: seat0 first, then by id.
    pub fn iter(&self) -> impl Iterator<Item = (SeatId, &SeatState)> + '_ {
        std::iter::once((SeatId::SEAT0, &self.seat0))
            .chain(self.others.iter().map(|(id, seat)| (*id, seat)))
    }

    /// Live seats without allocating, mutably: seat0 first, then by id.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SeatId, &mut SeatState)> + '_ {
        std::iter::once((SeatId::SEAT0, &mut self.seat0))
            .chain(self.others.iter_mut().map(|(id, seat)| (*id, seat)))
    }

    /// Live seats only.
    pub fn contains(&self, id: SeatId) -> bool {
        id == SeatId::SEAT0 || self.others.contains_key(&id)
    }

    /// Live or retired.
    pub fn get(&self, id: SeatId) -> Option<&SeatState> {
        if id == SeatId::SEAT0 {
            return Some(&self.seat0);
        }
        self.others.get(&id).or_else(|| self.retired.get(&id))
    }

    /// Live or retired.
    pub fn get_mut(&mut self, id: SeatId) -> Option<&mut SeatState> {
        if id == SeatId::SEAT0 {
            return Some(&mut self.seat0);
        }
        if let Some(seat) = self.others.get_mut(&id) {
            return Some(seat);
        }
        self.retired.get_mut(&id)
    }

    /// Live seats: seat0 first, then by id.
    pub fn ids(&self) -> Vec<SeatId> {
        std::iter::once(SeatId::SEAT0)
            .chain(self.others.keys().copied())
            .collect()
    }

    pub fn by_name(&self, name: &str) -> Option<SeatId> {
        if self.seat0.name() == name {
            return Some(SeatId::SEAT0);
        }
        self.others
            .iter()
            .find(|(_, seat)| seat.name() == name)
            .map(|(id, _)| *id)
    }

    /// Number of live seats.
    pub fn len(&self) -> usize {
        1 + self.others.len()
    }

    /// A second live seat without a `wl_seat` global, for unit tests.
    #[cfg(test)]
    pub(crate) fn insert_test_seat(&mut self, name: &str) -> SeatId {
        self.insert(|id, serial| {
            SeatState::new(
                id,
                name.to_string(),
                serial,
                crate::xkb::Xkb::new().create_keyboard_state(),
            )
        })
    }

    pub(crate) fn serial_counter(&self) -> Rc<Cell<u32>> {
        Rc::clone(&self.serial)
    }

    /// No dead id was ever indexed: every dead-seat path returned first.
    #[cfg(test)]
    pub(crate) fn tombstone_untouched(&self) -> bool {
        self.tombstone_touches.get() == 0
    }

    /// The tombstone was never written. Tests of dead-seat paths assert it.
    #[cfg(test)]
    pub(crate) fn tombstone_is_pristine(&self) -> bool {
        let seat = &self.tombstone;
        self.tombstone_untouched()
            && seat.keyboard_focus().is_none()
            && seat.pointer_focus.is_none()
            && seat.pointer_position() == (0.0, 0.0)
            && seat.selection_source().is_none()
            && seat.primary_selection_source().is_none()
            && seat.active_drag().is_none()
            && seat.popup_grab_client().is_none()
            && seat.pointer_interactive_grab.is_none()
    }
}

/// Live or retired seat; any other id gives the inert tombstone seat
/// (never panics).
impl Index<SeatId> for Seats {
    type Output = SeatState;

    fn index(&self, id: SeatId) -> &SeatState {
        match self.get(id) {
            Some(seat) => seat,
            None => {
                log::trace!("seat {id:?} is gone; using the inert tombstone seat");
                #[cfg(test)]
                self.tombstone_touches.set(self.tombstone_touches.get() + 1);
                &self.tombstone
            }
        }
    }
}

impl IndexMut<SeatId> for Seats {
    fn index_mut(&mut self, id: SeatId) -> &mut SeatState {
        if id == SeatId::SEAT0 {
            return &mut self.seat0;
        }
        if self.others.contains_key(&id) {
            return self.others.get_mut(&id).expect("checked");
        }
        if self.retired.contains_key(&id) {
            return self.retired.get_mut(&id).expect("checked");
        }
        log::trace!("seat {id:?} is gone; using the inert tombstone seat");
        #[cfg(test)]
        self.tombstone_touches.set(self.tombstone_touches.get() + 1);
        &mut self.tombstone
    }
}

/// Seat of a `wl_seat` resource, when that seat is still live.
pub(crate) fn seat_of_wl_seat(state: &State, seat: Resolved<WlSeatId>) -> Option<SeatId> {
    let id = seat.try_ref(state)?.seat();
    state.seats.contains(id).then_some(id)
}

/// Seat of a `wl_pointer` resource, when that seat is still live.
pub(crate) fn seat_of_wl_pointer(state: &State, pointer: Resolved<WlPointerId>) -> Option<SeatId> {
    let id = pointer.try_ref(state)?.seat();
    state.seats.contains(id).then_some(id)
}

/// Seat of a `wl_keyboard` resource, when that seat is still live.
pub(crate) fn seat_of_wl_keyboard(
    state: &State,
    keyboard: Resolved<WlKeyboardId>,
) -> Option<SeatId> {
    let id = keyboard.try_ref(state)?.seat();
    state.seats.contains(id).then_some(id)
}

/// Seat whose active drag uses the data source with this object id.
pub(crate) fn seat_with_drag_source(state: &State, source: ObjectId) -> Option<SeatId> {
    state.seats.ids().into_iter().find(|seat| {
        state.seats[*seat]
            .active_drag()
            .is_some_and(|drag| drag.source.object_id() == Some(source))
    })
}

/// Seat whose active drag registered `offer` for `client_id`.
pub(crate) fn seat_with_drag_offer(
    state: &State,
    client_id: ClientId,
    offer: Resolved<WlDataOfferId>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].active_drag_contains_offer(client_id, offer))
}

/// Seat whose toplevel drag is `drag`.
pub(crate) fn seat_with_toplevel_drag(
    state: &State,
    drag: Resolved<XdgToplevelDragV1Id>,
) -> Option<SeatId> {
    state.seats.ids().into_iter().find(|seat| {
        state.seats[*seat]
            .toplevel_drag
            .as_ref()
            .is_some_and(|session| session.drag == drag)
    })
}

pub(crate) fn seat_with_input_method(
    state: &State,
    input_method: Resolved<ZwpInputMethodV2Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.input_method() == Some(input_method))
}

pub(crate) fn seat_with_keyboard_grab(
    state: &State,
    grab: Resolved<ZwpInputMethodKeyboardGrabV2Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.keyboard_grab() == Some(grab))
}

pub(crate) fn seat_with_text_input(
    state: &State,
    text_input: Resolved<ZwpTextInputV3Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.has_text_input(text_input))
}

pub(crate) fn seat_with_input_popup(
    state: &State,
    popup: Resolved<ZwpInputPopupSurfaceV2Id>,
) -> Option<SeatId> {
    state
        .seats
        .ids()
        .into_iter()
        .find(|seat| state.seats[*seat].ime.has_popup(popup))
}

/// Real input on `seat` at `now`: the seat's idle clock and the idle
/// notifications created for that seat.
pub(crate) fn note_seat_activity(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    now: std::time::Instant,
) {
    if !state.seats.contains(seat) {
        // A removed seat: write nothing (not even the tombstone).
        return;
    }
    state.last_input_activity = Some(now);
    state.seats[seat].note_real_input(now);
    crate::wayland_objects::ext_idle_notification_v1::on_activity(state, dispatcher, seat, now);
    // A remote user (ext-transient-seat) is a user of this session: seat0's
    // idle clients (swayidle binds seat0) must not lock or blank under them.
    if seat != SeatId::SEAT0 && state.seats[seat].origin() == SeatOrigin::Transient {
        state.seats.seat0.note_real_input(now);
        crate::wayland_objects::ext_idle_notification_v1::on_activity(
            state,
            dispatcher,
            SeatId::SEAT0,
            now,
        );
    }
    crate::idle_policy::on_activity(state, dispatcher, now);
    for (output_id, output) in state.outputs.iter() {
        if output.drr_stepped_down
            && matches!(output.backend, crate::state::OutputBackend::Drm { .. })
            && output.enabled
            && output.powered
        {
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(output_id),
                crate::scheduler::OutputSchedulerAction::NoteActivity,
            );
        }
    }
}

/// A pointer device of `seat` went away. When it was the last pointer of the seat,
/// the pointer focus of a seat other than seat0 is cleared so the client gets `wl_pointer.leave`.
/// Returns whether the seat now has no pointer.
pub(crate) fn pointer_device_removed(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
) -> bool {
    let seat_state = &mut state.seats[seat];
    seat_state.pointer_devices = seat_state.pointer_devices.saturating_sub(1);
    if seat_state.has_pointer() {
        return false;
    }
    // seat0 keeps its focus: single-seat setups (and tests) run it without a pointer.
    if seat != SeatId::SEAT0 {
        crate::seat::clear_pointer_focus(state, dispatcher, seat);
    }
    true
}

/// A virtual pointer of `seat` appeared or went away. When that changes
/// whether the seat has a pointer, repaint around its pointer so its cursor
/// (drawn from Phase 12 on) appears or disappears at once.
pub(crate) fn note_virtual_pointer(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    added: bool,
) {
    if !state.seats.contains(seat) {
        return;
    }
    let seat_state = &mut state.seats[seat];
    let had_pointer = seat_state.virtual_pointers > 0;
    seat_state.virtual_pointers = if added {
        seat_state.virtual_pointers.saturating_add(1)
    } else {
        seat_state.virtual_pointers.saturating_sub(1)
    };
    if (seat_state.virtual_pointers > 0) != had_pointer {
        let position = seat_state.pointer_position();
        if seat != SeatId::SEAT0 && !seat_state.has_pointer() {
            crate::seat::clear_pointer_focus(state, dispatcher, seat);
        }
        if seat == SeatId::SEAT0 {
            request_cursor_outputs_for_points(state, [position], dispatcher);
        } else {
            request_outputs_for_points(state, [position], dispatcher);
        }
    }
}

/// Who made a seat. A config reload removes `Config` seats that left the config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatOrigin {
    Default,
    Config,
    Ipc,
    Transient,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateSeatError {
    /// Empty, longer than 32 bytes, or a byte outside `[A-Za-z0-9_-]`.
    InvalidName,
    /// A live seat already has this name.
    NameTaken,
}

pub(crate) fn validate_seat_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

impl Seats {
    fn live_transient_owners(&self) -> impl Iterator<Item = TransientSeatOwner> + '_ {
        self.transient_owners
            .iter()
            .filter(|(seat, _)| self.contains(**seat))
            .map(|(_, owner)| *owner)
    }

    /// Live transient seats over every client and EIS session.
    pub(crate) fn transient_count(&self) -> usize {
        self.live_transient_owners().count()
    }

    /// Live transient seats `client` holds.
    pub(crate) fn transient_count_for(&self, client: crate::clients::ClientId) -> usize {
        self.live_transient_owners()
            .filter(|owner| *owner == TransientSeatOwner::Wayland(client))
            .count()
    }

    /// Client that created transient seat `seat`.
    pub(crate) fn transient_owner(&self, seat: SeatId) -> Option<crate::clients::ClientId> {
        match self.transient_owners.get(&seat).copied() {
            Some(TransientSeatOwner::Wayland(client)) => Some(client),
            _ => None,
        }
    }

    fn next_transient_name(&mut self) -> String {
        let number = self.next_transient;
        self.next_transient = self.next_transient.wrapping_add(1).max(1);
        format!("{TRANSIENT_SEAT_PREFIX}{number}")
    }

    /// Add a live seat built by `make` from its new id and the shared serial counter.
    pub(crate) fn insert(
        &mut self,
        make: impl FnOnce(SeatId, Rc<Cell<u32>>) -> SeatState,
    ) -> SeatId {
        let id = SeatId(self.next_id);
        self.next_id += 1;
        let seat = make(id, Rc::clone(&self.serial));
        self.others.insert(id, seat);
        id
    }

    /// Move a live seat to `retired`. seat0 is never retired.
    pub(crate) fn retire(&mut self, id: SeatId) -> bool {
        if id == SeatId::SEAT0 {
            return false;
        }
        match self.others.remove(&id) {
            Some(seat) => {
                self.retired.insert(id, seat);
                self.purge_order.push_back(id);
                true
            }
            None => false,
        }
    }

    /// Drop the oldest retired seat. Runs from `ClientManagerAction::PurgeRetiredSeats`,
    /// after the events queued before that seat's removal. One action per
    /// removal, so a seat removed later keeps its state for its own events.
    pub(crate) fn purge_retired(&mut self) {
        if let Some(id) = self.purge_order.pop_front() {
            self.retired.remove(&id);
        }
    }
}

/// Create a seat and advertise its `wl_seat` global.
pub(crate) fn create_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    name: &str,
    origin: SeatOrigin,
) -> Result<SeatId, CreateSeatError> {
    if !validate_seat_name(name) {
        return Err(CreateSeatError::InvalidName);
    }
    if state.seats.by_name(name).is_some() {
        return Err(CreateSeatError::NameTaken);
    }
    let keyboard = state.xkb.create_keyboard_state();
    let id = state
        .seats
        .insert(|id, serial| SeatState::new(id, name.to_string(), serial, keyboard));
    // The new pointer starts at the center of seat0's current output.
    let start = state
        .active_output_id()
        .and_then(|output_id| state.output_bounds(output_id))
        .map(|bounds| {
            (
                f64::from(bounds.x) + f64::from(bounds.width) / 2.0,
                f64::from(bounds.y) + f64::from(bounds.height) / 2.0,
            )
        })
        .unwrap_or((0.0, 0.0));
    let general = state.config.general.clone();
    {
        let seat = &mut state.seats[id];
        seat.set_origin(origin);
        let _ = seat.set_cursor_theme_with_palette(
            general.cursor_theme,
            general.cursor_size,
            general.shell_theme_preset.to_cursor_palette(),
        );
        seat.pointer_pos = start;
    }
    let global = if origin == SeatOrigin::Transient {
        crate::wayland_objects::wl_seat::WlSeatGlobal::for_transient_seat(id)
    } else {
        crate::wayland_objects::wl_seat::WlSeatGlobal::for_seat(id)
    };
    let (interface, version) = global.interface();
    let global_name = state.insert_global(global);
    state.seats[id].set_global(Some(global_name));
    dispatcher.dispatch(ClientManagerAction::RegistryGlobalAdded {
        name: global_name.as_u32(),
        interface: interface.to_string(),
        version,
    });
    if state.session_lock.input_gated() {
        // A seat created while locked focuses the lock surface at once.
        crate::input::focus::refresh_scene_focus(state, dispatcher, id);
    }
    log::info!("created seat {name} ({id:?}, {origin:?})");
    Ok(id)
}

/// Remove a seat (never seat0). Returns `false` when there is nothing to remove.
pub(crate) fn remove_seat(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) -> bool {
    if seat == SeatId::SEAT0 || !state.seats.contains(seat) {
        return false;
    }
    let inputs: Vec<InputId> = state
        .inputs
        .iter()
        .filter(|(_, input)| input.seat() == seat)
        .map(|(id, _)| id)
        .collect();
    for input in inputs {
        move_input_to_seat(state, dispatcher, input, SeatId::SEAT0);
    }
    log::info!("removing seat {} ({seat:?})", state.seats[seat].name());
    // Devices went back through seat0 above.
    // From here on, focus normalization yields None for this seat.
    state.seats[seat].retiring = true;
    crate::input::gesture::abort_owned_swipe(state, dispatcher, seat);
    crate::input::gesture::cancel_pointer_gesture(
        state,
        dispatcher,
        seat,
        crate::seat::monotonic_time_msec(),
    );
    // Keys, buttons, drag, popup grab, interactive grab, pointer lock and
    // confine, keyboard and pointer focus (which also leaves text inputs).
    crate::seat::release_seat_input(state, dispatcher, seat);
    // Clipboard and primary selection: cancel the sources, publish "none".
    let serial = state.seats[seat].next_serial();
    if let Some(previous) = state.seats[seat].replace_selection_source(None, serial) {
        previous.cancelled(dispatcher);
    }
    state.seats[seat].publish_clipboard_selection(dispatcher, None);
    let serial = state.seats[seat].next_serial();
    if let Some(previous) = state.seats[seat].replace_primary_selection_source(None, serial) {
        previous.cancelled(dispatcher);
    }
    state.seats[seat].publish_primary_selection(dispatcher, None);
    // Data-control devices of this seat get `finished`.
    let mut clients: BTreeSet<ClientId> = BTreeSet::new();
    clients.extend(state.seats[seat].data_control_client_ids());
    clients.extend(state.seats[seat].ext_data_control_client_ids());
    for client_id in clients {
        dispatcher.dispatch_to(client_id, ClientAction::FinishSeatDataControlDevices { seat });
    }
    // Its input method becomes unavailable: release the keyboard grab and the
    // popups, then tell the input method client.
    crate::input::ime::release_keyboard_grab(state, dispatcher, seat, None);
    crate::input::ime::retire_input_method_popups(state, dispatcher, seat, None);
    if let Some(input_method) = state.seats[seat].ime.input_method() {
        state.seats[seat].ime.clear_input_method();
        dispatcher.dispatch_to(
            input_method.client_id(),
            ClientAction::InputMethodUnavailable { input_method },
        );
    }
    // Idle notifications of this seat never fire again.
    crate::wayland_objects::ext_idle_notification_v1::retire_seat(state, dispatcher, seat);
    // Its cursor disappears.
    let position = state.seats[seat].pointer_position();
    request_outputs_for_points(state, [position], dispatcher);
    if let Some(name) = state.seats[seat].global() {
        let _ = state.remove_global(name);
        dispatcher.dispatch(ClientManagerAction::RegistryGlobalRemoved { name: name.as_u32() });
    }
    let drm_ids: Vec<_> = state.drm.iter().map(|(id, _)| id).collect();
    for drm_id in drm_ids {
        state.drm.get_mut(drm_id).forget_seat_cursor(seat);
    }
    state.seats.retire(seat);
    dispatcher.dispatch(ClientManagerAction::PurgeRetiredSeats);
    crate::capture::sync_activated_from_keyboard_focus(state, dispatcher);
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::FOCUSED_WINDOW | crate::ipc::TopicMask::WORKSPACES,
    );
    true
}

fn create_transient_seat_for(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    owner: TransientSeatOwner,
) -> Result<SeatId, TransientSeatDenied> {
    if state.seats.transient_count() >= MAX_TRANSIENT_SEATS {
        return Err(TransientSeatDenied::GlobalLimit);
    }
    let name = state.seats.next_transient_name();
    let seat = create_seat(state, dispatcher, &name, SeatOrigin::Transient)
        .map_err(TransientSeatDenied::Create)?;
    state.seats.transient_owners.insert(seat, owner);
    Ok(seat)
}

fn remove_transient_seat_matching(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    matches_owner: impl FnOnce(&TransientSeatOwner) -> bool,
) -> bool {
    let Some(owner) = state.seats.transient_owners.get(&seat) else {
        return false;
    };
    if !matches_owner(owner) {
        return false;
    }
    state.seats.transient_owners.remove(&seat);
    remove_seat(state, dispatcher, seat)
}

/// ext-transient-seat `create`: a new seat `transient-<n>` owned by `client`.
/// It has no device; virtual pointers and keyboards bound to its `wl_seat`
/// drive it.
pub(crate) fn create_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    client: ClientId,
) -> Result<SeatId, TransientSeatDenied> {
    if state.seats.transient_count_for(client) >= MAX_TRANSIENT_SEATS_PER_CLIENT {
        return Err(TransientSeatDenied::ClientLimit);
    }
    create_transient_seat_for(state, dispatcher, TransientSeatOwner::Wayland(client))
}

/// ext-transient-seat `destroy` or client disconnect. Removes `seat` only when
/// it is a transient seat made by `create_transient_seat`; returns whether a
/// seat was removed.
pub(crate) fn remove_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
) -> bool {
    remove_transient_seat_matching(state, dispatcher, seat, |owner| {
        matches!(owner, TransientSeatOwner::Wayland(_))
    })
}

/// Create a `SeatOrigin::Transient` seat owned by an EIS session, sharing the
/// `MAX_TRANSIENT_SEATS` cap with Wayland transient seats.
pub(crate) fn create_eis_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    eis_session_id: u64,
) -> Result<SeatId, TransientSeatDenied> {
    create_transient_seat_for(state, dispatcher, TransientSeatOwner::Eis(eis_session_id))
}

/// Remove a transient seat only when it was created by `create_eis_transient_seat`.
pub(crate) fn remove_eis_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
) -> bool {
    remove_transient_seat_matching(state, dispatcher, seat, |owner| {
        matches!(owner, TransientSeatOwner::Eis(_))
    })
}

/// Seat name a device should be on: an IPC override, else its `[[seat]]`
/// rule, else seat0.
fn wanted_seat_name(state: &State, info: &InputDeviceInfo) -> (String, SeatOrigin) {
    let key = (info.sysname.clone(), info.name.clone());
    match state.seats.device_overrides.get(&key) {
        Some(name) => (name.clone(), SeatOrigin::Ipc),
        None => (state.config.seat_name_for_device(info).to_string(), SeatOrigin::Config),
    }
}

/// Seat for a device that just appeared. A missing seat is created (origin
/// `Ipc` for an override, `Config` for a rule).
pub(crate) fn seat_for_device(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    info: &InputDeviceInfo,
) -> SeatId {
    let (name, origin) = wanted_seat_name(state, info);
    if let Some(seat) = state.seats.by_name(&name) {
        // A transient seat never gets a physical device.
        if state.seats[seat].origin() == SeatOrigin::Transient {
            return SeatId::SEAT0;
        }
        return seat;
    }
    create_seat(state, dispatcher, &name, origin).unwrap_or(SeatId::SEAT0)
}

/// Move one device to `seat`. Keys and buttons held on the old seat are
/// released (tema tracks pressed keys per seat, not per device).
pub(crate) fn move_input_to_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    input: InputId,
    seat: SeatId,
) {
    let Some((old, pointer)) = state
        .inputs
        .try_get(input)
        .map(|input| (input.seat(), input.has_pointer()))
    else {
        return;
    };
    if old == seat
        || !state.seats.contains(seat)
        || state.seats[seat].origin() == SeatOrigin::Transient
    {
        return;
    }
    if state.seats.contains(old) {
        crate::seat::release_pressed_input(state, dispatcher, old);
    }
    if pointer {
        if state.seats.contains(old) {
            pointer_device_removed(state, dispatcher, old);
            let position = state.seats[old].pointer_position();
            if old == SeatId::SEAT0 {
                request_cursor_outputs_for_points(state, [position], dispatcher);
            } else {
                request_outputs_for_points(state, [position], dispatcher);
            }
        }
        state.seats[seat].pointer_devices += 1;
        let position = state.seats[seat].pointer_position();
        if seat == SeatId::SEAT0 {
            request_cursor_outputs_for_points(state, [position], dispatcher);
        } else {
            request_outputs_for_points(state, [position], dispatcher);
        }
    }
    if let Some(input) = state.inputs.try_get_mut(input) {
        input.set_seat(seat);
    }
    log::info!("input device moved to seat {}", state.seats[seat].name());
    crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::KEYBOARD_STATE);
}

/// Inputs that `device` names: an exact sysname, else every device whose
/// libinput name equals it.
pub(crate) fn inputs_named(state: &State, device: &str) -> Vec<InputId> {
    let by_sysname: Vec<InputId> = state
        .inputs
        .iter()
        .filter(|(_, input)| input.info().sysname == device)
        .map(|(id, _)| id)
        .collect();
    if !by_sysname.is_empty() {
        return by_sysname;
    }
    state
        .inputs
        .iter()
        .filter(|(_, input)| input.info().name == device)
        .map(|(id, _)| id)
        .collect()
}

/// IPC `move_device`: checks only, no change. Same errors as `move_device_by_name`.
pub(crate) fn check_move_device(state: &State, device: &str, seat: &str) -> Result<(), String> {
    if is_reserved_seat_name(seat)
        || state
            .seats
            .by_name(seat)
            .is_some_and(|id| state.seats[id].origin() == SeatOrigin::Transient)
    {
        return Err(format!(
            "cannot move devices to `{seat}`: names starting with `{TRANSIENT_SEAT_PREFIX}` belong to transient seats"
        ));
    }
    if inputs_named(state, device).is_empty() {
        return Err(format!("no input device `{device}`"));
    }
    if state.seats.by_name(seat).is_none() && !validate_seat_name(seat) {
        return Err(format!("invalid seat name `{seat}`"));
    }
    Ok(())
}

/// IPC `move_device`. An unknown seat name creates that seat (origin `Ipc`).
pub(crate) fn move_device_by_name(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    device: &str,
    seat: &str,
) -> Result<(), String> {
    check_move_device(state, device, seat)?;
    let seat = match state.seats.by_name(seat) {
        Some(seat) => seat,
        None => create_seat(state, dispatcher, seat, SeatOrigin::Ipc)
            .map_err(|error| format!("cannot create seat `{seat}`: {error:?}"))?,
    };
    let seat_name = state.seats[seat].name().to_string();
    for input in inputs_named(state, device) {
        if let Some(info) = state
            .inputs
            .try_get(input)
            .map(|input| input.info().clone())
        {
            // Remembered across re-open and unrelated reloads (Phase 11).
            state
                .seats
                .device_overrides
                .insert((info.sysname, info.name), seat_name.clone());
        }
        move_input_to_seat(state, dispatcher, input, seat);
    }
    Ok(())
}

/// Startup and reload: create configured seats, re-match every device,
/// remove `Config` seats the config no longer names. `seat_rules_changed`
/// is true when `[[seat]]` differs from the previous config; then the IPC
/// overrides are dropped and the config wins.
pub(crate) fn apply_seat_config(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat_rules_changed: bool,
) {
    if seat_rules_changed {
        state.seats.device_overrides.clear();
    }
    let wanted = state.config.configured_seat_names();
    for name in &wanted {
        match state.seats.by_name(name) {
            // A seat made by IPC under a name the config now lists becomes a
            // config seat (a later config without it removes it).
            Some(seat) => {
                if state.seats[seat].origin() == SeatOrigin::Ipc {
                    state.seats[seat].set_origin(SeatOrigin::Config);
                }
            }
            None => {
                if let Err(error) = create_seat(state, dispatcher, name, SeatOrigin::Config) {
                    log::warn!("cannot create configured seat {name}: {error:?}");
                }
            }
        }
    }
    let inputs: Vec<(InputId, (String, SeatOrigin))> = state
        .inputs
        .iter()
        .map(|(id, input)| (id, wanted_seat_name(state, input.info())))
        .collect();
    for (input, (name, origin)) in inputs {
        let seat = match state.seats.by_name(&name) {
            // A transient seat never gets a physical device.
            Some(seat) if state.seats[seat].origin() == SeatOrigin::Transient => SeatId::SEAT0,
            Some(seat) => seat,
            None => create_seat(state, dispatcher, &name, origin).unwrap_or(SeatId::SEAT0),
        };
        move_input_to_seat(state, dispatcher, input, seat);
    }
    let stale: Vec<SeatId> = state
        .seats
        .ids()
        .into_iter()
        .filter(|seat| {
            state.seats[*seat].origin() == SeatOrigin::Config
                && !wanted.iter().any(|name| name == state.seats[*seat].name())
        })
        .collect();
    for seat in stale {
        remove_seat(state, dispatcher, seat);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat0_is_live_named_and_indexable() {
        let seats = Seats::new(
            crate::xkb::Xkb::new().create_keyboard_state(),
            crate::xkb::Xkb::new().create_keyboard_state(),
        );
        assert!(seats.contains(SeatId::SEAT0));
        assert_eq!(seats.ids(), vec![SeatId::SEAT0]);
        assert_eq!(seats.len(), 1);
        assert_eq!(seats[SeatId::SEAT0].name(), SEAT0_NAME);
        assert_eq!(seats[SeatId::SEAT0].id(), SeatId::SEAT0);
        assert_eq!(seats.by_name("seat0"), Some(SeatId::SEAT0));
        assert_eq!(seats.by_name("seat1"), None);
        assert!(!seats.contains(SeatId(7)));
        assert!(seats.get(SeatId(7)).is_none());
        assert_eq!(seats.iter().map(|(id, _)| id).collect::<Vec<_>>(), vec![SeatId::SEAT0]);
    }

    #[test]
    fn a_dead_id_indexes_the_tombstone_instead_of_panicking() {
        let seats = Seats::new(
            crate::xkb::Xkb::new().create_keyboard_state(),
            crate::xkb::Xkb::new().create_keyboard_state(),
        );
        assert!(seats.tombstone_is_pristine());
        assert_eq!(seats[SeatId(7)].id(), SeatId::TOMBSTONE);
        assert!(!seats.tombstone_untouched());
        assert!(!seats.contains(SeatId::TOMBSTONE));
        assert_eq!(seats.ids(), vec![SeatId::SEAT0]);
    }

    #[test]
    fn the_seat_less_serial_uses_the_shared_counter() {
        let mut seats = Seats::new(
            crate::xkb::Xkb::new().create_keyboard_state(),
            crate::xkb::Xkb::new().create_keyboard_state(),
        );
        let a = seats.seat0.next_serial();
        let b = seats.next_serial();
        let c = seats.seat0.next_serial();
        assert!(a < b && b < c, "{a} {b} {c}");
    }

    #[test]
    fn seats_sharing_the_counter_never_repeat_a_serial() {
        let mut seats = Seats::new(
            crate::xkb::Xkb::new().create_keyboard_state(),
            crate::xkb::Xkb::new().create_keyboard_state(),
        );
        let mut other = SeatState::new(
            SeatId(1),
            "other".to_string(),
            seats.serial_counter(),
            crate::xkb::Xkb::new().create_keyboard_state(),
        );
        let a = seats.seat0.next_serial();
        let b = other.next_serial();
        let c = seats.seat0.next_serial();
        assert!(a < b && b < c, "{a} {b} {c}");
    }

    use crate::{
        input::SurfaceFocus, protocol_generated::WlSurfaceId, test_support::state_for_tests,
        wayland_objects::wl_surface::WlSurface,
    };

    fn insert_root(state: &mut State, raw: u32) -> Resolved<WlSurfaceId> {
        let oid =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), oid);
        state.register_root_surface(surface);
        crate::test_support::insert_window(state, surface);
        surface
    }

    #[test]
    fn create_seat_adds_a_live_named_seat_and_a_global() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let id = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        assert_eq!(state.seats.by_name("seat1"), Some(id));
        assert_eq!(state.seats.ids(), vec![SeatId::SEAT0, id]);
        assert!(state.seats[id].global().is_some());
        assert_eq!(
            state
                .globals
                .iter()
                .filter(|(_, g)| g.interface().0 == "wl_seat")
                .count(),
            2
        );
        assert_eq!(
            d.test_count_queued_action::<ClientManagerAction>(|a| matches!(
                a,
                ClientManagerAction::RegistryGlobalAdded { interface, .. } if interface == "wl_seat"
            )),
            1
        );
    }

    #[test]
    fn create_seat_rejects_bad_and_taken_names() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let long = "x".repeat(33);
        assert_eq!(
            create_seat(&mut state, &mut d, "", SeatOrigin::Ipc),
            Err(CreateSeatError::InvalidName)
        );
        assert_eq!(
            create_seat(&mut state, &mut d, "a b", SeatOrigin::Ipc),
            Err(CreateSeatError::InvalidName)
        );
        assert_eq!(
            create_seat(&mut state, &mut d, &long, SeatOrigin::Ipc),
            Err(CreateSeatError::InvalidName)
        );
        assert_eq!(
            create_seat(&mut state, &mut d, "seat0", SeatOrigin::Ipc),
            Err(CreateSeatError::NameTaken)
        );
        create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        assert_eq!(
            create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc),
            Err(CreateSeatError::NameTaken)
        );
    }

    #[test]
    fn remove_seat_withdraws_the_global_and_keeps_state_until_purged() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let id = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        assert!(remove_seat(&mut state, &mut d, id));
        assert!(!state.seats.contains(id));
        assert!(state.seats.get(id).is_some());
        let removed = d.test_queued_positions::<ClientManagerAction>(|a| {
            matches!(a, ClientManagerAction::RegistryGlobalRemoved { .. })
        });
        let purged = d.test_queued_positions::<ClientManagerAction>(|a| {
            matches!(a, ClientManagerAction::PurgeRetiredSeats)
        });
        assert_eq!(removed.len(), 1);
        assert_eq!(purged.len(), 1);
        assert!(removed[0] < purged[0]);
        state.seats.purge_retired();
        assert!(state.seats.get(id).is_none());
    }

    #[test]
    fn purging_drops_retired_seats_one_at_a_time_in_removal_order() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let a = create_seat(&mut state, &mut d, "a", SeatOrigin::Ipc).unwrap();
        let b = create_seat(&mut state, &mut d, "b", SeatOrigin::Ipc).unwrap();
        assert!(remove_seat(&mut state, &mut d, a));
        assert!(remove_seat(&mut state, &mut d, b));
        state.seats.purge_retired();
        assert!(state.seats.get(a).is_none());
        assert!(state.seats.get(b).is_some());
        state.seats.purge_retired();
        assert!(state.seats.get(b).is_none());
        state.seats.purge_retired();
        assert!(state.seats.tombstone_is_pristine());
    }

    #[test]
    fn remove_seat_refuses_seat0_and_unknown_ids() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        assert!(!remove_seat(&mut state, &mut d, SeatId::SEAT0));
        assert!(!remove_seat(&mut state, &mut d, SeatId::from_raw(7)));
        assert!(state.seats.contains(SeatId::SEAT0));
    }

    #[test]
    fn remove_seat_clears_keyboard_focus() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let seat1 = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        let root = insert_root(&mut state, 91);
        let window = state.window_for_root(root).unwrap();
        crate::input::focus::set_keyboard_focus(
            &mut state,
            &mut d,
            seat1,
            Some(SurfaceFocus::new(root)),
        );
        assert!(state.seats[seat1].keyboard_focus().is_some());
        assert!(state.window_focused_by_any_seat(window));
        assert!(remove_seat(&mut state, &mut d, seat1));
        assert!(state.seats.get(seat1).unwrap().keyboard_focus().is_none());
        assert!(!state.window_focused_by_any_seat(window));
    }

    #[test]
    fn a_new_seat_shares_the_serial_counter() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let id = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        let a = state.seats.seat0.next_serial();
        let b = state.seats[id].next_serial();
        assert!(b > a, "{a} {b}");
    }

    #[test]
    fn requests_on_objects_of_a_removed_seat_do_not_panic() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let seat1 = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        assert!(remove_seat(&mut state, &mut d, seat1));
        state.seats.purge_retired();
        let position0 = state.seats.seat0.pointer_position();
        let focus0 = state.seats.seat0.keyboard_focus().is_some();
        crate::seat::handle_keyboard_key(&mut state, &mut d, seat1, 30, 1, 1);
        crate::seat::handle_pointer_motion(&mut state, &mut d, seat1, 5.0, 5.0, 5.0, 5.0, 1, 1000);
        crate::seat::handle_pointer_button(&mut state, &mut d, seat1, 0x110, 1, 2);
        crate::input::focus::set_keyboard_focus(&mut state, &mut d, seat1, None);
        crate::seat::cancel_active_drag(&mut state, &mut d, seat1, None);
        crate::input::pointer_lock::maybe_activate_pointer_lock(&mut state, &mut d, seat1);
        note_seat_activity(&mut state, &mut d, seat1, std::time::Instant::now());
        crate::seat::handle_pointer_scroll(
            &mut state,
            &mut d,
            seat1,
            crate::seat::PointerScrollFrame {
                time: crate::seat::InputTime::from_msec(1),
                source: crate::seat::PointerScrollSource::Wheel,
                vertical: Some(crate::seat::PointerAxisChange::Stop),
                horizontal: None,
            },
        );
        crate::seat::handle_pointer_motion_absolute(&mut state, &mut d, seat1, 5.0, 5.0, 1);
        crate::input::refresh_pointer_focus_at(
            &mut state,
            &mut d,
            seat1,
            crate::seat::InputTime::from_msec(1),
            true,
        );
        crate::input::pointer_confine::maybe_activate_pointer_confine(&mut state, &mut d, seat1);
        note_virtual_pointer(&mut state, &mut d, seat1, true);
        // Every call above returned before indexing the dead seat at all.
        assert!(state.seats.tombstone_untouched());
        assert_eq!(state.seats.seat0.pointer_position(), position0);
        assert_eq!(state.seats.seat0.keyboard_focus().is_some(), focus0);
        assert!(state.seats.tombstone_is_pristine());
    }

    #[test]
    fn seat_lookups_and_interaction_requests_refuse_a_removed_seat() {
        use crate::{
            clients::Client,
            protocol_generated::{WlKeyboardId, WlPointerId, XdgToplevelId},
            wayland_objects::{wl_keyboard::WlKeyboard, wl_pointer::WlPointer, wl_seat::WlSeat},
        };
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (wl_seat, _) =
            client.insert_object(&mut state, WlSeat::new_on(WlSeatId::from(3), SeatId::TOMBSTONE));
        let (pointer, _) = client.insert_object(
            &mut state,
            WlPointer::new(WlPointerId::from(4), 9).on_seat(SeatId::TOMBSTONE),
        );
        let (keyboard, _) = client.insert_object(
            &mut state,
            WlKeyboard::new(WlKeyboardId::from(5)).on_seat(SeatId::TOMBSTONE),
        );
        assert_eq!(seat_of_wl_seat(&state, wl_seat), None);
        assert_eq!(seat_of_wl_pointer(&state, pointer), None);
        assert_eq!(seat_of_wl_keyboard(&state, keyboard), None);
        assert!(state.seats.tombstone_untouched());

        let client_id = ClientId::from_raw(1);
        let surface = Resolved::new(client_id, WlSurfaceId::from(6), ObjectId::from(6usize));
        let toplevel = Resolved::new(client_id, XdgToplevelId::from(7), ObjectId::from(7usize));
        let mode = crate::window::ToplevelDecorationMode::ClientSide;
        assert!(!crate::input::interaction::request_toplevel_move(
            &mut state,
            &mut d,
            SeatId::TOMBSTONE,
            client_id,
            surface,
            1,
            surface,
            toplevel,
            mode,
            false,
            false,
        ));
        assert!(!crate::input::interaction::request_toplevel_resize(
            &mut state,
            &mut d,
            SeatId::TOMBSTONE,
            client_id,
            surface,
            1,
            surface,
            toplevel,
            mode,
            crate::window::InteractiveSizeConstraints::new(None, None),
            false,
            false,
            1,
        ));
        assert!(state.seats.tombstone_is_pristine());
    }

    use crate::config::{DeviceMatch, SeatConfig};

    fn info(name: &str, sysname: &str) -> InputDeviceInfo {
        InputDeviceInfo { name: name.into(), sysname: sysname.into(), id_path: None }
    }

    fn mouse(state: &mut State, seat: SeatId) -> InputId {
        state.inputs.insert(crate::libinput::Input::test_new(
            info("Mouse", "event3"),
            true,
            false,
            seat,
        ))
    }

    fn sysname_rule(name: &str, sysname: &str) -> Vec<SeatConfig> {
        vec![SeatConfig {
            name: name.into(),
            devices: vec![DeviceMatch { name: None, sysname: Some(sysname.into()), id_path: None }],
        }]
    }

    #[test]
    fn apply_seat_config_creates_and_removes_config_seats() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        state.config.seats = vec![SeatConfig { name: "seat1".into(), devices: vec![] }];
        apply_seat_config(&mut state, &mut d, true);
        let seat1 = state.seats.by_name("seat1").expect("created from config");
        assert_eq!(state.seats[seat1].origin(), SeatOrigin::Config);
        state.config.seats = vec![];
        apply_seat_config(&mut state, &mut d, true);
        assert_eq!(state.seats.by_name("seat1"), None);
    }

    #[test]
    fn apply_seat_config_keeps_ipc_seats() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Ipc).unwrap();
        apply_seat_config(&mut state, &mut d, true);
        assert_eq!(state.seats.by_name("desk"), Some(desk));
    }

    #[test]
    fn a_config_name_adopts_an_ipc_seat() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Ipc).unwrap();
        state.config.seats = vec![SeatConfig { name: "desk".into(), devices: vec![] }];
        apply_seat_config(&mut state, &mut d, true);
        assert_eq!(state.seats.by_name("desk"), Some(desk));
        assert_eq!(state.seats[desk].origin(), SeatOrigin::Config);
    }

    #[test]
    fn rules_move_a_device_and_count_its_pointer() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let input = mouse(&mut state, SeatId::SEAT0);
        state.seats[SeatId::SEAT0].pointer_devices = 1;
        state.config.seats = sysname_rule("seat1", "event3");
        apply_seat_config(&mut state, &mut d, true);
        let seat1 = state.seats.by_name("seat1").expect("seat1");
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), seat1);
        assert_eq!(state.seats[seat1].pointer_devices, 1);
        assert_eq!(state.seats[SeatId::SEAT0].pointer_devices, 0);
    }

    fn focus_seat_pointer_on_a_surface(state: &mut State, seat: SeatId) {
        use crate::{
            clients::Client,
            input::{SurfaceFocus, SurfaceFocusPick, SurfaceRect},
            protocol_generated::WlSurfaceId,
            wayland_objects::wl_surface::WlSurface,
        };
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (surface, _) = client
            .insert_object(state, WlSurface::new(WlSurfaceId::from(8), ClientId::from_raw(1), 6));
        state.seats[seat].pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(surface),
            rect: SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
        });
    }

    fn pointer_leaves(d: &Dispatcher) -> usize {
        d.test_count_queued_action::<crate::clients::ClientAction>(|action| {
            matches!(
                action,
                crate::clients::ClientAction::SeatEvent {
                    event: crate::seat::SeatClientEvent::PointerLeave { .. },
                    ..
                }
            )
        })
    }

    #[test]
    fn losing_the_last_pointer_device_clears_the_pointer_focus() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let seat1 = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        let input = mouse(&mut state, seat1);
        state.seats[seat1].pointer_devices = 2;
        focus_seat_pointer_on_a_surface(&mut state, seat1);

        // One of two pointers leaving keeps the focus.
        move_input_to_seat(&mut state, &mut d, input, SeatId::SEAT0);
        assert!(state.seats[seat1].pointer_focus.is_some());
        assert_eq!(pointer_leaves(&d), 0);

        // The last one clears it and the client sees the leave.
        assert!(pointer_device_removed(&mut state, &mut d, seat1));
        assert!(state.seats[seat1].pointer_focus.is_none());
        assert_eq!(pointer_leaves(&d), 1);
    }

    #[test]
    fn moving_the_last_pointer_away_sends_a_leave() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let seat1 = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        let input = mouse(&mut state, seat1);
        state.seats[seat1].pointer_devices = 1;
        focus_seat_pointer_on_a_surface(&mut state, seat1);
        move_input_to_seat(&mut state, &mut d, input, SeatId::SEAT0);
        assert!(state.seats[seat1].pointer_focus.is_none());
        assert_eq!(pointer_leaves(&d), 1);
    }

    #[test]
    fn destroying_the_last_virtual_pointer_clears_the_pointer_focus() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let seat1 = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        note_virtual_pointer(&mut state, &mut d, seat1, true);
        focus_seat_pointer_on_a_surface(&mut state, seat1);
        note_virtual_pointer(&mut state, &mut d, seat1, false);
        assert!(state.seats[seat1].pointer_focus.is_none());
        assert_eq!(pointer_leaves(&d), 1);
    }

    #[test]
    fn seat0_keeps_its_pointer_focus_when_its_last_device_goes_away() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        state.seats[SeatId::SEAT0].pointer_devices = 1;
        focus_seat_pointer_on_a_surface(&mut state, SeatId::SEAT0);
        assert!(pointer_device_removed(&mut state, &mut d, SeatId::SEAT0));
        assert!(state.seats[SeatId::SEAT0].pointer_focus.is_some());
        note_virtual_pointer(&mut state, &mut d, SeatId::SEAT0, true);
        note_virtual_pointer(&mut state, &mut d, SeatId::SEAT0, false);
        assert!(state.seats[SeatId::SEAT0].pointer_focus.is_some());
        assert_eq!(pointer_leaves(&d), 0);
    }

    #[test]
    fn remove_seat_moves_its_devices_to_seat0() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let seat1 = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        let input = mouse(&mut state, seat1);
        state.seats[seat1].pointer_devices = 1;
        assert!(remove_seat(&mut state, &mut d, seat1));
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), SeatId::SEAT0);
        assert_eq!(state.seats[SeatId::SEAT0].pointer_devices, 1);
        assert_eq!(state.seats.get(seat1).unwrap().pointer_devices, 0);
    }

    #[test]
    fn moving_a_device_releases_keys_held_on_the_old_seat() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let seat1 = create_seat(&mut state, &mut d, "seat1", SeatOrigin::Ipc).unwrap();
        let input = mouse(&mut state, SeatId::SEAT0);
        crate::seat::handle_keyboard_key(&mut state, &mut d, SeatId::SEAT0, 30, 1, 10);
        assert!(!state.seats[SeatId::SEAT0]
            .keyboard
            .pressed_keys()
            .0
            .is_empty());
        move_input_to_seat(&mut state, &mut d, input, seat1);
        assert!(state.seats[SeatId::SEAT0]
            .keyboard
            .pressed_keys()
            .0
            .is_empty());
    }

    #[test]
    fn an_ipc_move_survives_a_reopen_and_an_unrelated_reload() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Ipc).unwrap();
        let input = mouse(&mut state, SeatId::SEAT0);
        move_device_by_name(&mut state, &mut d, "event3", "desk").unwrap();
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), desk);
        // A re-open: the device goes away and comes back on seat0.
        state.inputs.remove(input);
        assert_eq!(seat_for_device(&mut state, &mut d, &info("Mouse", "event3")), desk);
        let input = mouse(&mut state, SeatId::SEAT0);
        apply_seat_config(&mut state, &mut d, false);
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), desk);
    }

    #[test]
    fn a_seat_rule_change_drops_ipc_overrides() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Ipc).unwrap();
        let input = mouse(&mut state, SeatId::SEAT0);
        state
            .seats
            .device_overrides
            .insert(("event3".into(), "Mouse".into()), "desk".into());
        apply_seat_config(&mut state, &mut d, false);
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), desk);
        state.config.seats = sysname_rule("seat1", "event3");
        apply_seat_config(&mut state, &mut d, true);
        assert!(state.seats.device_overrides.is_empty());
        let seat1 = state.seats.by_name("seat1").expect("seat1");
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), seat1);
    }

    #[test]
    fn move_device_moves_and_remembers() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let input = mouse(&mut state, SeatId::SEAT0);
        move_device_by_name(&mut state, &mut d, "event3", "desk").unwrap();
        let desk = state.seats.by_name("desk").expect("desk is created");
        assert_eq!(state.seats[desk].origin(), SeatOrigin::Ipc);
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), desk);
        assert_eq!(
            state
                .seats
                .device_overrides
                .get(&("event3".into(), "Mouse".into())),
            Some(&"desk".to_string())
        );
        assert_eq!(
            move_device_by_name(&mut state, &mut d, "nope", "desk"),
            Err("no input device `nope`".to_string())
        );
    }

    #[test]
    fn transient_seats_get_fresh_reserved_names() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let client = crate::clients::ClientId::from_raw(1);
        let first = create_transient_seat(&mut state, &mut d, client).unwrap();
        let second = create_transient_seat(&mut state, &mut d, client).unwrap();
        assert_eq!(state.seats[first].name(), "transient-1");
        assert_eq!(state.seats[second].name(), "transient-2");
        assert_eq!(state.seats[first].origin(), SeatOrigin::Transient);
        assert!(state.seats[first].global().is_some());
        assert_eq!(state.seats.transient_owner(first), Some(client));
        assert!(remove_transient_seat(&mut state, &mut d, first));
        assert!(!state.seats.contains(first));
        let third = create_transient_seat(&mut state, &mut d, client).unwrap();
        assert_eq!(state.seats[third].name(), "transient-3");
    }

    #[test]
    fn transient_seats_are_capped_per_client_and_in_total() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let first_client = crate::clients::ClientId::from_raw(1);
        for _ in 0..MAX_TRANSIENT_SEATS_PER_CLIENT {
            create_transient_seat(&mut state, &mut d, first_client).unwrap();
        }
        assert_eq!(
            create_transient_seat(&mut state, &mut d, first_client),
            Err(TransientSeatDenied::ClientLimit)
        );
        let mut raw: u64 = 2;
        while state.seats.transient_count() < MAX_TRANSIENT_SEATS {
            let client = crate::clients::ClientId::from_raw(raw);
            for _ in 0..MAX_TRANSIENT_SEATS_PER_CLIENT {
                if state.seats.transient_count() == MAX_TRANSIENT_SEATS {
                    break;
                }
                create_transient_seat(&mut state, &mut d, client).unwrap();
            }
            raw += 1;
        }
        assert_eq!(
            create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(100)),
            Err(TransientSeatDenied::GlobalLimit)
        );
        let owned = state
            .seats
            .ids()
            .into_iter()
            .find(|seat| state.seats.transient_owner(*seat) == Some(first_client))
            .unwrap();
        assert!(remove_transient_seat(&mut state, &mut d, owned));
        assert!(create_transient_seat(&mut state, &mut d, first_client).is_ok());
    }

    #[test]
    fn remove_transient_seat_ignores_other_seats() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Ipc).unwrap();
        assert!(!remove_transient_seat(&mut state, &mut d, desk));
        assert!(state.seats.contains(desk));
        assert!(!remove_transient_seat(&mut state, &mut d, SeatId::SEAT0));
    }

    #[test]
    fn eis_transient_seat_lifecycle_and_shared_cap() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let eis_seat = create_eis_transient_seat(&mut state, &mut d, 42).unwrap();
        assert_eq!(state.seats[eis_seat].origin(), SeatOrigin::Transient);
        assert!(state.seats[eis_seat].global().is_some());
        assert_eq!(state.seats.transient_owner(eis_seat), None);
        assert_eq!(state.seats.transient_count(), 1);
        assert_eq!(state.seats.transient_count_for(ClientId::from_raw(1)), 0);

        // Wayland removal refuses an EIS-owned seat, and EIS removal refuses a Wayland seat.
        let wayland_seat =
            create_transient_seat(&mut state, &mut d, ClientId::from_raw(1)).unwrap();
        assert!(!remove_transient_seat(&mut state, &mut d, eis_seat));
        assert!(state.seats.contains(eis_seat));
        assert!(!remove_eis_transient_seat(&mut state, &mut d, wayland_seat));
        assert!(state.seats.contains(wayland_seat));

        // Both share MAX_TRANSIENT_SEATS.
        let mut session_id = 100u64;
        while state.seats.transient_count() < MAX_TRANSIENT_SEATS {
            create_eis_transient_seat(&mut state, &mut d, session_id).unwrap();
            session_id += 1;
        }
        assert_eq!(
            create_eis_transient_seat(&mut state, &mut d, session_id),
            Err(TransientSeatDenied::GlobalLimit)
        );
        assert_eq!(
            create_transient_seat(&mut state, &mut d, ClientId::from_raw(99)),
            Err(TransientSeatDenied::GlobalLimit)
        );

        assert!(remove_eis_transient_seat(&mut state, &mut d, eis_seat));
        assert!(!state.seats.contains(eis_seat));
        assert!(!remove_eis_transient_seat(&mut state, &mut d, eis_seat));
        assert!(create_eis_transient_seat(&mut state, &mut d, session_id).is_ok());
    }

    #[test]
    fn devices_never_go_to_a_transient_seat() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let seat = create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(1))
            .unwrap();
        let input = state.inputs.insert(crate::libinput::Input::test_new(
            info("Kbd", "event7"),
            true,
            true,
            SeatId::SEAT0,
        ));
        // A rule naming the transient seat cannot come from a config file
        // (compile rejects it); set it directly to test the runtime guards.
        state.config.seats = vec![crate::config::SeatConfig {
            name: "transient-1".into(),
            devices: vec![crate::config::DeviceMatch {
                name: Some("Kbd".into()),
                sysname: None,
                id_path: None,
            }],
        }];
        assert_eq!(seat_for_device(&mut state, &mut d, &info("Kbd", "event7")), SeatId::SEAT0);
        apply_seat_config(&mut state, &mut d, true);
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), SeatId::SEAT0);
        move_input_to_seat(&mut state, &mut d, input, seat);
        assert_eq!(state.inputs.try_get(input).unwrap().seat(), SeatId::SEAT0);
        assert_eq!(state.seats[seat].pointer_devices, 0);
        assert!(state.seats.contains(seat));
        assert_eq!(state.seats[seat].origin(), SeatOrigin::Transient);
        state.config.seats = vec![];
        apply_seat_config(&mut state, &mut d, true);
        assert!(state.seats.contains(seat), "a reload leaves transient seats alone");
    }

    #[test]
    fn move_device_to_a_transient_seat_is_refused() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(1)).unwrap();
        state.inputs.insert(crate::libinput::Input::test_new(
            info("Mouse", "event3"),
            true,
            false,
            SeatId::SEAT0,
        ));
        let error = check_move_device(&state, "event3", "transient-1").unwrap_err();
        assert!(error.contains("transient seats"), "{error}");
        let error = move_device_by_name(&mut state, &mut d, "event3", "transient-9").unwrap_err();
        assert!(error.contains("transient seats"), "{error}");
        assert!(state.seats.by_name("transient-9").is_none());
        assert!(state.seats.device_overrides.is_empty());
    }

    #[test]
    fn transient_activity_also_counts_for_seat0() {
        let mut state = crate::test_support::state_for_tests();
        let mut d = crate::runner::Dispatcher::default();
        let long_ago = std::time::Instant::now() - std::time::Duration::from_secs(60);
        state.seats.seat0.note_real_input(long_ago);
        let desk = create_seat(&mut state, &mut d, "desk", SeatOrigin::Config).unwrap();
        let now = std::time::Instant::now();
        note_seat_activity(&mut state, &mut d, desk, now);
        assert_eq!(state.seats.seat0.last_real_input(), Some(long_ago));
        let transient =
            create_transient_seat(&mut state, &mut d, crate::clients::ClientId::from_raw(1))
                .unwrap();
        note_seat_activity(&mut state, &mut d, transient, now);
        assert_eq!(state.seats[transient].last_real_input(), Some(now));
        assert_eq!(state.seats.seat0.last_real_input(), Some(now));

        // A removed transient seat no longer counts and writes nothing.
        assert!(remove_transient_seat(&mut state, &mut d, transient));
        state.seats.purge_retired();
        let later = now + std::time::Duration::from_secs(1);
        note_seat_activity(&mut state, &mut d, transient, later);
        assert_eq!(state.seats.seat0.last_real_input(), Some(now));
        assert!(state.seats.tombstone_is_pristine());
    }
}
