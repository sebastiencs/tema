//! `zwp_input_timestamps_v1`: one subscription to high-resolution timestamps
//! for a `wl_keyboard`, `wl_pointer` or `wl_touch`. The subscription lives in
//! `SeatState::input_timestamps`; this object only remembers what it is
//! subscribed to so `destroy` can unregister it. A touch subscription is never
//! registered (tema sends no touch events), and a released keyboard or pointer
//! leaves the object inert.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwp_input_timestamps_v1, WaylandId, WlKeyboardId, WlPointerId, ZwpInputTimestampsV1Id,
    },
    seat::InputTime,
    state::{GrabbedObject, State},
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

    fn unregister(&self, state: &mut State) {
        match self.target {
            TimestampsTarget::Keyboard(keyboard) => state
                .seat
                .input_timestamps
                .remove_keyboard(keyboard, self.id),
            TimestampsTarget::Pointer(pointer) => {
                state.seat.input_timestamps.remove_pointer(pointer, self.id)
            }
            TimestampsTarget::Touch => {}
        }
    }
}

impl Object for ZwpInputTimestampsV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        match client.parse::<Self>(req, dispatcher)? {
            zwp_input_timestamps_v1::Request::Destroy => {
                self.unregister(state);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        self.unregister(state);
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientId, Resolved},
        io_uring::model::IoUringAction,
        protocol_generated::{WlPointerId, ZwpInputTimestampsV1Id},
        runner::Dispatcher,
        seat::InputTime,
        state::ObjectId,
        test_support::{state_for_tests, test_client_and_dispatcher},
    };

    use super::{TimestampsTarget, ZwpInputTimestampsV1};

    pub(super) fn messages(dispatcher: &Dispatcher) -> Vec<Vec<u32>> {
        let mut found = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Sendmsg { buffer, .. } = action {
                found.push(
                    buffer
                        .chunks_exact(4)
                        .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                        .collect(),
                );
            }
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
}
