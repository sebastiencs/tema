//! `zwp_input_timestamps_v1`: one subscription to high-resolution timestamps
//! for a `wl_keyboard`, `wl_pointer` or `wl_touch`. The subscription lives in
//! `SeatState::input_timestamps`; this object only remembers what it is
//! subscribed to so `destroy` can unregister it. A touch subscription is never
//! registered (tema sends no touch events), and a released keyboard or pointer
//! leaves the object inert.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_input_timestamps_v1, WaylandId, WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id,
    },
    seat::InputTime,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimestampsTarget {
    Keyboard(Resolved<WlKeyboardId>),
    Pointer(Resolved<WlPointerId>),
    Touch,
}

#[derive(Debug)]
pub struct ZwpInputTimestampsV1 {
    id: ZwpInputTimestampsV1Id,
    target: TimestampsTarget,
}

impl ZwpInputTimestampsV1 {
    pub(crate) fn new(id: ZwpInputTimestampsV1Id, target: TimestampsTarget) -> Self {
        Self { id, target }
    }

    pub(crate) fn target(&self) -> TimestampsTarget {
        self.target
    }

    /// Sent right before the input event that carries `time`.
    pub(crate) fn send_timestamp(&self, time: InputTime, dispatcher: &mut ClientDispatcher) {
        let (tv_sec_hi, tv_sec_lo, tv_nsec) = time.timestamp_parts();
        self.send_event(
            zwp_input_timestamps_v1::Event::Timestamp { tv_sec_hi, tv_sec_lo, tv_nsec },
            dispatcher,
        );
    }

    fn unregister(id: Resolved<ZwpInputTimestampsV1Id>, state: &mut State) {
        let (wid, target) = {
            let this = id.rref(state);
            (this.id, this.target)
        };
        for seat in state.seats.ids() {
            let registry = &mut state.seats[seat].input_timestamps;
            match target {
                TimestampsTarget::Keyboard(keyboard) => registry.remove_keyboard(keyboard, wid),
                TimestampsTarget::Pointer(pointer) => registry.remove_pointer(pointer, wid),
                TimestampsTarget::Touch => {}
            }
        }
    }
}

impl WaylandObject for ZwpInputTimestampsV1 {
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
            zwp_input_timestamps_v1::Request::Destroy => {
                Self::unregister(this, state);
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
        Self::unregister(this, state);
    }
}

crate::object::impl_object_for_wayland!(ZwpInputTimestampsV1);

#[cfg(test)]
mod tests {
    use crate::{
        clients::{Client, ClientAction, ClientId, Resolved},
        protocol_generated::{WlKeyboardId, WlPointerId, WlSurfaceId, ZwpInputTimestampsV1Id},
        runner::{Dispatcher, Model},
        seat::{
            InputTime, PointerAxisChange, PointerScrollFrame, PointerScrollSource, SeatClientEvent,
        },
        state::{ObjectId, State},
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{wl_keyboard::WlKeyboard, wl_pointer::WlPointer},
    };

    use super::{TimestampsTarget, ZwpInputTimestampsV1};

    pub(super) fn messages(dispatcher: &Dispatcher) -> Vec<Vec<u32>> {
        let mut found = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            found.push(
                buffer
                    .chunks_exact(4)
                    .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                    .collect(),
            );
        });
        found
    }

    #[test]
    fn timestamp_writes_seconds_and_nanoseconds() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(3);
        let pointer =
            Resolved::new(ClientId::from_raw(3), WlPointerId::from(5), ObjectId::from(1usize));
        let (stamps, _) = client.insert_object(
            &mut state,
            ZwpInputTimestampsV1::new(
                ZwpInputTimestampsV1Id::from(20),
                TimestampsTarget::Pointer(pointer),
            ),
        );
        let time = InputTime::from_usec(((1u64 << 32) + 7) * 1_000_000 + 250);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        stamps
            .rref(&state)
            .send_timestamp(time, &mut client_dispatcher);
        drop(client_dispatcher);
        assert_eq!(messages(&dispatcher), vec![vec![20, 20 << 16, 1, 7, 250_000]]);
    }

    /// 5000 s + 123456 µs: wire msec 5_000_123, timestamp (0, 5000, 123_456_000).
    const TIME: InputTime = InputTime::from_usec(5_000_123_456);
    const STAMP: [u32; 3] = [0, 5000, 123_456_000];

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
    }

    fn fixture() -> Fixture {
        let state = state_for_tests();
        let (client, dispatcher) = test_client_and_dispatcher(3);
        Fixture { state, client, dispatcher }
    }

    fn add_pointer(f: &mut Fixture, id: u32, version: u32) -> Resolved<WlPointerId> {
        let (pointer, _) = f
            .client
            .insert_object(&mut f.state, WlPointer::new(WlPointerId::from(id), version));
        f.state.seats.seat0.register_pointer(pointer);
        pointer
    }

    fn add_keyboard(f: &mut Fixture, id: u32) -> Resolved<WlKeyboardId> {
        let (keyboard, _) = f
            .client
            .insert_object(&mut f.state, WlKeyboard::new(WlKeyboardId::from(id)));
        f.state.seats.seat0.register_keyboard(keyboard);
        keyboard
    }

    fn subscribe(f: &mut Fixture, id: u32, target: TimestampsTarget) {
        let (stamps, _) = f.client.insert_object(
            &mut f.state,
            ZwpInputTimestampsV1::new(ZwpInputTimestampsV1Id::from(id), target),
        );
        match target {
            TimestampsTarget::Keyboard(keyboard) => f
                .state
                .seats
                .seat0
                .input_timestamps
                .add_keyboard(keyboard, stamps),
            TimestampsTarget::Pointer(pointer) => f
                .state
                .seats
                .seat0
                .input_timestamps
                .add_pointer(pointer, stamps),
            TimestampsTarget::Touch => {}
        }
    }

    fn deliver(f: &mut Fixture, event: SeatClientEvent) {
        f.client
            .process(
                &mut f.state,
                ClientAction::SeatEvent { seat: crate::seats::SeatId::SEAT0, event },
                &mut f.dispatcher,
            )
            .unwrap();
    }

    /// `(object id, opcode)` of every queued message, in order.
    fn heads(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
        messages(dispatcher)
            .iter()
            .map(|words| (words[0], words[1] & 0xffff))
            .collect()
    }

    fn motion() -> SeatClientEvent {
        SeatClientEvent::PointerMotion { time: TIME, x: 1.0, y: 2.0 }
    }

    #[test]
    fn motion_is_preceded_by_its_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));

        deliver(&mut f, motion());

        let messages = messages(&f.dispatcher);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], vec![20, 20 << 16, STAMP[0], STAMP[1], STAMP[2]]);
        assert_eq!(messages[1][0], 5);
        assert_eq!(messages[1][1] & 0xffff, 2); // wl_pointer.motion
        assert_eq!(messages[1][2], 5_000_123); // its 32-bit time
    }

    #[test]
    fn button_and_key_each_get_one_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        let keyboard6 = add_keyboard(&mut f, 6);
        subscribe(&mut f, 21, TimestampsTarget::Keyboard(keyboard6));

        deliver(
            &mut f,
            SeatClientEvent::PointerButton { serial: 4, time: TIME, button: 0x110, state: 1 },
        );
        deliver(&mut f, SeatClientEvent::KeyboardKey { serial: 5, time: TIME, key: 30, state: 1 });

        assert_eq!(heads(&f.dispatcher), vec![(20, 0), (5, 3), (21, 0), (6, 3)]);
        let messages = messages(&f.dispatcher);
        assert_eq!(messages[0][2..], STAMP);
        assert_eq!(messages[2][2..], STAMP);
        // button and key: [serial, time, …], so the time is word 3.
        assert_eq!(messages[1][3], 5_000_123);
        assert_eq!(messages[3][3], 5_000_123);
    }

    #[test]
    fn each_axis_and_axis_stop_gets_its_own_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));

        deliver(
            &mut f,
            SeatClientEvent::PointerScroll(PointerScrollFrame {
                time: TIME,
                source: PointerScrollSource::Wheel,
                vertical: Some(PointerAxisChange::Scroll {
                    value: 1.5,
                    discrete: None,
                    value120: None,
                    relative_direction: None,
                }),
                horizontal: Some(PointerAxisChange::Stop),
            }),
        );

        // axis_source, timestamp, axis, timestamp, axis_stop, frame
        assert_eq!(heads(&f.dispatcher), vec![(5, 6), (20, 0), (5, 4), (20, 0), (5, 7), (5, 5)]);
    }

    #[test]
    fn warp_gets_no_timestamp_but_its_motion_fallback_does() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        let pointer7 = add_pointer(&mut f, 7, 11);
        subscribe(&mut f, 22, TimestampsTarget::Pointer(pointer7));

        deliver(&mut f, SeatClientEvent::PointerWarp { time: TIME, x: 1.0, y: 2.0 });

        // v9 pointer 5: timestamp + motion; v11 pointer 7: warp only.
        assert_eq!(heads(&f.dispatcher), vec![(20, 0), (5, 2), (7, 11)]);
    }

    #[test]
    fn untimed_events_get_no_timestamp() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        let keyboard6 = add_keyboard(&mut f, 6);
        subscribe(&mut f, 21, TimestampsTarget::Keyboard(keyboard6));
        let surface =
            Resolved::new(ClientId::from_raw(3), WlSurfaceId::from(8), ObjectId::from(1usize));

        deliver(&mut f, SeatClientEvent::PointerEnter { serial: 1, surface, x: 1.0, y: 2.0 });
        deliver(&mut f, SeatClientEvent::PointerFrame);
        deliver(
            &mut f,
            SeatClientEvent::KeyboardModifiers {
                serial: 2,
                mods_depressed: 0,
                mods_latched: 0,
                mods_locked: 0,
                group: 0,
            },
        );

        let heads = heads(&f.dispatcher);
        assert!(heads
            .iter()
            .all(|(object, _)| *object != 20 && *object != 21));
        assert!(heads.iter().any(|(object, _)| *object == 5));
        assert!(heads.iter().any(|(object, _)| *object == 6));
    }

    #[test]
    fn only_the_subscribed_pointer_gets_timestamps() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        add_pointer(&mut f, 8, 9);

        deliver(&mut f, motion());

        assert_eq!(heads(&f.dispatcher), vec![(20, 0), (5, 2), (8, 2)]);
    }

    #[test]
    fn a_released_pointer_gets_no_more_timestamps() {
        let mut f = fixture();
        let pointer5 = add_pointer(&mut f, 5, 9);
        subscribe(&mut f, 20, TimestampsTarget::Pointer(pointer5));
        add_pointer(&mut f, 8, 9);

        // What wl_pointer.release does to the seat.
        f.state.seats.seat0.unregister_pointer(pointer5);
        deliver(&mut f, motion());

        assert_eq!(heads(&f.dispatcher), vec![(8, 2)]);
    }

    #[test]
    fn two_subscriptions_on_one_keyboard_both_come_first() {
        let mut f = fixture();
        let keyboard6 = add_keyboard(&mut f, 6);
        subscribe(&mut f, 21, TimestampsTarget::Keyboard(keyboard6));
        subscribe(&mut f, 23, TimestampsTarget::Keyboard(keyboard6));

        deliver(&mut f, SeatClientEvent::KeyboardKey { serial: 5, time: TIME, key: 30, state: 1 });

        assert_eq!(heads(&f.dispatcher), vec![(21, 0), (23, 0), (6, 3)]);
    }
}
