use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{zwlr_output_power_v1, WaylandId, ZwlrOutputPowerV1Id},
    state::{OutputId, State},
    wayland_objects::wl_display::WlDisplay,
};

/// One power control. Any number may exist per output (not exclusive).
#[derive(Debug)]
pub struct ZwlrOutputPowerV1 {
    id: ZwlrOutputPowerV1Id,
    /// `None` after `failed`; the object then ignores `set_mode` until destroyed.
    output_id: Option<OutputId>,
}

impl ZwlrOutputPowerV1 {
    pub fn new(id: ZwlrOutputPowerV1Id, output_id: Option<OutputId>) -> Self {
        Self { id, output_id }
    }

    pub fn output_id(&self) -> Option<OutputId> {
        self.output_id
    }

    pub fn send_mode(&self, powered: bool, dispatcher: &mut ClientDispatcher) {
        let mode = if powered {
            zwlr_output_power_v1::Mode::On as u32
        } else {
            zwlr_output_power_v1::Mode::Off as u32
        };
        self.send_event(zwlr_output_power_v1::Event::Mode { mode }, dispatcher);
    }

    pub fn send_failed(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwlr_output_power_v1::Event::Failed, dispatcher);
    }

    /// The output is gone. Sends `failed` once.
    pub fn fail(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.output_id.take().is_some() {
            self.send_failed(dispatcher);
        }
    }

    fn set_mode(
        this: Resolved<ZwlrOutputPowerV1Id>,
        client: &mut Client,
        state: &mut State,
        mode: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let on = if mode == zwlr_output_power_v1::Mode::On as u32 {
            true
        } else if mode == zwlr_output_power_v1::Mode::Off as u32 {
            false
        } else {
            client.protocol_violation_disconnect(
                dispatcher,
                this.wayland_id().into(),
                zwlr_output_power_v1::Error::InvalidMode as u32,
                format!("zwlr_output_power_v1.set_mode: invalid mode {mode}"),
            );
            return;
        };
        let Some(output_id) = this.rref(state).output_id else {
            return;
        };
        if state.outputs.try_get(output_id).is_none() {
            return;
        }
        if !crate::output_power::set_output_power(state, dispatcher, output_id, on) {
            this.rref(state)
                .send_mode(state.output_powered(output_id), dispatcher);
        }
    }
}

impl WaylandObject for ZwlrOutputPowerV1 {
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
        use zwlr_output_power_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetMode { mode } => Self::set_mode(this, client, state, mode, dispatcher),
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

crate::object::impl_object_for_wayland!(ZwlrOutputPowerV1);
