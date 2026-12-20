//! `ext_transient_seat_v1`: the handle of one transient seat. `ready` names
//! the seat's `wl_seat` global; `denied` leaves the object inert. Destroying
//! it, or disconnecting, removes the seat (`seats::remove_transient_seat`).

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{ext_transient_seat_v1, ExtTransientSeatV1Id, WaylandId},
    runner::Dispatcher,
    seats::SeatId,
    state::State,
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
    fn release(
        this: Resolved<ExtTransientSeatV1Id>,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        if let Some(seat) = this.ref_mut(state).seat.take() {
            crate::seats::remove_transient_seat(state, dispatcher, seat);
        }
    }
}

impl WaylandObject for ExtTransientSeatV1 {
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
            ext_transient_seat_v1::Request::Destroy => {
                Self::release(this, state, dispatcher);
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
        Self::release(this, state, dispatcher);
    }
}

crate::object::impl_object_for_wayland!(ExtTransientSeatV1);
