use crate::{
    config::Rgba,
    render::{
        DmabufSwapchain, EglRenderTarget, GbmAllocator, GlesRenderer, SwapchainError, TextEngine,
    },
    ui::PopupBackdrop,
    wayland::{
        client::{LayerSurfaceIds, WaylandClient},
        proto::{Anchor, DRM_FORMAT_ARGB8888},
        shm::ShmBuffer,
        wire::WireError,
    },
};

/// Outcome of presenting an overlay surface frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentOutcome {
    Presented { armed_frame: bool },
    SwapchainExhausted,
}

/// Action to take when the overlay backdrop receives a pointer click.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackdropClickAction {
    NudgeModal,
    DismissPopups,
    Ignore,
}

/// Configuration used to create or remap an [`OverlaySurfaceHost`].
#[derive(Clone, Debug)]
pub struct OverlaySurfaceConfig<'a> {
    pub output_id: Option<u32>,
    pub layer: u32,
    pub namespace: &'a str,
    pub width: u32,
    pub height: u32,
    pub anchor: Anchor,
    pub margins: Option<(i32, i32, i32, i32)>,
    pub exclusive_zone: i32,
    pub kb_interactivity: u32,
    pub empty_input_region: bool,
    pub initial_scale_120: u32,
}

/// Shared Wayland layer-surface, GPU/SHM presentation, and pointer/frame state for overlays.
pub struct OverlaySurfaceHost {
    pub ids: LayerSurfaceIds,
    pub configured: Option<(u32, u32)>,
    pub scale_120: u32,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    shm_buffers: Vec<ShmBuffer>,
    pub pointer_enter_serial: Option<u32>,
    pub last_cursor_shape: Option<u32>,
    pub pointer_pos: Option<(f64, f64)>,
    pub frame_pending: bool,
}

/// Compute the effective scale factor from fractional scale `scale_120` when viewporter is active.
pub fn effective_scale(ids: &LayerSurfaceIds, scale_120: u32) -> f32 {
    if ids.viewport_id.is_some() {
        scale_120.max(1) as f32 / 120.0
    } else {
        1.0
    }
}

/// Compute `(scale, phys_w, phys_h)` for a surface given its logical dimensions and `scale_120`.
pub fn compute_surface_size(
    ids: &LayerSurfaceIds,
    scale_120: u32,
    logical_w: u32,
    logical_h: u32,
) -> (f32, u32, u32) {
    if ids.viewport_id.is_some() {
        let scale_120 = scale_120.max(1);
        let w = ((u64::from(logical_w) * u64::from(scale_120) + 60) / 120).max(1) as u32;
        let h = ((u64::from(logical_h) * u64::from(scale_120) + 60) / 120).max(1) as u32;
        (scale_120 as f32 / 120.0, w, h)
    } else {
        (1.0, logical_w, logical_h)
    }
}

/// Acquire a swapchain slot and ensure its EGL render target is imported for `phys_w` x `phys_h`.
#[allow(clippy::too_many_arguments)]
pub fn acquire_gpu_slot(
    client: &mut WaylandClient,
    gbm: &GbmAllocator,
    renderer: &GlesRenderer,
    surface_id: u32,
    swapchain: &mut DmabufSwapchain,
    swapchain_generation: &mut u64,
    targets: &mut Vec<Option<EglRenderTarget>>,
    phys_w: u32,
    phys_h: u32,
) -> Result<Option<usize>, String> {
    let modifiers = client
        .dmabuf_feedback()
        .map(|fb| fb.modifiers_for(DRM_FORMAT_ARGB8888))
        .unwrap_or_default();

    let slot_idx = match swapchain.acquire(gbm, client, phys_w, phys_h, &modifiers) {
        Ok(idx) => idx,
        Err(SwapchainError::Exhausted) => {
            log::debug!("swapchain exhausted for surface={surface_id}, skipping frame");
            return Ok(None);
        }
        Err(err) => return Err(format!("swapchain acquire: {err}")),
    };

    let current_gen = swapchain.generation();
    if current_gen != *swapchain_generation {
        targets.clear();
        *swapchain_generation = current_gen;
    }
    if targets.len() <= slot_idx {
        targets.resize_with(slot_idx + 1, || None);
    }
    if targets[slot_idx].is_none() {
        let target = renderer
            .egl()
            .import_render_target(&swapchain.slot(slot_idx).bo)
            .map_err(|e| format!("EGL import render target: {e}"))?;
        targets[slot_idx] = Some(target);
    }
    Ok(Some(slot_idx))
}

/// Close `backdrop` when no modal or popup owner remains open.
pub fn close_backdrop_if_idle(
    backdrop: &mut PopupBackdrop,
    any_owner_open: bool,
    client: &mut WaylandClient,
) {
    if !any_owner_open {
        backdrop.close(client);
    }
}

/// Decide how to handle a pointer click on the backdrop surface.
pub fn route_backdrop_click(has_open_modal: bool, has_open_popup: bool) -> BackdropClickAction {
    if has_open_modal {
        BackdropClickAction::NudgeModal
    } else if has_open_popup {
        BackdropClickAction::DismissPopups
    } else {
        BackdropClickAction::Ignore
    }
}

/// Return whether transient overlays/modals should be suppressed because the session is locked.
pub fn is_overlay_suppressed_by_lock(session_locked: bool) -> bool {
    session_locked
}

impl OverlaySurfaceHost {
    /// Create and configure a new layer surface wrapped in an [`OverlaySurfaceHost`].
    pub fn create(
        client: &mut WaylandClient,
        cfg: &OverlaySurfaceConfig<'_>,
    ) -> Result<Self, WireError> {
        let ids = client.create_layer_surface_configured(
            cfg.output_id,
            cfg.layer,
            cfg.namespace,
            cfg.width,
            cfg.height,
            cfg.anchor,
            cfg.margins,
            cfg.exclusive_zone,
            cfg.kb_interactivity,
            cfg.empty_input_region,
        )?;
        Ok(Self::new(ids, cfg.initial_scale_120))
    }

    /// Construct a new host wrapping freshly created layer surface `ids` and initial `scale_120`.
    pub fn new(ids: LayerSurfaceIds, scale_120: u32) -> Self {
        Self {
            ids,
            configured: None,
            scale_120,
            targets: Vec::new(),
            swapchain: DmabufSwapchain::new(),
            swapchain_generation: 0,
            shm_buffers: Vec::new(),
            pointer_enter_serial: None,
            last_cursor_shape: None,
            pointer_pos: None,
            frame_pending: false,
        }
    }

    /// Return the underlying `wl_surface` object ID.
    pub fn surface_id(&self) -> u32 {
        self.ids.surface_id
    }

    /// Return the current effective scale factor for this surface.
    pub fn effective_scale(&self) -> f32 {
        effective_scale(&self.ids, self.scale_120)
    }

    /// Update the fractional scale numerator (`scale_120`).
    pub fn set_scale_120(&mut self, scale_120: u32) {
        self.scale_120 = scale_120;
    }

    /// Handle `wl_buffer.release` for either the GPU swapchain or SHM fallback buffers.
    pub fn handle_buffer_released(
        &mut self,
        buffer_id: u32,
        gpu_active: bool,
        client: &mut WaylandClient,
    ) -> bool {
        if gpu_active && self.swapchain.mark_released(buffer_id) {
            return true;
        }
        if let Some(pos) = self
            .shm_buffers
            .iter()
            .position(|buf| buf.buffer_id == buffer_id)
        {
            self.shm_buffers.remove(pos);
            client.destroy_buffer(buffer_id);
            return true;
        }
        false
    }

    /// Render (when GPU is available) and present a frame for this surface.
    #[allow(clippy::too_many_arguments)]
    pub fn present<F>(
        &mut self,
        client: &mut WaylandClient,
        gpu: Option<(&GbmAllocator, &mut GlesRenderer, &mut TextEngine)>,
        serial: Option<u32>,
        logical_w: u32,
        logical_h: u32,
        request_frame: bool,
        shm_fallback_color: Rgba,
        render: F,
    ) -> Result<PresentOutcome, String>
    where
        F: FnOnce(&mut GlesRenderer, &mut TextEngine, f32, u32, u32),
    {
        let logical_w = logical_w.max(1);
        let logical_h = logical_h.max(1);

        if let Some((gbm, renderer, text)) = gpu {
            let (scale, phys_w, phys_h) =
                compute_surface_size(&self.ids, self.scale_120, logical_w, logical_h);

            let Some(slot_idx) = acquire_gpu_slot(
                client,
                gbm,
                renderer,
                self.ids.surface_id,
                &mut self.swapchain,
                &mut self.swapchain_generation,
                &mut self.targets,
                phys_w,
                phys_h,
            )?
            else {
                return Ok(PresentOutcome::SwapchainExhausted);
            };

            let target = self.targets[slot_idx]
                .as_ref()
                .expect("render target initialized");

            renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
            render(renderer, text, scale, phys_w, phys_h);
            renderer.end_frame();

            let armed_frame = if request_frame && !self.frame_pending {
                client.request_frame(self.ids.surface_id);
                self.frame_pending = true;
                true
            } else {
                false
            };

            let wl_buffer_id = self.swapchain.slot(slot_idx).wl_buffer_id;
            client.present_buffer(
                &self.ids,
                serial,
                wl_buffer_id,
                logical_w,
                logical_h,
                phys_w,
                phys_h,
            );

            Ok(PresentOutcome::Presented { armed_frame })
        } else {
            let armed_frame = if request_frame && !self.frame_pending {
                client.request_frame(self.ids.surface_id);
                self.frame_pending = true;
                true
            } else {
                false
            };
            let buf = client
                .ack_and_present_solid(
                    &self.ids,
                    serial,
                    logical_w,
                    logical_h,
                    self.scale_120,
                    shm_fallback_color,
                )
                .map_err(|e| {
                    format!("present solid overlay surface={}: {e}", self.ids.surface_id)
                })?;
            self.shm_buffers.push(buf);

            Ok(PresentOutcome::Presented { armed_frame })
        }
    }

    /// Unmaps the pooled layer surface, clearing `configured = None` and `frame_pending = false`.
    pub fn unmap(&mut self, client: &mut WaylandClient) {
        client.unmap_surface(self.ids.surface_id);
        self.configured = None;
        self.frame_pending = false;
    }

    /// Re-sends layer state and an empty commit to request a fresh `LayerConfigured` before attaching a buffer.
    pub fn request_remap(&mut self, client: &mut WaylandClient, cfg: &OverlaySurfaceConfig<'_>) {
        client.remap_layer_surface(
            &self.ids,
            cfg.width,
            cfg.height,
            cfg.anchor,
            cfg.margins,
            cfg.exclusive_zone,
            cfg.kb_interactivity,
            cfg.empty_input_region,
        );
    }

    /// Release EGL render targets and swapchain DMABUF buffers in drop-safe order.
    pub fn clear_gpu_buffers(&mut self, client: &mut WaylandClient) {
        self.targets.clear();
        self.swapchain.clear(client);
    }

    /// Tear down GPU buffers, SHM buffers, and the underlying Wayland layer surface.
    pub fn destroy(&mut self, client: &mut WaylandClient) {
        self.clear_gpu_buffers(client);
        for buf in self.shm_buffers.drain(..) {
            client.destroy_buffer(buf.buffer_id);
        }
        client.destroy_layer_surface(&self.ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids_with_viewport(viewport_id: Option<u32>) -> LayerSurfaceIds {
        LayerSurfaceIds {
            surface_id: 1,
            layer_surface_id: 2,
            fractional_scale_id: viewport_id.map(|_| 3),
            viewport_id,
        }
    }

    #[test]
    fn effective_scale_and_compute_surface_size_handle_fractional_and_zero_clamping() {
        let no_vp = ids_with_viewport(None);
        assert_eq!(effective_scale(&no_vp, 240), 1.0);
        assert_eq!(effective_scale(&no_vp, 0), 1.0);
        assert_eq!(compute_surface_size(&no_vp, 180, 320, 200), (1.0, 320, 200));

        let with_vp = ids_with_viewport(Some(4));
        assert_eq!(effective_scale(&with_vp, 120), 1.0);
        assert_eq!(effective_scale(&with_vp, 180), 1.5);
        assert_eq!(effective_scale(&with_vp, 0), 1.0 / 120.0);
        assert_eq!(compute_surface_size(&with_vp, 180, 100, 50), (1.5, 150, 75));
        assert_eq!(compute_surface_size(&with_vp, 0, 0, 0), (1.0 / 120.0, 1, 1));
    }

    #[test]
    fn route_backdrop_click_prioritizes_modal_over_popup() {
        assert_eq!(route_backdrop_click(true, true), BackdropClickAction::NudgeModal);
        assert_eq!(route_backdrop_click(true, false), BackdropClickAction::NudgeModal);
        assert_eq!(route_backdrop_click(false, true), BackdropClickAction::DismissPopups);
        assert_eq!(route_backdrop_click(false, false), BackdropClickAction::Ignore);
    }

    #[test]
    fn session_lock_suppression_predicate_matches_lock_state() {
        assert!(is_overlay_suppressed_by_lock(true));
        assert!(!is_overlay_suppressed_by_lock(false));
    }
}
