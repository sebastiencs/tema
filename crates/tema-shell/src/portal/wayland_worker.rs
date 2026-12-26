use std::{
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    rc::Rc,
    sync::{mpsc, Arc},
    thread,
};

use {
    nix::{
        errno::Errno,
        poll::{poll, PollFd, PollFlags, PollTimeout},
    },
    xkbcommon::xkb::keysyms,
};

use {
    super::screenshot::{
        path_to_file_uri, sample_shm_pixel_srgb, save_portal_screenshot_png, shm_buffer_to_rgba,
        ScreenshotKind, ScreenshotReply, ScreenshotWork,
    },
    crate::{
        config::{Rgba, ShellConfig},
        render::{
            DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer,
            SwapchainError, TextEngine,
        },
        screenshot::{self, CropRect},
        ui::{ColorPickerOverlayView, ScreenshotOverlayView},
        wayland::{
            client::{CaptureConstraints, LayerSurfaceIds, OutputInfo, ShellEvent, WaylandClient},
            proto::{
                self, wl_pointer, wl_shm, wp_cursor_shape_device_v1, zwlr_layer_shell_v1,
                zwlr_layer_surface_v1, Anchor,
            },
            shm::ShmCaptureBuffer,
        },
    },
};

/// Handle to the persistent Wayland worker thread backing `Screenshot` / `PickColor`.
pub struct PortalWaylandHandle {
    pub work_tx: async_channel::Sender<ScreenshotWork>,
    pub wakeup_fd: Arc<OwnedFd>,
    config_tx: async_channel::Sender<ShellConfig>,
    shutdown_tx: async_channel::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PortalWaylandHandle {
    /// Spawn the `"portal-wayland"` worker thread, connect to Wayland inside it,
    /// and wait for the initial connection result.
    pub fn spawn(initial_config: ShellConfig) -> Result<Self, String> {
        let (wakeup_read_fd, wakeup_write_fd) = create_wakeup_pipe()?;
        let wakeup_fd = Arc::new(wakeup_write_fd);
        let (work_tx, work_rx) = async_channel::unbounded();
        let (config_tx, config_rx) = async_channel::unbounded();
        let (shutdown_tx, shutdown_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let thread = thread::Builder::new()
            .name("portal-wayland".to_string())
            .spawn(move || {
                let mut client = match WaylandClient::connect() {
                    Ok(client) => {
                        let _ = ready_tx.send(Ok(()));
                        client
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("Wayland connect failed: {err}")));
                        return;
                    }
                };

                run_worker_loop(
                    &mut client,
                    initial_config,
                    wakeup_read_fd,
                    work_rx,
                    config_rx,
                    shutdown_rx,
                );
            })
            .map_err(|e| format!("failed to spawn portal-wayland thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                work_tx,
                wakeup_fd,
                config_tx,
                shutdown_tx,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err("portal-wayland thread exited during startup".to_string())
            }
        }
    }

    /// Push an updated [`ShellConfig`] to the worker thread.
    pub fn update_config(&self, config: ShellConfig) {
        let _ = self.config_tx.try_send(config);
        write_wakeup_byte(&self.wakeup_fd);
    }

    /// Signal the worker thread to exit and wait for it to join cleanly.
    pub fn shutdown(&mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = self.shutdown_tx.try_send(());
            write_wakeup_byte(&self.wakeup_fd);
            let _ = handle.join();
        }
    }
}

impl Drop for PortalWaylandHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct PortalGpuState {
    text: TextEngine,
    renderer: GlesRenderer,
    gbm: Rc<GbmAllocator>,
}

impl PortalGpuState {
    fn init(client: &WaylandClient) -> Result<Self, String> {
        let feedback = client.dmabuf_feedback().ok_or_else(|| {
            "compositor did not advertise zwp_linux_dmabuf_v1 feedback".to_string()
        })?;
        let dev = feedback
            .render_device()
            .ok_or_else(|| "DMA-BUF feedback did not include a render device".to_string())?;

        let gbm = Rc::new(
            GbmAllocator::open_device(dev).map_err(|e| format!("GBM open_device failed: {e}"))?,
        );
        let egl = EglContext::new(Rc::clone(&gbm)).map_err(|e| format!("EGL init failed: {e}"))?;
        let renderer =
            GlesRenderer::new(egl).map_err(|e| format!("GLES3 renderer init failed: {e}"))?;
        Ok(Self { text: TextEngine::new(), renderer, gbm })
    }
}

enum OverlayView {
    Screenshot(ScreenshotOverlayView),
    ColorPicker(ColorPickerOverlayView),
}

impl OverlayView {
    fn render(
        &self,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        match self {
            Self::Screenshot(view) => view.render(config, phys_w, phys_h, scale, renderer, text),
            Self::ColorPicker(view) => view.render(config, phys_w, phys_h, scale, renderer, text),
        }
    }
}

struct ActiveOverlay {
    ids: LayerSurfaceIds,
    output_logical_size: (u32, u32),
    scale_120: u32,
    configured: Option<(u32, u32)>,
    pending_serial: Option<u32>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: OverlayView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    dirty: bool,
}

enum RequestPhase {
    WaitingConstraints { source_id: u32, session_id: u32 },
    WaitingFrame { source_id: u32, session_id: u32, frame_id: u32, shm_buf: ShmCaptureBuffer },
    ShowingOverlay { shm_buf: ShmCaptureBuffer, overlay: Box<ActiveOverlay> },
}

struct ActiveRequest {
    handle: zbus::OwnedObjectPath,
    kind: ScreenshotKind,
    output: OutputInfo,
    reply_tx: async_channel::Sender<ScreenshotReply>,
    phase: RequestPhase,
}

fn create_wakeup_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!("pipe2 portal wakeup: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn drain_pipe(read_fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            continue;
        }
        if n == 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn write_wakeup_byte(write_fd: &OwnedFd) {
    let byte = [1u8; 1];
    loop {
        let n = unsafe { libc::write(write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn select_capture_shm_format(constraints: &CaptureConstraints) -> Option<u32> {
    if constraints.width == 0 || constraints.height == 0 {
        return None;
    }
    if constraints.shm_formats.contains(&wl_shm::FORMAT_XRGB8888) {
        Some(wl_shm::FORMAT_XRGB8888)
    } else if constraints.shm_formats.contains(&wl_shm::FORMAT_ARGB8888) {
        Some(wl_shm::FORMAT_ARGB8888)
    } else {
        None
    }
}

fn compute_surface_size_inner(
    has_viewport: bool,
    scale_120: u32,
    logical_w: u32,
    logical_h: u32,
) -> (f32, u32, u32) {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    if has_viewport {
        let scale_120 = scale_120.max(1);
        let w = ((u64::from(logical_w) * u64::from(scale_120) + 60) / 120).max(1) as u32;
        let h = ((u64::from(logical_h) * u64::from(scale_120) + 60) / 120).max(1) as u32;
        (scale_120 as f32 / 120.0, w, h)
    } else {
        (1.0, logical_w, logical_h)
    }
}

fn compute_surface_size(
    ids: &LayerSurfaceIds,
    scale_120: u32,
    logical_w: u32,
    logical_h: u32,
) -> (f32, u32, u32) {
    compute_surface_size_inner(ids.viewport_id.is_some(), scale_120, logical_w, logical_h)
}

fn effective_scale(ids: &LayerSurfaceIds, scale_120: u32) -> f32 {
    if ids.viewport_id.is_some() {
        scale_120.max(1) as f32 / 120.0
    } else {
        1.0
    }
}

fn scale_crop_rect(
    rect: (u32, u32, u32, u32),
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> CropRect {
    let (rx, ry, rw, rh) = rect;
    if src_w == 0 || src_h == 0 || (src_w == dst_w && src_h == dst_h) {
        return CropRect { x: rx, y: ry, width: rw, height: rh };
    }
    let sx = dst_w as f64 / src_w as f64;
    let sy = dst_h as f64 / src_h as f64;
    CropRect {
        x: ((rx as f64) * sx).round().max(0.0) as u32,
        y: ((ry as f64) * sy).round().max(0.0) as u32,
        width: ((rw as f64) * sx).round().max(1.0) as u32,
        height: ((rh as f64) * sy).round().max(1.0) as u32,
    }
}

fn map_logical_to_buffer_coords(
    x: f64,
    y: f64,
    logical_w: u32,
    logical_h: u32,
    buf_w: u32,
    buf_h: u32,
) -> (u32, u32) {
    let lw = logical_w.max(1) as f64;
    let lh = logical_h.max(1) as f64;
    let max_x = buf_w.saturating_sub(1);
    let max_y = buf_h.saturating_sub(1);
    let bx = if x.is_finite() { ((x.max(0.0) / lw) * (buf_w as f64)).floor() as u32 } else { 0 };
    let by = if y.is_finite() { ((y.max(0.0) / lh) * (buf_h as f64)).floor() as u32 } else { 0 };
    (bx.min(max_x), by.min(max_y))
}

fn normalize_srgb_u8_to_f64(rgb: (u8, u8, u8)) -> (f64, f64, f64) {
    (f64::from(rgb.0) / 255.0, f64::from(rgb.1) / 255.0, f64::from(rgb.2) / 255.0)
}

fn cleanup_overlay(overlay: &mut ActiveOverlay, client: &mut WaylandClient) {
    overlay.targets.clear();
    overlay.swapchain.clear(client);
    client.destroy_layer_surface(&overlay.ids);
}

fn finish_request(
    active: &mut Option<ActiveRequest>,
    client: &mut WaylandClient,
    reply: ScreenshotReply,
) {
    let Some(req) = active.take() else {
        return;
    };
    match req.phase {
        RequestPhase::WaitingConstraints { source_id, session_id } => {
            client.destroy_capture_session(source_id, session_id);
        }
        RequestPhase::WaitingFrame { source_id, session_id, frame_id, shm_buf } => {
            client.destroy_capture_frame(frame_id);
            client.destroy_capture_session(source_id, session_id);
            client.destroy_buffer(shm_buf.buffer_id);
            drop(shm_buf);
        }
        RequestPhase::ShowingOverlay { shm_buf, mut overlay } => {
            cleanup_overlay(&mut overlay, client);
            client.destroy_buffer(shm_buf.buffer_id);
            drop(shm_buf);
        }
    }
    let _ = req.reply_tx.try_send(reply);
}

fn present_active_overlay(
    client: &mut WaylandClient,
    gpu: &mut PortalGpuState,
    overlay: &mut ActiveOverlay,
    config: &ShellConfig,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let (scale, phys_w, phys_h) =
        compute_surface_size(&overlay.ids, overlay.scale_120, logical_w, logical_h);

    let modifiers = client
        .dmabuf_feedback()
        .map(|fb| fb.modifiers_for(proto::DRM_FORMAT_ARGB8888))
        .unwrap_or_default();

    let slot_idx = match overlay
        .swapchain
        .acquire(&gpu.gbm, client, phys_w, phys_h, &modifiers)
    {
        Ok(idx) => idx,
        Err(SwapchainError::Exhausted) => {
            overlay.dirty = true;
            return Ok(());
        }
        Err(err) => return Err(format!("swapchain acquire failed: {err}")),
    };

    let current_gen = overlay.swapchain.generation();
    if current_gen != overlay.swapchain_generation {
        overlay.targets.clear();
        overlay.swapchain_generation = current_gen;
    }
    if overlay.targets.len() <= slot_idx {
        overlay.targets.resize_with(slot_idx + 1, || None);
    }
    if overlay.targets[slot_idx].is_none() {
        let target = gpu
            .renderer
            .egl()
            .import_render_target(&overlay.swapchain.slot(slot_idx).bo)
            .map_err(|e| format!("EGL import render target failed: {e}"))?;
        overlay.targets[slot_idx] = Some(target);
    }

    overlay.dirty = false;
    let target = overlay.targets[slot_idx]
        .as_ref()
        .expect("render target initialized");

    gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
    overlay.view.render(
        config,
        phys_w as f32,
        phys_h as f32,
        scale,
        &mut gpu.renderer,
        &mut gpu.text,
    );
    gpu.renderer.end_frame();

    if !overlay.frame_pending {
        client.request_frame(overlay.ids.surface_id);
        overlay.frame_pending = true;
    }

    let wl_buffer_id = overlay.swapchain.slot(slot_idx).wl_buffer_id;
    client.present_buffer(
        &overlay.ids,
        overlay.pending_serial.take(),
        wl_buffer_id,
        logical_w,
        logical_h,
        phys_w,
        phys_h,
    );
    Ok(())
}

fn save_rgba_and_reply(rgba: &[u8], width: u32, height: u32) -> ScreenshotReply {
    let png = match screenshot::encode_rgba_to_png(rgba, width, height) {
        Ok(png) => png,
        Err(err) => return ScreenshotReply::Error(err),
    };
    match save_portal_screenshot_png(&png, None) {
        Ok(path) => ScreenshotReply::Uri(path_to_file_uri(&path)),
        Err(err) => ScreenshotReply::Error(err),
    }
}

fn start_request(
    client: &mut WaylandClient,
    active: &mut Option<ActiveRequest>,
    handle: zbus::OwnedObjectPath,
    kind: ScreenshotKind,
    reply_tx: async_channel::Sender<ScreenshotReply>,
) {
    if active.is_some() {
        let _ = reply_tx.try_send(ScreenshotReply::Error(
            "another screenshot operation is already in progress".to_string(),
        ));
        return;
    }

    let Some(output) = client.outputs().first().cloned() else {
        let _ =
            reply_tx.try_send(ScreenshotReply::Error("no Wayland output available".to_string()));
        return;
    };

    let (source_id, session_id) =
        match client.create_output_capture_session(output.wl_output_id, false) {
            Ok(ids) => ids,
            Err(err) => {
                let _ = reply_tx.try_send(ScreenshotReply::Error(format!(
                    "failed to create Wayland capture session: {err}"
                )));
                return;
            }
        };

    *active = Some(ActiveRequest {
        handle,
        kind,
        output,
        reply_tx,
        phase: RequestPhase::WaitingConstraints { source_id, session_id },
    });
}

fn handle_capture_frame_ready(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active: &mut Option<ActiveRequest>,
    frame_id: u32,
) {
    if !active.as_ref().is_some_and(
        |req| matches!(req.phase, RequestPhase::WaitingFrame { frame_id: f, .. } if f == frame_id),
    ) {
        return;
    }

    let mut req = active.take().expect("checked");
    let RequestPhase::WaitingFrame { source_id, session_id, frame_id, shm_buf } = req.phase else {
        unreachable!();
    };

    client.destroy_capture_frame(frame_id);
    client.destroy_capture_session(source_id, session_id);

    match req.kind {
        ScreenshotKind::Fullscreen => {
            let rgba = shm_buffer_to_rgba(
                shm_buf.as_bytes(),
                shm_buf.stride(),
                shm_buf.width,
                shm_buf.height,
                shm_buf.format,
            );
            let width = shm_buf.width;
            let height = shm_buf.height;
            client.destroy_buffer(shm_buf.buffer_id);
            drop(shm_buf);
            let _ = client.flush();

            let reply = match rgba {
                Some(rgba) => save_rgba_and_reply(&rgba, width, height),
                None => ScreenshotReply::Error(
                    "failed to decode captured SHM buffer to RGBA".to_string(),
                ),
            };
            let _ = req.reply_tx.try_send(reply);
        }
        ScreenshotKind::Interactive | ScreenshotKind::PickColor => {
            if gpu.is_none() {
                match PortalGpuState::init(client) {
                    Ok(state) => *gpu = Some(state),
                    Err(err) => {
                        client.destroy_buffer(shm_buf.buffer_id);
                        drop(shm_buf);
                        let _ = req.reply_tx.try_send(ScreenshotReply::Error(format!(
                            "failed to initialize portal GPU overlay renderer: {err}"
                        )));
                        return;
                    }
                }
            }

            let (namespace, view) = match req.kind {
                ScreenshotKind::Interactive => (
                    "tema-portal-screenshot",
                    OverlayView::Screenshot(ScreenshotOverlayView::new()),
                ),
                ScreenshotKind::PickColor => (
                    "tema-portal-colorpicker",
                    OverlayView::ColorPicker(ColorPickerOverlayView::new()),
                ),
                ScreenshotKind::Fullscreen => unreachable!(),
            };

            let ids = match client.create_layer_surface(
                Some(req.output.wl_output_id),
                zwlr_layer_shell_v1::LAYER_OVERLAY,
                namespace,
                0,
                0,
                Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                -1,
                zwlr_layer_surface_v1::KB_EXCLUSIVE,
            ) {
                Ok(ids) => ids,
                Err(err) => {
                    client.destroy_buffer(shm_buf.buffer_id);
                    drop(shm_buf);
                    let _ = req.reply_tx.try_send(ScreenshotReply::Error(format!(
                        "failed to create portal overlay surface: {err}"
                    )));
                    return;
                }
            };

            let swapchain = DmabufSwapchain::new();
            let swapchain_generation = swapchain.generation();
            let scale_120 = (req.output.scale.max(1) as u32) * 120;
            let output_logical_size =
                (req.output.width.max(1) as u32, req.output.height.max(1) as u32);
            req.phase = RequestPhase::ShowingOverlay {
                shm_buf,
                overlay: Box::new(ActiveOverlay {
                    ids,
                    output_logical_size,
                    scale_120,
                    configured: None,
                    pending_serial: None,
                    targets: Vec::new(),
                    swapchain,
                    swapchain_generation,
                    view,
                    pointer_enter_serial: None,
                    last_cursor_shape: None,
                    pointer_pos: None,
                    frame_pending: false,
                    dirty: false,
                }),
            };
            *active = Some(req);
        }
    }
}

fn sample_overlay_pixel(
    shm_buf: &ShmCaptureBuffer,
    logical_size: (u32, u32),
    x: f64,
    y: f64,
) -> Option<(u8, u8, u8)> {
    let (lw, lh) = logical_size;
    let (bx, by) = map_logical_to_buffer_coords(x, y, lw, lh, shm_buf.width, shm_buf.height);
    sample_shm_pixel_srgb(
        shm_buf.as_bytes(),
        shm_buf.stride(),
        shm_buf.width,
        shm_buf.height,
        shm_buf.format,
        bx,
        by,
    )
}

fn update_color_picker_motion(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active: &mut Option<ActiveRequest>,
    config: &ShellConfig,
    x: f64,
    y: f64,
) {
    let present_needed = {
        let Some(req) = active.as_mut() else {
            return;
        };
        let RequestPhase::ShowingOverlay { shm_buf, overlay } = &mut req.phase else {
            return;
        };
        overlay.pointer_pos = Some((x, y));
        let scale = effective_scale(&overlay.ids, overlay.scale_120);
        let logical_size = overlay.configured.unwrap_or(overlay.output_logical_size);
        match &mut overlay.view {
            OverlayView::Screenshot(view) => {
                if view.on_motion((x as f32) * scale, (y as f32) * scale) {
                    overlay.dirty = true;
                }
            }
            OverlayView::ColorPicker(view) => {
                let Some(rgb) = sample_overlay_pixel(shm_buf, logical_size, x, y) else {
                    return;
                };
                if view.on_motion((x as f32) * scale, (y as f32) * scale, rgb) {
                    overlay.dirty = true;
                }
            }
        }
        overlay.dirty && !overlay.frame_pending
    };

    if present_needed {
        if let Some(gpu_state) = gpu.as_mut() {
            let res = {
                let Some(req) = active.as_mut() else {
                    return;
                };
                let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase else {
                    return;
                };
                let Some((w, h)) = overlay.configured else {
                    return;
                };
                present_active_overlay(client, gpu_state, overlay, config, w, h)
            };
            if let Err(err) = res {
                finish_request(active, client, ScreenshotReply::Error(err));
            }
        }
    }
}

fn handle_shell_event(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active: &mut Option<ActiveRequest>,
    config: &ShellConfig,
    event: ShellEvent,
) {
    match event {
        ShellEvent::CaptureConstraints { session_id, constraints } => {
            let matches = active.as_ref().is_some_and(|req| {
                matches!(req.phase, RequestPhase::WaitingConstraints { session_id: s, .. } if s == session_id)
            });
            if !matches {
                return;
            }
            let Some(fmt) = select_capture_shm_format(&constraints) else {
                finish_request(
                    active,
                    client,
                    ScreenshotReply::Error(format!(
                        "unsupported or empty capture constraints for session {session_id}: {:?}",
                        constraints
                    )),
                );
                return;
            };
            let buf = match client.create_capture_shm_buffer(
                constraints.width,
                constraints.height,
                fmt,
            ) {
                Ok(buf) => buf,
                Err(err) => {
                    finish_request(
                        active,
                        client,
                        ScreenshotReply::Error(format!(
                            "create_capture_shm_buffer({}x{}, fmt={fmt}) failed: {err}",
                            constraints.width, constraints.height
                        )),
                    );
                    return;
                }
            };
            let frame_id = client.start_capture_frame(
                session_id,
                buf.buffer_id,
                constraints.width,
                constraints.height,
                true,
            );
            if let Some(req) = active.as_mut() {
                if let RequestPhase::WaitingConstraints { source_id, session_id } = req.phase {
                    req.phase = RequestPhase::WaitingFrame {
                        source_id,
                        session_id,
                        frame_id,
                        shm_buf: buf,
                    };
                }
            }
        }
        ShellEvent::CaptureFrameReady { frame_id } => {
            handle_capture_frame_ready(client, gpu, active, frame_id);
        }
        ShellEvent::CaptureFrameFailed { frame_id, reason } => {
            let matches = active.as_ref().is_some_and(|req| {
                matches!(req.phase, RequestPhase::WaitingFrame { frame_id: f, .. } if f == frame_id)
            });
            if matches {
                finish_request(
                    active,
                    client,
                    ScreenshotReply::Error(format!("capture frame failed (reason {reason})")),
                );
            }
        }
        ShellEvent::CaptureSessionStopped { session_id } => {
            let matches = active.as_ref().is_some_and(|req| match &req.phase {
                RequestPhase::WaitingConstraints { session_id: s, .. }
                | RequestPhase::WaitingFrame { session_id: s, .. } => *s == session_id,
                RequestPhase::ShowingOverlay { .. } => false,
            });
            if matches {
                finish_request(
                    active,
                    client,
                    ScreenshotReply::Error(
                        "capture session stopped before frame ready".to_string(),
                    ),
                );
            }
        }
        ShellEvent::OutputRemoved { wl_output_id } => {
            if active
                .as_ref()
                .is_some_and(|req| req.output.wl_output_id == wl_output_id)
            {
                finish_request(
                    active,
                    client,
                    ScreenshotReply::Error("target Wayland output was removed".to_string()),
                );
            }
        }
        ShellEvent::LayerConfigured { surface_id, serial, width, height } => {
            let res = {
                let Some(req) = active.as_mut() else {
                    return;
                };
                let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase else {
                    return;
                };
                if overlay.ids.surface_id != surface_id {
                    return;
                }
                let w = if width == 0 { overlay.output_logical_size.0 } else { width };
                let h = if height == 0 { overlay.output_logical_size.1 } else { height };
                overlay.configured = Some((w, h));
                overlay.pending_serial = Some(serial);
                let Some(gpu_state) = gpu.as_mut() else {
                    return;
                };
                present_active_overlay(client, gpu_state, overlay, config, w, h)
            };
            if let Err(err) = res {
                finish_request(active, client, ScreenshotReply::Error(err));
            }
        }
        ShellEvent::LayerClosed { surface_id } => {
            let matches = active.as_ref().is_some_and(|req| {
                matches!(&req.phase, RequestPhase::ShowingOverlay { overlay, .. } if overlay.ids.surface_id == surface_id)
            });
            if matches {
                finish_request(active, client, ScreenshotReply::Cancelled);
            }
        }
        ShellEvent::FractionalScale { surface_id, scale_120 } => {
            let res = {
                let Some(req) = active.as_mut() else {
                    return;
                };
                let RequestPhase::ShowingOverlay { shm_buf, overlay } = &mut req.phase else {
                    return;
                };
                if overlay.ids.surface_id != surface_id {
                    return;
                }
                overlay.scale_120 = scale_120;
                let logical_size = overlay.configured.unwrap_or(overlay.output_logical_size);
                let scale = effective_scale(&overlay.ids, overlay.scale_120);
                if let (OverlayView::ColorPicker(view), Some((px, py))) =
                    (&mut overlay.view, overlay.pointer_pos)
                {
                    if let Some(rgb) = sample_overlay_pixel(shm_buf, logical_size, px, py) {
                        view.on_motion((px as f32) * scale, (py as f32) * scale, rgb);
                    }
                }
                overlay.dirty = true;
                if overlay.frame_pending {
                    return;
                }
                let (Some((w, h)), Some(gpu_state)) = (overlay.configured, gpu.as_mut()) else {
                    return;
                };
                present_active_overlay(client, gpu_state, overlay, config, w, h)
            };
            if let Err(err) = res {
                finish_request(active, client, ScreenshotReply::Error(err));
            }
        }
        ShellEvent::BufferReleased { buffer_id } => {
            let res = {
                let Some(req) = active.as_mut() else {
                    return;
                };
                let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase else {
                    return;
                };
                if !overlay.swapchain.mark_released(buffer_id) {
                    return;
                }
                if !overlay.dirty || overlay.frame_pending {
                    return;
                }
                let (Some((w, h)), Some(gpu_state)) = (overlay.configured, gpu.as_mut()) else {
                    return;
                };
                present_active_overlay(client, gpu_state, overlay, config, w, h)
            };
            if let Err(err) = res {
                finish_request(active, client, ScreenshotReply::Error(err));
            }
        }
        ShellEvent::FrameDone { surface_id } => {
            let res = {
                let Some(req) = active.as_mut() else {
                    return;
                };
                let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase else {
                    return;
                };
                if overlay.ids.surface_id != surface_id {
                    return;
                }
                overlay.frame_pending = false;
                if !overlay.dirty {
                    return;
                }
                let (Some((w, h)), Some(gpu_state)) = (overlay.configured, gpu.as_mut()) else {
                    return;
                };
                present_active_overlay(client, gpu_state, overlay, config, w, h)
            };
            if let Err(err) = res {
                finish_request(active, client, ScreenshotReply::Error(err));
            }
        }
        ShellEvent::PointerEnter { surface_id, serial, x, y } => {
            let matches = active.as_ref().is_some_and(|req| {
                matches!(&req.phase, RequestPhase::ShowingOverlay { overlay, .. } if overlay.ids.surface_id == surface_id)
            });
            if !matches {
                return;
            }
            if let Some(req) = active.as_mut() {
                if let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase {
                    overlay.pointer_enter_serial = Some(serial);
                    let shape = wp_cursor_shape_device_v1::SHAPE_CROSSHAIR;
                    client.set_cursor_shape(serial, shape);
                    overlay.last_cursor_shape = Some(shape);
                }
            }
            update_color_picker_motion(client, gpu, active, config, x, y);
        }
        ShellEvent::PointerMotion { surface_id, x, y } => {
            let matches = active.as_ref().is_some_and(|req| {
                matches!(&req.phase, RequestPhase::ShowingOverlay { overlay, .. } if overlay.ids.surface_id == surface_id)
            });
            if !matches {
                return;
            }
            if let Some(req) = active.as_mut() {
                if let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase {
                    if let Some(serial) = overlay.pointer_enter_serial {
                        let shape = wp_cursor_shape_device_v1::SHAPE_CROSSHAIR;
                        if overlay.last_cursor_shape != Some(shape) {
                            client.set_cursor_shape(serial, shape);
                            overlay.last_cursor_shape = Some(shape);
                        }
                    }
                }
            }
            update_color_picker_motion(client, gpu, active, config, x, y);
        }
        ShellEvent::PointerLeave { surface_id } => {
            if let Some(req) = active.as_mut() {
                if let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase {
                    if overlay.ids.surface_id == surface_id {
                        overlay.pointer_enter_serial = None;
                        overlay.last_cursor_shape = None;
                        overlay.pointer_pos = None;
                    }
                }
            }
        }
        ShellEvent::PointerButton { surface_id, button, pressed } => {
            let matches = active.as_ref().is_some_and(|req| {
                matches!(&req.phase, RequestPhase::ShowingOverlay { overlay, .. } if overlay.ids.surface_id == surface_id)
            });
            if !matches {
                return;
            }

            if pressed && button == wl_pointer::BTN_RIGHT {
                finish_request(active, client, ScreenshotReply::Cancelled);
                return;
            }
            if button != wl_pointer::BTN_LEFT {
                return;
            }

            let is_picker = active.as_ref().is_some_and(|req| {
                req.kind == ScreenshotKind::PickColor
                    && matches!(req.phase, RequestPhase::ShowingOverlay { .. })
            });

            if is_picker {
                if !pressed {
                    return;
                }
                let sampled = active.as_ref().and_then(|req| {
                    let RequestPhase::ShowingOverlay { shm_buf, overlay } = &req.phase else {
                        return None;
                    };
                    let (x, y) = overlay.pointer_pos?;
                    let logical_size = overlay.configured.unwrap_or(overlay.output_logical_size);
                    sample_overlay_pixel(shm_buf, logical_size, x, y)
                });
                if let Some(rgb) = sampled {
                    let color = normalize_srgb_u8_to_f64(rgb);
                    finish_request(active, client, ScreenshotReply::Color(color));
                }
                return;
            }

            if pressed {
                let res = {
                    let Some(req) = active.as_mut() else {
                        return;
                    };
                    let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase else {
                        return;
                    };
                    let Some((x, y)) = overlay.pointer_pos else {
                        return;
                    };
                    if let OverlayView::Screenshot(view) = &mut overlay.view {
                        let scale = effective_scale(&overlay.ids, overlay.scale_120);
                        view.on_press((x as f32) * scale, (y as f32) * scale);
                        overlay.dirty = true;
                    }
                    if overlay.frame_pending {
                        return;
                    }
                    let (Some((w, h)), Some(gpu_state)) = (overlay.configured, gpu.as_mut()) else {
                        return;
                    };
                    present_active_overlay(client, gpu_state, overlay, config, w, h)
                };
                if let Err(err) = res {
                    finish_request(active, client, ScreenshotReply::Error(err));
                }
                return;
            }

            // Left button released on interactive Screenshot overlay.
            let selection = active.as_mut().and_then(|req| {
                let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase else {
                    return None;
                };
                let OverlayView::Screenshot(view) = &mut overlay.view else {
                    return None;
                };
                view.on_release().map(|rect| {
                    let (lw, lh) = overlay.configured.unwrap_or(overlay.output_logical_size);
                    let (_, surf_phys_w, surf_phys_h) =
                        compute_surface_size(&overlay.ids, overlay.scale_120, lw, lh);
                    (rect, surf_phys_w, surf_phys_h)
                })
            });

            if let Some((rect, surf_phys_w, surf_phys_h)) = selection {
                let req = active.take().expect("checked");
                let RequestPhase::ShowingOverlay { shm_buf, mut overlay } = req.phase else {
                    unreachable!();
                };
                let buf_w = shm_buf.width;
                let buf_h = shm_buf.height;
                let rgba = shm_buffer_to_rgba(
                    shm_buf.as_bytes(),
                    shm_buf.stride(),
                    buf_w,
                    buf_h,
                    shm_buf.format,
                );
                cleanup_overlay(&mut overlay, client);
                client.destroy_buffer(shm_buf.buffer_id);
                drop(shm_buf);
                let _ = client.flush();

                let crop_rect = scale_crop_rect(rect, surf_phys_w, surf_phys_h, buf_w, buf_h);
                let reply = match rgba {
                    Some(rgba) => match screenshot::crop_rgba(&rgba, buf_w, buf_h, crop_rect) {
                        Ok((cropped, cw, ch)) => save_rgba_and_reply(&cropped, cw, ch),
                        Err(err) => ScreenshotReply::Error(err),
                    },
                    None => ScreenshotReply::Error(
                        "failed to decode captured SHM buffer to RGBA".to_string(),
                    ),
                };
                let _ = req.reply_tx.try_send(reply);
            } else {
                let res = {
                    let Some(req) = active.as_mut() else {
                        return;
                    };
                    let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase else {
                        return;
                    };
                    overlay.dirty = true;
                    if overlay.frame_pending {
                        return;
                    }
                    let (Some((w, h)), Some(gpu_state)) = (overlay.configured, gpu.as_mut()) else {
                        return;
                    };
                    present_active_overlay(client, gpu_state, overlay, config, w, h)
                };
                if let Err(err) = res {
                    finish_request(active, client, ScreenshotReply::Error(err));
                }
            }
        }
        ShellEvent::Key { keysym, pressed: true, .. } => {
            if !active
                .as_ref()
                .is_some_and(|req| matches!(req.phase, RequestPhase::ShowingOverlay { .. }))
            {
                return;
            }
            if keysym == keysyms::KEY_Escape {
                finish_request(active, client, ScreenshotReply::Cancelled);
                return;
            }
            if matches!(keysym, keysyms::KEY_Return | keysyms::KEY_KP_Enter)
                && active
                    .as_ref()
                    .is_some_and(|req| req.kind == ScreenshotKind::Interactive)
            {
                let req = active.take().expect("checked");
                let RequestPhase::ShowingOverlay { shm_buf, mut overlay } = req.phase else {
                    unreachable!();
                };
                let buf_w = shm_buf.width;
                let buf_h = shm_buf.height;
                let rgba = shm_buffer_to_rgba(
                    shm_buf.as_bytes(),
                    shm_buf.stride(),
                    buf_w,
                    buf_h,
                    shm_buf.format,
                );
                cleanup_overlay(&mut overlay, client);
                client.destroy_buffer(shm_buf.buffer_id);
                drop(shm_buf);
                let _ = client.flush();

                let reply = match rgba {
                    Some(rgba) => save_rgba_and_reply(&rgba, buf_w, buf_h),
                    None => ScreenshotReply::Error(
                        "failed to decode captured SHM buffer to RGBA".to_string(),
                    ),
                };
                let _ = req.reply_tx.try_send(reply);
            }
        }
        _ => {}
    }
}

fn run_worker_loop(
    client: &mut WaylandClient,
    mut config: ShellConfig,
    wakeup_read_fd: OwnedFd,
    work_rx: async_channel::Receiver<ScreenshotWork>,
    config_rx: async_channel::Receiver<ShellConfig>,
    shutdown_rx: async_channel::Receiver<()>,
) {
    let mut gpu: Option<PortalGpuState> = None;
    let mut active: Option<ActiveRequest> = None;

    loop {
        if let Err(err) = client.flush() {
            log::warn!("portal Wayland flush failed: {err}");
            finish_request(
                &mut active,
                client,
                ScreenshotReply::Error(format!("Wayland flush failed: {err}")),
            );
            break;
        }

        let mut wl_events = PollFlags::POLLIN;
        if client.has_pending_write() {
            wl_events |= PollFlags::POLLOUT;
        }

        let (wl_revents, wakeup_revents) = {
            // SAFETY: `client` owns the socket fd and stays alive for the duration of `poll()`.
            let wl_fd = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
            let mut pollfds = [
                PollFd::new(wl_fd, wl_events),
                PollFd::new(wakeup_read_fd.as_fd(), PollFlags::POLLIN),
            ];

            match poll(&mut pollfds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(err) => {
                    log::warn!("portal Wayland poll failed: {err}");
                    finish_request(
                        &mut active,
                        client,
                        ScreenshotReply::Error(format!("Wayland poll failed: {err}")),
                    );
                    break;
                }
            }

            (
                pollfds[0].revents().unwrap_or_else(PollFlags::empty),
                pollfds[1].revents().unwrap_or_else(PollFlags::empty),
            )
        };

        if wl_revents.intersects(PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP) {
            match client.dispatch_pending() {
                Ok(events) => {
                    for event in events {
                        handle_shell_event(client, &mut gpu, &mut active, &config, event);
                    }
                }
                Err(err) => {
                    log::warn!("portal Wayland dispatch failed: {err}");
                    finish_request(
                        &mut active,
                        client,
                        ScreenshotReply::Error(format!("Wayland connection closed: {err}")),
                    );
                    break;
                }
            }
        }

        if wakeup_revents.intersects(PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP) {
            drain_pipe(wakeup_read_fd.as_fd());

            if shutdown_rx.try_recv().is_ok() {
                finish_request(&mut active, client, ScreenshotReply::Cancelled);
                let _ = client.flush();
                break;
            }

            let mut config_updated = false;
            while let Ok(next_cfg) = config_rx.try_recv() {
                config = next_cfg;
                config_updated = true;
            }
            if config_updated {
                if let (Some(req), Some(gpu_state)) = (active.as_mut(), gpu.as_mut()) {
                    if let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase {
                        overlay.dirty = true;
                        if !overlay.frame_pending {
                            if let Some((w, h)) = overlay.configured {
                                if let Err(err) = present_active_overlay(
                                    client, gpu_state, overlay, &config, w, h,
                                ) {
                                    finish_request(
                                        &mut active,
                                        client,
                                        ScreenshotReply::Error(err),
                                    );
                                }
                            }
                        }
                    }
                }
            }

            while let Ok(work) = work_rx.try_recv() {
                match work {
                    ScreenshotWork::Start { handle, kind, reply_tx } => {
                        start_request(client, &mut active, handle, kind, reply_tx);
                    }
                    ScreenshotWork::Cancel { handle } => {
                        if active.as_ref().is_some_and(|req| req.handle == handle) {
                            finish_request(&mut active, client, ScreenshotReply::Cancelled);
                        }
                    }
                }
            }
        }
    }

    finish_request(&mut active, client, ScreenshotReply::Cancelled);
    let _ = client.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_capture_shm_format_prefers_xrgb8888_and_rejects_empty() {
        let both = CaptureConstraints {
            width: 1920,
            height: 1080,
            shm_formats: vec![wl_shm::FORMAT_ARGB8888, wl_shm::FORMAT_XRGB8888],
            dmabuf_device: None,
            dmabuf_formats: Vec::new(),
        };
        assert_eq!(select_capture_shm_format(&both), Some(wl_shm::FORMAT_XRGB8888));

        let argb_only =
            CaptureConstraints { shm_formats: vec![wl_shm::FORMAT_ARGB8888], ..both.clone() };
        assert_eq!(select_capture_shm_format(&argb_only), Some(wl_shm::FORMAT_ARGB8888));

        let unsupported = CaptureConstraints { shm_formats: vec![0x1234], ..both.clone() };
        assert_eq!(select_capture_shm_format(&unsupported), None);

        let zero_w = CaptureConstraints { width: 0, ..both.clone() };
        assert_eq!(select_capture_shm_format(&zero_w), None);

        let zero_h = CaptureConstraints { height: 0, ..both };
        assert_eq!(select_capture_shm_format(&zero_h), None);
    }

    #[test]
    fn coordinate_scaling_and_srgb_normalization() {
        assert_eq!(compute_surface_size_inner(true, 180, 1280, 720), (1.5, 1920, 1080));
        assert_eq!(compute_surface_size_inner(false, 180, 1280, 720), (1.0, 1280, 720));

        assert_eq!(
            scale_crop_rect((100, 50, 200, 100), 1920, 1080, 3840, 2160),
            CropRect { x: 200, y: 100, width: 400, height: 200 }
        );
        assert_eq!(
            scale_crop_rect((10, 20, 30, 40), 1920, 1080, 1920, 1080),
            CropRect { x: 10, y: 20, width: 30, height: 40 }
        );

        assert_eq!(map_logical_to_buffer_coords(100.5, 50.25, 1920, 1080, 3840, 2160), (201, 100));
        assert_eq!(
            map_logical_to_buffer_coords(1920.0, 1080.0, 1920, 1080, 3840, 2160),
            (3839, 2159)
        );
        assert_eq!(map_logical_to_buffer_coords(-5.0, f64::NAN, 1920, 1080, 1920, 1080), (0, 0));

        assert_eq!(normalize_srgb_u8_to_f64((0, 255, 51)), (0.0, 1.0, 51.0 / 255.0));
    }
}
