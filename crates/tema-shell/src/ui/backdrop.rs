use crate::{
    config::Rgba,
    wayland::{
        client::{LayerSurfaceIds, WaylandClient},
        proto::{zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor},
        shm::ShmBuffer,
        wire::WireError,
    },
};

struct BackdropState {
    ids: LayerSurfaceIds,
    buffer: Option<ShmBuffer>,
}

/// Transient full-output `WlrLayer.Overlay` click-outside/Escape dismissal surface.
///
/// Mapped only while a popup is open and destroyed immediately on close.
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

    /// Open the backdrop overlay on `output_id` (or compositor-chosen output when `None`),
    /// closing any previously open backdrop first so repeated calls never leak a layer surface.
    pub fn open(
        &mut self,
        client: &mut WaylandClient,
        output_id: Option<u32>,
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
        self.active = Some(BackdropState { ids, buffer: None });
        Ok(surface_id)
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

        if let Some(prev) = state.buffer.take() {
            client.destroy_buffer(prev.buffer_id);
        }

        let ids = state.ids;
        let logical_w = width.max(1);
        let logical_h = height.max(1);
        let transparent = Rgba::new(0, 0, 0, 0);

        let buf = if ids.viewport_id.is_some() {
            let buf = client.create_solid_shm_buffer(1, 1, transparent)?;
            client.present_buffer(&ids, Some(serial), buf.buffer_id, logical_w, logical_h, 1, 1);
            buf
        } else {
            client.ack_and_present_solid(
                &ids,
                Some(serial),
                logical_w,
                logical_h,
                120,
                transparent,
            )?
        };
        state.buffer = Some(buf);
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
