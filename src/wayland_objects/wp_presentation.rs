use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_display, wp_presentation, Constants, NewId, WaylandId, WlSurfaceId,
        WpPresentationFeedbackId, WpPresentationId,
    },
    state::State,
};

use super::{wl_display::WlDisplay, wp_presentation_feedback::WpPresentationFeedback};

#[derive(Debug)]
pub struct WpPresentationGlobal;

impl WpPresentationGlobal {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self {})
    }
}

impl Global for WpPresentationGlobal {
    fn interface(&self) -> (&'static str, u32) {
        (WpPresentation::INTERFACE_NAME, WpPresentation::INTERFACE_VERSION)
    }
    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let id = WpPresentationId::from(id);
        let wp_presentation = WpPresentation { id, version };

        wp_presentation.send_clock_id(dispatcher);

        client.insert_object(state, wp_presentation);
    }
}

#[derive(Debug)]
pub struct WpPresentation {
    id: WpPresentationId,
    version: u32,
}

impl WpPresentation {
    pub fn new(id: WpPresentationId, version: u32) -> Self {
        Self { id, version }
    }
}

impl WaylandObject for WpPresentation {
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
        use wp_presentation::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Feedback { surface, callback } => {
                let version = this.rref(state).version;
                Self::on_feedback(version, client, state, dispatcher, surface, callback)?;
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpPresentation);

impl WpPresentation {
    pub fn send_clock_id(&self, dispatcher: &mut ClientDispatcher) {
        let clock_id = wp_presentation::Event::ClockId { clk_id: libc::CLOCK_MONOTONIC as u32 };
        self.send_event(clock_id, dispatcher);
    }

    fn on_feedback(
        version: u32,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        surface: WlSurfaceId,
        callback: WpPresentationFeedbackId,
    ) -> RequestResult {
        let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;

        client.insert_object(state, WpPresentationFeedback::new(callback, version));
        let feedback = client.resolve(callback, state).unwrap();

        let surface = surface.ref_mut(state);
        surface.queue_presentation_feedback(feedback, version, None);

        Ok(())
    }
}
