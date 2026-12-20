use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wp_linux_drm_syncobj_surface_v1, WaylandId, WlSurfaceId, WpLinuxDrmSyncobjSurfaceV1Id,
    },
    state::State,
    sync::{AcquireSync, ReleasePoint},
    wayland_objects::{
        wl_surface::WlSurface, wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
    },
};

#[derive(Debug)]
pub struct WpLinuxDrmSyncobjSurfaceV1 {
    id: WpLinuxDrmSyncobjSurfaceV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl WpLinuxDrmSyncobjSurfaceV1 {
    pub fn new(id: WpLinuxDrmSyncobjSurfaceV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl WaylandObject for WpLinuxDrmSyncobjSurfaceV1 {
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
        use wp_linux_drm_syncobj_surface_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                let surface_resolved = this.rref(state).surface;
                if let Some(surface) = surface_resolved.try_ref_mut(state) {
                    surface.clear_syncobj_surface_object(this);
                }
                use crate::wayland_objects::wl_display::WlDisplay;
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetAcquirePoint { timeline, point_hi, point_lo } => {
                let surface_resolved = this.rref(state).surface;
                if !surface_resolved.exists(state) {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_linux_drm_syncobj_surface_v1::Error::NoSurface as u32,
                        "associated wl_surface no longer exists",
                    );
                    return Ok(());
                }
                let Some(timeline) = client.resolve(timeline, state) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_linux_drm_syncobj_surface_v1::Error::NoSurface as u32,
                        "invalid syncobj timeline for acquire point",
                    );
                    return Ok(());
                };
                let timeline_clone = timeline.ref_mut(state).timeline().clone();
                let point = ((point_hi as u64) << 32) | point_lo as u64;
                let value = AcquireSync::TimelinePoint { timeline: timeline_clone, point };
                if let Some(surface) = surface_resolved.try_ref_mut(state) {
                    surface.pending_sync_mut().acquire = value;
                }
            }
            SetReleasePoint { timeline, point_hi, point_lo } => {
                let surface_resolved = this.rref(state).surface;
                if !surface_resolved.exists(state) {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_linux_drm_syncobj_surface_v1::Error::NoSurface as u32,
                        "associated wl_surface no longer exists",
                    );
                    return Ok(());
                }
                let Some(timeline) = client.resolve(timeline, state) else {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_linux_drm_syncobj_surface_v1::Error::NoSurface as u32,
                        "invalid syncobj timeline for release point",
                    );
                    return Ok(());
                };
                let timeline_clone = timeline.ref_mut(state).timeline().clone();
                let point = ((point_hi as u64) << 32) | point_lo as u64;
                let value = ReleasePoint::TimelinePoint { timeline: timeline_clone, point };
                if let Some(surface) = surface_resolved.try_ref_mut(state) {
                    surface.pending_sync_mut().release = value;
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpLinuxDrmSyncobjSurfaceV1);
