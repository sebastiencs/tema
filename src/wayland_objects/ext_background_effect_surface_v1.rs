use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_background_effect_surface_v1, ExtBackgroundEffectSurfaceV1Id, WaylandId, WlSurfaceId,
    },
    region::RegionValue,
    state::State,
    wayland_objects::{wl_display::WlDisplay, wl_surface::WlSurface},
};

#[derive(Debug)]
pub struct ExtBackgroundEffectSurfaceV1 {
    id: ExtBackgroundEffectSurfaceV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl ExtBackgroundEffectSurfaceV1 {
    pub fn new(id: ExtBackgroundEffectSurfaceV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl WaylandObject for ExtBackgroundEffectSurfaceV1 {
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
        use ext_background_effect_surface_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetBlurRegion { region } => {
                let surface_id = this.rref(state).surface;
                if !surface_id.exists(state) {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_background_effect_surface_v1::Error::SurfaceDestroyed as u32,
                        "wl_surface was destroyed",
                    );
                    return Ok(());
                }
                // NULL removes the effect. A live region is copied, so the client
                // may destroy the wl_region before the next commit.
                let region = match region.to_opt() {
                    None => None,
                    Some(region_id) => {
                        let Some(region) = WlSurface::snapshot_region_request(
                            client,
                            state,
                            dispatcher,
                            region_id,
                            RegionValue::empty(),
                        ) else {
                            return Ok(());
                        };
                        Some(region)
                    }
                };
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_background_effect_surface_v1::Error::SurfaceDestroyed as u32,
                        "wl_surface was destroyed",
                    );
                    return Ok(());
                };
                surface.set_pending_blur_region(region);
            }
            Destroy => {
                // The spec makes this object inert once the surface is gone, and
                // still removes the region on the next commit when the surface
                // remains. Destroy itself is not a protocol error.
                let surface_id = this.rref(state).surface;
                if let Some(surface) = surface_id.try_ref_mut(state) {
                    surface.clear_background_effect_object(this);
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

    fn on_client_disconnect(
        id: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let Some(surface) = id.try_ref(state).map(|obj| obj.surface) else {
            return;
        };
        if let Some(surface) = surface.try_ref_mut(state) {
            surface.clear_background_effect_object(id);
        }
    }
}

crate::object::impl_object_for_wayland!(ExtBackgroundEffectSurfaceV1);
