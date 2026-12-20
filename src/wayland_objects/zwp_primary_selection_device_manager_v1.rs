//! `zwp_primary_selection_device_manager_v1`.
//!
//! The global is version 1. A device created for the keyboard-focused client
//! receives the current primary selection immediately. Other clients receive it
//! when they gain keyboard focus.

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_primary_selection_device_manager_v1, Constants, NewId, WaylandId,
        ZwpPrimarySelectionDeviceManagerV1Id, ZwpPrimarySelectionDeviceV1Id,
        ZwpPrimarySelectionSourceV1Id,
    },
    seats::SeatId,
    state::State,
    wayland_objects::{
        wl_display::WlDisplay, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
    },
};

#[derive(Debug)]
pub struct ZwpPrimarySelectionDeviceManagerV1Global;

impl ZwpPrimarySelectionDeviceManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwpPrimarySelectionDeviceManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ZwpPrimarySelectionDeviceManagerV1::INTERFACE_NAME,
            ZwpPrimarySelectionDeviceManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = ZwpPrimarySelectionDeviceManagerV1Id::from(id);
        client.insert_object(state, ZwpPrimarySelectionDeviceManagerV1::new(id, version));
    }
}

#[derive(Debug)]
pub struct ZwpPrimarySelectionDeviceManagerV1 {
    id: ZwpPrimarySelectionDeviceManagerV1Id,
    version: u32,
}

impl ZwpPrimarySelectionDeviceManagerV1 {
    pub fn new(id: ZwpPrimarySelectionDeviceManagerV1Id, version: u32) -> Self {
        Self { id, version }
    }
}

impl WaylandObject for ZwpPrimarySelectionDeviceManagerV1 {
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
        use zwp_primary_selection_device_manager_v1::Request::*;

        let version = this.rref(state).version;
        match client.parse::<Self>(req, dispatcher)? {
            CreateSource { id } => {
                client.insert_object(state, ZwpPrimarySelectionSourceV1::new(id, version.min(1)));
            }
            GetDevice { id, seat } => {
                let resolved_seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                let seat_id = resolved_seat
                    .try_ref(state)
                    .map(|seat| seat.seat())
                    .unwrap_or(SeatId::TOMBSTONE);
                let (device, _) = client.insert_object(
                    state,
                    ZwpPrimarySelectionDeviceV1::new(id, seat, version).on_seat(seat_id),
                );
                if !state.seats.contains(seat_id) {
                    return Ok(());
                }
                state.seats[seat_id].register_primary_selection_device(device);
                if state.seats[seat_id]
                    .keyboard_focus()
                    .is_some_and(|focus| focus.client_id() == client.client_id())
                {
                    dispatcher.dispatch_to(
                        client.client_id(),
                        ClientAction::RefreshPrimarySelection { seat: seat_id },
                    );
                }
            }
            Destroy => {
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

crate::object::impl_object_for_wayland!(ZwpPrimarySelectionDeviceManagerV1);
