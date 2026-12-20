use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_display, WaylandId, WlDisplayId},
    state::State,
    wayland_objects::{wl_callback::WlCallback, wl_registry::WlRegistry},
};

#[derive(Debug)]
pub struct WlDisplay {
    id: WlDisplayId,
}

impl Default for WlDisplay {
    fn default() -> Self {
        Self { id: 1.into() }
    }
}

impl WaylandObject for WlDisplay {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        _this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        request: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wl_display::Request::*;

        match client.parse::<Self>(request, dispatcher)? {
            Sync { callback } => {
                let (resolved, callback) = client.insert_object(state, WlCallback::new(callback));
                callback.done(crate::utils::monotonic_time_msec(), dispatcher);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    resolved.wayland_id().into(),
                );
            }
            GetRegistry { registry } => {
                let (resolved, _) = client.insert_object(state, WlRegistry::new(registry));
                WlRegistry::announce(resolved, state, dispatcher, client.global_class());
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WlDisplay);
