use std::{
    collections::{HashMap, HashSet},
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
};

use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
};

use {
    super::{
        proto::{
            self, ext_data_control_device_v1, ext_data_control_manager_v1,
            ext_data_control_offer_v1, ext_data_control_source_v1, ext_foreign_toplevel_handle_v1,
            ext_foreign_toplevel_image_capture_source_manager_v1, ext_foreign_toplevel_list_v1,
            ext_image_capture_source_v1, ext_image_copy_capture_cursor_session_v1,
            ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
            ext_image_copy_capture_session_v1, ext_output_image_capture_source_manager_v1,
            ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
            wl_buffer, wl_callback, wl_display, wl_keyboard, wl_output, wl_pointer, wl_registry,
            wl_seat, wl_shm, wl_surface, wp_cursor_shape_manager_v1,
            wp_fractional_scale_manager_v1, wp_fractional_scale_v1, wp_viewport, wp_viewporter,
            xdg_activation_token_v1, xdg_activation_v1, xdg_surface, xdg_toplevel, xdg_wm_base,
            zwlr_layer_shell_v1, zwlr_layer_surface_v1, zwp_idle_inhibit_manager_v1,
            zwp_idle_inhibitor_v1, zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1,
            zwp_linux_dmabuf_v1, zxdg_output_manager_v1, zxdg_output_v1, Anchor, SeatCapabilities,
        },
        shm::{ShmBuffer, ShmCaptureBuffer},
        wire::{WaylandSocket, WireError, WL_DISPLAY_ID},
        xkb::ClientXkb,
    },
    crate::config::Rgba,
};

pub use super::xkb::KeyModifiers;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    pub global_name: u32,
    pub wl_output_id: u32,
    pub name: Option<String>,
    pub width: i32,
    pub height: i32,
    pub scale: i32,
    pub logical_width: Option<i32>,
    pub logical_height: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerSurfaceIds {
    pub surface_id: u32,
    pub layer_surface_id: u32,
    pub fractional_scale_id: Option<u32>,
    pub viewport_id: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockSurfaceIds {
    pub surface_id: u32,
    pub lock_surface_id: u32,
    pub viewport_id: Option<u32>,
    pub fractional_scale_id: Option<u32>,
    pub output_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XdgToplevelIds {
    pub surface_id: u32,
    pub xdg_surface_id: u32,
    pub toplevel_id: u32,
    pub fractional_scale_id: Option<u32>,
    pub viewport_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmabufTranche {
    pub target_device: libc::dev_t,
    pub flags: u32,
    pub formats: Vec<(u32, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DmabufFeedback {
    pub main_device: Option<libc::dev_t>,
    pub tranches: Vec<DmabufTranche>,
}

impl DmabufFeedback {
    /// Best render device `dev_t`:
    /// 1. `main_device` (v4/v5), else
    /// 2. first tranche with `(flags & TRANCHE_FLAG_SAMPLING) != 0` (v6), else
    /// 3. first tranche's `target_device`.
    pub fn render_device(&self) -> Option<libc::dev_t> {
        if let Some(dev) = self.main_device {
            return Some(dev);
        }
        if let Some(tranche) = self
            .tranches
            .iter()
            .find(|t| (t.flags & zwp_linux_dmabuf_feedback_v1::TRANCHE_FLAG_SAMPLING) != 0)
        {
            return Some(tranche.target_device);
        }
        self.tranches.first().map(|t| t.target_device)
    }

    /// Deduplicated modifiers advertised for `fourcc` across all tranches (preferring
    /// tranches matching `render_device()`, preserving order).
    pub fn modifiers_for(&self, fourcc: u32) -> Vec<u64> {
        let preferred = self.render_device();
        let mut modifiers = Vec::new();
        for tranche in self
            .tranches
            .iter()
            .filter(|t| preferred == Some(t.target_device))
        {
            for &(fmt, modifier) in &tranche.formats {
                if fmt == fourcc && !modifiers.contains(&modifier) {
                    modifiers.push(modifier);
                }
            }
        }
        for tranche in self
            .tranches
            .iter()
            .filter(|t| preferred != Some(t.target_device))
        {
            for &(fmt, modifier) in &tranche.formats {
                if fmt == fourcc && !modifiers.contains(&modifier) {
                    modifiers.push(modifier);
                }
            }
        }
        modifiers
    }
}

#[derive(Debug)]
pub struct DmabufPlaneDesc {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

#[derive(Default)]
struct DmabufFeedbackAccumulator {
    main_device: Option<libc::dev_t>,
    tranches: Vec<DmabufTranche>,
    current_target_device: Option<libc::dev_t>,
    current_flags: u32,
    current_formats: Vec<(u32, u64)>,
}

fn decode_dev_t(bytes: &[u8]) -> Result<libc::dev_t, WireError> {
    let expected = std::mem::size_of::<libc::dev_t>();
    let arr: [u8; std::mem::size_of::<libc::dev_t>()] = bytes.try_into().map_err(|_| {
        WireError::InvalidMessage(format!(
            "invalid dev_t length {}: expected {expected}",
            bytes.len()
        ))
    })?;
    Ok(libc::dev_t::from_ne_bytes(arr))
}

fn decode_dmabuf_format_table(fd: OwnedFd, size: u32) -> Result<Vec<(u32, u64)>, WireError> {
    if size == 0 || size % 16 != 0 {
        return Err(WireError::InvalidMessage(format!(
            "invalid zwp_linux_dmabuf_feedback_v1 format_table size {size}"
        )));
    }
    let stat = nix::sys::stat::fstat(&fd).map_err(std::io::Error::from)?;
    let file_len = u64::try_from(stat.st_size)
        .map_err(|_| WireError::InvalidMessage("negative format_table file size".into()))?;
    if file_len < u64::from(size) {
        return Err(WireError::InvalidMessage(format!(
            "truncated format_table fd: file_len={file_len} < size={size}"
        )));
    }

    let len = size as usize;
    let ptr = unsafe {
        libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, fd.as_raw_fd(), 0)
    };
    if ptr == libc::MAP_FAILED {
        return Err(WireError::Io(std::io::Error::last_os_error()));
    }

    struct MmapGuard {
        ptr: *mut libc::c_void,
        len: usize,
    }

    impl Drop for MmapGuard {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }

    let _guard = MmapGuard { ptr, len };
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    let mut entries = Vec::with_capacity(len / 16);
    for chunk in bytes.chunks_exact(16) {
        let fourcc = u32::from_ne_bytes(chunk[0..4].try_into().unwrap());
        let modifier = u64::from_ne_bytes(chunk[8..16].try_into().unwrap());
        entries.push((fourcc, modifier));
    }
    Ok(entries)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignToplevelInfo {
    pub handle_id: u32,
    pub identifier: String,
    pub title: String,
    pub app_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureConstraints {
    pub width: u32,
    pub height: u32,
    pub shm_formats: Vec<u32>,
    pub dmabuf_device: Option<libc::dev_t>,
    pub dmabuf_formats: Vec<(u32, Vec<u64>)>,
}

impl CaptureConstraints {
    pub fn dmabuf_modifiers_for(&self, fourcc: u32) -> Option<&[u64]> {
        self.dmabuf_formats
            .iter()
            .find(|(fmt, _)| *fmt == fourcc)
            .map(|(_, mods)| mods.as_slice())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureFrameInfo {
    pub transform: u32,
    pub damage: Vec<DamageRect>,
    /// Presentation timestamp in nanoseconds (`(tv_sec_hi << 32 | tv_sec_lo) * 1e9 + tv_nsec`).
    pub presentation_time_ns: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShellEvent {
    OutputReady(OutputInfo),
    OutputRemoved { wl_output_id: u32 },
    LayerConfigured { surface_id: u32, serial: u32, width: u32, height: u32 },
    LayerClosed { surface_id: u32 },
    FractionalScale { surface_id: u32, scale_120: u32 },
    PointerEnter { surface_id: u32, serial: u32, x: f64, y: f64 },
    PointerLeave { surface_id: u32 },
    PointerMotion { surface_id: u32, x: f64, y: f64 },
    PointerButton { surface_id: u32, button: u32, pressed: bool },
    PointerAxis { surface_id: u32, axis: u32, value: f64 },
    Key { keysym: u32, utf8: String, pressed: bool, modifiers: KeyModifiers },
    KeyboardLeave,
    KeyboardRepeatInfo { rate: i32, delay: i32 },
    BufferReleased { buffer_id: u32 },
    FrameDone { surface_id: u32 },
    SessionLocked,
    SessionFinished,
    LockSurfaceConfigured { surface_id: u32, serial: u32, width: u32, height: u32 },
    ToplevelUpdated(ForeignToplevelInfo),
    ToplevelClosed { handle_id: u32, identifier: String },
    CaptureConstraints { session_id: u32, constraints: CaptureConstraints },
    CaptureFrameReady { frame_id: u32 },
    CaptureFrameFailed { frame_id: u32, reason: u32 },
    CaptureSessionStopped { session_id: u32 },
    XdgToplevelConfigured { surface_id: u32, serial: u32, width: u32, height: u32 },
    XdgToplevelClosed { surface_id: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorSessionEvent {
    Enter { cursor_session_id: u32 },
    Leave { cursor_session_id: u32 },
    Position { cursor_session_id: u32, x: i32, y: i32 },
    Hotspot { cursor_session_id: u32, x: i32, y: i32 },
}

#[derive(Debug)]
pub enum DataControlEvent {
    Selection { offer_id: Option<u32>, mime_types: Vec<String> },
    SourceSend { source_id: u32, mime_type: String, fd: OwnedFd },
    SourceCancelled { source_id: u32 },
    DeviceFinished,
}

#[derive(Clone, Debug)]
struct ForeignToplevelEntry {
    info: ForeignToplevelInfo,
    pending_title: Option<String>,
    pending_app_id: Option<String>,
    pending_identifier: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjectKind {
    Display,
    Registry,
    SyncCallback,
    FrameCallback { surface_id: u32 },
    Compositor,
    Shm,
    Output,
    Seat,
    Pointer,
    Keyboard,
    CursorShapeManager,
    CursorShapeDevice,
    FractionalScaleManager,
    FractionalScale { surface_id: u32 },
    Viewporter,
    Viewport,
    LayerShell,
    SessionLockManager,
    SessionLock,
    IdleInhibitManager,
    IdleInhibitor,
    LinuxDmabuf,
    LinuxDmabufFeedback,
    LinuxBufferParams,
    ForeignToplevelList,
    ForeignToplevelHandle,
    ForeignToplevelCaptureSourceManager,
    OutputCaptureSourceManager,
    ImageCaptureSource,
    ImageCopyCaptureManager,
    ImageCopyCaptureSession,
    ImageCopyCaptureCursorSession,
    ImageCopyCaptureFrame,
    Surface,
    LayerSurface { surface_id: u32 },
    LockSurface { surface_id: u32 },
    XdgWmBase,
    XdgSurface { surface_id: u32 },
    XdgToplevel { surface_id: u32, xdg_surface_id: u32 },
    XdgActivation,
    ActivationToken,
    XdgOutputManager,
    XdgOutput { wl_output_id: u32 },
    Buffer,
    DataControlManager,
    DataControlDevice,
    DataControlOffer,
    DataControlSource { destroyed: bool },
}

pub struct WaylandClient {
    socket: WaylandSocket,
    objects: HashMap<u32, ObjectKind>,
    completed_syncs: HashSet<u32>,
    compositor_id: Option<u32>,
    shm_id: Option<u32>,
    seat_id: Option<u32>,
    pointer_id: Option<u32>,
    keyboard_id: Option<u32>,
    cursor_shape_manager_id: Option<u32>,
    cursor_shape_device_id: Option<u32>,
    fractional_scale_manager_id: Option<u32>,
    viewporter_id: Option<u32>,
    layer_shell_id: Option<u32>,
    layer_shell_version: u32,
    xdg_wm_base_id: Option<u32>,
    xdg_activation_id: Option<u32>,
    completed_activation_tokens: HashMap<u32, String>,
    buffered_events: Vec<ShellEvent>,
    pending_xdg_sizes: HashMap<u32, (u32, u32)>,
    session_lock_manager_id: Option<u32>,
    idle_inhibit_manager_id: Option<u32>,
    dmabuf_id: Option<u32>,
    dmabuf_feedback_id: Option<u32>,
    dmabuf_format_table: Vec<(u32, u64)>,
    dmabuf_pending_feedback: DmabufFeedbackAccumulator,
    dmabuf_feedback: Option<DmabufFeedback>,
    foreign_toplevel_list_id: Option<u32>,
    foreign_toplevel_source_manager_id: Option<u32>,
    output_capture_source_manager_id: Option<u32>,
    image_copy_capture_manager_id: Option<u32>,
    data_control_manager_id: Option<u32>,
    pending_offer_mimes: HashMap<u32, Vec<String>>,
    data_control_events: Vec<DataControlEvent>,
    foreign_toplevels: HashMap<u32, ForeignToplevelEntry>,
    toplevel_by_identifier: HashMap<String, u32>,
    pending_capture_constraints: HashMap<u32, CaptureConstraints>,
    pending_capture_frame_info: HashMap<u32, CaptureFrameInfo>,
    ready_capture_frame_info: HashMap<u32, CaptureFrameInfo>,
    cursor_session_events: Vec<CursorSessionEvent>,
    outputs: Vec<OutputInfo>,
    output_versions: HashMap<u32, u32>,
    xdg_output_manager_id: Option<u32>,
    /// Maps `wl_output_id -> zxdg_output_v1` object ID.
    xdg_outputs: HashMap<u32, u32>,
    pointer_surface_id: Option<u32>,
    last_pointer_button_serial: Option<u32>,
    last_input_serial: Option<u32>,
    xkb: ClientXkb,
}

impl WaylandClient {
    pub fn connect() -> Result<Self, WireError> {
        let socket = WaylandSocket::connect_env()?;
        Self::connect_with_socket(socket)
    }

    fn connect_with_socket(socket: WaylandSocket) -> Result<Self, WireError> {
        let mut objects = HashMap::new();
        objects.insert(WL_DISPLAY_ID, ObjectKind::Display);

        let mut client = Self {
            socket,
            objects,
            completed_syncs: HashSet::new(),
            compositor_id: None,
            shm_id: None,
            seat_id: None,
            pointer_id: None,
            keyboard_id: None,
            cursor_shape_manager_id: None,
            cursor_shape_device_id: None,
            fractional_scale_manager_id: None,
            viewporter_id: None,
            layer_shell_id: None,
            layer_shell_version: 0,
            xdg_wm_base_id: None,
            xdg_activation_id: None,
            completed_activation_tokens: HashMap::new(),
            buffered_events: Vec::new(),
            pending_xdg_sizes: HashMap::new(),
            session_lock_manager_id: None,
            idle_inhibit_manager_id: None,
            dmabuf_id: None,
            dmabuf_feedback_id: None,
            dmabuf_format_table: Vec::new(),
            dmabuf_pending_feedback: DmabufFeedbackAccumulator::default(),
            dmabuf_feedback: None,
            foreign_toplevel_list_id: None,
            foreign_toplevel_source_manager_id: None,
            output_capture_source_manager_id: None,
            image_copy_capture_manager_id: None,
            data_control_manager_id: None,
            pending_offer_mimes: HashMap::new(),
            data_control_events: Vec::new(),
            foreign_toplevels: HashMap::new(),
            toplevel_by_identifier: HashMap::new(),
            pending_capture_constraints: HashMap::new(),
            pending_capture_frame_info: HashMap::new(),
            ready_capture_frame_info: HashMap::new(),
            cursor_session_events: Vec::new(),
            outputs: Vec::new(),
            output_versions: HashMap::new(),
            xdg_output_manager_id: None,
            xdg_outputs: HashMap::new(),
            pointer_surface_id: None,
            last_pointer_button_serial: None,
            last_input_serial: None,
            xkb: ClientXkb::new(),
        };

        let registry_id = client.socket.alloc_id();
        client.objects.insert(registry_id, ObjectKind::Registry);
        client
            .socket
            .send(wl_display::get_registry(WL_DISPLAY_ID, registry_id));

        // Roundtrip 1: collect and bind globals.
        client.roundtrip()?;
        // Roundtrip 2: receive initial wl_output v4 metadata and wl_seat capabilities.
        client.roundtrip()?;

        if client.compositor_id.is_none() {
            return Err(WireError::InvalidMessage("missing Wayland global wl_compositor".into()));
        }
        if client.shm_id.is_none() {
            return Err(WireError::InvalidMessage("missing Wayland global wl_shm".into()));
        }

        Ok(client)
    }

    fn roundtrip(&mut self) -> Result<(), WireError> {
        self.roundtrip_with(false)
    }

    fn roundtrip_buffering_events(&mut self) -> Result<(), WireError> {
        self.roundtrip_with(true)
    }

    fn roundtrip_with(&mut self, buffer_events: bool) -> Result<(), WireError> {
        let cb_id = self.socket.alloc_id();
        self.objects.insert(cb_id, ObjectKind::SyncCallback);
        self.socket.send(wl_display::sync(WL_DISPLAY_ID, cb_id));

        loop {
            let mut evts = self.dispatch_pending()?;
            if buffer_events {
                self.buffered_events.append(&mut evts);
            }
            if self.completed_syncs.remove(&cb_id) {
                return Ok(());
            }

            self.flush()?;

            let mut events = PollFlags::POLLIN;
            if self.has_pending_write() {
                events |= PollFlags::POLLOUT;
            }
            let fd = unsafe { BorrowedFd::borrow_raw(self.socket.as_raw_fd()) };
            let mut pollfds = [PollFd::new(fd, events)];
            match poll(&mut pollfds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(WireError::Io(e.into())),
            }
        }
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }

    pub fn has_pending_write(&self) -> bool {
        self.socket.has_pending_write()
    }

    pub fn flush(&mut self) -> Result<(), WireError> {
        self.socket.flush()
    }

    pub fn outputs(&self) -> &[OutputInfo] {
        &self.outputs
    }

    fn ensure_xdg_output(&mut self, wl_output_id: u32) {
        let Some(mgr_id) = self.xdg_output_manager_id else {
            return;
        };
        if self.xdg_outputs.contains_key(&wl_output_id) {
            return;
        }
        let id = self.socket.alloc_id();
        self.objects
            .insert(id, ObjectKind::XdgOutput { wl_output_id });
        self.xdg_outputs.insert(wl_output_id, id);
        self.socket
            .send(zxdg_output_manager_v1::get_xdg_output(mgr_id, id, wl_output_id));
    }

    pub fn dmabuf_feedback(&self) -> Option<&DmabufFeedback> {
        self.dmabuf_feedback.as_ref()
    }

    pub fn roundtrip_sync(&mut self) -> Result<(), WireError> {
        self.roundtrip()
    }

    pub fn lock_session(&mut self) -> Result<u32, WireError> {
        let mgr_id = self.session_lock_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing ext_session_lock_manager_v1".into())
        })?;
        let lock_id = self.socket.alloc_id();
        self.objects.insert(lock_id, ObjectKind::SessionLock);
        self.socket
            .send(ext_session_lock_manager_v1::lock(mgr_id, lock_id));
        Ok(lock_id)
    }

    pub fn can_inhibit_idle(&self) -> bool {
        self.idle_inhibit_manager_id.is_some()
    }

    pub fn create_idle_inhibitor(&mut self, surface_id: u32) -> Result<u32, WireError> {
        let mgr_id = self.idle_inhibit_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing zwp_idle_inhibit_manager_v1".into())
        })?;
        let inhibitor_id = self.socket.alloc_id();
        self.objects.insert(inhibitor_id, ObjectKind::IdleInhibitor);
        self.socket
            .send(zwp_idle_inhibit_manager_v1::create_inhibitor(mgr_id, inhibitor_id, surface_id));
        Ok(inhibitor_id)
    }

    pub fn destroy_idle_inhibitor(&mut self, inhibitor_id: u32) {
        self.socket
            .send(zwp_idle_inhibitor_v1::destroy(inhibitor_id));
        self.objects.remove(&inhibitor_id);
    }

    pub fn create_lock_surface(
        &mut self,
        lock_id: u32,
        output_id: u32,
    ) -> Result<LockSurfaceIds, WireError> {
        let compositor_id = self
            .compositor_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_compositor".into()))?;

        let surface_id = self.socket.alloc_id();
        self.objects.insert(surface_id, ObjectKind::Surface);
        self.socket
            .send(proto::wl_compositor::create_surface(compositor_id, surface_id));

        let lock_surface_id = self.socket.alloc_id();
        self.objects
            .insert(lock_surface_id, ObjectKind::LockSurface { surface_id });
        self.socket.send(ext_session_lock_v1::get_lock_surface(
            lock_id,
            lock_surface_id,
            surface_id,
            output_id,
        ));

        let (fractional_scale_id, viewport_id) = self.attach_scale_and_viewport(surface_id);

        // CRITICAL: Never commit wl_surface before acking the first configure
        // (ext-session-lock-v1 CommitBeforeFirstAck protocol error).
        Ok(LockSurfaceIds {
            surface_id,
            lock_surface_id,
            viewport_id,
            fractional_scale_id,
            output_id,
        })
    }

    fn attach_scale_and_viewport(&mut self, surface_id: u32) -> (Option<u32>, Option<u32>) {
        let fractional_scale_id = self.fractional_scale_manager_id.map(|mgr_id| {
            let fs_id = self.socket.alloc_id();
            self.objects
                .insert(fs_id, ObjectKind::FractionalScale { surface_id });
            self.socket
                .send(wp_fractional_scale_manager_v1::get_fractional_scale(
                    mgr_id, fs_id, surface_id,
                ));
            fs_id
        });

        let viewport_id = self.viewporter_id.map(|vp_mgr_id| {
            let vp_id = self.socket.alloc_id();
            self.objects.insert(vp_id, ObjectKind::Viewport);
            self.socket
                .send(wp_viewporter::get_viewport(vp_mgr_id, vp_id, surface_id));
            vp_id
        });

        (fractional_scale_id, viewport_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_layer_surface_state(
        &mut self,
        surface_id: u32,
        layer_surface_id: u32,
        width: u32,
        height: u32,
        anchor: Anchor,
        margins: Option<(i32, i32, i32, i32)>,
        exclusive_zone: i32,
        kb_interactivity: u32,
        empty_input_region: bool,
    ) {
        self.socket
            .send(zwlr_layer_surface_v1::set_size(layer_surface_id, width, height));
        self.socket
            .send(zwlr_layer_surface_v1::set_anchor(layer_surface_id, anchor));
        if let Some((top, right, bottom, left)) = margins {
            self.set_layer_margins(layer_surface_id, top, right, bottom, left);
        }
        self.socket
            .send(zwlr_layer_surface_v1::set_exclusive_zone(layer_surface_id, exclusive_zone));

        let effective_kb = if kb_interactivity == zwlr_layer_surface_v1::KB_ON_DEMAND
            && self.layer_shell_version < 4
        {
            zwlr_layer_surface_v1::KB_NONE
        } else {
            kb_interactivity
        };
        self.socket
            .send(zwlr_layer_surface_v1::set_keyboard_interactivity(
                layer_surface_id,
                effective_kb,
            ));

        if empty_input_region {
            self.set_input_region(surface_id, &[]);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_layer_surface_configured(
        &mut self,
        output_id: Option<u32>,
        layer: u32,
        namespace: &str,
        width: u32,
        height: u32,
        anchor: Anchor,
        margins: Option<(i32, i32, i32, i32)>,
        exclusive_zone: i32,
        kb_interactivity: u32,
        empty_input_region: bool,
    ) -> Result<LayerSurfaceIds, WireError> {
        let compositor_id = self
            .compositor_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_compositor".into()))?;
        let layer_shell_id = self
            .layer_shell_id
            .ok_or_else(|| WireError::InvalidMessage("missing zwlr_layer_shell_v1".into()))?;

        let surface_id = self.socket.alloc_id();
        self.objects.insert(surface_id, ObjectKind::Surface);
        self.socket
            .send(proto::wl_compositor::create_surface(compositor_id, surface_id));

        let layer_surface_id = self.socket.alloc_id();
        self.objects
            .insert(layer_surface_id, ObjectKind::LayerSurface { surface_id });
        self.socket.send(zwlr_layer_shell_v1::get_layer_surface(
            layer_shell_id,
            layer_surface_id,
            surface_id,
            output_id,
            layer,
            namespace,
        ));

        self.apply_layer_surface_state(
            surface_id,
            layer_surface_id,
            width,
            height,
            anchor,
            margins,
            exclusive_zone,
            kb_interactivity,
            empty_input_region,
        );

        let (fractional_scale_id, viewport_id) = self.attach_scale_and_viewport(surface_id);

        self.socket.send(wl_surface::commit(surface_id));

        Ok(LayerSurfaceIds {
            surface_id,
            layer_surface_id,
            fractional_scale_id,
            viewport_id,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_layer_surface(
        &mut self,
        output_id: Option<u32>,
        layer: u32,
        namespace: &str,
        width: u32,
        height: u32,
        anchor: Anchor,
        exclusive_zone: i32,
        kb_interactivity: u32,
    ) -> Result<LayerSurfaceIds, WireError> {
        self.create_layer_surface_configured(
            output_id,
            layer,
            namespace,
            width,
            height,
            anchor,
            None,
            exclusive_zone,
            kb_interactivity,
            false,
        )
    }

    /// Detaches any buffer (`wl_surface::attach(surface_id, None, 0, 0)`) and commits so a pooled layer surface hides without destroying it.
    pub fn unmap_surface(&mut self, surface_id: u32) {
        self.socket.send(wl_surface::attach(surface_id, None, 0, 0));
        self.socket.send(wl_surface::commit(surface_id));
    }

    /// Re-applies layer-surface state and sends an empty `wl_surface::commit` (no buffer) to trigger a fresh `LayerConfigured` after unmap.
    #[allow(clippy::too_many_arguments)]
    pub fn remap_layer_surface(
        &mut self,
        ids: &LayerSurfaceIds,
        width: u32,
        height: u32,
        anchor: Anchor,
        margins: Option<(i32, i32, i32, i32)>,
        exclusive_zone: i32,
        kb_interactivity: u32,
        empty_input_region: bool,
    ) {
        self.apply_layer_surface_state(
            ids.surface_id,
            ids.layer_surface_id,
            width,
            height,
            anchor,
            margins,
            exclusive_zone,
            kb_interactivity,
            empty_input_region,
        );
        self.socket.send(wl_surface::commit(ids.surface_id));
    }

    pub fn create_xdg_toplevel(
        &mut self,
        title: &str,
        app_id: &str,
        min_width: u32,
        min_height: u32,
    ) -> Result<XdgToplevelIds, WireError> {
        let compositor_id = self
            .compositor_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_compositor".into()))?;
        let xdg_wm_base_id = self
            .xdg_wm_base_id
            .ok_or_else(|| WireError::InvalidMessage("missing xdg_wm_base".into()))?;

        let surface_id = self.socket.alloc_id();
        self.objects.insert(surface_id, ObjectKind::Surface);
        self.socket
            .send(proto::wl_compositor::create_surface(compositor_id, surface_id));

        let xdg_surface_id = self.socket.alloc_id();
        self.objects
            .insert(xdg_surface_id, ObjectKind::XdgSurface { surface_id });
        self.socket
            .send(xdg_wm_base::get_xdg_surface(xdg_wm_base_id, xdg_surface_id, surface_id));

        let toplevel_id = self.socket.alloc_id();
        self.objects
            .insert(toplevel_id, ObjectKind::XdgToplevel { surface_id, xdg_surface_id });
        self.socket
            .send(xdg_surface::get_toplevel(xdg_surface_id, toplevel_id));
        self.socket
            .send(xdg_toplevel::set_title(toplevel_id, title));
        self.socket
            .send(xdg_toplevel::set_app_id(toplevel_id, app_id));
        self.socket.send(xdg_toplevel::set_min_size(
            toplevel_id,
            min_width as i32,
            min_height as i32,
        ));

        let (fractional_scale_id, viewport_id) = self.attach_scale_and_viewport(surface_id);

        // Initial empty commit triggers the compositor's first configure sequence.
        self.socket.send(wl_surface::commit(surface_id));

        Ok(XdgToplevelIds {
            surface_id,
            xdg_surface_id,
            toplevel_id,
            fractional_scale_id,
            viewport_id,
        })
    }

    pub fn ack_and_present_solid(
        &mut self,
        ids: &LayerSurfaceIds,
        serial: Option<u32>,
        logical_w: u32,
        logical_h: u32,
        scale_120: u32,
        color: Rgba,
    ) -> Result<ShmBuffer, WireError> {
        let shm_id = self
            .shm_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_shm".into()))?;

        let logical_w = logical_w.max(1);
        let logical_h = logical_h.max(1);

        if let Some(serial) = serial {
            self.socket
                .send(zwlr_layer_surface_v1::ack_configure(ids.layer_surface_id, serial));
        }

        let (phys_w, phys_h) = if let Some(viewport_id) = ids.viewport_id {
            self.socket.send(wp_viewport::set_destination(
                viewport_id,
                logical_w as i32,
                logical_h as i32,
            ));
            let w = ((u64::from(logical_w) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            let h = ((u64::from(logical_h) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            (w, h)
        } else {
            (logical_w, logical_h)
        };

        let mut buffer = ShmBuffer::create_solid(&mut self.socket, shm_id, phys_w, phys_h, color)?;
        buffer.busy = true;
        self.objects.insert(buffer.buffer_id, ObjectKind::Buffer);

        self.socket
            .send(wl_surface::attach(ids.surface_id, Some(buffer.buffer_id), 0, 0));
        self.socket.send(wl_surface::damage_buffer(
            ids.surface_id,
            0,
            0,
            phys_w as i32,
            phys_h as i32,
        ));
        self.socket.send(wl_surface::commit(ids.surface_id));

        Ok(buffer)
    }

    pub fn update_layer_surface_bar(
        &mut self,
        ids: &LayerSurfaceIds,
        anchor: Anchor,
        height: u32,
        exclusive_zone: i32,
    ) {
        self.socket
            .send(zwlr_layer_surface_v1::set_size(ids.layer_surface_id, 0, height));
        self.socket
            .send(zwlr_layer_surface_v1::set_anchor(ids.layer_surface_id, anchor));
        self.socket
            .send(zwlr_layer_surface_v1::set_exclusive_zone(ids.layer_surface_id, exclusive_zone));
        self.socket.send(wl_surface::commit(ids.surface_id));
    }

    pub fn set_layer_margins(
        &mut self,
        layer_surface_id: u32,
        top: i32,
        right: i32,
        bottom: i32,
        left: i32,
    ) {
        self.socket.send(zwlr_layer_surface_v1::set_margin(
            layer_surface_id,
            top,
            right,
            bottom,
            left,
        ));
    }

    pub fn set_layer_size(&mut self, layer_surface_id: u32, width: u32, height: u32) {
        self.socket
            .send(zwlr_layer_surface_v1::set_size(layer_surface_id, width, height));
    }

    pub fn toplevel_handle_by_identifier(&self, identifier: &str) -> Option<u32> {
        self.toplevel_by_identifier.get(identifier).copied()
    }

    pub fn toplevels(&self) -> Vec<ForeignToplevelInfo> {
        self.foreign_toplevels
            .values()
            .map(|entry| entry.info.clone())
            .collect()
    }

    pub fn has_pointer(&self) -> bool {
        self.pointer_id.is_some()
    }

    pub fn drain_cursor_session_events(&mut self) -> Vec<CursorSessionEvent> {
        std::mem::take(&mut self.cursor_session_events)
    }

    pub fn create_pointer_cursor_session(
        &mut self,
        source_id: u32,
    ) -> Result<(u32, u32), WireError> {
        let capture_mgr_id = self.image_copy_capture_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing ext_image_copy_capture_manager_v1".into())
        })?;
        let pointer_id = self
            .pointer_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_pointer".into()))?;

        let cursor_session_id = self.socket.alloc_id();
        self.objects
            .insert(cursor_session_id, ObjectKind::ImageCopyCaptureCursorSession);
        self.socket
            .send(ext_image_copy_capture_manager_v1::create_pointer_cursor_session(
                capture_mgr_id,
                cursor_session_id,
                source_id,
                pointer_id,
            ));

        let cursor_capture_session_id = self.socket.alloc_id();
        self.objects
            .insert(cursor_capture_session_id, ObjectKind::ImageCopyCaptureSession);
        self.socket
            .send(ext_image_copy_capture_cursor_session_v1::get_capture_session(
                cursor_session_id,
                cursor_capture_session_id,
            ));

        Ok((cursor_session_id, cursor_capture_session_id))
    }

    pub fn destroy_cursor_session(
        &mut self,
        cursor_session_id: u32,
        cursor_capture_session_id: u32,
    ) {
        self.socket
            .send(ext_image_copy_capture_session_v1::destroy(cursor_capture_session_id));
        self.objects.remove(&cursor_capture_session_id);
        self.pending_capture_constraints
            .remove(&cursor_capture_session_id);
        self.socket
            .send(ext_image_copy_capture_cursor_session_v1::destroy(cursor_session_id));
        self.objects.remove(&cursor_session_id);
        self.pending_capture_constraints.remove(&cursor_session_id);
    }

    pub fn can_capture_outputs(&self) -> bool {
        self.output_capture_source_manager_id.is_some()
            && self.image_copy_capture_manager_id.is_some()
    }

    pub fn create_output_capture_session(
        &mut self,
        output_id: u32,
        paint_cursors: bool,
    ) -> Result<(u32, u32), WireError> {
        let source_mgr_id = self.output_capture_source_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing ext_output_image_capture_source_manager_v1".into())
        })?;
        let capture_mgr_id = self.image_copy_capture_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing ext_image_copy_capture_manager_v1".into())
        })?;

        let source_id = self.socket.alloc_id();
        self.objects
            .insert(source_id, ObjectKind::ImageCaptureSource);
        self.socket
            .send(ext_output_image_capture_source_manager_v1::create_source(
                source_mgr_id,
                source_id,
                output_id,
            ));

        let session_id = self.socket.alloc_id();
        self.objects
            .insert(session_id, ObjectKind::ImageCopyCaptureSession);
        let options =
            if paint_cursors { ext_image_copy_capture_manager_v1::OPTION_PAINT_CURSORS } else { 0 };
        self.socket
            .send(ext_image_copy_capture_manager_v1::create_session(
                capture_mgr_id,
                session_id,
                source_id,
                options,
            ));

        Ok((source_id, session_id))
    }

    pub fn can_capture_toplevels(&self) -> bool {
        self.foreign_toplevel_list_id.is_some()
            && self.foreign_toplevel_source_manager_id.is_some()
            && self.image_copy_capture_manager_id.is_some()
    }

    pub fn create_toplevel_capture_session(
        &mut self,
        toplevel_handle_id: u32,
        paint_cursors: bool,
    ) -> Result<(u32, u32), WireError> {
        let source_mgr_id = self.foreign_toplevel_source_manager_id.ok_or_else(|| {
            WireError::InvalidMessage(
                "missing ext_foreign_toplevel_image_capture_source_manager_v1".into(),
            )
        })?;
        let capture_mgr_id = self.image_copy_capture_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing ext_image_copy_capture_manager_v1".into())
        })?;

        let source_id = self.socket.alloc_id();
        self.objects
            .insert(source_id, ObjectKind::ImageCaptureSource);
        self.socket
            .send(ext_foreign_toplevel_image_capture_source_manager_v1::create_source(
                source_mgr_id,
                source_id,
                toplevel_handle_id,
            ));

        let session_id = self.socket.alloc_id();
        self.objects
            .insert(session_id, ObjectKind::ImageCopyCaptureSession);
        let options =
            if paint_cursors { ext_image_copy_capture_manager_v1::OPTION_PAINT_CURSORS } else { 0 };
        self.socket
            .send(ext_image_copy_capture_manager_v1::create_session(
                capture_mgr_id,
                session_id,
                source_id,
                options,
            ));

        Ok((source_id, session_id))
    }

    pub fn create_capture_shm_buffer(
        &mut self,
        width: u32,
        height: u32,
        format: u32,
    ) -> Result<ShmCaptureBuffer, WireError> {
        let shm_id = self
            .shm_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_shm".into()))?;
        let buffer = ShmCaptureBuffer::create(&mut self.socket, shm_id, width, height, format)?;
        self.objects.insert(buffer.buffer_id, ObjectKind::Buffer);
        Ok(buffer)
    }

    pub fn start_capture_frame(
        &mut self,
        session_id: u32,
        buffer_id: u32,
        width: u32,
        height: u32,
        damage_buffer: bool,
    ) -> u32 {
        let frame_id = self.socket.alloc_id();
        self.objects
            .insert(frame_id, ObjectKind::ImageCopyCaptureFrame);
        self.socket
            .send(ext_image_copy_capture_session_v1::create_frame(session_id, frame_id));
        self.socket
            .send(ext_image_copy_capture_frame_v1::attach_buffer(frame_id, buffer_id));
        if damage_buffer {
            self.socket
                .send(ext_image_copy_capture_frame_v1::damage_buffer(
                    frame_id,
                    0,
                    0,
                    width as i32,
                    height as i32,
                ));
        }
        self.socket
            .send(ext_image_copy_capture_frame_v1::capture(frame_id));
        frame_id
    }

    pub fn destroy_capture_frame(&mut self, frame_id: u32) {
        self.socket
            .send(ext_image_copy_capture_frame_v1::destroy(frame_id));
        self.objects.remove(&frame_id);
        self.pending_capture_frame_info.remove(&frame_id);
        self.ready_capture_frame_info.remove(&frame_id);
    }

    pub fn take_capture_frame_info(&mut self, frame_id: u32) -> Option<CaptureFrameInfo> {
        self.ready_capture_frame_info.remove(&frame_id)
    }

    pub fn destroy_capture_session(&mut self, source_id: u32, session_id: u32) {
        self.socket
            .send(ext_image_copy_capture_session_v1::destroy(session_id));
        self.objects.remove(&session_id);
        self.pending_capture_constraints.remove(&session_id);
        self.socket
            .send(ext_image_capture_source_v1::destroy(source_id));
        self.objects.remove(&source_id);
    }

    pub fn set_input_region(&mut self, surface_id: u32, rects: &[(i32, i32, i32, i32)]) {
        let Some(compositor_id) = self.compositor_id else {
            return;
        };
        let region_id = self.socket.alloc_id();
        self.socket
            .send(proto::wl_compositor::create_region(compositor_id, region_id));
        for &(x, y, w, h) in rects {
            self.socket
                .send(proto::wl_region::add(region_id, x, y, w, h));
        }
        self.socket
            .send(wl_surface::set_input_region(surface_id, Some(region_id)));
        self.socket.send(proto::wl_region::destroy(region_id));
    }

    pub fn create_solid_shm_buffer(
        &mut self,
        width: u32,
        height: u32,
        color: Rgba,
    ) -> Result<ShmBuffer, WireError> {
        let shm_id = self
            .shm_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_shm".into()))?;
        let buffer = ShmBuffer::create_solid(&mut self.socket, shm_id, width, height, color)?;
        self.objects.insert(buffer.buffer_id, ObjectKind::Buffer);
        Ok(buffer)
    }

    pub fn destroy_layer_surface(&mut self, ids: &LayerSurfaceIds) {
        if let Some(viewport_id) = ids.viewport_id {
            self.socket.send(wp_viewport::destroy(viewport_id));
            self.objects.remove(&viewport_id);
        }
        if let Some(fs_id) = ids.fractional_scale_id {
            self.socket.send(wp_fractional_scale_v1::destroy(fs_id));
            self.objects.remove(&fs_id);
        }
        self.socket
            .send(zwlr_layer_surface_v1::destroy(ids.layer_surface_id));
        self.objects.remove(&ids.layer_surface_id);
        self.socket.send(wl_surface::destroy(ids.surface_id));
        self.objects.remove(&ids.surface_id);
        if self.pointer_surface_id == Some(ids.surface_id) {
            self.pointer_surface_id = None;
        }
    }

    pub fn destroy_lock_surface(&mut self, ids: &LockSurfaceIds) {
        if let Some(viewport_id) = ids.viewport_id {
            self.socket.send(wp_viewport::destroy(viewport_id));
            self.objects.remove(&viewport_id);
        }
        if let Some(fs_id) = ids.fractional_scale_id {
            self.socket.send(wp_fractional_scale_v1::destroy(fs_id));
            self.objects.remove(&fs_id);
        }
        self.socket
            .send(ext_session_lock_surface_v1::destroy(ids.lock_surface_id));
        self.objects.remove(&ids.lock_surface_id);
        self.socket.send(wl_surface::destroy(ids.surface_id));
        self.objects.remove(&ids.surface_id);
        if self.pointer_surface_id == Some(ids.surface_id) {
            self.pointer_surface_id = None;
        }
    }

    pub fn destroy_xdg_toplevel(&mut self, ids: &XdgToplevelIds) {
        if let Some(viewport_id) = ids.viewport_id {
            self.socket.send(wp_viewport::destroy(viewport_id));
            self.objects.remove(&viewport_id);
        }
        if let Some(fs_id) = ids.fractional_scale_id {
            self.socket.send(wp_fractional_scale_v1::destroy(fs_id));
            self.objects.remove(&fs_id);
        }
        self.socket.send(xdg_toplevel::destroy(ids.toplevel_id));
        self.objects.remove(&ids.toplevel_id);
        self.socket.send(xdg_surface::destroy(ids.xdg_surface_id));
        self.objects.remove(&ids.xdg_surface_id);
        self.pending_xdg_sizes.remove(&ids.xdg_surface_id);
        self.socket.send(wl_surface::destroy(ids.surface_id));
        self.objects.remove(&ids.surface_id);
        if self.pointer_surface_id == Some(ids.surface_id) {
            self.pointer_surface_id = None;
        }
    }

    pub fn start_xdg_move(&mut self, toplevel_id: u32, serial: u32) {
        if let Some(seat_id) = self.seat_id {
            self.socket
                .send(xdg_toplevel::move_surface(toplevel_id, seat_id, serial));
        }
    }

    pub fn unlock_and_destroy_lock(&mut self, lock_id: u32) {
        self.socket
            .send(ext_session_lock_v1::unlock_and_destroy(lock_id));
        self.objects.remove(&lock_id);
    }

    pub fn destroy_buffer(&mut self, buffer_id: u32) {
        self.socket.send(wl_buffer::destroy(buffer_id));
    }

    pub fn import_dmabuf_buffer(
        &mut self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifier: u64,
        planes: &[DmabufPlaneDesc],
    ) -> Result<u32, WireError> {
        let dmabuf_id = self
            .dmabuf_id
            .ok_or_else(|| WireError::InvalidMessage("missing zwp_linux_dmabuf_v1".into()))?;
        if planes.is_empty() {
            return Err(WireError::InvalidMessage(
                "dmabuf buffer must have at least one plane".into(),
            ));
        }
        if width == 0 || height == 0 {
            return Err(WireError::InvalidMessage(
                "dmabuf buffer width and height must be non-zero".into(),
            ));
        }
        let width_i32 = i32::try_from(width)
            .map_err(|_| WireError::InvalidMessage("dmabuf buffer width exceeds i32".into()))?;
        let height_i32 = i32::try_from(height)
            .map_err(|_| WireError::InvalidMessage("dmabuf buffer height exceeds i32".into()))?;

        let params_id = self.socket.alloc_id();
        let modifier_hi = (modifier >> 32) as u32;
        let modifier_lo = modifier as u32;

        let mut add_msgs = Vec::with_capacity(planes.len());
        for (idx, plane) in planes.iter().enumerate() {
            let plane_idx = u32::try_from(idx)
                .map_err(|_| WireError::InvalidMessage("dmabuf plane index exceeds u32".into()))?;
            add_msgs.push(zwp_linux_buffer_params_v1::add(
                params_id,
                &plane.fd,
                plane_idx,
                plane.offset,
                plane.stride,
                modifier_hi,
                modifier_lo,
            )?);
        }

        let buffer_id = self.socket.alloc_id();
        self.objects
            .insert(params_id, ObjectKind::LinuxBufferParams);
        self.objects.insert(buffer_id, ObjectKind::Buffer);

        self.socket
            .send(zwp_linux_dmabuf_v1::create_params(dmabuf_id, params_id));
        for msg in add_msgs {
            self.socket.send(msg);
        }
        self.socket.send(zwp_linux_buffer_params_v1::create_immed(
            params_id, buffer_id, width_i32, height_i32, fourcc, 0,
        ));
        self.socket
            .send(zwp_linux_buffer_params_v1::destroy(params_id));

        Ok(buffer_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_surface_buffer(
        &mut self,
        surface_id: u32,
        viewport_id: Option<u32>,
        buffer_id: u32,
        logical_w: u32,
        logical_h: u32,
        phys_w: u32,
        phys_h: u32,
        damage: Option<&[(i32, i32, i32, i32)]>,
    ) {
        if let Some(viewport_id) = viewport_id {
            self.socket.send(wp_viewport::set_destination(
                viewport_id,
                logical_w.max(1) as i32,
                logical_h.max(1) as i32,
            ));
        }
        self.socket
            .send(wl_surface::attach(surface_id, Some(buffer_id), 0, 0));
        if let Some(rects) = damage.filter(|r| !r.is_empty()) {
            for &(x, y, w, h) in rects {
                self.socket
                    .send(wl_surface::damage_buffer(surface_id, x, y, w, h));
            }
        } else {
            self.socket.send(wl_surface::damage_buffer(
                surface_id,
                0,
                0,
                phys_w as i32,
                phys_h as i32,
            ));
        }
        self.socket.send(wl_surface::commit(surface_id));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_buffer(
        &mut self,
        ids: &LayerSurfaceIds,
        serial: Option<u32>,
        buffer_id: u32,
        logical_w: u32,
        logical_h: u32,
        phys_w: u32,
        phys_h: u32,
    ) {
        if let Some(serial) = serial {
            self.socket
                .send(zwlr_layer_surface_v1::ack_configure(ids.layer_surface_id, serial));
        }
        self.present_surface_buffer(
            ids.surface_id,
            ids.viewport_id,
            buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
            None,
        );
    }

    /// Like `present_buffer`, but emits `damage` rects (or full surface when
    /// `damage` is empty) via `wl_surface::damage_buffer`.
    #[allow(clippy::too_many_arguments)]
    pub fn present_buffer_damaged(
        &mut self,
        ids: &LayerSurfaceIds,
        serial: Option<u32>,
        buffer_id: u32,
        logical_w: u32,
        logical_h: u32,
        phys_w: u32,
        phys_h: u32,
        damage: &[(i32, i32, i32, i32)],
    ) {
        if let Some(serial) = serial {
            self.socket
                .send(zwlr_layer_surface_v1::ack_configure(ids.layer_surface_id, serial));
        }
        self.present_surface_buffer(
            ids.surface_id,
            ids.viewport_id,
            buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
            Some(damage),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_lock_buffer(
        &mut self,
        ids: &LockSurfaceIds,
        serial: Option<u32>,
        buffer_id: u32,
        logical_w: u32,
        logical_h: u32,
        phys_w: u32,
        phys_h: u32,
    ) {
        if let Some(serial) = serial {
            self.socket
                .send(ext_session_lock_surface_v1::ack_configure(ids.lock_surface_id, serial));
        }
        self.present_surface_buffer(
            ids.surface_id,
            ids.viewport_id,
            buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_xdg_buffer(
        &mut self,
        ids: &XdgToplevelIds,
        serial: Option<u32>,
        buffer_id: u32,
        logical_w: u32,
        logical_h: u32,
        phys_w: u32,
        phys_h: u32,
    ) {
        if let Some(serial) = serial {
            self.socket
                .send(xdg_surface::ack_configure(ids.xdg_surface_id, serial));
        }
        self.present_surface_buffer(
            ids.surface_id,
            ids.viewport_id,
            buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
            None,
        );
    }

    pub fn ack_and_present_lock_solid(
        &mut self,
        ids: &LockSurfaceIds,
        serial: Option<u32>,
        logical_w: u32,
        logical_h: u32,
        scale_120: u32,
        color: Rgba,
    ) -> Result<ShmBuffer, WireError> {
        let shm_id = self
            .shm_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_shm".into()))?;

        let logical_w = logical_w.max(1);
        let logical_h = logical_h.max(1);

        let (phys_w, phys_h) = if ids.viewport_id.is_some() {
            let w = ((u64::from(logical_w) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            let h = ((u64::from(logical_h) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            (w, h)
        } else {
            (logical_w, logical_h)
        };

        let mut buffer = ShmBuffer::create_solid(&mut self.socket, shm_id, phys_w, phys_h, color)?;
        buffer.busy = true;
        self.objects.insert(buffer.buffer_id, ObjectKind::Buffer);

        self.present_lock_buffer(
            ids,
            serial,
            buffer.buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );

        Ok(buffer)
    }

    pub fn request_frame(&mut self, surface_id: u32) {
        let cb_id = self.socket.alloc_id();
        self.objects
            .insert(cb_id, ObjectKind::FrameCallback { surface_id });
        self.socket.send(wl_surface::frame(surface_id, cb_id));
    }

    pub fn set_cursor_shape(&mut self, enter_serial: u32, shape: u32) {
        if let Some(device_id) = self.cursor_shape_device_id {
            self.socket
                .send(proto::wp_cursor_shape_device_v1::set_shape(device_id, enter_serial, shape));
        }
    }

    pub fn last_pointer_button_serial(&self) -> Option<u32> {
        self.last_pointer_button_serial
    }

    pub fn last_input_serial(&self) -> Option<u32> {
        self.last_input_serial
    }

    pub fn has_buffered_events(&self) -> bool {
        !self.buffered_events.is_empty()
    }

    /// Synchronously request an `xdg_activation_v1` token for launching an app.
    /// Returns `Ok(None)` when the compositor did not advertise `xdg_activation_v1`
    /// or did not reply with a non-empty token. Any `ShellEvent`s arriving during
    /// the roundtrip are buffered and returned on the next `dispatch_pending()`.
    pub fn request_activation_token(
        &mut self,
        surface_id: Option<u32>,
        serial: Option<u32>,
        app_id: Option<&str>,
    ) -> Result<Option<String>, WireError> {
        let Some(mgr_id) = self.xdg_activation_id else {
            return Ok(None);
        };
        let token_id = self.socket.alloc_id();
        self.objects.insert(token_id, ObjectKind::ActivationToken);
        self.socket
            .send(xdg_activation_v1::get_activation_token(mgr_id, token_id));
        if let Some(sid) = surface_id {
            self.socket
                .send(xdg_activation_token_v1::set_surface(token_id, sid));
        }
        if let (Some(serial), Some(seat_id)) = (serial, self.seat_id) {
            self.socket
                .send(xdg_activation_token_v1::set_serial(token_id, serial, seat_id));
        }
        if let Some(app_id) = app_id.map(str::trim).filter(|s| !s.is_empty()) {
            self.socket
                .send(xdg_activation_token_v1::set_app_id(token_id, app_id));
        }
        self.socket.send(xdg_activation_token_v1::commit(token_id));

        let rt = self.roundtrip_buffering_events();
        self.socket.send(xdg_activation_token_v1::destroy(token_id));
        self.objects.remove(&token_id);
        let token = self.completed_activation_tokens.remove(&token_id);
        rt?;
        Ok(token.filter(|t| !t.is_empty()))
    }

    pub fn keyboard_modifiers(&self) -> KeyModifiers {
        self.xkb.modifiers()
    }

    pub fn has_data_control(&self) -> bool {
        self.data_control_manager_id.is_some() && self.seat_id.is_some()
    }

    /// Lazily binds `ext_data_control_device_v1` for the active `wl_seat` (so greeter/lock/settings never watch clipboard).
    pub fn create_data_control_device(&mut self) -> Result<u32, WireError> {
        let mgr_id = self.data_control_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing ext_data_control_manager_v1".into())
        })?;
        let seat_id = self
            .seat_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_seat".into()))?;
        let device_id = self.socket.alloc_id();
        self.objects
            .insert(device_id, ObjectKind::DataControlDevice);
        self.socket
            .send(ext_data_control_manager_v1::get_data_device(mgr_id, device_id, seat_id));
        Ok(device_id)
    }

    pub fn data_control_receive(
        &mut self,
        offer_id: u32,
        mime_type: &str,
        fd: &impl AsFd,
    ) -> Result<(), WireError> {
        let msg = ext_data_control_offer_v1::receive(offer_id, mime_type, fd)?;
        self.socket.send(msg);
        Ok(())
    }

    pub fn destroy_data_control_offer(&mut self, offer_id: u32) {
        self.socket
            .send(ext_data_control_offer_v1::destroy(offer_id));
        self.objects.remove(&offer_id);
        self.pending_offer_mimes.remove(&offer_id);
    }

    /// Creates a source, offers all `mime_types` BEFORE calling `set_selection`, and returns the `source_id`.
    pub fn set_data_control_selection(
        &mut self,
        device_id: u32,
        mime_types: &[String],
    ) -> Result<u32, WireError> {
        let mgr_id = self.data_control_manager_id.ok_or_else(|| {
            WireError::InvalidMessage("missing ext_data_control_manager_v1".into())
        })?;
        let source_id = self.socket.alloc_id();
        self.objects
            .insert(source_id, ObjectKind::DataControlSource { destroyed: false });
        self.socket
            .send(ext_data_control_manager_v1::create_data_source(mgr_id, source_id));
        for mime in mime_types {
            self.socket
                .send(ext_data_control_source_v1::offer(source_id, mime));
        }
        self.socket
            .send(ext_data_control_device_v1::set_selection(device_id, Some(source_id)));
        Ok(source_id)
    }

    pub fn clear_data_control_selection(&mut self, device_id: u32) {
        self.socket
            .send(ext_data_control_device_v1::set_selection(device_id, None));
    }

    pub fn destroy_data_control_source(&mut self, source_id: u32) {
        if let Some(ObjectKind::DataControlSource { destroyed }) = self.objects.get_mut(&source_id)
        {
            if !*destroyed {
                *destroyed = true;
                self.socket
                    .send(ext_data_control_source_v1::destroy(source_id));
            }
        }
    }

    pub fn destroy_data_control_device(&mut self, device_id: u32) {
        self.socket
            .send(ext_data_control_device_v1::destroy(device_id));
        self.objects.remove(&device_id);
    }

    pub fn drain_data_control_events(&mut self) -> Vec<DataControlEvent> {
        std::mem::take(&mut self.data_control_events)
    }

    pub fn dispatch_pending(&mut self) -> Result<Vec<ShellEvent>, WireError> {
        let messages = self.socket.read_messages()?;
        let mut events = std::mem::take(&mut self.buffered_events);

        for msg in messages {
            let Some(&kind) = self.objects.get(&msg.object_id) else {
                continue;
            };

            match kind {
                ObjectKind::Display => {
                    if let Some(evt) = wl_display::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_display::Event::Error { object_id, code, message } => {
                                return Err(WireError::ProtocolError {
                                    object_id,
                                    code,
                                    message: message.to_string(),
                                });
                            }
                            wl_display::Event::DeleteId { id } => {
                                self.objects.remove(&id);
                                if id < 0xff00_0000 {
                                    self.socket.recycle_id(id);
                                }
                            }
                        }
                    }
                }
                ObjectKind::Registry => {
                    if let Some(evt) = wl_registry::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_registry::Event::Global { name, interface, version } => {
                                self.bind_global(msg.object_id, name, interface, version);
                            }
                            wl_registry::Event::GlobalRemove { name } => {
                                if let Some(pos) =
                                    self.outputs.iter().position(|o| o.global_name == name)
                                {
                                    let info = self.outputs.remove(pos);
                                    if let Some(xdg_out_id) =
                                        self.xdg_outputs.remove(&info.wl_output_id)
                                    {
                                        self.socket.send(zxdg_output_v1::destroy(xdg_out_id));
                                        self.objects.remove(&xdg_out_id);
                                    }
                                    if let Some(ver) =
                                        self.output_versions.remove(&info.wl_output_id)
                                    {
                                        if ver >= 3 {
                                            self.socket.send(wl_output::release(info.wl_output_id));
                                        }
                                    }
                                    events.push(ShellEvent::OutputRemoved {
                                        wl_output_id: info.wl_output_id,
                                    });
                                }
                            }
                        }
                    }
                }
                ObjectKind::SyncCallback => {
                    if let Some(wl_callback::Event::Done { .. }) =
                        wl_callback::decode(msg.opcode, &msg.payload)?
                    {
                        self.completed_syncs.insert(msg.object_id);
                    }
                }
                ObjectKind::FrameCallback { surface_id } => {
                    if let Some(wl_callback::Event::Done { .. }) =
                        wl_callback::decode(msg.opcode, &msg.payload)?
                    {
                        events.push(ShellEvent::FrameDone { surface_id });
                    }
                }
                ObjectKind::Shm => {
                    let _ = wl_shm::decode(msg.opcode, &msg.payload)?;
                }
                ObjectKind::Output => {
                    if let Some(evt) = wl_output::decode(msg.opcode, &msg.payload)? {
                        if let Some(info) = self
                            .outputs
                            .iter_mut()
                            .find(|o| o.wl_output_id == msg.object_id)
                        {
                            match evt {
                                wl_output::Event::Mode { flags, width, height, .. } => {
                                    if flags.contains(proto::OutputModeFlags::CURRENT) {
                                        info.width = width;
                                        info.height = height;
                                    }
                                }
                                wl_output::Event::Scale { factor } => {
                                    info.scale = factor;
                                }
                                wl_output::Event::Name { name } => {
                                    info.name = Some(name.to_string());
                                }
                                wl_output::Event::Done => {
                                    events.push(ShellEvent::OutputReady(info.clone()));
                                }
                                wl_output::Event::Geometry { .. }
                                | wl_output::Event::Description { .. } => {}
                            }
                        }
                    }
                }
                ObjectKind::Seat => {
                    if let Some(evt) = wl_seat::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_seat::Event::Capabilities { capabilities } => {
                                self.handle_seat_capabilities(msg.object_id, capabilities);
                            }
                            wl_seat::Event::Name { .. } => {}
                        }
                    }
                }
                ObjectKind::Pointer => {
                    if let Some(evt) = wl_pointer::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_pointer::Event::Enter {
                                serial,
                                surface_id,
                                surface_x,
                                surface_y,
                            } => {
                                self.pointer_surface_id = Some(surface_id);
                                events.push(ShellEvent::PointerEnter {
                                    surface_id,
                                    serial,
                                    x: surface_x,
                                    y: surface_y,
                                });
                            }
                            wl_pointer::Event::Leave { surface_id, .. } => {
                                if self.pointer_surface_id == Some(surface_id) {
                                    self.pointer_surface_id = None;
                                }
                                events.push(ShellEvent::PointerLeave { surface_id });
                            }
                            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                                if let Some(surface_id) = self.pointer_surface_id {
                                    events.push(ShellEvent::PointerMotion {
                                        surface_id,
                                        x: surface_x,
                                        y: surface_y,
                                    });
                                }
                            }
                            wl_pointer::Event::Button { serial, button, state, .. } => {
                                if state == wl_pointer::BUTTON_PRESSED {
                                    self.last_pointer_button_serial = Some(serial);
                                    self.last_input_serial = Some(serial);
                                }
                                events.push(ShellEvent::PointerButton {
                                    surface_id: self.pointer_surface_id.unwrap_or(0),
                                    button,
                                    pressed: state == wl_pointer::BUTTON_PRESSED,
                                });
                            }
                            wl_pointer::Event::Axis { axis, value, .. } => {
                                if let Some(surface_id) = self.pointer_surface_id {
                                    events.push(ShellEvent::PointerAxis {
                                        surface_id,
                                        axis,
                                        value,
                                    });
                                }
                            }
                            wl_pointer::Event::Frame => {}
                        }
                    }
                }
                ObjectKind::Keyboard => {
                    if let Some(evt) = wl_keyboard::decode(
                        msg.opcode,
                        &msg.payload,
                        self.socket.inbound_fds_mut(),
                    )? {
                        match evt {
                            wl_keyboard::Event::Keymap { format, fd, size } => {
                                if format == wl_keyboard::KEYMAP_FORMAT_XKB_V1 {
                                    if let Err(err) = self.xkb.load_keymap_fd(fd, size) {
                                        log::warn!("failed to load XKB keymap: {err}");
                                    }
                                } else {
                                    // Always pop and drop the fd even when format != XKB_V1 so the
                                    // connection-level SCM_RIGHTS queue never drifts out of sync.
                                    drop(fd);
                                }
                            }
                            wl_keyboard::Event::Key { serial, key, state, .. } => {
                                let pressed = state != wl_keyboard::KEY_RELEASED;
                                if pressed {
                                    self.last_input_serial = Some(serial);
                                }
                                let (keysym, utf8) = self.xkb.decode_key(key);
                                let modifiers = self.xkb.modifiers();
                                events.push(ShellEvent::Key { keysym, utf8, pressed, modifiers });
                            }
                            wl_keyboard::Event::Modifiers {
                                mods_depressed,
                                mods_latched,
                                mods_locked,
                                group,
                                ..
                            } => {
                                self.xkb.update_modifiers(
                                    mods_depressed,
                                    mods_latched,
                                    mods_locked,
                                    group,
                                );
                            }
                            wl_keyboard::Event::Leave { .. } => {
                                events.push(ShellEvent::KeyboardLeave);
                            }
                            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                                events.push(ShellEvent::KeyboardRepeatInfo { rate, delay });
                            }
                            wl_keyboard::Event::Enter { .. } => {}
                        }
                    }
                }
                ObjectKind::Surface => {
                    let _ = wl_surface::decode(msg.opcode, &msg.payload)?;
                }
                ObjectKind::Buffer => {
                    if let Some(wl_buffer::Event::Release) =
                        wl_buffer::decode(msg.opcode, &msg.payload)?
                    {
                        events.push(ShellEvent::BufferReleased { buffer_id: msg.object_id });
                    }
                }
                ObjectKind::FractionalScale { surface_id } => {
                    if let Some(wp_fractional_scale_v1::Event::PreferredScale { scale_120 }) =
                        wp_fractional_scale_v1::decode(msg.opcode, &msg.payload)?
                    {
                        events.push(ShellEvent::FractionalScale { surface_id, scale_120 });
                    }
                }
                ObjectKind::LayerSurface { surface_id } => {
                    if let Some(evt) = zwlr_layer_surface_v1::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                                events.push(ShellEvent::LayerConfigured {
                                    surface_id,
                                    serial,
                                    width,
                                    height,
                                });
                            }
                            zwlr_layer_surface_v1::Event::Closed => {
                                events.push(ShellEvent::LayerClosed { surface_id });
                            }
                        }
                    }
                }
                ObjectKind::XdgWmBase => {
                    if let Some(xdg_wm_base::Event::Ping { serial }) =
                        xdg_wm_base::decode(msg.opcode, &msg.payload)?
                    {
                        self.socket.send(xdg_wm_base::pong(msg.object_id, serial));
                    }
                }
                ObjectKind::XdgSurface { surface_id } => {
                    if let Some(xdg_surface::Event::Configure { serial }) =
                        xdg_surface::decode(msg.opcode, &msg.payload)?
                    {
                        let (width, height) = self
                            .pending_xdg_sizes
                            .remove(&msg.object_id)
                            .unwrap_or((0, 0));
                        events.push(ShellEvent::XdgToplevelConfigured {
                            surface_id,
                            serial,
                            width,
                            height,
                        });
                    }
                }
                ObjectKind::XdgToplevel { surface_id, xdg_surface_id } => {
                    if let Some(evt) = xdg_toplevel::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            xdg_toplevel::Event::Configure { width, height } => {
                                self.pending_xdg_sizes.insert(
                                    xdg_surface_id,
                                    (width.max(0) as u32, height.max(0) as u32),
                                );
                            }
                            xdg_toplevel::Event::Close => {
                                events.push(ShellEvent::XdgToplevelClosed { surface_id });
                            }
                        }
                    }
                }
                ObjectKind::SessionLock => {
                    if let Some(evt) = ext_session_lock_v1::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            ext_session_lock_v1::Event::Locked => {
                                events.push(ShellEvent::SessionLocked);
                            }
                            ext_session_lock_v1::Event::Finished => {
                                events.push(ShellEvent::SessionFinished);
                            }
                        }
                    }
                }
                ObjectKind::LockSurface { surface_id } => {
                    if let Some(evt) =
                        ext_session_lock_surface_v1::decode(msg.opcode, &msg.payload)?
                    {
                        match evt {
                            ext_session_lock_surface_v1::Event::Configure {
                                serial,
                                width,
                                height,
                            } => {
                                events.push(ShellEvent::LockSurfaceConfigured {
                                    surface_id,
                                    serial,
                                    width,
                                    height,
                                });
                            }
                        }
                    }
                }
                ObjectKind::LinuxDmabuf => {
                    let _ = zwp_linux_dmabuf_v1::decode(msg.opcode, &msg.payload)?;
                }
                ObjectKind::LinuxBufferParams => {
                    if let Some(zwp_linux_buffer_params_v1::Event::Failed) =
                        zwp_linux_buffer_params_v1::decode(msg.opcode, &msg.payload)?
                    {
                        log::warn!("zwp_linux_buffer_params_v1 buffer creation failed");
                    }
                }
                ObjectKind::LinuxDmabufFeedback => {
                    if let Some(evt) = zwp_linux_dmabuf_feedback_v1::decode(
                        msg.opcode,
                        &msg.payload,
                        self.socket.inbound_fds_mut(),
                    )? {
                        match evt {
                            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                                self.dmabuf_format_table = decode_dmabuf_format_table(fd, size)?;
                            }
                            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                                self.dmabuf_pending_feedback.main_device =
                                    Some(decode_dev_t(device)?);
                            }
                            zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice { device } => {
                                self.dmabuf_pending_feedback.current_target_device =
                                    Some(decode_dev_t(device)?);
                            }
                            zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags { flags } => {
                                self.dmabuf_pending_feedback.current_flags = flags;
                            }
                            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                                if indices.len() % 2 != 0 {
                                    return Err(WireError::InvalidMessage(
                                        "tranche_formats array length is not a multiple of 2"
                                            .into(),
                                    ));
                                }
                                for chunk in indices.chunks_exact(2) {
                                    let idx = u16::from_ne_bytes([chunk[0], chunk[1]]) as usize;
                                    let &entry = self.dmabuf_format_table.get(idx).ok_or_else(
                                        || {
                                            WireError::InvalidMessage(format!(
                                                "tranche_formats index {idx} out of bounds (table len {})",
                                                self.dmabuf_format_table.len()
                                            ))
                                        },
                                    )?;
                                    self.dmabuf_pending_feedback.current_formats.push(entry);
                                }
                            }
                            zwp_linux_dmabuf_feedback_v1::Event::TrancheDone => {
                                let target_device = self
                                    .dmabuf_pending_feedback
                                    .current_target_device
                                    .take()
                                    .ok_or_else(|| {
                                        WireError::InvalidMessage(
                                            "tranche_done without tranche_target_device".into(),
                                        )
                                    })?;
                                let flags =
                                    std::mem::take(&mut self.dmabuf_pending_feedback.current_flags);
                                let formats = std::mem::take(
                                    &mut self.dmabuf_pending_feedback.current_formats,
                                );
                                self.dmabuf_pending_feedback.tranches.push(DmabufTranche {
                                    target_device,
                                    flags,
                                    formats,
                                });
                            }
                            zwp_linux_dmabuf_feedback_v1::Event::Done => {
                                let pending = std::mem::take(&mut self.dmabuf_pending_feedback);
                                self.dmabuf_feedback = Some(DmabufFeedback {
                                    main_device: pending.main_device,
                                    tranches: pending.tranches,
                                });
                            }
                        }
                    }
                }
                ObjectKind::ForeignToplevelList => {
                    if let Some(evt) =
                        ext_foreign_toplevel_list_v1::decode(msg.opcode, &msg.payload)?
                    {
                        match evt {
                            ext_foreign_toplevel_list_v1::Event::Toplevel { handle_id } => {
                                self.objects
                                    .insert(handle_id, ObjectKind::ForeignToplevelHandle);
                                self.foreign_toplevels.insert(
                                    handle_id,
                                    ForeignToplevelEntry {
                                        info: ForeignToplevelInfo {
                                            handle_id,
                                            identifier: String::new(),
                                            title: String::new(),
                                            app_id: String::new(),
                                        },
                                        pending_title: None,
                                        pending_app_id: None,
                                        pending_identifier: None,
                                    },
                                );
                            }
                            ext_foreign_toplevel_list_v1::Event::Finished => {
                                self.socket
                                    .send(ext_foreign_toplevel_list_v1::destroy(msg.object_id));
                                self.objects.remove(&msg.object_id);
                                if self.foreign_toplevel_list_id == Some(msg.object_id) {
                                    self.foreign_toplevel_list_id = None;
                                }
                            }
                        }
                    }
                }
                ObjectKind::ForeignToplevelHandle => {
                    if let Some(evt) =
                        ext_foreign_toplevel_handle_v1::decode(msg.opcode, &msg.payload)?
                    {
                        match evt {
                            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                                if let Some(entry) = self.foreign_toplevels.get_mut(&msg.object_id)
                                {
                                    entry.pending_title = Some(title.to_string());
                                }
                            }
                            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                                if let Some(entry) = self.foreign_toplevels.get_mut(&msg.object_id)
                                {
                                    entry.pending_app_id = Some(app_id.to_string());
                                }
                            }
                            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                                if let Some(entry) = self.foreign_toplevels.get_mut(&msg.object_id)
                                {
                                    entry.pending_identifier = Some(identifier.to_string());
                                }
                            }
                            ext_foreign_toplevel_handle_v1::Event::Done => {
                                if let Some(entry) = self.foreign_toplevels.get_mut(&msg.object_id)
                                {
                                    if let Some(id) = entry.pending_identifier.take() {
                                        if !entry.info.identifier.is_empty()
                                            && self
                                                .toplevel_by_identifier
                                                .get(&entry.info.identifier)
                                                == Some(&msg.object_id)
                                        {
                                            self.toplevel_by_identifier
                                                .remove(&entry.info.identifier);
                                        }
                                        if !id.is_empty() {
                                            self.toplevel_by_identifier
                                                .insert(id.clone(), msg.object_id);
                                        }
                                        entry.info.identifier = id;
                                    }
                                    if let Some(title) = entry.pending_title.take() {
                                        entry.info.title = title;
                                    }
                                    if let Some(app_id) = entry.pending_app_id.take() {
                                        entry.info.app_id = app_id;
                                    }
                                    events.push(ShellEvent::ToplevelUpdated(entry.info.clone()));
                                }
                            }
                            ext_foreign_toplevel_handle_v1::Event::Closed => {
                                let identifier = if let Some(entry) =
                                    self.foreign_toplevels.remove(&msg.object_id)
                                {
                                    let id = if !entry.info.identifier.is_empty() {
                                        entry.info.identifier
                                    } else {
                                        entry.pending_identifier.unwrap_or_default()
                                    };
                                    if !id.is_empty()
                                        && self.toplevel_by_identifier.get(&id)
                                            == Some(&msg.object_id)
                                    {
                                        self.toplevel_by_identifier.remove(&id);
                                    }
                                    id
                                } else {
                                    String::new()
                                };
                                self.socket
                                    .send(ext_foreign_toplevel_handle_v1::destroy(msg.object_id));
                                self.objects.remove(&msg.object_id);
                                events.push(ShellEvent::ToplevelClosed {
                                    handle_id: msg.object_id,
                                    identifier,
                                });
                            }
                        }
                    }
                }
                ObjectKind::ImageCopyCaptureSession => {
                    if let Some(evt) =
                        ext_image_copy_capture_session_v1::decode(msg.opcode, &msg.payload)?
                    {
                        match evt {
                            ext_image_copy_capture_session_v1::Event::BufferSize {
                                width,
                                height,
                            } => {
                                let entry = self
                                    .pending_capture_constraints
                                    .entry(msg.object_id)
                                    .or_default();
                                entry.width = width;
                                entry.height = height;
                            }
                            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                                let entry = self
                                    .pending_capture_constraints
                                    .entry(msg.object_id)
                                    .or_default();
                                if !entry.shm_formats.contains(&format) {
                                    entry.shm_formats.push(format);
                                }
                            }
                            ext_image_copy_capture_session_v1::Event::DmabufDevice { device } => {
                                if let Ok(dev) = decode_dev_t(&device) {
                                    let entry = self
                                        .pending_capture_constraints
                                        .entry(msg.object_id)
                                        .or_default();
                                    entry.dmabuf_device = Some(dev);
                                }
                            }
                            ext_image_copy_capture_session_v1::Event::DmabufFormat {
                                format,
                                modifiers,
                            } => {
                                let entry = self
                                    .pending_capture_constraints
                                    .entry(msg.object_id)
                                    .or_default();
                                let mods = if let Some((_, mods)) = entry
                                    .dmabuf_formats
                                    .iter_mut()
                                    .find(|(fmt, _)| *fmt == format)
                                {
                                    mods
                                } else {
                                    entry.dmabuf_formats.push((format, Vec::new()));
                                    &mut entry.dmabuf_formats.last_mut().unwrap().1
                                };
                                for chunk in modifiers.chunks_exact(8) {
                                    let modifier = u64::from_ne_bytes(chunk.try_into().unwrap());
                                    if !mods.contains(&modifier) {
                                        mods.push(modifier);
                                    }
                                }
                            }
                            ext_image_copy_capture_session_v1::Event::Done => {
                                let constraints = self
                                    .pending_capture_constraints
                                    .remove(&msg.object_id)
                                    .unwrap_or_default();
                                events.push(ShellEvent::CaptureConstraints {
                                    session_id: msg.object_id,
                                    constraints,
                                });
                            }
                            ext_image_copy_capture_session_v1::Event::Stopped => {
                                self.pending_capture_constraints.remove(&msg.object_id);
                                events.push(ShellEvent::CaptureSessionStopped {
                                    session_id: msg.object_id,
                                });
                            }
                        }
                    }
                }
                ObjectKind::ImageCopyCaptureCursorSession => {
                    if let Some(evt) =
                        ext_image_copy_capture_cursor_session_v1::decode(msg.opcode, &msg.payload)?
                    {
                        let mapped = match evt {
                            ext_image_copy_capture_cursor_session_v1::Event::Enter => {
                                CursorSessionEvent::Enter { cursor_session_id: msg.object_id }
                            }
                            ext_image_copy_capture_cursor_session_v1::Event::Leave => {
                                CursorSessionEvent::Leave { cursor_session_id: msg.object_id }
                            }
                            ext_image_copy_capture_cursor_session_v1::Event::Position { x, y } => {
                                CursorSessionEvent::Position {
                                    cursor_session_id: msg.object_id,
                                    x,
                                    y,
                                }
                            }
                            ext_image_copy_capture_cursor_session_v1::Event::Hotspot { x, y } => {
                                CursorSessionEvent::Hotspot {
                                    cursor_session_id: msg.object_id,
                                    x,
                                    y,
                                }
                            }
                        };
                        self.cursor_session_events.push(mapped);
                    }
                }
                ObjectKind::ImageCopyCaptureFrame => {
                    if let Some(evt) =
                        ext_image_copy_capture_frame_v1::decode(msg.opcode, &msg.payload)?
                    {
                        match evt {
                            ext_image_copy_capture_frame_v1::Event::Transform { transform } => {
                                self.pending_capture_frame_info
                                    .entry(msg.object_id)
                                    .or_default()
                                    .transform = transform;
                            }
                            ext_image_copy_capture_frame_v1::Event::Damage {
                                x,
                                y,
                                width,
                                height,
                            } => {
                                self.pending_capture_frame_info
                                    .entry(msg.object_id)
                                    .or_default()
                                    .damage
                                    .push(DamageRect { x, y, width, height });
                            }
                            ext_image_copy_capture_frame_v1::Event::PresentationTime {
                                tv_sec_hi,
                                tv_sec_lo,
                                tv_nsec,
                            } => {
                                let secs = ((tv_sec_hi as u64) << 32) | (tv_sec_lo as u64);
                                let ns = secs
                                    .saturating_mul(1_000_000_000)
                                    .saturating_add(tv_nsec as u64);
                                self.pending_capture_frame_info
                                    .entry(msg.object_id)
                                    .or_default()
                                    .presentation_time_ns = Some(ns);
                            }
                            ext_image_copy_capture_frame_v1::Event::Ready => {
                                let info = self
                                    .pending_capture_frame_info
                                    .remove(&msg.object_id)
                                    .unwrap_or_default();
                                self.ready_capture_frame_info.insert(msg.object_id, info);
                                events.push(ShellEvent::CaptureFrameReady {
                                    frame_id: msg.object_id,
                                });
                            }
                            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                                self.pending_capture_frame_info.remove(&msg.object_id);
                                self.ready_capture_frame_info.remove(&msg.object_id);
                                events.push(ShellEvent::CaptureFrameFailed {
                                    frame_id: msg.object_id,
                                    reason,
                                });
                            }
                        }
                    }
                }
                ObjectKind::DataControlDevice => {
                    if let Some(evt) = ext_data_control_device_v1::decode(msg.opcode, &msg.payload)?
                    {
                        match evt {
                            ext_data_control_device_v1::Event::DataOffer { id } => {
                                self.objects.insert(id, ObjectKind::DataControlOffer);
                                self.pending_offer_mimes.insert(id, Vec::new());
                            }
                            ext_data_control_device_v1::Event::Selection { id } => {
                                let mime_types = id
                                    .and_then(|offer_id| self.pending_offer_mimes.remove(&offer_id))
                                    .unwrap_or_default();
                                self.data_control_events
                                    .push(DataControlEvent::Selection { offer_id: id, mime_types });
                            }
                            ext_data_control_device_v1::Event::Finished => {
                                self.data_control_events
                                    .push(DataControlEvent::DeviceFinished);
                            }
                            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                                if let Some(offer_id) = id {
                                    self.destroy_data_control_offer(offer_id);
                                }
                            }
                        }
                    }
                }
                ObjectKind::DataControlOffer => {
                    if let Some(evt) = ext_data_control_offer_v1::decode(msg.opcode, &msg.payload)?
                    {
                        match evt {
                            ext_data_control_offer_v1::Event::Offer { mime_type } => {
                                self.pending_offer_mimes
                                    .entry(msg.object_id)
                                    .or_default()
                                    .push(mime_type);
                            }
                        }
                    }
                }
                ObjectKind::DataControlSource { destroyed } => {
                    if let Some(evt) = ext_data_control_source_v1::decode(
                        msg.opcode,
                        &msg.payload,
                        self.socket.inbound_fds_mut(),
                    )? {
                        match evt {
                            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                                if !destroyed {
                                    self.data_control_events.push(DataControlEvent::SourceSend {
                                        source_id: msg.object_id,
                                        mime_type,
                                        fd,
                                    });
                                } else {
                                    drop(fd);
                                }
                            }
                            ext_data_control_source_v1::Event::Cancelled => {
                                if !destroyed {
                                    self.data_control_events.push(
                                        DataControlEvent::SourceCancelled {
                                            source_id: msg.object_id,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
                ObjectKind::ActivationToken => {
                    if let Some(xdg_activation_token_v1::Event::Done { token }) =
                        xdg_activation_token_v1::decode(msg.opcode, &msg.payload)?
                    {
                        self.completed_activation_tokens
                            .insert(msg.object_id, token);
                    }
                }
                ObjectKind::XdgOutput { wl_output_id } => {
                    if let Some(evt) = zxdg_output_v1::decode(msg.opcode, &msg.payload)? {
                        if let Some(info) = self
                            .outputs
                            .iter_mut()
                            .find(|o| o.wl_output_id == wl_output_id)
                        {
                            match evt {
                                zxdg_output_v1::Event::LogicalSize { width, height } => {
                                    info.logical_width = Some(width);
                                    info.logical_height = Some(height);
                                }
                                zxdg_output_v1::Event::Name { name } => {
                                    if info.name.is_none() {
                                        info.name = Some(name);
                                    }
                                }
                                zxdg_output_v1::Event::Done => {
                                    events.push(ShellEvent::OutputReady(info.clone()));
                                }
                                zxdg_output_v1::Event::LogicalPosition { .. }
                                | zxdg_output_v1::Event::Description { .. } => {}
                            }
                        }
                    }
                }
                ObjectKind::Compositor
                | ObjectKind::CursorShapeManager
                | ObjectKind::CursorShapeDevice
                | ObjectKind::FractionalScaleManager
                | ObjectKind::Viewporter
                | ObjectKind::Viewport
                | ObjectKind::LayerShell
                | ObjectKind::SessionLockManager
                | ObjectKind::IdleInhibitManager
                | ObjectKind::IdleInhibitor
                | ObjectKind::ForeignToplevelCaptureSourceManager
                | ObjectKind::OutputCaptureSourceManager
                | ObjectKind::ImageCaptureSource
                | ObjectKind::ImageCopyCaptureManager
                | ObjectKind::DataControlManager
                | ObjectKind::XdgActivation
                | ObjectKind::XdgOutputManager => {}
            }
        }

        Ok(events)
    }

    fn bind_global(&mut self, registry_id: u32, name: u32, interface: &str, version: u32) {
        match interface {
            proto::wl_compositor::INTERFACE if self.compositor_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(4);
                self.objects.insert(id, ObjectKind::Compositor);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.compositor_id = Some(id);
            }
            wl_shm::INTERFACE if self.shm_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::Shm);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.shm_id = Some(id);
            }
            wl_output::INTERFACE => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(4);
                self.objects.insert(id, ObjectKind::Output);
                self.output_versions.insert(id, bind_ver);
                self.outputs.push(OutputInfo {
                    global_name: name,
                    wl_output_id: id,
                    name: None,
                    width: 0,
                    height: 0,
                    scale: 1,
                    logical_width: None,
                    logical_height: None,
                });
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.ensure_xdg_output(id);
            }
            zxdg_output_manager_v1::INTERFACE if self.xdg_output_manager_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(3);
                self.objects.insert(id, ObjectKind::XdgOutputManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.xdg_output_manager_id = Some(id);
                let wl_output_ids: Vec<u32> = self.outputs.iter().map(|o| o.wl_output_id).collect();
                for wl_output_id in wl_output_ids {
                    self.ensure_xdg_output(wl_output_id);
                }
            }
            wl_seat::INTERFACE if self.seat_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(5);
                self.objects.insert(id, ObjectKind::Seat);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.seat_id = Some(id);
            }
            wp_cursor_shape_manager_v1::INTERFACE if self.cursor_shape_manager_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::CursorShapeManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.cursor_shape_manager_id = Some(id);
                if let (Some(ptr_id), None) = (self.pointer_id, self.cursor_shape_device_id) {
                    let dev_id = self.socket.alloc_id();
                    self.objects.insert(dev_id, ObjectKind::CursorShapeDevice);
                    self.socket
                        .send(wp_cursor_shape_manager_v1::get_pointer(id, dev_id, ptr_id));
                    self.cursor_shape_device_id = Some(dev_id);
                }
            }
            wp_fractional_scale_manager_v1::INTERFACE
                if self.fractional_scale_manager_id.is_none() =>
            {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::FractionalScaleManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.fractional_scale_manager_id = Some(id);
            }
            wp_viewporter::INTERFACE if self.viewporter_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::Viewporter);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.viewporter_id = Some(id);
            }
            zwlr_layer_shell_v1::INTERFACE if self.layer_shell_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(4);
                self.objects.insert(id, ObjectKind::LayerShell);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.layer_shell_id = Some(id);
                self.layer_shell_version = bind_ver;
            }
            xdg_wm_base::INTERFACE if self.xdg_wm_base_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(6);
                self.objects.insert(id, ObjectKind::XdgWmBase);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.xdg_wm_base_id = Some(id);
            }
            ext_session_lock_manager_v1::INTERFACE if self.session_lock_manager_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::SessionLockManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.session_lock_manager_id = Some(id);
            }
            zwp_idle_inhibit_manager_v1::INTERFACE if self.idle_inhibit_manager_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::IdleInhibitManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.idle_inhibit_manager_id = Some(id);
            }
            zwp_linux_dmabuf_v1::INTERFACE if self.dmabuf_id.is_none() && version >= 4 => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(6);
                self.objects.insert(id, ObjectKind::LinuxDmabuf);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.dmabuf_id = Some(id);

                let fb_id = self.socket.alloc_id();
                self.objects.insert(fb_id, ObjectKind::LinuxDmabufFeedback);
                self.socket
                    .send(zwp_linux_dmabuf_v1::get_default_feedback(id, fb_id));
                self.dmabuf_feedback_id = Some(fb_id);
            }
            ext_foreign_toplevel_list_v1::INTERFACE if self.foreign_toplevel_list_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::ForeignToplevelList);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.foreign_toplevel_list_id = Some(id);
            }
            ext_foreign_toplevel_image_capture_source_manager_v1::INTERFACE
                if self.foreign_toplevel_source_manager_id.is_none() =>
            {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects
                    .insert(id, ObjectKind::ForeignToplevelCaptureSourceManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.foreign_toplevel_source_manager_id = Some(id);
            }
            ext_output_image_capture_source_manager_v1::INTERFACE
                if self.output_capture_source_manager_id.is_none() =>
            {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects
                    .insert(id, ObjectKind::OutputCaptureSourceManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.output_capture_source_manager_id = Some(id);
            }
            ext_image_copy_capture_manager_v1::INTERFACE
                if self.image_copy_capture_manager_id.is_none() =>
            {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::ImageCopyCaptureManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.image_copy_capture_manager_id = Some(id);
            }
            ext_data_control_manager_v1::INTERFACE if self.data_control_manager_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::DataControlManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.data_control_manager_id = Some(id);
            }
            xdg_activation_v1::INTERFACE if self.xdg_activation_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::XdgActivation);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.xdg_activation_id = Some(id);
            }
            _ => {}
        }
    }

    fn handle_seat_capabilities(&mut self, seat_id: u32, caps: SeatCapabilities) {
        if caps.contains(SeatCapabilities::POINTER) && self.pointer_id.is_none() {
            let ptr_id = self.socket.alloc_id();
            self.objects.insert(ptr_id, ObjectKind::Pointer);
            self.socket.send(wl_seat::get_pointer(seat_id, ptr_id));
            self.pointer_id = Some(ptr_id);

            if let (Some(mgr_id), None) =
                (self.cursor_shape_manager_id, self.cursor_shape_device_id)
            {
                let dev_id = self.socket.alloc_id();
                self.objects.insert(dev_id, ObjectKind::CursorShapeDevice);
                self.socket
                    .send(wp_cursor_shape_manager_v1::get_pointer(mgr_id, dev_id, ptr_id));
                self.cursor_shape_device_id = Some(dev_id);
            }
        }

        if caps.contains(SeatCapabilities::KEYBOARD) && self.keyboard_id.is_none() {
            let kb_id = self.socket.alloc_id();
            self.objects.insert(kb_id, ObjectKind::Keyboard);
            self.socket.send(wl_seat::get_keyboard(seat_id, kb_id));
            self.keyboard_id = Some(kb_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::wayland::wire::{MsgBuilder, MsgReader},
        nix::sys::memfd::{memfd_create, MFdFlags},
        std::{ffi::CStr, os::unix::net::UnixStream},
    };

    fn send_evt(server: &mut WaylandSocket, msg: crate::wayland::wire::EncodedMessage) {
        server.send(msg);
        server.flush().unwrap();
    }

    fn evt_global(
        registry_id: u32,
        name: u32,
        iface: &str,
        version: u32,
    ) -> crate::wayland::wire::EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(name).str(iface).u32(version);
        b.finish(registry_id, wl_registry::evt::GLOBAL)
    }

    fn evt_callback_done(cb_id: u32) -> crate::wayland::wire::EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(0);
        b.finish(cb_id, wl_callback::evt::DONE)
    }

    #[test]
    fn client_two_roundtrip_startup_handles_non_xkb_keymap_unknown_opcode_and_zero_scale() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            // Wait for get_registry + sync #1
            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        let mut r = MsgReader::new(&m.payload);
                        registry_id = Some(r.u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        let mut r = MsgReader::new(&m.payload);
                        sync1_id = Some(r.u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            // Advertise globals
            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_output", 4));
            send_evt(&mut server, evt_global(registry_id, 4, "wl_seat", 5));
            send_evt(&mut server, evt_global(registry_id, 5, "wp_viewporter", 1));
            send_evt(&mut server, evt_global(registry_id, 6, "wp_fractional_scale_manager_v1", 1));
            send_evt(&mut server, evt_global(registry_id, 7, "zwlr_layer_shell_v1", 4));
            send_evt(&mut server, evt_callback_done(sync1_id));

            // Read binds + sync #2
            let mut output_id = None;
            let mut seat_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || output_id.is_none() || seat_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_output" {
                            output_id = Some(new_id);
                        } else if iface == "wl_seat" {
                            seat_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        let mut r = MsgReader::new(&m.payload);
                        sync2_id = Some(r.u32().unwrap());
                    }
                }
            }
            let output_id = output_id.unwrap();
            let seat_id = seat_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            // Send output v4 metadata + seat capabilities
            let mut m = MsgBuilder::new();
            m.u32(proto::OutputModeFlags::CURRENT.bits())
                .i32(1920)
                .i32(1080)
                .i32(60000);
            send_evt(&mut server, m.finish(output_id, wl_output::evt::MODE));

            let mut m = MsgBuilder::new();
            m.str("eDP-1");
            send_evt(&mut server, m.finish(output_id, wl_output::evt::NAME));

            send_evt(&mut server, MsgBuilder::new().finish(output_id, wl_output::evt::DONE));

            let mut m = MsgBuilder::new();
            m.u32(SeatCapabilities::KEYBOARD.bits());
            send_evt(&mut server, m.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id));

            // Wait for wl_seat.get_keyboard
            let mut kb_id = None;
            while kb_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == seat_id && m.opcode == wl_seat::req::GET_KEYBOARD {
                        let mut r = MsgReader::new(&m.payload);
                        kb_id = Some(r.u32().unwrap());
                    }
                }
            }
            let kb_id = kb_id.unwrap();

            // Send NO_KEYMAP (format = 0) WITH an fd, followed by a key event, plus an unknown opcode on kb_id.
            let dummy_fd = memfd_create(
                CStr::from_bytes_with_nul(b"nokeymap\0").unwrap(),
                MFdFlags::MFD_CLOEXEC,
            )
            .unwrap();
            let mut km = MsgBuilder::new();
            km.u32(wl_keyboard::KEYMAP_FORMAT_NO_KEYMAP);
            km.fd(&dummy_fd).unwrap();
            km.u32(0);
            send_evt(&mut server, km.finish(kb_id, wl_keyboard::evt::KEYMAP));

            let mut key = MsgBuilder::new();
            key.u32(1).u32(10).u32(30).u32(wl_keyboard::KEY_PRESSED);
            send_evt(&mut server, key.finish(kb_id, wl_keyboard::evt::KEY));

            // Unknown opcode 99 on known object kb_id must be ignored cleanly.
            send_evt(&mut server, MsgBuilder::new().finish(kb_id, 99));

            server
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        assert_eq!(client.outputs().len(), 1);
        assert_eq!(client.outputs()[0].name.as_deref(), Some("eDP-1"));
        assert_eq!(client.outputs()[0].width, 1920);
        assert_eq!(client.outputs()[0].height, 1080);

        let ids = client
            .create_layer_surface(
                Some(client.outputs()[0].wl_output_id),
                zwlr_layer_shell_v1::LAYER_TOP,
                "tema-shell-bar",
                0,
                38,
                Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                38,
                zwlr_layer_surface_v1::KB_ON_DEMAND,
            )
            .unwrap();

        // Defensive note 3: scale_120 == 0 must clamp physical (w, h) to >= 1.
        let buf = client
            .ack_and_present_solid(&ids, Some(1), 1920, 38, 0, Rgba::rgb(0x14, 0x19, 0x23))
            .unwrap();
        assert_eq!(buf.width, 1);
        assert_eq!(buf.height, 1);

        client.flush().unwrap();

        let _server = server_thread.join().unwrap();
        let events = client.dispatch_pending().unwrap();
        assert!(client.socket.inbound_fds_mut().is_empty());
        assert!(events
            .iter()
            .any(|e| matches!(e, ShellEvent::Key { pressed: true, .. })));
    }

    #[test]
    fn client_decodes_v4_and_v6_dmabuf_feedback_tables() {
        use {
            nix::fcntl::{fcntl, FcntlArg, SealFlag},
            std::{fs::File, io::Write},
        };

        fn build_sealed_format_table(entries: &[(u32, u64)]) -> (OwnedFd, u32) {
            let fd = memfd_create(
                CStr::from_bytes_with_nul(b"dmabuf-fmt-tbl\0").unwrap(),
                MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
            )
            .unwrap();
            let mut bytes = Vec::with_capacity(entries.len() * 16);
            for &(fourcc, modifier) in entries {
                bytes.extend_from_slice(&fourcc.to_ne_bytes());
                bytes.extend_from_slice(&0u32.to_ne_bytes());
                bytes.extend_from_slice(&modifier.to_ne_bytes());
            }
            let size = u32::try_from(bytes.len()).unwrap();
            let mut file = File::from(fd);
            file.write_all(&bytes).unwrap();
            let fd = OwnedFd::from(file);
            fcntl(
                &fd,
                FcntlArg::F_ADD_SEALS(
                    SealFlag::F_SEAL_SHRINK | SealFlag::F_SEAL_GROW | SealFlag::F_SEAL_WRITE,
                ),
            )
            .unwrap();
            (fd, size)
        }

        fn indices_bytes(indices: &[u16]) -> Vec<u8> {
            let mut out = Vec::with_capacity(indices.len() * 2);
            for &i in indices {
                out.extend_from_slice(&i.to_ne_bytes());
            }
            out
        }

        let entries = [
            (proto::DRM_FORMAT_ARGB8888, 0x0200_0000_0000_0001u64),
            (proto::DRM_FORMAT_ARGB8888, proto::DRM_FORMAT_MOD_LINEAR),
            (proto::DRM_FORMAT_XRGB8888, proto::DRM_FORMAT_MOD_LINEAR),
            (proto::DRM_FORMAT_ARGB8888, 0x0100_0000_0000_0002u64),
        ];

        let dev_main: libc::dev_t = 0xE280;
        let dev_scanout: libc::dev_t = 0xE200;
        let dev_sampling: libc::dev_t = 0xE281;

        // 1. Test v4 feedback (with main_device) and v6 feedback (scanout first, sampling second,
        //    without main_device, and omitting format_table on the second round).
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "zwlr_layer_shell_v1", 4));
            send_evt(&mut server, evt_global(registry_id, 4, "wp_viewporter", 1));
            send_evt(&mut server, evt_global(registry_id, 5, "zwp_linux_dmabuf_v1", 6));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut dmabuf_id = None;
            let mut feedback_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || dmabuf_id.is_none() || feedback_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let bind_ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "zwp_linux_dmabuf_v1" {
                            assert_eq!(bind_ver, 6);
                            dmabuf_id = Some(new_id);
                        }
                    } else if Some(m.object_id) == dmabuf_id
                        && m.opcode == zwp_linux_dmabuf_v1::req::GET_DEFAULT_FEEDBACK
                    {
                        feedback_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let feedback_id = feedback_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            // Round 1 (v4-style): format_table + main_device + one tranche + done.
            let (table_fd, table_size) = build_sealed_format_table(&entries);
            let mut m = MsgBuilder::new();
            m.fd(&table_fd).unwrap();
            m.u32(table_size);
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::FORMAT_TABLE),
            );

            let mut m = MsgBuilder::new();
            m.array(&dev_main.to_ne_bytes());
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::MAIN_DEVICE),
            );

            let mut m = MsgBuilder::new();
            m.array(&dev_main.to_ne_bytes());
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_TARGET_DEVICE),
            );

            let mut m = MsgBuilder::new();
            m.u32(zwp_linux_dmabuf_feedback_v1::TRANCHE_FLAG_SCANOUT);
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FLAGS),
            );

            let mut m = MsgBuilder::new();
            m.array(&indices_bytes(&[0, 2]));
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FORMATS),
            );

            send_evt(
                &mut server,
                MsgBuilder::new()
                    .finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_DONE),
            );
            send_evt(
                &mut server,
                MsgBuilder::new().finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::DONE),
            );
            send_evt(&mut server, evt_callback_done(sync2_id));

            // Wait until client creates a surface (so v4 round is guaranteed to be observed first),
            // then send Round 2 (v6-style): NO format_table (reuses persistent table), NO main_device,
            // scanout tranche first, sampling tranche second.
            let mut got_create_surface = false;
            while !got_create_surface {
                for m in server.read_messages().unwrap() {
                    if m.opcode == proto::wl_compositor::req::CREATE_SURFACE {
                        got_create_surface = true;
                    }
                }
            }

            let mut m = MsgBuilder::new();
            m.array(&dev_scanout.to_ne_bytes());
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_TARGET_DEVICE),
            );
            let mut m = MsgBuilder::new();
            m.u32(zwp_linux_dmabuf_feedback_v1::TRANCHE_FLAG_SCANOUT);
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FLAGS),
            );
            let mut m = MsgBuilder::new();
            m.array(&indices_bytes(&[3]));
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FORMATS),
            );
            send_evt(
                &mut server,
                MsgBuilder::new()
                    .finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_DONE),
            );

            let mut m = MsgBuilder::new();
            m.array(&dev_sampling.to_ne_bytes());
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_TARGET_DEVICE),
            );
            let mut m = MsgBuilder::new();
            m.u32(zwp_linux_dmabuf_feedback_v1::TRANCHE_FLAG_SAMPLING);
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FLAGS),
            );
            let mut m = MsgBuilder::new();
            m.array(&indices_bytes(&[0, 1, 0, 2]));
            send_evt(
                &mut server,
                m.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FORMATS),
            );
            send_evt(
                &mut server,
                MsgBuilder::new()
                    .finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_DONE),
            );
            send_evt(
                &mut server,
                MsgBuilder::new().finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::DONE),
            );

            server
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();

        // Check v4 round received during connect()
        let v4_fb = client.dmabuf_feedback().unwrap();
        assert_eq!(v4_fb.main_device, Some(dev_main));
        assert_eq!(v4_fb.render_device(), Some(dev_main));
        assert_eq!(v4_fb.modifiers_for(proto::DRM_FORMAT_ARGB8888), vec![0x0200_0000_0000_0001]);

        let ids = client
            .create_layer_surface(
                None,
                zwlr_layer_shell_v1::LAYER_TOP,
                "tema-shell-bar",
                0,
                38,
                Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                38,
                zwlr_layer_surface_v1::KB_NONE,
            )
            .unwrap();
        client.flush().unwrap();

        let mut server = server_thread.join().unwrap();

        // Dispatch v6 round (sent after create_surface)
        client.dispatch_pending().unwrap();
        let v6_fb = client.dmabuf_feedback().unwrap();
        assert_eq!(v6_fb.main_device, None);
        assert_eq!(v6_fb.tranches.len(), 2);
        assert_eq!(v6_fb.render_device(), Some(dev_sampling));
        assert_eq!(
            v6_fb.modifiers_for(proto::DRM_FORMAT_ARGB8888),
            vec![0x0200_0000_0000_0001, proto::DRM_FORMAT_MOD_LINEAR, 0x0100_0000_0000_0002,]
        );

        // Verify import_dmabuf_buffer & present_buffer wire output
        let plane_fd = memfd_create(
            CStr::from_bytes_with_nul(b"dmabuf-plane\0").unwrap(),
            MFdFlags::MFD_CLOEXEC,
        )
        .unwrap();
        let buf_id = client
            .import_dmabuf_buffer(
                1920,
                38,
                proto::DRM_FORMAT_ARGB8888,
                proto::DRM_FORMAT_MOD_LINEAR,
                &[DmabufPlaneDesc { fd: plane_fd, offset: 0, stride: 1920 * 4 }],
            )
            .unwrap();
        client.present_buffer(&ids, Some(77), buf_id, 1280, 25, 1920, 38);
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs
            .iter()
            .any(|m| m.opcode == zwp_linux_buffer_params_v1::req::CREATE_IMMED));
        assert!(msgs
            .iter()
            .any(|m| m.object_id == ids.surface_id && m.opcode == wl_surface::req::COMMIT));

        // Out-of-bounds u16 index in tranche_formats must return Err without panicking.
        let feedback_id = client.dmabuf_feedback_id.unwrap();
        let mut oob = MsgBuilder::new();
        oob.array(&indices_bytes(&[999]));
        send_evt(
            &mut server,
            oob.finish(feedback_id, zwp_linux_dmabuf_feedback_v1::evt::TRANCHE_FORMATS),
        );
        assert!(client.dispatch_pending().is_err());

        // Safety checks: truncated format_table fd and invalid dev_t length must fail cleanly.
        let trunc_fd = memfd_create(
            CStr::from_bytes_with_nul(b"dmabuf-trunc\0").unwrap(),
            MFdFlags::MFD_CLOEXEC,
        )
        .unwrap();
        assert!(decode_dmabuf_format_table(trunc_fd, 16).is_err());
        assert!(decode_dev_t(&[1, 2, 3]).is_err());
    }

    #[test]
    fn client_input_region_margins_and_destroy_layer_surface() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_seat", 5));
            send_evt(&mut server, evt_global(registry_id, 4, "wp_viewporter", 1));
            send_evt(&mut server, evt_global(registry_id, 5, "wp_fractional_scale_manager_v1", 1));
            send_evt(&mut server, evt_global(registry_id, 6, "zwlr_layer_shell_v1", 4));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut compositor_id = None;
            let mut seat_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || compositor_id.is_none() || seat_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_compositor" {
                            compositor_id = Some(new_id);
                        } else if iface == "wl_seat" {
                            seat_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let compositor_id = compositor_id.unwrap();
            let seat_id = seat_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            let mut m = MsgBuilder::new();
            m.u32(SeatCapabilities::POINTER.bits());
            send_evt(&mut server, m.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id));

            (server, compositor_id, seat_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, compositor_id, seat_id) = server_thread.join().unwrap();

        let ids = client
            .create_layer_surface(
                None,
                zwlr_layer_shell_v1::LAYER_OVERLAY,
                "tema-shell-backdrop",
                0,
                0,
                Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                -1,
                zwlr_layer_surface_v1::KB_ON_DEMAND,
            )
            .unwrap();
        assert!(ids.viewport_id.is_some());
        assert!(ids.fractional_scale_id.is_some());
        client.flush().unwrap();
        let initial_msgs = server.read_messages().unwrap();
        let ptr_id = initial_msgs
            .iter()
            .find(|m| m.object_id == seat_id && m.opcode == wl_seat::req::GET_POINTER)
            .map(|m| MsgReader::new(&m.payload).u32().unwrap())
            .unwrap();

        // Simulate pointer enter on this surface to verify destroy_layer_surface clears pointer_surface_id.
        let mut enter = MsgBuilder::new();
        enter.u32(10).u32(ids.surface_id).i32(0).i32(0);
        send_evt(&mut server, enter.finish(ptr_id, wl_pointer::evt::ENTER));
        client.dispatch_pending().unwrap();
        assert_eq!(client.pointer_surface_id, Some(ids.surface_id));

        // 1. Empty input region (click-through)
        client.set_input_region(ids.surface_id, &[]);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].object_id, compositor_id);
        assert_eq!(msgs[0].opcode, proto::wl_compositor::req::CREATE_REGION);
        let region_empty = MsgReader::new(&msgs[0].payload).u32().unwrap();
        assert_eq!(msgs[1].object_id, ids.surface_id);
        assert_eq!(msgs[1].opcode, wl_surface::req::SET_INPUT_REGION);
        assert_eq!(MsgReader::new(&msgs[1].payload).u32().unwrap(), region_empty);
        assert_eq!(msgs[2].object_id, region_empty);
        assert_eq!(msgs[2].opcode, proto::wl_region::req::DESTROY);

        // 2. Non-empty input region
        client.set_input_region(ids.surface_id, &[(10, 20, 100, 40), (150, 0, 50, 30)]);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0].object_id, compositor_id);
        assert_eq!(msgs[0].opcode, proto::wl_compositor::req::CREATE_REGION);
        let region_rects = MsgReader::new(&msgs[0].payload).u32().unwrap();
        assert_eq!(msgs[1].object_id, region_rects);
        assert_eq!(msgs[1].opcode, proto::wl_region::req::ADD);
        let mut r1 = MsgReader::new(&msgs[1].payload);
        assert_eq!(
            (r1.i32().unwrap(), r1.i32().unwrap(), r1.i32().unwrap(), r1.i32().unwrap()),
            (10, 20, 100, 40)
        );
        assert_eq!(msgs[2].object_id, region_rects);
        assert_eq!(msgs[2].opcode, proto::wl_region::req::ADD);
        let mut r2 = MsgReader::new(&msgs[2].payload);
        assert_eq!(
            (r2.i32().unwrap(), r2.i32().unwrap(), r2.i32().unwrap(), r2.i32().unwrap()),
            (150, 0, 50, 30)
        );
        assert_eq!(msgs[3].object_id, ids.surface_id);
        assert_eq!(msgs[3].opcode, wl_surface::req::SET_INPUT_REGION);
        assert_eq!(MsgReader::new(&msgs[3].payload).u32().unwrap(), region_rects);
        assert_eq!(msgs[4].object_id, region_rects);
        assert_eq!(msgs[4].opcode, proto::wl_region::req::DESTROY);

        // 3. Layer margins
        client.set_layer_margins(ids.layer_surface_id, 8, 12, 4, 16);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].object_id, ids.layer_surface_id);
        assert_eq!(msgs[0].opcode, zwlr_layer_surface_v1::req::SET_MARGIN);
        let mut rm = MsgReader::new(&msgs[0].payload);
        assert_eq!(
            (rm.i32().unwrap(), rm.i32().unwrap(), rm.i32().unwrap(), rm.i32().unwrap()),
            (8, 12, 4, 16)
        );

        // 4. Solid SHM buffer
        let shm_buf = client
            .create_solid_shm_buffer(4, 4, Rgba::new(0x10, 0x20, 0x30, 0x00))
            .unwrap();
        assert_eq!(shm_buf.width, 4);
        assert_eq!(shm_buf.height, 4);
        assert!(!shm_buf.busy);
        assert_eq!(client.objects.get(&shm_buf.buffer_id), Some(&ObjectKind::Buffer));
        client.present_buffer(&ids, None, shm_buf.buffer_id, 4, 4, 4, 4);
        client.destroy_buffer(shm_buf.buffer_id);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| m.opcode == wl_shm::req::CREATE_POOL));
        assert!(msgs
            .iter()
            .any(|m| m.object_id == ids.surface_id && m.opcode == wl_surface::req::ATTACH));
        assert!(msgs
            .iter()
            .any(|m| m.object_id == shm_buf.buffer_id && m.opcode == wl_buffer::req::DESTROY));

        // 5. Destroy layer surface in exact order: viewport -> fractional_scale -> layer_surface -> surface
        let vp_id = ids.viewport_id.unwrap();
        let fs_id = ids.fractional_scale_id.unwrap();
        client.destroy_layer_surface(&ids);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!((msgs[0].object_id, msgs[0].opcode), (vp_id, wp_viewport::req::DESTROY));
        assert_eq!(
            (msgs[1].object_id, msgs[1].opcode),
            (fs_id, wp_fractional_scale_v1::req::DESTROY)
        );
        assert_eq!(
            (msgs[2].object_id, msgs[2].opcode),
            (ids.layer_surface_id, zwlr_layer_surface_v1::req::DESTROY)
        );
        assert_eq!((msgs[3].object_id, msgs[3].opcode), (ids.surface_id, wl_surface::req::DESTROY));

        assert!(!client.objects.contains_key(&vp_id));
        assert!(!client.objects.contains_key(&fs_id));
        assert!(!client.objects.contains_key(&ids.layer_surface_id));
        assert!(!client.objects.contains_key(&ids.surface_id));
        assert_eq!(client.pointer_surface_id, None);
    }

    #[test]
    fn client_decodes_wl_pointer_axis_event() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_seat", 5));
            send_evt(&mut server, evt_global(registry_id, 4, "zwlr_layer_shell_v1", 4));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut seat_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || seat_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_seat" {
                            seat_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let seat_id = seat_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            let mut m = MsgBuilder::new();
            m.u32(SeatCapabilities::POINTER.bits());
            send_evt(&mut server, m.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id));

            (server, seat_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, seat_id) = server_thread.join().unwrap();

        let ids = client
            .create_layer_surface(
                None,
                zwlr_layer_shell_v1::LAYER_TOP,
                "tema-shell-bar",
                0,
                32,
                Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
                32,
                zwlr_layer_surface_v1::KB_NONE,
            )
            .unwrap();
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        let ptr_id = msgs
            .iter()
            .find(|m| m.object_id == seat_id && m.opcode == wl_seat::req::GET_POINTER)
            .map(|m| MsgReader::new(&m.payload).u32().unwrap())
            .unwrap();

        // Axis without an entered surface should not emit PointerAxis.
        let mut axis_before = MsgBuilder::new();
        axis_before
            .u32(1)
            .u32(wl_pointer::AXIS_VERTICAL_SCROLL)
            .fixed(3840);
        send_evt(&mut server, axis_before.finish(ptr_id, wl_pointer::evt::AXIS));
        let events = client.dispatch_pending().unwrap();
        assert!(!events
            .iter()
            .any(|e| matches!(e, ShellEvent::PointerAxis { .. })));

        // Enter surface, then emit vertical scroll axis event.
        let mut enter = MsgBuilder::new();
        enter.u32(10).u32(ids.surface_id).fixed(0).fixed(0);
        send_evt(&mut server, enter.finish(ptr_id, wl_pointer::evt::ENTER));

        let mut axis = MsgBuilder::new();
        axis.u32(20)
            .u32(wl_pointer::AXIS_VERTICAL_SCROLL)
            .fixed(-3840); // -15.0 in 24.8 fixed
        send_evt(&mut server, axis.finish(ptr_id, wl_pointer::evt::AXIS));
        send_evt(&mut server, MsgBuilder::new().finish(ptr_id, wl_pointer::evt::FRAME));

        let events = client.dispatch_pending().unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::PointerAxis { surface_id, axis, value }
                if *surface_id == ids.surface_id
                    && *axis == wl_pointer::AXIS_VERTICAL_SCROLL
                    && (*value - (-15.0)).abs() < f64::EPSILON
        )));
    }

    #[test]
    fn client_tracks_last_pointer_button_serial_on_press_only() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_seat", 5));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut seat_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || seat_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_seat" {
                            seat_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let seat_id = seat_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            let mut m = MsgBuilder::new();
            m.u32(SeatCapabilities::POINTER.bits());
            send_evt(&mut server, m.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id));

            (server, seat_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, seat_id) = server_thread.join().unwrap();
        assert_eq!(client.last_pointer_button_serial(), None);

        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        let ptr_id = msgs
            .iter()
            .find(|m| m.object_id == seat_id && m.opcode == wl_seat::req::GET_POINTER)
            .map(|m| MsgReader::new(&m.payload).u32().unwrap())
            .unwrap();

        let mut press = MsgBuilder::new();
        press
            .u32(42)
            .u32(100)
            .u32(wl_pointer::BTN_LEFT)
            .u32(wl_pointer::BUTTON_PRESSED);
        send_evt(&mut server, press.finish(ptr_id, wl_pointer::evt::BUTTON));
        let _ = client.dispatch_pending().unwrap();
        assert_eq!(client.last_pointer_button_serial(), Some(42));

        let mut release = MsgBuilder::new();
        release
            .u32(43)
            .u32(110)
            .u32(wl_pointer::BTN_LEFT)
            .u32(wl_pointer::BUTTON_RELEASED);
        send_evt(&mut server, release.finish(ptr_id, wl_pointer::evt::BUTTON));
        let _ = client.dispatch_pending().unwrap();
        assert_eq!(client.last_pointer_button_serial(), Some(42));
    }

    #[test]
    fn client_lock_session_creates_surface_without_early_commit_handles_configure_and_unlocks() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_output", 4));
            send_evt(&mut server, evt_global(registry_id, 4, "wp_viewporter", 1));
            send_evt(&mut server, evt_global(registry_id, 5, "wp_fractional_scale_manager_v1", 1));
            send_evt(&mut server, evt_global(registry_id, 6, "zwlr_layer_shell_v1", 4));
            send_evt(&mut server, evt_global(registry_id, 7, "ext_session_lock_manager_v1", 1));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut output_id = None;
            let mut lock_mgr_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || output_id.is_none() || lock_mgr_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_output" {
                            output_id = Some(new_id);
                        } else if iface == "ext_session_lock_manager_v1" {
                            lock_mgr_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let output_id = output_id.unwrap();
            let lock_mgr_id = lock_mgr_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            let mut m = MsgBuilder::new();
            m.u32(proto::OutputModeFlags::CURRENT.bits())
                .i32(1920)
                .i32(1080)
                .i32(60000);
            send_evt(&mut server, m.finish(output_id, wl_output::evt::MODE));
            send_evt(&mut server, MsgBuilder::new().finish(output_id, wl_output::evt::DONE));
            send_evt(&mut server, evt_callback_done(sync2_id));

            (server, lock_mgr_id, output_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, lock_mgr_id, output_id) = server_thread.join().unwrap();

        let lock_id = client.lock_session().unwrap();
        let ids = client.create_lock_surface(lock_id, output_id).unwrap();
        assert_eq!(ids.output_id, output_id);
        assert!(ids.viewport_id.is_some());
        assert!(ids.fractional_scale_id.is_some());
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == lock_mgr_id
                && m.opcode == ext_session_lock_manager_v1::req::LOCK
                && MsgReader::new(&m.payload).u32().unwrap() == lock_id
        }));
        assert!(msgs.iter().any(|m| {
            if m.object_id != lock_id || m.opcode != ext_session_lock_v1::req::GET_LOCK_SURFACE {
                return false;
            }
            let mut r = MsgReader::new(&m.payload);
            r.u32().unwrap() == ids.lock_surface_id
                && r.u32().unwrap() == ids.surface_id
                && r.u32().unwrap() == output_id
        }));
        // Critical: NO premature wl_surface::commit before first ack_configure.
        assert!(!msgs
            .iter()
            .any(|m| m.object_id == ids.surface_id && m.opcode == wl_surface::req::COMMIT));

        // Server sends configure + locked.
        let mut cfg = MsgBuilder::new();
        cfg.u32(42).u32(1920).u32(1080);
        send_evt(
            &mut server,
            cfg.finish(ids.lock_surface_id, ext_session_lock_surface_v1::evt::CONFIGURE),
        );
        send_evt(&mut server, MsgBuilder::new().finish(lock_id, ext_session_lock_v1::evt::LOCKED));

        let events = client.dispatch_pending().unwrap();
        assert!(events.contains(&ShellEvent::LockSurfaceConfigured {
            surface_id: ids.surface_id,
            serial: 42,
            width: 1920,
            height: 1080,
        }));
        assert!(events.contains(&ShellEvent::SessionLocked));

        // Acknowledge configure and present a solid frame.
        let buf = client
            .ack_and_present_lock_solid(
                &ids,
                Some(42),
                1920,
                1080,
                120,
                Rgba::rgb(0x10, 0x15, 0x20),
            )
            .unwrap();
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == ids.lock_surface_id
                && m.opcode == ext_session_lock_surface_v1::req::ACK_CONFIGURE
                && MsgReader::new(&m.payload).u32().unwrap() == 42
        }));
        assert!(msgs
            .iter()
            .any(|m| m.object_id == ids.surface_id && m.opcode == wl_surface::req::ATTACH));
        assert!(msgs
            .iter()
            .any(|m| m.object_id == ids.surface_id && m.opcode == wl_surface::req::COMMIT));

        // Destroy buffer, lock surface, unlock_and_destroy, then roundtrip_sync.
        client.destroy_buffer(buf.buffer_id);
        client.destroy_lock_surface(&ids);
        client.unlock_and_destroy_lock(lock_id);

        let sync_responder = std::thread::spawn(move || {
            let mut sync_cb = None;
            let mut saw_unlock = false;
            while sync_cb.is_none() || !saw_unlock {
                for m in server.read_messages().unwrap() {
                    if m.object_id == lock_id
                        && m.opcode == ext_session_lock_v1::req::UNLOCK_AND_DESTROY
                    {
                        saw_unlock = true;
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync_cb = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            send_evt(&mut server, evt_callback_done(sync_cb.unwrap()));
            server
        });

        client.roundtrip_sync().unwrap();
        let _server = sync_responder.join().unwrap();

        assert!(!client.objects.contains_key(&ids.lock_surface_id));
        assert!(!client.objects.contains_key(&ids.surface_id));
        assert!(!client.objects.contains_key(&lock_id));
    }

    #[test]
    fn client_tracks_foreign_toplevel_identifier_and_capture_session() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_handle_id: u32 = 0xff00_0001;
        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "zwlr_layer_shell_v1", 4));
            send_evt(&mut server, evt_global(registry_id, 4, "ext_foreign_toplevel_list_v1", 1));
            send_evt(
                &mut server,
                evt_global(
                    registry_id,
                    5,
                    "ext_foreign_toplevel_image_capture_source_manager_v1",
                    1,
                ),
            );
            send_evt(
                &mut server,
                evt_global(registry_id, 6, "ext_image_copy_capture_manager_v1", 1),
            );
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut list_id = None;
            let mut src_mgr_id = None;
            let mut cap_mgr_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none()
                || list_id.is_none()
                || src_mgr_id.is_none()
                || cap_mgr_id.is_none()
            {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == ext_foreign_toplevel_list_v1::INTERFACE {
                            list_id = Some(new_id);
                        } else if iface
                            == ext_foreign_toplevel_image_capture_source_manager_v1::INTERFACE
                        {
                            src_mgr_id = Some(new_id);
                        } else if iface == ext_image_copy_capture_manager_v1::INTERFACE {
                            cap_mgr_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let list_id = list_id.unwrap();
            let src_mgr_id = src_mgr_id.unwrap();
            let cap_mgr_id = cap_mgr_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            // Announce initial toplevel during connect roundtrip 2 so we verify it's retained!
            let mut b = MsgBuilder::new();
            b.u32(server_handle_id);
            send_evt(&mut server, b.finish(list_id, ext_foreign_toplevel_list_v1::evt::TOPLEVEL));
            let mut b = MsgBuilder::new();
            b.str("win-initial");
            send_evt(
                &mut server,
                b.finish(server_handle_id, ext_foreign_toplevel_handle_v1::evt::IDENTIFIER),
            );
            let mut b = MsgBuilder::new();
            b.str("Terminal");
            send_evt(
                &mut server,
                b.finish(server_handle_id, ext_foreign_toplevel_handle_v1::evt::TITLE),
            );
            let mut b = MsgBuilder::new();
            b.str("foot");
            send_evt(
                &mut server,
                b.finish(server_handle_id, ext_foreign_toplevel_handle_v1::evt::APP_ID),
            );
            send_evt(
                &mut server,
                MsgBuilder::new()
                    .finish(server_handle_id, ext_foreign_toplevel_handle_v1::evt::DONE),
            );
            send_evt(&mut server, evt_callback_done(sync2_id));

            (server, src_mgr_id, cap_mgr_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, src_mgr_id, cap_mgr_id) = server_thread.join().unwrap();

        assert!(client.can_capture_toplevels());
        assert_eq!(client.toplevel_handle_by_identifier("win-initial"), Some(server_handle_id));

        // Create capture session for the initial toplevel.
        let (source_id, session_id) = client
            .create_toplevel_capture_session(server_handle_id, false)
            .unwrap();
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == src_mgr_id
                && m.opcode
                    == ext_foreign_toplevel_image_capture_source_manager_v1::req::CREATE_SOURCE
        }));
        assert!(msgs.iter().any(|m| {
            m.object_id == cap_mgr_id
                && m.opcode == ext_image_copy_capture_manager_v1::req::CREATE_SESSION
        }));

        // Server sends constraints (two rounds to ensure pending constraints reset on Done).
        let mut b = MsgBuilder::new();
        b.u32(320).u32(180);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::BUFFER_SIZE),
        );
        let mut b = MsgBuilder::new();
        b.u32(wl_shm::FORMAT_XRGB8888);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::SHM_FORMAT),
        );
        let mut b = MsgBuilder::new();
        b.u32(wl_shm::FORMAT_ARGB8888);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::SHM_FORMAT),
        );
        send_evt(
            &mut server,
            MsgBuilder::new().finish(session_id, ext_image_copy_capture_session_v1::evt::DONE),
        );

        let events = client.dispatch_pending().unwrap();
        assert!(events.contains(&ShellEvent::CaptureConstraints {
            session_id,
            constraints: CaptureConstraints {
                width: 320,
                height: 180,
                shm_formats: vec![wl_shm::FORMAT_XRGB8888, wl_shm::FORMAT_ARGB8888],
                dmabuf_device: None,
                dmabuf_formats: Vec::new(),
            },
        }));

        // Allocate capture buffer and start frame.
        let cap_buf = client
            .create_capture_shm_buffer(320, 180, wl_shm::FORMAT_XRGB8888)
            .unwrap();
        let frame_id = client.start_capture_frame(session_id, cap_buf.buffer_id, 320, 180, true);
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == session_id
                && m.opcode == ext_image_copy_capture_session_v1::req::CREATE_FRAME
                && MsgReader::new(&m.payload).u32().unwrap() == frame_id
        }));
        assert!(msgs.iter().any(|m| {
            m.object_id == frame_id
                && m.opcode == ext_image_copy_capture_frame_v1::req::ATTACH_BUFFER
                && MsgReader::new(&m.payload).u32().unwrap() == cap_buf.buffer_id
        }));
        assert!(msgs.iter().any(|m| {
            m.object_id == frame_id
                && m.opcode == ext_image_copy_capture_frame_v1::req::DAMAGE_BUFFER
        }));
        assert!(msgs.iter().any(|m| m.object_id == frame_id
            && m.opcode == ext_image_copy_capture_frame_v1::req::CAPTURE));

        // Server signals frame ready, then failed on a second frame, then stopped.
        send_evt(
            &mut server,
            MsgBuilder::new().finish(frame_id, ext_image_copy_capture_frame_v1::evt::READY),
        );
        let events = client.dispatch_pending().unwrap();
        assert!(events.contains(&ShellEvent::CaptureFrameReady { frame_id }));
        client.destroy_capture_frame(frame_id);
        assert!(!client.objects.contains_key(&frame_id));

        let frame2_id = client.start_capture_frame(session_id, cap_buf.buffer_id, 320, 180, false);
        client.flush().unwrap();
        let msgs2 = server.read_messages().unwrap();
        assert!(msgs2.iter().any(|m| {
            m.object_id == session_id
                && m.opcode == ext_image_copy_capture_session_v1::req::CREATE_FRAME
                && MsgReader::new(&m.payload).u32().unwrap() == frame2_id
        }));
        assert!(msgs2.iter().any(|m| {
            m.object_id == frame2_id
                && m.opcode == ext_image_copy_capture_frame_v1::req::ATTACH_BUFFER
                && MsgReader::new(&m.payload).u32().unwrap() == cap_buf.buffer_id
        }));
        assert!(!msgs2.iter().any(|m| {
            m.object_id == frame2_id
                && m.opcode == ext_image_copy_capture_frame_v1::req::DAMAGE_BUFFER
        }));
        assert!(msgs2.iter().any(|m| m.object_id == frame2_id
            && m.opcode == ext_image_copy_capture_frame_v1::req::CAPTURE));

        let mut b = MsgBuilder::new();
        b.u32(ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS);
        send_evt(&mut server, b.finish(frame2_id, ext_image_copy_capture_frame_v1::evt::FAILED));
        send_evt(
            &mut server,
            MsgBuilder::new().finish(session_id, ext_image_copy_capture_session_v1::evt::STOPPED),
        );
        let events = client.dispatch_pending().unwrap();
        assert!(events.contains(&ShellEvent::CaptureFrameFailed {
            frame_id: frame2_id,
            reason: ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS,
        }));
        assert!(events.contains(&ShellEvent::CaptureSessionStopped { session_id }));

        client.destroy_capture_frame(frame2_id);
        client.destroy_capture_session(source_id, session_id);
        client.destroy_buffer(cap_buf.buffer_id);
        assert!(!client.objects.contains_key(&session_id));
        assert!(!client.objects.contains_key(&source_id));

        // Verify set_layer_size sends zwlr_layer_surface_v1::set_size.
        client.set_layer_size(99, 400, 220);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            if m.object_id != 99 || m.opcode != zwlr_layer_surface_v1::req::SET_SIZE {
                return false;
            }
            let mut r = MsgReader::new(&m.payload);
            r.u32().unwrap() == 400 && r.u32().unwrap() == 220
        }));

        // Verify server-allocated toplevel handle Closed sends destroy, removes object,
        // clears identifier map, and does NOT recycle the server-allocated ID.
        send_evt(
            &mut server,
            MsgBuilder::new().finish(server_handle_id, ext_foreign_toplevel_handle_v1::evt::CLOSED),
        );
        let events = client.dispatch_pending().unwrap();
        assert!(events.contains(&ShellEvent::ToplevelClosed {
            handle_id: server_handle_id,
            identifier: "win-initial".to_string(),
        }));
        assert_eq!(client.toplevel_handle_by_identifier("win-initial"), None);
        assert!(!client.objects.contains_key(&server_handle_id));
        let next_client_id = client.socket.alloc_id();
        assert!(next_client_id < 0xff00_0000);

        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == server_handle_id
                && m.opcode == ext_foreign_toplevel_handle_v1::req::DESTROY
        }));
    }

    fn setup_capture_session_for_test() -> (WaylandClient, WaylandSocket, u32) {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "zwlr_layer_shell_v1", 4));
            send_evt(
                &mut server,
                evt_global(registry_id, 4, "ext_output_image_capture_source_manager_v1", 1),
            );
            send_evt(
                &mut server,
                evt_global(registry_id, 5, "ext_image_copy_capture_manager_v1", 1),
            );
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut sync2_id = None;
            while sync2_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            send_evt(&mut server, evt_callback_done(sync2_id.unwrap()));
            server
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let mut server = server_thread.join().unwrap();

        let (_source_id, session_id) = client.create_output_capture_session(1, true).unwrap();
        client.flush().unwrap();
        let _ = server.read_messages().unwrap();

        (client, server, session_id)
    }

    #[test]
    fn client_decodes_capture_dmabuf_device_and_formats() {
        let (mut client, mut server, session_id) = setup_capture_session_for_test();

        let dev: libc::dev_t = 0x1234;
        let mod_a: u64 = proto::DRM_FORMAT_MOD_LINEAR;
        let mod_b: u64 = 0x0200_0000_0000_0001;

        let mut b = MsgBuilder::new();
        b.u32(640).u32(360);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::BUFFER_SIZE),
        );

        let mut b = MsgBuilder::new();
        b.array(&dev.to_ne_bytes());
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::DMABUF_DEVICE),
        );

        let mut mods_payload = Vec::new();
        mods_payload.extend_from_slice(&mod_a.to_ne_bytes());
        mods_payload.extend_from_slice(&mod_b.to_ne_bytes());
        let mut b = MsgBuilder::new();
        b.u32(proto::DRM_FORMAT_ARGB8888).array(&mods_payload);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::DMABUF_FORMAT),
        );

        // Send a second DMABUF_FORMAT event with a duplicate modifier.
        let mut b = MsgBuilder::new();
        b.u32(proto::DRM_FORMAT_ARGB8888)
            .array(&mod_a.to_ne_bytes());
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::DMABUF_FORMAT),
        );

        send_evt(
            &mut server,
            MsgBuilder::new().finish(session_id, ext_image_copy_capture_session_v1::evt::DONE),
        );

        let events = client.dispatch_pending().unwrap();
        let constraints = events
            .iter()
            .find_map(|evt| match evt {
                ShellEvent::CaptureConstraints { session_id: id, constraints }
                    if *id == session_id =>
                {
                    Some(constraints)
                }
                _ => None,
            })
            .expect("expected CaptureConstraints event");

        assert_eq!(constraints.width, 640);
        assert_eq!(constraints.height, 360);
        assert_eq!(constraints.dmabuf_device, Some(dev));
        assert_eq!(
            constraints.dmabuf_modifiers_for(proto::DRM_FORMAT_ARGB8888),
            Some([mod_a, mod_b].as_slice())
        );
        assert_eq!(constraints.dmabuf_modifiers_for(proto::DRM_FORMAT_XRGB8888), None);
    }

    #[test]
    fn client_ignores_malformed_dmabuf_device_length() {
        let (mut client, mut server, session_id) = setup_capture_session_for_test();

        let mut b = MsgBuilder::new();
        b.u32(320).u32(200);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::BUFFER_SIZE),
        );

        let mut b = MsgBuilder::new();
        b.array(&[1u8, 2, 3]);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::DMABUF_DEVICE),
        );

        send_evt(
            &mut server,
            MsgBuilder::new().finish(session_id, ext_image_copy_capture_session_v1::evt::DONE),
        );

        let events = client.dispatch_pending().unwrap();
        let constraints = events
            .iter()
            .find_map(|evt| match evt {
                ShellEvent::CaptureConstraints { session_id: id, constraints }
                    if *id == session_id =>
                {
                    Some(constraints)
                }
                _ => None,
            })
            .expect("expected CaptureConstraints event");

        assert_eq!(constraints.width, 320);
        assert_eq!(constraints.height, 200);
        assert_eq!(constraints.dmabuf_device, None);
    }

    fn setup_xdg_client_for_test() -> (WaylandClient, WaylandSocket, u32) {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "xdg_wm_base", 6));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut wm_base_id = None;
            let mut sync2_id = None;
            while wm_base_id.is_none() || sync2_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == xdg_wm_base::INTERFACE {
                            wm_base_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            send_evt(&mut server, evt_callback_done(sync2_id.unwrap()));
            (server, wm_base_id.unwrap())
        });

        let client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (server, wm_base_id) = server_thread.join().unwrap();
        (client, server, wm_base_id)
    }

    #[test]
    fn connect_succeeds_without_layer_shell_when_xdg_wm_base_present() {
        let (mut client, _server, _wm_base_id) = setup_xdg_client_for_test();
        let err = client
            .create_layer_surface(
                None,
                zwlr_layer_shell_v1::LAYER_TOP,
                "test",
                100,
                100,
                Anchor::empty(),
                0,
                zwlr_layer_surface_v1::KB_NONE,
            )
            .unwrap_err();
        assert!(matches!(err, WireError::InvalidMessage(_)));
    }

    #[test]
    fn xdg_wm_base_ping_sends_pong() {
        let (mut client, mut server, wm_base_id) = setup_xdg_client_for_test();

        let mut b = MsgBuilder::new();
        b.u32(42);
        send_evt(&mut server, b.finish(wm_base_id, xdg_wm_base::evt::PING));

        let events = client.dispatch_pending().unwrap();
        assert!(events.is_empty());
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == wm_base_id
                && m.opcode == xdg_wm_base::req::PONG
                && MsgReader::new(&m.payload).u32().unwrap() == 42
        }));
    }

    #[test]
    fn xdg_toplevel_configure_buffers_size_until_xdg_surface_configure_and_handles_close() {
        let (mut client, mut server, wm_base_id) = setup_xdg_client_for_test();

        let ids = client
            .create_xdg_toplevel("Tema Settings", "tema-settings", 720, 480)
            .unwrap();
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == wm_base_id && m.opcode == xdg_wm_base::req::GET_XDG_SURFACE && {
                let mut r = MsgReader::new(&m.payload);
                r.u32().unwrap() == ids.xdg_surface_id && r.u32().unwrap() == ids.surface_id
            }
        }));
        assert!(msgs.iter().any(|m| {
            m.object_id == ids.xdg_surface_id
                && m.opcode == xdg_surface::req::GET_TOPLEVEL
                && MsgReader::new(&m.payload).u32().unwrap() == ids.toplevel_id
        }));

        // 1) xdg_toplevel::configure(920, 640) followed by xdg_surface::configure(7)
        let mut b = MsgBuilder::new();
        b.i32(920).i32(640).array(&[]);
        send_evt(&mut server, b.finish(ids.toplevel_id, xdg_toplevel::evt::CONFIGURE));
        let mut b = MsgBuilder::new();
        b.u32(7);
        send_evt(&mut server, b.finish(ids.xdg_surface_id, xdg_surface::evt::CONFIGURE));

        let events = client.dispatch_pending().unwrap();
        assert_eq!(
            events,
            vec![ShellEvent::XdgToplevelConfigured {
                surface_id: ids.surface_id,
                serial: 7,
                width: 920,
                height: 640,
            }]
        );

        // 2) xdg_surface::configure(8) alone emits (0, 0)
        let mut b = MsgBuilder::new();
        b.u32(8);
        send_evt(&mut server, b.finish(ids.xdg_surface_id, xdg_surface::evt::CONFIGURE));

        let events = client.dispatch_pending().unwrap();
        assert_eq!(
            events,
            vec![ShellEvent::XdgToplevelConfigured {
                surface_id: ids.surface_id,
                serial: 8,
                width: 0,
                height: 0,
            }]
        );

        // 3) xdg_toplevel::close emits XdgToplevelClosed
        send_evt(&mut server, MsgBuilder::new().finish(ids.toplevel_id, xdg_toplevel::evt::CLOSE));

        let events = client.dispatch_pending().unwrap();
        assert_eq!(events, vec![ShellEvent::XdgToplevelClosed { surface_id: ids.surface_id }]);

        // Verify destroy order: toplevel -> xdg_surface -> wl_surface
        client.destroy_xdg_toplevel(&ids);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        let destroy_order: Vec<(u32, u16)> = msgs.iter().map(|m| (m.object_id, m.opcode)).collect();
        assert_eq!(
            destroy_order,
            vec![
                (ids.toplevel_id, xdg_toplevel::req::DESTROY),
                (ids.xdg_surface_id, xdg_surface::req::DESTROY),
                (ids.surface_id, wl_surface::req::DESTROY),
            ]
        );
    }

    #[test]
    fn client_cursor_session_sends_get_capture_session_and_drains_events() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_seat", 5));
            send_evt(
                &mut server,
                evt_global(registry_id, 4, "ext_output_image_capture_source_manager_v1", 1),
            );
            send_evt(
                &mut server,
                evt_global(registry_id, 5, "ext_image_copy_capture_manager_v1", 1),
            );
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut seat_id = None;
            let mut capture_mgr_id = None;
            let mut sync2_id = None;
            while seat_id.is_none() || capture_mgr_id.is_none() || sync2_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == wl_seat::INTERFACE {
                            seat_id = Some(new_id);
                        } else if iface == ext_image_copy_capture_manager_v1::INTERFACE {
                            capture_mgr_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let seat_id = seat_id.unwrap();
            let capture_mgr_id = capture_mgr_id.unwrap();

            let mut caps = MsgBuilder::new();
            caps.u32(SeatCapabilities::POINTER.bits());
            send_evt(&mut server, caps.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id.unwrap()));

            let mut pointer_id = None;
            while pointer_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == seat_id && m.opcode == wl_seat::req::GET_POINTER {
                        pointer_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            (server, capture_mgr_id, pointer_id.unwrap())
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        client.flush().unwrap();
        let (mut server, capture_mgr_id, pointer_id) = server_thread.join().unwrap();

        assert!(client.has_pointer());
        assert!(client.toplevels().is_empty());

        let (source_id, _session_id) = client.create_output_capture_session(1, false).unwrap();
        let (cursor_session_id, cursor_capture_session_id) =
            client.create_pointer_cursor_session(source_id).unwrap();
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == capture_mgr_id
                && m.opcode == ext_image_copy_capture_manager_v1::req::CREATE_POINTER_CURSOR_SESSION
                && {
                    let mut r = MsgReader::new(&m.payload);
                    r.u32().unwrap() == cursor_session_id
                        && r.u32().unwrap() == source_id
                        && r.u32().unwrap() == pointer_id
                }
        }));
        assert!(msgs.iter().any(|m| {
            m.object_id == cursor_session_id
                && m.opcode == ext_image_copy_capture_cursor_session_v1::req::GET_CAPTURE_SESSION
                && MsgReader::new(&m.payload).u32().unwrap() == cursor_capture_session_id
        }));

        send_evt(
            &mut server,
            MsgBuilder::new()
                .finish(cursor_session_id, ext_image_copy_capture_cursor_session_v1::evt::ENTER),
        );
        let mut pos = MsgBuilder::new();
        pos.i32(100).i32(200);
        send_evt(
            &mut server,
            pos.finish(cursor_session_id, ext_image_copy_capture_cursor_session_v1::evt::POSITION),
        );
        let mut hs = MsgBuilder::new();
        hs.i32(4).i32(6);
        send_evt(
            &mut server,
            hs.finish(cursor_session_id, ext_image_copy_capture_cursor_session_v1::evt::HOTSPOT),
        );
        send_evt(
            &mut server,
            MsgBuilder::new()
                .finish(cursor_session_id, ext_image_copy_capture_cursor_session_v1::evt::LEAVE),
        );

        let shell_events = client.dispatch_pending().unwrap();
        assert!(shell_events.is_empty());
        assert_eq!(
            client.drain_cursor_session_events(),
            vec![
                CursorSessionEvent::Enter { cursor_session_id },
                CursorSessionEvent::Position { cursor_session_id, x: 100, y: 200 },
                CursorSessionEvent::Hotspot { cursor_session_id, x: 4, y: 6 },
                CursorSessionEvent::Leave { cursor_session_id },
            ]
        );
        assert!(client.drain_cursor_session_events().is_empty());

        client.destroy_cursor_session(cursor_session_id, cursor_capture_session_id);
        client.flush().unwrap();
        assert!(!client.objects.contains_key(&cursor_session_id));
        assert!(!client.objects.contains_key(&cursor_capture_session_id));
        let msgs = server.read_messages().unwrap();
        let destroy_order: Vec<(u32, u16)> = msgs.iter().map(|m| (m.object_id, m.opcode)).collect();
        assert_eq!(
            destroy_order,
            vec![
                (cursor_capture_session_id, ext_image_copy_capture_session_v1::req::DESTROY),
                (cursor_session_id, ext_image_copy_capture_cursor_session_v1::req::DESTROY),
            ]
        );
    }

    #[test]
    fn client_binds_idle_inhibit_manager_and_creates_destroys_inhibitor() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(
                &mut server,
                evt_global(registry_id, 3, zwp_idle_inhibit_manager_v1::INTERFACE, 1),
            );
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut mgr_id = None;
            let mut sync2_id = None;
            while mgr_id.is_none() || sync2_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == zwp_idle_inhibit_manager_v1::INTERFACE {
                            assert_eq!(ver, 1);
                            mgr_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }

            send_evt(&mut server, evt_callback_done(sync2_id.unwrap()));
            (server, mgr_id.unwrap())
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        client.flush().unwrap();
        let (mut server, mgr_id) = server_thread.join().unwrap();

        assert!(client.can_inhibit_idle());
        assert_eq!(client.objects.get(&mgr_id), Some(&ObjectKind::IdleInhibitManager));

        let surface_id = 42;
        let inhibitor_id = client.create_idle_inhibitor(surface_id).unwrap();
        assert_eq!(client.objects.get(&inhibitor_id), Some(&ObjectKind::IdleInhibitor));
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == mgr_id
                && m.opcode == zwp_idle_inhibit_manager_v1::req::CREATE_INHIBITOR
                && {
                    let mut r = MsgReader::new(&m.payload);
                    r.u32().unwrap() == inhibitor_id && r.u32().unwrap() == surface_id
                }
        }));

        client.destroy_idle_inhibitor(inhibitor_id);
        assert!(!client.objects.contains_key(&inhibitor_id));
        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == inhibitor_id
                && m.opcode == zwp_idle_inhibitor_v1::req::DESTROY
                && m.payload.is_empty()
        }));
    }

    #[test]
    fn data_control_collects_offer_mimes_and_emits_selection() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_seat", 5));
            send_evt(&mut server, evt_global(registry_id, 4, "ext_data_control_manager_v1", 1));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut seat_id = None;
            let mut mgr_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || seat_id.is_none() || mgr_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == wl_seat::INTERFACE {
                            seat_id = Some(new_id);
                        } else if iface == ext_data_control_manager_v1::INTERFACE {
                            mgr_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            send_evt(&mut server, evt_callback_done(sync2_id.unwrap()));
            (server, seat_id.unwrap(), mgr_id.unwrap())
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, seat_id, mgr_id) = server_thread.join().unwrap();

        assert!(client.has_data_control());
        // Lazy device creation: no get_data_device sent during startup.
        assert!(server.read_messages().unwrap().is_empty());

        let dev_id = client.create_data_control_device().unwrap();
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == mgr_id
                && m.opcode == ext_data_control_manager_v1::req::GET_DATA_DEVICE
                && {
                    let mut r = MsgReader::new(&m.payload);
                    r.u32().unwrap() == dev_id && r.u32().unwrap() == seat_id
                }
        }));

        // 1) Server introduces offer 0xff00_0001 with 2 MIMEs and emits Selection.
        let offer1: u32 = 0xff00_0001;
        let mut b = MsgBuilder::new();
        b.u32(offer1);
        send_evt(&mut server, b.finish(dev_id, ext_data_control_device_v1::evt::DATA_OFFER));
        let mut b = MsgBuilder::new();
        b.str("text/plain;charset=utf-8");
        send_evt(&mut server, b.finish(offer1, ext_data_control_offer_v1::evt::OFFER));
        let mut b = MsgBuilder::new();
        b.str("x-kde-passwordManagerHint");
        send_evt(&mut server, b.finish(offer1, ext_data_control_offer_v1::evt::OFFER));
        let mut b = MsgBuilder::new();
        b.u32(offer1);
        send_evt(&mut server, b.finish(dev_id, ext_data_control_device_v1::evt::SELECTION));

        let shell_events = client.dispatch_pending().unwrap();
        assert!(shell_events.is_empty());
        let dc_events = client.drain_data_control_events();
        assert_eq!(dc_events.len(), 1);
        match &dc_events[0] {
            DataControlEvent::Selection { offer_id, mime_types } => {
                assert_eq!(*offer_id, Some(offer1));
                assert_eq!(
                    mime_types,
                    &vec![
                        "text/plain;charset=utf-8".to_string(),
                        "x-kde-passwordManagerHint".to_string()
                    ]
                );
            }
            other => panic!("unexpected DataControlEvent: {other:?}"),
        }
        assert!(!client.pending_offer_mimes.contains_key(&offer1));

        // Receive & destroy offer1 immediately removes server-allocated offer1 from objects.
        let recv_fd =
            memfd_create(CStr::from_bytes_with_nul(b"dc-recv\0").unwrap(), MFdFlags::MFD_CLOEXEC)
                .unwrap();
        client
            .data_control_receive(offer1, "text/plain;charset=utf-8", &recv_fd)
            .unwrap();
        client.destroy_data_control_offer(offer1);
        assert!(!client.objects.contains_key(&offer1));
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == offer1
                && m.opcode == ext_data_control_offer_v1::req::RECEIVE
                && MsgReader::new(&m.payload).str().unwrap() == "text/plain;charset=utf-8"
        }));
        assert!(msgs.iter().any(|m| {
            m.object_id == offer1 && m.opcode == ext_data_control_offer_v1::req::DESTROY
        }));

        // 2) PrimarySelection offer 0xff00_0002 is ignored, destroyed immediately, and removed.
        let offer2: u32 = 0xff00_0002;
        let mut b = MsgBuilder::new();
        b.u32(offer2);
        send_evt(&mut server, b.finish(dev_id, ext_data_control_device_v1::evt::DATA_OFFER));
        let mut b = MsgBuilder::new();
        b.str("text/plain");
        send_evt(&mut server, b.finish(offer2, ext_data_control_offer_v1::evt::OFFER));
        let mut b = MsgBuilder::new();
        b.u32(offer2);
        send_evt(&mut server, b.finish(dev_id, ext_data_control_device_v1::evt::PRIMARY_SELECTION));

        let _ = client.dispatch_pending().unwrap();
        assert!(client.drain_data_control_events().is_empty());
        assert!(!client.objects.contains_key(&offer2));
        assert!(!client.pending_offer_mimes.contains_key(&offer2));
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == offer2 && m.opcode == ext_data_control_offer_v1::req::DESTROY
        }));

        // 3) Selection cleared (NULL offer).
        let mut b = MsgBuilder::new();
        b.u32(0);
        send_evt(&mut server, b.finish(dev_id, ext_data_control_device_v1::evt::SELECTION));
        let _ = client.dispatch_pending().unwrap();
        let dc_events = client.drain_data_control_events();
        assert_eq!(dc_events.len(), 1);
        assert!(matches!(
            &dc_events[0],
            DataControlEvent::Selection { offer_id: None, mime_types } if mime_types.is_empty()
        ));

        // 4) Source creation offers MIME types BEFORE set_selection, handles Send & SCM_RIGHTS invariant on destroy.
        let mimes = vec!["text/plain;charset=utf-8".to_string(), "UTF8_STRING".to_string()];
        let src_id = client.set_data_control_selection(dev_id, &mimes).unwrap();
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(
            (msgs[0].object_id, msgs[0].opcode),
            (mgr_id, ext_data_control_manager_v1::req::CREATE_DATA_SOURCE)
        );
        assert_eq!(MsgReader::new(&msgs[0].payload).u32().unwrap(), src_id);
        assert_eq!(
            (msgs[1].object_id, msgs[1].opcode),
            (src_id, ext_data_control_source_v1::req::OFFER)
        );
        assert_eq!(MsgReader::new(&msgs[1].payload).str().unwrap(), "text/plain;charset=utf-8");
        assert_eq!(
            (msgs[2].object_id, msgs[2].opcode),
            (src_id, ext_data_control_source_v1::req::OFFER)
        );
        assert_eq!(MsgReader::new(&msgs[2].payload).str().unwrap(), "UTF8_STRING");
        assert_eq!(
            (msgs[3].object_id, msgs[3].opcode),
            (dev_id, ext_data_control_device_v1::req::SET_SELECTION)
        );
        assert_eq!(MsgReader::new(&msgs[3].payload).u32().unwrap(), src_id);

        // Live SourceSend emits DataControlEvent::SourceSend.
        let send_fd1 =
            memfd_create(CStr::from_bytes_with_nul(b"dc-send1\0").unwrap(), MFdFlags::MFD_CLOEXEC)
                .unwrap();
        let mut b = MsgBuilder::new();
        b.str("UTF8_STRING");
        b.fd(&send_fd1).unwrap();
        send_evt(&mut server, b.finish(src_id, ext_data_control_source_v1::evt::SEND));
        let _ = client.dispatch_pending().unwrap();
        let dc_events = client.drain_data_control_events();
        assert_eq!(dc_events.len(), 1);
        assert!(matches!(
            &dc_events[0],
            DataControlEvent::SourceSend { source_id, mime_type, .. }
                if *source_id == src_id && mime_type == "UTF8_STRING"
        ));

        // Destroy source: keeps src_id in objects as destroyed=true until DeleteId!
        client.destroy_data_control_source(src_id);
        assert_eq!(
            client.objects.get(&src_id),
            Some(&ObjectKind::DataControlSource { destroyed: true })
        );
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == src_id && m.opcode == ext_data_control_source_v1::req::DESTROY
        }));

        // In-flight Send on destroyed source still pops fd from inbound_fds without emitting SourceSend.
        let send_fd2 =
            memfd_create(CStr::from_bytes_with_nul(b"dc-send2\0").unwrap(), MFdFlags::MFD_CLOEXEC)
                .unwrap();
        let mut b = MsgBuilder::new();
        b.str("text/plain;charset=utf-8");
        b.fd(&send_fd2).unwrap();
        send_evt(&mut server, b.finish(src_id, ext_data_control_source_v1::evt::SEND));
        let _ = client.dispatch_pending().unwrap();
        assert!(client.drain_data_control_events().is_empty());
        assert!(client.socket.inbound_fds_mut().is_empty());
        assert_eq!(
            client.objects.get(&src_id),
            Some(&ObjectKind::DataControlSource { destroyed: true })
        );

        // DeleteId finally removes and recycles src_id.
        let mut b = MsgBuilder::new();
        b.u32(src_id);
        send_evt(&mut server, b.finish(WL_DISPLAY_ID, wl_display::evt::DELETE_ID));
        let _ = client.dispatch_pending().unwrap();
        assert!(!client.objects.contains_key(&src_id));

        // 5) Clear selection, DeviceFinished, and destroy device.
        client.clear_data_control_selection(dev_id);
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == dev_id
                && m.opcode == ext_data_control_device_v1::req::SET_SELECTION
                && MsgReader::new(&m.payload).u32().unwrap() == 0
        }));

        send_evt(
            &mut server,
            MsgBuilder::new().finish(dev_id, ext_data_control_device_v1::evt::FINISHED),
        );
        let _ = client.dispatch_pending().unwrap();
        let dc_events = client.drain_data_control_events();
        assert_eq!(dc_events.len(), 1);
        assert!(matches!(dc_events[0], DataControlEvent::DeviceFinished));

        client.destroy_data_control_device(dev_id);
        assert!(!client.objects.contains_key(&dev_id));
        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == dev_id && m.opcode == ext_data_control_device_v1::req::DESTROY
        }));
    }

    #[test]
    fn capture_frame_records_transform_damage_and_presentation_time() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_output", 4));
            send_evt(
                &mut server,
                evt_global(registry_id, 4, "ext_output_image_capture_source_manager_v1", 1),
            );
            send_evt(
                &mut server,
                evt_global(registry_id, 5, "ext_image_copy_capture_manager_v1", 1),
            );
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut output_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || output_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == wl_output::INTERFACE {
                            output_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let output_id = output_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            send_evt(&mut server, MsgBuilder::new().finish(output_id, wl_output::evt::DONE));
            send_evt(&mut server, evt_callback_done(sync2_id));
            (server, output_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, output_id) = server_thread.join().unwrap();

        let (source_id, session_id) = client
            .create_output_capture_session(output_id, false)
            .unwrap();
        let cap_buf = client
            .create_capture_shm_buffer(16, 16, wl_shm::FORMAT_XRGB8888)
            .unwrap();

        // 1) Frame with Transform, multiple Damage rects, and PresentationTime (including tv_sec_hi).
        let frame1_id = client.start_capture_frame(session_id, cap_buf.buffer_id, 16, 16, true);
        client.flush().unwrap();
        let _ = server.read_messages().unwrap();

        let mut b = MsgBuilder::new();
        b.u32(3);
        send_evt(&mut server, b.finish(frame1_id, ext_image_copy_capture_frame_v1::evt::TRANSFORM));

        let mut b = MsgBuilder::new();
        b.i32(1).i32(2).i32(10).i32(12);
        send_evt(&mut server, b.finish(frame1_id, ext_image_copy_capture_frame_v1::evt::DAMAGE));

        let mut b = MsgBuilder::new();
        b.i32(4).i32(5).i32(6).i32(7);
        send_evt(&mut server, b.finish(frame1_id, ext_image_copy_capture_frame_v1::evt::DAMAGE));

        let mut b = MsgBuilder::new();
        b.u32(1).u32(2).u32(345_678_901);
        send_evt(
            &mut server,
            b.finish(frame1_id, ext_image_copy_capture_frame_v1::evt::PRESENTATION_TIME),
        );

        send_evt(
            &mut server,
            MsgBuilder::new().finish(frame1_id, ext_image_copy_capture_frame_v1::evt::READY),
        );

        let events = client.dispatch_pending().unwrap();
        assert!(events.contains(&ShellEvent::CaptureFrameReady { frame_id: frame1_id }));

        let expected_secs = (1u64 << 32) | 2u64;
        let expected_ns = expected_secs * 1_000_000_000 + 345_678_901;
        assert_eq!(
            client.take_capture_frame_info(frame1_id),
            Some(CaptureFrameInfo {
                transform: 3,
                damage: vec![
                    DamageRect { x: 1, y: 2, width: 10, height: 12 },
                    DamageRect { x: 4, y: 5, width: 6, height: 7 },
                ],
                presentation_time_ns: Some(expected_ns),
            })
        );
        // Consumed on first take.
        assert_eq!(client.take_capture_frame_info(frame1_id), None);
        client.destroy_capture_frame(frame1_id);

        // 2) Failed frame discards pending metadata.
        let frame2_id = client.start_capture_frame(session_id, cap_buf.buffer_id, 16, 16, false);
        client.flush().unwrap();
        let _ = server.read_messages().unwrap();

        let mut b = MsgBuilder::new();
        b.u32(2);
        send_evt(&mut server, b.finish(frame2_id, ext_image_copy_capture_frame_v1::evt::TRANSFORM));
        let mut b = MsgBuilder::new();
        b.u32(ext_image_copy_capture_frame_v1::FAILURE_UNKNOWN);
        send_evt(&mut server, b.finish(frame2_id, ext_image_copy_capture_frame_v1::evt::FAILED));
        let events = client.dispatch_pending().unwrap();
        assert!(events.contains(&ShellEvent::CaptureFrameFailed {
            frame_id: frame2_id,
            reason: ext_image_copy_capture_frame_v1::FAILURE_UNKNOWN,
        }));
        assert!(!client.pending_capture_frame_info.contains_key(&frame2_id));
        assert_eq!(client.take_capture_frame_info(frame2_id), None);
        client.destroy_capture_frame(frame2_id);

        // 3) destroy_capture_frame cleans up unconsumed ready/pending entries.
        let frame3_id = client.start_capture_frame(session_id, cap_buf.buffer_id, 16, 16, false);
        client.flush().unwrap();
        let _ = server.read_messages().unwrap();

        let mut b = MsgBuilder::new();
        b.u32(1);
        send_evt(&mut server, b.finish(frame3_id, ext_image_copy_capture_frame_v1::evt::TRANSFORM));
        send_evt(
            &mut server,
            MsgBuilder::new().finish(frame3_id, ext_image_copy_capture_frame_v1::evt::READY),
        );
        let _ = client.dispatch_pending().unwrap();
        assert!(client.ready_capture_frame_info.contains_key(&frame3_id));
        client.destroy_capture_frame(frame3_id);
        assert!(!client.ready_capture_frame_info.contains_key(&frame3_id));
        assert!(!client.pending_capture_frame_info.contains_key(&frame3_id));

        client.destroy_capture_session(source_id, session_id);
        client.destroy_buffer(cap_buf.buffer_id);
    }

    #[test]
    fn client_tracks_last_input_serial_on_key_and_pointer_press() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_seat", 5));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut seat_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || seat_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_seat" {
                            seat_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let seat_id = seat_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            let mut m = MsgBuilder::new();
            m.u32((SeatCapabilities::POINTER | SeatCapabilities::KEYBOARD).bits());
            send_evt(&mut server, m.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id));

            (server, seat_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let (mut server, seat_id) = server_thread.join().unwrap();
        assert_eq!(client.last_input_serial(), None);

        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        let ptr_id = msgs
            .iter()
            .find(|m| m.object_id == seat_id && m.opcode == wl_seat::req::GET_POINTER)
            .map(|m| MsgReader::new(&m.payload).u32().unwrap())
            .unwrap();
        let kb_id = msgs
            .iter()
            .find(|m| m.object_id == seat_id && m.opcode == wl_seat::req::GET_KEYBOARD)
            .map(|m| MsgReader::new(&m.payload).u32().unwrap())
            .unwrap();

        let mut press = MsgBuilder::new();
        press
            .u32(42)
            .u32(100)
            .u32(wl_pointer::BTN_LEFT)
            .u32(wl_pointer::BUTTON_PRESSED);
        send_evt(&mut server, press.finish(ptr_id, wl_pointer::evt::BUTTON));
        let _ = client.dispatch_pending().unwrap();
        assert_eq!(client.last_input_serial(), Some(42));

        let mut release = MsgBuilder::new();
        release
            .u32(43)
            .u32(110)
            .u32(wl_pointer::BTN_LEFT)
            .u32(wl_pointer::BUTTON_RELEASED);
        send_evt(&mut server, release.finish(ptr_id, wl_pointer::evt::BUTTON));
        let _ = client.dispatch_pending().unwrap();
        assert_eq!(client.last_input_serial(), Some(42));

        let mut key_press = MsgBuilder::new();
        key_press
            .u32(77)
            .u32(120)
            .u32(28)
            .u32(wl_keyboard::KEY_PRESSED);
        send_evt(&mut server, key_press.finish(kb_id, wl_keyboard::evt::KEY));
        let _ = client.dispatch_pending().unwrap();
        assert_eq!(client.last_input_serial(), Some(77));

        let mut key_release = MsgBuilder::new();
        key_release
            .u32(78)
            .u32(130)
            .u32(28)
            .u32(wl_keyboard::KEY_RELEASED);
        send_evt(&mut server, key_release.finish(kb_id, wl_keyboard::evt::KEY));
        let _ = client.dispatch_pending().unwrap();
        assert_eq!(client.last_input_serial(), Some(77));
    }

    #[test]
    fn client_requests_xdg_activation_token_and_preserves_events() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_seat", 5));
            send_evt(&mut server, evt_global(registry_id, 4, "xdg_activation_v1", 1));
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut seat_id = None;
            let mut activation_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || seat_id.is_none() || activation_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_seat" {
                            seat_id = Some(new_id);
                        } else if iface == "xdg_activation_v1" {
                            activation_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let seat_id = seat_id.unwrap();
            let activation_id = activation_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            let mut m = MsgBuilder::new();
            m.u32(SeatCapabilities::POINTER.bits());
            send_evt(&mut server, m.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id));

            // Wait for wl_seat::get_pointer, activation token request sequence, and roundtrip sync.
            let mut ptr_id = None;
            let mut token_id = None;
            let mut got_surface = false;
            let mut got_serial = false;
            let mut got_app_id = false;
            let mut got_commit = false;
            let mut sync3_id = None;
            while ptr_id.is_none() || !got_commit || sync3_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == seat_id && m.opcode == wl_seat::req::GET_POINTER {
                        ptr_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == activation_id
                        && m.opcode == xdg_activation_v1::req::GET_ACTIVATION_TOKEN
                    {
                        token_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if Some(m.object_id) == token_id {
                        match m.opcode {
                            xdg_activation_token_v1::req::SET_SURFACE => {
                                let sid = MsgReader::new(&m.payload).u32().unwrap();
                                assert_eq!(sid, 55);
                                got_surface = true;
                            }
                            xdg_activation_token_v1::req::SET_SERIAL => {
                                let mut r = MsgReader::new(&m.payload);
                                assert_eq!(r.u32().unwrap(), 99);
                                assert_eq!(r.u32().unwrap(), seat_id);
                                got_serial = true;
                            }
                            xdg_activation_token_v1::req::SET_APP_ID => {
                                assert_eq!(MsgReader::new(&m.payload).str().unwrap(), "firefox");
                                got_app_id = true;
                            }
                            xdg_activation_token_v1::req::COMMIT => {
                                got_commit = true;
                            }
                            _ => {}
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync3_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            assert!(got_surface && got_serial && got_app_id);
            let ptr_id = ptr_id.unwrap();
            let token_id = token_id.unwrap();
            let sync3_id = sync3_id.unwrap();

            // Send an unrelated wl_pointer event and the token Done event before wl_callback::DONE.
            let mut enter = MsgBuilder::new();
            enter.u32(101).u32(55).fixed(10 * 256).fixed(20 * 256);
            send_evt(&mut server, enter.finish(ptr_id, wl_pointer::evt::ENTER));

            let mut done = MsgBuilder::new();
            done.str("tok-123");
            send_evt(&mut server, done.finish(token_id, xdg_activation_token_v1::evt::DONE));
            send_evt(&mut server, evt_callback_done(sync3_id));

            (server, token_id)
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        let token = client
            .request_activation_token(Some(55), Some(99), Some("firefox"))
            .unwrap();
        assert_eq!(token.as_deref(), Some("tok-123"));
        assert!(client.has_buffered_events());

        let (mut server, token_id) = server_thread.join().unwrap();

        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert!(msgs.iter().any(|m| {
            m.object_id == token_id && m.opcode == xdg_activation_token_v1::req::DESTROY
        }));

        let events = client.dispatch_pending().unwrap();
        assert!(!client.has_buffered_events());
        assert!(events
            .iter()
            .any(|e| matches!(e, ShellEvent::PointerEnter { surface_id: 55, serial: 101, .. })));
    }

    #[test]
    fn client_binds_xdg_output_regardless_of_global_order_and_destroys_on_remove() {
        // Sub-case 1: wl_output advertised before zxdg_output_manager_v1.
        {
            let (client_stream, server_stream) = UnixStream::pair().unwrap();

            let server_thread = std::thread::spawn(move || {
                let mut server = WaylandSocket::from_stream(server_stream);

                let mut registry_id = None;
                let mut sync1_id = None;
                while registry_id.is_none() || sync1_id.is_none() {
                    for m in server.read_messages().unwrap() {
                        if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY
                        {
                            registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                        } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC
                        {
                            sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                        }
                    }
                }
                let registry_id = registry_id.unwrap();
                let sync1_id = sync1_id.unwrap();

                send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
                send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
                send_evt(&mut server, evt_global(registry_id, 3, "wl_output", 4));
                send_evt(&mut server, evt_global(registry_id, 4, "zxdg_output_manager_v1", 3));
                send_evt(&mut server, evt_callback_done(sync1_id));

                let mut output_id = None;
                let mut xdg_mgr_id = None;
                let mut xdg_output_id = None;
                let mut sync2_id = None;
                let mut get_xdg_before_sync2 = false;
                while sync2_id.is_none()
                    || output_id.is_none()
                    || xdg_mgr_id.is_none()
                    || xdg_output_id.is_none()
                {
                    for m in server.read_messages().unwrap() {
                        if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                            let mut r = MsgReader::new(&m.payload);
                            let _name = r.u32().unwrap();
                            let iface = r.str().unwrap();
                            let ver = r.u32().unwrap();
                            let new_id = r.u32().unwrap();
                            if iface == "wl_output" {
                                output_id = Some(new_id);
                            } else if iface == "zxdg_output_manager_v1" {
                                assert_eq!(ver, 3);
                                xdg_mgr_id = Some(new_id);
                            }
                        } else if Some(m.object_id) == xdg_mgr_id
                            && m.opcode == zxdg_output_manager_v1::req::GET_XDG_OUTPUT
                        {
                            let mut r = MsgReader::new(&m.payload);
                            let xdg_id = r.u32().unwrap();
                            let out_id = r.u32().unwrap();
                            assert_eq!(Some(out_id), output_id);
                            xdg_output_id = Some(xdg_id);
                            if sync2_id.is_none() {
                                get_xdg_before_sync2 = true;
                            }
                        } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC
                        {
                            sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                        }
                    }
                }
                assert!(get_xdg_before_sync2);
                let output_id = output_id.unwrap();
                let xdg_output_id = xdg_output_id.unwrap();
                let sync2_id = sync2_id.unwrap();

                // Physical mode 3840x2160, no wl_output::evt::NAME.
                let mut mode = MsgBuilder::new();
                mode.u32(proto::OutputModeFlags::CURRENT.bits())
                    .i32(3840)
                    .i32(2160)
                    .i32(60000);
                send_evt(&mut server, mode.finish(output_id, wl_output::evt::MODE));

                let mut scale = MsgBuilder::new();
                scale.i32(2);
                send_evt(&mut server, scale.finish(output_id, wl_output::evt::SCALE));

                let mut lsize = MsgBuilder::new();
                lsize.i32(2560).i32(1440);
                send_evt(
                    &mut server,
                    lsize.finish(xdg_output_id, zxdg_output_v1::evt::LOGICAL_SIZE),
                );

                let mut xname = MsgBuilder::new();
                xname.str("DP-1");
                send_evt(&mut server, xname.finish(xdg_output_id, zxdg_output_v1::evt::NAME));

                send_evt(&mut server, MsgBuilder::new().finish(output_id, wl_output::evt::DONE));
                send_evt(&mut server, evt_callback_done(sync2_id));

                (server, registry_id, output_id, xdg_output_id)
            });

            let mut client =
                WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream))
                    .unwrap();
            let (mut server, registry_id, output_id, xdg_output_id) = server_thread.join().unwrap();

            assert_eq!(client.outputs().len(), 1);
            let out = &client.outputs()[0];
            assert_eq!(out.width, 3840);
            assert_eq!(out.height, 2160);
            assert_eq!(out.logical_width, Some(2560));
            assert_eq!(out.logical_height, Some(1440));
            assert_eq!(out.name.as_deref(), Some("DP-1"));

            // zxdg_output_v1::evt::DONE emits ShellEvent::OutputReady.
            send_evt(
                &mut server,
                MsgBuilder::new().finish(xdg_output_id, zxdg_output_v1::evt::DONE),
            );
            let events = client.dispatch_pending().unwrap();
            assert!(events.iter().any(|e| matches!(
                e,
                ShellEvent::OutputReady(info)
                    if info.wl_output_id == output_id
                        && info.logical_width == Some(2560)
                        && info.logical_height == Some(1440)
                        && info.name.as_deref() == Some("DP-1")
            )));

            // wl_registry::global_remove destroys zxdg_output_v1 before wl_output::release.
            let mut rem = MsgBuilder::new();
            rem.u32(3);
            send_evt(&mut server, rem.finish(registry_id, wl_registry::evt::GLOBAL_REMOVE));
            let events = client.dispatch_pending().unwrap();
            assert!(client.outputs().is_empty());
            assert!(events.iter().any(|e| matches!(
                e,
                ShellEvent::OutputRemoved { wl_output_id } if *wl_output_id == output_id
            )));

            client.flush().unwrap();
            let msgs = server.read_messages().unwrap();
            let destroy_idx = msgs
                .iter()
                .position(|m| {
                    m.object_id == xdg_output_id && m.opcode == zxdg_output_v1::req::DESTROY
                })
                .expect("expected zxdg_output_v1::destroy");
            let release_idx = msgs
                .iter()
                .position(|m| m.object_id == output_id && m.opcode == wl_output::req::RELEASE)
                .expect("expected wl_output::release");
            assert!(destroy_idx < release_idx);
        }

        // Sub-case 2: zxdg_output_manager_v1 advertised before wl_output.
        {
            let (client_stream, server_stream) = UnixStream::pair().unwrap();

            let server_thread = std::thread::spawn(move || {
                let mut server = WaylandSocket::from_stream(server_stream);

                let mut registry_id = None;
                let mut sync1_id = None;
                while registry_id.is_none() || sync1_id.is_none() {
                    for m in server.read_messages().unwrap() {
                        if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY
                        {
                            registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                        } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC
                        {
                            sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                        }
                    }
                }
                let registry_id = registry_id.unwrap();
                let sync1_id = sync1_id.unwrap();

                send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
                send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
                send_evt(&mut server, evt_global(registry_id, 3, "zxdg_output_manager_v1", 3));
                send_evt(&mut server, evt_global(registry_id, 4, "wl_output", 4));
                send_evt(&mut server, evt_callback_done(sync1_id));

                let mut xdg_mgr_id = None;
                let mut output_id = None;
                let mut xdg_output_id = None;
                let mut sync2_id = None;
                let mut get_xdg_before_sync2 = false;
                while sync2_id.is_none()
                    || xdg_mgr_id.is_none()
                    || output_id.is_none()
                    || xdg_output_id.is_none()
                {
                    for m in server.read_messages().unwrap() {
                        if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                            let mut r = MsgReader::new(&m.payload);
                            let _name = r.u32().unwrap();
                            let iface = r.str().unwrap();
                            let _ver = r.u32().unwrap();
                            let new_id = r.u32().unwrap();
                            if iface == "zxdg_output_manager_v1" {
                                xdg_mgr_id = Some(new_id);
                            } else if iface == "wl_output" {
                                output_id = Some(new_id);
                            }
                        } else if Some(m.object_id) == xdg_mgr_id
                            && m.opcode == zxdg_output_manager_v1::req::GET_XDG_OUTPUT
                        {
                            let mut r = MsgReader::new(&m.payload);
                            let xdg_id = r.u32().unwrap();
                            let out_id = r.u32().unwrap();
                            assert_eq!(Some(out_id), output_id);
                            xdg_output_id = Some(xdg_id);
                            if sync2_id.is_none() {
                                get_xdg_before_sync2 = true;
                            }
                        } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC
                        {
                            sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                        }
                    }
                }
                assert!(get_xdg_before_sync2);
                let output_id = output_id.unwrap();
                let xdg_output_id = xdg_output_id.unwrap();
                let sync2_id = sync2_id.unwrap();

                let mut mode = MsgBuilder::new();
                mode.u32(proto::OutputModeFlags::CURRENT.bits())
                    .i32(1920)
                    .i32(1080)
                    .i32(60000);
                send_evt(&mut server, mode.finish(output_id, wl_output::evt::MODE));

                let mut lpos = MsgBuilder::new();
                lpos.i32(0).i32(0);
                send_evt(
                    &mut server,
                    lpos.finish(xdg_output_id, zxdg_output_v1::evt::LOGICAL_POSITION),
                );

                let mut lsize = MsgBuilder::new();
                lsize.i32(1080).i32(1920);
                send_evt(
                    &mut server,
                    lsize.finish(xdg_output_id, zxdg_output_v1::evt::LOGICAL_SIZE),
                );

                let mut desc = MsgBuilder::new();
                desc.str("Rotated monitor");
                send_evt(&mut server, desc.finish(xdg_output_id, zxdg_output_v1::evt::DESCRIPTION));

                send_evt(&mut server, MsgBuilder::new().finish(output_id, wl_output::evt::DONE));
                send_evt(&mut server, evt_callback_done(sync2_id));

                server
            });

            let client =
                WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream))
                    .unwrap();
            let _server = server_thread.join().unwrap();

            assert_eq!(client.outputs().len(), 1);
            let out = &client.outputs()[0];
            assert_eq!(out.width, 1920);
            assert_eq!(out.height, 1080);
            assert_eq!(out.logical_width, Some(1080));
            assert_eq!(out.logical_height, Some(1920));
        }
    }
}
