use std::{
    collections::{HashMap, HashSet, VecDeque},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    rc::Rc,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use {
    nix::{
        errno::Errno,
        poll::{poll, PollFd, PollFlags, PollTimeout},
    },
    xkbcommon::xkb::keysyms,
};

use {
    super::{
        inhibit::InhibitWork,
        pipewire_stream::{
            drm_format_to_shm_format, drm_format_to_spa_video_format, CursorMetaState,
            NegotiatedBufferKind, PipeWireStreamHandle, PwPlaneDescriptor, PwSlotDescriptor,
            PwStreamCommand, PwStreamEvent, StreamVideoSpec,
        },
        screencast::{
            RestoreSourceDescriptor, ScreenCastReplyFn, ScreenCastSelectOptions,
            ScreenCastSourceTarget, ScreenCastStartReply, ScreenCastWork, StartedStreamInfo,
            CURSOR_MODE_EMBEDDED, CURSOR_MODE_METADATA, SOURCE_TYPE_MONITOR, SOURCE_TYPE_WINDOW,
        },
        screenshot::{
            path_to_file_uri, sample_shm_pixel_srgb, save_portal_screenshot_png,
            shm_buffer_to_rgba, ScreenshotKind, ScreenshotReply, ScreenshotReplyFn, ScreenshotWork,
        },
    },
    crate::{
        config::{Rgba, ShellConfig},
        render::{
            DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GbmBo, GlesRenderer,
            GlesTexture, SwapchainError, TextEngine, COMPACT_ATLAS_SIZE,
        },
        screenshot::{self, CropRect},
        ui::{
            monitor_item_id, window_item_id, ColorPickerOverlayView, HitId, PopupBackdrop,
            PortalConsentAction, PortalConsentModalView, PortalConsentRequest,
            ScreenCastPickerAction, ScreenCastPickerConfig, ScreenCastPickerItem,
            ScreenCastPickerModalView, ScreenCastPickerTab, ScreenshotOverlayView,
            PORTAL_CONSENT_LOGICAL_H, PORTAL_CONSENT_LOGICAL_W, SCREENCAST_PICKER_LOGICAL_H,
            SCREENCAST_PICKER_LOGICAL_W,
        },
        wayland::{
            client::{
                CaptureConstraints, CursorSessionEvent, ForeignToplevelInfo, LayerSurfaceIds,
                OutputInfo, ShellEvent, WaylandClient,
            },
            proto::{
                self, ext_image_copy_capture_frame_v1, wl_pointer, wl_shm,
                wp_cursor_shape_device_v1, zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor,
            },
            shm::{ShmBuffer, ShmCaptureBuffer},
        },
    },
};

const SCREENCAST_SLOT_COUNT: usize = 3;

/// Tear down idle EGL/GLES and GBM state after this duration with no active
/// screenshot, modal, queued modal, or screencast stream.
const PORTAL_GPU_IDLE_GRACE: Duration = Duration::from_secs(30);

/// Tear down the `portal-wayland` thread and Wayland connection after this
/// duration with no active request, modal, screencast stream, or idle inhibit.
const PORTAL_WORKER_IDLE_GRACE: Duration = Duration::from_secs(30);

fn next_gpu_idle_deadline(
    current: Option<Instant>,
    has_gpu_or_gbm: bool,
    is_busy: bool,
    now: Instant,
    grace: Duration,
) -> Option<Instant> {
    if !has_gpu_or_gbm || is_busy {
        None
    } else {
        Some(current.unwrap_or_else(|| now + grace))
    }
}

/// Returns `(gpu_busy, worker_busy)` across all 5 active-work classes.
/// `inhibit_active` inhibits worker teardown while leaving GPU/GBM teardown eligible.
fn portal_busy_flags(
    has_active_request: bool,
    has_active_modal: bool,
    has_queued_modals: bool,
    screencast_active: bool,
    inhibit_active: bool,
) -> (bool, bool) {
    let gpu_busy = has_active_request || has_active_modal || has_queued_modals || screencast_active;
    let worker_busy = gpu_busy || inhibit_active;
    (gpu_busy, worker_busy)
}

fn next_worker_idle_deadline(
    current: Option<Instant>,
    worker_busy: bool,
    now: Instant,
    grace: Duration,
) -> Option<Instant> {
    if worker_busy {
        None
    } else {
        Some(current.unwrap_or(now + grace))
    }
}

pub type ConsentReplyFn = Arc<dyn Fn(ConsentReply) + Send + Sync>;

pub enum ConsentWork {
    Prompt { handle: String, request: PortalConsentRequest, on_reply: ConsentReplyFn },
    Cancel { handle: String },
}

impl std::fmt::Debug for ConsentWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prompt { handle, request, .. } => f
                .debug_struct("Prompt")
                .field("handle", handle)
                .field("request", request)
                .finish_non_exhaustive(),
            Self::Cancel { handle } => f.debug_struct("Cancel").field("handle", handle).finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsentReply {
    Allowed { remember: bool },
    Denied,
    Error,
}

enum WorkerWork {
    Screenshot(ScreenshotWork),
    ScreenCast(ScreenCastWork),
    Inhibit(InhibitWork),
    Consent(ConsentWork),
    UpdateConfig(ShellConfig),
    Shutdown,
}

struct WorkerMailbox {
    inner: Mutex<WorkerMailboxInner>,
}

struct WorkerMailboxInner {
    closed: bool,
    queue: VecDeque<WorkerWork>,
}

impl WorkerMailbox {
    fn new() -> Self {
        Self {
            inner: Mutex::new(WorkerMailboxInner { closed: false, queue: VecDeque::new() }),
        }
    }

    fn try_send(&self, work: WorkerWork) -> Result<(), WorkerWork> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.closed {
            return Err(work);
        }
        inner.queue.push_back(work);
        Ok(())
    }

    fn drain(&self) -> Vec<WorkerWork> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.queue.drain(..).collect()
    }

    fn try_close_if_empty(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !inner.queue.is_empty() {
            return false;
        }
        inner.closed = true;
        true
    }

    fn close_and_drain(&self) -> Vec<WorkerWork> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.closed = true;
        inner.queue.drain(..).collect()
    }
}

struct ActiveWorker {
    generation: u64,
    mailbox: Arc<WorkerMailbox>,
    wakeup_fd: Arc<OwnedFd>,
    thread: thread::JoinHandle<()>,
}

#[cfg(test)]
type WorkerSpawner = Arc<
    dyn Fn(
            u64,
            ShellConfig,
            Arc<WorkerMailbox>,
            OwnedFd,
            Arc<OwnedFd>,
            Arc<dyn Fn(String) + Send + Sync>,
            Arc<dyn Fn(u64) + Send + Sync>,
        ) -> Result<thread::JoinHandle<()>, String>
        + Send
        + Sync,
>;

struct LazyWorkerState {
    active: Option<ActiveWorker>,
    next_generation: u64,
    latest_config: ShellConfig,
    on_session_closed: Arc<dyn Fn(String) + Send + Sync>,
    on_worker_exit: Arc<dyn Fn(u64) + Send + Sync>,
    shut_down: bool,
    #[cfg(test)]
    spawner: Option<WorkerSpawner>,
}

struct WorkerExitGuard {
    generation: u64,
    mailbox: Arc<WorkerMailbox>,
    on_worker_exit: Arc<dyn Fn(u64) + Send + Sync>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        for work in self.mailbox.close_and_drain() {
            match work {
                WorkerWork::Screenshot(ScreenshotWork::Start { on_reply, .. }) => {
                    on_reply(ScreenshotReply::Error("portal Wayland worker exited".into()));
                }
                WorkerWork::ScreenCast(ScreenCastWork::StartSession { on_reply, .. }) => {
                    on_reply(ScreenCastStartReply::Error("portal Wayland worker exited".into()));
                }
                WorkerWork::Consent(ConsentWork::Prompt { on_reply, .. }) => {
                    on_reply(ConsentReply::Error);
                }
                WorkerWork::Screenshot(ScreenshotWork::Cancel { .. })
                | WorkerWork::ScreenCast(
                    ScreenCastWork::CancelRequest { .. } | ScreenCastWork::StopSession { .. },
                )
                | WorkerWork::Inhibit(_)
                | WorkerWork::Consent(ConsentWork::Cancel { .. })
                | WorkerWork::UpdateConfig(_)
                | WorkerWork::Shutdown => {}
            }
        }
        crate::mem_hygiene::trim_glibc_heap();
        (self.on_worker_exit)(self.generation);
    }
}

fn spawn_real_worker(
    generation: u64,
    initial_config: ShellConfig,
    mailbox: Arc<WorkerMailbox>,
    wakeup_read_fd: OwnedFd,
    wakeup_write_fd: Arc<OwnedFd>,
    on_session_closed: Arc<dyn Fn(String) + Send + Sync>,
    on_worker_exit: Arc<dyn Fn(u64) + Send + Sync>,
) -> Result<thread::JoinHandle<()>, String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let thread = thread::Builder::new()
        .name("portal-wayland".to_string())
        .spawn(move || {
            let client = match WaylandClient::connect() {
                Ok(client) => {
                    let _ = ready_tx.send(Ok(()));
                    client
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("Wayland connect failed: {err}")));
                    return;
                }
            };

            let _exit_guard =
                WorkerExitGuard { generation, mailbox: Arc::clone(&mailbox), on_worker_exit };
            run_worker_loop(
                client,
                initial_config,
                wakeup_read_fd,
                wakeup_write_fd,
                mailbox,
                on_session_closed,
            );
        })
        .map_err(|e| format!("failed to spawn portal-wayland thread: {e}"))?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(thread),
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

fn spawn_worker_locked(state: &mut LazyWorkerState) -> Result<ActiveWorker, String> {
    let (wakeup_read_fd, wakeup_write_fd) = create_wakeup_pipe()?;
    let wakeup_fd = Arc::new(wakeup_write_fd);
    let generation = state.next_generation;
    state.next_generation += 1;

    let mailbox = Arc::new(WorkerMailbox::new());
    let config = state.latest_config.clone();
    let on_session_closed = Arc::clone(&state.on_session_closed);
    let on_worker_exit = Arc::clone(&state.on_worker_exit);
    let worker_wakeup_fd = Arc::clone(&wakeup_fd);
    let worker_mailbox = Arc::clone(&mailbox);

    #[cfg(test)]
    let thread = if let Some(spawner) = state.spawner.as_ref() {
        spawner(
            generation,
            config,
            worker_mailbox,
            wakeup_read_fd,
            worker_wakeup_fd,
            on_session_closed,
            on_worker_exit,
        )?
    } else {
        spawn_real_worker(
            generation,
            config,
            worker_mailbox,
            wakeup_read_fd,
            worker_wakeup_fd,
            on_session_closed,
            on_worker_exit,
        )?
    };

    #[cfg(not(test))]
    let thread = spawn_real_worker(
        generation,
        config,
        worker_mailbox,
        wakeup_read_fd,
        worker_wakeup_fd,
        on_session_closed,
        on_worker_exit,
    )?;

    Ok(ActiveWorker { generation, mailbox, wakeup_fd, thread })
}

/// Cloneable `Send + Sync` sender handle for pushing work to the lazy `"portal-wayland"` thread.
#[derive(Clone)]
pub struct PortalWaylandSender {
    state: Arc<Mutex<LazyWorkerState>>,
}

impl PortalWaylandSender {
    fn send_with_spawn(&self, mut work: WorkerWork) -> bool {
        let mut spawned_once = false;
        loop {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.shut_down {
                return false;
            }
            if state
                .active
                .as_ref()
                .is_some_and(|w| w.thread.is_finished())
            {
                let old = state.active.take().expect("checked is_some");
                drop(state);
                let _ = old.thread.join();
                continue;
            }
            if let Some(worker) = state.active.as_ref() {
                match worker.mailbox.try_send(work) {
                    Ok(()) => {
                        write_wakeup_byte(&worker.wakeup_fd);
                        return true;
                    }
                    Err(unsent) => {
                        work = unsent;
                        let old = state.active.take().expect("checked is_some");
                        drop(state);
                        let _ = old.thread.join();
                        continue;
                    }
                }
            }
            if spawned_once {
                return false;
            }
            spawned_once = true;
            match spawn_worker_locked(&mut state) {
                Ok(worker) => {
                    state.active = Some(worker);
                    let worker = state.active.as_ref().expect("just inserted");
                    match worker.mailbox.try_send(work) {
                        Ok(()) => {
                            write_wakeup_byte(&worker.wakeup_fd);
                            return true;
                        }
                        Err(unsent) => {
                            work = unsent;
                            let old = state.active.take().expect("just inserted");
                            drop(state);
                            let _ = old.thread.join();
                            continue;
                        }
                    }
                }
                Err(err) => {
                    log::warn!("portal Wayland lazy spawn failed: {err}");
                    return false;
                }
            }
        }
    }

    fn send_if_active(&self, work: WorkerWork) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.shut_down {
            return false;
        }
        if state
            .active
            .as_ref()
            .is_some_and(|w| w.thread.is_finished())
        {
            let old = state.active.take().expect("checked is_some");
            drop(state);
            let _ = old.thread.join();
            return false;
        }
        let Some(worker) = state.active.as_ref() else {
            return false;
        };
        if worker.mailbox.try_send(work).is_ok() {
            write_wakeup_byte(&worker.wakeup_fd);
            true
        } else {
            false
        }
    }

    pub fn send_screenshot(&self, work: ScreenshotWork) -> bool {
        match work {
            w @ ScreenshotWork::Start { .. } => self.send_with_spawn(WorkerWork::Screenshot(w)),
            w @ ScreenshotWork::Cancel { .. } => self.send_if_active(WorkerWork::Screenshot(w)),
        }
    }

    pub fn send_screencast(&self, work: ScreenCastWork) -> bool {
        match work {
            w @ ScreenCastWork::StartSession { .. } => {
                self.send_with_spawn(WorkerWork::ScreenCast(w))
            }
            w @ (ScreenCastWork::CancelRequest { .. } | ScreenCastWork::StopSession { .. }) => {
                self.send_if_active(WorkerWork::ScreenCast(w))
            }
        }
    }

    pub fn send_inhibit(&self, work: InhibitWork) -> bool {
        match work {
            w @ InhibitWork::AcquireIdle { .. } => self.send_with_spawn(WorkerWork::Inhibit(w)),
            w @ InhibitWork::ReleaseIdle { .. } => self.send_if_active(WorkerWork::Inhibit(w)),
        }
    }

    pub fn send_consent(&self, work: ConsentWork) -> bool {
        match work {
            w @ ConsentWork::Prompt { .. } => self.send_with_spawn(WorkerWork::Consent(w)),
            w @ ConsentWork::Cancel { .. } => self.send_if_active(WorkerWork::Consent(w)),
        }
    }

    pub fn update_config(&self, config: ShellConfig) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.latest_config = config.clone();
        if state.shut_down {
            return;
        }
        if let Some(worker) = state.active.as_ref() {
            if worker
                .mailbox
                .try_send(WorkerWork::UpdateConfig(config))
                .is_ok()
            {
                write_wakeup_byte(&worker.wakeup_fd);
            }
        }
    }

    pub fn reap_exited(&self, generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .active
            .as_ref()
            .is_some_and(|w| w.generation == generation)
        {
            let worker = state.active.take().expect("checked is_some");
            drop(state);
            let _ = worker.thread.join();
        }
    }
}

/// Lazy handle to the `"portal-wayland"` worker backing `Screenshot` / `PickColor` / `ScreenCast` / `Inhibit` / `Consent`.
pub struct PortalWaylandHandle {
    sender: PortalWaylandSender,
}

impl PortalWaylandHandle {
    /// Create a lazy handle without spawning a worker thread or connecting to Wayland yet.
    pub fn new_lazy(
        initial_config: ShellConfig,
        on_session_closed: Arc<dyn Fn(String) + Send + Sync>,
        on_worker_exit: Arc<dyn Fn(u64) + Send + Sync>,
    ) -> Self {
        Self {
            sender: PortalWaylandSender {
                state: Arc::new(Mutex::new(LazyWorkerState {
                    active: None,
                    next_generation: 1,
                    latest_config: initial_config,
                    on_session_closed,
                    on_worker_exit,
                    shut_down: false,
                    #[cfg(test)]
                    spawner: None,
                })),
            },
        }
    }

    #[cfg(test)]
    fn new_lazy_with_spawner(
        initial_config: ShellConfig,
        on_session_closed: Arc<dyn Fn(String) + Send + Sync>,
        on_worker_exit: Arc<dyn Fn(u64) + Send + Sync>,
        spawner: WorkerSpawner,
    ) -> Self {
        Self {
            sender: PortalWaylandSender {
                state: Arc::new(Mutex::new(LazyWorkerState {
                    active: None,
                    next_generation: 1,
                    latest_config: initial_config,
                    on_session_closed,
                    on_worker_exit,
                    shut_down: false,
                    spawner: Some(spawner),
                })),
            },
        }
    }

    /// Returns a cloneable sender handle for the Wayland worker thread.
    pub fn sender(&self) -> PortalWaylandSender {
        self.sender.clone()
    }

    /// Push an updated [`ShellConfig`] to the worker thread (or store it for the next lazy spawn).
    pub fn update_config(&self, config: ShellConfig) {
        self.sender.update_config(config);
    }

    /// Signal the worker thread (if running) to exit and wait for it to join cleanly.
    pub fn shutdown(&mut self) {
        let mut state = self.sender.state.lock().unwrap_or_else(|p| p.into_inner());
        state.shut_down = true;
        let active = state.active.take();
        drop(state);
        if let Some(worker) = active {
            let _ = worker.mailbox.try_send(WorkerWork::Shutdown);
            write_wakeup_byte(&worker.wakeup_fd);
            let _ = worker.thread.join();
        }
    }
}

impl Drop for PortalWaylandHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn ensure_gbm_allocator(
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    client: &WaylandClient,
    preferred_dev: Option<libc::dev_t>,
) -> Result<Rc<GbmAllocator>, String> {
    if let Some(alloc) = gbm_cache.as_ref() {
        return Ok(Rc::clone(alloc));
    }
    let fb_dev = client.dmabuf_feedback().and_then(|fb| fb.render_device());
    let dev = preferred_dev.or(fb_dev).ok_or_else(|| {
        if client.dmabuf_feedback().is_none() {
            "compositor did not advertise zwp_linux_dmabuf_v1 feedback".to_string()
        } else {
            "DMA-BUF feedback did not include a render device".to_string()
        }
    })?;

    let alloc = match GbmAllocator::open_device(dev) {
        Ok(alloc) => alloc,
        Err(err) => {
            if let Some(fallback_dev) = fb_dev.filter(|&d| d != dev) {
                GbmAllocator::open_device(fallback_dev)
                    .map_err(|fb_err| format!("GBM open_device failed: {fb_err}"))?
            } else {
                return Err(format!("GBM open_device failed: {err}"));
            }
        }
    };
    let rc = Rc::new(alloc);
    *gbm_cache = Some(Rc::clone(&rc));
    Ok(rc)
}

struct PortalGpuState {
    text: TextEngine,
    renderer: GlesRenderer,
    gbm: Rc<GbmAllocator>,
}

impl PortalGpuState {
    fn init(
        client: &WaylandClient,
        gbm_cache: &mut Option<Rc<GbmAllocator>>,
        primary_font: &str,
    ) -> Result<Self, String> {
        let gbm = ensure_gbm_allocator(gbm_cache, client, None)?;
        let egl = EglContext::new(Rc::clone(&gbm)).map_err(|e| format!("EGL init failed: {e}"))?;
        let renderer =
            GlesRenderer::new(egl).map_err(|e| format!("GLES3 renderer init failed: {e}"))?;
        Ok(Self {
            text: TextEngine::with_config(primary_font, COMPACT_ATLAS_SIZE),
            renderer,
            gbm,
        })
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
    handle: String,
    kind: ScreenshotKind,
    output: OutputInfo,
    on_reply: ScreenshotReplyFn,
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
    (req.on_reply)(reply);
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
    active_modal: &Option<ActiveModal>,
    handle: String,
    kind: ScreenshotKind,
    on_reply: ScreenshotReplyFn,
) {
    if active.is_some() {
        on_reply(ScreenshotReply::Error(
            "another screenshot operation is already in progress".to_string(),
        ));
        return;
    }
    if active_modal.is_some() {
        on_reply(ScreenshotReply::Error("another portal dialog is already open".to_string()));
        return;
    }

    let Some(output) = client.outputs().first().cloned() else {
        on_reply(ScreenshotReply::Error("no Wayland output available".to_string()));
        return;
    };

    let (source_id, session_id) =
        match client.create_output_capture_session(output.wl_output_id, false) {
            Ok(ids) => ids,
            Err(err) => {
                on_reply(ScreenshotReply::Error(format!(
                    "failed to create Wayland capture session: {err}"
                )));
                return;
            }
        };

    *active = Some(ActiveRequest {
        handle,
        kind,
        output,
        on_reply,
        phase: RequestPhase::WaitingConstraints { source_id, session_id },
    });
}

fn handle_capture_frame_ready(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    active: &mut Option<ActiveRequest>,
    frame_id: u32,
    primary_font: &str,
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
            (req.on_reply)(reply);
        }
        ScreenshotKind::Interactive | ScreenshotKind::PickColor => {
            if gpu.is_none() {
                match PortalGpuState::init(client, gbm_cache, primary_font) {
                    Ok(state) => *gpu = Some(state),
                    Err(err) => {
                        client.destroy_buffer(shm_buf.buffer_id);
                        drop(shm_buf);
                        (req.on_reply)(ScreenshotReply::Error(format!(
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
                    (req.on_reply)(ScreenshotReply::Error(format!(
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum ResolvedTarget {
    Monitor(OutputInfo),
    Window(ForeignToplevelInfo),
}

impl ResolvedTarget {
    fn source_type(&self) -> u32 {
        match self {
            Self::Monitor(_) => SOURCE_TYPE_MONITOR,
            Self::Window(_) => SOURCE_TYPE_WINDOW,
        }
    }

    fn mapping_id(&self) -> String {
        match self {
            Self::Monitor(out) => out.name.clone().unwrap_or_default(),
            Self::Window(_) => String::new(),
        }
    }

    fn to_restore_target(&self) -> ScreenCastSourceTarget {
        match self {
            Self::Monitor(out) => ScreenCastSourceTarget::Monitor {
                output_name: out.name.clone().unwrap_or_default(),
            },
            Self::Window(win) => ScreenCastSourceTarget::Window {
                identifier: win.identifier.clone(),
                app_id: win.app_id.clone(),
                title: win.title.clone(),
            },
        }
    }

    fn pw_stream_name(&self) -> String {
        match self {
            Self::Monitor(out) => match out.name.as_deref() {
                Some(name) if !name.is_empty() => format!("tema-monitor-{name}"),
                _ => format!("tema-monitor-{}", out.wl_output_id),
            },
            Self::Window(win) => {
                if !win.app_id.is_empty() {
                    format!("tema-window-{}", win.app_id)
                } else if !win.title.is_empty() {
                    format!("tema-window-{}", win.title)
                } else {
                    format!("tema-window-{}", win.handle_id)
                }
            }
        }
    }
}

fn resolve_restore_targets(
    outputs: &[OutputInfo],
    toplevels: &[ForeignToplevelInfo],
    can_capture_outputs: bool,
    can_capture_toplevels: bool,
    options: &ScreenCastSelectOptions,
) -> Vec<ResolvedTarget> {
    let allow_monitor = (options.source_types & SOURCE_TYPE_MONITOR) != 0 && can_capture_outputs;
    let allow_window = (options.source_types & SOURCE_TYPE_WINDOW) != 0 && can_capture_toplevels;

    let mut targets = Vec::new();
    let mut seen_outputs = Vec::new();
    let mut seen_windows = Vec::new();

    if let Some(ref restore) = options.restore_data {
        for item in &restore.sources {
            match item {
                ScreenCastSourceTarget::Monitor { output_name } if allow_monitor => {
                    if let Some(out) = outputs
                        .iter()
                        .find(|o| o.name.as_deref() == Some(output_name.as_str()))
                    {
                        if !seen_outputs.contains(&out.wl_output_id) {
                            seen_outputs.push(out.wl_output_id);
                            targets.push(ResolvedTarget::Monitor(out.clone()));
                        }
                    }
                }
                ScreenCastSourceTarget::Window { identifier, app_id, title } if allow_window => {
                    let matched = if !identifier.is_empty() {
                        toplevels.iter().find(|t| t.identifier == *identifier)
                    } else {
                        None
                    }
                    .or_else(|| {
                        if !app_id.is_empty() || !title.is_empty() {
                            toplevels
                                .iter()
                                .find(|t| t.app_id == *app_id && t.title == *title)
                        } else {
                            None
                        }
                    });
                    if let Some(win) = matched {
                        if !seen_windows.contains(&win.handle_id) {
                            seen_windows.push(win.handle_id);
                            targets.push(ResolvedTarget::Window(win.clone()));
                        }
                    }
                }
                _ => {}
            }
            if !options.multiple && !targets.is_empty() {
                break;
            }
        }
    }

    if !options.multiple {
        targets.truncate(1);
    }
    targets
}

fn build_picker_items(
    outputs: &[OutputInfo],
    toplevels: &[ForeignToplevelInfo],
    can_capture_outputs: bool,
    can_capture_toplevels: bool,
    source_types: u32,
) -> Vec<ScreenCastPickerItem> {
    let allow_monitor = (source_types & SOURCE_TYPE_MONITOR) != 0 && can_capture_outputs;
    let allow_window = (source_types & SOURCE_TYPE_WINDOW) != 0 && can_capture_toplevels;

    let mut items = Vec::new();
    if allow_monitor {
        for out in outputs {
            let title = out
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("Monitor {}", out.wl_output_id));
            let w = out.width.max(0) as u32;
            let h = out.height.max(0) as u32;
            let subtitle = if w > 0 && h > 0 { format!("{w}x{h}") } else { "Display".to_string() };
            items.push(ScreenCastPickerItem {
                id: monitor_item_id(out.wl_output_id),
                tab: ScreenCastPickerTab::Monitors,
                title,
                subtitle,
                source_width: w,
                source_height: h,
            });
        }
    }
    if allow_window {
        for win in toplevels {
            let title = if !win.title.is_empty() {
                win.title.clone()
            } else if !win.app_id.is_empty() {
                win.app_id.clone()
            } else {
                format!("Window {}", win.handle_id)
            };
            let subtitle = if !win.app_id.is_empty() && win.app_id != title {
                win.app_id.clone()
            } else {
                "Window".to_string()
            };
            items.push(ScreenCastPickerItem {
                id: window_item_id(win.handle_id),
                tab: ScreenCastPickerTab::Windows,
                title,
                subtitle,
                source_width: 0,
                source_height: 0,
            });
        }
    }
    items
}

fn resolve_picker_targets(
    selected_ids: &[String],
    outputs: &[OutputInfo],
    toplevels: &[ForeignToplevelInfo],
    allow_monitors: bool,
    allow_windows: bool,
    multiple: bool,
) -> Vec<ResolvedTarget> {
    let mut targets = Vec::new();
    let mut seen_outputs = Vec::new();
    let mut seen_windows = Vec::new();

    for id in selected_ids {
        if allow_monitors {
            if let Some(wl_id_str) = id.strip_prefix("monitor:") {
                if let Ok(wl_output_id) = wl_id_str.parse::<u32>() {
                    if !seen_outputs.contains(&wl_output_id) {
                        if let Some(out) = outputs.iter().find(|o| o.wl_output_id == wl_output_id) {
                            seen_outputs.push(wl_output_id);
                            targets.push(ResolvedTarget::Monitor(out.clone()));
                        }
                    }
                }
            }
        }
        if allow_windows {
            if let Some(handle_str) = id.strip_prefix("window:") {
                if let Ok(handle_id) = handle_str.parse::<u32>() {
                    if !seen_windows.contains(&handle_id) {
                        if let Some(win) = toplevels.iter().find(|w| w.handle_id == handle_id) {
                            seen_windows.push(handle_id);
                            targets.push(ResolvedTarget::Window(win.clone()));
                        }
                    }
                }
            }
        }
        if !multiple && !targets.is_empty() {
            break;
        }
    }

    targets
}

fn build_stream_video_spec(
    constraints: &CaptureConstraints,
    cursor_metadata: bool,
    dmabuf_disabled: bool,
) -> StreamVideoSpec {
    let dmabuf_formats = if dmabuf_disabled {
        Vec::new()
    } else {
        constraints
            .dmabuf_formats
            .iter()
            .filter(|(fmt, mods)| {
                !mods.is_empty() && drm_format_to_spa_video_format(*fmt).is_some()
            })
            .cloned()
            .collect()
    };
    let shm_formats = constraints
        .shm_formats
        .iter()
        .copied()
        .filter(|&fmt| fmt == wl_shm::FORMAT_ARGB8888 || fmt == wl_shm::FORMAT_XRGB8888)
        .collect();
    StreamVideoSpec {
        width: constraints.width,
        height: constraints.height,
        framerate_num: 60,
        framerate_denom: 1,
        dmabuf_formats,
        shm_formats,
        cursor_metadata,
    }
}

fn apply_cursor_session_event(state: &mut CursorMetaState, event: CursorSessionEvent) {
    match event {
        CursorSessionEvent::Enter { .. } => state.visible = true,
        CursorSessionEvent::Leave { .. } => state.visible = false,
        CursorSessionEvent::Position { x, y, .. } => {
            state.x = x;
            state.y = y;
        }
        CursorSessionEvent::Hotspot { x, y, .. } => {
            state.hotspot_x = x;
            state.hotspot_y = y;
        }
    }
}

struct CaptureSlot {
    slot_id: u64,
    wl_buffer_id: u32,
    needs_full_damage: bool,
    _bo: Option<GbmBo>,
    _shm_buf: Option<ShmCaptureBuffer>,
}

struct InFlightFrame {
    frame_id: u32,
    slot_id: u64,
}

struct ScreenCastStream {
    stream_id: u64,
    session_handle: String,
    target: ResolvedTarget,
    source_id: u32,
    capture_session_id: u32,
    cursor_session: Option<(u32, u32)>,
    cursor_mode: u32,
    cursor_state: CursorMetaState,
    constraints: CaptureConstraints,
    spec: Option<StreamVideoSpec>,
    pw_created: bool,
    dmabuf_disabled: bool,
    slots_ready: bool,
    node_id: Option<u32>,
    streaming: bool,
    slots: Vec<CaptureSlot>,
    available_slots: VecDeque<u64>,
    in_flight_frame: Option<InFlightFrame>,
}

struct PendingStart {
    handle: String,
    session_handle: String,
    stream_ids: Vec<u64>,
    ready_nodes: HashMap<u64, u32>,
    restore_descriptor: Option<RestoreSourceDescriptor>,
    effective_persist_mode: u32,
    on_reply: ScreenCastReplyFn,
}

fn retire_capture_slots(
    client: &mut WaylandClient,
    slots: &mut Vec<CaptureSlot>,
    available_slots: &mut VecDeque<u64>,
) {
    available_slots.clear();
    for slot in slots.drain(..) {
        client.destroy_buffer(slot.wl_buffer_id);
        drop(slot);
    }
}

fn monotonic_time_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } == 0 {
        (ts.tv_sec as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as i64)
    } else {
        i64::MIN
    }
}

struct ScreenCastManager {
    pw_handle: PipeWireStreamHandle,
    on_session_closed: Arc<dyn Fn(String) + Send + Sync>,
    next_stream_id: u64,
    next_slot_id: u64,
    streams: HashMap<u64, ScreenCastStream>,
    capture_session_to_stream: HashMap<u32, u64>,
    cursor_session_to_stream: HashMap<u32, u64>,
    frame_to_stream: HashMap<u32, u64>,
    pending_starts: Vec<PendingStart>,
}

impl ScreenCastManager {
    fn new(
        pw_event_tx: mpsc::Sender<PwStreamEvent>,
        wakeup_fd: Arc<OwnedFd>,
        on_session_closed: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        Self {
            pw_handle: PipeWireStreamHandle::new(pw_event_tx, wakeup_fd),
            on_session_closed,
            next_stream_id: 1,
            next_slot_id: 1,
            streams: HashMap::new(),
            capture_session_to_stream: HashMap::new(),
            cursor_session_to_stream: HashMap::new(),
            frame_to_stream: HashMap::new(),
            pending_starts: Vec::new(),
        }
    }

    fn is_idle(&self) -> bool {
        self.streams.is_empty() && self.pending_starts.is_empty()
    }

    fn shutdown_pw_if_idle(&mut self) {
        if self.is_idle() {
            self.pw_handle.shutdown();
        }
    }

    fn alloc_stream_id(&mut self) -> u64 {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
        id
    }

    fn alloc_slot_id(&mut self) -> u64 {
        let id = self.next_slot_id;
        self.next_slot_id = self.next_slot_id.wrapping_add(1).max(1);
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn start_resolved_targets(
        &mut self,
        client: &mut WaylandClient,
        handle: String,
        session_handle: String,
        options: ScreenCastSelectOptions,
        targets: Vec<ResolvedTarget>,
        effective_persist_mode: u32,
        on_reply: ScreenCastReplyFn,
    ) {
        if targets.is_empty() {
            on_reply(ScreenCastStartReply::Error(
                "no matching ScreenCast capture sources available".to_string(),
            ));
            return;
        }

        let paint_cursors = options.cursor_mode == CURSOR_MODE_EMBEDDED;
        let want_cursor_meta = options.cursor_mode == CURSOR_MODE_METADATA && client.has_pointer();
        let effective_persist_mode = effective_persist_mode.min(2);
        let restore_descriptor = if effective_persist_mode > 0 {
            Some(RestoreSourceDescriptor {
                sources: targets
                    .iter()
                    .map(ResolvedTarget::to_restore_target)
                    .collect(),
                cursor_mode: options.cursor_mode,
            })
        } else {
            None
        };

        let mut created_ids = Vec::with_capacity(targets.len());
        for target in targets {
            let capture_res = match &target {
                ResolvedTarget::Monitor(out) => {
                    client.create_output_capture_session(out.wl_output_id, paint_cursors)
                }
                ResolvedTarget::Window(win) => {
                    client.create_toplevel_capture_session(win.handle_id, paint_cursors)
                }
            };
            let (source_id, capture_session_id) = match capture_res {
                Ok(ids) => ids,
                Err(err) => {
                    for id in created_ids {
                        self.teardown_stream(client, id, false);
                    }
                    on_reply(ScreenCastStartReply::Error(format!(
                        "failed to create Wayland capture session: {err}"
                    )));
                    return;
                }
            };

            let cursor_session = if want_cursor_meta {
                match client.create_pointer_cursor_session(source_id) {
                    Ok(ids) => Some(ids),
                    Err(err) => {
                        log::warn!(
                            "failed to create cursor session for source {source_id}: {err}; continuing without cursor metadata"
                        );
                        None
                    }
                }
            } else {
                None
            };

            let stream_id = self.alloc_stream_id();
            self.capture_session_to_stream
                .insert(capture_session_id, stream_id);
            if let Some((cs_id, _)) = cursor_session {
                self.cursor_session_to_stream.insert(cs_id, stream_id);
            }
            self.streams.insert(
                stream_id,
                ScreenCastStream {
                    stream_id,
                    session_handle: session_handle.clone(),
                    target,
                    source_id,
                    capture_session_id,
                    cursor_session,
                    cursor_mode: options.cursor_mode,
                    cursor_state: CursorMetaState::default(),
                    constraints: CaptureConstraints::default(),
                    spec: None,
                    pw_created: false,
                    dmabuf_disabled: false,
                    slots_ready: false,
                    node_id: None,
                    streaming: false,
                    slots: Vec::new(),
                    available_slots: VecDeque::new(),
                    in_flight_frame: None,
                },
            );
            created_ids.push(stream_id);
        }

        self.pending_starts.push(PendingStart {
            handle,
            session_handle,
            stream_ids: created_ids,
            ready_nodes: HashMap::new(),
            restore_descriptor,
            effective_persist_mode,
            on_reply,
        });
    }

    fn handle_cancel_request(&mut self, client: &mut WaylandClient, handle: &str) {
        let Some(pos) = self.pending_starts.iter().position(|p| p.handle == handle) else {
            return;
        };
        let pending = self.pending_starts.remove(pos);
        for id in pending.stream_ids {
            self.teardown_stream(client, id, false);
        }
        (pending.on_reply)(ScreenCastStartReply::Cancelled);
    }

    fn handle_stop_session(&mut self, client: &mut WaylandClient, session_handle: &str) {
        let mut idx = 0;
        while idx < self.pending_starts.len() {
            if self.pending_starts[idx].session_handle == session_handle {
                let pending = self.pending_starts.remove(idx);
                for id in pending.stream_ids {
                    self.teardown_stream(client, id, false);
                }
                (pending.on_reply)(ScreenCastStartReply::Cancelled);
            } else {
                idx += 1;
            }
        }

        let matching_ids: Vec<u64> = self
            .streams
            .values()
            .filter(|s| s.session_handle == session_handle)
            .map(|s| s.stream_id)
            .collect();
        for id in matching_ids {
            self.teardown_stream(client, id, false);
        }
    }

    fn drain_cursor_events(&mut self, client: &mut WaylandClient) {
        for event in client.drain_cursor_session_events() {
            let cursor_session_id = match event {
                CursorSessionEvent::Enter { cursor_session_id }
                | CursorSessionEvent::Leave { cursor_session_id }
                | CursorSessionEvent::Position { cursor_session_id, .. }
                | CursorSessionEvent::Hotspot { cursor_session_id, .. } => cursor_session_id,
            };
            if let Some(&stream_id) = self.cursor_session_to_stream.get(&cursor_session_id) {
                if let Some(stream) = self.streams.get_mut(&stream_id) {
                    apply_cursor_session_event(&mut stream.cursor_state, event);
                }
            }
        }
    }

    fn handle_capture_constraints(
        &mut self,
        client: &mut WaylandClient,
        session_id: u32,
        constraints: CaptureConstraints,
    ) -> bool {
        let Some(&stream_id) = self.capture_session_to_stream.get(&session_id) else {
            return false;
        };
        if constraints.width == 0 || constraints.height == 0 {
            self.fail_or_teardown_stream(
                client,
                stream_id,
                format!("empty capture constraints {}x{}", constraints.width, constraints.height),
            );
            return true;
        }

        let cmd = {
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                return true;
            };
            let cursor_meta =
                stream.cursor_mode == CURSOR_MODE_METADATA && stream.cursor_session.is_some();
            let spec = build_stream_video_spec(&constraints, cursor_meta, stream.dmabuf_disabled);
            if spec.dmabuf_formats.is_empty() && spec.shm_formats.is_empty() {
                None
            } else {
                stream.constraints = constraints;
                stream.spec = Some(spec.clone());
                stream.slots_ready = false;
                if !stream.pw_created {
                    stream.pw_created = true;
                    Some(PwStreamCommand::CreateStream {
                        stream_id,
                        name: stream.target.pw_stream_name(),
                        spec,
                    })
                } else {
                    Some(PwStreamCommand::UpdateSpec { stream_id, spec })
                }
            }
        };

        let Some(cmd) = cmd else {
            self.fail_or_teardown_stream(
                client,
                stream_id,
                "no supported DMABUF or SHM formats in capture constraints".to_string(),
            );
            return true;
        };

        if let Err(err) = self.pw_handle.send(cmd) {
            self.fail_or_teardown_stream(client, stream_id, err);
        }
        true
    }

    fn handle_capture_frame_ready(&mut self, client: &mut WaylandClient, frame_id: u32) -> bool {
        let Some(stream_id) = self.frame_to_stream.remove(&frame_id) else {
            return false;
        };
        client.destroy_capture_frame(frame_id);
        self.drain_cursor_events(client);

        let deliver_cmd = {
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                return true;
            };
            let Some(in_flight) = stream.in_flight_frame.take() else {
                return true;
            };
            if in_flight.frame_id != frame_id {
                return true;
            }
            if !stream.streaming || !stream.slots_ready {
                if stream.slots.iter().any(|s| s.slot_id == in_flight.slot_id)
                    && !stream.available_slots.contains(&in_flight.slot_id)
                {
                    stream.available_slots.push_back(in_flight.slot_id);
                }
                None
            } else {
                let pts_ns = monotonic_time_ns();
                let cursor = if stream.cursor_mode == CURSOR_MODE_METADATA
                    && stream.cursor_session.is_some()
                {
                    Some(stream.cursor_state)
                } else {
                    None
                };
                Some(PwStreamCommand::DeliverFrame {
                    stream_id,
                    slot_id: in_flight.slot_id,
                    pts_ns,
                    cursor,
                })
            }
        };

        if let Some(cmd) = deliver_cmd {
            if let Err(err) = self.pw_handle.send(cmd) {
                self.fail_or_teardown_stream(client, stream_id, err);
                return true;
            }
            self.maybe_schedule_capture(client, stream_id);
        }
        true
    }

    fn handle_capture_frame_failed(
        &mut self,
        client: &mut WaylandClient,
        frame_id: u32,
        reason: u32,
    ) -> bool {
        let Some(stream_id) = self.frame_to_stream.remove(&frame_id) else {
            return false;
        };
        client.destroy_capture_frame(frame_id);

        if reason == ext_image_copy_capture_frame_v1::FAILURE_STOPPED {
            self.fail_or_teardown_stream(client, stream_id, "capture session stopped".to_string());
            return true;
        }

        let mut should_reschedule = false;
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            if let Some(in_flight) = stream.in_flight_frame.take() {
                if reason == ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS {
                    stream.slots_ready = false;
                } else {
                    if let Some(slot) = stream
                        .slots
                        .iter_mut()
                        .find(|s| s.slot_id == in_flight.slot_id)
                    {
                        slot.needs_full_damage = true;
                    }
                    if stream.slots.iter().any(|s| s.slot_id == in_flight.slot_id)
                        && !stream.available_slots.contains(&in_flight.slot_id)
                    {
                        stream.available_slots.push_back(in_flight.slot_id);
                    }
                    should_reschedule = true;
                }
            }
        }
        if should_reschedule {
            self.maybe_schedule_capture(client, stream_id);
        }
        true
    }

    fn handle_capture_session_stopped(
        &mut self,
        client: &mut WaylandClient,
        session_id: u32,
    ) -> bool {
        let Some(&stream_id) = self.capture_session_to_stream.get(&session_id) else {
            return false;
        };
        self.fail_or_teardown_stream(
            client,
            stream_id,
            "Wayland capture session stopped".to_string(),
        );
        true
    }

    fn handle_output_removed(&mut self, client: &mut WaylandClient, wl_output_id: u32) {
        let affected: Vec<u64> = self
            .streams
            .values()
            .filter(|s| matches!(&s.target, ResolvedTarget::Monitor(out) if out.wl_output_id == wl_output_id))
            .map(|s| s.stream_id)
            .collect();
        for stream_id in affected {
            self.fail_or_teardown_stream(
                client,
                stream_id,
                "target Wayland output was removed".to_string(),
            );
        }
    }

    fn handle_pw_event(
        &mut self,
        client: &mut WaylandClient,
        gbm_cache: &mut Option<Rc<GbmAllocator>>,
        event: PwStreamEvent,
    ) {
        match event {
            PwStreamEvent::NodeReady { stream_id, node_id } => {
                let Some(stream) = self.streams.get_mut(&stream_id) else {
                    return;
                };
                stream.node_id = Some(node_id);

                let Some(pos) = self
                    .pending_starts
                    .iter()
                    .position(|p| p.stream_ids.contains(&stream_id))
                else {
                    return;
                };
                self.pending_starts[pos]
                    .ready_nodes
                    .insert(stream_id, node_id);
                let all_ready = self.pending_starts[pos]
                    .stream_ids
                    .iter()
                    .all(|id| self.pending_starts[pos].ready_nodes.contains_key(id));
                if !all_ready {
                    return;
                }

                let pending = self.pending_starts.remove(pos);
                let mut started_streams = Vec::with_capacity(pending.stream_ids.len());
                for id in &pending.stream_ids {
                    let Some(stream) = self.streams.get(id) else {
                        continue;
                    };
                    let Some(node_id) = pending.ready_nodes.get(id).copied() else {
                        continue;
                    };
                    let (w, h) = stream
                        .spec
                        .as_ref()
                        .map_or((stream.constraints.width, stream.constraints.height), |s| {
                            (s.width, s.height)
                        });
                    started_streams.push(StartedStreamInfo {
                        node_id,
                        source_type: stream.target.source_type(),
                        position: None,
                        size: (w as i32, h as i32),
                        mapping_id: stream.target.mapping_id(),
                    });
                }

                (pending.on_reply)(ScreenCastStartReply::Started {
                    streams: started_streams,
                    restore_descriptor: pending.restore_descriptor,
                    effective_persist_mode: pending.effective_persist_mode,
                });
            }
            PwStreamEvent::FormatNegotiated { stream_id, width, height, kind } => {
                log::info!("ScreenCast stream {stream_id} negotiated {width}x{height} ({kind:?})");
                self.handle_format_negotiated(client, gbm_cache, stream_id, width, height, kind);
            }
            PwStreamEvent::StreamingChanged { stream_id, active } => {
                log::info!("ScreenCast stream {stream_id} streaming={active}");
                if let Some(stream) = self.streams.get_mut(&stream_id) {
                    stream.streaming = active;
                    if !active {
                        if let Some(in_flight) = stream.in_flight_frame.take() {
                            self.frame_to_stream.remove(&in_flight.frame_id);
                            client.destroy_capture_frame(in_flight.frame_id);
                            if let Some(slot) = stream
                                .slots
                                .iter_mut()
                                .find(|s| s.slot_id == in_flight.slot_id)
                            {
                                slot.needs_full_damage = true;
                            }
                            if stream.slots.iter().any(|s| s.slot_id == in_flight.slot_id)
                                && !stream.available_slots.contains(&in_flight.slot_id)
                            {
                                stream.available_slots.push_back(in_flight.slot_id);
                            }
                        }
                    }
                }
                if active {
                    self.maybe_schedule_capture(client, stream_id);
                }
            }
            PwStreamEvent::BufferAvailable { stream_id, slot_id } => {
                if let Some(stream) = self.streams.get_mut(&stream_id) {
                    let known_slot = stream.slots.iter().any(|s| s.slot_id == slot_id);
                    let in_flight = stream
                        .in_flight_frame
                        .as_ref()
                        .is_some_and(|f| f.slot_id == slot_id);
                    if known_slot && !in_flight && !stream.available_slots.contains(&slot_id) {
                        stream.available_slots.push_back(slot_id);
                    }
                }
                self.maybe_schedule_capture(client, stream_id);
            }
            PwStreamEvent::StreamError { stream_id, message } => {
                log::warn!("PipeWire ScreenCast stream {stream_id} error: {message}");
                self.fail_or_teardown_stream(client, stream_id, message);
            }
        }
    }

    fn handle_format_negotiated(
        &mut self,
        client: &mut WaylandClient,
        gbm_cache: &mut Option<Rc<GbmAllocator>>,
        stream_id: u64,
        width: u32,
        height: u32,
        kind: NegotiatedBufferKind,
    ) {
        let (dmabuf_dev, can_fallback_shm) = {
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                return;
            };
            if let Some(in_flight) = stream.in_flight_frame.take() {
                self.frame_to_stream.remove(&in_flight.frame_id);
                client.destroy_capture_frame(in_flight.frame_id);
            }
            retire_capture_slots(client, &mut stream.slots, &mut stream.available_slots);
            stream.slots_ready = false;
            let can_shm = !stream.dmabuf_disabled
                && stream
                    .spec
                    .as_ref()
                    .is_some_and(|s| !s.shm_formats.is_empty());
            (stream.constraints.dmabuf_device, can_shm)
        };

        let allocated = match kind {
            NegotiatedBufferKind::DmaBuf { drm_format, modifiers } => {
                match self.allocate_dmabuf_slots(
                    client, gbm_cache, dmabuf_dev, width, height, drm_format, &modifiers,
                ) {
                    Ok(pair) => pair,
                    Err(err) => {
                        if can_fallback_shm {
                            log::warn!(
                                "DMABUF capture allocation failed on stream {stream_id} ({err}); falling back to SHM"
                            );
                            let fallback_cmd = {
                                let Some(stream) = self.streams.get_mut(&stream_id) else {
                                    return;
                                };
                                stream.dmabuf_disabled = true;
                                let cursor_meta = stream.cursor_mode == CURSOR_MODE_METADATA
                                    && stream.cursor_session.is_some();
                                let spec =
                                    build_stream_video_spec(&stream.constraints, cursor_meta, true);
                                stream.spec = Some(spec.clone());
                                PwStreamCommand::UpdateSpec { stream_id, spec }
                            };
                            if let Err(send_err) = self.pw_handle.send(fallback_cmd) {
                                self.fail_or_teardown_stream(client, stream_id, send_err);
                            }
                            return;
                        }
                        self.fail_or_teardown_stream(client, stream_id, err);
                        return;
                    }
                }
            }
            NegotiatedBufferKind::MemFd { drm_format } => {
                match self.allocate_memfd_slots(client, width, height, drm_format) {
                    Ok(pair) => pair,
                    Err(err) => {
                        self.fail_or_teardown_stream(client, stream_id, err);
                        return;
                    }
                }
            }
        };

        let (capture_slots, pw_slots) = allocated;
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.slots = capture_slots;
            stream.slots_ready = true;
        }
        if let Err(err) = self
            .pw_handle
            .send(PwStreamCommand::ProvideSlots { stream_id, slots: pw_slots })
        {
            self.fail_or_teardown_stream(client, stream_id, err);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn allocate_dmabuf_slots(
        &mut self,
        client: &mut WaylandClient,
        gbm_cache: &mut Option<Rc<GbmAllocator>>,
        preferred_dev: Option<libc::dev_t>,
        width: u32,
        height: u32,
        drm_format: u32,
        modifiers: &[u64],
    ) -> Result<(Vec<CaptureSlot>, Vec<PwSlotDescriptor>), String> {
        let gbm = ensure_gbm_allocator(gbm_cache, client, preferred_dev)?;
        let mut capture_slots = Vec::with_capacity(SCREENCAST_SLOT_COUNT);
        let mut pw_slots = Vec::with_capacity(SCREENCAST_SLOT_COUNT);

        for _ in 0..SCREENCAST_SLOT_COUNT {
            let mut created_wl_buffer_id = None;
            let res: Result<(CaptureSlot, PwSlotDescriptor), String> = (|| {
                let bo = gbm
                    .allocate_format(width, height, drm_format, modifiers)
                    .map_err(|e| format!("GBM allocate_format failed: {e}"))?;
                let planes = bo
                    .export_planes()
                    .map_err(|e| format!("GBM export_planes failed: {e}"))?;
                let wl_buffer_id = client
                    .import_dmabuf_buffer(
                        bo.width(),
                        bo.height(),
                        bo.fourcc(),
                        bo.modifier(),
                        &planes,
                    )
                    .map_err(|e| format!("Wayland import_dmabuf_buffer failed: {e}"))?;
                created_wl_buffer_id = Some(wl_buffer_id);
                let slot_id = self.alloc_slot_id();
                let modifier = bo.modifier();
                let pw_planes = planes
                    .into_iter()
                    .map(|plane| PwPlaneDescriptor {
                        fd: plane.fd,
                        offset: plane.offset,
                        stride: plane.stride,
                        size: (plane.stride as usize).saturating_mul(height as usize),
                    })
                    .collect();
                Ok((
                    CaptureSlot {
                        slot_id,
                        wl_buffer_id,
                        needs_full_damage: true,
                        _bo: Some(bo),
                        _shm_buf: None,
                    },
                    PwSlotDescriptor {
                        slot_id,
                        planes: pw_planes,
                        width,
                        height,
                        drm_format,
                        modifier: Some(modifier),
                    },
                ))
            })();

            match res {
                Ok((cap_slot, pw_slot)) => {
                    capture_slots.push(cap_slot);
                    pw_slots.push(pw_slot);
                }
                Err(err) => {
                    if let Some(wl_buffer_id) = created_wl_buffer_id {
                        client.destroy_buffer(wl_buffer_id);
                    }
                    for slot in capture_slots {
                        client.destroy_buffer(slot.wl_buffer_id);
                    }
                    return Err(err);
                }
            }
        }

        Ok((capture_slots, pw_slots))
    }

    fn allocate_memfd_slots(
        &mut self,
        client: &mut WaylandClient,
        width: u32,
        height: u32,
        drm_format: u32,
    ) -> Result<(Vec<CaptureSlot>, Vec<PwSlotDescriptor>), String> {
        let shm_fmt = drm_format_to_shm_format(drm_format).ok_or_else(|| {
            format!("unsupported DRM format {drm_format:#x} for SHM fallback capture")
        })?;
        let mut capture_slots = Vec::with_capacity(SCREENCAST_SLOT_COUNT);
        let mut pw_slots = Vec::with_capacity(SCREENCAST_SLOT_COUNT);

        for _ in 0..SCREENCAST_SLOT_COUNT {
            let mut created_wl_buffer_id = None;
            let res: Result<(CaptureSlot, PwSlotDescriptor), String> = (|| {
                let buf = client
                    .create_capture_shm_buffer(width, height, shm_fmt)
                    .map_err(|e| format!("create_capture_shm_buffer failed: {e}"))?;
                let wl_buffer_id = buf.buffer_id;
                created_wl_buffer_id = Some(wl_buffer_id);
                let fd = buf
                    .try_clone_fd()
                    .map_err(|e| format!("ShmCaptureBuffer::try_clone_fd failed: {e}"))?;
                let stride = buf.stride();
                let size = (stride as usize).saturating_mul(height as usize);
                let slot_id = self.alloc_slot_id();

                Ok((
                    CaptureSlot {
                        slot_id,
                        wl_buffer_id,
                        needs_full_damage: true,
                        _bo: None,
                        _shm_buf: Some(buf),
                    },
                    PwSlotDescriptor {
                        slot_id,
                        planes: vec![PwPlaneDescriptor { fd, offset: 0, stride, size }],
                        width,
                        height,
                        drm_format,
                        modifier: None,
                    },
                ))
            })();

            match res {
                Ok((cap_slot, pw_slot)) => {
                    capture_slots.push(cap_slot);
                    pw_slots.push(pw_slot);
                }
                Err(err) => {
                    if let Some(wl_buffer_id) = created_wl_buffer_id {
                        client.destroy_buffer(wl_buffer_id);
                    }
                    for slot in capture_slots {
                        client.destroy_buffer(slot.wl_buffer_id);
                    }
                    return Err(err);
                }
            }
        }

        Ok((capture_slots, pw_slots))
    }

    fn maybe_schedule_capture(&mut self, client: &mut WaylandClient, stream_id: u64) {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return;
        };
        if !stream.streaming || !stream.slots_ready || stream.in_flight_frame.is_some() {
            return;
        }
        let Some(slot_id) = stream.available_slots.pop_front() else {
            return;
        };
        let Some(slot) = stream.slots.iter_mut().find(|s| s.slot_id == slot_id) else {
            return;
        };

        let damage_buffer = slot.needs_full_damage;
        slot.needs_full_damage = false;
        let (w, h) = stream
            .spec
            .as_ref()
            .map_or((stream.constraints.width, stream.constraints.height), |s| (s.width, s.height));
        let frame_id = client.start_capture_frame(
            stream.capture_session_id,
            slot.wl_buffer_id,
            w,
            h,
            damage_buffer,
        );
        stream.in_flight_frame = Some(InFlightFrame { frame_id, slot_id });
        self.frame_to_stream.insert(frame_id, stream_id);
    }

    fn fail_pending_start_if_any(
        &mut self,
        client: &mut WaylandClient,
        stream_id: u64,
        message: String,
    ) -> bool {
        let Some(pos) = self
            .pending_starts
            .iter()
            .position(|p| p.stream_ids.contains(&stream_id))
        else {
            return false;
        };
        let pending = self.pending_starts.remove(pos);
        for id in pending.stream_ids {
            self.teardown_stream(client, id, false);
        }
        (pending.on_reply)(ScreenCastStartReply::Error(message));
        true
    }

    fn fail_or_teardown_stream(
        &mut self,
        client: &mut WaylandClient,
        stream_id: u64,
        message: String,
    ) {
        if !self.fail_pending_start_if_any(client, stream_id, message) {
            self.teardown_stream(client, stream_id, true);
        }
    }

    fn teardown_stream(
        &mut self,
        client: &mut WaylandClient,
        stream_id: u64,
        emit_session_closed_if_empty: bool,
    ) {
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            return;
        };
        self.capture_session_to_stream
            .remove(&stream.capture_session_id);
        if let Some((cs_id, ccs_id)) = stream.cursor_session.take() {
            self.cursor_session_to_stream.remove(&cs_id);
            client.destroy_cursor_session(cs_id, ccs_id);
        }
        if let Some(frame) = stream.in_flight_frame.take() {
            self.frame_to_stream.remove(&frame.frame_id);
            client.destroy_capture_frame(frame.frame_id);
        }
        retire_capture_slots(client, &mut stream.slots, &mut stream.available_slots);
        client.destroy_capture_session(stream.source_id, stream.capture_session_id);
        let _ = self
            .pw_handle
            .send(PwStreamCommand::DestroyStream { stream_id });
        self.shutdown_pw_if_idle();

        if emit_session_closed_if_empty {
            let session_has_streams = self
                .streams
                .values()
                .any(|s| s.session_handle == stream.session_handle);
            if !session_has_streams {
                (self.on_session_closed)(stream.session_handle);
            }
        }
    }

    fn shutdown_all(&mut self, client: &mut WaylandClient) {
        for pending in self.pending_starts.drain(..) {
            (pending.on_reply)(ScreenCastStartReply::Cancelled);
        }
        let ids: Vec<u64> = self.streams.keys().copied().collect();
        for id in ids {
            self.teardown_stream(client, id, false);
        }
        self.pw_handle.shutdown();
    }
}

struct IdleInhibitSurface {
    output_id: u32,
    ids: LayerSurfaceIds,
    shm_buf: Option<ShmBuffer>,
    inhibitor_id: Option<u32>,
}

/// Reference-counted Wayland idle inhibitor backed by a zero-GPU 1x1 transparent
/// click-through layer surface and `zwp_idle_inhibitor_v1`.
#[derive(Default)]
struct IdleInhibitManager {
    active_tokens: HashSet<String>,
    surface: Option<IdleInhibitSurface>,
}

impl IdleInhibitManager {
    fn acquire_token(&mut self, token: String) -> bool {
        let was_empty = self.active_tokens.is_empty();
        self.active_tokens.insert(token);
        was_empty
    }

    fn release_token(&mut self, token: &str) -> bool {
        self.active_tokens.remove(token) && self.active_tokens.is_empty()
    }

    fn is_active(&self) -> bool {
        !self.active_tokens.is_empty()
    }

    fn handle_work(&mut self, client: &mut WaylandClient, work: InhibitWork) {
        match work {
            InhibitWork::AcquireIdle { token } => {
                let _ = self.acquire_token(token);
                if self.surface.is_none() {
                    self.ensure_surface(client);
                }
            }
            InhibitWork::ReleaseIdle { token } => {
                if self.release_token(&token) {
                    self.destroy_surface(client);
                }
            }
        }
    }

    fn ensure_surface(&mut self, client: &mut WaylandClient) {
        if self.surface.is_some() || self.active_tokens.is_empty() {
            return;
        }
        if !client.can_inhibit_idle() {
            log::warn!(
                "cannot activate idle inhibit: compositor does not advertise zwp_idle_inhibit_manager_v1"
            );
            return;
        }
        let Some(out) = client.outputs().first() else {
            log::debug!("deferring idle inhibit surface until a Wayland output is ready");
            return;
        };
        let output_id = out.wl_output_id;
        let ids = match client.create_layer_surface(
            Some(output_id),
            zwlr_layer_shell_v1::LAYER_TOP,
            "tema-portal-inhibit",
            1,
            1,
            Anchor::TOP | Anchor::LEFT,
            0,
            zwlr_layer_surface_v1::KB_NONE,
        ) {
            Ok(ids) => ids,
            Err(err) => {
                log::warn!("failed to create idle inhibit layer surface: {err}");
                return;
            }
        };
        client.set_input_region(ids.surface_id, &[]);
        self.surface =
            Some(IdleInhibitSurface { output_id, ids, shm_buf: None, inhibitor_id: None });
    }

    fn destroy_surface(&mut self, client: &mut WaylandClient) {
        let Some(s) = self.surface.take() else {
            return;
        };
        if let Some(id) = s.inhibitor_id {
            client.destroy_idle_inhibitor(id);
        }
        if let Some(buf) = s.shm_buf {
            client.destroy_buffer(buf.buffer_id);
        }
        client.destroy_layer_surface(&s.ids);
    }

    fn handle_layer_configured(
        &mut self,
        client: &mut WaylandClient,
        surface_id: u32,
        serial: u32,
    ) -> bool {
        let mut present_failed = false;
        let Some(s) = self.surface.as_mut() else {
            return false;
        };
        if s.ids.surface_id != surface_id {
            return false;
        }
        if let Some(buf) = s.shm_buf {
            client.present_buffer(&s.ids, Some(serial), buf.buffer_id, 1, 1, 1, 1);
        } else {
            match client.ack_and_present_solid(
                &s.ids,
                Some(serial),
                1,
                1,
                120,
                Rgba::new(0, 0, 0, 0),
            ) {
                Ok(buf) => s.shm_buf = Some(buf),
                Err(err) => {
                    log::warn!("failed to present idle inhibit SHM buffer: {err}");
                    present_failed = true;
                }
            }
        }
        if !present_failed && s.inhibitor_id.is_none() {
            match client.create_idle_inhibitor(s.ids.surface_id) {
                Ok(id) => s.inhibitor_id = Some(id),
                Err(err) => log::warn!("failed to create zwp_idle_inhibitor_v1: {err}"),
            }
        }
        if present_failed {
            self.destroy_surface(client);
        }
        true
    }

    fn handle_layer_closed(&mut self, client: &mut WaylandClient, surface_id: u32) -> bool {
        if self
            .surface
            .as_ref()
            .is_some_and(|s| s.ids.surface_id == surface_id)
        {
            self.destroy_surface(client);
            if !self.active_tokens.is_empty() {
                self.ensure_surface(client);
            }
            return true;
        }
        false
    }

    fn handle_output_removed(&mut self, client: &mut WaylandClient, wl_output_id: u32) {
        if self
            .surface
            .as_ref()
            .is_some_and(|s| s.output_id == wl_output_id)
        {
            self.destroy_surface(client);
            if !self.active_tokens.is_empty() {
                self.ensure_surface(client);
            }
        }
    }

    fn handle_output_ready(&mut self, client: &mut WaylandClient) {
        if !self.active_tokens.is_empty() && self.surface.is_none() {
            self.ensure_surface(client);
        }
    }

    fn shutdown(&mut self, client: &mut WaylandClient) {
        self.active_tokens.clear();
        self.destroy_surface(client);
    }
}

struct ThumbSlot {
    texture: GlesTexture,
    _bo: GbmBo,
    wl_buffer_id: u32,
    needs_full_damage: bool,
}

struct ThumbStream {
    source_id: u32,
    capture_session_id: u32,
    width: u32,
    height: u32,
    in_flight_frame: Option<(u32, usize)>,
    slots: [Option<ThumbSlot>; 2],
    latest_slot: Option<usize>,
}

fn select_thumb_dmabuf_format(constraints: &CaptureConstraints) -> Option<(u32, &[u64])> {
    if constraints.width == 0 || constraints.height == 0 {
        return None;
    }
    for fourcc in [proto::DRM_FORMAT_ARGB8888, proto::DRM_FORMAT_XRGB8888] {
        if let Some(mods) = constraints.dmabuf_modifiers_for(fourcc) {
            if !mods.is_empty() {
                return Some((fourcc, mods));
            }
        }
    }
    None
}

fn retire_thumb_slots(
    client: &mut WaylandClient,
    slots: &mut [Option<ThumbSlot>; 2],
    latest_slot: &mut Option<usize>,
) {
    *latest_slot = None;
    for slot in slots.iter_mut() {
        if let Some(s) = slot.take() {
            client.destroy_buffer(s.wl_buffer_id);
            drop(s);
        }
    }
}

#[derive(Default)]
struct PickerThumbnailCapture {
    streams: HashMap<String, ThumbStream>,
    capture_session_to_item: HashMap<u32, String>,
    frame_to_item: HashMap<u32, String>,
}

impl PickerThumbnailCapture {
    fn owns_session(&self, session_id: u32) -> bool {
        self.capture_session_to_item.contains_key(&session_id)
    }

    fn owns_frame(&self, frame_id: u32) -> bool {
        self.frame_to_item.contains_key(&frame_id)
            || self
                .streams
                .values()
                .any(|s| s.in_flight_frame.is_some_and(|(f, _)| f == frame_id))
    }

    fn active_textures(&self) -> HashMap<String, &GlesTexture> {
        let mut map = HashMap::new();
        for (item_id, stream) in &self.streams {
            if let Some(slot_idx) = stream.latest_slot {
                if let Some(slot) = stream.slots[slot_idx].as_ref() {
                    map.insert(item_id.clone(), &slot.texture);
                }
            }
        }
        map
    }

    fn sync_visible(&mut self, client: &mut WaylandClient, visible_ids: &[String]) {
        let stale: Vec<String> = self
            .streams
            .keys()
            .filter(|id| !visible_ids.iter().any(|v| v == *id))
            .cloned()
            .collect();
        for id in stale {
            self.destroy_stream(client, &id);
        }

        for id in visible_ids {
            if self.streams.contains_key(id) {
                continue;
            }
            let session_res = if let Some(wl_id) = id
                .strip_prefix("monitor:")
                .and_then(|s| s.parse::<u32>().ok())
            {
                client
                    .outputs()
                    .iter()
                    .any(|o| o.wl_output_id == wl_id)
                    .then(|| client.create_output_capture_session(wl_id, false))
            } else if let Some(handle_id) = id
                .strip_prefix("window:")
                .and_then(|s| s.parse::<u32>().ok())
            {
                client
                    .toplevels()
                    .iter()
                    .any(|w| w.handle_id == handle_id)
                    .then(|| client.create_toplevel_capture_session(handle_id, false))
            } else {
                None
            };

            let Some(res) = session_res else {
                continue;
            };
            match res {
                Ok((source_id, capture_session_id)) => {
                    self.capture_session_to_item
                        .insert(capture_session_id, id.clone());
                    self.streams.insert(
                        id.clone(),
                        ThumbStream {
                            source_id,
                            capture_session_id,
                            width: 0,
                            height: 0,
                            in_flight_frame: None,
                            slots: [None, None],
                            latest_slot: None,
                        },
                    );
                }
                Err(err) => {
                    log::debug!("picker thumbnail capture session failed for {id}: {err}");
                }
            }
        }
    }

    fn handle_capture_constraints(
        &mut self,
        client: &mut WaylandClient,
        gpu: &PortalGpuState,
        gbm_cache: &mut Option<Rc<GbmAllocator>>,
        session_id: u32,
        constraints: CaptureConstraints,
    ) {
        let Some(item_id) = self.capture_session_to_item.get(&session_id).cloned() else {
            return;
        };
        let Some(stream) = self.streams.get_mut(&item_id) else {
            return;
        };
        if let Some((old_frame_id, _)) = stream.in_flight_frame.take() {
            self.frame_to_item.remove(&old_frame_id);
            client.destroy_capture_frame(old_frame_id);
        }
        retire_thumb_slots(client, &mut stream.slots, &mut stream.latest_slot);

        let Some((fourcc, modifiers)) = select_thumb_dmabuf_format(&constraints) else {
            return;
        };
        let Ok(gbm) = ensure_gbm_allocator(gbm_cache, client, constraints.dmabuf_device) else {
            return;
        };

        let mut allocated: [Option<ThumbSlot>; 2] = [None, None];
        for slot in &mut allocated {
            let mut created_wl_buffer_id = None;
            let res: Result<ThumbSlot, String> = (|| {
                let bo = gbm
                    .allocate_format(constraints.width, constraints.height, fourcc, modifiers)
                    .map_err(|e| format!("GBM allocate_format failed: {e}"))?;
                let planes = bo
                    .export_planes()
                    .map_err(|e| format!("GBM export_planes failed: {e}"))?;
                let wl_buffer_id = client
                    .import_dmabuf_buffer(
                        bo.width(),
                        bo.height(),
                        bo.fourcc(),
                        bo.modifier(),
                        &planes,
                    )
                    .map_err(|e| format!("import_dmabuf_buffer failed: {e}"))?;
                created_wl_buffer_id = Some(wl_buffer_id);
                let texture = gpu
                    .renderer
                    .import_dmabuf_texture(&bo)
                    .map_err(|e| format!("import_dmabuf_texture failed: {e}"))?;
                Ok(ThumbSlot { texture, _bo: bo, wl_buffer_id, needs_full_damage: true })
            })();

            match res {
                Ok(thumb_slot) => *slot = Some(thumb_slot),
                Err(err) => {
                    log::debug!("picker thumbnail DMABUF slot setup failed for {item_id}: {err}");
                    if let Some(buf_id) = created_wl_buffer_id {
                        client.destroy_buffer(buf_id);
                    }
                    let mut dummy = None;
                    retire_thumb_slots(client, &mut allocated, &mut dummy);
                    return;
                }
            }
        }

        stream.width = constraints.width;
        stream.height = constraints.height;
        stream.slots = allocated;

        if let Some(slot0) = stream.slots[0].as_ref() {
            let frame_id = client.start_capture_frame(
                stream.capture_session_id,
                slot0.wl_buffer_id,
                stream.width,
                stream.height,
                slot0.needs_full_damage,
            );
            stream.in_flight_frame = Some((frame_id, 0));
            self.frame_to_item.insert(frame_id, item_id);
        }
    }

    fn handle_capture_frame_ready(&mut self, client: &mut WaylandClient, frame_id: u32) -> bool {
        let Some(item_id) = self.frame_to_item.remove(&frame_id) else {
            return false;
        };
        client.destroy_capture_frame(frame_id);

        let Some(stream) = self.streams.get_mut(&item_id) else {
            return false;
        };
        let Some((in_flight_id, slot_idx)) = stream.in_flight_frame.take() else {
            return false;
        };
        if in_flight_id != frame_id {
            return false;
        }

        if let Some(slot) = stream.slots[slot_idx].as_mut() {
            slot.needs_full_damage = false;
            stream.latest_slot = Some(slot_idx);
        }

        let next_idx = (slot_idx + 1) % 2;
        let schedule_idx = if stream.slots[next_idx].is_some() {
            Some(next_idx)
        } else if stream.slots[slot_idx].is_some() {
            Some(slot_idx)
        } else {
            None
        };

        if let Some(idx) = schedule_idx {
            if let Some(next_slot) = stream.slots[idx].as_ref() {
                let next_frame_id = client.start_capture_frame(
                    stream.capture_session_id,
                    next_slot.wl_buffer_id,
                    stream.width,
                    stream.height,
                    next_slot.needs_full_damage,
                );
                stream.in_flight_frame = Some((next_frame_id, idx));
                self.frame_to_item.insert(next_frame_id, item_id);
            }
        }

        true
    }

    fn handle_capture_frame_failed(
        &mut self,
        client: &mut WaylandClient,
        frame_id: u32,
        reason: u32,
    ) -> bool {
        let Some(item_id) = self.frame_to_item.remove(&frame_id) else {
            return false;
        };
        client.destroy_capture_frame(frame_id);

        if reason == ext_image_copy_capture_frame_v1::FAILURE_STOPPED {
            if let Some(stream) = self.streams.get_mut(&item_id) {
                if stream.in_flight_frame.is_some_and(|(id, _)| id == frame_id) {
                    stream.in_flight_frame = None;
                }
            }
            self.destroy_stream(client, &item_id);
            return true;
        }

        let Some(stream) = self.streams.get_mut(&item_id) else {
            return false;
        };
        let Some((in_flight_id, slot_idx)) = stream.in_flight_frame.take() else {
            return false;
        };
        if in_flight_id != frame_id {
            return false;
        }

        if reason == ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS {
            retire_thumb_slots(client, &mut stream.slots, &mut stream.latest_slot);
            return true;
        }

        if let Some(slot) = stream.slots[slot_idx].as_mut() {
            slot.needs_full_damage = true;
            let retry_frame_id = client.start_capture_frame(
                stream.capture_session_id,
                slot.wl_buffer_id,
                stream.width,
                stream.height,
                true,
            );
            stream.in_flight_frame = Some((retry_frame_id, slot_idx));
            self.frame_to_item.insert(retry_frame_id, item_id);
        }
        false
    }

    fn handle_capture_session_stopped(
        &mut self,
        client: &mut WaylandClient,
        session_id: u32,
    ) -> bool {
        let Some(item_id) = self.capture_session_to_item.get(&session_id).cloned() else {
            return false;
        };
        self.destroy_stream(client, &item_id);
        true
    }

    fn destroy_stream(&mut self, client: &mut WaylandClient, item_id: &str) {
        let Some(mut stream) = self.streams.remove(item_id) else {
            return;
        };
        self.capture_session_to_item
            .remove(&stream.capture_session_id);
        if let Some((frame_id, _)) = stream.in_flight_frame.take() {
            self.frame_to_item.remove(&frame_id);
            client.destroy_capture_frame(frame_id);
        }
        retire_thumb_slots(client, &mut stream.slots, &mut stream.latest_slot);
        client.destroy_capture_session(stream.source_id, stream.capture_session_id);
    }

    fn destroy_all(&mut self, client: &mut WaylandClient) {
        let ids: Vec<String> = self.streams.keys().cloned().collect();
        for id in ids {
            self.destroy_stream(client, &id);
        }
    }
}

struct ModalSurface {
    backdrop: PopupBackdrop,
    ids: LayerSurfaceIds,
    logical_size: (u32, u32),
    scale_120: u32,
    configured: Option<(u32, u32)>,
    pending_serial: Option<u32>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    hovered_hit: Option<HitId>,
    frame_pending: bool,
    dirty: bool,
}

impl ModalSurface {
    fn open(
        client: &mut WaylandClient,
        namespace: &str,
        logical_w: u32,
        logical_h: u32,
    ) -> Result<Self, String> {
        let primary_out = client.outputs().first().cloned();
        let output_id = primary_out.as_ref().map(|o| o.wl_output_id);
        let scale_120 = primary_out
            .as_ref()
            .map_or(120, |o| (o.scale.max(1) as u32) * 120);

        let mut backdrop = PopupBackdrop::new();
        backdrop
            .open_dimmed(client, output_id)
            .map_err(|e| format!("open portal backdrop failed: {e}"))?;

        let ids = match client.create_layer_surface(
            output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            namespace,
            logical_w,
            logical_h,
            Anchor::empty(),
            0,
            zwlr_layer_surface_v1::KB_EXCLUSIVE,
        ) {
            Ok(ids) => ids,
            Err(err) => {
                backdrop.close(client);
                return Err(format!("create_layer_surface({namespace}) failed: {err}"));
            }
        };

        let swapchain = DmabufSwapchain::new();
        let swapchain_generation = swapchain.generation();
        Ok(Self {
            backdrop,
            ids,
            logical_size: (logical_w, logical_h),
            scale_120,
            configured: None,
            pending_serial: None,
            targets: Vec::new(),
            swapchain,
            swapchain_generation,
            pointer_enter_serial: None,
            last_cursor_shape: None,
            pointer_pos: None,
            hovered_hit: None,
            frame_pending: false,
            dirty: false,
        })
    }

    fn cleanup(&mut self, client: &mut WaylandClient) {
        self.targets.clear();
        self.swapchain.clear(client);
        client.destroy_layer_surface(&self.ids);
        self.backdrop.close(client);
    }

    fn present(
        &mut self,
        client: &mut WaylandClient,
        gpu: &mut PortalGpuState,
        logical_w: u32,
        logical_h: u32,
        request_frame: bool,
        render: impl FnOnce(&mut GlesRenderer, &mut TextEngine, f32, f32, f32),
    ) -> Result<(), String> {
        let logical_w = logical_w.max(1);
        let logical_h = logical_h.max(1);
        let (scale, phys_w, phys_h) =
            compute_surface_size(&self.ids, self.scale_120, logical_w, logical_h);

        let modifiers = client
            .dmabuf_feedback()
            .map(|fb| fb.modifiers_for(proto::DRM_FORMAT_ARGB8888))
            .unwrap_or_default();

        let slot_idx = match self
            .swapchain
            .acquire(&gpu.gbm, client, phys_w, phys_h, &modifiers)
        {
            Ok(idx) => idx,
            Err(SwapchainError::Exhausted) => {
                self.dirty = true;
                return Ok(());
            }
            Err(err) => return Err(format!("modal swapchain acquire failed: {err}")),
        };

        let current_gen = self.swapchain.generation();
        if current_gen != self.swapchain_generation {
            self.targets.clear();
            self.swapchain_generation = current_gen;
        }
        if self.targets.len() <= slot_idx {
            self.targets.resize_with(slot_idx + 1, || None);
        }
        if self.targets[slot_idx].is_none() {
            let target = gpu
                .renderer
                .egl()
                .import_render_target(&self.swapchain.slot(slot_idx).bo)
                .map_err(|e| format!("EGL import modal render target failed: {e}"))?;
            self.targets[slot_idx] = Some(target);
        }

        self.dirty = false;
        let target = self.targets[slot_idx]
            .as_ref()
            .expect("modal render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        render(&mut gpu.renderer, &mut gpu.text, phys_w as f32, phys_h as f32, scale);
        gpu.renderer.end_frame();

        if request_frame && !self.frame_pending {
            client.request_frame(self.ids.surface_id);
            self.frame_pending = true;
        }

        let wl_buffer_id = self.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &self.ids,
            self.pending_serial.take(),
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
        Ok(())
    }

    fn update_cursor_shape(&mut self, client: &mut WaylandClient, hovered: bool) {
        let Some(serial) = self.pointer_enter_serial else {
            return;
        };
        let shape = if hovered {
            wp_cursor_shape_device_v1::SHAPE_POINTER
        } else {
            wp_cursor_shape_device_v1::SHAPE_DEFAULT
        };
        if self.last_cursor_shape != Some(shape) {
            client.set_cursor_shape(serial, shape);
            self.last_cursor_shape = Some(shape);
        }
    }
}

struct ActiveScreenCastPicker {
    handle: String,
    session_handle: String,
    options: ScreenCastSelectOptions,
    picker_cfg: ScreenCastPickerConfig,
    items: Vec<ScreenCastPickerItem>,
    view: ScreenCastPickerModalView,
    thumbs: PickerThumbnailCapture,
    surface: ModalSurface,
    on_reply: ScreenCastReplyFn,
}

struct ActiveConsentModal {
    handle: String,
    request: PortalConsentRequest,
    view: PortalConsentModalView,
    surface: ModalSurface,
    on_reply: ConsentReplyFn,
}

enum ActiveModal {
    ScreenCastPicker(Box<ActiveScreenCastPicker>),
    Consent(Box<ActiveConsentModal>),
}

enum QueuedModal {
    ScreenCastPicker {
        handle: String,
        session_handle: String,
        app_id: String,
        options: ScreenCastSelectOptions,
        on_reply: ScreenCastReplyFn,
    },
    Consent {
        handle: String,
        request: PortalConsentRequest,
        on_reply: ConsentReplyFn,
    },
}

impl ActiveModal {
    fn surface(&self) -> &ModalSurface {
        match self {
            Self::ScreenCastPicker(m) => &m.surface,
            Self::Consent(m) => &m.surface,
        }
    }

    fn surface_mut(&mut self) -> &mut ModalSurface {
        match self {
            Self::ScreenCastPicker(m) => &mut m.surface,
            Self::Consent(m) => &mut m.surface,
        }
    }

    fn open_progress(&self) -> f32 {
        match self {
            Self::ScreenCastPicker(m) => m.view.open_progress(),
            Self::Consent(m) => m.view.open_progress(),
        }
    }

    fn is_animating(&self) -> bool {
        match self {
            Self::ScreenCastPicker(m) => m.view.is_animating(),
            Self::Consent(m) => m.view.is_animating(),
        }
    }

    fn tick(&mut self, now: Instant) -> bool {
        match self {
            Self::ScreenCastPicker(m) => m.view.tick(now),
            Self::Consent(m) => m.view.tick(now),
        }
    }

    fn trigger_nudge(&mut self, now: Instant) {
        match self {
            Self::ScreenCastPicker(m) => m.view.trigger_nudge(now),
            Self::Consent(m) => m.view.trigger_nudge(now),
        }
    }

    fn matches_surface(&self, surface_id: u32) -> bool {
        let s = self.surface();
        s.ids.surface_id == surface_id || s.backdrop.surface_id() == Some(surface_id)
    }
}

fn present_active_modal(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active_modal: &mut Option<ActiveModal>,
    config: &ShellConfig,
) {
    let Some(gpu_state) = gpu.as_mut() else {
        return;
    };
    let res = match active_modal.as_mut() {
        Some(ActiveModal::ScreenCastPicker(picker)) => {
            let Some((w, h)) = picker.surface.configured else {
                picker.surface.dirty = true;
                return;
            };
            let request_frame = picker.view.is_animating();
            let hovered = picker.surface.hovered_hit;
            let picker_cfg = &picker.picker_cfg;
            let items = &picker.items;
            let view = &mut picker.view;
            let thumbnails = picker.thumbs.active_textures();
            picker.surface.present(
                client,
                gpu_state,
                w,
                h,
                request_frame,
                |renderer, text, pw, ph, scale| {
                    view.build_and_render(
                        renderer,
                        text,
                        config,
                        picker_cfg,
                        items,
                        &thumbnails,
                        hovered,
                        pw,
                        ph,
                        scale,
                    );
                },
            )
        }
        Some(ActiveModal::Consent(consent)) => {
            let Some((w, h)) = consent.surface.configured else {
                consent.surface.dirty = true;
                return;
            };
            let request_frame = consent.view.is_animating();
            let hovered = consent.surface.hovered_hit;
            let request = &consent.request;
            let view = &mut consent.view;
            consent.surface.present(
                client,
                gpu_state,
                w,
                h,
                request_frame,
                |renderer, text, pw, ph, scale| {
                    view.build_and_render(renderer, text, config, request, hovered, pw, ph, scale);
                },
            )
        }
        None => return,
    };

    if let Err(err) = res {
        log::warn!("portal modal present failed: {err}");
        fail_active_modal(client, active_modal, err);
    }
}

fn schedule_modal_repaint(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active_modal: &mut Option<ActiveModal>,
    config: &ShellConfig,
) {
    let should_present = if let Some(modal) = active_modal.as_mut() {
        let s = modal.surface_mut();
        s.dirty = true;
        s.configured.is_some() && !s.frame_pending
    } else {
        false
    };
    if should_present {
        present_active_modal(client, gpu, active_modal, config);
    }
}

fn teardown_active_modal(client: &mut WaylandClient, modal: ActiveModal) {
    match modal {
        ActiveModal::ScreenCastPicker(mut picker) => {
            picker.thumbs.destroy_all(client);
            picker.surface.cleanup(client);
        }
        ActiveModal::Consent(mut consent) => {
            consent.surface.cleanup(client);
        }
    }
}

fn cancel_active_modal(client: &mut WaylandClient, active_modal: &mut Option<ActiveModal>) {
    let Some(modal) = active_modal.take() else {
        return;
    };
    match modal {
        ActiveModal::ScreenCastPicker(mut picker) => {
            picker.thumbs.destroy_all(client);
            picker.surface.cleanup(client);
            (picker.on_reply)(ScreenCastStartReply::Cancelled);
        }
        ActiveModal::Consent(mut consent) => {
            consent.surface.cleanup(client);
            (consent.on_reply)(ConsentReply::Denied);
        }
    }
}

fn fail_active_modal(
    client: &mut WaylandClient,
    active_modal: &mut Option<ActiveModal>,
    err: String,
) {
    let Some(modal) = active_modal.take() else {
        return;
    };
    match modal {
        ActiveModal::ScreenCastPicker(mut picker) => {
            picker.thumbs.destroy_all(client);
            picker.surface.cleanup(client);
            (picker.on_reply)(ScreenCastStartReply::Error(err));
        }
        ActiveModal::Consent(mut consent) => {
            consent.surface.cleanup(client);
            (consent.on_reply)(ConsentReply::Error);
        }
    }
}

fn cancel_all_modals(
    client: &mut WaylandClient,
    active_modal: &mut Option<ActiveModal>,
    modal_queue: &mut VecDeque<QueuedModal>,
) {
    cancel_active_modal(client, active_modal);
    while let Some(queued) = modal_queue.pop_front() {
        match queued {
            QueuedModal::ScreenCastPicker { on_reply, .. } => {
                on_reply(ScreenCastStartReply::Cancelled);
            }
            QueuedModal::Consent { on_reply, .. } => {
                on_reply(ConsentReply::Denied);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_screencast_picker(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    config: &ShellConfig,
    handle: String,
    session_handle: String,
    app_id: String,
    options: ScreenCastSelectOptions,
    on_reply: ScreenCastReplyFn,
) -> Option<ActiveModal> {
    let toplevels = client.toplevels();
    let allow_monitors =
        (options.source_types & SOURCE_TYPE_MONITOR) != 0 && client.can_capture_outputs();
    let allow_windows =
        (options.source_types & SOURCE_TYPE_WINDOW) != 0 && client.can_capture_toplevels();
    let items = build_picker_items(
        client.outputs(),
        &toplevels,
        client.can_capture_outputs(),
        client.can_capture_toplevels(),
        options.source_types,
    );
    if items.is_empty() {
        on_reply(ScreenCastStartReply::Error("no capturable sources available".to_string()));
        return None;
    }

    if gpu.is_none() {
        if let Err(err) =
            PortalGpuState::init(client, gbm_cache, &config.theme.font).map(|s| *gpu = Some(s))
        {
            on_reply(ScreenCastStartReply::Error(format!(
                "failed to initialize portal GPU renderer: {err}"
            )));
            return None;
        }
    }

    let surface = match ModalSurface::open(
        client,
        "tema-portal-screencast-picker",
        SCREENCAST_PICKER_LOGICAL_W,
        SCREENCAST_PICKER_LOGICAL_H,
    ) {
        Ok(surface) => surface,
        Err(err) => {
            on_reply(ScreenCastStartReply::Error(err));
            return None;
        }
    };

    let picker_cfg = ScreenCastPickerConfig {
        app_id,
        allow_monitors,
        allow_windows,
        multiple: options.multiple,
        allow_persist: options.persist_mode > 0,
    };
    let mut view = ScreenCastPickerModalView::new(&picker_cfg, &items);
    if !items.iter().any(|i| i.tab == view.active_tab()) {
        let fallback_tab = match view.active_tab() {
            ScreenCastPickerTab::Monitors => ScreenCastPickerTab::Windows,
            ScreenCastPickerTab::Windows => ScreenCastPickerTab::Monitors,
        };
        if let Some(first) = items.iter().find(|i| i.tab == fallback_tab) {
            view.set_tab(fallback_tab);
            view.toggle_item(&first.id, picker_cfg.multiple);
        }
    }
    view.start_open(config.animations.style, Instant::now());

    let visible_ids = view.visible_item_ids(&items);
    let mut thumbs = PickerThumbnailCapture::default();
    thumbs.sync_visible(client, &visible_ids);

    Some(ActiveModal::ScreenCastPicker(Box::new(ActiveScreenCastPicker {
        handle,
        session_handle,
        options,
        picker_cfg,
        items,
        view,
        thumbs,
        surface,
        on_reply,
    })))
}

fn open_consent_modal(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    config: &ShellConfig,
    handle: String,
    request: PortalConsentRequest,
    on_reply: ConsentReplyFn,
) -> Option<ActiveModal> {
    if gpu.is_none() {
        if let Err(err) =
            PortalGpuState::init(client, gbm_cache, &config.theme.font).map(|s| *gpu = Some(s))
        {
            log::warn!("failed to initialize portal GPU renderer for consent modal: {err}");
            on_reply(ConsentReply::Error);
            return None;
        }
    }

    let surface = match ModalSurface::open(
        client,
        "tema-portal-consent",
        PORTAL_CONSENT_LOGICAL_W,
        PORTAL_CONSENT_LOGICAL_H,
    ) {
        Ok(surface) => surface,
        Err(err) => {
            log::warn!("failed to open consent modal surface: {err}");
            on_reply(ConsentReply::Error);
            return None;
        }
    };

    let mut view = PortalConsentModalView::new();
    view.start_open(config.animations.style, Instant::now());

    Some(ActiveModal::Consent(Box::new(ActiveConsentModal {
        handle,
        request,
        view,
        surface,
        on_reply,
    })))
}

fn pump_modal_queue(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    active: &Option<ActiveRequest>,
    active_modal: &mut Option<ActiveModal>,
    modal_queue: &mut VecDeque<QueuedModal>,
    config: &ShellConfig,
) {
    while active.is_none() && active_modal.is_none() {
        let Some(next) = modal_queue.pop_front() else {
            break;
        };
        *active_modal = match next {
            QueuedModal::ScreenCastPicker { handle, session_handle, app_id, options, on_reply } => {
                open_screencast_picker(
                    client,
                    gpu,
                    gbm_cache,
                    config,
                    handle,
                    session_handle,
                    app_id,
                    options,
                    on_reply,
                )
            }
            QueuedModal::Consent { handle, request, on_reply } => {
                open_consent_modal(client, gpu, gbm_cache, config, handle, request, on_reply)
            }
        };
    }
}

fn apply_screencast_picker_action(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active_modal: &mut Option<ActiveModal>,
    screencast: &mut ScreenCastManager,
    config: &ShellConfig,
    action: ScreenCastPickerAction,
) {
    match action {
        ScreenCastPickerAction::SelectTab(tab) => {
            if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
                if picker.view.active_tab() != tab {
                    picker.thumbs.destroy_all(client);
                    picker.view.set_tab(tab);
                    picker.surface.hovered_hit = None;
                    let visible_ids = picker.view.visible_item_ids(&picker.items);
                    picker.thumbs.sync_visible(client, &visible_ids);
                    schedule_modal_repaint(client, gpu, active_modal, config);
                }
            }
        }
        ScreenCastPickerAction::ToggleItem(id) => {
            if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
                picker.view.toggle_item(&id, picker.picker_cfg.multiple);
                schedule_modal_repaint(client, gpu, active_modal, config);
            }
        }
        ScreenCastPickerAction::ToggleRemember => {
            if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
                picker.view.toggle_remember();
                schedule_modal_repaint(client, gpu, active_modal, config);
            }
        }
        ScreenCastPickerAction::Confirm => {
            let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.take() else {
                return;
            };
            let selected_ids = picker.view.selected_ids().to_vec();
            let remember = picker.view.remember();
            let allow_monitors = picker.picker_cfg.allow_monitors;
            let allow_windows = picker.picker_cfg.allow_windows;
            let multiple = picker.picker_cfg.multiple;
            let handle = picker.handle.clone();
            let session_handle = picker.session_handle.clone();
            let options = picker.options.clone();
            let on_reply = Arc::clone(&picker.on_reply);
            teardown_active_modal(client, ActiveModal::ScreenCastPicker(picker));

            let toplevels = client.toplevels();
            let targets = resolve_picker_targets(
                &selected_ids,
                client.outputs(),
                &toplevels,
                allow_monitors,
                allow_windows,
                multiple,
            );
            let effective_persist_mode = if remember { options.persist_mode.min(2) } else { 0 };
            screencast.start_resolved_targets(
                client,
                handle,
                session_handle,
                options,
                targets,
                effective_persist_mode,
                on_reply,
            );
        }
        ScreenCastPickerAction::Cancel => {
            cancel_active_modal(client, active_modal);
        }
    }
}

fn apply_consent_action(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active_modal: &mut Option<ActiveModal>,
    config: &ShellConfig,
    action: PortalConsentAction,
) {
    match action {
        PortalConsentAction::ToggleRemember => {
            if let Some(ActiveModal::Consent(consent)) = active_modal.as_mut() {
                consent.view.toggle_remember();
                schedule_modal_repaint(client, gpu, active_modal, config);
            }
        }
        PortalConsentAction::Allow => {
            let Some(ActiveModal::Consent(mut consent)) = active_modal.take() else {
                return;
            };
            let remember = consent.view.remember();
            consent.surface.cleanup(client);
            (consent.on_reply)(ConsentReply::Allowed { remember });
        }
        PortalConsentAction::Deny => {
            cancel_active_modal(client, active_modal);
        }
    }
}

fn refresh_screencast_picker_sources(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    active_modal: &mut Option<ActiveModal>,
    config: &ShellConfig,
) {
    let changed = if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
        let toplevels = client.toplevels();
        let new_items = build_picker_items(
            client.outputs(),
            &toplevels,
            client.can_capture_outputs(),
            client.can_capture_toplevels(),
            picker.options.source_types,
        );
        if new_items == picker.items {
            false
        } else {
            let valid_ids: Vec<String> = new_items.iter().map(|i| i.id.clone()).collect();
            picker.items = new_items;
            picker.view.prune_missing_items(&valid_ids);
            let visible_ids = picker.view.visible_item_ids(&picker.items);
            picker.thumbs.sync_visible(client, &visible_ids);
            true
        }
    } else {
        false
    };

    if changed {
        schedule_modal_repaint(client, gpu, active_modal, config);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_screencast_work(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    active: &Option<ActiveRequest>,
    active_modal: &mut Option<ActiveModal>,
    modal_queue: &mut VecDeque<QueuedModal>,
    screencast: &mut ScreenCastManager,
    config: &ShellConfig,
    work: ScreenCastWork,
) {
    match work {
        ScreenCastWork::StartSession { handle, session_handle, app_id, options, on_reply } => {
            let toplevels = client.toplevels();
            let restore_targets = resolve_restore_targets(
                client.outputs(),
                &toplevels,
                client.can_capture_outputs(),
                client.can_capture_toplevels(),
                &options,
            );
            if !restore_targets.is_empty() {
                screencast.start_resolved_targets(
                    client,
                    handle,
                    session_handle,
                    options.clone(),
                    restore_targets,
                    options.persist_mode.min(2),
                    on_reply,
                );
                return;
            }

            let items = build_picker_items(
                client.outputs(),
                &toplevels,
                client.can_capture_outputs(),
                client.can_capture_toplevels(),
                options.source_types,
            );
            if items.is_empty() {
                on_reply(ScreenCastStartReply::Error(
                    "no capturable sources available".to_string(),
                ));
                return;
            }

            modal_queue.push_back(QueuedModal::ScreenCastPicker {
                handle,
                session_handle,
                app_id,
                options,
                on_reply,
            });
            pump_modal_queue(client, gpu, gbm_cache, active, active_modal, modal_queue, config);
        }
        ScreenCastWork::CancelRequest { handle } => {
            let matches_active = matches!(
                active_modal.as_ref(),
                Some(ActiveModal::ScreenCastPicker(p)) if p.handle == handle
            );
            if matches_active {
                cancel_active_modal(client, active_modal);
            } else {
                let mut idx = 0;
                while idx < modal_queue.len() {
                    let matches = matches!(
                        &modal_queue[idx],
                        QueuedModal::ScreenCastPicker { handle: h, .. } if *h == handle
                    );
                    if matches {
                        if let Some(QueuedModal::ScreenCastPicker { on_reply, .. }) =
                            modal_queue.remove(idx)
                        {
                            on_reply(ScreenCastStartReply::Cancelled);
                        }
                    } else {
                        idx += 1;
                    }
                }
            }
            screencast.handle_cancel_request(client, &handle);
            pump_modal_queue(client, gpu, gbm_cache, active, active_modal, modal_queue, config);
        }
        ScreenCastWork::StopSession { session_handle } => {
            let matches_active = matches!(
                active_modal.as_ref(),
                Some(ActiveModal::ScreenCastPicker(p)) if p.session_handle == session_handle
            );
            if matches_active {
                cancel_active_modal(client, active_modal);
            }
            let mut idx = 0;
            while idx < modal_queue.len() {
                let matches = matches!(
                    &modal_queue[idx],
                    QueuedModal::ScreenCastPicker { session_handle: sh, .. } if *sh == session_handle
                );
                if matches {
                    if let Some(QueuedModal::ScreenCastPicker { on_reply, .. }) =
                        modal_queue.remove(idx)
                    {
                        on_reply(ScreenCastStartReply::Cancelled);
                    }
                } else {
                    idx += 1;
                }
            }
            screencast.handle_stop_session(client, &session_handle);
            pump_modal_queue(client, gpu, gbm_cache, active, active_modal, modal_queue, config);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_consent_work(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    active: &Option<ActiveRequest>,
    active_modal: &mut Option<ActiveModal>,
    modal_queue: &mut VecDeque<QueuedModal>,
    config: &ShellConfig,
    work: ConsentWork,
) {
    match work {
        ConsentWork::Prompt { handle, request, on_reply } => {
            modal_queue.push_back(QueuedModal::Consent { handle, request, on_reply });
            pump_modal_queue(client, gpu, gbm_cache, active, active_modal, modal_queue, config);
        }
        ConsentWork::Cancel { handle } => {
            let matches_active = matches!(
                active_modal.as_ref(),
                Some(ActiveModal::Consent(c)) if c.handle == handle
            );
            if matches_active {
                cancel_active_modal(client, active_modal);
            } else {
                let mut idx = 0;
                while idx < modal_queue.len() {
                    let matches = matches!(
                        &modal_queue[idx],
                        QueuedModal::Consent { handle: h, .. } if *h == handle
                    );
                    if matches {
                        if let Some(QueuedModal::Consent { on_reply, .. }) = modal_queue.remove(idx)
                        {
                            on_reply(ConsentReply::Denied);
                        }
                    } else {
                        idx += 1;
                    }
                }
            }
            pump_modal_queue(client, gpu, gbm_cache, active, active_modal, modal_queue, config);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_shell_event(
    client: &mut WaylandClient,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    active: &mut Option<ActiveRequest>,
    active_modal: &mut Option<ActiveModal>,
    screencast: &mut ScreenCastManager,
    idle_inhibit: &mut IdleInhibitManager,
    config: &ShellConfig,
    event: ShellEvent,
) {
    match event {
        ShellEvent::CaptureConstraints { session_id, constraints } => {
            let matches = active.as_ref().is_some_and(|req| {
                matches!(req.phase, RequestPhase::WaitingConstraints { session_id: s, .. } if s == session_id)
            });
            if !matches {
                if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
                    if picker.thumbs.owns_session(session_id) {
                        if let Some(gpu_state) = gpu.as_ref() {
                            picker.thumbs.handle_capture_constraints(
                                client,
                                gpu_state,
                                gbm_cache,
                                session_id,
                                constraints,
                            );
                        }
                        return;
                    }
                }
                screencast.handle_capture_constraints(client, session_id, constraints);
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
            if active.as_ref().is_some_and(|req| {
                matches!(req.phase, RequestPhase::WaitingFrame { frame_id: f, .. } if f == frame_id)
            }) {
                handle_capture_frame_ready(
                    client,
                    gpu,
                    gbm_cache,
                    active,
                    frame_id,
                    &config.theme.font,
                );
            } else if active_modal
                .as_ref()
                .is_some_and(|m| matches!(m, ActiveModal::ScreenCastPicker(p) if p.thumbs.owns_frame(frame_id)))
            {
                let updated = if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
                    picker.thumbs.handle_capture_frame_ready(client, frame_id)
                } else {
                    false
                };
                if updated {
                    schedule_modal_repaint(client, gpu, active_modal, config);
                }
            } else {
                screencast.handle_capture_frame_ready(client, frame_id);
            }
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
            } else if active_modal
                .as_ref()
                .is_some_and(|m| matches!(m, ActiveModal::ScreenCastPicker(p) if p.thumbs.owns_frame(frame_id)))
            {
                let updated = if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
                    picker.thumbs.handle_capture_frame_failed(client, frame_id, reason)
                } else {
                    false
                };
                if updated {
                    schedule_modal_repaint(client, gpu, active_modal, config);
                }
            } else {
                screencast.handle_capture_frame_failed(client, frame_id, reason);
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
            } else if active_modal
                .as_ref()
                .is_some_and(|m| matches!(m, ActiveModal::ScreenCastPicker(p) if p.thumbs.owns_session(session_id)))
            {
                let stopped = if let Some(ActiveModal::ScreenCastPicker(picker)) = active_modal.as_mut() {
                    picker.thumbs.handle_capture_session_stopped(client, session_id)
                } else {
                    false
                };
                if stopped {
                    schedule_modal_repaint(client, gpu, active_modal, config);
                }
            } else {
                screencast.handle_capture_session_stopped(client, session_id);
            }
        }
        ShellEvent::OutputReady(_) => {
            idle_inhibit.handle_output_ready(client);
            refresh_screencast_picker_sources(client, gpu, active_modal, config);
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
            screencast.handle_output_removed(client, wl_output_id);
            idle_inhibit.handle_output_removed(client, wl_output_id);
            refresh_screencast_picker_sources(client, gpu, active_modal, config);
        }
        ShellEvent::ToplevelUpdated(_) | ShellEvent::ToplevelClosed { .. } => {
            refresh_screencast_picker_sources(client, gpu, active_modal, config);
        }
        ShellEvent::LayerConfigured { surface_id, serial, width, height } => {
            if idle_inhibit.handle_layer_configured(client, surface_id, serial) {
                return;
            }
            if let Some(modal) = active_modal.as_mut() {
                match modal.surface_mut().backdrop.handle_configure(
                    client,
                    surface_id,
                    serial,
                    width,
                    height,
                ) {
                    Ok(true) => {
                        let progress = modal.open_progress();
                        let _ = modal.surface_mut().backdrop.set_opacity(client, progress);
                        return;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        fail_active_modal(
                            client,
                            active_modal,
                            format!("portal backdrop configure failed: {err}"),
                        );
                        return;
                    }
                }
                if modal.surface().ids.surface_id == surface_id {
                    let progress = modal.open_progress();
                    let s = modal.surface_mut();
                    let w = if width == 0 { s.logical_size.0 } else { width };
                    let h = if height == 0 { s.logical_size.1 } else { height };
                    s.configured = Some((w, h));
                    s.pending_serial = Some(serial);
                    let _ = s.backdrop.set_opacity(client, progress);
                    present_active_modal(client, gpu, active_modal, config);
                    return;
                }
            }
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
            if idle_inhibit.handle_layer_closed(client, surface_id) {
                return;
            }
            if active_modal
                .as_ref()
                .is_some_and(|m| m.matches_surface(surface_id))
            {
                cancel_active_modal(client, active_modal);
                return;
            }
            let matches = active.as_ref().is_some_and(|req| {
                matches!(&req.phase, RequestPhase::ShowingOverlay { overlay, .. } if overlay.ids.surface_id == surface_id)
            });
            if matches {
                finish_request(active, client, ScreenshotReply::Cancelled);
            }
        }
        ShellEvent::FractionalScale { surface_id, scale_120 } => {
            if active_modal
                .as_ref()
                .is_some_and(|m| m.surface().ids.surface_id == surface_id)
            {
                if let Some(modal) = active_modal.as_mut() {
                    modal.surface_mut().scale_120 = scale_120;
                }
                schedule_modal_repaint(client, gpu, active_modal, config);
                return;
            }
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
            if let Some(modal) = active_modal.as_mut() {
                let s = modal.surface_mut();
                if s.swapchain.mark_released(buffer_id) {
                    if s.dirty && !s.frame_pending {
                        present_active_modal(client, gpu, active_modal, config);
                    }
                    return;
                }
            }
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
            if active_modal
                .as_ref()
                .is_some_and(|m| m.surface().ids.surface_id == surface_id)
            {
                let should_present = if let Some(modal) = active_modal.as_mut() {
                    modal.surface_mut().frame_pending = false;
                    let was_animating = modal.is_animating();
                    let motion_active = modal.tick(Instant::now());
                    let progress = modal.open_progress();
                    let _ = modal.surface_mut().backdrop.set_opacity(client, progress);
                    was_animating || motion_active || modal.surface().dirty
                } else {
                    false
                };
                if should_present {
                    present_active_modal(client, gpu, active_modal, config);
                }
                return;
            }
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
            if let Some(modal) = active_modal.as_mut() {
                if modal.surface().backdrop.surface_id() == Some(surface_id) {
                    client.set_cursor_shape(serial, wp_cursor_shape_device_v1::SHAPE_DEFAULT);
                    return;
                }
                if modal.surface().ids.surface_id == surface_id {
                    let hovered_changed = {
                        let s = modal.surface_mut();
                        s.pointer_enter_serial = Some(serial);
                        s.pointer_pos = Some((x, y));
                        let scale = effective_scale(&s.ids, s.scale_120);
                        let px = (x as f32) * scale;
                        let py = (y as f32) * scale;
                        let new_hovered = match modal {
                            ActiveModal::ScreenCastPicker(p) => {
                                p.view.hit_test(px, py).map(|(id, _)| id)
                            }
                            ActiveModal::Consent(c) => c.view.hit_test(px, py).map(|(id, _)| id),
                        };
                        let s = modal.surface_mut();
                        let changed = new_hovered != s.hovered_hit;
                        s.hovered_hit = new_hovered;
                        s.update_cursor_shape(client, new_hovered.is_some());
                        changed
                    };
                    if hovered_changed {
                        schedule_modal_repaint(client, gpu, active_modal, config);
                    }
                    return;
                }
            }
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
            if let Some(modal) = active_modal.as_mut() {
                if modal.surface().ids.surface_id == surface_id {
                    let hovered_changed = {
                        let s = modal.surface_mut();
                        s.pointer_pos = Some((x, y));
                        let scale = effective_scale(&s.ids, s.scale_120);
                        let px = (x as f32) * scale;
                        let py = (y as f32) * scale;
                        let new_hovered = match modal {
                            ActiveModal::ScreenCastPicker(p) => {
                                p.view.hit_test(px, py).map(|(id, _)| id)
                            }
                            ActiveModal::Consent(c) => c.view.hit_test(px, py).map(|(id, _)| id),
                        };
                        let s = modal.surface_mut();
                        let changed = new_hovered != s.hovered_hit;
                        s.hovered_hit = new_hovered;
                        s.update_cursor_shape(client, new_hovered.is_some());
                        changed
                    };
                    if hovered_changed {
                        schedule_modal_repaint(client, gpu, active_modal, config);
                    }
                    return;
                }
            }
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
            if let Some(modal) = active_modal.as_mut() {
                if modal.surface().ids.surface_id == surface_id {
                    let s = modal.surface_mut();
                    s.pointer_enter_serial = None;
                    s.last_cursor_shape = None;
                    s.pointer_pos = None;
                    if s.hovered_hit.take().is_some() {
                        schedule_modal_repaint(client, gpu, active_modal, config);
                    }
                    return;
                }
            }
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
            if let Some(modal) = active_modal.as_mut() {
                if modal.surface().backdrop.surface_id() == Some(surface_id) {
                    if pressed && button == wl_pointer::BTN_LEFT {
                        modal.trigger_nudge(Instant::now());
                        schedule_modal_repaint(client, gpu, active_modal, config);
                    }
                    return;
                }
                if modal.surface().ids.surface_id == surface_id {
                    if pressed && button == wl_pointer::BTN_LEFT {
                        let s = modal.surface();
                        let Some((x, y)) = s.pointer_pos else {
                            return;
                        };
                        let scale = effective_scale(&s.ids, s.scale_120);
                        let px = (x as f32) * scale;
                        let py = (y as f32) * scale;
                        match modal {
                            ActiveModal::ScreenCastPicker(p) => {
                                if let Some((_, action)) = p.view.hit_test(px, py) {
                                    apply_screencast_picker_action(
                                        client,
                                        gpu,
                                        active_modal,
                                        screencast,
                                        config,
                                        action,
                                    );
                                }
                            }
                            ActiveModal::Consent(c) => {
                                if let Some((_, action)) = c.view.hit_test(px, py) {
                                    apply_consent_action(
                                        client,
                                        gpu,
                                        active_modal,
                                        config,
                                        action,
                                    );
                                }
                            }
                        }
                    }
                    return;
                }
            }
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
                (req.on_reply)(reply);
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
            if let Some(modal) = active_modal.as_mut() {
                match modal {
                    ActiveModal::ScreenCastPicker(p) => {
                        if let Some(action) = p.view.handle_key(keysym, &p.picker_cfg, &p.items) {
                            apply_screencast_picker_action(
                                client,
                                gpu,
                                active_modal,
                                screencast,
                                config,
                                action,
                            );
                        } else {
                            schedule_modal_repaint(client, gpu, active_modal, config);
                        }
                    }
                    ActiveModal::Consent(c) => {
                        if let Some(action) = c.view.handle_key(keysym, c.request.allow_persist) {
                            apply_consent_action(client, gpu, active_modal, config, action);
                        } else {
                            schedule_modal_repaint(client, gpu, active_modal, config);
                        }
                    }
                }
                return;
            }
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
                (req.on_reply)(reply);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn process_mailbox_batch(
    batch: Vec<WorkerWork>,
    client: &mut WaylandClient,
    config: &mut ShellConfig,
    gpu: &mut Option<PortalGpuState>,
    gbm_cache: &mut Option<Rc<GbmAllocator>>,
    active: &mut Option<ActiveRequest>,
    active_modal: &mut Option<ActiveModal>,
    modal_queue: &mut VecDeque<QueuedModal>,
    screencast: &mut ScreenCastManager,
    idle_inhibit: &mut IdleInhibitManager,
) -> bool {
    let mut config_updated = false;
    for work in batch {
        match work {
            WorkerWork::Shutdown => return true,
            WorkerWork::UpdateConfig(next_cfg) => {
                *config = next_cfg;
                config_updated = true;
            }
            WorkerWork::Screenshot(sw) => match sw {
                ScreenshotWork::Start { handle, kind, on_reply } => {
                    start_request(client, active, active_modal, handle, kind, on_reply);
                }
                ScreenshotWork::Cancel { handle } => {
                    if active.as_ref().is_some_and(|req| req.handle == handle) {
                        finish_request(active, client, ScreenshotReply::Cancelled);
                    }
                }
            },
            WorkerWork::ScreenCast(scw) => {
                handle_screencast_work(
                    client,
                    gpu,
                    gbm_cache,
                    active,
                    active_modal,
                    modal_queue,
                    screencast,
                    config,
                    scw,
                );
            }
            WorkerWork::Consent(cw) => {
                handle_consent_work(
                    client,
                    gpu,
                    gbm_cache,
                    active,
                    active_modal,
                    modal_queue,
                    config,
                    cw,
                );
            }
            WorkerWork::Inhibit(iw) => {
                idle_inhibit.handle_work(client, iw);
            }
        }
    }

    if config_updated {
        if let Some(gpu_state) = gpu.as_mut() {
            gpu_state.text.ensure_font_family(&config.theme.font);
        }
        if let (Some(req), Some(gpu_state)) = (active.as_mut(), gpu.as_mut()) {
            if let RequestPhase::ShowingOverlay { overlay, .. } = &mut req.phase {
                overlay.dirty = true;
                if !overlay.frame_pending {
                    if let Some((w, h)) = overlay.configured {
                        if let Err(err) =
                            present_active_overlay(client, gpu_state, overlay, config, w, h)
                        {
                            finish_request(active, client, ScreenshotReply::Error(err));
                        }
                    }
                }
            }
        }
        schedule_modal_repaint(client, gpu, active_modal, config);
    }

    pump_modal_queue(client, gpu, gbm_cache, active, active_modal, modal_queue, config);
    false
}

fn run_worker_loop(
    mut client: WaylandClient,
    mut config: ShellConfig,
    wakeup_read_fd: OwnedFd,
    wakeup_write_fd: Arc<OwnedFd>,
    mailbox: Arc<WorkerMailbox>,
    on_session_closed: Arc<dyn Fn(String) + Send + Sync>,
) {
    let mut gbm_cache: Option<Rc<GbmAllocator>> = None;
    let mut gpu: Option<PortalGpuState> = None;
    let mut gpu_idle_deadline: Option<Instant> = None;
    let mut worker_idle_deadline: Option<Instant> = None;
    let mut active: Option<ActiveRequest> = None;
    let mut active_modal: Option<ActiveModal> = None;
    let mut modal_queue: VecDeque<QueuedModal> = VecDeque::new();
    let (pw_event_tx, pw_event_rx) = mpsc::channel();
    let mut screencast = ScreenCastManager::new(pw_event_tx, wakeup_write_fd, on_session_closed);
    let mut idle_inhibit = IdleInhibitManager::default();

    loop {
        if let Err(err) = client.flush() {
            log::warn!("portal Wayland flush failed: {err}");
            finish_request(
                &mut active,
                &mut client,
                ScreenshotReply::Error(format!("Wayland flush failed: {err}")),
            );
            cancel_all_modals(&mut client, &mut active_modal, &mut modal_queue);
            break;
        }

        let mut wl_events = PollFlags::POLLIN;
        if client.has_pending_write() {
            wl_events |= PollFlags::POLLOUT;
        }

        let now = Instant::now();
        let (gpu_busy, worker_busy) = portal_busy_flags(
            active.is_some(),
            active_modal.is_some(),
            !modal_queue.is_empty(),
            !screencast.is_idle(),
            idle_inhibit.is_active(),
        );
        gpu_idle_deadline = next_gpu_idle_deadline(
            gpu_idle_deadline,
            gpu.is_some() || gbm_cache.is_some(),
            gpu_busy,
            now,
            PORTAL_GPU_IDLE_GRACE,
        );
        if let Some(deadline) = gpu_idle_deadline {
            if now >= deadline {
                // Drop EGL/GLES state before GBM so GL/EGL teardown completes before `gbm_device_destroy`.
                gpu = None;
                gbm_cache = None;
                crate::mem_hygiene::trim_glibc_heap();
                gpu_idle_deadline = None;
            }
        }

        worker_idle_deadline = next_worker_idle_deadline(
            worker_idle_deadline,
            worker_busy,
            now,
            PORTAL_WORKER_IDLE_GRACE,
        );
        if worker_idle_deadline.is_some_and(|d| now >= d) && !worker_busy {
            if mailbox.try_close_if_empty() {
                break;
            }
            worker_idle_deadline = None;
            drain_pipe(wakeup_read_fd.as_fd());
            let batch = mailbox.drain();
            let should_shutdown = process_mailbox_batch(
                batch,
                &mut client,
                &mut config,
                &mut gpu,
                &mut gbm_cache,
                &mut active,
                &mut active_modal,
                &mut modal_queue,
                &mut screencast,
                &mut idle_inhibit,
            );
            if should_shutdown {
                break;
            }
            continue;
        }

        let next_deadline = match (gpu_idle_deadline, worker_idle_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let poll_timeout = match next_deadline {
            None => PollTimeout::NONE,
            Some(deadline) => PollTimeout::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
            )
            .unwrap_or(PollTimeout::MAX),
        };

        let (wl_revents, wakeup_revents) = {
            // SAFETY: `client` owns the socket fd and stays alive for the duration of `poll()`.
            let wl_fd = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
            let mut pollfds = [
                PollFd::new(wl_fd, wl_events),
                PollFd::new(wakeup_read_fd.as_fd(), PollFlags::POLLIN),
            ];

            match poll(&mut pollfds, poll_timeout) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(err) => {
                    log::warn!("portal Wayland poll failed: {err}");
                    finish_request(
                        &mut active,
                        &mut client,
                        ScreenshotReply::Error(format!("Wayland poll failed: {err}")),
                    );
                    cancel_all_modals(&mut client, &mut active_modal, &mut modal_queue);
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
                    screencast.drain_cursor_events(&mut client);
                    for event in events {
                        handle_shell_event(
                            &mut client,
                            &mut gpu,
                            &mut gbm_cache,
                            &mut active,
                            &mut active_modal,
                            &mut screencast,
                            &mut idle_inhibit,
                            &config,
                            event,
                        );
                    }
                    pump_modal_queue(
                        &mut client,
                        &mut gpu,
                        &mut gbm_cache,
                        &active,
                        &mut active_modal,
                        &mut modal_queue,
                        &config,
                    );
                }
                Err(err) => {
                    log::warn!("portal Wayland dispatch failed: {err}");
                    finish_request(
                        &mut active,
                        &mut client,
                        ScreenshotReply::Error(format!("Wayland connection closed: {err}")),
                    );
                    cancel_all_modals(&mut client, &mut active_modal, &mut modal_queue);
                    break;
                }
            }
        }

        if wakeup_revents.intersects(PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP) {
            drain_pipe(wakeup_read_fd.as_fd());

            let batch = mailbox.drain();
            if process_mailbox_batch(
                batch,
                &mut client,
                &mut config,
                &mut gpu,
                &mut gbm_cache,
                &mut active,
                &mut active_modal,
                &mut modal_queue,
                &mut screencast,
                &mut idle_inhibit,
            ) {
                break;
            }

            while let Ok(pw_event) = pw_event_rx.try_recv() {
                screencast.handle_pw_event(&mut client, &mut gbm_cache, pw_event);
            }
        }
    }

    finish_request(&mut active, &mut client, ScreenshotReply::Cancelled);
    cancel_all_modals(&mut client, &mut active_modal, &mut modal_queue);
    screencast.shutdown_all(&mut client);
    idle_inhibit.shutdown(&mut client);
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

    #[test]
    fn resolve_restore_targets_matches_live_sources_and_returns_empty_when_unmatched() {
        let outputs = vec![
            OutputInfo {
                global_name: 1,
                wl_output_id: 10,
                name: Some("DP-1".to_string()),
                width: 2560,
                height: 1440,
                scale: 1,
                logical_width: None,
                logical_height: None,
            },
            OutputInfo {
                global_name: 2,
                wl_output_id: 11,
                name: Some("HDMI-A-1".to_string()),
                width: 1920,
                height: 1080,
                scale: 1,
                logical_width: None,
                logical_height: None,
            },
        ];
        let toplevels = vec![
            ForeignToplevelInfo {
                handle_id: 20,
                identifier: "win-a".to_string(),
                title: "Editor".to_string(),
                app_id: "org.example.Editor".to_string(),
            },
            ForeignToplevelInfo {
                handle_id: 21,
                identifier: "win-b".to_string(),
                title: "Terminal".to_string(),
                app_id: "org.example.Term".to_string(),
            },
        ];

        // Absent restore_data returns empty Vec so interactive picker is opened.
        let opts_default = ScreenCastSelectOptions::default();
        assert!(resolve_restore_targets(&outputs, &toplevels, true, true, &opts_default).is_empty());

        // Unmatched restore_data returns empty Vec so interactive picker is opened.
        let opts_unmatched = ScreenCastSelectOptions {
            source_types: SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW,
            restore_data: Some(RestoreSourceDescriptor {
                sources: vec![
                    ScreenCastSourceTarget::Monitor { output_name: "eDP-9".to_string() },
                    ScreenCastSourceTarget::Window {
                        identifier: "missing".to_string(),
                        app_id: "org.example.Ghost".to_string(),
                        title: "Ghost".to_string(),
                    },
                ],
                cursor_mode: 1,
            }),
            ..Default::default()
        };
        assert!(
            resolve_restore_targets(&outputs, &toplevels, true, true, &opts_unmatched).is_empty()
        );

        // Restore by monitor name selects matching second output.
        let opts_restore_mon = ScreenCastSelectOptions {
            restore_data: Some(RestoreSourceDescriptor {
                sources: vec![ScreenCastSourceTarget::Monitor {
                    output_name: "HDMI-A-1".to_string(),
                }],
                cursor_mode: 1,
            }),
            ..Default::default()
        };
        assert_eq!(
            resolve_restore_targets(&outputs, &toplevels, true, true, &opts_restore_mon),
            vec![ResolvedTarget::Monitor(outputs[1].clone())]
        );

        // Restore window falls back to (app_id, title) when identifier changed, and caps when multiple == false.
        let opts_restore_win = ScreenCastSelectOptions {
            source_types: SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW,
            multiple: false,
            restore_data: Some(RestoreSourceDescriptor {
                sources: vec![
                    ScreenCastSourceTarget::Window {
                        identifier: "stale-id".to_string(),
                        app_id: "org.example.Term".to_string(),
                        title: "Terminal".to_string(),
                    },
                    ScreenCastSourceTarget::Monitor { output_name: "DP-1".to_string() },
                ],
                cursor_mode: 1,
            }),
            ..Default::default()
        };
        assert_eq!(
            resolve_restore_targets(&outputs, &toplevels, true, true, &opts_restore_win),
            vec![ResolvedTarget::Window(toplevels[1].clone())]
        );

        // multiple == true returns both restored targets deduplicated.
        let opts_multi = ScreenCastSelectOptions { multiple: true, ..opts_restore_win };
        assert_eq!(
            resolve_restore_targets(&outputs, &toplevels, true, true, &opts_multi),
            vec![
                ResolvedTarget::Window(toplevels[1].clone()),
                ResolvedTarget::Monitor(outputs[0].clone()),
            ]
        );

        // Missing capture capability yields empty Vec even with restore_data.
        assert!(resolve_restore_targets(&outputs, &toplevels, false, false, &opts_multi).is_empty());
    }

    #[test]
    fn build_picker_items_filters_by_source_types_and_maps_back_to_targets() {
        let outputs = vec![
            OutputInfo {
                global_name: 1,
                wl_output_id: 10,
                name: Some("DP-1".to_string()),
                width: 2560,
                height: 1440,
                scale: 1,
                logical_width: None,
                logical_height: None,
            },
            OutputInfo {
                global_name: 2,
                wl_output_id: 11,
                name: None,
                width: 1920,
                height: 1080,
                scale: 2,
                logical_width: None,
                logical_height: None,
            },
        ];
        let toplevels = vec![
            ForeignToplevelInfo {
                handle_id: 20,
                identifier: "win-a".to_string(),
                title: "Editor".to_string(),
                app_id: "org.example.Editor".to_string(),
            },
            ForeignToplevelInfo {
                handle_id: 21,
                identifier: "win-b".to_string(),
                title: String::new(),
                app_id: "org.example.Term".to_string(),
            },
        ];

        let mon_only = build_picker_items(&outputs, &toplevels, true, true, SOURCE_TYPE_MONITOR);
        assert_eq!(mon_only.len(), 2);
        assert!(mon_only
            .iter()
            .all(|i| i.tab == ScreenCastPickerTab::Monitors));
        assert_eq!(mon_only[0].id, monitor_item_id(10));
        assert_eq!(mon_only[0].title, "DP-1");
        assert_eq!(mon_only[0].subtitle, "2560x1440");
        assert_eq!(mon_only[1].id, monitor_item_id(11));
        assert_eq!(mon_only[1].title, "Monitor 11");

        let win_only = build_picker_items(&outputs, &toplevels, true, true, SOURCE_TYPE_WINDOW);
        assert_eq!(win_only.len(), 2);
        assert!(win_only
            .iter()
            .all(|i| i.tab == ScreenCastPickerTab::Windows));
        assert_eq!(win_only[0].id, window_item_id(20));
        assert_eq!(win_only[0].title, "Editor");
        assert_eq!(win_only[0].subtitle, "org.example.Editor");
        assert_eq!(win_only[1].id, window_item_id(21));
        assert_eq!(win_only[1].title, "org.example.Term");

        let both = build_picker_items(
            &outputs,
            &toplevels,
            true,
            true,
            SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW,
        );
        assert_eq!(both.len(), 4);

        // Capability gating suppresses disallowed categories.
        let no_win_cap = build_picker_items(
            &outputs,
            &toplevels,
            true,
            false,
            SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW,
        );
        assert_eq!(no_win_cap.len(), 2);
        assert!(no_win_cap
            .iter()
            .all(|i| i.tab == ScreenCastPickerTab::Monitors));

        // Round-trip resolution maps IDs back to ResolvedTarget, deduplicates, and respects `multiple`.
        let selected =
            vec![window_item_id(21), monitor_item_id(10), window_item_id(21), "bogus:99".into()];
        assert_eq!(
            resolve_picker_targets(&selected, &outputs, &toplevels, true, true, true),
            vec![
                ResolvedTarget::Window(toplevels[1].clone()),
                ResolvedTarget::Monitor(outputs[0].clone()),
            ]
        );
        assert_eq!(
            resolve_picker_targets(&selected, &outputs, &toplevels, true, true, false),
            vec![ResolvedTarget::Window(toplevels[1].clone())]
        );
    }

    #[test]
    fn build_stream_video_spec_filters_formats_and_respects_dmabuf_disabled() {
        let constraints = CaptureConstraints {
            width: 1920,
            height: 1080,
            shm_formats: vec![wl_shm::FORMAT_ARGB8888, 0x9999_9999, wl_shm::FORMAT_XRGB8888],
            dmabuf_device: None,
            dmabuf_formats: vec![
                (proto::DRM_FORMAT_ARGB8888, vec![proto::DRM_FORMAT_MOD_LINEAR]),
                (proto::DRM_FORMAT_XRGB8888, vec![]), // empty modifiers skipped
                (0xdead_beef, vec![0]),               // unknown fourcc skipped
            ],
        };

        let enabled = build_stream_video_spec(&constraints, true, false);
        assert_eq!(enabled.width, 1920);
        assert_eq!(enabled.height, 1080);
        assert!(enabled.cursor_metadata);
        assert_eq!(
            enabled.dmabuf_formats,
            vec![(proto::DRM_FORMAT_ARGB8888, vec![proto::DRM_FORMAT_MOD_LINEAR])]
        );
        assert_eq!(enabled.shm_formats, vec![wl_shm::FORMAT_ARGB8888, wl_shm::FORMAT_XRGB8888]);

        let disabled = build_stream_video_spec(&constraints, false, true);
        assert!(!disabled.cursor_metadata);
        assert!(disabled.dmabuf_formats.is_empty());
        assert_eq!(disabled.shm_formats, vec![wl_shm::FORMAT_ARGB8888, wl_shm::FORMAT_XRGB8888]);
    }

    #[test]
    fn apply_cursor_session_event_updates_cursor_meta_state() {
        let mut state = CursorMetaState::default();
        assert!(!state.visible);

        apply_cursor_session_event(&mut state, CursorSessionEvent::Enter { cursor_session_id: 7 });
        apply_cursor_session_event(
            &mut state,
            CursorSessionEvent::Position { cursor_session_id: 7, x: 320, y: 240 },
        );
        apply_cursor_session_event(
            &mut state,
            CursorSessionEvent::Hotspot { cursor_session_id: 7, x: 4, y: 8 },
        );
        assert_eq!(
            state,
            CursorMetaState { visible: true, x: 320, y: 240, hotspot_x: 4, hotspot_y: 8 }
        );

        apply_cursor_session_event(&mut state, CursorSessionEvent::Leave { cursor_session_id: 7 });
        assert!(!state.visible);
    }

    #[test]
    fn idle_inhibit_token_refcount_tracks_active_transitions() {
        let mut mgr = IdleInhibitManager::default();
        assert!(!mgr.is_active());

        // 0 -> 1 activates.
        assert!(mgr.acquire_token("/req/1".to_string()));
        assert!(mgr.is_active());

        // Duplicate token is idempotent and does not trigger 0 -> 1 again.
        assert!(!mgr.acquire_token("/req/1".to_string()));
        assert!(mgr.is_active());

        // 1 -> 2 stays active.
        assert!(!mgr.acquire_token("/req/2".to_string()));
        assert!(mgr.is_active());

        // 2 -> 1 stays active.
        assert!(!mgr.release_token("/req/1"));
        assert!(mgr.is_active());

        // Unknown token is a no-op.
        assert!(!mgr.release_token("/req/unknown"));
        assert!(mgr.is_active());

        // 1 -> 0 deactivates.
        assert!(mgr.release_token("/req/2"));
        assert!(!mgr.is_active());
    }

    #[test]
    fn gpu_idle_deadline_arms_only_when_idle_with_resources_and_resets_when_busy() {
        let t0 = Instant::now();
        let grace = Duration::from_secs(30);

        // No resources -> None regardless of busy state.
        assert_eq!(next_gpu_idle_deadline(None, false, false, t0, grace), None);
        assert_eq!(next_gpu_idle_deadline(None, false, true, t0, grace), None);

        // Busy with resources -> None.
        assert_eq!(next_gpu_idle_deadline(None, true, true, t0, grace), None);

        // Idle with resources -> arms deadline at now + grace.
        let armed = next_gpu_idle_deadline(None, true, false, t0, grace);
        assert_eq!(armed, Some(t0 + grace));

        // Subsequent idle checks preserve the existing deadline.
        let t1 = t0 + Duration::from_secs(5);
        assert_eq!(next_gpu_idle_deadline(armed, true, false, t1, grace), armed);

        // Becoming busy clears the armed deadline.
        assert_eq!(next_gpu_idle_deadline(armed, true, true, t1, grace), None);

        // Losing resources clears the armed deadline.
        assert_eq!(next_gpu_idle_deadline(armed, false, false, t1, grace), None);
    }

    #[test]
    fn screencast_manager_is_idle_and_shutdown_pw_if_idle() {
        let (_read_fd, write_fd) = create_wakeup_pipe().expect("wakeup pipe");
        let (pw_event_tx, _pw_event_rx) = mpsc::channel();
        let mut mgr = ScreenCastManager::new(pw_event_tx, Arc::new(write_fd), Arc::new(|_| {}));

        assert!(mgr.is_idle());
        mgr.shutdown_pw_if_idle();

        mgr.pending_starts.push(PendingStart {
            handle: "/req/1".to_string(),
            session_handle: "/sess/1".to_string(),
            stream_ids: vec![1],
            ready_nodes: HashMap::new(),
            restore_descriptor: None,
            effective_persist_mode: 0,
            on_reply: Arc::new(|_| {}),
        });
        assert!(!mgr.is_idle());
        mgr.shutdown_pw_if_idle();

        mgr.pending_starts.clear();
        assert!(mgr.is_idle());
        mgr.shutdown_pw_if_idle();
    }

    #[test]
    fn lazy_handle_starts_idle_and_ignores_non_spawning_cancels_and_config_updates() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_cb = Arc::clone(&spawn_count);
        let spawner: WorkerSpawner =
            Arc::new(move |_gen, _cfg, _mailbox, _rfd, _wfd, _on_closed, _on_exit| {
                spawn_count_cb.fetch_add(1, Ordering::SeqCst);
                Ok(thread::spawn(|| {}))
            });

        let mut handle = PortalWaylandHandle::new_lazy_with_spawner(
            ShellConfig::default(),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            spawner,
        );
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);

        let sender = handle.sender();
        handle.update_config(ShellConfig::default());
        sender.update_config(ShellConfig::default());
        assert!(!sender.send_screenshot(ScreenshotWork::Cancel { handle: "/req/1".into() }));
        assert!(!sender.send_screencast(ScreenCastWork::CancelRequest { handle: "/req/2".into() }));
        assert!(!sender
            .send_screencast(ScreenCastWork::StopSession { session_handle: "/sess/1".into() }));
        assert!(!sender.send_inhibit(InhibitWork::ReleaseIdle { token: "tok-1".into() }));
        assert!(!sender.send_consent(ConsentWork::Cancel { handle: "/req/3".into() }));
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);

        handle.shutdown();
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);
        assert!(!sender.send_inhibit(InhibitWork::AcquireIdle { token: "tok-2".into() }));
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn lazy_handle_spawns_on_request_resyncs_latest_config_and_reaps_on_idle_exit() {
        let mut updated_cfg = ShellConfig::default();
        updated_cfg.theme.font = "CustomTestFont".to_string();
        updated_cfg.theme.highlight = Rgba::rgb(0x12, 0x34, 0x56);

        let (spawned_tx, spawned_rx) = mpsc::channel::<(u64, ShellConfig)>();
        let (exit_tx, exit_rx) = mpsc::channel::<u64>();

        let spawner: WorkerSpawner = Arc::new(
            move |gen, cfg, mailbox, wakeup_read_fd, _wakeup_write_fd, _on_closed, on_exit| {
                let _ = spawned_tx.send((gen, cfg));
                Ok(thread::spawn(move || {
                    let _guard = WorkerExitGuard {
                        generation: gen,
                        mailbox: Arc::clone(&mailbox),
                        on_worker_exit: on_exit,
                    };
                    loop {
                        let mut pollfds = [PollFd::new(wakeup_read_fd.as_fd(), PollFlags::POLLIN)];
                        let _ = poll(&mut pollfds, PollTimeout::from(500u16));
                        drain_pipe(wakeup_read_fd.as_fd());
                        for work in mailbox.drain() {
                            match work {
                                WorkerWork::Screenshot(ScreenshotWork::Start {
                                    on_reply, ..
                                }) => {
                                    on_reply(ScreenshotReply::Cancelled);
                                    if mailbox.try_close_if_empty() {
                                        return;
                                    }
                                }
                                WorkerWork::Shutdown => return,
                                _ => {}
                            }
                        }
                    }
                }))
            },
        );

        let mut handle = PortalWaylandHandle::new_lazy_with_spawner(
            ShellConfig::default(),
            Arc::new(|_| {}),
            Arc::new(move |gen| {
                let _ = exit_tx.send(gen);
            }),
            spawner,
        );
        handle.update_config(updated_cfg.clone());

        let (reply_tx, reply_rx) = mpsc::channel();
        let sender = handle.sender();
        assert!(sender.send_screenshot(ScreenshotWork::Start {
            handle: "/req/shot1".to_string(),
            kind: ScreenshotKind::Fullscreen,
            on_reply: Arc::new(move |reply| {
                let _ = reply_tx.send(reply);
            }),
        }));

        let (gen1, cfg1) = spawned_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("spawned gen 1");
        assert_eq!(gen1, 1);
        assert_eq!(cfg1, updated_cfg);
        assert_eq!(
            reply_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("screenshot reply"),
            ScreenshotReply::Cancelled
        );

        let exited_gen = exit_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker exit");
        assert_eq!(exited_gen, 1);
        sender.reap_exited(exited_gen);

        {
            let state = sender.state.lock().unwrap();
            assert!(state.active.is_none());
        }

        // Next spawning request spawns generation 2 cleanly.
        let (reply2_tx, reply2_rx) = mpsc::channel();
        assert!(sender.send_screenshot(ScreenshotWork::Start {
            handle: "/req/shot2".to_string(),
            kind: ScreenshotKind::Interactive,
            on_reply: Arc::new(move |reply| {
                let _ = reply2_tx.send(reply);
            }),
        }));
        let (gen2, _) = spawned_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("spawned gen 2");
        assert_eq!(gen2, 2);
        assert_eq!(
            reply2_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("screenshot reply 2"),
            ScreenshotReply::Cancelled
        );
        let exited_gen2 = exit_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker exit 2");
        assert_eq!(exited_gen2, 2);
        sender.reap_exited(exited_gen2);
        handle.shutdown();
    }

    #[test]
    fn lazy_handle_respawns_and_retries_on_send_vs_teardown_race() {
        let (gen1_closed_tx, gen1_closed_rx) = mpsc::channel::<()>();
        let (delivered_tx, delivered_rx) = mpsc::channel::<(u64, String)>();
        let (exit_tx, exit_rx) = mpsc::channel::<u64>();

        let spawner: WorkerSpawner = Arc::new(
            move |gen, _cfg, mailbox, wakeup_read_fd, _wakeup_write_fd, _on_closed, on_exit| {
                let gen1_closed_tx = gen1_closed_tx.clone();
                let delivered_tx = delivered_tx.clone();
                Ok(thread::spawn(move || {
                    let _guard = WorkerExitGuard {
                        generation: gen,
                        mailbox: Arc::clone(&mailbox),
                        on_worker_exit: on_exit,
                    };
                    loop {
                        let mut pollfds = [PollFd::new(wakeup_read_fd.as_fd(), PollFlags::POLLIN)];
                        let _ = poll(&mut pollfds, PollTimeout::from(500u16));
                        drain_pipe(wakeup_read_fd.as_fd());
                        for work in mailbox.drain() {
                            match work {
                                WorkerWork::Inhibit(InhibitWork::AcquireIdle { token }) => {
                                    let _ = delivered_tx.send((gen, token));
                                    if gen == 1 && mailbox.try_close_if_empty() {
                                        let _ = gen1_closed_tx.send(());
                                        return;
                                    }
                                }
                                WorkerWork::Screenshot(ScreenshotWork::Start {
                                    handle,
                                    on_reply,
                                    ..
                                }) => {
                                    let _ = delivered_tx.send((gen, handle));
                                    on_reply(ScreenshotReply::Cancelled);
                                }
                                WorkerWork::Shutdown => return,
                                _ => {}
                            }
                        }
                    }
                }))
            },
        );

        let mut handle = PortalWaylandHandle::new_lazy_with_spawner(
            ShellConfig::default(),
            Arc::new(|_| {}),
            Arc::new(move |gen| {
                let _ = exit_tx.send(gen);
            }),
            spawner,
        );
        let sender = handle.sender();

        assert!(sender.send_inhibit(InhibitWork::AcquireIdle { token: "inhibit-1".into() }));
        assert_eq!(
            delivered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("gen 1 delivery"),
            (1, "inhibit-1".to_string())
        );

        // Wait until gen 1 has closed its mailbox (simulating concurrent idle teardown before reap_exited(1)).
        gen1_closed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("gen 1 closed mailbox");
        assert_eq!(
            exit_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("gen 1 exit event"),
            1
        );

        // Send a new request while gen 1 has not yet been reaped via reap_exited(1).
        let (reply_tx, reply_rx) = mpsc::channel();
        assert!(sender.send_screenshot(ScreenshotWork::Start {
            handle: "/req/race-retry".to_string(),
            kind: ScreenshotKind::PickColor,
            on_reply: Arc::new(move |r| {
                let _ = reply_tx.send(r);
            }),
        }));

        assert_eq!(
            delivered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("gen 2 retry delivery"),
            (2, "/req/race-retry".to_string())
        );
        assert_eq!(
            reply_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("gen 2 retry reply"),
            ScreenshotReply::Cancelled
        );

        // Stale reap_exited(1) after generation 2 has spawned must leave generation 2 intact.
        sender.reap_exited(1);
        assert!(sender.send_inhibit(InhibitWork::AcquireIdle { token: "still-gen-2".into() }));
        assert_eq!(
            delivered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("gen 2 remains active"),
            (2, "still-gen-2".to_string())
        );

        handle.shutdown();
    }

    #[test]
    fn worker_idle_deadline_inhibited_by_all_five_active_work_classes() {
        let t0 = Instant::now();
        let grace = PORTAL_WORKER_IDLE_GRACE;

        // 1. Active screenshot/color-picker request inhibits both GPU and worker teardown.
        assert_eq!(portal_busy_flags(true, false, false, false, false), (true, true));
        // 2. Active modal inhibits both GPU and worker teardown.
        assert_eq!(portal_busy_flags(false, true, false, false, false), (true, true));
        // 3. Queued modals inhibit both GPU and worker teardown.
        assert_eq!(portal_busy_flags(false, false, true, false, false), (true, true));
        // 4. Active screencast session/pending start inhibits both GPU and worker teardown.
        assert_eq!(portal_busy_flags(false, false, false, true, false), (true, true));
        // 5. Active idle inhibit keeps worker alive while still allowing GPU/GBM drop!
        let (gpu_busy, worker_busy) = portal_busy_flags(false, false, false, false, true);
        assert!(!gpu_busy);
        assert!(worker_busy);
        assert_eq!(next_gpu_idle_deadline(None, true, gpu_busy, t0, grace), Some(t0 + grace));
        assert_eq!(next_worker_idle_deadline(None, worker_busy, t0, grace), None);

        // When all 5 active-work classes are idle, worker deadline arms at now + grace.
        let (gpu_busy, worker_busy) = portal_busy_flags(false, false, false, false, false);
        assert!(!gpu_busy);
        assert!(!worker_busy);
        let armed = next_worker_idle_deadline(None, worker_busy, t0, grace);
        assert_eq!(armed, Some(t0 + grace));

        // Subsequent idle checks preserve the armed deadline.
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(next_worker_idle_deadline(armed, false, t1, grace), armed);

        // Becoming busy again clears the armed deadline.
        assert_eq!(next_worker_idle_deadline(armed, true, t1, grace), None);
    }

    #[test]
    fn worker_exit_guard_drains_and_replies_with_errors_and_notifies() {
        let mailbox = Arc::new(WorkerMailbox::new());
        let (shot_tx, shot_rx) = mpsc::channel();
        let (sc_tx, sc_rx) = mpsc::channel();
        let (consent_tx, consent_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel();

        assert!(mailbox
            .try_send(WorkerWork::Screenshot(ScreenshotWork::Start {
                handle: "/req/s1".into(),
                kind: ScreenshotKind::Fullscreen,
                on_reply: Arc::new(move |r| {
                    let _ = shot_tx.send(r);
                }),
            }))
            .is_ok());
        assert!(mailbox
            .try_send(WorkerWork::ScreenCast(ScreenCastWork::StartSession {
                handle: "/req/sc1".into(),
                session_handle: "/sess/sc1".into(),
                app_id: "org.example.App".into(),
                options: ScreenCastSelectOptions::default(),
                on_reply: Arc::new(move |r| {
                    let _ = sc_tx.send(r);
                }),
            }))
            .is_ok());
        assert!(mailbox
            .try_send(WorkerWork::Consent(ConsentWork::Prompt {
                handle: "/req/c1".into(),
                request: PortalConsentRequest {
                    app_id: "org.example.App".into(),
                    title: "Allow".into(),
                    body: "Body".into(),
                    icon_glyph: None,
                    allow_persist: false,
                    confirm_label: "Allow".into(),
                    deny_label: "Deny".into(),
                },
                on_reply: Arc::new(move |r| {
                    let _ = consent_tx.send(r);
                }),
            }))
            .is_ok());

        let guard = WorkerExitGuard {
            generation: 7,
            mailbox: Arc::clone(&mailbox),
            on_worker_exit: Arc::new(move |gen| {
                let _ = exit_tx.send(gen);
            }),
        };
        drop(guard);

        assert_eq!(
            shot_rx.try_recv().unwrap(),
            ScreenshotReply::Error("portal Wayland worker exited".into())
        );
        assert!(matches!(
            sc_rx.try_recv().unwrap(),
            ScreenCastStartReply::Error(msg) if msg == "portal Wayland worker exited"
        ));
        assert_eq!(consent_rx.try_recv().unwrap(), ConsentReply::Error);
        assert_eq!(exit_rx.try_recv().unwrap(), 7);

        // Mailbox is now closed and rejects further sends while preserving payload.
        let err = mailbox
            .try_send(WorkerWork::Inhibit(InhibitWork::AcquireIdle { token: "t".into() }))
            .unwrap_err();
        assert!(
            matches!(err, WorkerWork::Inhibit(InhibitWork::AcquireIdle { token }) if token == "t")
        );
    }
}
