use drm::control::Device;

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_linux_drm_syncobj_timeline_v1, WaylandId, WpLinuxDrmSyncobjTimelineV1Id,
    },
    state::State,
    sync::SyncTimeline,
};

#[derive(Debug)]
pub struct WpLinuxDrmSyncobjTimelineV1 {
    id: WpLinuxDrmSyncobjTimelineV1Id,
    timeline: SyncTimeline,
}

impl WpLinuxDrmSyncobjTimelineV1 {
    pub fn new(id: WpLinuxDrmSyncobjTimelineV1Id, timeline: SyncTimeline) -> Self {
        Self { id, timeline }
    }

    pub fn timeline(&self) -> &SyncTimeline {
        &self.timeline
    }
}

impl WaylandObject for WpLinuxDrmSyncobjTimelineV1 {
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
        use wp_linux_drm_syncobj_timeline_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                use crate::wayland_objects::wl_display::WlDisplay;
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

crate::object::impl_object_for_wayland!(WpLinuxDrmSyncobjTimelineV1);
