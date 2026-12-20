use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_display, wp_tearing_control_v1, WaylandId, WlSurfaceId, WpTearingControlV1Id,
    },
    state::State,
    wayland_objects::{
        wl_display::WlDisplay,
        wl_surface::{PresentationHint, WlSurface},
    },
};

#[derive(Debug)]
pub struct WpTearingControlV1 {
    id: WpTearingControlV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl WpTearingControlV1 {
    pub fn new(id: WpTearingControlV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl WaylandObject for WpTearingControlV1 {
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
        use wp_tearing_control_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetPresentationHint { hint } => {
                let Some(hint) = presentation_hint(hint) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::Implementation as u32,
                        "unknown wp_tearing_control_v1 presentation hint",
                    );
                    return Ok(());
                };
                // The surface may already be gone. The protocol makes this object inert then.
                let surface_id = this.rref(state).surface;
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    return Ok(());
                };
                surface.set_pending_presentation_hint(hint);
            }
            Destroy => {
                let surface_id = this.rref(state).surface;
                if let Some(surface) = surface_id.try_ref_mut(state) {
                    surface.clear_tearing_control_object(this);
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
            surface.clear_tearing_control_object(id);
        }
    }
}

crate::object::impl_object_for_wayland!(WpTearingControlV1);

fn presentation_hint(hint: u32) -> Option<PresentationHint> {
    if hint == wp_tearing_control_v1::PresentationHint::Vsync as u32 {
        Some(PresentationHint::Vsync)
    } else if hint == wp_tearing_control_v1::PresentationHint::Async as u32 {
        Some(PresentationHint::Async)
    } else {
        None
    }
}
