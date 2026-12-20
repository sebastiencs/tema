use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_color_management_output_v1, wp_image_description_v1, WaylandId,
        WpColorManagementOutputV1Id, WpImageDescriptionV1Id,
    },
    state::{OutputId, State},
    wayland_objects::wl_display::WlDisplay,
};

/// One `wp_color_management_output_v1`. It follows the output global, not the
/// `wl_output` proxy: destroying the proxy leaves this object live, and removing
/// the output makes `get_image_description` fail with `no_output`.
#[derive(Debug)]
pub struct WpColorManagementOutputV1 {
    id: WpColorManagementOutputV1Id,
    version: u32,
    output_id: Option<OutputId>,
}

impl WpColorManagementOutputV1 {
    pub(crate) fn new(
        id: WpColorManagementOutputV1Id,
        version: u32,
        output_id: Option<OutputId>,
    ) -> Self {
        Self { id, version, output_id }
    }

    pub(crate) fn output_id(&self) -> Option<OutputId> {
        self.output_id
    }

    pub(crate) fn send_image_description_changed(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(wp_color_management_output_v1::Event::ImageDescriptionChanged, dispatcher);
    }

    fn publish_current(
        version: u32,
        output_id: Option<OutputId>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        image_description: WpImageDescriptionV1Id,
    ) {
        let description = output_id
            .and_then(|output_id| state.outputs.try_get(output_id))
            .map(|output| std::rc::Rc::clone(&output.color_description));
        match description {
            Some(description) => super::publish_ready_description(
                client,
                state,
                dispatcher,
                image_description,
                version,
                description,
                true,
            ),
            None => super::publish_failed_description(
                client,
                state,
                dispatcher,
                image_description,
                version,
                wp_image_description_v1::Cause::NoOutput as u32,
                "the output no longer exists",
            ),
        }
    }
}

impl WaylandObject for WpColorManagementOutputV1 {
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
        use wp_color_management_output_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            GetImageDescription { image_description } => {
                let (version, output_id) = {
                    let obj = this.rref(state);
                    (obj.version, obj.output_id)
                };
                Self::publish_current(
                    version,
                    output_id,
                    client,
                    state,
                    dispatcher,
                    image_description,
                );
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpColorManagementOutputV1);
