use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwp_pointer_gesture_pinch_v1, WaylandId, WlPointerId, WlSurfaceId,
        ZwpPointerGesturePinchV1Id,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwpPointerGesturePinchV1 {
    id: ZwpPointerGesturePinchV1Id,
    pointer: Resolved<WlPointerId>,
}

impl ZwpPointerGesturePinchV1 {
    pub(crate) fn new(id: ZwpPointerGesturePinchV1Id, pointer: Resolved<WlPointerId>) -> Self {
        Self { id, pointer }
    }

    fn unregister(this: Resolved<ZwpPointerGesturePinchV1Id>, state: &mut State) {
        let pointer = this.rref(state).pointer;
        for seat in state.seats.ids() {
            state.seats[seat].unregister_pointer_gesture(pointer, this.wayland_id().into());
        }
    }

    pub(crate) fn send_begin(
        &self,
        serial: u32,
        time: u32,
        surface: Resolved<WlSurfaceId>,
        fingers: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            zwp_pointer_gesture_pinch_v1::Event::Begin {
                serial,
                time,
                surface: surface.wayland_id(),
                fingers,
            },
            dispatcher,
        );
    }

    pub(crate) fn send_update(
        &self,
        time: u32,
        dx: f32,
        dy: f32,
        scale: f32,
        rotation: f32,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            zwp_pointer_gesture_pinch_v1::Event::Update { time, dx, dy, scale, rotation },
            dispatcher,
        );
    }

    pub(crate) fn send_end(
        &self,
        serial: u32,
        time: u32,
        cancelled: bool,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            zwp_pointer_gesture_pinch_v1::Event::End {
                serial,
                time,
                cancelled: i32::from(cancelled),
            },
            dispatcher,
        );
    }
}

impl WaylandObject for ZwpPointerGesturePinchV1 {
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
            zwp_pointer_gesture_pinch_v1::Request::Destroy => {
                Self::unregister(this, state);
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
        Self::unregister(this, state);
    }
}

crate::object::impl_object_for_wayland!(ZwpPointerGesturePinchV1);
