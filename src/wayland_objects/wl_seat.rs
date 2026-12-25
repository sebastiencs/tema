use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_keyboard, wl_seat, Constants as ProtocolConstants, NewId, WaylandId, WlPointerId,
        WlSeatId, WlTouchId,
    },
    seats::SeatId,
    state::State,
    wayland_objects::{
        wl_display::WlDisplay, wl_keyboard::WlKeyboard, wl_pointer::WlPointer, wl_touch::WlTouch,
    },
};

#[derive(Debug)]
pub struct WlSeatGlobal {
    seat: SeatId,
    /// Hidden from sandboxed clients: the wl_seat of a transient seat.
    sandbox_hidden: bool,
}

impl WlSeatGlobal {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self { seat: SeatId::SEAT0, sandbox_hidden: false })
    }

    pub(crate) fn for_seat(seat: SeatId) -> Box<dyn Global> {
        Box::new(Self { seat, sandbox_hidden: false })
    }

    /// The wl_seat global of an ext-transient-seat seat. Sandboxed clients
    /// never see it; Xwayland and other clients do.
    pub(crate) fn for_transient_seat(seat: SeatId) -> Box<dyn Global> {
        Box::new(Self { seat, sandbox_hidden: true })
    }
}

impl Global for WlSeatGlobal {
    fn interface(&self) -> (&'static str, u32) {
        (WlSeat::INTERFACE_NAME, WlSeat::INTERFACE_VERSION)
    }
    fn sandbox_hidden(&self) -> bool {
        self.sandbox_hidden
    }
    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let id = WlSeatId::from(id);
        let wl_seat = WlSeat { id, version, seat: self.seat };

        if state.seats.contains(self.seat) {
            wl_seat.send_capabilities(WlSeat::advertised_capabilities(), dispatcher);
            // `name` exists since wl_seat version 2; v1 clients (e.g. weston simple-egl) only
            // register the capabilities listener and libwayland aborts if we send opcode 1.
            if version >= wl_seat::NAME_SINCE {
                wl_seat.send_name(state.seats[self.seat].name(), dispatcher);
            }
        } else {
            // A seat that is gone has no devices and no name; its children are inert.
            wl_seat.send_capabilities(0, dispatcher);
        }

        client.insert_object(state, wl_seat);
    }
}

#[derive(Debug)]
pub struct WlSeat {
    id: WlSeatId,
    /// Version the client bound on `wl_seat`. Child objects (`wl_keyboard`, etc.) inherit it.
    version: u32,
    seat: SeatId,
}

impl WlSeat {
    pub fn new(id: WlSeatId) -> Self {
        Self {
            id,
            version: <Self as ProtocolConstants>::INTERFACE_VERSION,
            seat: SeatId::SEAT0,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_on(id: WlSeatId, seat: SeatId) -> Self {
        Self { seat, ..Self::new(id) }
    }

    pub(crate) fn seat(&self) -> SeatId {
        self.seat
    }
}

impl WaylandObject for WlSeat {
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
        use wl_seat::Request::*;

        let request = client.parse::<Self>(req, dispatcher)?;
        let (version, seat) = {
            let seat_obj = this.rref(state);
            (seat_obj.version, seat_obj.seat)
        };
        match request {
            GetPointer { id } => {
                let id = WlPointerId::from(id);
                let wl_pointer = WlPointer::new(id, version).on_seat(seat);
                let (pointer, _) = client.insert_object(state, wl_pointer);
                if state.seats.contains(seat) {
                    state.seats[seat].register_pointer(pointer);
                }
            }
            GetKeyboard { id } => {
                let wl_keyboard = WlKeyboard::new(id).on_seat(seat);
                let live = state.seats.contains(seat);
                let keymap = if live {
                    state.seats[seat]
                        .client_keymap(client.client_id())
                        .unwrap_or_else(|| state.xkb.keymap_blob())
                } else {
                    state.xkb.keymap_blob()
                };
                wl_keyboard.send_keymap_blob(&keymap, dispatcher);
                if live {
                    state.seats[seat].remember_client_keymap(client.client_id(), keymap);
                }
                // `repeat_info` exists since wl_keyboard version 4; v1–v3 clients (e.g. weston
                // simple-egl with wl_seat v1) have no listener slot and libwayland aborts.
                if version >= wl_keyboard::REPEAT_INFO_SINCE {
                    wl_keyboard.send_repeat_info_values(
                        state.config.input.keyboard.repeat_rate,
                        state.config.input.keyboard.repeat_delay,
                        dispatcher,
                    );
                }

                let (keyboard, _) = client.insert_object(state, wl_keyboard);
                if live {
                    state.seats[seat].register_keyboard(keyboard);
                }
            }
            GetTouch { id } => {
                // Touch is not advertised. The object stays inert so a client
                // that asks anyway still has a valid id to release.
                let version = version.min(<WlTouch as ProtocolConstants>::INTERFACE_VERSION);
                client.insert_object(state, WlTouch::new(id, version));
            }
            Release => {
                finish_data_control_devices(client, state, dispatcher, this.wayland_id(), seat);
                finish_ext_data_control_devices(client, state, dispatcher, this.wayland_id(), seat);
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
}

crate::object::impl_object_for_wayland!(WlSeat);

fn finish_data_control_devices(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    seat_id: WlSeatId,
    seat: SeatId,
) {
    use crate::wayland_objects::zwlr_data_control_offer_v1::inert_data_control_offer;

    let devices = state
        .seats
        .get(seat)
        .map(|seat| seat.data_control_devices(client.client_id()))
        .unwrap_or_default();
    for device in devices {
        let finish = device
            .try_ref(state)
            .is_some_and(|device_obj| device_obj.seat_id() == seat_id && !device_obj.is_inert());
        if !finish {
            continue;
        }
        let (offer, primary_offer) = {
            let mut device_obj = device.ref_mut(state);
            device_obj.finish(dispatcher);
            (device_obj.take_selection_offer(), device_obj.take_primary_offer())
        };
        if let Some(seat_state) = state.seats.get_mut(seat) {
            seat_state.unregister_data_control_device(device);
        }
        if let Some(offer) = offer {
            inert_data_control_offer(offer, state);
        }
        if let Some(offer) = primary_offer {
            inert_data_control_offer(offer, state);
        }
    }
}

fn finish_ext_data_control_devices(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    seat_id: WlSeatId,
    seat: SeatId,
) {
    use crate::wayland_objects::ext_data_control_offer_v1::inert_ext_data_control_offer;

    let devices = state
        .seats
        .get(seat)
        .map(|seat| seat.ext_data_control_devices(client.client_id()))
        .unwrap_or_default();
    for device in devices {
        let finish = device
            .try_ref(state)
            .is_some_and(|device_obj| device_obj.seat_id() == seat_id && !device_obj.is_inert());
        if !finish {
            continue;
        }
        let (offer, primary_offer) = {
            let mut device_obj = device.ref_mut(state);
            device_obj.finish(dispatcher);
            (device_obj.take_selection_offer(), device_obj.take_primary_offer())
        };
        if let Some(seat_state) = state.seats.get_mut(seat) {
            seat_state.unregister_ext_data_control_device(device);
        }
        if let Some(offer) = offer {
            inert_ext_data_control_offer(offer, state);
        }
        if let Some(offer) = primary_offer {
            inert_ext_data_control_offer(offer, state);
        }
    }
}

impl WlSeat {
    fn advertised_capabilities() -> u32 {
        use wl_seat::Capability::{Keyboard, Pointer};
        Keyboard as u32 | Pointer as u32
    }

    pub fn send_capabilities(&self, capabilities: u32, dispatcher: &mut ClientDispatcher) {
        let capabilites = wl_seat::Event::Capabilities { capabilities };
        self.send_event(capabilites, dispatcher);
    }

    pub fn send_name(&self, name: &str, dispatcher: &mut ClientDispatcher) {
        let name = wl_seat::Event::Name { name: name.to_string() };
        self.send_event(name, dispatcher);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, RawRequest},
        globals::Global,
        protocol_generated::{wl_seat, NewId, WlPointerId, WlSeatId, WlTouchId},
        runner::Dispatcher,
        seats::SeatId,
        test_support::{state_for_tests, test_client_and_dispatcher},
    };

    use super::{WlSeat, WlSeatGlobal};

    /// Strings of every `name` event (opcode 1) sent to `object`.
    fn name_events(dispatcher: &Dispatcher, object: u32) -> Vec<String> {
        let mut names = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            let mut offset = 0;
            while offset + 8 <= buffer.len() {
                let id = u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap());
                let header = u32::from_ne_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
                let size = (header >> 16) as usize;
                let opcode = header as u16;
                if size < 8 || offset + size > buffer.len() {
                    break;
                }
                if id == object && opcode == 1 {
                    let len =
                        u32::from_ne_bytes(buffer[offset + 8..offset + 12].try_into().unwrap())
                            as usize;
                    names.push(
                        String::from_utf8_lossy(&buffer[offset + 12..offset + 12 + len - 1])
                            .into_owned(),
                    );
                }
                offset += size;
            }
        });
        names
    }

    #[test]
    fn bind_sends_the_seat_name() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let global = WlSeatGlobal::new();
            global.bind(
                &mut client,
                &mut state,
                NewId::from(6),
                wl_seat::NAME_SINCE,
                &mut client_dispatcher,
            );
        }
        assert!(client.contains_object(WlSeatId::from(6), &state));
        assert_eq!(name_events(&dispatcher, 6), vec!["seat0".to_string()]);
    }

    #[test]
    fn get_pointer_records_the_seat() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (seat, _) = client.insert_object(&mut state, WlSeat::new(WlSeatId::from(3)));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let request = RawRequest {
            object_id: 3,
            request_id: 0,
            arguments: Arguments::from_words(VecDeque::from([8])),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                seat.wayland_id(),
                &mut state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
        let pointer = client
            .resolve(WlPointerId::from(8), &state)
            .expect("pointer object");
        assert_eq!(crate::seats::seat_of_wl_pointer(&state, pointer), Some(SeatId::SEAT0));
        assert!(state
            .seats
            .seat0
            .pointer_resources(ClientId::from_raw(1))
            .contains(&pointer));
    }

    #[test]
    fn advertised_capabilities_omit_touch() {
        let caps = WlSeat::advertised_capabilities();
        assert_eq!(caps & wl_seat::Capability::Touch as u32, 0);
        assert_ne!(caps & wl_seat::Capability::Pointer as u32, 0);
        assert_ne!(caps & wl_seat::Capability::Keyboard as u32, 0);
    }

    #[test]
    fn get_touch_creates_an_object_the_client_can_release() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (seat, _) = client.insert_object(&mut state, WlSeat::new(WlSeatId::from(3)));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let request = RawRequest {
            object_id: 3,
            request_id: 2,
            arguments: Arguments::from_words(VecDeque::from([8])),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                seat.wayland_id(),
                &mut state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(client.contains_object(WlTouchId::from(8), &state));

        let touch = client
            .resolve(WlTouchId::from(8), &state)
            .expect("inert touch object");
        let release = RawRequest {
            object_id: 8,
            request_id: 0,
            arguments: Arguments::from_words(VecDeque::new()),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                touch.wayland_id(),
                &mut state,
                release,
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(!client.contains_object(WlTouchId::from(8), &state));
    }
}
