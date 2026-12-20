//! `ext_image_copy_capture_cursor_session_v1`. `get_capture_session` may be sent once.
//! Destroying this object leaves the image-copy session and its frames in place.

use crate::{
    capture::{self, CaptureTarget},
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_image_copy_capture_cursor_session_v1, ExtImageCopyCaptureCursorSessionV1Id,
        ExtImageCopyCaptureSessionV1Id, WaylandId, WlPointerId,
    },
    seats::SeatId,
    state::State,
    wayland_objects::{
        ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct ExtImageCopyCaptureCursorSessionV1 {
    id: ExtImageCopyCaptureCursorSessionV1Id,
    target: CaptureTarget,
    pointer: Resolved<WlPointerId>,
    session: Option<Resolved<ExtImageCopyCaptureSessionV1Id>>,
    entered: bool,
    position: Option<(i32, i32)>,
    hotspot: Option<(i32, i32)>,
}

impl ExtImageCopyCaptureCursorSessionV1 {
    pub(crate) fn new(
        id: ExtImageCopyCaptureCursorSessionV1Id,
        target: CaptureTarget,
        pointer: Resolved<WlPointerId>,
    ) -> Self {
        Self {
            id,
            target,
            pointer,
            session: None,
            entered: false,
            position: None,
            hotspot: None,
        }
    }

    pub(crate) fn note_left(&mut self, dispatcher: &mut ClientDispatcher) {
        if !self.entered {
            return;
        }
        self.entered = false;
        self.send_event(ext_image_copy_capture_cursor_session_v1::Event::Leave, dispatcher);
    }

    pub(crate) fn note_cursor(
        &mut self,
        position: (i32, i32),
        hotspot: (i32, i32),
        dispatcher: &mut ClientDispatcher,
    ) {
        if !self.entered {
            self.entered = true;
            self.send_event(ext_image_copy_capture_cursor_session_v1::Event::Enter, dispatcher);
        }
        if self.position != Some(position) {
            self.position = Some(position);
            self.send_event(
                ext_image_copy_capture_cursor_session_v1::Event::Position {
                    x: position.0,
                    y: position.1,
                },
                dispatcher,
            );
        }
        if self.hotspot != Some(hotspot) {
            self.hotspot = Some(hotspot);
            self.send_event(
                ext_image_copy_capture_cursor_session_v1::Event::Hotspot {
                    x: hotspot.0,
                    y: hotspot.1,
                },
                dispatcher,
            );
        }
    }
}

impl WaylandObject for ExtImageCopyCaptureCursorSessionV1 {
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
        use ext_image_copy_capture_cursor_session_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            GetCaptureSession { session } => {
                let (has_session, target, pointer) = {
                    let obj = this.rref(state);
                    (obj.session.is_some(), obj.target, obj.pointer)
                };
                if has_session {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession as u32,
                        "ext_image_copy_capture_cursor_session_v1.get_capture_session sent twice",
                    );
                    return Ok(());
                }
                if pointer.try_ref(state).is_none() {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        crate::protocol_generated::wl_display::Error::InvalidObject as u32,
                        "pointer cursor capture session pointer is gone",
                    );
                    return Ok(());
                }
                let (resolved, _) = client.insert_object(
                    state,
                    ExtImageCopyCaptureSessionV1::new(session, target, false, Some(pointer)),
                );
                this.ref_mut(state).session = Some(resolved);
                state.capture.track_session(resolved, target, Some(pointer));
                let seat = pointer
                    .try_ref(state)
                    .map(|pointer| pointer.seat())
                    .unwrap_or(SeatId::TOMBSTONE);
                let size = capture::image_copy_buffer_size(state, target, Some(seat));
                let placement = capture::cursor_placement(state, seat, target);
                if let Some(session) = resolved.try_ref_mut(state) {
                    session.set_cursor_session(this);
                    session.send_constraints(size, None, dispatcher);
                }
                if let Some(placement) = placement {
                    if placement.inside {
                        this.ref_mut(state).note_cursor(
                            placement.position,
                            (placement.image.hotspot_x, placement.image.hotspot_y),
                            dispatcher,
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ExtImageCopyCaptureCursorSessionV1);
