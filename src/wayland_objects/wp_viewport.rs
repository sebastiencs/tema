use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wp_viewport, WaylandId, WlSurfaceId, WpViewportId},
    state::State,
    transform::{RectF, SizeI},
    wayland_objects::wl_surface::WlSurface,
};

#[derive(Debug)]
pub struct WpViewport {
    id: WpViewportId,
    surface: Resolved<WlSurfaceId>,
}

impl WpViewport {
    pub fn new(id: WpViewportId, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl WaylandObject for WpViewport {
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
        use wp_viewport::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                let surface_id = this.rref(state).surface;
                if let Some(surface) = surface_id.try_ref_mut(state) {
                    surface.clear_viewport_object(this);
                }
                use crate::wayland_objects::wl_display::WlDisplay;
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetSource { x, y, width, height } => {
                let surface_id = this.rref(state).surface;
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_viewport::Error::NoSurface as u32,
                        "wp_viewport surface no longer exists",
                    );
                    return Ok(());
                };
                if x == -1.0 && y == -1.0 && width == -1.0 && height == -1.0 {
                    surface.pending_viewport_mut().src = None;
                    return Ok(());
                }
                if x < 0.0 || y < 0.0 || width <= 0.0 || height <= 0.0 {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_viewport::Error::BadValue as u32,
                        "wp_viewport source must have positive size and non-negative origin",
                    );
                    return Ok(());
                }
                surface.pending_viewport_mut().src = Some(RectF { x, y, width, height });
            }
            SetDestination { width, height } => {
                let surface_id = this.rref(state).surface;
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_viewport::Error::NoSurface as u32,
                        "wp_viewport surface no longer exists",
                    );
                    return Ok(());
                };
                if width == -1 && height == -1 {
                    surface.pending_viewport_mut().dst = None;
                    return Ok(());
                }
                if width <= 0 || height <= 0 {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_viewport::Error::BadValue as u32,
                        "wp_viewport destination must have positive size",
                    );
                    return Ok(());
                }
                surface.pending_viewport_mut().dst = Some(SizeI { width, height });
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpViewport);
