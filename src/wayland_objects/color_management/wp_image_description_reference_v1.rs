use std::rc::Rc;

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    color::ImageDescription,
    object::{RequestResult, WaylandObject},
    protocol_generated::{WaylandId, WpImageDescriptionReferenceV1Id},
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

/// A copyable handle. `get_image_description` copies the description and the
/// information-allowed flag.
#[derive(Debug)]
pub struct WpImageDescriptionReferenceV1 {
    id: WpImageDescriptionReferenceV1Id,
    description: Rc<ImageDescription>,
    information_allowed: bool,
}

impl WpImageDescriptionReferenceV1 {
    pub(crate) fn new(
        id: WpImageDescriptionReferenceV1Id,
        description: Rc<ImageDescription>,
        information_allowed: bool,
    ) -> Self {
        Self { id, description, information_allowed }
    }

    pub(crate) fn description(&self) -> &Rc<ImageDescription> {
        &self.description
    }

    pub(crate) fn information_allowed(&self) -> bool {
        self.information_allowed
    }
}

impl WaylandObject for WpImageDescriptionReferenceV1 {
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
        use crate::protocol_generated::wp_image_description_reference_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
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

crate::object::impl_object_for_wayland!(WpImageDescriptionReferenceV1);
