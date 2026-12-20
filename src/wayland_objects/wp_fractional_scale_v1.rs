use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wp_fractional_scale_v1, WaylandId, WlSurfaceId, WpFractionalScaleV1Id},
    state::State,
    wayland_objects::{wl_display::WlDisplay, wl_surface::WlSurface},
};

#[derive(Debug)]
pub struct WpFractionalScaleV1 {
    id: WpFractionalScaleV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl WpFractionalScaleV1 {
    pub fn new(id: WpFractionalScaleV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }

    pub fn send_preferred_scale(&self, scale: u32, dispatcher: &mut ClientDispatcher) {
        self.send_event(wp_fractional_scale_v1::Event::PreferredScale { scale }, dispatcher);
    }
}

impl WaylandObject for WpFractionalScaleV1 {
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
        use wp_fractional_scale_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                let surface_id = this.rref(state).surface;
                if let Some(surface) = surface_id.try_ref_mut(state) {
                    surface.clear_fractional_scale_object(this);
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
            surface.clear_fractional_scale_object(id);
        }
    }
}

crate::object::impl_object_for_wayland!(WpFractionalScaleV1);
