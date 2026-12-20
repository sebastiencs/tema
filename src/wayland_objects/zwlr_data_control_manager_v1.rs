//! `zwlr_data_control_manager_v1`, advertised at version 2.
//!
//! Version 1 binds still only see the clipboard. Version 2 also receives and
//! replaces the primary selection, without keyboard focus.

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwlr_data_control_manager_v1, Constants, NewId, WaylandId, ZwlrDataControlDeviceV1Id,
        ZwlrDataControlManagerV1Id, ZwlrDataControlSourceV1Id,
    },
    seats::SeatId,
    state::State,
    wayland_objects::{
        wl_display::WlDisplay, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
    },
};

/// Clipboard and primary selection. Version 1 clients still bind and never
/// receive `primary_selection`.
pub const ADVERTISED_VERSION: u32 = 2;

#[derive(Debug)]
pub struct ZwlrDataControlManagerV1Global;

impl ZwlrDataControlManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwlrDataControlManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZwlrDataControlManagerV1::INTERFACE_NAME, ADVERTISED_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = ZwlrDataControlManagerV1Id::from(id);
        client.insert_object(state, ZwlrDataControlManagerV1::new(id, version));
    }
}

#[derive(Debug)]
pub struct ZwlrDataControlManagerV1 {
    id: ZwlrDataControlManagerV1Id,
    version: u32,
}

impl ZwlrDataControlManagerV1 {
    pub fn new(id: ZwlrDataControlManagerV1Id, version: u32) -> Self {
        Self { id, version }
    }
}

impl WaylandObject for ZwlrDataControlManagerV1 {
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
        use zwlr_data_control_manager_v1::Request::*;

        let version = this.rref(state).version;
        match client.parse::<Self>(req, dispatcher)? {
            CreateDataSource { id } => {
                client.insert_object(state, ZwlrDataControlSourceV1::new(id, version.min(1)));
            }
            GetDataDevice { id, seat } => {
                let resolved_seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                let seat_id = resolved_seat
                    .try_ref(state)
                    .map(|seat| seat.seat())
                    .unwrap_or(SeatId::TOMBSTONE);
                let (device, _) = client.insert_object(
                    state,
                    ZwlrDataControlDeviceV1::new(id, seat, version).on_seat(seat_id),
                );
                if !state.seats.contains(seat_id) {
                    return Ok(());
                }
                state.seats[seat_id].register_data_control_device(device);
                dispatcher.dispatch_to(
                    client.client_id(),
                    ClientAction::RefreshDataControlSelection { seat: seat_id },
                );
                dispatcher.dispatch_to(
                    client.client_id(),
                    ClientAction::RefreshDataControlPrimarySelection { seat: seat_id },
                );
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

crate::object::impl_object_for_wayland!(ZwlrDataControlManagerV1);
