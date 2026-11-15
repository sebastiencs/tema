//! Seat ids and the seat container. `seat0` always exists; other seats are
//! created by config, IPC or ext-transient-seat (see `MULTI_SEAT_PLAN.md`).

use std::{
    cell::Cell,
    collections::BTreeMap,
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

/// Name of the default seat. Devices no `[[seat]]` rule matches go here.
pub const SEAT0_NAME: &str = "seat0";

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
    next_id: u32,
    /// One serial counter for every seat: a serial never means two things.
    serial: Rc<Cell<u32>>,
    /// What `seats[id]` returns for an id that is neither live nor retired.
    /// Never in `ids()`, never registered on purpose; whatever code writes
    /// into it is ignored (no event is ever sent from it).
    tombstone: SeatState,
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
            next_id: 1,
            serial,
            tombstone,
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
        let id = SeatId(self.next_id);
        self.next_id += 1;
        let seat = SeatState::new(
            id,
            name.to_string(),
            Rc::clone(&self.serial),
            crate::xkb::Xkb::new().create_keyboard_state(),
        );
        self.others.insert(id, seat);
        id
    }

    pub(crate) fn serial_counter(&self) -> Rc<Cell<u32>> {
        Rc::clone(&self.serial)
    }

    /// The tombstone was never written. Tests of dead-seat paths assert it.
    #[cfg(test)]
    pub(crate) fn tombstone_is_pristine(&self) -> bool {
        let seat = &self.tombstone;
        seat.keyboard_focus().is_none()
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
    state.seats[seat].note_real_input(now);
    crate::wayland_objects::ext_idle_notification_v1::on_activity(state, dispatcher, seat, now);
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
        crate::drm::request_outputs_for_points(state, [position], dispatcher);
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
        assert_eq!(seats[SeatId(7)].id(), SeatId::TOMBSTONE);
        assert!(seats.tombstone_is_pristine());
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
}
