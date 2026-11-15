//! `zwp_input_timestamps_v1` subscriptions, per `wl_keyboard` and `wl_pointer`.
//!
//! Everything lives in one struct, `SeatState::input_timestamps`, so a
//! per-seat split moves it whole. `wl_touch` subscriptions are never stored:
//! tema sends no touch events. Releasing a `wl_keyboard`/`wl_pointer` forgets
//! its subscriptions, which leaves their objects inert until the client
//! destroys them.

use std::collections::BTreeMap;

use crate::{
    clients::{ClientDispatcher, ClientId, Resolved},
    protocol_generated::{WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id},
    seat::InputTime,
    state::State,
};

type Subscribers = Vec<Resolved<ZwpInputTimestampsV1Id>>;

#[derive(Debug, Default)]
pub(crate) struct InputTimestampsRegistry {
    keyboards: BTreeMap<Resolved<WlKeyboardId>, Subscribers>,
    pointers: BTreeMap<Resolved<WlPointerId>, Subscribers>,
}

fn add<K: Ord>(
    map: &mut BTreeMap<K, Subscribers>,
    key: K,
    stamps: Resolved<ZwpInputTimestampsV1Id>,
) {
    let list = map.entry(key).or_default();
    if !list.contains(&stamps) {
        list.push(stamps);
    }
}

fn remove<K: Ord>(map: &mut BTreeMap<K, Subscribers>, key: K, stamps: ZwpInputTimestampsV1Id) {
    let Some(list) = map.get_mut(&key) else {
        return;
    };
    list.retain(|registered| registered.wayland_id() != stamps);
    if list.is_empty() {
        map.remove(&key);
    }
}

impl InputTimestampsRegistry {
    pub(crate) fn add_keyboard(
        &mut self,
        keyboard: Resolved<WlKeyboardId>,
        stamps: Resolved<ZwpInputTimestampsV1Id>,
    ) {
        add(&mut self.keyboards, keyboard, stamps);
    }

    pub(crate) fn add_pointer(
        &mut self,
        pointer: Resolved<WlPointerId>,
        stamps: Resolved<ZwpInputTimestampsV1Id>,
    ) {
        add(&mut self.pointers, pointer, stamps);
    }

    pub(crate) fn remove_keyboard(
        &mut self,
        keyboard: Resolved<WlKeyboardId>,
        stamps: ZwpInputTimestampsV1Id,
    ) {
        remove(&mut self.keyboards, keyboard, stamps);
    }

    pub(crate) fn remove_pointer(
        &mut self,
        pointer: Resolved<WlPointerId>,
        stamps: ZwpInputTimestampsV1Id,
    ) {
        remove(&mut self.pointers, pointer, stamps);
    }

    /// The `wl_keyboard` was released: its subscriptions become inert.
    pub(crate) fn forget_keyboard(&mut self, keyboard: Resolved<WlKeyboardId>) {
        self.keyboards.remove(&keyboard);
    }

    /// The `wl_pointer` was released: its subscriptions become inert.
    pub(crate) fn forget_pointer(&mut self, pointer: Resolved<WlPointerId>) {
        self.pointers.remove(&pointer);
    }

    pub(crate) fn forget_client(&mut self, client_id: ClientId) {
        self.keyboards
            .retain(|keyboard, _| keyboard.client_id() != client_id);
        self.pointers
            .retain(|pointer, _| pointer.client_id() != client_id);
    }

    pub(crate) fn for_keyboard(
        &self,
        keyboard: Resolved<WlKeyboardId>,
    ) -> &[Resolved<ZwpInputTimestampsV1Id>] {
        self.keyboards
            .get(&keyboard)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(crate) fn for_pointer(
        &self,
        pointer: Resolved<WlPointerId>,
    ) -> &[Resolved<ZwpInputTimestampsV1Id>] {
        self.pointers
            .get(&pointer)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keyboards.is_empty() && self.pointers.is_empty()
    }
}

/// One `timestamp` on every subscription of `keyboard`, right before a
/// `wl_keyboard` event that carries `time`.
pub(crate) fn send_keyboard_timestamps(
    state: &State,
    seat: crate::seats::SeatId,
    keyboard: Resolved<WlKeyboardId>,
    time: InputTime,
    dispatcher: &mut ClientDispatcher,
) {
    for &stamps in state.seats[seat].input_timestamps.for_keyboard(keyboard) {
        if let Some(stamps) = stamps.try_ref(state) {
            stamps.send_timestamp(time, dispatcher);
        }
    }
}

/// One `timestamp` on every subscription of `pointer`, right before a
/// `wl_pointer` event that carries `time`.
pub(crate) fn send_pointer_timestamps(
    state: &State,
    seat: crate::seats::SeatId,
    pointer: Resolved<WlPointerId>,
    time: InputTime,
    dispatcher: &mut ClientDispatcher,
) {
    for &stamps in state.seats[seat].input_timestamps.for_pointer(pointer) {
        if let Some(stamps) = stamps.try_ref(state) {
            stamps.send_timestamp(time, dispatcher);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientId, Resolved},
        protocol_generated::{WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id},
        state::ObjectId,
    };

    use super::InputTimestampsRegistry;

    fn stamps(client: u64, id: u32, object: usize) -> Resolved<ZwpInputTimestampsV1Id> {
        Resolved::new(
            ClientId::from_raw(client),
            ZwpInputTimestampsV1Id::from(id),
            ObjectId::from(object),
        )
    }

    #[test]
    fn add_is_idempotent_and_remove_drops_the_empty_entry() {
        let mut registry = InputTimestampsRegistry::default();
        let pointer =
            Resolved::new(ClientId::from_raw(1), WlPointerId::from(5), ObjectId::from(1usize));
        let first = stamps(1, 20, 2);
        let second = stamps(1, 21, 3);
        registry.add_pointer(pointer, first);
        registry.add_pointer(pointer, first);
        registry.add_pointer(pointer, second);
        assert_eq!(registry.for_pointer(pointer), &[first, second]);
        registry.remove_pointer(pointer, ZwpInputTimestampsV1Id::from(20));
        assert_eq!(registry.for_pointer(pointer), &[second]);
        registry.remove_pointer(pointer, ZwpInputTimestampsV1Id::from(21));
        assert!(registry.is_empty());
    }

    #[test]
    fn forget_client_keeps_other_clients() {
        let mut registry = InputTimestampsRegistry::default();
        let keyboard_1 =
            Resolved::new(ClientId::from_raw(1), WlKeyboardId::from(5), ObjectId::from(1usize));
        let keyboard_2 =
            Resolved::new(ClientId::from_raw(2), WlKeyboardId::from(5), ObjectId::from(4usize));
        registry.add_keyboard(keyboard_1, stamps(1, 20, 2));
        registry.add_keyboard(keyboard_2, stamps(2, 20, 5));
        registry.forget_client(ClientId::from_raw(1));
        assert!(registry.for_keyboard(keyboard_1).is_empty());
        assert_eq!(registry.for_keyboard(keyboard_2), &[stamps(2, 20, 5)]);
        registry.forget_keyboard(keyboard_2);
        assert!(registry.is_empty());
    }
}
