//! One `ext_image_copy_capture_frame_v1`. Capture is accepted once after a SHM or
//! dma-buf buffer is attached. A stopped source fails an in-flight capture with
//! `failure_reason.stopped`.

use crate::{
    capture::{self, CaptureCursor, CaptureQueueError, CaptureSample},
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_image_copy_capture_frame_v1, wl_display, ExtImageCopyCaptureFrameV1Id,
        ExtImageCopyCaptureSessionV1Id, WaylandId, WlBufferId,
    },
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ExtImageCopyCaptureFrameV1 {
    id: ExtImageCopyCaptureFrameV1Id,
    session: Resolved<ExtImageCopyCaptureSessionV1Id>,
    buffer: Option<Resolved<WlBufferId>>,
    captured: bool,
    finished: bool,
    has_buffer_damage: bool,
}

impl ExtImageCopyCaptureFrameV1 {
    pub(crate) fn new(
        id: ExtImageCopyCaptureFrameV1Id,
        session: Resolved<ExtImageCopyCaptureSessionV1Id>,
    ) -> Self {
        Self {
            id,
            session,
            buffer: None,
            captured: false,
            finished: false,
            has_buffer_damage: false,
        }
    }

    pub(crate) fn session(&self) -> Resolved<ExtImageCopyCaptureSessionV1Id> {
        self.session
    }

    pub(crate) fn fail_stopped(&mut self, dispatcher: &mut ClientDispatcher) {
        self.fail_reason(
            ext_image_copy_capture_frame_v1::FailureReason::Stopped as u32,
            dispatcher,
        );
    }

    pub(crate) fn fail_reason(&mut self, reason: u32, dispatcher: &mut ClientDispatcher) {
        if !self.captured || self.finished {
            return;
        }
        self.finished = true;
        self.send_event(ext_image_copy_capture_frame_v1::Event::Failed { reason }, dispatcher);
    }

    /// Pixels are already top-left and scanout-oriented, so the transform is normal.
    /// wlroots can send the output transform because it copies the swapchain as stored.
    pub(crate) fn ready(&mut self, sample: &CaptureSample, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        for rect in &sample.damage {
            if rect.width <= 0 || rect.height <= 0 || rect.x < 0 || rect.y < 0 {
                continue;
            }
            self.send_event(
                ext_image_copy_capture_frame_v1::Event::Damage {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                },
                dispatcher,
            );
        }
        self.send_event(
            ext_image_copy_capture_frame_v1::Event::Transform { transform: 0 },
            dispatcher,
        );
        self.send_event(
            ext_image_copy_capture_frame_v1::Event::PresentationTime {
                tv_sec_hi: sample.tv_sec_hi,
                tv_sec_lo: sample.tv_sec_lo,
                tv_nsec: sample.tv_nsec,
            },
            dispatcher,
        );
        self.send_event(ext_image_copy_capture_frame_v1::Event::Ready, dispatcher);
    }

    fn queue_capture(
        id: Resolved<ExtImageCopyCaptureFrameV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        use crate::capture::CaptureTarget;
        let (session_id, buffer, has_buffer_damage) = {
            let frame = id.rref(state);
            (frame.session, frame.buffer, frame.has_buffer_damage)
        };
        let Some(session) = session_id.try_ref(state) else {
            id.ref_mut(state).fail_stopped(dispatcher);
            return;
        };
        let target = session.target();
        let pointer = session.pointer();
        let paint = session.paint_cursors();
        let cursor_session = session.cursor_session();
        let advertised = session.advertised_size();
        // A pointer cursor session follows its pointer's seat.
        let cursor_seat = pointer.map(|pointer| {
            pointer
                .try_ref(state)
                .map(|pointer| pointer.seat())
                .unwrap_or(SeatId::TOMBSTONE)
        });
        let cursor_capture = cursor_seat.is_some();
        let advertised_dmabuf = session.advertised_dmabuf();
        let size = capture::image_copy_buffer_size(state, target, cursor_seat);
        let dmabuf =
            crate::capture_dmabuf::session_dmabuf_constraints(state, target, cursor_capture);
        if advertised != size || advertised_dmabuf != dmabuf {
            if let Some(session) = session_id.try_ref_mut(state) {
                session.send_constraints(size, dmabuf.clone(), dispatcher);
            }
        }
        let last_captured_generation = session_id
            .try_ref(state)
            .and_then(|s| s.last_captured_generation());
        let Some((width, height)) = size else {
            id.ref_mut(state).fail_reason(
                ext_image_copy_capture_frame_v1::FailureReason::Unknown as u32,
                dispatcher,
            );
            return;
        };
        let Some(buffer) = buffer else {
            id.ref_mut(state).fail_reason(
                ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints as u32,
                dispatcher,
            );
            return;
        };
        let Some(buffer_ref) = buffer.try_ref(state) else {
            id.ref_mut(state).fail_reason(
                ext_image_copy_capture_frame_v1::FailureReason::Unknown as u32,
                dispatcher,
            );
            return;
        };
        let content = buffer_ref.content().clone();
        let matches = if content.dmabuf().is_some() {
            !cursor_capture
                && dmabuf.as_ref().is_some_and(|constraints| {
                    crate::capture_dmabuf::validate_capture_dmabuf(
                        &content,
                        width,
                        height,
                        constraints,
                        true,
                    )
                    .is_ok()
                })
        } else {
            match content.begin_capture_write(width, height) {
                Ok(write) => write.stride_bytes() == (width as usize).saturating_mul(4),
                Err(_) => false,
            }
        };
        if !matches {
            id.ref_mut(state).fail_reason(
                ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints as u32,
                dispatcher,
            );
            return;
        }
        if let Some(seat) = cursor_seat {
            Self::capture_cursor(
                id,
                state,
                dispatcher,
                target,
                seat,
                cursor_session,
                buffer,
                width,
                height,
            );
            return;
        }
        let cursor = if paint { CaptureCursor::Painted } else { CaptureCursor::Hidden };
        let queued = match target {
            CaptureTarget::Output(output_id) => capture::submit_output_capture(
                state, dispatcher, output_id, buffer, cursor, None, true,
            ),
            CaptureTarget::Toplevel(key) => {
                let current_gen = capture::toplevel_generation(&state.capture, key);
                let wait_for_damage =
                    !paint && !has_buffer_damage && last_captured_generation == Some(current_gen);
                capture::submit_toplevel_capture_gated(
                    state,
                    dispatcher,
                    key,
                    buffer,
                    cursor,
                    true,
                    wait_for_damage,
                )
            }
        };
        match queued {
            Ok(job) => state.capture.bind_ext_frame_job(id.wayland_id(), job),
            Err(CaptureQueueError::Protected | CaptureQueueError::SourceGone) => {
                id.ref_mut(state).fail_stopped(dispatcher);
            }
            Err(
                CaptureQueueError::Buffer(_)
                | CaptureQueueError::BufferGone
                | CaptureQueueError::EmptyRegion
                | CaptureQueueError::Dmabuf(_),
            ) => {
                id.ref_mut(state).fail_reason(
                    ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints as u32,
                    dispatcher,
                );
            }
            Err(CaptureQueueError::BufferBusy) => {
                id.ref_mut(state).fail_reason(
                    ext_image_copy_capture_frame_v1::FailureReason::Unknown as u32,
                    dispatcher,
                );
            }
        }
    }

    fn capture_cursor(
        id: Resolved<ExtImageCopyCaptureFrameV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        target: capture::CaptureTarget,
        seat: SeatId,
        cursor_session: Option<
            Resolved<crate::protocol_generated::ExtImageCopyCaptureCursorSessionV1Id>,
        >,
        buffer: Resolved<WlBufferId>,
        width: i32,
        height: i32,
    ) {
        let Some(placement) = capture::cursor_placement(state, seat, target) else {
            if let Some(cursor) = cursor_session.and_then(|cursor| cursor.try_ref_mut(state)) {
                cursor.note_left(dispatcher);
            }
            id.ref_mut(state).fail_reason(
                ext_image_copy_capture_frame_v1::FailureReason::Unknown as u32,
                dispatcher,
            );
            return;
        };
        if !placement.inside || placement.image.width != width || placement.image.height != height {
            if let Some(cursor) = cursor_session.and_then(|cursor| cursor.try_ref_mut(state)) {
                if !placement.inside {
                    cursor.note_left(dispatcher);
                }
            }
            let reason = if placement.inside {
                ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints
            } else {
                ext_image_copy_capture_frame_v1::FailureReason::Unknown
            };
            id.ref_mut(state).fail_reason(reason as u32, dispatcher);
            return;
        }
        let Some(buffer_ref) = buffer.try_ref(state) else {
            id.ref_mut(state).fail_reason(
                ext_image_copy_capture_frame_v1::FailureReason::Unknown as u32,
                dispatcher,
            );
            return;
        };
        let written = {
            buffer_ref
                .content()
                .begin_capture_write(width, height)
                .and_then(|write| {
                    write.write_top_left(&placement.image.argb, placement.image.stride)
                })
                .is_ok()
        };
        if !written {
            id.ref_mut(state).fail_reason(
                ext_image_copy_capture_frame_v1::FailureReason::Unknown as u32,
                dispatcher,
            );
            return;
        }
        if let Some(cursor) = cursor_session.and_then(|cursor| cursor.try_ref_mut(state)) {
            cursor.note_cursor(
                placement.position,
                (placement.image.hotspot_x, placement.image.hotspot_y),
                dispatcher,
            );
        }
        let now = capture::capture_timestamp_now();
        id.ref_mut(state).ready(
            &CaptureSample {
                rect: capture::CapturePixelRect { x: 0, y: 0, width, height },
                stride: (width as usize).saturating_mul(4),
                flags: 0,
                tv_sec_hi: (now.sec >> 32) as u32,
                tv_sec_lo: now.sec as u32,
                tv_nsec: now.nsec,
                damage: vec![capture::CapturePixelRect { x: 0, y: 0, width, height }],
            },
            dispatcher,
        );
    }

    fn delete_self(
        id: Resolved<ExtImageCopyCaptureFrameV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let session_id = id.rref(state).session;
        if let Some(session) = session_id.try_ref_mut(state) {
            session.clear_frame(id.wayland_id());
        }
        state.capture.forget_ext_frame(id);
        client.delete_id(&WlDisplay::default(), state, dispatcher, id.wayland_id().into());
    }

    fn reject_after_capture(&self, client: &mut Client, dispatcher: &mut ClientDispatcher) -> bool {
        if self.captured || self.finished {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                ext_image_copy_capture_frame_v1::Error::AlreadyCaptured as u32,
                "ext_image_copy_capture_frame_v1 request after capture",
            );
            true
        } else {
            false
        }
    }
}

impl WaylandObject for ExtImageCopyCaptureFrameV1 {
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
        use ext_image_copy_capture_frame_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => Self::delete_self(this, client, state, dispatcher),
            AttachBuffer { buffer } => {
                if this.rref(state).reject_after_capture(client, dispatcher) {
                    return Ok(());
                }
                let Some(buffer) = client.resolve(buffer, state) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::InvalidObject as u32,
                        "ext_image_copy_capture_frame_v1.attach_buffer requires a live wl_buffer",
                    );
                    return Ok(());
                };
                this.ref_mut(state).buffer = Some(buffer);
            }
            DamageBuffer { x, y, width, height } => {
                if this.rref(state).reject_after_capture(client, dispatcher) {
                    return Ok(());
                }
                if x < 0 || y < 0 || width <= 0 || height <= 0 {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage as u32,
                        "ext_image_copy_capture_frame_v1.damage_buffer region is invalid",
                    );
                    return Ok(());
                }
                this.ref_mut(state).has_buffer_damage = true;
            }
            Capture => {
                if this.rref(state).reject_after_capture(client, dispatcher) {
                    return Ok(());
                }
                let (has_buffer, session_id) = {
                    let frame = this.rref(state);
                    (frame.buffer.is_some(), frame.session)
                };
                if !has_buffer {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        ext_image_copy_capture_frame_v1::Error::NoBuffer as u32,
                        "ext_image_copy_capture_frame_v1.capture without attach_buffer",
                    );
                    return Ok(());
                }
                let stopped = session_id
                    .try_ref(state)
                    .is_some_and(|session| session.is_stopped());
                {
                    let frame = this.ref_mut(state);
                    frame.captured = true;
                    if stopped {
                        frame.fail_stopped(dispatcher);
                        return Ok(());
                    }
                }
                Self::queue_capture(this, state, dispatcher);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        id: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        state.capture.forget_ext_frame(id);
    }
}

crate::object::impl_object_for_wayland!(ExtImageCopyCaptureFrameV1);
