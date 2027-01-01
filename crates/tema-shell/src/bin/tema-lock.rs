use std::{
    env,
    ffi::OsString,
    io::Write,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use {
    nix::{
        errno::Errno,
        poll::{poll, PollFd, PollFlags, PollTimeout},
    },
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection,
        JustifyContent, LengthPercentage, LengthPercentageAuto, Position, Size, Style,
    },
};

use tema_shell::{
    config::{
        self, LockScreenNotificationMode, Rgba, ShellConfig, TextRenderingMode, WallpaperMode,
    },
    ctl::{default_ctl_socket_path, CtlReply, LockNotificationItem, LockNotificationsStream},
    ipc::TemaIpcClient,
    lock_auth::{LockAuthController, LockAuthOutcome},
    pam,
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, RoundedRectStyle,
        SwapchainError, TextEngine, COMPACT_ATLAS_SIZE,
    },
    ui::{
        compute_layout, PasswordInput, TextSpec, UiBackground, UiContent, UiNode, WallpaperRenderer,
    },
    wayland::{
        client::{LockSurfaceIds, ShellEvent, WaylandClient},
        proto::{wp_cursor_shape_device_v1, DRM_FORMAT_ARGB8888},
        shm::ShmBuffer,
    },
};

const DEFAULT_PAM_SERVICE: &str = "login";

struct StderrLogger {
    max_level: log::LevelFilter,
}

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= self.max_level
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let _ = writeln!(std::io::stderr(), "[{}] {}", record.level(), record.args());
        }
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

fn init_logger() {
    let max_level = match env::var("RUST_LOG").as_deref() {
        Ok("trace") => log::LevelFilter::Trace,
        Ok("debug") => log::LevelFilter::Debug,
        Ok("warn") => log::LevelFilter::Warn,
        Ok("error") => log::LevelFilter::Error,
        Ok("off") => log::LevelFilter::Off,
        _ => log::LevelFilter::Info,
    };
    let logger = Box::new(StderrLogger { max_level });
    let _ = log::set_boxed_logger(logger);
    log::set_max_level(max_level);
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliOptions {
    daemonize: bool,
    config_path: PathBuf,
    pam_service: String,
    show_help: bool,
}

fn parse_cli_args_from<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut daemonize = false;
    let mut config_path = None;
    let mut pam_service = None;
    let mut show_help = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--daemonize" || arg == "-f" {
            daemonize = true;
        } else if arg == "--config" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else if arg == "--pam-service" {
            let svc = iter
                .next()
                .ok_or_else(|| "missing service name after --pam-service".to_string())?;
            let svc_str = svc.to_string_lossy().into_owned();
            if svc_str.is_empty() {
                return Err("PAM service name after --pam-service must not be empty".to_string());
            }
            pam_service = Some(svc_str);
        } else if arg == "--help" || arg == "-h" {
            show_help = true;
        } else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        }
    }

    Ok(CliOptions {
        daemonize,
        config_path: config_path.unwrap_or_else(config::default_config_path),
        pam_service: pam_service.unwrap_or_else(|| DEFAULT_PAM_SERVICE.to_string()),
        show_help,
    })
}

fn print_usage() {
    println!(
        "Usage: tema-lock [--daemonize|-f] [--config <path>] [--pam-service <name>]\n\
         \n\
         Options:\n\
           -f, --daemonize           Fork into background and exit parent once session is locked\n\
               --config <path>       Path to tema-shell KDL config file\n\
               --pam-service <name>  PAM service name (default: {DEFAULT_PAM_SERVICE})\n\
           -h, --help                Show this help message"
    );
}

/// Fork into a detached session when `--daemonize`/`-f` is requested.
///
/// The parent closes the pipe write end immediately and blocks on `read()` until the
/// child writes `b'L'` upon `ext_session_lock_v1.locked` (or exits on EOF/error).
fn daemonize_if_requested(daemonize: bool) -> Result<Option<OwnedFd>, String> {
    if !daemonize {
        return Ok(None);
    }

    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe2 readiness: {}", std::io::Error::last_os_error()));
    }
    let read_fd = fds[0];
    let write_fd = fds[1];

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return Err(format!("fork: {err}"));
    }

    if pid > 0 {
        // Parent: immediately close write end so child failure produces EOF instead of deadlock.
        unsafe {
            libc::close(write_fd);
        }
        let mut byte = 0u8;
        let n = loop {
            let rc = unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast(), 1) };
            if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break rc;
        };
        unsafe {
            libc::close(read_fd);
        }
        let code = if n == 1 && byte == b'L' { 0 } else { 1 };
        std::process::exit(code);
    }

    // Child: close read end, wrap write end in OwnedFd so any failure closes it cleanly.
    unsafe {
        libc::close(read_fd);
    }
    let write_owned = unsafe { OwnedFd::from_raw_fd(write_fd) };
    if unsafe { libc::setsid() } < 0 {
        return Err(format!("setsid: {}", std::io::Error::last_os_error()));
    }
    Ok(Some(write_owned))
}

fn signal_readiness_pipe(fd: OwnedFd) {
    let byte = [b'L'; 1];
    loop {
        let n = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
    drop(fd);
}

fn create_wakeup_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!("pipe2 wakeup: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `pipe2` succeeded and returned two valid file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn drain_wakeup_pipe(read_fd: BorrowedFd<'_>) {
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

#[derive(Clone, Debug)]
struct LockNotificationsSnapshot {
    total_count: usize,
    items: Vec<LockNotificationItem>,
    received_at: Instant,
}

impl Default for LockNotificationsSnapshot {
    fn default() -> Self {
        Self {
            total_count: 0,
            items: Vec::new(),
            received_at: Instant::now(),
        }
    }
}

impl LockNotificationsSnapshot {
    fn effective_age_secs(&self, item: &LockNotificationItem, now: Instant) -> u64 {
        item.age_secs
            .saturating_add(now.saturating_duration_since(self.received_at).as_secs())
    }

    fn same_visible_content(&self, other: &Self, now: Instant) -> bool {
        self.total_count == other.total_count
            && self.items.len() == other.items.len()
            && self.items.iter().zip(&other.items).all(|(a, b)| {
                a.app_name == b.app_name
                    && a.summary == b.summary
                    && a.body == b.body
                    && a.urgency == b.urgency
                    && format_relative_age(self.effective_age_secs(a, now))
                        == format_relative_age(other.effective_age_secs(b, now))
            })
    }
}

impl PartialEq for LockNotificationsSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.total_count == other.total_count
            && self.items.len() == other.items.len()
            && self.items.iter().zip(&other.items).all(|(a, b)| {
                a.app_name == b.app_name
                    && a.summary == b.summary
                    && a.body == b.body
                    && a.urgency == b.urgency
                    && format_relative_age(a.age_secs) == format_relative_age(b.age_secs)
            })
    }
}

impl Eq for LockNotificationsSnapshot {}

const NOTIF_RECONNECT_INITIAL: Duration = Duration::from_secs(1);
const NOTIF_RECONNECT_MAX: Duration = Duration::from_secs(10);

fn ms_until_deadline(deadline: Instant, now: Instant) -> u64 {
    let rem = deadline.saturating_duration_since(now);
    if rem.is_zero() {
        0
    } else {
        let ms = rem.as_millis() as u64;
        if rem.subsec_nanos() % 1_000_000 != 0 {
            ms.saturating_add(1)
        } else {
            ms.max(1)
        }
    }
}

fn min_timeout(acc: &mut Option<u64>, ms: u64) {
    *acc = Some(match *acc {
        Some(cur) => cur.min(ms),
        None => ms,
    });
}

fn all_outputs_dpms_off(ipc_connected: bool, outputs: &[tema_ipc::Output]) -> bool {
    ipc_connected && !outputs.is_empty() && outputs.iter().all(|o| !o.powered)
}

fn compute_lock_poll_timeout_ms(
    animating_and_ready: bool,
    dpms_off: bool,
    millis_to_next_minute: u64,
    ipc_reconnect_ms: Option<u64>,
    notif_reconnect_ms: Option<u64>,
    has_buffered_wayland_events: bool,
) -> Option<u64> {
    if has_buffered_wayland_events {
        return Some(0);
    }
    if animating_and_ready {
        return Some(16);
    }
    let mut timeout_ms: Option<u64> = None;
    if !dpms_off {
        min_timeout(&mut timeout_ms, millis_to_next_minute);
    }
    if let Some(ms) = ipc_reconnect_ms {
        min_timeout(&mut timeout_ms, ms);
    }
    if let Some(ms) = notif_reconnect_ms {
        min_timeout(&mut timeout_ms, ms);
    }
    timeout_ms
}

struct LockNotifSubscriber {
    enabled: bool,
    socket_path: PathBuf,
    stream: Option<LockNotificationsStream>,
    next_reconnect: Option<Instant>,
    backoff: Duration,
}

impl LockNotifSubscriber {
    fn new(mode: LockScreenNotificationMode) -> Self {
        Self {
            enabled: mode != LockScreenNotificationMode::Off,
            socket_path: default_ctl_socket_path(),
            stream: None,
            next_reconnect: None,
            backoff: NOTIF_RECONNECT_INITIAL,
        }
    }

    fn as_raw_fd(&self) -> Option<RawFd> {
        self.stream.as_ref().map(LockNotificationsStream::as_raw_fd)
    }

    fn ms_until_reconnect(&self, now: Instant) -> Option<u64> {
        if !self.enabled || self.stream.is_some() {
            return None;
        }
        Some(match self.next_reconnect {
            Some(deadline) => ms_until_deadline(deadline, now),
            None => 0,
        })
    }

    fn schedule_reconnect(&mut self, now: Instant) {
        self.stream = None;
        self.next_reconnect = Some(now + self.backoff);
        self.backoff = self.backoff.saturating_mul(2).min(NOTIF_RECONNECT_MAX);
    }

    fn try_connect(&mut self, now: Instant) {
        if !self.enabled || self.stream.is_some() {
            return;
        }
        if let Some(deadline) = self.next_reconnect {
            if now < deadline {
                return;
            }
        }
        match LockNotificationsStream::connect(&self.socket_path, Duration::from_millis(150)) {
            Ok(stream) => {
                self.stream = Some(stream);
                self.backoff = NOTIF_RECONNECT_INITIAL;
                self.next_reconnect = None;
            }
            Err(err) => {
                log::debug!("lock notification stream connect failed: {err}");
                self.schedule_reconnect(now);
            }
        }
    }

    fn drain(&mut self, now: Instant) -> Option<LockNotificationsSnapshot> {
        let stream = self.stream.as_mut()?;
        match stream.drain_replies() {
            Ok(replies) => {
                let mut latest = None;
                for reply in replies {
                    if let CtlReply::LockNotifications { mode, total_count, items } = reply {
                        latest = Some(if mode == "off" {
                            LockNotificationsSnapshot {
                                total_count: 0,
                                items: Vec::new(),
                                received_at: now,
                            }
                        } else {
                            LockNotificationsSnapshot { total_count, items, received_at: now }
                        });
                    }
                }
                latest
            }
            Err(err) => {
                log::debug!("lock notification stream disconnected: {err}");
                self.schedule_reconnect(now);
                None
            }
        }
    }
}

fn format_local_time(fmt_nul: &[u8]) -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    if now == -1 {
        return String::new();
    }
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    let tm_ptr = unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) };
    if tm_ptr.is_null() {
        return String::new();
    }
    let tm = unsafe { tm.assume_init() };
    let mut buf = [0u8; 128];
    let len = unsafe {
        libc::strftime(
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            fmt_nul.as_ptr().cast::<libc::c_char>(),
            &tm,
        )
    };
    if len == 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

fn millis_until_next_minute() -> u16 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as libc::time_t;
    let sub_ms = now.subsec_millis();
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    let tm_ptr = unsafe { libc::localtime_r(&secs, tm.as_mut_ptr()) };
    if tm_ptr.is_null() {
        return 60_000;
    }
    let tm = unsafe { tm.assume_init() };
    let remaining_secs = (60 - tm.tm_sec.clamp(0, 59)) as u32;
    let ms = remaining_secs
        .saturating_mul(1000)
        .saturating_sub(sub_ms)
        .saturating_add(50);
    ms.clamp(50, u32::from(u16::MAX)) as u16
}

struct GpuState {
    _gbm: Rc<GbmAllocator>,
    // `wallpaper` holds a `GlesTexture` whose Drop runs GL cleanup on the EGL context in `renderer`.
    wallpaper: WallpaperRenderer,
    renderer: GlesRenderer,
    text: TextEngine,
}

impl GpuState {
    fn gbm(&self) -> &GbmAllocator {
        &self._gbm
    }
}

fn init_gpu(
    client: &WaylandClient,
    wallpaper_mode: &WallpaperMode,
    primary_font: &str,
    text_rendering: TextRenderingMode,
) -> Option<GpuState> {
    let Some(feedback) = client.dmabuf_feedback() else {
        log::warn!(
            "compositor did not advertise zwp_linux_dmabuf_v1 feedback; falling back to wl_shm"
        );
        return None;
    };
    let Some(dev) = feedback.render_device() else {
        log::warn!("DMA-BUF feedback did not include a render device; falling back to wl_shm");
        return None;
    };

    let gbm = match GbmAllocator::open_device(dev) {
        Ok(gbm) => Rc::new(gbm),
        Err(err) => {
            log::warn!("GPU init failed (GBM open_device): {err}; falling back to wl_shm");
            return None;
        }
    };

    let egl = match EglContext::new(Rc::clone(&gbm)) {
        Ok(egl) => egl,
        Err(err) => {
            log::warn!("GPU init failed (EGL): {err}; falling back to wl_shm");
            return None;
        }
    };

    let mut renderer = match GlesRenderer::new(egl) {
        Ok(renderer) => renderer,
        Err(err) => {
            log::warn!("GPU init failed (GLES3 renderer): {err}; falling back to wl_shm");
            return None;
        }
    };
    renderer.set_text_rendering(text_rendering);

    let max_dims = tema_shell::ui::wallpaper::max_output_physical_dims(client.outputs());
    let wallpaper = WallpaperRenderer::from_config_bounded(wallpaper_mode, max_dims, &mut renderer);
    let mut text = TextEngine::with_config(primary_font, COMPACT_ATLAS_SIZE);
    text.set_text_rendering(text_rendering);

    log::info!("initialized GLES3 GPU renderer via GBM + zwp_linux_dmabuf_v1");
    Some(GpuState { _gbm: gbm, wallpaper, renderer, text })
}

struct LockSurface {
    output_id: u32,
    ids: LockSurfaceIds,
    configured: Option<(u32, u32)>,
    pending_serial: Option<u32>,
    scale_120: u32,
    needs_redraw: bool,
    frame_pending: bool,
    shm_buffers: Vec<ShmBuffer>,
    // `targets` must be declared before `swapchain` so EGLImage targets drop before GBM BOs.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
}

fn cleanup_lock_surface(surface: &mut LockSurface, client: &mut WaylandClient) {
    surface.targets.clear();
    surface.swapchain.clear(client);
    for buf in surface.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_lock_surface(&surface.ids);
}

fn compute_surface_size(
    has_viewport: bool,
    scale_120: u32,
    logical_w: u32,
    logical_h: u32,
) -> (f32, u32, u32) {
    if has_viewport {
        let scale_120 = scale_120.max(1);
        let w = ((u64::from(logical_w) * u64::from(scale_120) + 60) / 120).max(1) as u32;
        let h = ((u64::from(logical_h) * u64::from(scale_120) + 60) / 120).max(1) as u32;
        (scale_120 as f32 / 120.0, w, h)
    } else {
        (1.0, logical_w, logical_h)
    }
}

#[allow(clippy::too_many_arguments)]
fn acquire_gpu_slot(
    client: &mut WaylandClient,
    gbm: &GbmAllocator,
    renderer: &GlesRenderer,
    surface_id: u32,
    swapchain: &mut DmabufSwapchain,
    swapchain_generation: &mut u64,
    targets: &mut Vec<Option<EglRenderTarget>>,
    phys_w: u32,
    phys_h: u32,
) -> Result<Option<usize>, String> {
    let modifiers = client
        .dmabuf_feedback()
        .map(|fb| fb.modifiers_for(DRM_FORMAT_ARGB8888))
        .unwrap_or_default();

    let slot_idx = match swapchain.acquire(gbm, client, phys_w, phys_h, &modifiers) {
        Ok(idx) => idx,
        Err(SwapchainError::Exhausted) => {
            log::debug!("swapchain exhausted for lock surface={surface_id}, skipping frame");
            return Ok(None);
        }
        Err(err) => return Err(format!("swapchain acquire: {err}")),
    };

    let current_gen = swapchain.generation();
    if current_gen != *swapchain_generation {
        targets.clear();
        *swapchain_generation = current_gen;
    }
    if targets.len() <= slot_idx {
        targets.resize_with(slot_idx + 1, || None);
    }
    if targets[slot_idx].is_none() {
        let target = renderer
            .egl()
            .import_render_target(&swapchain.slot(slot_idx).bo)
            .map_err(|e| format!("EGL import render target: {e}"))?;
        targets[slot_idx] = Some(target);
    }
    Ok(Some(slot_idx))
}

fn map_lock_surface_for_output(
    client: &mut WaylandClient,
    lock_id: u32,
    output_id: u32,
    output_name: Option<&str>,
) -> Result<LockSurface, String> {
    let ids = client
        .create_lock_surface(lock_id, output_id)
        .map_err(|e| format!("create_lock_surface: {e}"))?;

    log::info!(
        "created lock surface={} on output={} ({:?})",
        ids.surface_id,
        output_id,
        output_name
    );

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    Ok(LockSurface {
        output_id,
        ids,
        configured: None,
        pending_serial: None,
        scale_120: 120,
        needs_redraw: false,
        frame_pending: false,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
    })
}

fn format_relative_age(age_secs: u64) -> String {
    if age_secs < 60 {
        "just now".to_string()
    } else if age_secs < 3600 {
        format!("{}m ago", age_secs / 60)
    } else {
        format!("{}h ago", age_secs / 3600)
    }
}

fn sanitize_and_truncate(raw: &str, max_chars: usize) -> String {
    let single_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed: String = head.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{trimmed}…")
    } else {
        head
    }
}

#[allow(clippy::too_many_arguments)]
fn build_lock_card_tree(
    config: &ShellConfig,
    username: &str,
    password: &PasswordInput,
    prompt_placeholder: Option<&str>,
    clock_time: &str,
    clock_date: &str,
    lock_notifs: &LockNotificationsSnapshot,
    now: Instant,
    phys_w: f32,
    phys_h: f32,
    scale: f32,
) -> UiNode {
    let theme = &config.theme;
    let card_w = (380.0 * scale).min((phys_w - 32.0 * scale).max(120.0));
    let pad_x = 28.0 * scale;
    let pad_y = 32.0 * scale;
    let inner_w = (card_w - 2.0 * pad_x).max(60.0);
    let border_w = (1.0 * scale).max(1.0);
    let pill_border_w = (1.5 * scale).max(1.0);
    let shake_px = password.shake_offset_px(scale);

    let (pill_text, pill_color) = if password.is_submitting() {
        ("Authenticating...".to_string(), theme.secondary_text)
    } else if !password.is_empty() {
        (password.display_text(), theme.text)
    } else {
        (prompt_placeholder.unwrap_or("Enter password").to_string(), theme.muted)
    };

    let pill_border_color = if password.error_message().is_some() {
        theme.danger
    } else if !password.is_empty() || password.is_submitting() {
        theme.highlight
    } else {
        theme.accent
    };

    let pill_h = (44.0 * scale).max(24.0);
    let password_pill = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(inner_w),
                height: Dimension::length(pill_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(16.0 * scale),
                right: LengthPercentage::length(16.0 * scale),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: taffy::Rect {
                left: LengthPercentage::length(pill_border_w),
                right: LengthPercentage::length(pill_border_w),
                top: LengthPercentage::length(pill_border_w),
                bottom: LengthPercentage::length(pill_border_w),
            },
            margin: taffy::Rect {
                left: LengthPercentageAuto::ZERO,
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::length(6.0 * scale),
                bottom: LengthPercentageAuto::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: theme.background,
            radius: pill_h * 0.5,
            border_width: pill_border_w,
            border_color: pill_border_color,
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        }),
        hit_id: None,
        content: UiContent::Container(vec![UiNode {
            style: Style {
                max_size: Size {
                    width: LengthPercentageAuto::length((inner_w - 32.0 * scale).max(20.0)),
                    height: LengthPercentageAuto::auto(),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: pill_text,
                font_family: theme.font.clone(),
                font_size_px: 15.0 * scale,
                bold: false,
                color: pill_color,
            }),
        }]),
    };

    let mut card_children = vec![
        UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: clock_time.to_string(),
                font_family: theme.font.clone(),
                font_size_px: 52.0 * scale,
                bold: true,
                color: theme.text,
            }),
        },
        UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: clock_date.to_string(),
                font_family: theme.font.clone(),
                font_size_px: 15.0 * scale,
                bold: false,
                color: theme.secondary_text,
            }),
        },
        UiNode {
            style: Style {
                margin: taffy::Rect {
                    left: LengthPercentageAuto::ZERO,
                    right: LengthPercentageAuto::ZERO,
                    top: LengthPercentageAuto::length(10.0 * scale),
                    bottom: LengthPercentageAuto::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: username.to_string(),
                font_family: theme.font.clone(),
                font_size_px: 15.0 * scale,
                bold: true,
                color: theme.text,
            }),
        },
        password_pill,
    ];

    if let Some(err_msg) = password.error_message() {
        card_children.push(UiNode {
            style: Style {
                max_size: Size {
                    width: LengthPercentageAuto::length(inner_w),
                    height: LengthPercentageAuto::auto(),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: err_msg.to_string(),
                font_family: theme.font.clone(),
                font_size_px: 13.0 * scale,
                bold: false,
                color: theme.danger,
            }),
        });
    } else if let Some(info_msg) = password.info_message() {
        card_children.push(UiNode {
            style: Style {
                max_size: Size {
                    width: LengthPercentageAuto::length(inner_w),
                    height: LengthPercentageAuto::auto(),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: info_msg.to_string(),
                font_family: theme.font.clone(),
                font_size_px: 13.0 * scale,
                bold: false,
                color: theme.secondary_text,
            }),
        });
    }

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            position: Position::Relative,
            inset: taffy::Rect {
                left: LengthPercentageAuto::length(shake_px),
                right: LengthPercentageAuto::auto(),
                top: LengthPercentageAuto::auto(),
                bottom: LengthPercentageAuto::auto(),
            },
            size: Size { width: Dimension::length(card_w), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            border: taffy::Rect {
                left: LengthPercentage::length(border_w),
                right: LengthPercentage::length(border_w),
                top: LengthPercentage::length(border_w),
                bottom: LengthPercentage::length(border_w),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(10.0 * scale),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: theme.surface,
            radius: 18.0 * scale,
            border_width: border_w,
            border_color: theme.accent,
            shadow_radius: 24.0 * scale,
            shadow_offset_y: 8.0 * scale,
            shadow_color: Rgba::new(0, 0, 0, 128),
        }),
        hit_id: None,
        content: UiContent::Container(card_children),
    };

    let mut root_children = vec![card];

    if !lock_notifs.items.is_empty() {
        let notif_pad_x = 20.0 * scale;
        let notif_pad_y = 14.0 * scale;
        let notif_inner_w = (card_w - 2.0 * notif_pad_x - 2.0 * border_w).max(60.0);
        let mut notif_children = vec![UiNode {
            style: Style {
                max_size: Size {
                    width: LengthPercentageAuto::length(notif_inner_w),
                    height: LengthPercentageAuto::auto(),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: format!("Notifications ({})", lock_notifs.total_count),
                font_family: theme.font.clone(),
                font_size_px: 11.5 * scale,
                bold: true,
                color: theme.muted,
            }),
        }];

        let visible_items = lock_notifs.items.iter().take(3);
        let shown_count = lock_notifs.items.len().min(3);
        for item in visible_items {
            let app_label = if item.app_name.trim().is_empty() {
                "Notification".to_string()
            } else {
                sanitize_and_truncate(&item.app_name, 26)
            };
            let age_label = format_relative_age(lock_notifs.effective_age_secs(item, now));
            let top_line = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::SPACE_BETWEEN,
                    align_items: AlignItems::CENTER,
                    size: Size {
                        width: Dimension::length(notif_inner_w),
                        height: Dimension::auto(),
                    },
                    gap: Size {
                        width: LengthPercentage::length(8.0 * scale),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    UiNode {
                        style: Style {
                            flex_shrink: 1.0,
                            max_size: Size {
                                width: LengthPercentageAuto::length(
                                    (notif_inner_w - 64.0 * scale).max(40.0),
                                ),
                                height: LengthPercentageAuto::auto(),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Text(TextSpec {
                            text: app_label,
                            font_family: theme.font.clone(),
                            font_size_px: 10.5 * scale,
                            bold: false,
                            color: theme.muted,
                        }),
                    },
                    UiNode {
                        style: Style { flex_shrink: 0.0, ..Default::default() },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Text(TextSpec {
                            text: age_label,
                            font_family: theme.font.clone(),
                            font_size_px: 10.5 * scale,
                            bold: false,
                            color: theme.muted,
                        }),
                    },
                ]),
            };

            let mut row_children = vec![
                top_line,
                UiNode {
                    style: Style {
                        max_size: Size {
                            width: LengthPercentageAuto::length(notif_inner_w),
                            height: LengthPercentageAuto::auto(),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Text(TextSpec {
                        text: sanitize_and_truncate(&item.summary, 44),
                        font_family: theme.font.clone(),
                        font_size_px: 12.5 * scale,
                        bold: true,
                        color: theme.text,
                    }),
                },
            ];

            if let Some(body) = item.body.as_deref() {
                let body_text = sanitize_and_truncate(body, 72);
                if !body_text.is_empty() {
                    row_children.push(UiNode {
                        style: Style {
                            max_size: Size {
                                width: LengthPercentageAuto::length(notif_inner_w),
                                height: LengthPercentageAuto::auto(),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Text(TextSpec {
                            text: body_text,
                            font_family: theme.font.clone(),
                            font_size_px: 11.0 * scale,
                            bold: false,
                            color: theme.secondary_text,
                        }),
                    });
                }
            }

            notif_children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    size: Size {
                        width: Dimension::length(notif_inner_w),
                        height: Dimension::auto(),
                    },
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(2.0 * scale),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(row_children),
            });
        }

        if lock_notifs.total_count > shown_count {
            notif_children.push(UiNode {
                style: Style {
                    max_size: Size {
                        width: LengthPercentageAuto::length(notif_inner_w),
                        height: LengthPercentageAuto::auto(),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Text(TextSpec {
                    text: format!("+{} more", lock_notifs.total_count - shown_count),
                    font_family: theme.font.clone(),
                    font_size_px: 11.0 * scale,
                    bold: false,
                    color: theme.muted,
                }),
            });
        }

        let notif_card = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::FLEX_START,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(card_w), height: Dimension::auto() },
                padding: taffy::Rect {
                    left: LengthPercentage::length(notif_pad_x),
                    right: LengthPercentage::length(notif_pad_x),
                    top: LengthPercentage::length(notif_pad_y),
                    bottom: LengthPercentage::length(notif_pad_y),
                },
                border: taffy::Rect {
                    left: LengthPercentage::length(border_w),
                    right: LengthPercentage::length(border_w),
                    top: LengthPercentage::length(border_w),
                    bottom: LengthPercentage::length(border_w),
                },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(8.0 * scale),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: theme.surface,
                radius: 14.0 * scale,
                border_width: border_w,
                border_color: theme.accent,
                shadow_radius: 16.0 * scale,
                shadow_offset_y: 6.0 * scale,
                shadow_color: Rgba::new(0, 0, 0, 96),
            }),
            hit_id: None,
            content: UiContent::Container(notif_children),
        };
        root_children.push(notif_card);
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::length(phys_w.max(1.0)),
                height: Dimension::length(phys_h.max(1.0)),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(16.0 * scale),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(root_children),
    }
}

#[allow(clippy::too_many_arguments)]
fn present_lock_surface(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    surface: &mut LockSurface,
    config: &ShellConfig,
    username: &str,
    password: &PasswordInput,
    prompt_placeholder: Option<&str>,
    lock_notifs: &LockNotificationsSnapshot,
    now: Instant,
) -> Result<(), String> {
    let Some((logical_w, logical_h)) = surface.configured else {
        return Ok(());
    };
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let serial = surface.pending_serial.take();

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) = compute_surface_size(
            surface.ids.viewport_id.is_some(),
            surface.scale_120,
            logical_w,
            logical_h,
        );

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            surface.ids.surface_id,
            &mut surface.swapchain,
            &mut surface.swapchain_generation,
            &mut surface.targets,
            phys_w,
            phys_h,
        )?
        else {
            surface.pending_serial = serial;
            surface.needs_redraw = true;
            return Ok(());
        };

        let target = surface.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        let clock_time = format_local_time(b"%H:%M\0");
        let clock_date = format_local_time(b"%A, %B %d\0");
        let root = build_lock_card_tree(
            config,
            username,
            password,
            prompt_placeholder,
            &clock_time,
            &clock_date,
            lock_notifs,
            now,
            phys_w as f32,
            phys_h as f32,
            scale,
        );
        let layout = compute_layout(&root, phys_w as f32, phys_h as f32, &mut gpu.text);

        gpu.renderer.begin_frame(target, config.theme.background);
        gpu.wallpaper
            .draw(&mut gpu.renderer, phys_w as f32, phys_h as f32);
        layout.paint(&mut gpu.renderer, &mut gpu.text);
        gpu.renderer.end_frame();

        if password.is_animating() && !surface.frame_pending {
            client.request_frame(surface.ids.surface_id);
            surface.frame_pending = true;
        }
        let wl_buffer_id = surface.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_lock_buffer(
            &surface.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
        surface.needs_redraw = false;
    } else {
        if password.is_animating() && !surface.frame_pending {
            client.request_frame(surface.ids.surface_id);
            surface.frame_pending = true;
        }
        let buf = client
            .ack_and_present_lock_solid(
                &surface.ids,
                serial,
                logical_w,
                logical_h,
                surface.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid lock surface: {e}"))?;
        surface.shm_buffers.push(buf);
        surface.needs_redraw = false;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn redraw_configured_surfaces(
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    surfaces: &mut [LockSurface],
    config: &ShellConfig,
    username: &str,
    password: &PasswordInput,
    prompt_placeholder: Option<&str>,
    lock_notifs: &LockNotificationsSnapshot,
    now: Instant,
) -> Result<(), String> {
    for surface in surfaces.iter_mut() {
        if surface.configured.is_some() {
            present_lock_surface(
                client,
                gpu.as_deref_mut(),
                surface,
                config,
                username,
                password,
                prompt_placeholder,
                lock_notifs,
                now,
            )?;
        }
    }
    Ok(())
}

fn perform_unlock(
    client: &mut WaylandClient,
    lock_id: u32,
    surfaces: &mut Vec<LockSurface>,
) -> Result<(), String> {
    client.unlock_and_destroy_lock(lock_id);
    for mut surface in surfaces.drain(..) {
        cleanup_lock_surface(&mut surface, client);
    }
    client
        .roundtrip_sync()
        .map_err(|e| format!("Wayland unlock roundtrip: {e}"))?;
    Ok(())
}

fn run_lock(opts: CliOptions, mut readiness_fd: Option<OwnedFd>) -> Result<(), String> {
    let config = match config::load_from_path(&opts.config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::warn!(
                "failed to load config {}: {err}; starting with defaults",
                opts.config_path.display()
            );
            ShellConfig::default()
        }
    };
    let username = pam::current_username();
    let (wakeup_read, wakeup_write) = create_wakeup_pipe()?;

    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;
    let lock_id = client
        .lock_session()
        .map_err(|e| format!("ext-session-lock-v1 lock_session: {e}"))?;

    let mut gpu =
        init_gpu(&client, &config.wallpaper, &config.theme.font, config.theme.text_rendering);
    let mut surfaces: Vec<LockSurface> = Vec::new();

    let initial_outputs = client.outputs().to_vec();
    for output in initial_outputs {
        if !surfaces.iter().any(|s| s.output_id == output.wl_output_id) {
            surfaces.push(map_lock_surface_for_output(
                &mut client,
                lock_id,
                output.wl_output_id,
                output.name.as_deref(),
            )?);
        }
    }

    let mut auth = LockAuthController::new(opts.pam_service.clone(), username.clone());
    auth.start_fprint(Some(&wakeup_write));
    let mut last_clock_minute = format_local_time(b"%H:%M\0");
    let mut tema_ipc = TemaIpcClient::connect_default_topics(vec![tema_ipc::Topic::Outputs]);
    let mut notif_sub = LockNotifSubscriber::new(config.notifications.lock_screen);
    notif_sub.try_connect(Instant::now());
    let mut lock_notifs = LockNotificationsSnapshot::default();

    let loop_result: Result<(), String> = 'main_loop: loop {
        if let Err(err) = client.flush() {
            break 'main_loop Err(format!("Wayland flush: {err}"));
        }

        let wl_events = if client.has_pending_write() {
            PollFlags::POLLIN | PollFlags::POLLOUT
        } else {
            PollFlags::POLLIN
        };
        let wl_fd = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
        let wake_fd = unsafe { BorrowedFd::borrow_raw(wakeup_read.as_raw_fd()) };
        let ipc_fd = tema_ipc
            .as_raw_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let notif_fd = notif_sub
            .as_raw_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });

        let mut pollfds = Vec::with_capacity(4);
        pollfds.push(PollFd::new(wl_fd, wl_events));
        pollfds.push(PollFd::new(wake_fd, PollFlags::POLLIN));
        let ipc_poll_idx = ipc_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });
        let notif_poll_idx = notif_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });

        let now = Instant::now();
        let any_frame_pending = surfaces
            .iter()
            .any(|s| s.configured.is_some() && s.frame_pending);
        let animating_and_ready = auth.is_animating() && !any_frame_pending;
        let dpms_off = all_outputs_dpms_off(tema_ipc.is_connected(), &tema_ipc.state().outputs);
        let timeout = match compute_lock_poll_timeout_ms(
            animating_and_ready,
            dpms_off,
            u64::from(millis_until_next_minute()),
            tema_ipc.ms_until_reconnect(now),
            notif_sub.ms_until_reconnect(now),
            client.has_buffered_events(),
        ) {
            None => PollTimeout::NONE,
            Some(ms) => PollTimeout::try_from(ms).unwrap_or(PollTimeout::MAX),
        };

        match poll(&mut pollfds, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => break 'main_loop Err(format!("poll failed: {e}")),
        }

        let wakeup_ready = pollfds[1]
            .revents()
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        let ipc_revents = ipc_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .unwrap_or_else(PollFlags::empty);
        let notif_revents = notif_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .unwrap_or_else(PollFlags::empty);
        drop(pollfds);

        if wakeup_ready {
            drain_wakeup_pipe(unsafe { BorrowedFd::borrow_raw(wakeup_read.as_raw_fd()) });
        }

        let now = Instant::now();
        let _ = tema_ipc.try_connect(now);
        if ipc_revents.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR) {
            let _ = tema_ipc.drain_events(now);
        }
        let new_dpms_off = all_outputs_dpms_off(tema_ipc.is_connected(), &tema_ipc.state().outputs);

        let mut clock_or_notif_redraw = false;
        notif_sub.try_connect(now);
        if notif_revents.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR) {
            if let Some(next) = notif_sub.drain(now) {
                let visible_changed = !lock_notifs.same_visible_content(&next, now);
                lock_notifs = next;
                clock_or_notif_redraw |= visible_changed;
            }
        }

        let events = match client.dispatch_pending() {
            Ok(events) => events,
            Err(err) => break 'main_loop Err(format!("Wayland dispatch: {err}")),
        };

        let mut frame_done_received = false;
        for event in events {
            match event {
                ShellEvent::SessionLocked => {
                    log::info!("session locked");
                    if let Some(fd) = readiness_fd.take() {
                        signal_readiness_pipe(fd);
                    }
                    if auth.on_session_locked() == LockAuthOutcome::UnlockNow {
                        if let Err(err) = perform_unlock(&mut client, lock_id, &mut surfaces) {
                            break 'main_loop Err(err);
                        }
                        break 'main_loop Ok(());
                    }
                }
                ShellEvent::SessionFinished => {
                    log::error!("compositor finished session lock unexpectedly");
                    break 'main_loop Err("compositor terminated session lock".to_string());
                }
                ShellEvent::OutputReady(info) => {
                    if let Some(gpu) = gpu.as_mut() {
                        gpu.wallpaper.set_max_dims(
                            tema_shell::ui::wallpaper::max_output_physical_dims(client.outputs()),
                        );
                    }
                    if !surfaces.iter().any(|s| s.output_id == info.wl_output_id) {
                        log::info!(
                            "hotplugged output ready while locked: id={} name={:?}",
                            info.wl_output_id,
                            info.name
                        );
                        match map_lock_surface_for_output(
                            &mut client,
                            lock_id,
                            info.wl_output_id,
                            info.name.as_deref(),
                        ) {
                            Ok(surface) => surfaces.push(surface),
                            Err(err) => break 'main_loop Err(err),
                        }
                    }
                }
                ShellEvent::OutputRemoved { wl_output_id } => {
                    log::info!("output removed while locked: id={wl_output_id}");
                    let mut idx = 0;
                    while idx < surfaces.len() {
                        if surfaces[idx].output_id == wl_output_id {
                            let mut surface = surfaces.remove(idx);
                            cleanup_lock_surface(&mut surface, &mut client);
                        } else {
                            idx += 1;
                        }
                    }
                }
                ShellEvent::LockSurfaceConfigured { surface_id, serial, width, height } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.configured = Some((width.max(1), height.max(1)));
                        surface.pending_serial = Some(serial);
                        if let Err(err) = present_lock_surface(
                            &mut client,
                            gpu.as_mut(),
                            surface,
                            &config,
                            &username,
                            auth.password(),
                            auth.prompt_placeholder(),
                            &lock_notifs,
                            now,
                        ) {
                            break 'main_loop Err(err);
                        }
                    }
                }
                ShellEvent::FractionalScale { surface_id, scale_120 } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.scale_120 = scale_120;
                        if surface.configured.is_some() {
                            if let Err(err) = present_lock_surface(
                                &mut client,
                                gpu.as_mut(),
                                surface,
                                &config,
                                &username,
                                auth.password(),
                                auth.prompt_placeholder(),
                                &lock_notifs,
                                now,
                            ) {
                                break 'main_loop Err(err);
                            }
                        }
                    }
                }
                ShellEvent::BufferReleased { buffer_id } => {
                    let mut retry_idx = None;
                    if gpu.is_some() {
                        for (idx, surface) in surfaces.iter_mut().enumerate() {
                            if surface.swapchain.mark_released(buffer_id) {
                                if surface.needs_redraw || surface.pending_serial.is_some() {
                                    retry_idx = Some(idx);
                                }
                                break;
                            }
                        }
                    } else {
                        for (idx, surface) in surfaces.iter_mut().enumerate() {
                            if let Some(pos) = surface
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                surface.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                if surface.needs_redraw || surface.pending_serial.is_some() {
                                    retry_idx = Some(idx);
                                }
                                break;
                            }
                        }
                    }
                    if let Some(idx) = retry_idx {
                        let surface = &mut surfaces[idx];
                        if surface.configured.is_some() {
                            if let Err(err) = present_lock_surface(
                                &mut client,
                                gpu.as_mut(),
                                surface,
                                &config,
                                &username,
                                auth.password(),
                                auth.prompt_placeholder(),
                                &lock_notifs,
                                now,
                            ) {
                                break 'main_loop Err(err);
                            }
                        }
                    }
                }
                ShellEvent::Key { keysym, utf8, pressed, .. } => {
                    match auth.handle_key(keysym, &utf8, pressed, Some(&wakeup_write)) {
                        LockAuthOutcome::Redraw => {
                            if let Err(err) = redraw_configured_surfaces(
                                &mut client,
                                gpu.as_mut(),
                                &mut surfaces,
                                &config,
                                &username,
                                auth.password(),
                                auth.prompt_placeholder(),
                                &lock_notifs,
                                now,
                            ) {
                                break 'main_loop Err(err);
                            }
                        }
                        LockAuthOutcome::UnlockNow => {
                            if let Err(err) = perform_unlock(&mut client, lock_id, &mut surfaces) {
                                break 'main_loop Err(err);
                            }
                            break 'main_loop Ok(());
                        }
                        LockAuthOutcome::None => {}
                    }
                }
                ShellEvent::PointerEnter { serial, .. } => {
                    client.set_cursor_shape(serial, wp_cursor_shape_device_v1::SHAPE_DEFAULT);
                }
                ShellEvent::FrameDone { surface_id } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.frame_pending = false;
                        frame_done_received = true;
                    }
                }
                ShellEvent::PointerLeave { .. }
                | ShellEvent::PointerMotion { .. }
                | ShellEvent::PointerButton { .. }
                | ShellEvent::PointerAxis { .. }
                | ShellEvent::LayerConfigured { .. }
                | ShellEvent::LayerClosed { .. }
                | ShellEvent::ToplevelUpdated(_)
                | ShellEvent::ToplevelClosed { .. }
                | ShellEvent::CaptureConstraints { .. }
                | ShellEvent::CaptureFrameReady { .. }
                | ShellEvent::CaptureFrameFailed { .. }
                | ShellEvent::CaptureSessionStopped { .. }
                | ShellEvent::KeyboardLeave
                | ShellEvent::KeyboardRepeatInfo { .. }
                | ShellEvent::XdgToplevelConfigured { .. }
                | ShellEvent::XdgToplevelClosed { .. } => {}
            }
        }

        match auth.poll_auth(now) {
            LockAuthOutcome::UnlockNow => {
                if let Err(err) = perform_unlock(&mut client, lock_id, &mut surfaces) {
                    break 'main_loop Err(err);
                }
                break 'main_loop Ok(());
            }
            LockAuthOutcome::Redraw => {
                if let Err(err) = redraw_configured_surfaces(
                    &mut client,
                    gpu.as_mut(),
                    &mut surfaces,
                    &config,
                    &username,
                    auth.password(),
                    auth.prompt_placeholder(),
                    &lock_notifs,
                    now,
                ) {
                    break 'main_loop Err(err);
                }
            }
            LockAuthOutcome::None => {}
        }

        let any_frame_pending = surfaces
            .iter()
            .any(|s| s.configured.is_some() && s.frame_pending);
        let anim_redraw = auth.step_animation(now, frame_done_received || !any_frame_pending);

        if dpms_off && !new_dpms_off {
            last_clock_minute = format_local_time(b"%H:%M\0");
            clock_or_notif_redraw = true;
        } else if !new_dpms_off {
            let current_clock_minute = format_local_time(b"%H:%M\0");
            if current_clock_minute != last_clock_minute {
                last_clock_minute = current_clock_minute;
                clock_or_notif_redraw = true;
            }
        }

        if clock_or_notif_redraw && !new_dpms_off {
            if let Err(err) = redraw_configured_surfaces(
                &mut client,
                gpu.as_mut(),
                &mut surfaces,
                &config,
                &username,
                auth.password(),
                auth.prompt_placeholder(),
                &lock_notifs,
                now,
            ) {
                break 'main_loop Err(err);
            }
        } else {
            if anim_redraw {
                for surface in surfaces.iter_mut() {
                    if surface.configured.is_some() && surface.frame_pending {
                        surface.needs_redraw = true;
                    }
                }
            }
            for surface in surfaces.iter_mut() {
                if surface.configured.is_some()
                    && !surface.frame_pending
                    && (anim_redraw || surface.needs_redraw)
                {
                    if let Err(err) = present_lock_surface(
                        &mut client,
                        gpu.as_mut(),
                        surface,
                        &config,
                        &username,
                        auth.password(),
                        auth.prompt_placeholder(),
                        &lock_notifs,
                        now,
                    ) {
                        break 'main_loop Err(err);
                    }
                }
            }
        }
    };

    for mut surface in surfaces.drain(..) {
        cleanup_lock_surface(&mut surface, &mut client);
    }
    let _ = client.flush();
    drop(surfaces);
    drop(gpu);
    drop(readiness_fd);
    loop_result
}

fn main() -> ExitCode {
    tema_shell::mem_hygiene::init_gui_process();
    init_logger();
    let opts = match parse_cli_args_from(env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("tema-lock: {err}");
            return ExitCode::FAILURE;
        }
    };
    if opts.show_help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let readiness_fd = match daemonize_if_requested(opts.daemonize) {
        Ok(fd) => fd,
        Err(err) => {
            log::error!("{err}");
            return ExitCode::FAILURE;
        }
    };

    match run_lock(opts, readiness_fd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log::error!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        tema_shell::ui::{DrawOp, PasswordEvent},
    };

    #[test]
    fn cli_parses_defaults_daemonize_config_and_pam_service() {
        let defaults = parse_cli_args_from(std::iter::empty()).unwrap();
        assert!(!defaults.daemonize);
        assert_eq!(defaults.config_path, config::default_config_path());
        assert_eq!(defaults.pam_service, "login");
        assert!(!defaults.show_help);

        let custom = parse_cli_args_from([
            OsString::from("-f"),
            OsString::from("--config"),
            OsString::from("/tmp/shell.kdl"),
            OsString::from("--pam-service"),
            OsString::from("system-auth"),
        ])
        .unwrap();
        assert!(custom.daemonize);
        assert_eq!(custom.config_path, PathBuf::from("/tmp/shell.kdl"));
        assert_eq!(custom.pam_service, "system-auth");

        let long_daemon = parse_cli_args_from([OsString::from("--daemonize")]).unwrap();
        assert!(long_daemon.daemonize);

        assert!(parse_cli_args_from([OsString::from("--config")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--pam-service")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--pam-service"), OsString::from("")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--bogus")]).is_err());
    }

    #[test]
    fn local_time_formatting_and_minute_timeout_are_valid() {
        let hm = format_local_time(b"%H:%M\0");
        assert_eq!(hm.len(), 5);
        assert_eq!(hm.as_bytes()[2], b':');

        let date = format_local_time(b"%A, %B %d\0");
        assert!(!date.is_empty());

        let ms = millis_until_next_minute();
        assert!((50..=60_100).contains(&ms));
    }

    #[test]
    fn lock_card_layout_centers_applies_shake_and_switches_pill_states() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut pw = PasswordInput::new();

        // Placeholder state.
        let now = Instant::now();
        let empty_notifs = LockNotificationsSnapshot::default();
        let tree_idle = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let out_idle = compute_layout(&tree_idle, 1920.0, 1080.0, &mut text);
        let card_idle_x = match &out_idle.draw_ops[0] {
            DrawOp::RoundedRect { rect, style } => {
                assert_eq!(style.fill, config.theme.surface);
                assert_eq!(style.border_color, config.theme.accent);
                rect.x
            }
            other => panic!("expected card RoundedRect first, got {other:?}"),
        };
        assert!((card_idle_x - (1920.0 - 380.0) * 0.5).abs() <= 1.0);

        // Typing shows dots and submitting shows "Authenticating...".
        assert_eq!(pw.handle_key(0x0061, "a", true), PasswordEvent::Changed);
        assert_eq!(pw.handle_key(0x0062, "b", true), PasswordEvent::Changed);
        let tree_dots = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let out_dots = compute_layout(&tree_dots, 1920.0, 1080.0, &mut text);
        assert!(out_dots
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::RoundedRect { style, .. } if style.border_color == config.theme.highlight)));

        assert_eq!(pw.handle_key(0xff0d, "\r", true), PasswordEvent::Submit);
        let _ = pw.take_password();
        let tree_submitting = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let out_submitting = compute_layout(&tree_submitting, 1920.0, 1080.0, &mut text);
        assert!(out_submitting
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::RoundedRect { style, .. } if style.border_color == config.theme.highlight)));

        // Error state applies shake_offset_px horizontally and danger border/text.
        pw.trigger_error("Authentication failure");
        let shake_px = pw.shake_offset_px(1.0);
        assert_eq!(shake_px, 14.0);
        let tree_err = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let out_err = compute_layout(&tree_err, 1920.0, 1080.0, &mut text);
        let card_err_x = match &out_err.draw_ops[0] {
            DrawOp::RoundedRect { rect, .. } => rect.x,
            other => panic!("expected card RoundedRect first, got {other:?}"),
        };
        assert!(((card_err_x - card_idle_x) - shake_px).abs() <= 0.5);
        assert!(out_err
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.danger)));
    }

    fn collect_node_texts(node: &UiNode, out: &mut Vec<String>) {
        assert!(node.hit_id.is_none(), "lock screen tree must remain non-interactive");
        match &node.content {
            UiContent::Container(children) => {
                for child in children {
                    collect_node_texts(child, out);
                }
            }
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
            UiContent::SvgIcon { .. } => {}
        }
    }

    #[test]
    fn lock_tree_renders_private_full_and_overflow_notifications() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let pw = PasswordInput::new();
        let now = Instant::now();

        // 1. Empty snapshot renders only the lock card + password pill (2 RoundedRects).
        let empty = LockNotificationsSnapshot::default();
        let empty_tree = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let empty_out = compute_layout(&empty_tree, 1920.0, 1080.0, &mut text);
        assert!(empty_out.hit_rects.is_empty());
        let empty_rects = empty_out
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::RoundedRect { .. }))
            .count();
        assert_eq!(empty_rects, 2);
        let mut empty_texts = Vec::new();
        collect_node_texts(&empty_tree, &mut empty_texts);
        assert!(!empty_texts.iter().any(|t| t.starts_with("Notifications (")));

        // 2. Private snapshot (body: None) renders header, app fallback, relative ages, and no body.
        let private = LockNotificationsSnapshot {
            total_count: 2,
            items: vec![
                LockNotificationItem {
                    app_name: "Signal".to_string(),
                    summary: "New message".to_string(),
                    body: None,
                    urgency: 1,
                    age_secs: 15,
                },
                LockNotificationItem {
                    app_name: "  ".to_string(),
                    summary: "Build finished".to_string(),
                    body: None,
                    urgency: 0,
                    age_secs: 300,
                },
            ],
            received_at: now,
        };
        let private_tree = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &private,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let private_out = compute_layout(&private_tree, 1920.0, 1080.0, &mut text);
        assert!(private_out.hit_rects.is_empty());
        let private_rects: Vec<_> = private_out
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { rect, style } => Some((rect, style)),
                _ => None,
            })
            .collect();
        assert_eq!(private_rects.len(), 3);
        // Notification card is placed below the lock card.
        assert!(private_rects[2].0.y > private_rects[0].0.y + private_rects[0].0.height);
        assert_eq!(private_rects[2].1.radius, 14.0);
        let mut private_texts = Vec::new();
        collect_node_texts(&private_tree, &mut private_texts);
        assert!(private_texts.contains(&"Notifications (2)".to_string()));
        assert!(private_texts.contains(&"Signal".to_string()));
        assert!(private_texts.contains(&"just now".to_string()));
        assert!(private_texts.contains(&"Notification".to_string()));
        assert!(private_texts.contains(&"5m ago".to_string()));
        assert!(private_texts.contains(&"New message".to_string()));
        assert!(private_texts.contains(&"Build finished".to_string()));
        assert!(!private_texts.iter().any(|t| t.contains("more")));

        // 3. Full snapshot renders body text and truncates overly long summaries/bodies cleanly.
        let long_summary = "S".repeat(60);
        let long_body = "B".repeat(90);
        let full = LockNotificationsSnapshot {
            total_count: 1,
            items: vec![LockNotificationItem {
                app_name: "Mail".to_string(),
                summary: long_summary,
                body: Some(long_body),
                urgency: 2,
                age_secs: 7200,
            }],
            received_at: now,
        };
        let full_tree = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &full,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let full_out = compute_layout(&full_tree, 1920.0, 1080.0, &mut text);
        assert!(full_out.hit_rects.is_empty());
        let mut full_texts = Vec::new();
        collect_node_texts(&full_tree, &mut full_texts);
        assert!(full_texts.contains(&"Notifications (1)".to_string()));
        assert!(full_texts.contains(&"2h ago".to_string()));
        assert!(full_texts
            .iter()
            .any(|t| t.starts_with("SSS") && t.ends_with('…') && t.chars().count() == 44));
        assert!(full_texts
            .iter()
            .any(|t| t.starts_with("BBB") && t.ends_with('…') && t.chars().count() == 72));

        // 4. Overflow snapshot renders "+2 more" footer when total_count exceeds displayed items.
        let overflow = LockNotificationsSnapshot {
            total_count: 5,
            items: vec![
                LockNotificationItem {
                    app_name: "App1".to_string(),
                    summary: "First".to_string(),
                    body: Some("Body one".to_string()),
                    urgency: 1,
                    age_secs: 10,
                },
                LockNotificationItem {
                    app_name: "App2".to_string(),
                    summary: "Second".to_string(),
                    body: None,
                    urgency: 1,
                    age_secs: 120,
                },
                LockNotificationItem {
                    app_name: "App3".to_string(),
                    summary: "Third".to_string(),
                    body: None,
                    urgency: 0,
                    age_secs: 3600,
                },
            ],
            received_at: now,
        };
        let overflow_tree = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &overflow,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let overflow_out = compute_layout(&overflow_tree, 1920.0, 1080.0, &mut text);
        assert!(overflow_out.hit_rects.is_empty());
        let mut overflow_texts = Vec::new();
        collect_node_texts(&overflow_tree, &mut overflow_texts);
        assert!(overflow_texts.contains(&"Notifications (5)".to_string()));
        assert!(overflow_texts.contains(&"+2 more".to_string()));

        // Off mode never connects or schedules reconnects.
        let off_sub = LockNotifSubscriber::new(LockScreenNotificationMode::Off);
        assert!(off_sub.as_raw_fd().is_none());
        assert!(off_sub.ms_until_reconnect(now).is_none());
    }

    #[test]
    fn lock_notifications_snapshot_eq_uses_coarse_age_buckets() {
        let now = Instant::now();
        let make_snapshot = |age_secs| LockNotificationsSnapshot {
            total_count: 1,
            items: vec![LockNotificationItem {
                app_name: "Signal".to_string(),
                summary: "New message".to_string(),
                body: Some("Hello".to_string()),
                urgency: 1,
                age_secs,
            }],
            received_at: now,
        };

        assert_eq!(make_snapshot(5), make_snapshot(45));
        assert_ne!(make_snapshot(59), make_snapshot(60));
    }

    #[test]
    fn lock_card_layout_renders_info_message_and_echo_visible_text() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut pw = PasswordInput::new();
        let now = Instant::now();
        let empty_notifs = LockNotificationsSnapshot::default();

        pw.set_echo_visible(true);
        pw.set_info_message(Some("Touch security key".to_string()));
        assert_eq!(pw.handle_key(0x0034, "4", true), PasswordEvent::Changed);
        assert_eq!(pw.handle_key(0x0032, "2", true), PasswordEvent::Changed);

        let tree_info = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let out_info = compute_layout(&tree_info, 1920.0, 1080.0, &mut text);
        assert!(out_info.hit_rects.is_empty());

        let mut texts = Vec::new();
        collect_node_texts(&tree_info, &mut texts);
        assert!(texts.contains(&"42".to_string()));
        assert!(!texts.contains(&"••".to_string()));
        assert!(texts.contains(&"Touch security key".to_string()));

        // Error message takes precedence over info_message while preserving info_message state.
        pw.trigger_error("Verification failed");
        let tree_err = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let out_err = compute_layout(&tree_err, 1920.0, 1080.0, &mut text);
        assert!(out_err
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.danger)));
        let mut err_texts = Vec::new();
        collect_node_texts(&tree_err, &mut err_texts);
        assert!(err_texts.contains(&"Verification failed".to_string()));
        assert!(!err_texts.contains(&"Touch security key".to_string()));
        assert_eq!(pw.info_message(), Some("Touch security key"));
    }

    #[test]
    fn lock_card_layout_uses_prompt_placeholder_when_empty() {
        let config = ShellConfig::default();
        let pw = PasswordInput::new();
        let now = Instant::now();
        let empty_notifs = LockNotificationsSnapshot::default();

        let default_tree = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let mut default_texts = Vec::new();
        collect_node_texts(&default_tree, &mut default_texts);
        assert!(default_texts.contains(&"Enter password".to_string()));

        let custom_tree = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            Some("Enter OTP"),
            "12:34",
            "Monday, May 04",
            &empty_notifs,
            now,
            1920.0,
            1080.0,
            1.0,
        );
        let mut custom_texts = Vec::new();
        collect_node_texts(&custom_tree, &mut custom_texts);
        assert!(custom_texts.contains(&"Enter OTP".to_string()));
        assert!(!custom_texts.contains(&"Enter password".to_string()));
    }

    #[test]
    fn lock_notifications_effective_age_advances_with_elapsed_time_from_received_at() {
        let t0 = Instant::now();
        let prev = LockNotificationsSnapshot {
            total_count: 1,
            items: vec![LockNotificationItem {
                app_name: "Signal".to_string(),
                summary: "New notification".to_string(),
                body: None,
                urgency: 1,
                age_secs: 0,
            }],
            received_at: t0,
        };

        assert_eq!(prev.effective_age_secs(&prev.items[0], t0), 0);
        assert_eq!(format_relative_age(prev.effective_age_secs(&prev.items[0], t0)), "just now");

        let t5m = t0 + Duration::from_secs(300);
        assert_eq!(prev.effective_age_secs(&prev.items[0], t5m), 300);
        assert_eq!(format_relative_age(prev.effective_age_secs(&prev.items[0], t5m)), "5m ago");

        // Fresh Private-mode notification with identical summary/app_name and age_secs: 0 arriving
        // 5 minutes later must differ visually from the prior "5m ago" display.
        let fresh = LockNotificationsSnapshot {
            total_count: 1,
            items: vec![LockNotificationItem {
                app_name: "Signal".to_string(),
                summary: "New notification".to_string(),
                body: None,
                urgency: 1,
                age_secs: 0,
            }],
            received_at: t5m,
        };
        assert!(!prev.same_visible_content(&fresh, t5m));
        assert!(prev.same_visible_content(&fresh, t0));

        // Rendered card reflects elapsed time from `received_at`.
        let config = ShellConfig::default();
        let pw = PasswordInput::new();
        let tree = build_lock_card_tree(
            &config,
            "alice",
            &pw,
            None,
            "12:34",
            "Monday, May 04",
            &prev,
            t5m,
            1920.0,
            1080.0,
            1.0,
        );
        let mut texts = Vec::new();
        collect_node_texts(&tree, &mut texts);
        assert!(texts.contains(&"5m ago".to_string()));
        assert!(!texts.contains(&"just now".to_string()));
    }

    #[test]
    fn lock_poll_timeout_blocks_indefinitely_when_dpms_off_and_connected_and_wakes_on_minute_when_on(
    ) {
        assert_eq!(compute_lock_poll_timeout_ms(false, true, 42_000, None, None, false), None);
        assert_eq!(
            compute_lock_poll_timeout_ms(false, false, 42_000, None, None, false),
            Some(42_000)
        );
        assert_eq!(
            compute_lock_poll_timeout_ms(false, true, 42_000, Some(250), None, false),
            Some(250)
        );
        assert_eq!(
            compute_lock_poll_timeout_ms(false, true, 42_000, Some(2_000), Some(1_000), false),
            Some(1_000)
        );
        assert_eq!(
            compute_lock_poll_timeout_ms(false, false, 500, Some(2_000), Some(1_000), false),
            Some(500)
        );
        assert_eq!(
            compute_lock_poll_timeout_ms(true, true, 42_000, Some(50), Some(50), false),
            Some(16)
        );
        assert_eq!(
            compute_lock_poll_timeout_ms(true, true, 42_000, Some(50), Some(50), true),
            Some(0)
        );
    }

    #[test]
    fn all_outputs_dpms_off_requires_connected_ipc_and_all_outputs_unpowered() {
        let make_output = |name: &str, powered: bool| tema_ipc::Output {
            name: name.to_string(),
            make: String::new(),
            model: String::new(),
            description: String::new(),
            enabled: true,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale: 1.0,
            active_workspace: None,
            powered,
            modes: Vec::new(),
            mirror_of: None,
            supersample: None,
        };

        assert!(!all_outputs_dpms_off(false, &[make_output("DP-1", false)]));
        assert!(!all_outputs_dpms_off(true, &[]));
        assert!(!all_outputs_dpms_off(
            true,
            &[make_output("DP-1", false), make_output("HDMI-A-1", true)]
        ));
        assert!(all_outputs_dpms_off(
            true,
            &[make_output("DP-1", false), make_output("HDMI-A-1", false)]
        ));
    }
}
