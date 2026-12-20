use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    color::RenderIntent,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_color_management_surface_v1, WaylandId, WlSurfaceId, WpColorManagementSurfaceV1Id,
        WpImageDescriptionV1Id,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

/// One `wp_color_management_surface_v1`. The surface stores the pending color;
/// this object only checks the protocol and writes that slot.
#[derive(Debug)]
pub struct WpColorManagementSurfaceV1 {
    id: WpColorManagementSurfaceV1Id,
    version: u32,
    surface: Resolved<WlSurfaceId>,
}

impl WpColorManagementSurfaceV1 {
    pub(crate) fn new(
        id: WpColorManagementSurfaceV1Id,
        version: u32,
        surface: Resolved<WlSurfaceId>,
    ) -> Self {
        Self { id, version, surface }
    }

    fn inert(
        this: Resolved<WpColorManagementSurfaceV1Id>,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
    ) {
        client.send_protocol_error(
            dispatcher,
            this.wayland_id().into(),
            wp_color_management_surface_v1::Error::Inert as u32,
            "wl_surface was destroyed",
        );
    }
}

impl WaylandObject for WpColorManagementSurfaceV1 {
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
        use wp_color_management_surface_v1::Request::*;
        let request = client.parse::<Self>(req, dispatcher)?;
        let (version, surface_id) = {
            let obj = this.rref(state);
            (obj.version, obj.surface)
        };
        match request {
            Destroy => {
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    Self::inert(this, client, dispatcher);
                    return Ok(());
                };
                surface.clear_color_management_surface(this);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetImageDescription { image_description, render_intent } => {
                if !surface_id.exists(state) {
                    Self::inert(this, client, dispatcher);
                    return Ok(());
                }
                let Some(intent) = RenderIntent::from_wayland(render_intent, version) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_color_management_surface_v1::Error::RenderIntent as u32,
                        "rendering intent is not advertised",
                    );
                    return Ok(());
                };
                let image = client.resolve_or_disconnect(image_description, state, dispatcher)?;
                let Some(description) = image.rref(state).ready_description() else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_color_management_surface_v1::Error::ImageDescription as u32,
                        "image description is not ready",
                    );
                    return Ok(());
                };
                if let Some(surface) = surface_id.try_ref_mut(state) {
                    surface.set_pending_color(Some((description, intent)));
                }
            }
            UnsetImageDescription => {
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    Self::inert(this, client, dispatcher);
                    return Ok(());
                };
                surface.set_pending_color(None);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let Some(surface_id) = this.try_ref(state).map(|obj| obj.surface) else {
            return;
        };
        if let Some(surface) = surface_id.try_ref_mut(state) {
            surface.clear_color_management_surface(this);
        }
    }
}

crate::object::impl_object_for_wayland!(WpColorManagementSurfaceV1);
