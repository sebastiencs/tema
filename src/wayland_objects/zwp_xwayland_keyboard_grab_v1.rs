use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_xwayland_keyboard_grab_v1, WaylandId, WlSurfaceId, ZwpXwaylandKeyboardGrabV1Id,
    },
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwpXwaylandKeyboardGrabV1 {
    id: ZwpXwaylandKeyboardGrabV1Id,
    surface: Option<Resolved<WlSurfaceId>>,
    user_enabled: bool,
    seat: SeatId,
}

impl ZwpXwaylandKeyboardGrabV1 {
    pub(crate) fn new(
        id: ZwpXwaylandKeyboardGrabV1Id,
        surface: Option<Resolved<WlSurfaceId>>,
        user_enabled: bool,
        seat: SeatId,
    ) -> Self {
        Self { id, surface, user_enabled, seat }
    }
}

impl WaylandObject for ZwpXwaylandKeyboardGrabV1 {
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
        match client.parse::<Self>(req, dispatcher)? {
            zwp_xwayland_keyboard_grab_v1::Request::Destroy => {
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

crate::object::impl_object_for_wayland!(ZwpXwaylandKeyboardGrabV1);
