//! `ext_transient_seat_v1`: the handle of one transient seat. `ready` names
//! the seat's `wl_seat` global; `denied` leaves the object inert. Destroying
//! it, or disconnecting, removes the seat (`seats::remove_transient_seat`).

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest},
    object::{Object, Parser, RequestResult},
    protocol_generated::{ext_transient_seat_v1, ExtTransientSeatV1Id, WaylandId},
    runner::Dispatcher,
    seats::SeatId,
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ExtTransientSeatV1 {
    id: ExtTransientSeatV1Id,
    /// The seat announced by `ready`. `None` after `denied`, and after the
    /// seat was removed by this object.
    seat: Option<SeatId>,
}

impl ExtTransientSeatV1 {
    pub(crate) fn new(id: ExtTransientSeatV1Id, seat: Option<SeatId>) -> Self {
        Self { id, seat }
    }

    pub(crate) fn seat(&self) -> Option<SeatId> {
        self.seat
    }

    pub(crate) fn send_ready(&self, global_name: u32, dispatcher: &mut ClientDispatcher) {
        self.send_event(ext_transient_seat_v1::Event::Ready { global_name }, dispatcher);
    }

    pub(crate) fn send_denied(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(ext_transient_seat_v1::Event::Denied, dispatcher);
    }

    /// Remove the seat, once. A seat that is already gone leaves this object inert.
    fn release(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if let Some(seat) = self.seat.take() {
            crate::seats::remove_transient_seat(state, dispatcher, seat);
        }
    }
}

impl Object for ExtTransientSeatV1 {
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
            ext_transient_seat_v1::Request::Destroy => {
                self.release(state, dispatcher);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.release(state, dispatcher);
    }
}
