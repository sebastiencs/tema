use crate::{
    clients::{Client, ClientAction, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wl_data_device_manager, wl_display, Constants, NewId, WaylandId, WlDataDeviceId,
        WlDataDeviceManagerId,
    },
    seats::SeatId,
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_data_device::WlDataDevice, wl_data_source::WlDataSource, wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct WlDataDeviceManagerGlobal;

impl WlDataDeviceManagerGlobal {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self {})
    }
}

impl Global for WlDataDeviceManagerGlobal {
    fn interface(&self) -> (&'static str, u32) {
        (WlDataDeviceManager::INTERFACE_NAME, WlDataDeviceManager::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = WlDataDeviceManagerId::from(id);
        client.insert_object(state, WlDataDeviceManager { id, version });
    }
}

#[derive(Debug)]
pub struct WlDataDeviceManager {
    id: WlDataDeviceManagerId,
    version: u32,
}

impl Object for WlDataDeviceManager {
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
        use wl_data_device_manager::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreateDataSource { id } => {
                client
                    .insert_object(state, WlDataSource::new(id, client.client_id(), self.version));
            }
            GetDataDevice { id, seat } => {
                let resolved_seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                let seat_id = resolved_seat
                    .try_ref(state)
                    .map(|seat| seat.seat())
                    .unwrap_or(SeatId::TOMBSTONE);
                let _ = client.insert_object(
                    state,
                    WlDataDevice::new(WlDataDeviceId::from(id), seat, self.version)
                        .on_seat(seat_id),
                );
                if !state.seats.contains(seat_id) {
                    return Ok(()); // inert device: never registered, never refreshed
                }
                let data_device = client.resolve(WlDataDeviceId::from(id), state).unwrap();
                state.seats[seat_id].register_data_device(data_device);
                if state.seats[seat_id]
                    .keyboard_focus()
                    .is_some_and(|focus| focus.client_id() == client.client_id())
                {
                    dispatcher.dispatch_to(
                        client.client_id(),
                        ClientAction::RefreshDataDeviceSelection { seat: seat_id },
                    );
                }
            }
            Release => {
                if self.version < wl_data_device_manager::RELEASE_SINCE {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        "wl_data_device_manager.release requires wl_data_device_manager version >= 4",
                    );
                    return Ok(());
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::WlDataDeviceManager,
        crate::{
            clients::{Client, ClientAction, ClientId, ClientManagerAction, RawEvent, Resolved},
            object::Object,
            protocol_generated::{WlDataDeviceId, WlDataDeviceManagerId, WlDataSourceId, WlSeatId},
            runner::Dispatcher,
            seat::{set_keyboard_focus_from_surface, SurfaceFocus},
            state::State,
            test_support::state_for_tests,
            wayland_objects::{
                wl_data_source::WlDataSource, wl_seat::WlSeat, wl_surface::WlSurface,
            },
        },
    };

    fn get_data_device_request(
        manager_id: WlDataDeviceManagerId,
        data_device_id: WlDataDeviceId,
        seat_id: WlSeatId,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(manager_id.into(), 1, 2);
        event.id(data_device_id);
        event.id(seat_id);
        (&*event.into_bytes()).try_into().unwrap()
    }

    fn insert_surface(state: &mut State, client: &mut Client, surface_id: u32) {
        client.insert_object(state, WlSurface::new(surface_id.into(), client.client_id(), 6));
    }

    #[test]
    fn focused_client_get_data_device_queues_selection_refresh() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(7));
        let mut dispatcher = Dispatcher::default();
        let seat_id = WlSeatId::from(2);
        let manager_id = WlDataDeviceManagerId::from(3);

        client.insert_object(&mut state, WlSeat::new(seat_id));
        insert_surface(&mut state, &mut client, 99);
        {
            let mut setup_dispatcher = client.test_dispatcher(&mut dispatcher);
            set_keyboard_focus_from_surface(
                &mut state,
                &mut setup_dispatcher,
                crate::seats::SeatId::SEAT0,
                Some(SurfaceFocus::new(Resolved::new(
                    client.client_id(),
                    crate::protocol_generated::WlSurfaceId::from(99u32),
                    client.object_id(crate::protocol_generated::WlSurfaceId::from(99u32)),
                ))),
            );
        }
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlDataDeviceManager { id: manager_id, version: 3 });
        client.grab_object(manager_id, &mut state).on(
            &mut client,
            &mut state,
            get_data_device_request(manager_id, WlDataDeviceId::from(4), seat_id),
            &mut client_dispatcher,
        );

        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                matches!(
                    action,
                    ClientAction::RefreshDataDeviceSelection { seat: crate::seats::SeatId::SEAT0 }
                )
            }
        ));
    }

    #[test]
    fn get_data_device_on_seat1_registers_and_refreshes_seat1() {
        let mut state = state_for_tests();
        let seat1 = state.seats.insert_test_seat("seat1");
        let mut client = Client::new_for_tests(ClientId::from_raw(7));
        let mut dispatcher = Dispatcher::default();
        let seat_id = WlSeatId::from(2);
        let manager_id = WlDataDeviceManagerId::from(3);

        client.insert_object(&mut state, WlSeat::new_on(seat_id, seat1));
        insert_surface(&mut state, &mut client, 99);
        {
            let mut setup_dispatcher = client.test_dispatcher(&mut dispatcher);
            set_keyboard_focus_from_surface(
                &mut state,
                &mut setup_dispatcher,
                seat1,
                Some(SurfaceFocus::new(Resolved::new(
                    client.client_id(),
                    crate::protocol_generated::WlSurfaceId::from(99u32),
                    client.object_id(crate::protocol_generated::WlSurfaceId::from(99u32)),
                ))),
            );
        }
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlDataDeviceManager { id: manager_id, version: 3 });
        client.grab_object(manager_id, &mut state).on(
            &mut client,
            &mut state,
            get_data_device_request(manager_id, WlDataDeviceId::from(4), seat_id),
            &mut client_dispatcher,
        );

        assert!(dispatcher.test_has_queued_action::<ClientAction>(|action| {
            matches!(action, ClientAction::RefreshDataDeviceSelection { seat } if *seat == seat1)
        }));
        assert!(!dispatcher.test_has_queued_action::<ClientAction>(|action| {
            matches!(
                action,
                ClientAction::RefreshDataDeviceSelection { seat }
                    if *seat == crate::seats::SeatId::SEAT0
            )
        }));
        assert_eq!(
            state.seats[seat1]
                .data_device_resources(client.client_id())
                .len(),
            1
        );
        assert!(state.seats[crate::seats::SeatId::SEAT0]
            .data_device_resources(client.client_id())
            .is_empty());
    }

    #[test]
    fn get_data_device_rejects_non_seat_object() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(7));
        let mut dispatcher = Dispatcher::default();
        let manager_id = WlDataDeviceManagerId::from(3);

        client.insert_object(
            &mut state,
            WlDataSource::new(WlDataSourceId::from(2), client.client_id(), 3),
        );
        client.insert_object(&mut state, WlDataDeviceManager { id: manager_id, version: 3 });
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(manager_id.into());

        client.grab_object(manager_id, &mut state).on(
            &mut client,
            &mut state,
            get_data_device_request(manager_id, WlDataDeviceId::from(4), WlSeatId::from(2)),
            &mut client_dispatcher,
        );

        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::Close { id } if *id == client.client_id())
        }));
    }
}
