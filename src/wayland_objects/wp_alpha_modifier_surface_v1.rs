use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_alpha_modifier_surface_v1, WaylandId, WlSurfaceId, WpAlphaModifierSurfaceV1Id,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct WpAlphaModifierSurfaceV1 {
    id: WpAlphaModifierSurfaceV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl WpAlphaModifierSurfaceV1 {
    pub fn new(id: WpAlphaModifierSurfaceV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl WaylandObject for WpAlphaModifierSurfaceV1 {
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
        use wp_alpha_modifier_surface_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetMultiplier { factor } => {
                let surface_id = this.rref(state).surface;
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_alpha_modifier_surface_v1::Error::NoSurface as u32,
                        "wl_surface was destroyed",
                    );
                    return Ok(());
                };
                surface.set_pending_alpha_multiplier(factor);
            }
            Destroy => {
                // The XML raises `no_surface` for every request once `wl_surface` is gone,
                // including this destructor. The object stays so a later request still
                // reports `no_surface` rather than an unknown object.
                let surface_id = this.rref(state).surface;
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_alpha_modifier_surface_v1::Error::NoSurface as u32,
                        "wl_surface was destroyed",
                    );
                    return Ok(());
                };
                surface.clear_alpha_modifier_object(this);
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
            surface.clear_alpha_modifier_object(id);
        }
    }
}

crate::object::impl_object_for_wayland!(WpAlphaModifierSurfaceV1);
