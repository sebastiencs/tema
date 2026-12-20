use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_compositor, wl_display, Constants, NewId, WaylandId, WlCompositorId},
    state::State,
    wayland_objects::{wl_display::WlDisplay, wl_region::WlRegion, wl_surface::WlSurface},
};

#[derive(Debug)]
pub struct WlCompositorGlobal;

impl WlCompositorGlobal {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self {})
    }
}

impl Global for WlCompositorGlobal {
    fn interface(&self) -> (&'static str, u32) {
        (WlCompositor::INTERFACE_NAME, WlCompositor::INTERFACE_VERSION)
    }
    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = WlCompositorId::from(id);
        client.insert_object(state, WlCompositor { id, version });
    }
}

#[derive(Debug)]
pub struct WlCompositor {
    id: WlCompositorId,
    version: u32,
}

impl WaylandObject for WlCompositor {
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
        use crate::protocol_generated::wl_compositor::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreateSurface { id } => {
                let untagged = state.color_manager.srgb_gamma22();
                let version = this.rref(state).version;
                let resolved = {
                    let (resolved, surface) = client
                        .insert_object(state, WlSurface::new(id, client.client_id(), version));
                    surface.set_untagged_description(untagged);
                    resolved
                };
                state.register_root_surface(resolved);
            }
            CreateRegion { id } => {
                let _ = client.insert_object(state, WlRegion::new(id));
            }
            Release => {
                if this.rref(state).version < wl_compositor::RELEASE_SINCE {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::InvalidMethod as u32,
                        "wl_compositor.release requires wl_compositor version >= 7",
                    );
                    return Ok(());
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

crate::object::impl_object_for_wayland!(WlCompositor);
