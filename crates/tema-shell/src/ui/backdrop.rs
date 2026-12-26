use crate::{
    config::Rgba,
    wayland::{
        client::{LayerSurfaceIds, WaylandClient},
        proto::{zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor},
        shm::ShmBuffer,
        wire::WireError,
    },
};

/// Default scrim color used to dim the output behind system modals
/// (polkit, pinentry, and ANR).
pub const MODAL_DIM_COLOR: Rgba = Rgba::new(0, 0, 0, 120);

struct BackdropState {
    ids: LayerSurfaceIds,
    buffer: Option<ShmBuffer>,
    target_color: Rgba,
    opacity: f32,
    configured: Option<(u32, u32)>,
    rendered_alpha: Option<u8>,
}

/// Transient full-output `WlrLayer.Overlay` backdrop surface.
///
/// Mapped only while a popup or system modal is open and destroyed immediately on close.
/// Transient popups use a transparent backdrop for click-outside dismissal, while system
/// modals (polkit, pinentry, ANR) use a dimmed backdrop that absorbs outside clicks.
pub struct PopupBackdrop {
    active: Option<BackdropState>,
}

impl Default for PopupBackdrop {
    fn default() -> Self {
        Self::new()
    }
}

impl PopupBackdrop {
    /// Create a closed [`PopupBackdrop`] with no mapped surface.
    pub fn new() -> Self {
        Self { active: None }
    }

    /// Whether a backdrop surface is currently mapped.
    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    /// Return the `wl_surface` object ID of the open backdrop, if any.
    pub fn surface_id(&self) -> Option<u32> {
        self.active.as_ref().map(|state| state.ids.surface_id)
    }

    /// Open a transparent backdrop overlay on `output_id` (or compositor-chosen output when `None`),
    /// closing any previously open backdrop first so repeated calls never leak a layer surface.
    pub fn open(
        &mut self,
        client: &mut WaylandClient,
        output_id: Option<u32>,
    ) -> Result<u32, WireError> {
        self.open_with_color(client, output_id, Rgba::new(0, 0, 0, 0))
    }

    /// Open a dimmed backdrop overlay (using [`MODAL_DIM_COLOR`]) on `output_id`
    /// (or compositor-chosen output when `None`), starting at `0.0` opacity so it can
    /// fade in smoothly via [`Self::set_opacity`].
    pub fn open_dimmed(
        &mut self,
        client: &mut WaylandClient,
        output_id: Option<u32>,
    ) -> Result<u32, WireError> {
        self.open_with_color_and_opacity(client, output_id, MODAL_DIM_COLOR, 0.0)
    }

    /// Open a backdrop overlay filled with `color` at full opacity on `output_id`
    /// (or compositor-chosen output when `None`), closing any previously open backdrop first
    /// so repeated calls never leak a layer surface.
    pub fn open_with_color(
        &mut self,
        client: &mut WaylandClient,
        output_id: Option<u32>,
        color: Rgba,
    ) -> Result<u32, WireError> {
        self.open_with_color_and_opacity(client, output_id, color, 1.0)
    }

    fn open_with_color_and_opacity(
        &mut self,
        client: &mut WaylandClient,
        output_id: Option<u32>,
        target_color: Rgba,
        opacity: f32,
    ) -> Result<u32, WireError> {
        self.close(client);

        let ids = client.create_layer_surface(
            output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-backdrop",
            0,
            0,
            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            -1,
            zwlr_layer_surface_v1::KB_ON_DEMAND,
        )?;
        let surface_id = ids.surface_id;
        self.active = Some(BackdropState {
            ids,
            buffer: None,
            target_color,
            opacity: opacity.clamp(0.0, 1.0),
            configured: None,
            rendered_alpha: None,
        });
        Ok(surface_id)
    }

    /// Update the backdrop scrim opacity in `[0.0, 1.0]`, re-presenting a 1×1 solid buffer
    /// only when the resulting alpha byte changes and the surface has been configured.
    pub fn set_opacity(
        &mut self,
        client: &mut WaylandClient,
        opacity: f32,
    ) -> Result<(), WireError> {
        let Some(state) = self.active.as_mut() else {
            return Ok(());
        };
        state.opacity = opacity.clamp(0.0, 1.0);
        let Some((logical_w, logical_h)) = state.configured else {
            return Ok(());
        };

        let alpha = Self::scaled_alpha(state.target_color, state.opacity);
        if state.rendered_alpha == Some(alpha) {
            return Ok(());
        }

        let color =
            Rgba::new(state.target_color.r, state.target_color.g, state.target_color.b, alpha);
        let ids = state.ids;
        let new_buf = Self::present_solid(client, &ids, None, logical_w, logical_h, color)?;
        if let Some(prev) = state.buffer.replace(new_buf) {
            client.destroy_buffer(prev.buffer_id);
        }
        state.rendered_alpha = Some(alpha);
        Ok(())
    }

    fn scaled_alpha(color: Rgba, opacity: f32) -> u8 {
        ((color.a as f32) * opacity.clamp(0.0, 1.0))
            .round()
            .clamp(0.0, 255.0) as u8
    }

    fn present_solid(
        client: &mut WaylandClient,
        ids: &LayerSurfaceIds,
        serial: Option<u32>,
        logical_w: u32,
        logical_h: u32,
        color: Rgba,
    ) -> Result<ShmBuffer, WireError> {
        if ids.viewport_id.is_some() {
            let buf = client.create_solid_shm_buffer(1, 1, color)?;
            client.present_buffer(ids, serial, buf.buffer_id, logical_w, logical_h, 1, 1);
            Ok(buf)
        } else {
            client.ack_and_present_solid(ids, serial, logical_w, logical_h, 120, color)
        }
    }

    /// Handle a `zwlr_layer_surface_v1.configure` event for `surface_id`.
    ///
    /// Returns `Ok(false)` when `surface_id` does not match the active backdrop.
    pub fn handle_configure(
        &mut self,
        client: &mut WaylandClient,
        surface_id: u32,
        serial: u32,
        width: u32,
        height: u32,
    ) -> Result<bool, WireError> {
        let Some(state) = self.active.as_mut() else {
            return Ok(false);
        };
        if state.ids.surface_id != surface_id {
            return Ok(false);
        }

        let ids = state.ids;
        let logical_w = width.max(1);
        let logical_h = height.max(1);
        let alpha = Self::scaled_alpha(state.target_color, state.opacity);
        let color =
            Rgba::new(state.target_color.r, state.target_color.g, state.target_color.b, alpha);

        let new_buf = Self::present_solid(client, &ids, Some(serial), logical_w, logical_h, color)?;
        if let Some(prev) = state.buffer.replace(new_buf) {
            client.destroy_buffer(prev.buffer_id);
        }
        state.configured = Some((logical_w, logical_h));
        state.rendered_alpha = Some(alpha);
        Ok(true)
    }

    /// Close the backdrop immediately, destroying its buffer and layer surface.
    pub fn close(&mut self, client: &mut WaylandClient) {
        if let Some(state) = self.active.take() {
            if let Some(buf) = state.buffer {
                client.destroy_buffer(buf.buffer_id);
            }
            client.destroy_layer_surface(&state.ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_backdrop_starts_closed() {
        let backdrop = PopupBackdrop::new();
        assert!(!backdrop.is_open());
        assert_eq!(backdrop.surface_id(), None);
    }
}
