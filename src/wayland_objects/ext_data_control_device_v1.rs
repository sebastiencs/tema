//! `ext_data_control_device_v1`.
//!
//! Clipboard and primary-selection updates are delivered with or without keyboard
//! focus. `set_selection` and `set_primary_selection` do not check a client serial;
//! each one advances the seat serial. A source that is already used disconnects the
//! client with `used_source`. `finished` is sent when the client's `wl_seat` goes
//! away.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_data_control_device_v1, ExtDataControlDeviceV1Id, ExtDataControlOfferV1Id,
        ExtDataControlSourceV1Id, WaylandId, WlSeatId,
    },
    seats::SeatId,
    state::{PrimarySelectionSourceState, SelectionSourceState, State},
    wayland_objects::{
        ext_data_control_offer_v1::inert_ext_data_control_offer, wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct ExtDataControlDeviceV1 {
    id: ExtDataControlDeviceV1Id,
    seat_id: WlSeatId,
    version: u32,
    selection_offer: Option<Resolved<ExtDataControlOfferV1Id>>,
    primary_offer: Option<Resolved<ExtDataControlOfferV1Id>>,
    inert: bool,
    /// Seat of the `wl_seat` this device was created for.
    seat: SeatId,
}

impl ExtDataControlDeviceV1 {
    pub fn new(id: ExtDataControlDeviceV1Id, seat_id: WlSeatId, version: u32) -> Self {
        Self {
            id,
            seat_id,
            version,
            selection_offer: None,
            primary_offer: None,
            inert: false,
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

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn seat_id(&self) -> WlSeatId {
        self.seat_id
    }

    pub fn is_inert(&self) -> bool {
        self.inert
    }

    pub fn selection_offer(&self) -> Option<Resolved<ExtDataControlOfferV1Id>> {
        self.selection_offer
    }

    pub fn take_selection_offer(&mut self) -> Option<Resolved<ExtDataControlOfferV1Id>> {
        self.selection_offer.take()
    }

    pub fn set_selection_offer(&mut self, offer: Option<Resolved<ExtDataControlOfferV1Id>>) {
        self.selection_offer = offer;
    }

    pub fn primary_offer(&self) -> Option<Resolved<ExtDataControlOfferV1Id>> {
        self.primary_offer
    }

    pub fn take_primary_offer(&mut self) -> Option<Resolved<ExtDataControlOfferV1Id>> {
        self.primary_offer.take()
    }

    pub fn set_primary_offer(&mut self, offer: Option<Resolved<ExtDataControlOfferV1Id>>) {
        self.primary_offer = offer;
    }

    pub fn send_data_offer(
        &self,
        offer: Resolved<ExtDataControlOfferV1Id>,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            ext_data_control_device_v1::Event::DataOffer { id: offer.wayland_id() },
            dispatcher,
        );
    }

    pub fn send_selection(
        &self,
        offer: Option<Resolved<ExtDataControlOfferV1Id>>,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            ext_data_control_device_v1::Event::Selection {
                id: offer
                    .map(|offer| offer.wayland_id())
                    .unwrap_or_else(|| ExtDataControlOfferV1Id::from(0u32)),
            },
            dispatcher,
        );
    }

    pub fn send_primary_selection(
        &self,
        offer: Option<Resolved<ExtDataControlOfferV1Id>>,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            ext_data_control_device_v1::Event::PrimarySelection {
                id: offer
                    .map(|offer| offer.wayland_id())
                    .unwrap_or_else(|| ExtDataControlOfferV1Id::from(0u32)),
            },
            dispatcher,
        );
    }

    pub fn finish(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.inert {
            return;
        }
        self.inert = true;
        self.send_event(ext_data_control_device_v1::Event::Finished, dispatcher);
    }
}

impl WaylandObject for ExtDataControlDeviceV1 {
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
        use ext_data_control_device_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetSelection { source } => {
                if this.rref(state).inert {
                    return Ok(());
                }
                set_selection(this, client, state, dispatcher, source)?;
            }
            Destroy => {
                let (seat, offer, primary_offer) = {
                    let device = this.ref_mut(state);
                    (device.seat, device.selection_offer.take(), device.primary_offer.take())
                };
                if let Some(seat_state) = state.seats.get_mut(seat) {
                    seat_state.unregister_ext_data_control_device(this);
                }
                if let Some(offer) = offer {
                    inert_ext_data_control_offer(offer, state);
                }
                if let Some(offer) = primary_offer {
                    inert_ext_data_control_offer(offer, state);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetPrimarySelection { source } => {
                if this.rref(state).inert {
                    return Ok(());
                }
                set_primary_selection(this, client, state, dispatcher, source)?;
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
        let seat = this.rref(state).seat;
        if let Some(seat_state) = state.seats.get_mut(seat) {
            seat_state.unregister_ext_data_control_device(this);
        }
    }
}

crate::object::impl_object_for_wayland!(ExtDataControlDeviceV1);

fn set_selection(
    device_id: Resolved<ExtDataControlDeviceV1Id>,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    source: ExtDataControlSourceV1Id,
) -> RequestResult {
    let seat = device_id.rref(state).seat();
    if !state.seats.contains(seat) {
        return Ok(());
    }
    let next = if u32::from(source) == 0 {
        None
    } else {
        let source = client.resolve_or_disconnect(source, state, dispatcher)?;
        let Some(source_obj) = source.try_ref_mut(state) else {
            return Ok(());
        };
        if !source_obj.try_use() {
            client.protocol_violation_disconnect(
                dispatcher,
                device_id.wayland_id().into(),
                ext_data_control_device_v1::Error::UsedSource as u32,
                "ext_data_control_source_v1 used more than once",
            );
            return Ok(());
        }
        Some(SelectionSourceState::Ext(source))
    };

    let serial = state.seats[seat].next_serial();
    let previous = state.seats[seat].replace_selection_source(next, serial);
    if let Some(previous) = previous {
        previous.cancelled(dispatcher);
    }
    state.seats[seat].publish_clipboard_selection(dispatcher, None);
    Ok(())
}

fn set_primary_selection(
    device_id: Resolved<ExtDataControlDeviceV1Id>,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    source: ExtDataControlSourceV1Id,
) -> RequestResult {
    let seat = device_id.rref(state).seat();
    if !state.seats.contains(seat) {
        return Ok(());
    }
    let next = if u32::from(source) == 0 {
        None
    } else {
        let source = client.resolve_or_disconnect(source, state, dispatcher)?;
        let Some(source_obj) = source.try_ref_mut(state) else {
            return Ok(());
        };
        if !source_obj.try_use() {
            client.protocol_violation_disconnect(
                dispatcher,
                device_id.wayland_id().into(),
                ext_data_control_device_v1::Error::UsedSource as u32,
                "ext_data_control_source_v1 used more than once",
            );
            return Ok(());
        }
        Some(PrimarySelectionSourceState::Ext(source))
    };

    let serial = state.seats[seat].next_serial();
    let previous = state.seats[seat].replace_primary_selection_source(next, serial);
    if let Some(previous) = previous {
        previous.cancelled(dispatcher);
    }
    state.seats[seat].publish_primary_selection(dispatcher, None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            capture,
            clients::{Client, ClientAction, ClientId, RawEvent},
            globals::Global,
            protocol_generated::{
                Constants, ExtDataControlManagerV1Id, ExtDataControlSourceV1Id, WaylandId,
            },
            runner::Model,
            test_support::state_for_tests,
            wayland_objects::{
                ext_data_control_manager_v1::{
                    ExtDataControlManagerV1, ExtDataControlManagerV1Global,
                },
                ext_data_control_source_v1::ExtDataControlSourceV1,
                wl_seat::WlSeat,
            },
            Dispatcher,
        },
    };

    fn ids(object: impl Into<WaylandId>, opcode: u16, values: &[u32]) -> RawRequest<'static> {
        let mut event = RawEvent::new(object.into(), opcode, values.len());
        for value in values {
            event.uint(*value);
        }
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn offer_mime(source: impl Into<WaylandId>, mime: &str) -> RawRequest<'static> {
        let mut event = RawEvent::new(source.into(), 0, 1);
        event.string(mime.to_string());
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn seat_and_manager(client: &mut Client, state: &mut crate::state::State) {
        client.insert_object(state, WlSeat::new(WlSeatId::from(10)));
        client.insert_object(
            state,
            ExtDataControlManagerV1::new(ExtDataControlManagerV1Id::from(20), 1),
        );
    }

    #[test]
    fn advertised_manager_version_is_one() {
        assert_eq!(
            ExtDataControlManagerV1Global.interface().1,
            ExtDataControlManagerV1::INTERFACE_VERSION
        );
    }

    #[test]
    fn new_device_sends_null_selection_and_primary_selection() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .dispatch_request_for_tests(
                    ExtDataControlManagerV1Id::from(20),
                    &mut state,
                    ids(ExtDataControlManagerV1Id::from(20), 1, &[30, 10]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        client
            .process(
                &mut state,
                ClientAction::RefreshExtDataControlSelection { seat: crate::seats::SeatId::SEAT0 },
                &mut dispatcher,
            )
            .unwrap();
        client
            .process(
                &mut state,
                ClientAction::RefreshExtDataControlPrimarySelection {
                    seat: crate::seats::SeatId::SEAT0,
                },
                &mut dispatcher,
            )
            .unwrap();
        let device_id = u32::from(ExtDataControlDeviceV1Id::from(30));
        assert!(capture::test_sent_arg(&dispatcher, device_id, 1, 0));
        assert!(capture::test_sent_arg(&dispatcher, device_id, 3, 0));
    }

    #[test]
    fn unfocused_set_selection_reaches_the_ext_device() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtDataControlSourceV1::new(ExtDataControlSourceV1Id::from(60), 1),
        );
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .dispatch_request_for_tests(
                    ExtDataControlSourceV1Id::from(60),
                    &mut state,
                    offer_mime(ExtDataControlSourceV1Id::from(60), "text/plain"),
                    &mut client_dispatcher,
                )
                .unwrap();
            client
                .dispatch_request_for_tests(
                    ExtDataControlManagerV1Id::from(20),
                    &mut state,
                    ids(ExtDataControlManagerV1Id::from(20), 1, &[30, 10]),
                    &mut client_dispatcher,
                )
                .unwrap();
            client
                .dispatch_request_for_tests(
                    ExtDataControlDeviceV1Id::from(30),
                    &mut state,
                    ids(ExtDataControlDeviceV1Id::from(30), 0, &[60]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        client
            .process(
                &mut state,
                ClientAction::RefreshExtDataControlSelection { seat: crate::seats::SeatId::SEAT0 },
                &mut dispatcher,
            )
            .unwrap();
        let offer = client
            .ref_object(ExtDataControlDeviceV1Id::from(30), &state)
            .selection_offer()
            .unwrap();
        let device_id = u32::from(ExtDataControlDeviceV1Id::from(30));
        assert!(capture::test_sent(&dispatcher, device_id, 0));
        assert!(capture::test_sent_arg(&dispatcher, device_id, 1, u32::from(offer.wayland_id())));
        assert!(capture::test_sent(&dispatcher, u32::from(offer.wayland_id()), 0));
    }

    #[test]
    fn set_primary_selection_reaches_the_ext_device() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtDataControlSourceV1::new(ExtDataControlSourceV1Id::from(60), 1),
        );
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .dispatch_request_for_tests(
                    ExtDataControlSourceV1Id::from(60),
                    &mut state,
                    offer_mime(ExtDataControlSourceV1Id::from(60), "text/plain"),
                    &mut client_dispatcher,
                )
                .unwrap();
            client
                .dispatch_request_for_tests(
                    ExtDataControlManagerV1Id::from(20),
                    &mut state,
                    ids(ExtDataControlManagerV1Id::from(20), 1, &[30, 10]),
                    &mut client_dispatcher,
                )
                .unwrap();
            client
                .dispatch_request_for_tests(
                    ExtDataControlDeviceV1Id::from(30),
                    &mut state,
                    ids(ExtDataControlDeviceV1Id::from(30), 2, &[60]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        client
            .process(
                &mut state,
                ClientAction::RefreshExtDataControlPrimarySelection {
                    seat: crate::seats::SeatId::SEAT0,
                },
                &mut dispatcher,
            )
            .unwrap();
        let offer = client
            .ref_object(ExtDataControlDeviceV1Id::from(30), &state)
            .primary_offer()
            .unwrap();
        assert!(capture::test_sent_arg(
            &dispatcher,
            u32::from(ExtDataControlDeviceV1Id::from(30)),
            3,
            u32::from(offer.wayland_id())
        ));
    }

    #[test]
    fn second_set_selection_disconnects() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtDataControlSourceV1::new(ExtDataControlSourceV1Id::from(60), 1),
        );
        client.insert_object(
            &mut state,
            ExtDataControlDeviceV1::new(ExtDataControlDeviceV1Id::from(30), WlSeatId::from(10), 1),
        );
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client
            .dispatch_request_for_tests(
                ExtDataControlDeviceV1Id::from(30),
                &mut state,
                ids(ExtDataControlDeviceV1Id::from(30), 0, &[60]),
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                ExtDataControlDeviceV1Id::from(30),
                &mut state,
                ids(ExtDataControlDeviceV1Id::from(30), 0, &[60]),
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(capture::test_closed(&dispatcher, &client));
    }

    #[test]
    fn offer_after_set_selection_disconnects() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtDataControlSourceV1::new(ExtDataControlSourceV1Id::from(60), 1),
        );
        client.insert_object(
            &mut state,
            ExtDataControlDeviceV1::new(ExtDataControlDeviceV1Id::from(30), WlSeatId::from(10), 1),
        );
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client
            .dispatch_request_for_tests(
                ExtDataControlDeviceV1Id::from(30),
                &mut state,
                ids(ExtDataControlDeviceV1Id::from(30), 0, &[60]),
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                ExtDataControlSourceV1Id::from(60),
                &mut state,
                offer_mime(ExtDataControlSourceV1Id::from(60), "text/plain"),
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(capture::test_closed(&dispatcher, &client));
    }

    #[test]
    fn a_primary_source_cannot_also_set_the_selection() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtDataControlSourceV1::new(ExtDataControlSourceV1Id::from(60), 1),
        );
        client.insert_object(
            &mut state,
            ExtDataControlDeviceV1::new(ExtDataControlDeviceV1Id::from(30), WlSeatId::from(10), 1),
        );
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client
            .dispatch_request_for_tests(
                ExtDataControlDeviceV1Id::from(30),
                &mut state,
                ids(ExtDataControlDeviceV1Id::from(30), 2, &[60]),
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                ExtDataControlDeviceV1Id::from(30),
                &mut state,
                ids(ExtDataControlDeviceV1Id::from(30), 0, &[60]),
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(capture::test_closed(&dispatcher, &client));
    }

    fn bind_device(
        client: &mut Client,
        state: &mut crate::state::State,
        dispatcher: &mut Dispatcher,
        device: u32,
        seat: u32,
    ) {
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client
            .dispatch_request_for_tests(
                ExtDataControlManagerV1Id::from(20),
                state,
                ids(ExtDataControlManagerV1Id::from(20), 1, &[device, seat]),
                &mut client_dispatcher,
            )
            .unwrap();
    }

    #[test]
    fn seat_removal_finishes_only_that_seats_devices_of_the_client() {
        let mut state = state_for_tests();
        let seat1 = state.seats.insert_test_seat("seat1");
        let mut dispatcher = Dispatcher::default();
        let mut a = Client::new_for_tests(ClientId::from_raw(1));
        let mut b = Client::new_for_tests(ClientId::from_raw(2));
        for client in [&mut a, &mut b] {
            client.insert_object(&mut state, WlSeat::new(WlSeatId::from(10)));
            client.insert_object(&mut state, WlSeat::new_on(WlSeatId::from(11), seat1));
            client.insert_object(
                &mut state,
                ExtDataControlManagerV1::new(ExtDataControlManagerV1Id::from(20), 1),
            );
        }
        bind_device(&mut a, &mut state, &mut dispatcher, 30, 10);
        bind_device(&mut a, &mut state, &mut dispatcher, 31, 11);
        bind_device(&mut b, &mut state, &mut dispatcher, 31, 11);
        assert_eq!(
            state.seats[seat1]
                .ext_data_control_devices(a.client_id())
                .len(),
            1
        );

        a.process(
            &mut state,
            ClientAction::FinishSeatDataControlDevices { seat: seat1 },
            &mut dispatcher,
        )
        .unwrap();

        assert!(capture::test_sent(&dispatcher, 31, 2));
        assert!(a
            .ref_object(ExtDataControlDeviceV1Id::from(31), &state)
            .is_inert());
        assert!(!a
            .ref_object(ExtDataControlDeviceV1Id::from(30), &state)
            .is_inert());
        assert!(!b
            .ref_object(ExtDataControlDeviceV1Id::from(31), &state)
            .is_inert());
        assert!(state.seats[seat1]
            .ext_data_control_devices(a.client_id())
            .is_empty());
        assert_eq!(
            state.seats[seat1]
                .ext_data_control_devices(b.client_id())
                .len(),
            1
        );
        assert_eq!(
            state.seats[crate::seats::SeatId::SEAT0]
                .ext_data_control_devices(a.client_id())
                .len(),
            1
        );
    }

    #[test]
    fn releasing_the_seat_finishes_the_device() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .dispatch_request_for_tests(
                    ExtDataControlManagerV1Id::from(20),
                    &mut state,
                    ids(ExtDataControlManagerV1Id::from(20), 1, &[30, 10]),
                    &mut client_dispatcher,
                )
                .unwrap();
            client
                .dispatch_request_for_tests(
                    WlSeatId::from(10),
                    &mut state,
                    ids(WlSeatId::from(10), 3, &[]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(capture::test_sent(&dispatcher, u32::from(ExtDataControlDeviceV1Id::from(30)), 2));
        assert!(client
            .ref_object(ExtDataControlDeviceV1Id::from(30), &state)
            .is_inert());
    }

    #[test]
    fn an_inert_device_ignores_set_requests() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtDataControlSourceV1::new(ExtDataControlSourceV1Id::from(60), 1),
        );
        client.insert_object(
            &mut state,
            ExtDataControlDeviceV1::new(ExtDataControlDeviceV1Id::from(30), WlSeatId::from(10), 1),
        );
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .ref_object_mut(ExtDataControlDeviceV1Id::from(30), &mut state)
                .finish(&mut client_dispatcher);
        }
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .dispatch_request_for_tests(
                    ExtDataControlDeviceV1Id::from(30),
                    &mut state,
                    ids(ExtDataControlDeviceV1Id::from(30), 0, &[60]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(state.seats.seat0.selection_source().is_none());
    }

    #[test]
    fn set_selection_on_a_removed_seat_is_ignored() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        seat_and_manager(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtDataControlDeviceV1::new(ExtDataControlDeviceV1Id::from(30), WlSeatId::from(10), 1)
                .on_seat(SeatId::TOMBSTONE),
        );
        client.insert_object(
            &mut state,
            ExtDataControlSourceV1::new(ExtDataControlSourceV1Id::from(60), 1),
        );
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        for opcode in [0, 2] {
            client
                .dispatch_request_for_tests(
                    ExtDataControlDeviceV1Id::from(30),
                    &mut state,
                    ids(ExtDataControlDeviceV1Id::from(30), opcode, &[60]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(state.seats.seat0.selection_source().is_none());
        assert!(state.seats.seat0.primary_selection_source().is_none());
        assert!(state.seats.tombstone_is_pristine());
    }
}
