//! `ext_foreign_toplevel_list_v1`. Binding sends the toplevels that are already mapped.
//! `stop` ends the stream with one `finished` event. The global is advertised at version 1.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_foreign_toplevel_list_v1, Constants, ExtForeignToplevelHandleV1Id,
        ExtForeignToplevelListV1Id, NewId, WaylandId,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ExtForeignToplevelListV1Global;

impl ExtForeignToplevelListV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ExtForeignToplevelListV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ExtForeignToplevelListV1::INTERFACE_NAME, ExtForeignToplevelListV1::INTERFACE_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        ExtForeignToplevelListV1::attach(
            client,
            state,
            dispatcher,
            ExtForeignToplevelListV1Id::from(id),
        );
    }
}

#[derive(Debug)]
pub struct ExtForeignToplevelListV1 {
    id: ExtForeignToplevelListV1Id,
    finished: bool,
}

impl ExtForeignToplevelListV1 {
    pub fn attach(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut crate::runner::Dispatcher,
        id: ExtForeignToplevelListV1Id,
    ) -> Resolved<ExtForeignToplevelListV1Id> {
        let (resolved, _) = client.insert_object(state, Self { id, finished: false });
        state.capture.track_list(resolved);
        crate::capture::sync_mapped_toplevels(state, dispatcher, resolved);
        resolved
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    pub(crate) fn send_toplevel(
        &self,
        toplevel: ExtForeignToplevelHandleV1Id,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel }, dispatcher);
    }

    fn delete_self(
        id: Resolved<ExtForeignToplevelListV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        state.capture.forget_list(id);
        client.delete_id(&WlDisplay::default(), state, dispatcher, id.wayland_id().into());
    }
}

impl WaylandObject for ExtForeignToplevelListV1 {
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
        use ext_foreign_toplevel_list_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Stop => {
                let list = this.ref_mut(state);
                if !list.finished {
                    list.finished = true;
                    list.send_event(ext_foreign_toplevel_list_v1::Event::Finished, dispatcher);
                }
            }
            Destroy => Self::delete_self(this, client, state, dispatcher),
        }
        Ok(())
    }

    fn on_client_disconnect(
        id: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        state.capture.forget_list(id);
    }
}

crate::object::impl_object_for_wayland!(ExtForeignToplevelListV1);
