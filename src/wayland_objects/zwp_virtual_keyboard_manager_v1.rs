//! `zwp_virtual_keyboard_manager_v1`.
//!
//! Advertised to every client. [`State::client_allows_virtual_keyboard`] is
//! the gate, and today it returns true.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_virtual_keyboard_manager_v1, Constants, NewId, WaylandId, ZwpVirtualKeyboardManagerV1Id,
    },
    seats::SeatId,
    state::State,
    wayland_objects::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

#[derive(Debug)]
pub struct ZwpVirtualKeyboardManagerV1Global;

impl ZwpVirtualKeyboardManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwpVirtualKeyboardManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ZwpVirtualKeyboardManagerV1::INTERFACE_NAME,
            ZwpVirtualKeyboardManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        if !state.client_allows_virtual_keyboard(client) {
            client.protocol_violation_disconnect(
                dispatcher,
                WaylandId::from(u32::from(id)),
                zwp_virtual_keyboard_manager_v1::Error::Unauthorized as u32,
                "client is not allowed to bind zwp_virtual_keyboard_manager_v1",
            );
            return;
        }
        client.insert_object(
            state,
            ZwpVirtualKeyboardManagerV1::new(ZwpVirtualKeyboardManagerV1Id::from(id), version),
        );
    }
}

#[derive(Debug)]
pub struct ZwpVirtualKeyboardManagerV1 {
    id: ZwpVirtualKeyboardManagerV1Id,
    version: u32,
}

impl ZwpVirtualKeyboardManagerV1 {
    pub fn new(id: ZwpVirtualKeyboardManagerV1Id, version: u32) -> Self {
        Self { id, version }
    }
}

impl WaylandObject for ZwpVirtualKeyboardManagerV1 {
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
        use zwp_virtual_keyboard_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreateVirtualKeyboard { seat, id } => {
                let version = this.rref(state).version;
                let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                let seat = seat
                    .try_ref(state)
                    .map(|seat| seat.seat())
                    .unwrap_or(SeatId::TOMBSTONE);
                client.insert_object(state, ZwpVirtualKeyboardV1::new(id, version).on_seat(seat));
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZwpVirtualKeyboardManagerV1);
