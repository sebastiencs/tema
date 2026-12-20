use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wp_fifo_v1, WaylandId, WlSurfaceId, WpFifoV1Id},
    state::State,
    wayland_objects::{wl_display::WlDisplay, wl_surface::WlSurface},
};

#[derive(Debug)]
pub struct WpFifoV1 {
    id: WpFifoV1Id,
    /// `None` once the `wl_surface` is destroyed.
    surface: Option<Resolved<WlSurfaceId>>,
}

impl WpFifoV1 {
    pub fn new(id: WpFifoV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface: Some(surface) }
    }

    pub(crate) fn mark_surface_destroyed(&mut self) {
        self.surface = None;
    }

    /// The surface, while it is alive.
    fn live_surface(this: Resolved<WpFifoV1Id>, state: &State) -> Option<Resolved<WlSurfaceId>> {
        let surface = this.rref(state).surface?;
        surface.exists(state).then_some(surface)
    }

    fn surface_destroyed(
        this: Resolved<WpFifoV1Id>,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
    ) {
        client.protocol_violation_disconnect(
            dispatcher,
            this.wayland_id().into(),
            wp_fifo_v1::Error::SurfaceDestroyed as u32,
            "wl_surface was destroyed",
        );
    }
}

impl WaylandObject for WpFifoV1 {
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
        use wp_fifo_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetBarrier => {
                let Some(surface) = Self::live_surface(this, state) else {
                    Self::surface_destroyed(this, client, dispatcher);
                    return Ok(());
                };
                surface.ref_mut(state).set_pending_fifo_barrier();
            }
            WaitBarrier => {
                let Some(surface) = Self::live_surface(this, state) else {
                    Self::surface_destroyed(this, client, dispatcher);
                    return Ok(());
                };
                surface.ref_mut(state).set_pending_fifo_wait();
            }
            Destroy => {
                if let Some(surface) = Self::live_surface(this, state) {
                    surface.ref_mut(state).clear_fifo_object(this);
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
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(surface) = Self::live_surface(this, state) {
            surface.ref_mut(state).clear_fifo_object(this);
        }
    }
}

crate::object::impl_object_for_wayland!(WpFifoV1);
