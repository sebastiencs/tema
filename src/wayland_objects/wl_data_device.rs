use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wl_data_device, WaylandId, WlDataDeviceId, WlDataOfferId, WlDataSourceId, WlSeatId,
        WlSurfaceId,
    },
    seat,
    seats::SeatId,
    state::{GrabbedObject, SelectionSourceState, State},
    wayland_objects::{
        wl_data_offer::WlDataOffer, wl_data_source::SourceUse, wl_display::WlDisplay,
        wl_surface::WlSurface,
    },
};

use crate::clients::{ClientAction, DataSourceClientEvent, EventWriter};

#[derive(Debug)]
pub struct WlDataDevice {
    id: WlDataDeviceId,
    seat_id: WlSeatId,
    /// Seat of the `wl_seat` this device was created from (`get_data_device`).
    seat: SeatId,
    version: u32,
    selection_offer: Option<Resolved<WlDataOfferId>>,
    drag_offer: Option<Resolved<WlDataOfferId>>,
}

impl WlDataDevice {
    pub fn new(id: WlDataDeviceId, seat_id: WlSeatId, version: u32) -> Self {
        Self {
            id,
            seat_id,
            seat: SeatId::SEAT0,
            version,
            selection_offer: None,
            drag_offer: None,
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

    pub fn selection_offer(&self) -> Option<Resolved<WlDataOfferId>> {
        self.selection_offer
    }

    pub fn take_selection_offer(&mut self) -> Option<Resolved<WlDataOfferId>> {
        self.selection_offer.take()
    }

    pub fn set_selection_offer(&mut self, offer_id: Option<Resolved<WlDataOfferId>>) {
        self.selection_offer = offer_id;
    }

    pub fn take_drag_offer(&mut self) -> Option<Resolved<WlDataOfferId>> {
        self.drag_offer.take()
    }

    pub fn set_drag_offer(&mut self, offer_id: Option<Resolved<WlDataOfferId>>) {
        self.drag_offer = offer_id;
    }

    pub fn drag_offer(&self) -> Option<Resolved<WlDataOfferId>> {
        self.drag_offer
    }

    pub fn send_data_offer(
        &self,
        offer: Resolved<WlDataOfferId>,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(wl_data_device::Event::DataOffer { id: offer.wayland_id() }, dispatcher);
    }

    pub fn send_enter(
        &self,
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        x: f32,
        y: f32,
        offer: Option<Resolved<WlDataOfferId>>,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            wl_data_device::Event::Enter {
                serial,
                surface: surface.wayland_id(),
                x,
                y,
                id: offer
                    .map(|offer| offer.wayland_id())
                    .unwrap_or_else(|| WlDataOfferId::from(0u32)),
            },
            dispatcher,
        );
    }

    pub fn send_leave(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_data_device::Event::Leave, dispatcher);
    }

    pub fn send_motion(&self, time: u32, x: f32, y: f32, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_data_device::Event::Motion { time, x, y }, dispatcher);
    }

    pub fn send_drop(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_data_device::Event::Drop, dispatcher);
    }

    pub fn send_selection(
        &self,
        offer: Option<Resolved<WlDataOfferId>>,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            wl_data_device::Event::Selection {
                id: offer
                    .map(|offer| offer.wayland_id())
                    .unwrap_or_else(|| WlDataOfferId::from(0u32)),
            },
            dispatcher,
        );
    }
}

impl Object for WlDataDevice {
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
        use wl_data_device::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            StartDrag { source, origin, icon, serial } => {
                start_drag(&mut self, client, state, dispatcher, source, origin, icon, serial)?;
            }
            SetSelection { source, serial } => {
                set_selection(&mut self, client, state, dispatcher, source, serial)?;
            }
            Release => {
                if let Some(data_device) = client.resolve(self.id, state) {
                    if let Some(seat_state) = state.seats.get_mut(self.seat) {
                        seat_state.unregister_data_device(data_device);
                    }
                }
                if let Some(offer) = self.selection_offer.take() {
                    if offer.exists(state) {
                        WlDataOffer::make_selection_offer_inert(offer, state);
                    }
                }
                if let Some(offer) = self.drag_offer.take() {
                    if offer.exists(state) {
                        client.detach_drag_offer(state, dispatcher, offer);
                    }
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}

fn set_selection(
    data_device: &mut WlDataDevice,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    source: WlDataSourceId,
    serial: u32,
) -> RequestResult {
    let seat = data_device.seat();
    if !state.seats.contains(seat) {
        return Ok(());
    }
    if !state.seats[seat]
        .keyboard_focus()
        .is_some_and(|focus| focus.client_id() == client.client_id())
    {
        return Ok(());
    }
    if !state.seats[seat].validate_selection_serial(serial) {
        return Ok(());
    }
    if !state.seats[seat].validate_client_serial(client.client_id(), serial) {
        return Ok(());
    }

    let next_selection = match source.to_opt() {
        None => None,
        Some(source) => {
            let source = client.resolve_or_disconnect(source, state, dispatcher)?;
            let mut source_object = source.grab(state);
            if source_object.dnd_actions() != 0 {
                client.protocol_violation_disconnect(
                    dispatcher,
                    source.wayland_id().into(),
                    crate::protocol_generated::wl_data_source::Error::InvalidSource as u32,
                    "selection source must not set drag-and-drop actions",
                );
                return Ok(());
            }
            if source_object.toplevel_drag().is_some() {
                client.protocol_violation_disconnect(
                    dispatcher,
                    source.wayland_id().into(),
                    crate::protocol_generated::wl_data_source::Error::InvalidSource as u32,
                    "source is used for xdg_toplevel_drag",
                );
                return Ok(());
            }
            // Real clients sometimes reuse the same wl_data_source object for multiple
            // selection operations. wlroots and Smithay are intentionally permissive
            // here, so we keep the source usable instead of disconnecting.
            source_object.set_used(SourceUse::Selection);
            Some(SelectionSourceState::WlData(source))
        }
    };

    let previous = state.seats[seat].replace_selection_source(next_selection, serial);
    if let Some(previous) = previous {
        previous.cancelled(dispatcher);
    }

    state.seats[seat].publish_clipboard_selection(dispatcher, None);

    Ok(())
}

fn start_drag(
    data_device: &mut WlDataDevice,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    source: WlDataSourceId,
    origin: WlSurfaceId,
    icon: WlSurfaceId,
    serial: u32,
) -> RequestResult {
    use crate::state::{DragPhase, DragSource, DragState};

    let seat = data_device.seat();
    if !state.seats.contains(seat) {
        return Ok(());
    }

    if state.session_lock.input_gated() {
        return Ok(());
    }

    let origin = client.resolve_or_disconnect(origin, state, dispatcher)?;
    if !state.seats[seat].validate_data_transfer_serial(origin, serial) {
        return Ok(());
    }

    let source: Option<Resolved<WlDataSourceId>> = match source.to_opt() {
        None => None,
        Some(source) => {
            let source = client.resolve_or_disconnect(source, state, dispatcher)?;
            let source_object = source.ref_mut(state);
            // Some clients incorrectly recycle a wl_data_source across multiple drags.
            // We stay compatible with wlroots/Smithay and accept that reuse instead of
            // disconnecting the client for a protocol nicety.
            source_object.set_used(SourceUse::Drag);
            Some(source)
        }
    };

    let icon: Option<Resolved<WlSurfaceId>> = match icon.to_opt() {
        None => None,
        Some(icon) => {
            let icon = client.resolve_or_disconnect(icon, state, dispatcher)?;
            let icon_surface = icon.ref_mut(state);
            if icon_surface.set_dnd_icon_role().is_err() {
                client.protocol_violation_disconnect(
                    dispatcher,
                    data_device.id.into(),
                    wl_data_device::Error::Role as u32,
                    "drag icon surface already has another role",
                );
                return Ok(());
            }
            Some(icon)
        }
    };

    if state.seats[seat].active_drag().is_some() {
        seat::cancel_active_drag(state, dispatcher, seat, None);
    }

    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    let client_id = client.client_id();
    state.seats[seat].clear_dnd_icon_outputs_hint();
    state.seats[seat].set_active_drag(DragState {
        source: source
            .map(|source| DragSource::DataSource { source })
            .unwrap_or(DragSource::None { initiator_client_id: client_id }),
        origin_surface: origin,
        icon_surface: icon,
        target: None,
        negotiation: Default::default(),
        phase: DragPhase::Dragging,
    });
    if let Some(source) = source {
        crate::input::toplevel_drag::begin(state, dispatcher, seat, source, origin);
    }
    if icon.is_some() {
        dispatcher.dispatch_to(client_id, ClientAction::RefreshSurfaceOutputs);
        crate::drm::request_active_output_for_seat(state, seat, dispatcher);
    }
    seat::refresh_active_drag_focus(state, dispatcher, seat, 0);

    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::{set_selection, start_drag, WlDataDevice},
        crate::{
            clients::{Client, ClientAction, ClientId, DataSourceClientEvent, RawEvent, Resolved},
            object::{Object, RequestResult},
            protocol_generated::{
                WlDataDeviceId, WlDataOfferId, WlDataSourceId, WlSeatId, WlSurfaceId,
            },
            runner::{Dispatcher, Model},
            seat::{handle_keyboard_key, set_keyboard_focus_from_surface, SurfaceFocus},
            state::{
                DataOfferRole, DragNegotiationState, DragPhase, DragSource, DragState,
                DragTargetState, ObjectId, State,
            },
            test_support::{state_for_tests, test_client_and_dispatcher, test_resolved_wl_surface},
            wayland_objects::{
                wl_data_offer::{tests::destroy_request, WlDataOffer},
                wl_data_source::WlDataSource,
                wl_surface::WlSurface,
            },
        },
    };

    fn release_request(data_device_id: WlDataDeviceId) -> crate::clients::RawRequest<'static> {
        let event = RawEvent::new(data_device_id.into(), 2, 0);
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn request(
        object: impl Into<crate::protocol_generated::WaylandId>,
        opcode: u16,
        values: &[u32],
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(object.into(), opcode, values.len());
        for value in values {
            event.uint(*value);
        }
        (&*event.into_bytes()).try_into().unwrap()
    }

    #[test]
    fn set_selection_requires_keyboard_focus() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut data_device = WlDataDevice::new(WlDataDeviceId::from(2), WlSeatId::from(2), 3);
        let source_id = WlDataSourceId::from(3);

        client.insert_object(&mut state, WlDataSource::new(source_id, client.client_id(), 3));

        set_selection(
            &mut data_device,
            &mut client,
            &mut state,
            &mut client_dispatcher,
            source_id,
            41,
        );

        assert!(state.seats.seat0.selection_source().is_none());
    }

    #[test]
    fn selections_are_per_seat() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let seat1 = state.seats.insert_test_seat("seat1");
        let origin_id = WlSurfaceId::from(10);
        let (surface, _) =
            client.insert_object(&mut state, WlSurface::new(origin_id, client.client_id(), 6));
        let (device1, _) = client.insert_object(
            &mut state,
            WlDataDevice::new(WlDataDeviceId::from(3), WlSeatId::from(3), 3).on_seat(seat1),
        );
        state.seats[seat1].register_data_device(device1);
        {
            let mut setup_dispatcher = client.test_dispatcher(&mut dispatcher);
            set_keyboard_focus_from_surface(
                &mut state,
                &mut setup_dispatcher,
                seat1,
                Some(SurfaceFocus::new(surface)),
            );
        }
        let serial = state.seats[seat1].next_serial();
        state.seats[seat1].record_client_serial(client.client_id(), serial);

        let source_id = WlDataSourceId::from(4);
        client.insert_object(&mut state, WlDataSource::new(source_id, client.client_id(), 3));
        let mut data_device =
            WlDataDevice::new(WlDataDeviceId::from(3), WlSeatId::from(3), 3).on_seat(seat1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        set_selection(
            &mut data_device,
            &mut client,
            &mut state,
            &mut client_dispatcher,
            source_id,
            serial,
        );

        assert!(state.seats[seat1].selection_source().is_some());
        assert!(state.seats.seat0.selection_source().is_none());
    }

    #[test]
    fn start_drag_rejects_keyboard_serial_without_pointer_grab() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut setup_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut data_device = WlDataDevice::new(WlDataDeviceId::from(2), WlSeatId::from(2), 3);
        let origin_id = WlSurfaceId::from(10);

        client.insert_object(&mut state, WlSurface::new(origin_id, client.client_id(), 6));
        set_keyboard_focus_from_surface(
            &mut state,
            &mut setup_dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(SurfaceFocus::new(Resolved::new(
                client.client_id(),
                origin_id,
                client.object_id(origin_id),
            ))),
        );
        drop(setup_dispatcher);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 30, 1, 100);
        let serial = state.seats.seat0.last_keyboard_trigger_serial().unwrap();

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        start_drag(
            &mut data_device,
            &mut client,
            &mut state,
            &mut client_dispatcher,
            WlDataSourceId::from(0),
            origin_id,
            WlSurfaceId::from(0),
            serial,
        );

        assert!(state.seats.seat0.active_drag().is_none());
    }

    #[test]
    fn set_selection_accepts_older_issued_serial() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut setup_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut data_device = WlDataDevice::new(WlDataDeviceId::from(2), WlSeatId::from(2), 3);
        let source_id = WlDataSourceId::from(3);
        let surface_id = WlSurfaceId::from(10);

        client.insert_object(&mut state, WlDataSource::new(source_id, client.client_id(), 3));
        client.insert_object(&mut state, WlSurface::new(surface_id, client.client_id(), 6));
        set_keyboard_focus_from_surface(
            &mut state,
            &mut setup_dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(SurfaceFocus::new(Resolved::new(
                client.client_id(),
                surface_id,
                client.object_id(surface_id),
            ))),
        );
        drop(setup_dispatcher);

        state
            .seats
            .seat0
            .record_client_serial(client.client_id(), 40);
        state
            .seats
            .seat0
            .record_client_serial(client.client_id(), 41);
        state
            .seats
            .seat0
            .record_client_serial(client.client_id(), 42);

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        set_selection(
            &mut data_device,
            &mut client,
            &mut state,
            &mut client_dispatcher,
            source_id,
            40,
        );

        assert!(state.seats.seat0.selection_source().is_some());
    }

    #[test]
    fn release_runs_drag_offer_cleanup() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(2);
        let data_device_id = WlDataDeviceId::from(2);
        let offer_id = crate::protocol_generated::WlDataOfferId::from(20);
        let source_id = WlDataSourceId::from(10);
        let source_client_id = ClientId::from_raw(1);

        let (data_device_resolved, _) = client
            .insert_object(&mut state, WlDataDevice::new(data_device_id, WlSeatId::from(2), 2));
        let data_device_object_id = data_device_resolved.object_id();
        let _ = client.insert_object(
            &mut state,
            WlDataOffer::new(
                offer_id,
                2,
                DataOfferRole::Drag,
                Some(Resolved::new(source_client_id, source_id, ObjectId::from(0usize))),
            ),
        );

        state.seats.seat0.register_data_device(Resolved::new(
            client.client_id(),
            data_device_id,
            data_device_object_id,
        ));
        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::DataSource {
                source: Resolved::new(source_client_id, source_id, ObjectId::from(0usize)),
            },
            origin_surface: test_resolved_wl_surface(source_client_id, 30, ObjectId::from(30usize)),
            icon_surface: None,
            target: Some(DragTargetState {
                surface: test_resolved_wl_surface(client.client_id(), 31, ObjectId::from(0usize)),
            }),
            negotiation: DragNegotiationState {
                offer_ids: vec![Resolved::new(
                    client.client_id(),
                    offer_id,
                    client.object_id(offer_id),
                )],
                accepted_mime: Some("text/plain".to_string()),
                destination_actions: 0,
                preferred_action: 0,
                compositor_action: 0,
                chosen_action: crate::protocol_generated::wl_data_device_manager::DndAction::Copy
                    as u32,
                finished: false,
                has_finish_capable_offer: false,
            },
            phase: DragPhase::DropSent,
        });

        {
            let mut data_device = state
                .objects
                .grab_object::<WlDataDevice>(data_device_object_id);
            data_device.set_drag_offer(Some(Resolved::new(
                client.client_id(),
                offer_id,
                client.object_id(offer_id),
            )));
        }

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let data_device = state
            .objects
            .grab_object::<WlDataDevice>(data_device_object_id);
        data_device.on(
            &mut client,
            &mut state,
            release_request(data_device_id),
            &mut client_dispatcher,
        );

        assert!(state.seats.seat0.active_drag().is_none());
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            source_client_id,
            |action| {
                matches!(
                    action,
                    ClientAction::DataSourceEvent {
                        source: queued_source,
                        event: DataSourceClientEvent::DndFinished,
                    }                     if queued_source.wayland_id() == source_id
                )
            }
        ));
    }

    #[test]
    fn release_keeps_drag_offer_until_client_destroys_it() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(2);
        let data_device_id = WlDataDeviceId::from(2);
        let offer_id = WlDataOfferId::from(0xff00_0000);
        let source_id = WlDataSourceId::from(10);
        let source_client_id = ClientId::from_raw(1);

        let (data_device, _) = client
            .insert_object(&mut state, WlDataDevice::new(data_device_id, WlSeatId::from(2), 3));
        let data_device_object_id = data_device.object_id();
        let (offer, _) = client.insert_object(
            &mut state,
            WlDataOffer::new(
                offer_id,
                3,
                DataOfferRole::Drag,
                Some(Resolved::new(source_client_id, source_id, ObjectId::from(0usize))),
            ),
        );
        state.seats.seat0.register_data_device(data_device);
        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::DataSource {
                source: Resolved::new(source_client_id, source_id, ObjectId::from(0usize)),
            },
            origin_surface: test_resolved_wl_surface(source_client_id, 30, ObjectId::from(30usize)),
            icon_surface: None,
            target: Some(DragTargetState {
                surface: test_resolved_wl_surface(client.client_id(), 31, ObjectId::from(0usize)),
            }),
            negotiation: DragNegotiationState {
                offer_ids: vec![offer],
                accepted_mime: None,
                destination_actions: 0,
                preferred_action: 0,
                compositor_action: 0,
                chosen_action: 0,
                finished: false,
                has_finish_capable_offer: true,
            },
            phase: DragPhase::Dragging,
        });
        data_device.ref_mut(&mut state).set_drag_offer(Some(offer));

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let data_device = state
                .objects
                .grab_object::<WlDataDevice>(data_device_object_id);
            data_device
                .on(
                    &mut client,
                    &mut state,
                    release_request(data_device_id),
                    &mut client_dispatcher,
                )
                .unwrap();
        }

        assert!(!client.contains_object(data_device_id, &state));
        assert!(client.contains_object(offer_id, &state));
        assert!(client.ref_object(offer_id, &state).is_detached());

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client_dispatcher.set_requester_object_id_for_tests(offer_id.into());
            let offer_obj = state.objects.grab_object::<WlDataOffer>(offer.object_id());
            offer_obj
                .on(&mut client, &mut state, destroy_request(offer_id), &mut client_dispatcher)
                .unwrap();
        }
        assert!(!client.contains_object(offer_id, &state));
    }

    #[test]
    fn destroying_the_previous_selection_offer_after_a_refresh_is_valid() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let data_device_id = WlDataDeviceId::from(2);
        let (data_device, _) = client
            .insert_object(&mut state, WlDataDevice::new(data_device_id, WlSeatId::from(2), 3));
        state.seats.seat0.register_data_device(data_device);
        client.insert_object(
            &mut state,
            WlDataSource::new(WlDataSourceId::from(3), client.client_id(), 3),
        );
        client.insert_object(
            &mut state,
            WlDataSource::new(WlDataSourceId::from(4), client.client_id(), 3),
        );
        let surface_id = WlSurfaceId::from(10);
        client.insert_object(&mut state, WlSurface::new(surface_id, client.client_id(), 6));
        {
            let mut setup = Dispatcher::default();
            let mut setup_dispatcher = client.test_dispatcher(&mut setup);
            set_keyboard_focus_from_surface(
                &mut state,
                &mut setup_dispatcher,
                crate::seats::SeatId::SEAT0,
                Some(SurfaceFocus::new(Resolved::new(
                    client.client_id(),
                    surface_id,
                    client.object_id(surface_id),
                ))),
            );
        }
        state
            .seats
            .seat0
            .record_client_serial(client.client_id(), 40);
        state
            .seats
            .seat0
            .record_client_serial(client.client_id(), 41);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .grab_object(data_device_id, &mut state)
                .on(
                    &mut client,
                    &mut state,
                    request(data_device_id, 1, &[3, 40]),
                    &mut client_dispatcher,
                )
                .unwrap();
            client
                .grab_object(data_device_id, &mut state)
                .on(
                    &mut client,
                    &mut state,
                    request(data_device_id, 1, &[4, 41]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        client
            .process(
                &mut state,
                ClientAction::RefreshDataDeviceSelection { seat: crate::seats::SeatId::SEAT0 },
                &mut dispatcher,
            )
            .unwrap();
        let previous_offer = client
            .ref_object(data_device_id, &state)
            .selection_offer()
            .unwrap();
        client
            .process(
                &mut state,
                ClientAction::RefreshDataDeviceSelection { seat: crate::seats::SeatId::SEAT0 },
                &mut dispatcher,
            )
            .unwrap();
        let current_offer = client
            .ref_object(data_device_id, &state)
            .selection_offer()
            .unwrap();
        assert_ne!(previous_offer.wayland_id(), current_offer.wayland_id());
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client
                .grab_object(previous_offer.wayland_id(), &mut state)
                .on(
                    &mut client,
                    &mut state,
                    request(previous_offer.wayland_id(), 2, &[]),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(!crate::capture::test_closed(&dispatcher, &client));
    }

    #[test]
    fn set_selection_on_a_removed_seat_is_ignored() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut data_device = WlDataDevice::new(WlDataDeviceId::from(2), WlSeatId::from(2), 3)
            .on_seat(crate::seats::SeatId::TOMBSTONE);
        let source_id = WlDataSourceId::from(3);
        client.insert_object(&mut state, WlDataSource::new(source_id, client.client_id(), 3));
        set_selection(
            &mut data_device,
            &mut client,
            &mut state,
            &mut client_dispatcher,
            source_id,
            41,
        );
        assert!(state.seats.seat0.selection_source().is_none());
        assert!(state.seats.tombstone_is_pristine());
    }

    #[test]
    fn start_drag_on_a_removed_seat_is_ignored() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut data_device = WlDataDevice::new(WlDataDeviceId::from(2), WlSeatId::from(2), 3)
            .on_seat(crate::seats::SeatId::TOMBSTONE);
        let origin_id = WlSurfaceId::from(10);
        client.insert_object(&mut state, WlSurface::new(origin_id, client.client_id(), 6));
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        start_drag(
            &mut data_device,
            &mut client,
            &mut state,
            &mut client_dispatcher,
            WlDataSourceId::from(0),
            origin_id,
            WlSurfaceId::from(0),
            1,
        );
        assert!(state.seats.seat0.active_drag().is_none());
        assert!(state.seats.tombstone_is_pristine());
    }
}
