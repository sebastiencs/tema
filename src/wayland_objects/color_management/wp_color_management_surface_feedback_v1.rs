use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_color_management_surface_feedback_v1, WaylandId, WlSurfaceId,
        WpColorManagementSurfaceFeedbackV1Id, WpImageDescriptionV1Id,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

/// One `wp_color_management_surface_feedback_v1`. Preferred descriptions are
/// parametric, so `get_preferred` and `get_preferred_parametric` publish the
/// same description.
#[derive(Debug)]
pub struct WpColorManagementSurfaceFeedbackV1 {
    id: WpColorManagementSurfaceFeedbackV1Id,
    version: u32,
    surface: Resolved<WlSurfaceId>,
}

impl WpColorManagementSurfaceFeedbackV1 {
    pub(crate) fn new(
        id: WpColorManagementSurfaceFeedbackV1Id,
        version: u32,
        surface: Resolved<WlSurfaceId>,
    ) -> Self {
        Self { id, version, surface }
    }

    pub(crate) fn send_preferred_changed(&self, identity: u64, dispatcher: &mut ClientDispatcher) {
        use wp_color_management_surface_feedback_v1::{Event, PREFERRED_CHANGED2_SINCE};
        if self.version >= PREFERRED_CHANGED2_SINCE {
            self.send_event(
                Event::PreferredChanged2 {
                    identity_hi: (identity >> 32) as u32,
                    identity_lo: identity as u32,
                },
                dispatcher,
            );
        } else if identity <= u64::from(u32::MAX) {
            self.send_event(Event::PreferredChanged { identity: identity as u32 }, dispatcher);
        }
    }

    fn inert(
        this: Resolved<WpColorManagementSurfaceFeedbackV1Id>,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
    ) {
        client.send_protocol_error(
            dispatcher,
            this.wayland_id().into(),
            wp_color_management_surface_feedback_v1::Error::Inert as u32,
            "wl_surface was destroyed",
        );
    }

    fn publish_preferred(
        this: Resolved<WpColorManagementSurfaceFeedbackV1Id>,
        version: u32,
        surface_id: Resolved<WlSurfaceId>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        image_description: WpImageDescriptionV1Id,
    ) {
        let Some(description) = surface_id
            .try_ref(state)
            .map(|surface| surface.preferred_image_description(state))
        else {
            Self::inert(this, client, dispatcher);
            return;
        };
        super::publish_ready_description(
            client,
            state,
            dispatcher,
            image_description,
            version,
            description,
            true,
        );
    }
}

impl WaylandObject for WpColorManagementSurfaceFeedbackV1 {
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
        use wp_color_management_surface_feedback_v1::Request::*;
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
                surface.remove_color_feedback(this);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            GetPreferred { image_description } | GetPreferredParametric { image_description } => {
                if surface_id.try_ref(state).is_none() {
                    Self::inert(this, client, dispatcher);
                    return Ok(());
                }
                Self::publish_preferred(
                    this,
                    version,
                    surface_id,
                    client,
                    state,
                    dispatcher,
                    image_description,
                );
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
            surface.remove_color_feedback(this);
        }
    }
}

crate::object::impl_object_for_wayland!(WpColorManagementSurfaceFeedbackV1);
