use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};

use {
    super::{
        shm::{is_supported_capture_shm_format, shm_to_rgba, ShmPoolBuffer},
        wire::{MsgBuilder, MsgReader, RawMessage, WaylandSocket, WL_DISPLAY_ID},
    },
    crate::oracle::{CapturedFrame, RectU},
};

mod proto {
    use crate::wayland::wire::EncodedMessage;

    use super::*;

    pub mod wl_display {
        use super::*;

        pub mod req {
            pub const SYNC: u16 = 0;
            pub const GET_REGISTRY: u16 = 1;
        }
        pub mod evt {
            pub const ERROR: u16 = 0;
            pub const DELETE_ID: u16 = 1;
        }

        pub fn sync(callback_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(callback_id);
            b.finish(WL_DISPLAY_ID, req::SYNC)
        }

        pub fn get_registry(registry_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(registry_id);
            b.finish(WL_DISPLAY_ID, req::GET_REGISTRY)
        }
    }

    pub mod wl_registry {
        use super::*;

        pub mod req {
            pub const BIND: u16 = 0;
        }
        pub mod evt {
            pub const GLOBAL: u16 = 0;
        }

        pub fn bind(
            registry_id: u32,
            name: u32,
            iface: &str,
            version: u32,
            new_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(name).str(iface).u32(version).u32(new_id);
            b.finish(registry_id, req::BIND)
        }
    }

    pub mod wl_callback {
        pub mod evt {
            pub const DONE: u16 = 0;
        }
    }

    pub mod wl_compositor {
        use super::*;

        pub const INTERFACE: &str = "wl_compositor";
        pub mod req {
            pub const CREATE_SURFACE: u16 = 0;
        }

        pub fn create_surface(compositor_id: u32, surface_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(surface_id);
            b.finish(compositor_id, req::CREATE_SURFACE)
        }
    }

    pub mod wl_shm {
        pub const INTERFACE: &str = "wl_shm";
    }

    pub mod wl_surface {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const ATTACH: u16 = 1;
            pub const COMMIT: u16 = 6;
            pub const SET_BUFFER_TRANSFORM: u16 = 7;
            pub const DAMAGE_BUFFER: u16 = 9;
        }

        pub fn destroy(surface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(surface_id, req::DESTROY)
        }

        pub fn attach(surface_id: u32, buffer_id: u32, x: i32, y: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(buffer_id).i32(x).i32(y);
            b.finish(surface_id, req::ATTACH)
        }

        pub fn commit(surface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(surface_id, req::COMMIT)
        }

        pub fn set_buffer_transform(surface_id: u32, transform: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(transform);
            b.finish(surface_id, req::SET_BUFFER_TRANSFORM)
        }

        pub fn damage_buffer(surface_id: u32, x: i32, y: i32, w: i32, h: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(x).i32(y).i32(w).i32(h);
            b.finish(surface_id, req::DAMAGE_BUFFER)
        }
    }

    pub mod wl_output {
        pub const INTERFACE: &str = "wl_output";
        pub mod evt {
            pub const GEOMETRY: u16 = 0;
            pub const MODE: u16 = 1;
            pub const DONE: u16 = 2;
            pub const SCALE: u16 = 3;
            pub const NAME: u16 = 4;
            pub const DESCRIPTION: u16 = 5;
        }
    }

    pub mod xdg_wm_base {
        use super::*;

        pub const INTERFACE: &str = "xdg_wm_base";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_XDG_SURFACE: u16 = 2;
            pub const PONG: u16 = 3;
        }
        pub mod evt {
            pub const PING: u16 = 0;
        }

        pub fn get_xdg_surface(
            wm_base_id: u32,
            xdg_surface_id: u32,
            surface_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(xdg_surface_id).u32(surface_id);
            b.finish(wm_base_id, req::GET_XDG_SURFACE)
        }

        pub fn pong(wm_base_id: u32, serial: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(serial);
            b.finish(wm_base_id, req::PONG)
        }
    }

    pub mod xdg_surface {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const GET_TOPLEVEL: u16 = 1;
            pub const ACK_CONFIGURE: u16 = 4;
        }
        pub mod evt {
            pub const CONFIGURE: u16 = 0;
        }

        pub fn destroy(xdg_surface_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(xdg_surface_id, req::DESTROY)
        }

        pub fn get_toplevel(xdg_surface_id: u32, toplevel_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(toplevel_id);
            b.finish(xdg_surface_id, req::GET_TOPLEVEL)
        }

        pub fn ack_configure(xdg_surface_id: u32, serial: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(serial);
            b.finish(xdg_surface_id, req::ACK_CONFIGURE)
        }
    }

    pub mod xdg_toplevel {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const SET_TITLE: u16 = 2;
            pub const SET_FULLSCREEN: u16 = 11;
            pub const UNSET_FULLSCREEN: u16 = 12;
        }
        pub mod evt {
            pub const CONFIGURE: u16 = 0;
        }

        pub fn destroy(toplevel_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(toplevel_id, req::DESTROY)
        }

        pub fn set_title(toplevel_id: u32, title: &str) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.str(title);
            b.finish(toplevel_id, req::SET_TITLE)
        }

        pub fn set_fullscreen(toplevel_id: u32, output_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(output_id);
            b.finish(toplevel_id, req::SET_FULLSCREEN)
        }

        pub fn unset_fullscreen(toplevel_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(toplevel_id, req::UNSET_FULLSCREEN)
        }
    }

    pub mod wp_presentation {
        use super::*;

        pub const INTERFACE: &str = "wp_presentation";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const FEEDBACK: u16 = 1;
        }

        pub fn feedback(presentation_id: u32, surface_id: u32, feedback_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(surface_id).u32(feedback_id);
            b.finish(presentation_id, req::FEEDBACK)
        }
    }

    pub mod wp_presentation_feedback {
        pub mod evt {
            pub const SYNC_OUTPUT: u16 = 0;
            pub const PRESENTED: u16 = 1;
            pub const DISCARDED: u16 = 2;
        }
    }

    pub mod wp_viewporter {
        use super::*;

        pub const INTERFACE: &str = "wp_viewporter";
        pub mod req {
            #[allow(dead_code)]
            pub const DESTROY: u16 = 0;
            pub const GET_VIEWPORT: u16 = 1;
        }

        pub fn get_viewport(
            viewporter_id: u32,
            viewport_id: u32,
            surface_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(viewport_id).u32(surface_id);
            b.finish(viewporter_id, req::GET_VIEWPORT)
        }
    }

    pub mod wp_viewport {
        use super::*;

        pub mod req {
            pub const DESTROY: u16 = 0;
            pub const SET_SOURCE: u16 = 1;
            pub const SET_DESTINATION: u16 = 2;
        }

        pub fn destroy(viewport_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(viewport_id, req::DESTROY)
        }

        pub fn set_source_raw(
            viewport_id: u32,
            x_24_8: i32,
            y_24_8: i32,
            w_24_8: i32,
            h_24_8: i32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.fixed(x_24_8).fixed(y_24_8).fixed(w_24_8).fixed(h_24_8);
            b.finish(viewport_id, req::SET_SOURCE)
        }

        pub fn set_source_f64(viewport_id: u32, x: f64, y: f64, w: f64, h: f64) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.fixed_f64(x).fixed_f64(y).fixed_f64(w).fixed_f64(h);
            b.finish(viewport_id, req::SET_SOURCE)
        }

        pub fn set_destination(viewport_id: u32, w: i32, h: i32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.i32(w).i32(h);
            b.finish(viewport_id, req::SET_DESTINATION)
        }
    }

    pub mod zwlr_screencopy_manager_v1 {
        use super::*;

        pub const INTERFACE: &str = "zwlr_screencopy_manager_v1";
        pub mod req {
            pub const CAPTURE_OUTPUT: u16 = 0;
            #[allow(dead_code)]
            pub const DESTROY: u16 = 2;
        }

        pub fn capture_output(
            manager_id: u32,
            frame_id: u32,
            overlay_cursor: i32,
            output_id: u32,
        ) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(frame_id).i32(overlay_cursor).u32(output_id);
            b.finish(manager_id, req::CAPTURE_OUTPUT)
        }
    }

    pub mod zwlr_screencopy_frame_v1 {
        use super::*;

        pub mod req {
            pub const COPY: u16 = 0;
            pub const DESTROY: u16 = 1;
        }
        pub mod evt {
            pub const BUFFER: u16 = 0;
            pub const FLAGS: u16 = 1;
            pub const READY: u16 = 2;
            pub const FAILED: u16 = 3;
            pub const DAMAGE: u16 = 4;
            pub const LINUX_DMABUF: u16 = 5;
            pub const BUFFER_DONE: u16 = 6;
        }

        pub const FLAG_Y_INVERT: u32 = 1;

        pub fn copy(frame_id: u32, buffer_id: u32) -> EncodedMessage {
            let mut b = MsgBuilder::new();
            b.u32(buffer_id);
            b.finish(frame_id, req::COPY)
        }

        pub fn destroy(frame_id: u32) -> EncodedMessage {
            MsgBuilder::new().finish(frame_id, req::DESTROY)
        }
    }
}

const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(3);

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentResult {
    Presented { tv_ns: u64, refresh_ns: u32, seq: u64, flags: u32 },
    Discarded,
}

#[allow(dead_code)]
pub struct TestWindow {
    pub surface_id: u32,
    pub xdg_surface_id: u32,
    pub toplevel_id: u32,
    pub viewport_id: Option<u32>,
    pub buffers: [ShmPoolBuffer; 2],
    pub configured_size: Option<(u32, u32)>,
}

#[derive(Debug)]
struct OutputState {
    id: u32,
    name: Option<String>,
}

#[derive(Debug, Default)]
struct XdgSurfaceState {
    pending_size: Option<(i32, i32)>,
    configured_serial: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct ScreencopyBufferCandidate {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Debug, Default)]
struct ScreencopyFrameState {
    candidates: Vec<ScreencopyBufferCandidate>,
    buffer_done: bool,
    y_invert: bool,
    ready: bool,
    failed: bool,
}

#[allow(dead_code)]
pub struct WaylandTestClient {
    socket: WaylandSocket,
    registry_id: u32,
    compositor_id: u32,
    shm_id: u32,
    xdg_wm_base_id: u32,
    presentation_id: u32,
    viewporter_id: u32,
    screencopy_manager_id: u32,
    screencopy_version: u32,
    outputs: Vec<OutputState>,
    callbacks: HashMap<u32, Option<u32>>,
    xdg_surfaces: HashMap<u32, XdgSurfaceState>,
    toplevel_to_xdg: HashMap<u32, u32>,
    feedbacks: HashMap<u32, Option<PresentResult>>,
    screencopy_frames: HashMap<u32, ScreencopyFrameState>,
}

#[allow(dead_code)]
impl WaylandTestClient {
    pub fn connect() -> anyhow::Result<Self> {
        let socket = WaylandSocket::connect()?;
        Self::connect_with_socket(socket)
    }

    fn connect_with_socket(mut socket: WaylandSocket) -> anyhow::Result<Self> {
        let registry_id = socket.alloc_id();
        let sync1_id = socket.alloc_id();
        socket.send(proto::wl_display::get_registry(registry_id));
        socket.send(proto::wl_display::sync(sync1_id));
        socket.flush()?;

        let mut compositor_id = None;
        let mut shm_id = None;
        let mut xdg_wm_base_id = None;
        let mut presentation_id = None;
        let mut viewporter_id = None;
        let mut screencopy_manager_id = None;
        let mut screencopy_version = 0u32;
        let mut outputs = Vec::new();

        let deadline = Instant::now() + DEFAULT_SYNC_TIMEOUT;
        let mut sync1_done = false;
        while !sync1_done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for initial Wayland registry roundtrip");
            }
            for msg in socket.recv_msg_timeout(remaining)? {
                if msg.object_id == WL_DISPLAY_ID {
                    match msg.opcode {
                        proto::wl_display::evt::ERROR => {
                            let mut r = MsgReader::new(&msg.payload);
                            let obj = r.u32()?;
                            let code = r.u32()?;
                            let message = r.str()?;
                            bail!(
                                "Wayland protocol error during registry sync on object {obj} (code {code}): {message}"
                            );
                        }
                        proto::wl_display::evt::DELETE_ID => {
                            let mut r = MsgReader::new(&msg.payload);
                            socket.recycle_id(r.u32()?);
                        }
                        _ => {}
                    }
                } else if msg.object_id == registry_id
                    && msg.opcode == proto::wl_registry::evt::GLOBAL
                {
                    let mut r = MsgReader::new(&msg.payload);
                    let name = r.u32()?;
                    let iface = r.str()?;
                    let version = r.u32()?;
                    match iface {
                        proto::wl_compositor::INTERFACE if compositor_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(4),
                                id,
                            ));
                            compositor_id = Some(id);
                        }
                        proto::wl_shm::INTERFACE if shm_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            shm_id = Some(id);
                        }
                        proto::xdg_wm_base::INTERFACE if xdg_wm_base_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            xdg_wm_base_id = Some(id);
                        }
                        proto::wp_presentation::INTERFACE if presentation_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            presentation_id = Some(id);
                        }
                        proto::wp_viewporter::INTERFACE if viewporter_id.is_none() => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(1),
                                id,
                            ));
                            viewporter_id = Some(id);
                        }
                        proto::zwlr_screencopy_manager_v1::INTERFACE
                            if screencopy_manager_id.is_none() =>
                        {
                            let id = socket.alloc_id();
                            let bound_ver = version.min(3);
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                bound_ver,
                                id,
                            ));
                            screencopy_manager_id = Some(id);
                            screencopy_version = bound_ver;
                        }
                        proto::wl_output::INTERFACE => {
                            let id = socket.alloc_id();
                            socket.send(proto::wl_registry::bind(
                                registry_id,
                                name,
                                iface,
                                version.min(4),
                                id,
                            ));
                            outputs.push(OutputState { id, name: None });
                        }
                        _ => {}
                    }
                } else if msg.object_id == sync1_id && msg.opcode == proto::wl_callback::evt::DONE {
                    sync1_done = true;
                }
            }
        }

        let compositor_id =
            compositor_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wl_compositor"))?;
        let shm_id = shm_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wl_shm"))?;
        let xdg_wm_base_id =
            xdg_wm_base_id.ok_or_else(|| anyhow::anyhow!("compositor lacks xdg_wm_base"))?;
        let presentation_id =
            presentation_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wp_presentation"))?;
        let viewporter_id =
            viewporter_id.ok_or_else(|| anyhow::anyhow!("compositor lacks wp_viewporter"))?;
        let screencopy_manager_id = screencopy_manager_id
            .ok_or_else(|| anyhow::anyhow!("compositor lacks zwlr_screencopy_manager_v1"))?;

        let mut client = Self {
            socket,
            registry_id,
            compositor_id,
            shm_id,
            xdg_wm_base_id,
            presentation_id,
            viewporter_id,
            screencopy_manager_id,
            screencopy_version,
            outputs,
            callbacks: HashMap::new(),
            xdg_surfaces: HashMap::new(),
            toplevel_to_xdg: HashMap::new(),
            feedbacks: HashMap::new(),
            screencopy_frames: HashMap::new(),
        };

        // Second roundtrip so bound wl_output globals deliver their `name` events.
        client.roundtrip(DEFAULT_SYNC_TIMEOUT)?;
        Ok(client)
    }

    pub fn roundtrip(&mut self, timeout: Duration) -> anyhow::Result<()> {
        let cb_id = self.socket.alloc_id();
        self.callbacks.insert(cb_id, None);
        self.socket.send(proto::wl_display::sync(cb_id));
        self.socket.flush()?;

        self.pump_until(timeout, |c| matches!(c.callbacks.get(&cb_id), Some(Some(_))))
            .context("Wayland roundtrip timed out")?;
        self.callbacks.remove(&cb_id);
        Ok(())
    }

    pub fn create_window(
        &mut self,
        width: u32,
        height: u32,
        title: &str,
    ) -> anyhow::Result<TestWindow> {
        let surface_id = self.socket.alloc_id();
        let xdg_surface_id = self.socket.alloc_id();
        let toplevel_id = self.socket.alloc_id();

        self.xdg_surfaces
            .insert(xdg_surface_id, XdgSurfaceState::default());
        self.toplevel_to_xdg.insert(toplevel_id, xdg_surface_id);

        self.socket
            .send(proto::wl_compositor::create_surface(self.compositor_id, surface_id));
        self.socket.send(proto::xdg_wm_base::get_xdg_surface(
            self.xdg_wm_base_id,
            xdg_surface_id,
            surface_id,
        ));
        self.socket
            .send(proto::xdg_surface::get_toplevel(xdg_surface_id, toplevel_id));
        self.socket
            .send(proto::xdg_toplevel::set_title(toplevel_id, title));
        self.socket.send(proto::wl_surface::commit(surface_id));
        self.socket.flush()?;

        self.pump_until(DEFAULT_SYNC_TIMEOUT, |c| {
            c.xdg_surfaces
                .get(&xdg_surface_id)
                .is_some_and(|s| s.configured_serial.is_some())
        })
        .context("timed out waiting for initial xdg_surface.configure")?;

        let configured_size = self
            .xdg_surfaces
            .get(&xdg_surface_id)
            .and_then(|s| s.pending_size)
            .and_then(|(w, h)| if w > 0 && h > 0 { Some((w as u32, h as u32)) } else { None });

        let (alloc_w, alloc_h) = configured_size.unwrap_or((width, height));
        let buf0 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, alloc_w, alloc_h)?;
        let buf1 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, alloc_w, alloc_h)?;

        Ok(TestWindow {
            surface_id,
            xdg_surface_id,
            toplevel_id,
            viewport_id: None,
            buffers: [buf0, buf1],
            configured_size,
        })
    }

    pub fn resize_window_buffers(
        &mut self,
        win: &mut TestWindow,
        width: u32,
        height: u32,
    ) -> anyhow::Result<()> {
        let new_b0 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, width, height)?;
        let new_b1 = ShmPoolBuffer::create_argb8888(&mut self.socket, self.shm_id, width, height)?;

        let old_b0 = std::mem::replace(&mut win.buffers[0], new_b0);
        let old_b1 = std::mem::replace(&mut win.buffers[1], new_b1);
        old_b0.destroy(&mut self.socket);
        old_b1.destroy(&mut self.socket);
        self.socket.flush()?;
        Ok(())
    }

    pub fn commit_and_wait_presented(
        &mut self,
        win: &TestWindow,
        buf_idx: usize,
        damage: &[RectU],
        timeout: Duration,
    ) -> anyhow::Result<PresentResult> {
        let buf = win
            .buffers
            .get(buf_idx)
            .ok_or_else(|| anyhow::anyhow!("invalid buffer index {buf_idx}"))?;

        let feedback_id = self.socket.alloc_id();
        self.feedbacks.insert(feedback_id, None);

        self.socket
            .send(proto::wl_surface::attach(win.surface_id, buf.buffer_id, 0, 0));
        for r in damage {
            self.socket.send(proto::wl_surface::damage_buffer(
                win.surface_id,
                r.x as i32,
                r.y as i32,
                r.width as i32,
                r.height as i32,
            ));
        }
        self.socket.send(proto::wp_presentation::feedback(
            self.presentation_id,
            win.surface_id,
            feedback_id,
        ));
        self.socket.send(proto::wl_surface::commit(win.surface_id));
        self.socket.flush()?;

        let wait_res =
            self.pump_until(timeout, |c| matches!(c.feedbacks.get(&feedback_id), Some(Some(_))));
        let result = self.feedbacks.remove(&feedback_id).flatten();
        wait_res.context("timed out waiting for wp_presentation feedback")?;
        result.ok_or_else(|| anyhow::anyhow!("missing wp_presentation result"))
    }

    pub fn commit_without_wait(
        &mut self,
        win: &TestWindow,
        buf_idx: usize,
        damage: &[RectU],
    ) -> anyhow::Result<()> {
        let buf = win
            .buffers
            .get(buf_idx)
            .ok_or_else(|| anyhow::anyhow!("invalid buffer index {buf_idx}"))?;

        self.socket
            .send(proto::wl_surface::attach(win.surface_id, buf.buffer_id, 0, 0));
        for r in damage {
            self.socket.send(proto::wl_surface::damage_buffer(
                win.surface_id,
                r.x as i32,
                r.y as i32,
                r.width as i32,
                r.height as i32,
            ));
        }
        self.socket.send(proto::wl_surface::commit(win.surface_id));
        self.socket.flush()?;
        self.drain_nonblocking()?;
        Ok(())
    }

    pub fn set_fullscreen_and_reallocate(
        &mut self,
        win: &mut TestWindow,
        fullscreen: bool,
        timeout: Duration,
    ) -> anyhow::Result<(u32, u32)> {
        self.drain_nonblocking()?;
        if let Some(state) = self.xdg_surfaces.get_mut(&win.xdg_surface_id) {
            state.configured_serial = None;
            state.pending_size = None;
        }

        if fullscreen {
            self.socket
                .send(proto::xdg_toplevel::set_fullscreen(win.toplevel_id, 0));
        } else {
            self.socket
                .send(proto::xdg_toplevel::unset_fullscreen(win.toplevel_id));
        }
        self.socket.flush()?;

        self.pump_until(timeout, |c| {
            c.xdg_surfaces
                .get(&win.xdg_surface_id)
                .is_some_and(|s| s.configured_serial.is_some())
        })
        .context("timed out waiting for xdg_surface.configure after fullscreen change")?;

        let new_size = self
            .xdg_surfaces
            .get(&win.xdg_surface_id)
            .and_then(|s| s.pending_size)
            .and_then(|(w, h)| if w > 0 && h > 0 { Some((w as u32, h as u32)) } else { None });

        if let Some((nw, nh)) = new_size {
            win.configured_size = Some((nw, nh));
            if win.buffers[0].width != nw || win.buffers[0].height != nh {
                self.resize_window_buffers(win, nw, nh)?;
            }
            Ok((nw, nh))
        } else {
            Ok((win.buffers[0].width, win.buffers[0].height))
        }
    }

    pub fn set_buffer_transform(&mut self, win: &TestWindow, transform: i32) -> anyhow::Result<()> {
        self.socket
            .send(proto::wl_surface::set_buffer_transform(win.surface_id, transform));
        self.socket.flush()?;
        Ok(())
    }

    pub fn set_viewport(
        &mut self,
        win: &mut TestWindow,
        src: Option<(f64, f64, f64, f64)>,
        dst: Option<(i32, i32)>,
    ) -> anyhow::Result<()> {
        let viewport_id = match win.viewport_id {
            Some(id) => id,
            None => {
                let id = self.socket.alloc_id();
                self.socket.send(proto::wp_viewporter::get_viewport(
                    self.viewporter_id,
                    id,
                    win.surface_id,
                ));
                win.viewport_id = Some(id);
                id
            }
        };

        match src {
            Some((x, y, w, h)) => {
                self.socket
                    .send(proto::wp_viewport::set_source_f64(viewport_id, x, y, w, h));
            }
            None => {
                self.socket.send(proto::wp_viewport::set_source_raw(
                    viewport_id,
                    -256,
                    -256,
                    -256,
                    -256,
                ));
            }
        }

        match dst {
            Some((w, h)) => {
                self.socket
                    .send(proto::wp_viewport::set_destination(viewport_id, w, h));
            }
            None => {
                self.socket
                    .send(proto::wp_viewport::set_destination(viewport_id, -1, -1));
            }
        }

        self.socket.flush()?;
        Ok(())
    }

    pub fn destroy_window(&mut self, win: TestWindow) -> anyhow::Result<()> {
        let TestWindow {
            surface_id,
            xdg_surface_id,
            toplevel_id,
            viewport_id,
            buffers: [b0, b1],
            ..
        } = win;

        if let Some(vp_id) = viewport_id {
            self.socket.send(proto::wp_viewport::destroy(vp_id));
        }
        self.socket.send(proto::xdg_toplevel::destroy(toplevel_id));
        self.socket
            .send(proto::xdg_surface::destroy(xdg_surface_id));
        self.socket.send(proto::wl_surface::destroy(surface_id));
        b0.destroy(&mut self.socket);
        b1.destroy(&mut self.socket);

        self.toplevel_to_xdg.remove(&toplevel_id);
        self.xdg_surfaces.remove(&xdg_surface_id);
        self.socket.flush()?;
        Ok(())
    }

    pub fn capture_output(
        &mut self,
        output_name: &str,
        timeout: Duration,
    ) -> anyhow::Result<CapturedFrame> {
        let output_id = self
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(output_name))
            .map(|o| o.id)
            .ok_or_else(|| {
                let known: Vec<&str> = self
                    .outputs
                    .iter()
                    .filter_map(|o| o.name.as_deref())
                    .collect();
                anyhow::anyhow!("Wayland wl_output `{output_name}` not found (known: {known:?})")
            })?;

        let frame_id = self.socket.alloc_id();
        self.screencopy_frames
            .insert(frame_id, ScreencopyFrameState::default());
        self.socket
            .send(proto::zwlr_screencopy_manager_v1::capture_output(
                self.screencopy_manager_id,
                frame_id,
                0, // overlay_cursor = 0
                output_id,
            ));
        self.socket.flush()?;

        let deadline = Instant::now() + timeout;
        let screencopy_v3 = self.screencopy_version >= 3;

        let wait_buf = self.pump_until(deadline.saturating_duration_since(Instant::now()), |c| {
            c.screencopy_frames.get(&frame_id).is_some_and(|f| {
                f.failed || if screencopy_v3 { f.buffer_done } else { !f.candidates.is_empty() }
            })
        });
        if let Err(err) = wait_buf {
            self.screencopy_frames.remove(&frame_id);
            self.socket
                .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));
            let _ = self.socket.flush();
            return Err(err).context("timed out waiting for screencopy buffer negotiation");
        }

        let candidate = {
            let state = self.screencopy_frames.get(&frame_id).unwrap();
            if state.failed {
                self.screencopy_frames.remove(&frame_id);
                self.socket
                    .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));
                let _ = self.socket.flush();
                bail!("screencopy frame failed before copy");
            }
            state
                .candidates
                .iter()
                .copied()
                .find(|c| is_supported_capture_shm_format(c.format))
        };

        let Some(info) = candidate else {
            self.screencopy_frames.remove(&frame_id);
            self.socket
                .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));
            let _ = self.socket.flush();
            bail!("compositor offered no supported SHM format for screencopy");
        };

        let shm_buf = ShmPoolBuffer::create(
            &mut self.socket,
            self.shm_id,
            info.width,
            info.height,
            info.stride,
            info.format,
        )?;
        self.socket
            .send(proto::zwlr_screencopy_frame_v1::copy(frame_id, shm_buf.buffer_id));
        self.socket.flush()?;

        let wait_copy = self.pump_until(deadline.saturating_duration_since(Instant::now()), |c| {
            c.screencopy_frames
                .get(&frame_id)
                .is_some_and(|f| f.ready || f.failed)
        });

        let frame_state = self.screencopy_frames.remove(&frame_id).unwrap_or_default();
        self.socket
            .send(proto::zwlr_screencopy_frame_v1::destroy(frame_id));

        if let Err(err) = wait_copy {
            shm_buf.destroy(&mut self.socket);
            let _ = self.socket.flush();
            return Err(err).context("timed out waiting for screencopy ready");
        }
        if frame_state.failed {
            shm_buf.destroy(&mut self.socket);
            let _ = self.socket.flush();
            bail!("screencopy copy failed");
        }

        let captured = shm_to_rgba(
            shm_buf.as_bytes(),
            info.format,
            info.width,
            info.height,
            info.stride,
            frame_state.y_invert,
        );
        shm_buf.destroy(&mut self.socket);
        self.socket.flush()?;
        captured
    }

    fn drain_nonblocking(&mut self) -> anyhow::Result<()> {
        for msg in self.socket.read_messages()? {
            self.dispatch_message(msg)?;
        }
        Ok(())
    }

    fn pump_until<F>(&mut self, timeout: Duration, mut done: F) -> anyhow::Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        if done(self) {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for Wayland condition");
            }
            for msg in self.socket.recv_msg_timeout(remaining)? {
                self.dispatch_message(msg)?;
            }
            if done(self) {
                return Ok(());
            }
        }
    }

    fn dispatch_message(&mut self, msg: RawMessage) -> anyhow::Result<()> {
        if msg.object_id == WL_DISPLAY_ID {
            match msg.opcode {
                proto::wl_display::evt::ERROR => {
                    let mut r = MsgReader::new(&msg.payload);
                    let obj = r.u32()?;
                    let code = r.u32()?;
                    let message = r.str()?;
                    return Err(super::wire::WireError::ProtocolError {
                        object_id: obj,
                        code,
                        message: message.to_string(),
                    }
                    .into());
                }
                proto::wl_display::evt::DELETE_ID => {
                    let mut r = MsgReader::new(&msg.payload);
                    self.socket.recycle_id(r.u32()?);
                }
                _ => {}
            }
            return Ok(());
        }

        if msg.object_id == self.xdg_wm_base_id && msg.opcode == proto::xdg_wm_base::evt::PING {
            let mut r = MsgReader::new(&msg.payload);
            let serial = r.u32()?;
            self.socket
                .send(proto::xdg_wm_base::pong(self.xdg_wm_base_id, serial));
            self.socket.flush()?;
            return Ok(());
        }

        if let Some(cb) = self.callbacks.get_mut(&msg.object_id) {
            if msg.opcode == proto::wl_callback::evt::DONE {
                let mut r = MsgReader::new(&msg.payload);
                *cb = Some(r.u32()?);
            }
            return Ok(());
        }

        if let Some(output) = self.outputs.iter_mut().find(|o| o.id == msg.object_id) {
            match msg.opcode {
                proto::wl_output::evt::NAME => {
                    let mut r = MsgReader::new(&msg.payload);
                    output.name = Some(r.str()?.to_string());
                }
                proto::wl_output::evt::GEOMETRY
                | proto::wl_output::evt::MODE
                | proto::wl_output::evt::DONE
                | proto::wl_output::evt::SCALE
                | proto::wl_output::evt::DESCRIPTION => {}
                _ => {}
            }
            return Ok(());
        }

        if let Some(&xdg_surface_id) = self.toplevel_to_xdg.get(&msg.object_id) {
            if msg.opcode == proto::xdg_toplevel::evt::CONFIGURE {
                let mut r = MsgReader::new(&msg.payload);
                let width = r.i32()?;
                let height = r.i32()?;
                let _states = r.array()?;
                if let Some(state) = self.xdg_surfaces.get_mut(&xdg_surface_id) {
                    state.pending_size = Some((width, height));
                }
            }
            return Ok(());
        }

        if let Some(state) = self.xdg_surfaces.get_mut(&msg.object_id) {
            if msg.opcode == proto::xdg_surface::evt::CONFIGURE {
                let mut r = MsgReader::new(&msg.payload);
                let serial = r.u32()?;
                state.configured_serial = Some(serial);
                self.socket
                    .send(proto::xdg_surface::ack_configure(msg.object_id, serial));
                self.socket.flush()?;
            }
            return Ok(());
        }

        if let Some(fb) = self.feedbacks.get_mut(&msg.object_id) {
            match msg.opcode {
                proto::wp_presentation_feedback::evt::SYNC_OUTPUT => {}
                proto::wp_presentation_feedback::evt::PRESENTED => {
                    let mut r = MsgReader::new(&msg.payload);
                    let tv_sec_hi = r.u32()?;
                    let tv_sec_lo = r.u32()?;
                    let tv_nsec = r.u32()?;
                    let refresh_ns = r.u32()?;
                    let seq_hi = r.u32()?;
                    let seq_lo = r.u32()?;
                    let flags = r.u32()?;
                    let tv_sec = ((tv_sec_hi as u64) << 32) | (tv_sec_lo as u64);
                    let tv_ns = tv_sec
                        .saturating_mul(1_000_000_000)
                        .saturating_add(tv_nsec as u64);
                    let seq = ((seq_hi as u64) << 32) | (seq_lo as u64);
                    *fb = Some(PresentResult::Presented { tv_ns, refresh_ns, seq, flags });
                }
                proto::wp_presentation_feedback::evt::DISCARDED => {
                    *fb = Some(PresentResult::Discarded);
                }
                _ => {}
            }
            return Ok(());
        }

        if let Some(frame) = self.screencopy_frames.get_mut(&msg.object_id) {
            match msg.opcode {
                proto::zwlr_screencopy_frame_v1::evt::BUFFER => {
                    let mut r = MsgReader::new(&msg.payload);
                    let format = r.u32()?;
                    let width = r.u32()?;
                    let height = r.u32()?;
                    let stride = r.u32()?;
                    frame.candidates.push(ScreencopyBufferCandidate {
                        format,
                        width,
                        height,
                        stride,
                    });
                }
                proto::zwlr_screencopy_frame_v1::evt::FLAGS => {
                    let mut r = MsgReader::new(&msg.payload);
                    let flags = r.u32()?;
                    frame.y_invert = (flags & proto::zwlr_screencopy_frame_v1::FLAG_Y_INVERT) != 0;
                }
                proto::zwlr_screencopy_frame_v1::evt::READY => {
                    frame.ready = true;
                }
                proto::zwlr_screencopy_frame_v1::evt::FAILED => {
                    frame.failed = true;
                }
                proto::zwlr_screencopy_frame_v1::evt::DAMAGE
                | proto::zwlr_screencopy_frame_v1::evt::LINUX_DMABUF => {}
                proto::zwlr_screencopy_frame_v1::evt::BUFFER_DONE => {
                    frame.buffer_done = true;
                }
                _ => {}
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::wayland::shm::SHM_FORMAT_XRGB8888,
        std::{io::Write, os::unix::net::UnixStream, thread},
    };

    #[test]
    fn client_handles_registry_window_presentation_viewport_fullscreen_and_screencopy() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();

        let server_handle = thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_sock);

            // 1. Expect get_registry(2) and sync(3)
            let msgs = server.recv_msg_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(msgs[0].object_id, WL_DISPLAY_ID);
            assert_eq!(msgs[0].opcode, proto::wl_display::req::GET_REGISTRY);
            let registry_id = MsgReader::new(&msgs[0].payload).u32().unwrap();
            assert_eq!(msgs[1].object_id, WL_DISPLAY_ID);
            assert_eq!(msgs[1].opcode, proto::wl_display::req::SYNC);
            let sync1_id = MsgReader::new(&msgs[1].payload).u32().unwrap();

            for (name, iface, ver) in [
                (1u32, proto::wl_compositor::INTERFACE, 4u32),
                (2, proto::wl_shm::INTERFACE, 1),
                (3, proto::xdg_wm_base::INTERFACE, 1),
                (4, proto::wp_presentation::INTERFACE, 1),
                (5, proto::wp_viewporter::INTERFACE, 1),
                (6, proto::zwlr_screencopy_manager_v1::INTERFACE, 3),
                (7, proto::wl_output::INTERFACE, 4),
            ] {
                let mut b = MsgBuilder::new();
                b.u32(name).str(iface).u32(ver);
                server.send(b.finish(registry_id, proto::wl_registry::evt::GLOBAL));
            }
            let mut done1 = MsgBuilder::new();
            done1.u32(0);
            server.send(done1.finish(sync1_id, proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            // 2. Expect 7 binds + sync2
            let mut bound = HashMap::new();
            let mut sync2_id = None;
            while sync2_id.is_none() {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == registry_id && m.opcode == proto::wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap().to_string();
                        let _ver = r.u32().unwrap();
                        let id = r.u32().unwrap();
                        bound.insert(iface, id);
                    } else if m.object_id == WL_DISPLAY_ID
                        && m.opcode == proto::wl_display::req::SYNC
                    {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let output_id = bound[proto::wl_output::INTERFACE];
            let mut name_evt = MsgBuilder::new();
            name_evt.str("DP-1");
            server.send(name_evt.finish(output_id, proto::wl_output::evt::NAME));
            server.send(MsgBuilder::new().finish(output_id, proto::wl_output::evt::DONE));
            let mut done2 = MsgBuilder::new();
            done2.u32(0);
            server.send(done2.finish(sync2_id.unwrap(), proto::wl_callback::evt::DONE));
            server.flush().unwrap();

            // 3. Expect create_window requests: create_surface, get_xdg_surface, get_toplevel, set_title, commit
            let mut surface_id = 0;
            let mut xdg_surface_id = 0;
            let mut toplevel_id = 0;
            let mut got_commit = false;
            while !got_commit {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == bound[proto::wl_compositor::INTERFACE]
                        && m.opcode == proto::wl_compositor::req::CREATE_SURFACE
                    {
                        surface_id = MsgReader::new(&m.payload).u32().unwrap();
                    } else if m.object_id == bound[proto::xdg_wm_base::INTERFACE]
                        && m.opcode == proto::xdg_wm_base::req::GET_XDG_SURFACE
                    {
                        let mut r = MsgReader::new(&m.payload);
                        xdg_surface_id = r.u32().unwrap();
                        assert_eq!(r.u32().unwrap(), surface_id);
                    } else if m.object_id == xdg_surface_id
                        && m.opcode == proto::xdg_surface::req::GET_TOPLEVEL
                    {
                        toplevel_id = MsgReader::new(&m.payload).u32().unwrap();
                    } else if m.object_id == surface_id
                        && m.opcode == proto::wl_surface::req::COMMIT
                    {
                        got_commit = true;
                    }
                }
            }

            // Send xdg_toplevel.configure(0, 0, []) + xdg_surface.configure(11)
            let mut tl_cfg = MsgBuilder::new();
            tl_cfg.i32(0).i32(0).array(&[]);
            server.send(tl_cfg.finish(toplevel_id, proto::xdg_toplevel::evt::CONFIGURE));
            let mut xs_cfg = MsgBuilder::new();
            xs_cfg.u32(11);
            server.send(xs_cfg.finish(xdg_surface_id, proto::xdg_surface::evt::CONFIGURE));
            server.flush().unwrap();

            // 4. Expect ack_configure(11), 2 shm pools, transform, viewport, attach, damage, feedback, commit
            let mut feedback_id = 0;
            let mut viewport_id = 0;
            let mut got_ack = false;
            let mut got_transform = false;
            let mut got_src = false;
            let mut got_dst = false;
            let mut got_frame_commit = false;
            while !got_frame_commit {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == xdg_surface_id
                        && m.opcode == proto::xdg_surface::req::ACK_CONFIGURE
                    {
                        assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), 11);
                        got_ack = true;
                    } else if m.object_id == bound[proto::wl_shm::INTERFACE] {
                        let mut r = MsgReader::new(&m.payload);
                        let _pool_id = r.u32().unwrap();
                        let _fd = r.fd(server.inbound_fds_mut()).unwrap();
                    } else if m.object_id == bound[proto::wp_viewporter::INTERFACE]
                        && m.opcode == proto::wp_viewporter::req::GET_VIEWPORT
                    {
                        let mut r = MsgReader::new(&m.payload);
                        viewport_id = r.u32().unwrap();
                        assert_eq!(r.u32().unwrap(), surface_id);
                    } else if m.object_id == surface_id
                        && m.opcode == proto::wl_surface::req::SET_BUFFER_TRANSFORM
                    {
                        assert_eq!(MsgReader::new(&m.payload).i32().unwrap(), 1);
                        got_transform = true;
                    } else if m.object_id == viewport_id
                        && m.opcode == proto::wp_viewport::req::SET_SOURCE
                    {
                        let mut r = MsgReader::new(&m.payload);
                        assert!((r.fixed_f64().unwrap() - 10.0).abs() < 0.01);
                        got_src = true;
                    } else if m.object_id == viewport_id
                        && m.opcode == proto::wp_viewport::req::SET_DESTINATION
                    {
                        let mut r = MsgReader::new(&m.payload);
                        assert_eq!(r.i32().unwrap(), 80);
                        assert_eq!(r.i32().unwrap(), 80);
                        got_dst = true;
                    } else if m.object_id == bound[proto::wp_presentation::INTERFACE]
                        && m.opcode == proto::wp_presentation::req::FEEDBACK
                    {
                        let mut r = MsgReader::new(&m.payload);
                        assert_eq!(r.u32().unwrap(), surface_id);
                        feedback_id = r.u32().unwrap();
                    } else if m.object_id == surface_id
                        && m.opcode == proto::wl_surface::req::COMMIT
                    {
                        got_frame_commit = true;
                    }
                }
            }
            assert!(got_ack && got_transform && got_src && got_dst);

            // Send xdg_wm_base.ping(99), then wp_presentation_feedback.presented
            let mut ping = MsgBuilder::new();
            ping.u32(99);
            server.send(
                ping.finish(bound[proto::xdg_wm_base::INTERFACE], proto::xdg_wm_base::evt::PING),
            );
            let mut presented = MsgBuilder::new();
            presented
                .u32(0)
                .u32(10)
                .u32(500)
                .u32(16_666_666)
                .u32(0)
                .u32(42)
                .u32(0x1);
            server.send(
                presented.finish(feedback_id, proto::wp_presentation_feedback::evt::PRESENTED),
            );
            server.flush().unwrap();

            // 5. Expect pong(99) and capture_output
            let mut got_pong = false;
            let mut frame_id = 0;
            while frame_id == 0 || !got_pong {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == bound[proto::xdg_wm_base::INTERFACE]
                        && m.opcode == proto::xdg_wm_base::req::PONG
                    {
                        assert_eq!(MsgReader::new(&m.payload).u32().unwrap(), 99);
                        got_pong = true;
                    } else if m.object_id == bound[proto::zwlr_screencopy_manager_v1::INTERFACE]
                        && m.opcode == proto::zwlr_screencopy_manager_v1::req::CAPTURE_OUTPUT
                    {
                        let mut r = MsgReader::new(&m.payload);
                        frame_id = r.u32().unwrap();
                        assert_eq!(r.i32().unwrap(), 0);
                        assert_eq!(r.u32().unwrap(), output_id);
                    }
                }
            }

            let mut buf_evt = MsgBuilder::new();
            buf_evt.u32(SHM_FORMAT_XRGB8888).u32(2).u32(1).u32(8);
            server.send(buf_evt.finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::BUFFER));
            server.send(
                MsgBuilder::new()
                    .finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::BUFFER_DONE),
            );
            server.flush().unwrap();

            // 6. Expect pool fd + copy(buf_id)
            let mut pool_fd = None;
            let mut got_copy = false;
            while !got_copy {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if m.object_id == bound[proto::wl_shm::INTERFACE] && m.opcode == 0 {
                        let mut r = MsgReader::new(&m.payload);
                        let _pool_id = r.u32().unwrap();
                        pool_fd = Some(r.fd(server.inbound_fds_mut()).unwrap());
                    } else if m.object_id == frame_id
                        && m.opcode == proto::zwlr_screencopy_frame_v1::req::COPY
                    {
                        got_copy = true;
                    }
                }
            }
            // Write two XRGB8888 pixels: (R=1,G=2,B=3), (R=4,G=5,B=6)
            let mut file = std::fs::File::from(pool_fd.unwrap());
            file.write_all(&[3, 2, 1, 0, 6, 5, 4, 0]).unwrap();
            file.flush().unwrap();

            let mut flags_evt = MsgBuilder::new();
            flags_evt.u32(0);
            server.send(flags_evt.finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::FLAGS));
            let mut ready_evt = MsgBuilder::new();
            ready_evt.u32(0).u32(1).u32(2);
            server.send(ready_evt.finish(frame_id, proto::zwlr_screencopy_frame_v1::evt::READY));
            server.flush().unwrap();

            // 7. Expect screencopy frame destroy + window destroy sequence
            let mut destroyed = Vec::new();
            while destroyed.len() < 4 {
                for m in server.recv_msg_timeout(Duration::from_secs(2)).unwrap() {
                    if (m.object_id == viewport_id && m.opcode == proto::wp_viewport::req::DESTROY)
                        || (m.object_id == toplevel_id
                            && m.opcode == proto::xdg_toplevel::req::DESTROY)
                        || (m.object_id == xdg_surface_id
                            && m.opcode == proto::xdg_surface::req::DESTROY)
                        || (m.object_id == surface_id
                            && m.opcode == proto::wl_surface::req::DESTROY)
                    {
                        destroyed.push(m.object_id);
                    }
                }
            }
            assert_eq!(destroyed, vec![viewport_id, toplevel_id, xdg_surface_id, surface_id]);
        });

        let mut client =
            WaylandTestClient::connect_with_socket(WaylandSocket::from_stream(client_sock))
                .unwrap();
        let mut win = client.create_window(200, 100, "test-win").unwrap();
        client.set_buffer_transform(&win, 1).unwrap();
        client
            .set_viewport(&mut win, Some((10.0, 10.0, 40.0, 40.0)), Some((80, 80)))
            .unwrap();
        let pres = client
            .commit_and_wait_presented(
                &win,
                0,
                &[RectU { x: 20, y: 76, width: 6, height: 4 }],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(
            pres,
            PresentResult::Presented {
                tv_ns: 10_000_000_500,
                refresh_ns: 16_666_666,
                seq: 42,
                flags: 0x1,
            }
        );

        let frame = client
            .capture_output("DP-1", Duration::from_secs(2))
            .unwrap();
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.rgba, vec![1, 2, 3, 255, 4, 5, 6, 255]);

        client.destroy_window(win).unwrap();
        server_handle.join().unwrap();
    }
}
