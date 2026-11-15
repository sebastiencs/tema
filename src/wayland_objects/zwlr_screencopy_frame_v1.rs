//! One `zwlr_screencopy_frame_v1`. Copy (SHM or dma-buf) is accepted once and queued on the shared capture backend.
//! Losing the output fails the frame, as wlroots does in `wlr_screencopy_v1`.

use crate::{
    capture::{self, CaptureCursor, CaptureQueueError, CaptureSample},
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wl_display, zwlr_screencopy_frame_v1, WaylandId, WlBufferId, ZwlrScreencopyFrameV1Id,
    },
    state::{GrabbedObject, OutputId, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwlrScreencopyFrameV1 {
    id: ZwlrScreencopyFrameV1Id,
    version: u32,
    output_id: OutputId,
    overlay_cursor: bool,
    region: Option<(i32, i32, i32, i32)>,
    used: bool,
    finished: bool,
    /// Whether `advertise` sent a `linux_dmabuf` event for this frame.
    advertised_dmabuf: bool,
    buffer: Option<Resolved<WlBufferId>>,
}

impl ZwlrScreencopyFrameV1 {
    pub(crate) fn new(
        id: ZwlrScreencopyFrameV1Id,
        version: u32,
        output_id: OutputId,
        overlay_cursor: bool,
        region: Option<(i32, i32, i32, i32)>,
    ) -> Self {
        Self {
            id,
            version,
            output_id,
            overlay_cursor,
            region,
            used: false,
            finished: false,
            advertised_dmabuf: false,
            buffer: None,
        }
    }

    pub(crate) fn overlay_cursor(&self) -> bool {
        self.overlay_cursor
    }

    pub(crate) fn region(&self) -> Option<(i32, i32, i32, i32)> {
        self.region
    }

    pub(crate) fn output_id(&self) -> OutputId {
        self.output_id
    }

    pub(crate) fn fail(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.send_event(zwlr_screencopy_frame_v1::Event::Failed, dispatcher);
    }

    /// wlroots sends one preferred SHM format. The 8-bit formats this compositor writes are
    /// advertised, ARGB8888 first. At version 3 one `linux_dmabuf` follows when the output's
    /// device can draw the copy (`capture_dmabuf::screencopy_dmabuf_format`), then
    /// `buffer_done`. A 10-bit scanout is converted to the SHM pixels.
    pub(crate) fn advertise(
        &mut self,
        width: i32,
        height: i32,
        dmabuf_format: Option<u32>,
        dispatcher: &mut ClientDispatcher,
    ) {
        let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
            self.fail(dispatcher);
            return;
        };
        let stride = width.saturating_mul(4);
        for format in crate::drm::shm_capture_formats().filter_map(|format| format.wayland_shm_id) {
            self.send_event(
                zwlr_screencopy_frame_v1::Event::Buffer { format, width, height, stride },
                dispatcher,
            );
        }
        let dmabuf_format =
            dmabuf_format.filter(|_| self.version >= zwlr_screencopy_frame_v1::LINUX_DMABUF_SINCE);
        if let Some(format) = dmabuf_format {
            self.advertised_dmabuf = true;
            self.send_event(
                zwlr_screencopy_frame_v1::Event::LinuxDmabuf { format, width, height },
                dispatcher,
            );
        }
        if self.version >= zwlr_screencopy_frame_v1::BUFFER_DONE_SINCE {
            self.send_event(zwlr_screencopy_frame_v1::Event::BufferDone, dispatcher);
        }
    }

    /// Protocol order is `flags`, then `damage` when the copy asked for it, then `ready`.
    pub(crate) fn ready(&mut self, sample: &CaptureSample, dispatcher: &mut ClientDispatcher) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.send_event(zwlr_screencopy_frame_v1::Event::Flags { flags: sample.flags }, dispatcher);
        if self.version >= zwlr_screencopy_frame_v1::DAMAGE_SINCE {
            for rect in &sample.damage {
                if rect.width <= 0 || rect.height <= 0 || rect.x < 0 || rect.y < 0 {
                    continue;
                }
                self.send_event(
                    zwlr_screencopy_frame_v1::Event::Damage {
                        x: rect.x as u32,
                        y: rect.y as u32,
                        width: rect.width as u32,
                        height: rect.height as u32,
                    },
                    dispatcher,
                );
            }
        }
        self.send_event(
            zwlr_screencopy_frame_v1::Event::Ready {
                tv_sec_hi: sample.tv_sec_hi,
                tv_sec_lo: sample.tv_sec_lo,
                tv_nsec: sample.tv_nsec,
            },
            dispatcher,
        );
    }

    fn delete_self(
        &self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(frame) = client.resolve(self.id, state) {
            state.capture.forget_screencopy(frame);
        }
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
    }

    fn copy(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        buffer: WlBufferId,
        with_damage: bool,
    ) {
        if with_damage && self.version < zwlr_screencopy_frame_v1::COPY_WITH_DAMAGE_SINCE {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                wl_display::Error::InvalidMethod as u32,
                "zwlr_screencopy_frame_v1.copy_with_damage requires version 2",
            );
            return;
        }
        if self.used || self.finished {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                zwlr_screencopy_frame_v1::Error::AlreadyUsed as u32,
                "zwlr_screencopy_frame_v1 copy was already requested",
            );
            return;
        }
        let Some(buffer) = client.resolve::<WlBufferId>(buffer, state) else {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                wl_display::Error::InvalidObject as u32,
                "zwlr_screencopy_frame_v1 copy requires a live wl_buffer",
            );
            return;
        };
        let rect = state.outputs.try_get(self.output_id).and_then(|output| {
            capture::output_capture_rect(
                output.current_mode.width,
                output.current_mode.height,
                output.scale,
                output.transform,
                self.region,
            )
        });
        let Some(rect) = rect else {
            self.used = true;
            self.fail(dispatcher);
            return;
        };
        let Some(buffer_ref) = buffer.try_ref(state) else {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                zwlr_screencopy_frame_v1::Error::InvalidBuffer as u32,
                "zwlr_screencopy_frame_v1 copy buffer has the wrong size, format, or stride",
            );
            return;
        };
        let content = buffer_ref.content().clone();
        if content.dmabuf().is_some() && content.import_rejected() {
            self.used = true;
            self.fail(dispatcher);
            return;
        }
        let dmabuf_constraints = content
            .dmabuf()
            .is_some()
            .then(|| {
                crate::capture_dmabuf::dmabuf_constraints(
                    state,
                    capture::CaptureTarget::Output(self.output_id),
                )
            })
            .flatten();
        let content_size_matches = content
            .dmabuf()
            .is_some_and(|dmabuf| dmabuf.width == rect.width && dmabuf.height == rect.height);
        if self.advertised_dmabuf
            && content.dmabuf().is_some()
            && content_size_matches
            && (crate::capture_dmabuf::screencopy_dmabuf_format(state, self.output_id).is_none()
                || dmabuf_constraints.is_none())
        {
            // The output stopped offering dma-buf after the frame was advertised; not the client's fault.
            self.used = true;
            self.fail(dispatcher);
            return;
        }
        let buffer_matches = if content.dmabuf().is_some() {
            crate::capture_dmabuf::screencopy_dmabuf_format(state, self.output_id).is_some()
                && dmabuf_constraints.is_some_and(|constraints| {
                    crate::capture_dmabuf::validate_capture_dmabuf(
                        &content,
                        rect.width,
                        rect.height,
                        &constraints,
                        false,
                    )
                    .is_ok()
                })
        } else {
            match content.begin_capture_write(rect.width, rect.height) {
                Ok(write) => write.stride_bytes() == rect.width as usize * 4,
                Err(_) => false,
            }
        };
        if !buffer_matches {
            client.protocol_violation_disconnect(
                dispatcher,
                self.id.into(),
                zwlr_screencopy_frame_v1::Error::InvalidBuffer as u32,
                "zwlr_screencopy_frame_v1 copy buffer has the wrong size, format, or stride",
            );
            return;
        }
        let cursor =
            if self.overlay_cursor { CaptureCursor::Painted } else { CaptureCursor::Hidden };
        match capture::submit_output_capture(
            state,
            dispatcher,
            self.output_id,
            buffer,
            cursor,
            self.region,
            with_damage,
        ) {
            Ok(job) => {
                self.used = true;
                self.buffer = Some(buffer);
                state.capture.bind_screencopy_job(self.id, job);
            }
            // Defensive: `copy` checked the constraints above, in this same request.
            Err(CaptureQueueError::Dmabuf(crate::capture_dmabuf::CaptureDmabufError::NoDevice)) => {
                self.used = true;
                self.fail(dispatcher);
            }
            Err(
                CaptureQueueError::Buffer(_)
                | CaptureQueueError::BufferGone
                | CaptureQueueError::Dmabuf(_),
            ) => {
                client.protocol_violation_disconnect(
                    dispatcher,
                    self.id.into(),
                    zwlr_screencopy_frame_v1::Error::InvalidBuffer as u32,
                    "zwlr_screencopy_frame_v1 copy buffer has the wrong size, format, or stride",
                );
            }
            Err(
                CaptureQueueError::SourceGone
                | CaptureQueueError::EmptyRegion
                | CaptureQueueError::BufferBusy
                | CaptureQueueError::Protected,
            ) => {
                self.used = true;
                self.fail(dispatcher);
            }
        }
    }
}

impl Object for ZwlrScreencopyFrameV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_screencopy_frame_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => self.delete_self(client, state, dispatcher),
            Copy { buffer } => self.copy(client, state, dispatcher, buffer, false),
            CopyWithDamage { buffer } => self.copy(client, state, dispatcher, buffer, true),
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(frame) = client.resolve(self.id, state) {
            state.capture.forget_screencopy(frame);
        }
    }
}
