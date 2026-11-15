//! One `ext_image_copy_capture_session_v1`. At most one frame exists at a time.
//! SHM and dma-buf constraints are sent when the source size is known. `stopped` is sent once.

use crate::{
    capture::CaptureTarget,
    capture_dmabuf::CaptureDmabufConstraints,
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        ext_image_copy_capture_session_v1, ExtImageCopyCaptureCursorSessionV1Id,
        ExtImageCopyCaptureFrameV1Id, ExtImageCopyCaptureSessionV1Id, WaylandId, WlPointerId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct ExtImageCopyCaptureSessionV1 {
    id: ExtImageCopyCaptureSessionV1Id,
    target: CaptureTarget,
    paint_cursors: bool,
    pointer: Option<Resolved<WlPointerId>>,
    cursor_session: Option<Resolved<ExtImageCopyCaptureCursorSessionV1Id>>,
    frame: Option<Resolved<ExtImageCopyCaptureFrameV1Id>>,
    stopped: bool,
    advertised: Option<(i32, i32)>,
    advertised_dmabuf: Option<CaptureDmabufConstraints>,
}

impl ExtImageCopyCaptureSessionV1 {
    pub(crate) fn new(
        id: ExtImageCopyCaptureSessionV1Id,
        target: CaptureTarget,
        paint_cursors: bool,
        pointer: Option<Resolved<WlPointerId>>,
    ) -> Self {
        Self {
            id,
            target,
            paint_cursors,
            pointer,
            cursor_session: None,
            frame: None,
            stopped: false,
            advertised: None,
            advertised_dmabuf: None,
        }
    }

    pub(crate) fn target(&self) -> CaptureTarget {
        self.target
    }

    pub(crate) fn paint_cursors(&self) -> bool {
        self.paint_cursors
    }

    pub(crate) fn pointer(&self) -> Option<Resolved<WlPointerId>> {
        self.pointer
    }

    pub(crate) fn cursor_session(&self) -> Option<Resolved<ExtImageCopyCaptureCursorSessionV1Id>> {
        self.cursor_session
    }

    pub(crate) fn set_cursor_session(
        &mut self,
        cursor_session: Resolved<ExtImageCopyCaptureCursorSessionV1Id>,
    ) {
        self.cursor_session = Some(cursor_session);
    }

    pub(crate) fn advertised_size(&self) -> Option<(i32, i32)> {
        self.advertised
    }

    pub(crate) fn advertised_dmabuf(&self) -> Option<CaptureDmabufConstraints> {
        self.advertised_dmabuf.clone()
    }

    /// SHM formats, then the dma-buf device and formats when a device can draw this source,
    /// then the source size and `done`. A cursor session gets SHM only. A cursor session with
    /// no cursor image waits for one.
    pub(crate) fn send_constraints(
        &mut self,
        size: Option<(i32, i32)>,
        dmabuf: Option<CaptureDmabufConstraints>,
        dispatcher: &mut ClientDispatcher,
    ) {
        let Some((width, height)) = size else {
            if self.pointer.is_none() {
                self.mark_stopped(dispatcher);
            }
            return;
        };
        let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
            self.mark_stopped(dispatcher);
            return;
        };
        if self.stopped {
            return;
        }
        for format in crate::drm::shm_capture_formats().filter_map(|format| format.wayland_shm_id) {
            self.send_event(
                ext_image_copy_capture_session_v1::Event::ShmFormat { format },
                dispatcher,
            );
        }
        if let Some(constraints) = &dmabuf {
            self.send_event(
                ext_image_copy_capture_session_v1::Event::DmabufDevice {
                    device: crate::capture_dmabuf::device_array(constraints.device),
                },
                dispatcher,
            );
            for format in &constraints.formats {
                self.send_event(
                    ext_image_copy_capture_session_v1::Event::DmabufFormat {
                        format: format.fourcc as u32,
                        modifiers: crate::capture_dmabuf::modifier_array(&format.modifiers),
                    },
                    dispatcher,
                );
            }
        }
        self.send_event(
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height },
            dispatcher,
        );
        self.send_event(ext_image_copy_capture_session_v1::Event::Done, dispatcher);
        self.advertised = Some((width as i32, height as i32));
        self.advertised_dmabuf = dmabuf;
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub(crate) fn mark_stopped(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.send_event(ext_image_copy_capture_session_v1::Event::Stopped, dispatcher);
    }

    pub(crate) fn clear_frame(&mut self, frame: ExtImageCopyCaptureFrameV1Id) {
        if self
            .frame
            .is_some_and(|existing| existing.wayland_id() == frame)
        {
            self.frame = None;
        }
    }

    fn delete_self(
        &self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(session) = client.resolve(self.id, state) {
            state.capture.forget_session(session);
        }
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
    }
}

impl Object for ExtImageCopyCaptureSessionV1 {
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
        use ext_image_copy_capture_session_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => self.delete_self(client, state, dispatcher),
            CreateFrame { frame } => {
                if self
                    .frame
                    .is_some_and(|existing| existing.try_ref(state).is_some())
                {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        ext_image_copy_capture_session_v1::Error::DuplicateFrame as u32,
                        "ext_image_copy_capture_session_v1.create_frame while a frame exists",
                    );
                    return Ok(());
                }
                let target = self.target;
                let pointer = self.pointer;
                let session = client.resolve_this(&self, state);
                let (resolved, _) =
                    client.insert_object(state, ExtImageCopyCaptureFrameV1::new(frame, session));
                self.frame = Some(resolved);
                state.capture.track_ext_frame(resolved, target, pointer);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(session) = client.resolve(self.id, state) {
            state.capture.forget_session(session);
        }
    }
}
