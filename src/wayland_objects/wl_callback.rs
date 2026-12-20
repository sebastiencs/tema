use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{RequestResult, WaylandObject},
    protocol_generated::{wl_callback, WaylandId, WlCallbackId},
    state::State,
};

#[derive(Debug)]
pub struct WlCallback {
    id: WlCallbackId,
}

impl WlCallback {
    pub fn new(id: WlCallbackId) -> Self {
        Self { id }
    }

    pub fn done(&self, callback_data: u32, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_callback::Event::Done { callback_data }, dispatcher);
    }
}

impl WaylandObject for WlCallback {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        _this: Resolved<Self::Id>,
        _: &mut Client,
        _: &mut State,
        _: RawRequest,
        _: &mut ClientDispatcher,
    ) -> RequestResult {
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WlCallback);
