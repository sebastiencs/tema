//! `zwlr_virtual_pointer_v1`. Placeholder: every request but `destroy` is
//! ignored. The real handler replaces this file in the next commit.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    object::{Object, Parser, RequestResult},
    protocol_generated::{zwlr_virtual_pointer_v1, WaylandId, ZwlrVirtualPointerV1Id},
    state::{GrabbedObject, OutputId, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwlrVirtualPointerV1 {
    id: ZwlrVirtualPointerV1Id,
    output: Option<OutputId>,
    inert: bool,
}

impl ZwlrVirtualPointerV1 {
    pub(crate) fn new(id: ZwlrVirtualPointerV1Id, output: Option<OutputId>, inert: bool) -> Self {
        Self { id, output, inert }
    }
}

impl Object for ZwlrVirtualPointerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_virtual_pointer_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            _ => {}
        }
        Ok(())
    }
}
