//! `zwlr_output_mode_v1`: one advertised mode of one head. Server-created.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{zwlr_output_mode_v1, WaylandId, ZwlrOutputHeadV1Id, ZwlrOutputModeV1Id},
    state::{OutputId, OutputMode, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwlrOutputModeV1 {
    id: ZwlrOutputModeV1Id,
    head: Resolved<ZwlrOutputHeadV1Id>,
    output_id: OutputId,
    mode: OutputMode,
    finished: bool,
}

impl ZwlrOutputModeV1 {
    pub(crate) fn new(
        id: ZwlrOutputModeV1Id,
        head: Resolved<ZwlrOutputHeadV1Id>,
        output_id: OutputId,
        mode: OutputMode,
    ) -> Self {
        Self { id, head, output_id, mode, finished: false }
    }

    pub(crate) fn output_id(&self) -> OutputId {
        self.output_id
    }

    pub(crate) fn head(&self) -> Resolved<ZwlrOutputHeadV1Id> {
        self.head
    }

    pub(crate) fn mode(&self) -> &OutputMode {
        &self.mode
    }

    pub(crate) fn send_properties(&self, preferred: bool, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            zwlr_output_mode_v1::Event::Size { width: self.mode.width, height: self.mode.height },
            dispatcher,
        );
        if self.mode.refresh_millihz > 0 {
            self.send_event(
                zwlr_output_mode_v1::Event::Refresh { refresh: self.mode.refresh_millihz },
                dispatcher,
            );
        }
        if preferred {
            self.send_event(zwlr_output_mode_v1::Event::Preferred, dispatcher);
        }
    }

    /// The mode disappeared. The object stays until the client releases it.
    pub(crate) fn finish(&mut self, dispatcher: &mut ClientDispatcher) {
        if !self.finished {
            self.finished = true;
            self.send_event(zwlr_output_mode_v1::Event::Finished, dispatcher);
        }
    }
}

impl WaylandObject for ZwlrOutputModeV1 {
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
        use zwlr_output_mode_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Release => {
                let head = this.rref(state).head;
                if let Some(head) = head.try_ref_mut(state) {
                    head.forget_mode(this.wayland_id());
                }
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

crate::object::impl_object_for_wayland!(ZwlrOutputModeV1);
