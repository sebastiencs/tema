//! `ext_data_control_source_v1`.
//!
//! MIME types are offered before `set_selection` or `set_primary_selection`. Using
//! the source for either selection, or offering another type afterwards, disconnects
//! the client. That matches wlroots and jay.

use std::{os::fd::OwnedFd, rc::Rc};

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{ext_data_control_source_v1, ExtDataControlSourceV1Id, WaylandId},
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ExtDataControlSourceV1 {
    id: ExtDataControlSourceV1Id,
    version: u32,
    mime_types: Vec<String>,
    /// Set once this source is given to a selection request.
    used: bool,
}

impl ExtDataControlSourceV1 {
    pub fn new(id: ExtDataControlSourceV1Id, version: u32) -> Self {
        Self { id, version, mime_types: Vec::new(), used: false }
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn mime_types(&self) -> &[String] {
        &self.mime_types
    }

    pub fn is_used(&self) -> bool {
        self.used
    }

    /// Returns false when the source was already given to a selection request.
    pub fn try_use(&mut self) -> bool {
        if self.used {
            return false;
        }
        self.used = true;
        true
    }

    pub fn send_send(&self, mime_type: String, fd: Rc<OwnedFd>, dispatcher: &mut ClientDispatcher) {
        self.send_event(ext_data_control_source_v1::Event::Send { mime_type, fd }, dispatcher);
    }

    pub fn send_cancelled(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(ext_data_control_source_v1::Event::Cancelled, dispatcher);
    }
}

impl WaylandObject for ExtDataControlSourceV1 {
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
        use ext_data_control_source_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Offer { mime_type } => {
                let is_used = this.rref(state).used;
                if is_used {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_data_control_source_v1::Error::InvalidOffer as u32,
                        "ext_data_control_source_v1.offer after the source was used",
                    );
                    return Ok(());
                }
                let source = this.ref_mut(state);
                if !source.mime_types.contains(&mime_type) {
                    source.mime_types.push(mime_type);
                }
            }
            Destroy => {
                destroy_ext_data_control_source(
                    client,
                    state,
                    dispatcher,
                    this.wayland_id(),
                    None,
                )?;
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

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let _ = destroy_ext_data_control_source(
            client,
            state,
            dispatcher,
            this.wayland_id(),
            Some(client.client_id()),
        );
    }
}

crate::object::impl_object_for_wayland!(ExtDataControlSourceV1);

pub(crate) fn destroy_ext_data_control_source(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    source_id: ExtDataControlSourceV1Id,
    skip_client: Option<crate::clients::ClientId>,
) -> RequestResult {
    let source = client.resolve_or_disconnect(source_id, state, dispatcher)?;
    for offer in state.take_data_offers_for_source(source.object_id()) {
        if let Some(offer_obj) = offer.try_ref_mut(state) {
            offer_obj.clear_source();
        }
    }
    for seat in state.seats.ids() {
        if state.seats[seat]
            .selection_source()
            .is_some_and(|selection| selection.object_id() == source.object_id())
        {
            let serial = state.seats[seat].selection_serial();
            state.seats[seat].replace_selection_source(None, serial);
            state.seats[seat].publish_clipboard_selection(dispatcher, skip_client);
        }
    }
    for seat in state.seats.ids() {
        if state.seats[seat]
            .primary_selection_source()
            .is_some_and(|selection| selection.object_id() == source.object_id())
        {
            let serial = state.seats[seat].primary_selection_serial();
            state.seats[seat].replace_primary_selection_source(None, serial);
            state.seats[seat].publish_primary_selection(dispatcher, skip_client);
        }
    }
    Ok(())
}
