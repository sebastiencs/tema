use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    env,
    hash::{Hash, Hasher},
    io::Write,
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
};

use tema_shell::{
    audio::{AudioBackend, AudioCommand},
    bluetooth::{BluetoothCommand, BluetoothDevice},
    clock,
    config::{
        self, BarModule, BarPosition, ConfigWatcher, DeviceRuleCategory, DeviceRuleEvent,
        LockScreenNotificationMode, NotificationMonitor, NotificationPosition,
        NotificationSoundPreset, NotificationsConfig, Rgba, ShellConfig, SwitcherConfig,
        SwitcherStyle, WallpaperMode,
    },
    ctl::{self, CtlReply, CtlRequest, CtlServer, LauncherMode, LockNotificationItem},
    dbus::{DbusRuntime, DbusSnapshot, PeripheralBattery},
    device_rules::{DeviceEventContext, DeviceRuleEngine},
    hotplug_udev::{
        spawn_gio_mount_and_open, HotplugEventAction, UdevHotplugEvent, UdevHotplugMonitor,
    },
    ipc::{TemaIpcClient, TemaState},
    launcher::{
        calc, desktop, frecency, state::layout_visible_cap, DesktopEntry, DesktopWatcher,
        FrecencyStore, LauncherCommand, LauncherItem, LauncherItemKind, LauncherState,
        QueryContext, ShellActionKind,
    },
    media_art::{ArtEntry, MediaArtLoader},
    mpris::{MediaCommand, MediaState, PlaybackStatus},
    network::NetworkCommand,
    notifications::{
        synthesize_notification_chime, InternalActionRegistry, InternalNotificationSpec,
        Notification, NotificationAction, NotificationCommand, NotificationPolicy,
        NotificationState, Urgency, CLOSE_REASON_DISMISSED, CLOSE_REASON_EXPIRED,
    },
    pinentry::{self, PendingPinentryClient, PinentryReply, PinentryRequest, PinentryServer},
    polkit::{PolkitCommand, PolkitRequest, PolkitState},
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GbmBo, GlesRenderer,
        GlesTexture, RectF, SwapchainError, TextEngine,
    },
    screenshot::{self, CropRect, ScreenshotMode},
    storage::{
        format_capacity_bytes, RemovableDrive, RemovableVolume, StorageCommand,
        StorageFeedbackKind, StorageState, VolumeKind, ZeroizePassphrase,
    },
    system::{PowerAction, SystemCommand},
    telemetry::{ProcessSort, TelemetryCollector},
    tray::{MenuItem, OpenTrayMenu, TrayCommand, TrayItem},
    ui::{
        badge_placement_for_anr, fade_rgba, launcher_logical_size, layout::HitId,
        switcher_logical_size_for_cards, AnrBadgeView, AnrModalAction, AnrModalView,
        AudioPopupAction, AudioPopupSlider, AudioPopupTab, AudioPopupView, BarAction, BarView,
        BentoMonitorView, ConfigErrorBannerView, ControlCenterAction, ControlCenterDrawer,
        ControlCenterSlider, ControlCenterView, LauncherIconCache, LauncherUiAction, LauncherView,
        LuksModalAction, LuksModalView, LuksUnlockRequest, MediaPopupAction, MediaPopupView,
        MonitorAction, NotificationStackView, PasswordEvent, PasswordInput, PinentryKeyOutcome,
        PinentryModalAction, PinentryModalState, PinentryModalView, PinentrySubmitOutcome,
        PolkitModalAction, PolkitModalView, PopupBackdrop, PreviewAction, PreviewCardData,
        ScreenshotCountdownView, ScreenshotFeedbackView, ScreenshotOverlayView, SwitcherCardData,
        ToastAction, TrayMenuAction, TrayMenuView, WallpaperRenderer, WindowInspectTarget,
        WindowInspectorAction, WindowInspectorView, WindowPickTarget, WindowSwitcherAction,
        WindowSwitcherView, WorkspacePreviewView, ANR_BADGE_LOGICAL_H, ANR_BADGE_LOGICAL_W,
        ANR_LOGICAL_H, ANR_LOGICAL_W, AUDIO_POPUP_LOGICAL_W, BENTO_LOGICAL_H, BENTO_LOGICAL_W,
        CC_LOGICAL_W, COUNTDOWN_LOGICAL_H, COUNTDOWN_LOGICAL_W, COUNTDOWN_TOP_MARGIN,
        LUKS_LOGICAL_H, LUKS_LOGICAL_W, MEDIA_LOGICAL_W, PINENTRY_LOGICAL_W, POLKIT_LOGICAL_H,
        POLKIT_LOGICAL_W,
    },
    wayland::{
        client::{CaptureConstraints, KeyModifiers, LayerSurfaceIds, ShellEvent, WaylandClient},
        proto::{
            ext_image_copy_capture_frame_v1, wl_pointer, wl_shm, wp_cursor_shape_device_v1,
            zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor, DRM_FORMAT_ARGB8888,
            DRM_FORMAT_XRGB8888,
        },
        shm::{ShmBuffer, ShmCaptureBuffer},
    },
};

const PREVIEW_GRACE_DURATION: Duration = Duration::from_millis(180);
const LIVE_PREVIEW_REFRESH_INTERVAL: Duration = Duration::from_millis(50);
const MONITOR_GRACE_DURATION: Duration = Duration::from_millis(180);
const MEDIA_PROGRESS_TICK: Duration = Duration::from_secs(1);
const MEDIA_POSITION_REFRESH: Duration = Duration::from_secs(5);
const DEFAULT_PREVIEW_CARD_WIDTH: u32 = 248;
const MAX_PREVIEW_TEXTURE_CACHE: usize = 24;
const NOTIF_MARGIN_GAP: i32 = 12;
const POPUP_BAR_GAP: i32 = 8;
const BRIGHTNESS_DRAG_THROTTLE: Duration = Duration::from_millis(30);
const BTN_MIDDLE: u32 = 0x112;

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_signal(_: libc::c_int) {
    RUNNING.store(false, Ordering::SeqCst);
}

struct StderrLogger {
    max_level: log::LevelFilter,
}

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        if metadata.level() > self.max_level {
            return false;
        }
        let target = metadata.target();
        if (target.starts_with("cosmic_text") || target.starts_with("fontdb"))
            && self.max_level != log::LevelFilter::Trace
        {
            return metadata.level() <= log::LevelFilter::Warn;
        }
        if self.max_level <= log::LevelFilter::Info && !target.starts_with("tema_shell") {
            return metadata.level() <= log::LevelFilter::Warn;
        }
        true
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

fn install_signal_handlers() -> Result<(), String> {
    let action =
        SigAction::new(SigHandler::Handler(handle_signal), SaFlags::empty(), SigSet::empty());
    unsafe {
        sigaction(Signal::SIGINT, &action).map_err(|e| format!("sigaction SIGINT: {e}"))?;
        sigaction(Signal::SIGTERM, &action).map_err(|e| format!("sigaction SIGTERM: {e}"))?;
    }
    Ok(())
}

enum CliMode {
    Daemon { config_path: PathBuf },
    Ctl(CtlRequest),
}

fn parse_cli_args() -> Result<CliMode, String> {
    let mut args = env::args_os().skip(1);
    let Some(first) = args.next() else {
        return Ok(CliMode::Daemon { config_path: config::default_config_path() });
    };

    if first == "ctl" {
        let ctl_args: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
        let req = ctl::parse_ctl_cli_args(&ctl_args)?;
        return Ok(CliMode::Ctl(req));
    }

    let mut config_path = None;
    let mut pending = Some(first);
    while let Some(arg) = pending.take().or_else(|| args.next()) {
        if arg == "--config" {
            let path = args
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        }
    }

    Ok(CliMode::Daemon {
        config_path: config_path.unwrap_or_else(config::default_config_path),
    })
}

fn bar_anchor(pos: BarPosition) -> Anchor {
    match pos {
        BarPosition::Top => Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
        BarPosition::Bottom => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
    }
}

fn find_clock_format(modules: &[BarModule]) -> (Option<&str>, bool) {
    let mut first: Option<&str> = None;
    for module in modules {
        match module {
            BarModule::Clock { format } => {
                if clock::format_has_seconds(format) {
                    return (Some(format.as_str()), true);
                }
                if first.is_none() {
                    first = Some(format.as_str());
                }
            }
            BarModule::Pill { children, .. } => {
                let (found, has_secs) = find_clock_format(children);
                if has_secs {
                    return (found, true);
                }
                if first.is_none() {
                    first = found;
                }
            }
            _ => {}
        }
    }
    (first, false)
}

fn bar_clock_format(config: &ShellConfig) -> &str {
    let mut first: Option<&str> = None;
    for section in [&config.bar.left, &config.bar.center, &config.bar.right] {
        let (found, has_secs) = find_clock_format(section);
        if has_secs {
            return found.unwrap_or("%H:%M");
        }
        if first.is_none() {
            first = found;
        }
    }
    first.unwrap_or("%H:%M")
}

fn find_min_stats_interval(modules: &[BarModule]) -> Option<u32> {
    let mut min_ms: Option<u32> = None;
    for module in modules {
        let candidate = match module {
            BarModule::Stats { interval_ms, .. } => Some(*interval_ms),
            BarModule::Pill { children, .. } => find_min_stats_interval(children),
            _ => None,
        };
        if let Some(ms) = candidate {
            min_ms = Some(min_ms.map_or(ms, |cur| cur.min(ms)));
        }
    }
    min_ms
}

fn stats_interval_ms(config: &ShellConfig) -> u64 {
    let raw = [&config.bar.left, &config.bar.center, &config.bar.right]
        .into_iter()
        .filter_map(|section| find_min_stats_interval(section))
        .min()
        .unwrap_or(1000);
    u64::from(raw.clamp(250, 60_000))
}

fn find_workspaces_preview_settings(modules: &[BarModule]) -> Option<(bool, bool, u32)> {
    for module in modules {
        match module {
            BarModule::Workspaces { preview_enabled, preview_live, card_width, .. } => {
                return Some((*preview_enabled, *preview_live, *card_width));
            }
            BarModule::Pill { children, .. } => {
                if let Some(found) = find_workspaces_preview_settings(children) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn workspaces_preview_settings(config: &ShellConfig) -> (bool, bool, u32) {
    [&config.bar.left, &config.bar.center, &config.bar.right]
        .into_iter()
        .find_map(|section| find_workspaces_preview_settings(section))
        .unwrap_or((true, true, DEFAULT_PREVIEW_CARD_WIDTH))
}

fn ms_until_deadline(deadline: Instant, now: Instant) -> u64 {
    if deadline > now {
        let nanos = deadline.saturating_duration_since(now).as_nanos();
        ((nanos + 999_999) / 1_000_000) as u64
    } else {
        0
    }
}

struct GpuState {
    _gbm: Rc<GbmAllocator>,
    drm_device: libc::dev_t,
    wallpaper: WallpaperRenderer,
    renderer: GlesRenderer,
    text: TextEngine,
}

impl GpuState {
    fn gbm(&self) -> &GbmAllocator {
        &self._gbm
    }

    fn drm_device(&self) -> libc::dev_t {
        self.drm_device
    }
}

struct WallpaperGpu {
    gbm: Rc<GbmAllocator>,
    drm_device: libc::dev_t,
    wallpaper: WallpaperRenderer,
    renderer: GlesRenderer,
}

impl WallpaperGpu {
    fn into_gpu_state(self) -> GpuState {
        GpuState {
            _gbm: self.gbm,
            drm_device: self.drm_device,
            wallpaper: self.wallpaper,
            renderer: self.renderer,
            text: TextEngine::new(),
        }
    }
}

fn init_wallpaper_gpu(
    client: &WaylandClient,
    wallpaper_mode: &WallpaperMode,
) -> Option<WallpaperGpu> {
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

    let wallpaper = WallpaperRenderer::from_config(wallpaper_mode, &mut renderer);

    log::info!("initialized GLES3 GPU renderer via GBM + zwp_linux_dmabuf_v1");
    Some(WallpaperGpu { gbm, drm_device: dev, wallpaper, renderer })
}

struct BarSurface {
    output_id: u32,
    output_name: Option<String>,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: BarView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    frame_pending: bool,
}

struct WallpaperSurface {
    output_id: u32,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
}

#[derive(Default)]
struct MonitorHoverState {
    grace: Option<Instant>,
    hovered_pill: bool,
    hovered_popup: bool,
    pinned: bool,
}

impl MonitorHoverState {
    fn on_enter_pill(&mut self) {
        self.grace = None;
        self.hovered_pill = true;
    }

    fn on_leave_pill(&mut self, popup_open: bool, now: Instant) {
        self.hovered_pill = false;
        if popup_open && !self.pinned && !self.hovered_pill && !self.hovered_popup {
            self.grace.get_or_insert(now + MONITOR_GRACE_DURATION);
        }
    }

    fn on_enter_popup(&mut self) {
        self.grace = None;
        self.hovered_popup = true;
    }

    fn on_leave_popup(&mut self, popup_open: bool, now: Instant) {
        self.hovered_popup = false;
        if popup_open && !self.pinned && !self.hovered_pill && !self.hovered_popup {
            self.grace.get_or_insert(now + MONITOR_GRACE_DURATION);
        }
    }

    fn toggle_pin(&mut self) -> bool {
        self.grace = None;
        self.pinned = !self.pinned;
        self.pinned || self.hovered_pill || self.hovered_popup
    }

    fn reset_popup(&mut self) {
        self.grace = None;
        self.hovered_popup = false;
        self.pinned = false;
    }
}

struct MonitorSurface {
    output_id: Option<u32>,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: BentoMonitorView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    closing: bool,
}

struct MediaSurface {
    output_id: Option<u32>,
    output_name: Option<String>,
    bar_pos: BarPosition,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_size: (u32, u32),
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: MediaPopupView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    closing: bool,
}

#[derive(Default)]
struct MediaArtTextureCache {
    url: Option<String>,
    texture: Option<GlesTexture>,
}

struct DmabufCaptureBuffer {
    // Keep `texture` before `bo` so GL texture / EGLImage drops before the GBM backing buffer.
    texture: Option<Rc<GlesTexture>>,
    bo: GbmBo,
    buffer_id: u32,
    width: u32,
    height: u32,
}

struct CaptureJob {
    toplevel_id: String,
    source_id: u32,
    session_id: u32,
    frame_id: Option<u32>,
    shm_buf: Option<ShmCaptureBuffer>,
    dmabuf_slots: [Option<DmabufCaptureBuffer>; 2],
    active_slot: usize,
    next_capture_at: Option<Instant>,
    pending_constraints: Option<CaptureConstraints>,
}

struct TrayMenuSurface {
    output_id: u32,
    output_name: Option<String>,
    bus_name: String,
    menu_path: String,
    bar_position: BarPosition,
    bar_height: u32,
    bar_width: u32,
    slot_center_x: f32,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_size: (u32, u32),
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: TrayMenuView,
    items: Vec<MenuItem>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    closing: bool,
}

struct TrayMenuAnchor {
    output_id: u32,
    output_name: Option<String>,
    bar_position: BarPosition,
    bar_height: u32,
    bar_width: u32,
    slot_center_x: f32,
    bus_name: String,
    menu_path: String,
}

struct PreviewSurface {
    output_id: u32,
    output_name: Option<String>,
    workspace_index: u32,
    bar_position: BarPosition,
    top_margin: i32,
    bottom_margin: i32,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_size: (u32, u32),
    scale_120: u32,
    cards: Vec<PreviewCardData>,
    card_width: u32,
    textures: HashMap<String, Rc<GlesTexture>>,
    refreshed_toplevels: HashSet<String>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    shm_buffers: Vec<ShmBuffer>,
    view: WorkspacePreviewView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    pointer_inside: bool,
    frame_pending: bool,
    closing: bool,
    close_at: Option<Instant>,
    capture_jobs: Vec<CaptureJob>,
}

struct WindowSwitcherSurface {
    output_id: Option<u32>,
    output_name: Option<String>,
    style: SwitcherStyle,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_size: (u32, u32),
    scale_120: u32,
    cards: Vec<SwitcherCardData>,
    selected_index: usize,
    textures: HashMap<String, Rc<GlesTexture>>,
    capture_jobs: Vec<CaptureJob>,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    shm_buffers: Vec<ShmBuffer>,
    view: WindowSwitcherView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    dirty: bool,
    frame_pending: bool,
}

#[derive(Clone, Debug, Default)]
struct NotifHoverPause {
    paused_at: Option<Instant>,
    accumulated: HashMap<(u32, Instant), Duration>,
}

impl NotifHoverPause {
    fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    fn pause(&mut self, now: Instant) {
        if self.paused_at.is_none() {
            self.paused_at = Some(now);
        }
    }

    /// Resume from hover pause, accruing `now - max(paused_at, toast.created_at)` for each active expiring toast.
    fn resume(&mut self, active: &[Notification], now: Instant) -> bool {
        let Some(paused_at) = self.paused_at.take() else {
            return false;
        };
        for n in active {
            if n.expires_at.is_some() {
                let start = paused_at.max(n.created_at);
                let delta = now.saturating_duration_since(start);
                *self
                    .accumulated
                    .entry((n.id, n.created_at))
                    .or_insert(Duration::ZERO) += delta;
            }
        }
        true
    }

    fn clear_pause(&mut self) {
        self.paused_at = None;
    }

    fn retain_active(&mut self, active: &[Notification]) {
        self.accumulated
            .retain(|key, _| active.iter().any(|n| (n.id, n.created_at) == *key));
    }

    fn effective_expiry(&self, n: &Notification) -> Option<Instant> {
        let exp = n.expires_at?;
        let acc = self
            .accumulated
            .get(&(n.id, n.created_at))
            .copied()
            .unwrap_or(Duration::ZERO);
        Some(exp + acc)
    }

    fn next_expiry(&self, active: &[Notification], exclude: &HashSet<u32>) -> Option<Instant> {
        if self.paused_at.is_some() {
            return None;
        }
        active
            .iter()
            .filter(|n| !exclude.contains(&n.id))
            .filter_map(|n| self.effective_expiry(n))
            .min()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ToastPlacement {
    output_id: Option<u32>,
    output_name: Option<String>,
    initial_scale_120: u32,
    anchor: Anchor,
    margins: (i32, i32, i32, i32), // (top, right, bottom, left)
}

struct NotificationSurface {
    output_id: Option<u32>,
    output_name: Option<String>,
    anchor: Anchor,
    margins: (i32, i32, i32, i32),
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_size: (u32, u32),
    scale_120: u32,
    icon_textures: HashMap<(u32, Instant), GlesTexture>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    shm_buffers: Vec<ShmBuffer>,
    view: NotificationStackView,
    last_toasts: Vec<Notification>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
}

struct PolkitModalSurface {
    request: PolkitRequest,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: PolkitModalView,
    password: PasswordInput,
    last_error_seq: u64,
    frame_pending: bool,
    last_frame_at: Instant,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
}

struct LuksModalSurface {
    request: LuksUnlockRequest,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: LuksModalView,
    password: PasswordInput,
    frame_pending: bool,
    last_frame_at: Instant,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
}

enum LuksFeedbackOutcome {
    None,
    Close,
    Error(String),
}

struct PinentryModalSurface {
    request: PinentryRequest,
    client: Option<PendingPinentryClient>,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_h: u32,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: PinentryModalView,
    state: PinentryModalState,
    frame_pending: bool,
    last_frame_at: Instant,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
}

struct AnrModalSurface {
    window: tema_ipc::AnrWindow,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: AnrModalView,
    frame_pending: bool,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
}

struct ControlCenterSurface {
    output_id: Option<u32>,
    output_name: Option<String>,
    bar_position: BarPosition,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_h: u32,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: ControlCenterView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    closing: bool,
    dirty: bool,
    brightness_last_sent: Option<Instant>,
    brightness_pending_pct: Option<u8>,
}

struct AudioPopupSurface {
    output_id: Option<u32>,
    output_name: Option<String>,
    bar_pos: BarPosition,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_h: u32,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: AudioPopupView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    dirty: bool,
    closing: bool,
}

struct LauncherSurface {
    ids: LayerSurfaceIds,
    output_id: Option<u32>,
    logical_size: (u32, u32),
    scale_120: u32,
    configured: Option<(u32, u32)>,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    shm_buffers: Vec<ShmBuffer>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    state: LauncherState,
    view: LauncherView,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveRepeatKey {
    keysym: u32,
    utf8: String,
    modifiers: KeyModifiers,
    next_fire: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyRepeatState {
    rate_hz: i32,
    delay_ms: i32,
    active: Option<ActiveRepeatKey>,
}

impl Default for KeyRepeatState {
    fn default() -> Self {
        Self { rate_hz: 25, delay_ms: 400, active: None }
    }
}

fn is_modifier_keysym(keysym: u32) -> bool {
    matches!(keysym, 0xffe1..=0xffee | 0xfe03)
}

fn is_repeatable_keysym(keysym: u32) -> bool {
    !is_modifier_keysym(keysym) && !matches!(keysym, 0xff1b | 0xff09 | 0xfe20 | 0xff0d | 0xff8d)
}

impl KeyRepeatState {
    fn update_info(&mut self, rate: i32, delay: i32) {
        self.rate_hz = rate;
        self.delay_ms = delay;
        if self.rate_hz <= 0 {
            self.active = None;
        }
    }

    fn on_press(&mut self, keysym: u32, utf8: &str, modifiers: KeyModifiers, now: Instant) {
        if !is_repeatable_keysym(keysym) {
            if !is_modifier_keysym(keysym) {
                self.active = None;
            }
            return;
        }
        if self.rate_hz > 0 {
            let delay = Duration::from_millis(self.delay_ms.max(0) as u64);
            self.active = Some(ActiveRepeatKey {
                keysym,
                utf8: utf8.to_string(),
                modifiers,
                next_fire: now + delay,
            });
        }
    }

    fn on_release(&mut self, keysym: u32) {
        if !is_modifier_keysym(keysym) {
            self.active = None;
        }
    }

    fn clear(&mut self) {
        self.active = None;
    }

    fn next_deadline(&self) -> Option<Instant> {
        if self.rate_hz <= 0 {
            return None;
        }
        self.active.as_ref().map(|active| active.next_fire)
    }

    fn poll_due(&mut self, now: Instant) -> Option<(u32, String, KeyModifiers)> {
        if self.rate_hz <= 0 {
            self.active = None;
            return None;
        }
        let active = self.active.as_mut()?;
        if now < active.next_fire {
            return None;
        }
        let interval = Duration::from_millis((1000 / self.rate_hz.max(1)).max(1) as u64);
        active.next_fire = now + interval;
        Some((active.keysym, active.utf8.clone(), active.modifiers))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LauncherToggleAction {
    Open(LauncherMode),
    SwitchMode(LauncherMode),
    Close,
}

fn decide_launcher_toggle(
    open_mode: Option<LauncherMode>,
    closing: bool,
    requested: LauncherMode,
) -> LauncherToggleAction {
    match open_mode {
        Some(active_mode) if !closing => {
            if active_mode == requested {
                LauncherToggleAction::Close
            } else {
                LauncherToggleAction::SwitchMode(requested)
            }
        }
        _ => LauncherToggleAction::Open(requested),
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingZoneCrop {
    rect: (u32, u32, u32, u32),
    surf_phys_w: u32,
    surf_phys_h: u32,
}

struct PendingScreenshot {
    mode: ScreenshotMode,
    output_id: Option<u32>,
    run_at: Instant,
    delay_secs: u8,
    target_toplevel_id: Option<String>,
    crop: Option<PendingZoneCrop>,
    feedback_source_rect: Option<(RectF, f32)>,
}

struct ActiveScreenshotCapture {
    mode: ScreenshotMode,
    output_id: Option<u32>,
    source_id: u32,
    session_id: u32,
    frame_id: Option<u32>,
    shm_buf: Option<ShmCaptureBuffer>,
    crop: Option<PendingZoneCrop>,
    feedback_source_rect: Option<(RectF, f32)>,
}

struct ScreenshotOverlaySurface {
    ids: LayerSurfaceIds,
    output_id: Option<u32>,
    scale_120: u32,
    configured: Option<(u32, u32)>,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    shm_buffers: Vec<ShmBuffer>,
    view: ScreenshotOverlayView,
    pick_delay_secs: u8,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    dirty: bool,
}

struct WindowInspectorSurface {
    ids: LayerSurfaceIds,
    output_id: Option<u32>,
    scale_120: u32,
    configured: Option<(u32, u32)>,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    shm_buffers: Vec<ShmBuffer>,
    view: WindowInspectorView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
    frame_pending: bool,
    dirty: bool,
}

struct ScreenshotCountdownSurface {
    ids: LayerSurfaceIds,
    output_id: Option<u32>,
    scale_120: u32,
    configured: Option<(u32, u32)>,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: ScreenshotCountdownView,
    last_displayed_secs: u64,
    frame_pending: bool,
    dirty: bool,
}

struct AnrBadgeSurface {
    ids: LayerSurfaceIds,
    output_id: Option<u32>,
    output_name: Option<String>,
    backdrop_surface_id: Option<u32>,
    margins: (i32, i32),
    scale_120: u32,
    configured: Option<(u32, u32)>,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: AnrBadgeView,
    started_at: Instant,
    frame_pending: bool,
    dirty: bool,
}

struct ScreenshotFeedbackSurface {
    ids: LayerSurfaceIds,
    output_id: Option<u32>,
    bar_position: BarPosition,
    bar_height: u32,
    scale_120: u32,
    configured: Option<(u32, u32)>,
    saved_path: PathBuf,
    // Keep `thumbnail_texture` and `targets` before `swapchain` so GL/EGL resources drop cleanly.
    thumbnail_texture: Option<GlesTexture>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: ScreenshotFeedbackView,
    /// Input region currently committed on `ids.surface_id` (`None` = empty `&[]` click-through).
    applied_input_rect: Option<(i32, i32, i32, i32)>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    frame_pending: bool,
    dirty: bool,
}

struct ConfigErrorBannerSurface {
    ids: LayerSurfaceIds,
    output_id: Option<u32>,
    scale_120: u32,
    configured: Option<(u32, u32)>,
    logical_h: u32,
    // Keep `targets` before `swapchain` so EGL targets drop before DMABUF backing buffers.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: ConfigErrorBannerView,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    frame_pending: bool,
    dirty: bool,
}

fn should_show_config_error_banner(errors: &[String], dismissed: Option<&[String]>) -> bool {
    !errors.is_empty() && dismissed != Some(errors)
}

fn cleanup_config_error_banner(
    banner: &mut Option<ConfigErrorBannerSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut b) = banner.take() {
        b.targets.clear();
        b.swapchain.clear(client);
        client.destroy_layer_surface(&b.ids);
    }
}

#[allow(clippy::too_many_arguments)]
fn present_config_error_banner(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    banner: &mut ConfigErrorBannerSurface,
    config: &ShellConfig,
    errors: &[String],
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    let Some(gpu) = gpu else {
        banner.dirty = false;
        return Ok(());
    };
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let (scale, phys_w, phys_h) =
        compute_surface_size(&banner.ids, banner.scale_120, logical_w, logical_h);

    let Some(slot_idx) = acquire_gpu_slot(
        client,
        gpu.gbm(),
        &gpu.renderer,
        banner.ids.surface_id,
        &mut banner.swapchain,
        &mut banner.swapchain_generation,
        &mut banner.targets,
        phys_w,
        phys_h,
    )?
    else {
        banner.dirty = true;
        return Ok(());
    };

    banner.dirty = false;
    let target = banner.targets[slot_idx]
        .as_ref()
        .expect("render target initialized");

    gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
    banner.view.render(
        config,
        errors,
        phys_w as f32,
        phys_h as f32,
        scale,
        &mut gpu.renderer,
        &mut gpu.text,
    );
    gpu.renderer.end_frame();

    if !banner.frame_pending {
        client.request_frame(banner.ids.surface_id);
        banner.frame_pending = true;
    }

    let wl_buffer_id = banner.swapchain.slot(slot_idx).wl_buffer_id;
    client.present_buffer(&banner.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);

    Ok(())
}

fn open_config_error_banner(
    config_error_banner: &mut Option<ConfigErrorBannerSurface>,
    client: &mut WaylandClient,
    gpu: Option<&GpuState>,
    config: &ShellConfig,
    bars: &[BarSurface],
    tema: &TemaState,
    logical_h: u32,
) -> Result<(), String> {
    cleanup_config_error_banner(config_error_banner, client);
    if gpu.is_none() || logical_h == 0 {
        return Ok(());
    }

    let (output_id, output_name) = bars
        .first()
        .map(|b| (Some(b.output_id), b.output_name.clone()))
        .or_else(|| {
            client
                .outputs()
                .first()
                .map(|o| (Some(o.wl_output_id), o.name.clone()))
        })
        .unwrap_or((None, None));

    let ids = client
        .create_layer_surface(
            output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-config-errors",
            0,
            logical_h,
            Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            0,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface config errors: {e}"))?;

    let top_margin = if config.bar_for_output(output_name.as_deref()).position == BarPosition::Top {
        POPUP_BAR_GAP
    } else {
        0
    };
    client.set_layer_margins(ids.layer_surface_id, top_margin, 0, 0, 0);

    let initial_scale_120 =
        resolved_output_scale_120(output_id, output_name.as_deref(), bars, tema, client);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *config_error_banner = Some(ConfigErrorBannerSurface {
        ids,
        output_id,
        scale_120: initial_scale_120,
        configured: None,
        logical_h,
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view: ConfigErrorBannerView::new(),
        pointer_enter_serial: None,
        last_cursor_shape: None,
        frame_pending: false,
        dirty: false,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_config_error_banner(
    config_error_banner: &mut Option<ConfigErrorBannerSurface>,
    dismissed_config_errors: &mut Option<Vec<String>>,
    config: &ShellConfig,
    bars: &[BarSurface],
    tema: &TemaState,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
) -> Result<(), String> {
    let errors = &tema.config_errors;
    if errors.is_empty() {
        *dismissed_config_errors = None;
        cleanup_config_error_banner(config_error_banner, client);
        return Ok(());
    }
    if !should_show_config_error_banner(errors, dismissed_config_errors.as_deref()) {
        cleanup_config_error_banner(config_error_banner, client);
        return Ok(());
    }

    *dismissed_config_errors = None;
    let new_h = ConfigErrorBannerView::preferred_height(errors.len());
    if let Some(banner) = config_error_banner.as_mut() {
        if banner.logical_h != new_h {
            banner.logical_h = new_h;
            client.set_layer_size(banner.ids.layer_surface_id, 0, new_h);
            if let Some((w, _)) = banner.configured {
                banner.configured = Some((w, new_h));
            }
        }
        banner.dirty = true;
        if !banner.frame_pending {
            if let Some((w, h)) = banner.configured {
                present_config_error_banner(client, gpu, banner, config, errors, None, w, h)?;
            }
        }
    } else {
        open_config_error_banner(
            config_error_banner,
            client,
            gpu.as_deref(),
            config,
            bars,
            tema,
            new_h,
        )?;
    }

    Ok(())
}

fn screenshot_initial_delay(
    mode: ScreenshotMode,
    delay_secs: u8,
    had_open_popup: bool,
) -> Duration {
    match mode {
        ScreenshotMode::Window | ScreenshotMode::Zone => {
            if had_open_popup {
                Duration::from_millis(220)
            } else {
                Duration::ZERO
            }
        }
        ScreenshotMode::Full => {
            let base = Duration::from_secs(u64::from(delay_secs));
            if had_open_popup {
                base.max(Duration::from_millis(220))
            } else {
                base
            }
        }
    }
}

fn screenshot_post_pick_delay(delay_secs: u8) -> Duration {
    Duration::from_secs(u64::from(delay_secs)).max(Duration::from_millis(120))
}

fn pending_is_capture_ready(pending: &PendingScreenshot) -> bool {
    match pending.mode {
        ScreenshotMode::Full => true,
        ScreenshotMode::Zone => pending.crop.is_some(),
        ScreenshotMode::Window => pending.target_toplevel_id.is_some(),
    }
}

fn should_show_countdown_for_pending(pending: &PendingScreenshot, now: Instant) -> bool {
    pending_is_capture_ready(pending)
        && pending.run_at.saturating_duration_since(now) > Duration::from_millis(500)
}

fn resolve_screenshot_output_id(
    output_id: Option<u32>,
    bars: &[BarSurface],
    client: &WaylandClient,
) -> Option<u32> {
    output_id
        .filter(|id| client.outputs().iter().any(|o| o.wl_output_id == *id))
        .or_else(|| bars.first().map(|b| b.output_id))
        .or_else(|| client.outputs().first().map(|o| o.wl_output_id))
}

fn cleanup_bar(bar: &mut BarSurface, client: &mut WaylandClient) {
    bar.targets.clear();
    bar.swapchain.clear(client);
    for buf in bar.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&bar.ids);
}

fn cleanup_wallpaper(wp: &mut WallpaperSurface, client: &mut WaylandClient) {
    wp.targets.clear();
    wp.swapchain.clear(client);
    for buf in wp.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&wp.ids);
}

fn cleanup_monitor(monitor: &mut MonitorSurface, client: &mut WaylandClient) {
    monitor.targets.clear();
    monitor.swapchain.clear(client);
    for buf in monitor.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&monitor.ids);
}

fn cleanup_media(media: &mut MediaSurface, client: &mut WaylandClient) {
    media.targets.clear();
    media.swapchain.clear(client);
    for buf in media.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&media.ids);
}

fn close_media_popup(
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    client: &mut WaylandClient,
) {
    if let Some(mut media) = media_popup.take() {
        cleanup_media(&mut media, client);
    }
    media_hover.reset_popup();
}

#[allow(clippy::too_many_arguments)]
fn request_close_media_popup(
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    media_state: &MediaState,
    media_art_tex: &MediaArtTextureCache,
    now: Instant,
) -> Result<(), String> {
    media_hover.grace = None;
    media_hover.pinned = false;
    let Some(media) = media_popup.as_mut() else {
        return Ok(());
    };
    media.view.set_pinned(false);
    let Some((w, h)) = media.configured else {
        close_media_popup(media_popup, media_hover, client);
        return Ok(());
    };
    if media.closing {
        return Ok(());
    }
    media.closing = true;
    media.view.set_open(false, config.animations.style, now);
    if media.view.is_fully_closed() {
        close_media_popup(media_popup, media_hover, client);
        return Ok(());
    }
    present_media_popup(
        client,
        gpu,
        media,
        config,
        media_state,
        media_art_tex,
        now,
        None,
        w,
        h,
        media.view.has_active_animations(),
    )
}

fn cleanup_dmabuf_slots(slots: &mut [Option<DmabufCaptureBuffer>; 2], client: &mut WaylandClient) {
    for slot in slots.iter_mut() {
        if let Some(buf) = slot.take() {
            client.destroy_buffer(buf.buffer_id);
        }
    }
}

fn cleanup_capture_job(mut job: CaptureJob, client: &mut WaylandClient) {
    if let Some(frame_id) = job.frame_id {
        client.destroy_capture_frame(frame_id);
    }
    client.destroy_capture_session(job.source_id, job.session_id);
    if let Some(buf) = job.shm_buf {
        client.destroy_buffer(buf.buffer_id);
        drop(buf);
    }
    cleanup_dmabuf_slots(&mut job.dmabuf_slots, client);
}

fn cleanup_active_screenshot_capture(
    capture: &mut Option<ActiveScreenshotCapture>,
    client: &mut WaylandClient,
) {
    if let Some(cap) = capture.take() {
        if let Some(frame_id) = cap.frame_id {
            client.destroy_capture_frame(frame_id);
        }
        client.destroy_capture_session(cap.source_id, cap.session_id);
        if let Some(buf) = cap.shm_buf {
            client.destroy_buffer(buf.buffer_id);
            drop(buf);
        }
    }
}

fn cleanup_screenshot_overlay_surface(
    ov: &mut ScreenshotOverlaySurface,
    client: &mut WaylandClient,
) {
    ov.targets.clear();
    ov.swapchain.clear(client);
    for buf in ov.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&ov.ids);
}

fn cleanup_screenshot_overlay(
    overlay: &mut Option<ScreenshotOverlaySurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut ov) = overlay.take() {
        cleanup_screenshot_overlay_surface(&mut ov, client);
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

fn present_screenshot_overlay(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    overlay: &mut ScreenshotOverlaySurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&overlay.ids, overlay.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            overlay.ids.surface_id,
            &mut overlay.swapchain,
            &mut overlay.swapchain_generation,
            &mut overlay.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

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
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        overlay.dirty = false;
        let buf = client
            .ack_and_present_solid(
                &overlay.ids,
                serial,
                logical_w,
                logical_h,
                overlay.scale_120,
                Rgba::new(10, 14, 22, 115),
            )
            .map_err(|e| format!("present solid screenshot overlay: {e}"))?;
        overlay.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_screenshot_overlay(
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    client: &mut WaylandClient,
    bars: &[BarSurface],
    tema: &TemaState,
    output_id: Option<u32>,
    view: ScreenshotOverlayView,
    pick_delay_secs: u8,
) -> Result<(), String> {
    cleanup_screenshot_overlay(screenshot_overlay, client);

    let resolved_output_id = resolve_screenshot_output_id(output_id, bars, client);

    let ids = client
        .create_layer_surface(
            resolved_output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-screenshot-overlay",
            0,
            0,
            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            -1,
            zwlr_layer_surface_v1::KB_EXCLUSIVE,
        )
        .map_err(|e| format!("create_layer_surface screenshot overlay: {e}"))?;

    let initial_scale_120 = resolved_output_scale_120(resolved_output_id, None, bars, tema, client);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *screenshot_overlay = Some(ScreenshotOverlaySurface {
        ids,
        output_id: resolved_output_id,
        scale_120: initial_scale_120,
        configured: None,
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        shm_buffers: Vec::new(),
        view,
        pick_delay_secs,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        dirty: false,
    });
    Ok(())
}

fn cleanup_window_inspector_surface(ov: &mut WindowInspectorSurface, client: &mut WaylandClient) {
    ov.targets.clear();
    ov.swapchain.clear(client);
    for buf in ov.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&ov.ids);
}

fn cleanup_window_inspector(
    inspector: &mut Option<WindowInspectorSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut ov) = inspector.take() {
        cleanup_window_inspector_surface(&mut ov, client);
    }
}

#[allow(clippy::too_many_arguments)]
fn present_window_inspector(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    inspector: &mut WindowInspectorSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    now: Instant,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&inspector.ids, inspector.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            inspector.ids.surface_id,
            &mut inspector.swapchain,
            &mut inspector.swapchain_generation,
            &mut inspector.targets,
            phys_w,
            phys_h,
        )?
        else {
            inspector.dirty = true;
            return Ok(());
        };

        inspector.dirty = false;
        let target = inspector.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        inspector.view.render(
            config,
            phys_w as f32,
            phys_h as f32,
            scale,
            now,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if !inspector.frame_pending {
            client.request_frame(inspector.ids.surface_id);
            inspector.frame_pending = true;
        }

        let wl_buffer_id = inspector.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &inspector.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        inspector.dirty = false;
        let buf = client
            .ack_and_present_solid(
                &inspector.ids,
                serial,
                logical_w,
                logical_h,
                inspector.scale_120,
                Rgba::new(10, 14, 22, 115),
            )
            .map_err(|e| format!("present solid window inspector: {e}"))?;
        inspector.shm_buffers.push(buf);
    }

    Ok(())
}

fn open_window_inspector(
    window_inspector: &mut Option<WindowInspectorSurface>,
    client: &mut WaylandClient,
    bars: &[BarSurface],
    tema: &TemaState,
    output_id: Option<u32>,
) -> Result<(), String> {
    cleanup_window_inspector(window_inspector, client);

    let resolved_output_id = resolve_screenshot_output_id(output_id, bars, client);

    let ids = client
        .create_layer_surface(
            resolved_output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-window-inspector",
            0,
            0,
            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            -1,
            zwlr_layer_surface_v1::KB_EXCLUSIVE,
        )
        .map_err(|e| format!("create_layer_surface window inspector: {e}"))?;

    let output_name = resolved_output_name(resolved_output_id, bars, client);
    let initial_scale_120 =
        resolved_output_scale_120(resolved_output_id, output_name.as_deref(), bars, tema, client);
    let scale = effective_scale(&ids, initial_scale_120);
    let targets = collect_window_inspect_targets(tema, output_name.as_deref(), scale);
    let view = WindowInspectorView::new(targets);

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *window_inspector = Some(WindowInspectorSurface {
        ids,
        output_id: resolved_output_id,
        scale_120: initial_scale_120,
        configured: None,
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        shm_buffers: Vec::new(),
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        dirty: false,
    });
    Ok(())
}

fn window_inspector_cursor_shape(view: &WindowInspectorView, phys_x: f32, phys_y: f32) -> u32 {
    if view.is_picking() {
        wp_cursor_shape_device_v1::SHAPE_CROSSHAIR
    } else if view.is_hovering_interactive(phys_x, phys_y) {
        wp_cursor_shape_device_v1::SHAPE_POINTER
    } else {
        wp_cursor_shape_device_v1::SHAPE_DEFAULT
    }
}

fn cleanup_screenshot_countdown(
    countdown: &mut Option<ScreenshotCountdownSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut cd) = countdown.take() {
        cd.targets.clear();
        cd.swapchain.clear(client);
        client.destroy_layer_surface(&cd.ids);
    }
}

#[allow(clippy::too_many_arguments)]
fn present_screenshot_countdown(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    countdown: &mut ScreenshotCountdownSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    now: Instant,
) -> Result<(), String> {
    let Some(gpu) = gpu else {
        countdown.dirty = false;
        return Ok(());
    };
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let (scale, phys_w, phys_h) =
        compute_surface_size(&countdown.ids, countdown.scale_120, logical_w, logical_h);

    let Some(slot_idx) = acquire_gpu_slot(
        client,
        gpu.gbm(),
        &gpu.renderer,
        countdown.ids.surface_id,
        &mut countdown.swapchain,
        &mut countdown.swapchain_generation,
        &mut countdown.targets,
        phys_w,
        phys_h,
    )?
    else {
        countdown.dirty = true;
        return Ok(());
    };

    countdown.dirty = false;
    countdown.last_displayed_secs = countdown.view.display_secs(now);
    let target = countdown.targets[slot_idx]
        .as_ref()
        .expect("render target initialized");

    gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
    countdown.view.render(
        config,
        phys_w as f32,
        phys_h as f32,
        scale,
        now,
        &mut gpu.renderer,
        &mut gpu.text,
    );
    gpu.renderer.end_frame();

    if !countdown.frame_pending {
        client.request_frame(countdown.ids.surface_id);
        countdown.frame_pending = true;
    }

    let wl_buffer_id = countdown.swapchain.slot(slot_idx).wl_buffer_id;
    client.present_buffer(
        &countdown.ids,
        serial,
        wl_buffer_id,
        logical_w,
        logical_h,
        phys_w,
        phys_h,
    );

    Ok(())
}

fn open_screenshot_countdown(
    screenshot_countdown: &mut Option<ScreenshotCountdownSurface>,
    client: &mut WaylandClient,
    gpu: Option<&GpuState>,
    bars: &[BarSurface],
    tema: &TemaState,
    output_id: Option<u32>,
    capture_at: Instant,
) -> Result<(), String> {
    cleanup_screenshot_countdown(screenshot_countdown, client);
    if gpu.is_none() {
        return Ok(());
    }

    let resolved_output_id = resolve_screenshot_output_id(output_id, bars, client);

    let ids = client
        .create_layer_surface(
            resolved_output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-screenshot-countdown",
            COUNTDOWN_LOGICAL_W,
            COUNTDOWN_LOGICAL_H,
            Anchor::TOP,
            0,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface screenshot countdown: {e}"))?;

    client.set_layer_margins(ids.layer_surface_id, COUNTDOWN_TOP_MARGIN, 0, 0, 0);
    client.set_input_region(ids.surface_id, &[]);

    let initial_scale_120 = resolved_output_scale_120(resolved_output_id, None, bars, tema, client);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *screenshot_countdown = Some(ScreenshotCountdownSurface {
        ids,
        output_id: resolved_output_id,
        scale_120: initial_scale_120,
        configured: None,
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view: ScreenshotCountdownView::new(capture_at),
        last_displayed_secs: 0,
        frame_pending: false,
        dirty: false,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_screenshot_countdown(
    screenshot_countdown: &mut Option<ScreenshotCountdownSurface>,
    pending_screenshot: Option<&PendingScreenshot>,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    bars: &[BarSurface],
    tema: &TemaState,
    now: Instant,
) -> Result<(), String> {
    let desired_output_id =
        pending_screenshot.and_then(|p| resolve_screenshot_output_id(p.output_id, bars, client));

    if let Some(cd) = screenshot_countdown.as_mut() {
        let should_teardown = match pending_screenshot {
            None => true,
            Some(pending) => {
                cd.view.should_hide(now)
                    || !pending_is_capture_ready(pending)
                    || cd.view.capture_at() != pending.run_at
                    || cd.output_id != desired_output_id
            }
        };
        if should_teardown {
            cleanup_screenshot_countdown(screenshot_countdown, client);
            let _ = client.flush();
        } else if cd.view.display_secs(now) != cd.last_displayed_secs {
            cd.dirty = true;
            if !cd.frame_pending {
                if let Some((w, h)) = cd.configured {
                    present_screenshot_countdown(
                        client,
                        gpu.as_deref_mut(),
                        cd,
                        config,
                        None,
                        w,
                        h,
                        now,
                    )?;
                }
            }
        }
    }

    if screenshot_countdown.is_none() {
        if let (Some(gpu_ref), Some(pending)) = (gpu.as_deref(), pending_screenshot) {
            if should_show_countdown_for_pending(pending, now) {
                open_screenshot_countdown(
                    screenshot_countdown,
                    client,
                    Some(gpu_ref),
                    bars,
                    tema,
                    desired_output_id,
                    pending.run_at,
                )?;
            }
        }
    }

    Ok(())
}

fn cleanup_anr_badge(anr_badge: &mut Option<AnrBadgeSurface>, client: &mut WaylandClient) {
    if let Some(mut badge) = anr_badge.take() {
        badge.targets.clear();
        badge.swapchain.clear(client);
        client.destroy_layer_surface(&badge.ids);
    }
}

#[allow(clippy::too_many_arguments)]
fn present_anr_badge(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    badge: &mut AnrBadgeSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    now: Instant,
) -> Result<(), String> {
    let Some(gpu) = gpu else {
        badge.dirty = false;
        return Ok(());
    };
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let (scale, phys_w, phys_h) =
        compute_surface_size(&badge.ids, badge.scale_120, logical_w, logical_h);

    let Some(slot_idx) = acquire_gpu_slot(
        client,
        gpu.gbm(),
        &gpu.renderer,
        badge.ids.surface_id,
        &mut badge.swapchain,
        &mut badge.swapchain_generation,
        &mut badge.targets,
        phys_w,
        phys_h,
    )?
    else {
        badge.dirty = true;
        return Ok(());
    };

    badge.dirty = false;
    let elapsed_secs = now
        .saturating_duration_since(badge.started_at)
        .as_secs_f32();
    badge
        .view
        .layout(config, phys_w as f32, phys_h as f32, scale, elapsed_secs, &mut gpu.text);

    let target = badge.targets[slot_idx]
        .as_ref()
        .expect("render target initialized");

    gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
    badge
        .view
        .last_layout()
        .paint(&mut gpu.renderer, &mut gpu.text);
    gpu.renderer.end_frame();

    if !badge.frame_pending {
        client.request_frame(badge.ids.surface_id);
        badge.frame_pending = true;
    }

    let wl_buffer_id = badge.swapchain.slot(slot_idx).wl_buffer_id;
    client.present_buffer(&badge.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_anr_badge(
    anr_badge: &mut Option<AnrBadgeSurface>,
    client: &mut WaylandClient,
    gpu: Option<&GpuState>,
    bars: &[BarSurface],
    tema: &TemaState,
    output_name: Option<String>,
    backdrop_surface_id: Option<u32>,
    left: i32,
    top: i32,
    now: Instant,
) -> Result<(), String> {
    cleanup_anr_badge(anr_badge, client);
    if gpu.is_none() {
        return Ok(());
    }

    let resolved_output_id = output_name.as_deref().and_then(|name| {
        bars.iter()
            .find(|b| b.output_name.as_deref() == Some(name))
            .map(|b| b.output_id)
            .or_else(|| {
                client
                    .outputs()
                    .iter()
                    .find(|o| o.name.as_deref() == Some(name))
                    .map(|o| o.wl_output_id)
            })
    });

    let ids = client
        .create_layer_surface(
            resolved_output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-anr-badge",
            ANR_BADGE_LOGICAL_W,
            ANR_BADGE_LOGICAL_H,
            Anchor::TOP | Anchor::LEFT,
            -1,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface anr badge: {e}"))?;

    client.set_layer_margins(ids.layer_surface_id, top, 0, 0, left);
    client.set_input_region(ids.surface_id, &[]);

    let initial_scale_120 =
        resolved_output_scale_120(resolved_output_id, output_name.as_deref(), bars, tema, client);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *anr_badge = Some(AnrBadgeSurface {
        ids,
        output_id: resolved_output_id,
        output_name,
        backdrop_surface_id,
        margins: (left, top),
        scale_120: initial_scale_120,
        configured: None,
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view: AnrBadgeView::new(),
        started_at: now,
        frame_pending: false,
        dirty: false,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_anr_badge(
    anr_badge: &mut Option<AnrBadgeSurface>,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    bars: &[BarSurface],
    tema: &TemaState,
    backdrop_surface_id: Option<u32>,
    now: Instant,
) -> Result<(), String> {
    let placement = badge_placement_for_anr(&tema.anr_windows, &tema.windows, &tema.workspaces);

    if let Some(badge) = anr_badge.as_mut() {
        match &placement {
            None => {
                cleanup_anr_badge(anr_badge, client);
                let _ = client.flush();
                return Ok(());
            }
            Some((out_name, left, top)) => {
                let needs_restack_above_backdrop = backdrop_surface_id.is_some()
                    && badge.backdrop_surface_id != backdrop_surface_id;
                if badge.output_name != *out_name || needs_restack_above_backdrop {
                    cleanup_anr_badge(anr_badge, client);
                    let _ = client.flush();
                } else {
                    badge.backdrop_surface_id = backdrop_surface_id;
                    if badge.margins != (*left, *top) {
                        client.set_layer_margins(badge.ids.layer_surface_id, *top, 0, 0, *left);
                        badge.margins = (*left, *top);
                        if let Some((w, h)) = badge.configured {
                            present_anr_badge(
                                client,
                                gpu.as_deref_mut(),
                                badge,
                                config,
                                None,
                                w,
                                h,
                                now,
                            )?;
                        }
                    }
                    return Ok(());
                }
            }
        }
    }

    if anr_badge.is_none() {
        if let (Some(gpu_ref), Some((out_name, left, top))) = (gpu.as_deref(), placement) {
            open_anr_badge(
                anr_badge,
                client,
                Some(gpu_ref),
                bars,
                tema,
                out_name,
                backdrop_surface_id,
                left,
                top,
                now,
            )?;
        }
    }

    Ok(())
}

fn cleanup_screenshot_feedback(
    feedback: &mut Option<ScreenshotFeedbackSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut fb) = feedback.take() {
        fb.thumbnail_texture = None;
        fb.targets.clear();
        fb.swapchain.clear(client);
        client.destroy_layer_surface(&fb.ids);
    }
}

fn desired_feedback_input_rect(
    fb: &ScreenshotFeedbackSurface,
    now: Instant,
) -> Option<(i32, i32, i32, i32)> {
    if fb.view.is_card_interactive(now) {
        fb.configured.map(|(lw, lh)| {
            ScreenshotFeedbackView::card_logical_rect(lw, lh, fb.bar_position, fb.bar_height)
        })
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn present_screenshot_feedback(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    fb: &mut ScreenshotFeedbackSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    now: Instant,
) -> Result<(), String> {
    let Some(gpu) = gpu else {
        fb.dirty = false;
        return Ok(());
    };
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let (scale, phys_w, phys_h) = compute_surface_size(&fb.ids, fb.scale_120, logical_w, logical_h);

    let Some(slot_idx) = acquire_gpu_slot(
        client,
        gpu.gbm(),
        &gpu.renderer,
        fb.ids.surface_id,
        &mut fb.swapchain,
        &mut fb.swapchain_generation,
        &mut fb.targets,
        phys_w,
        phys_h,
    )?
    else {
        fb.dirty = true;
        return Ok(());
    };

    fb.dirty = false;
    let target = fb.targets[slot_idx]
        .as_ref()
        .expect("render target initialized");

    gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
    fb.view.render(
        config,
        phys_w as f32,
        phys_h as f32,
        scale,
        fb.bar_position,
        fb.bar_height,
        fb.thumbnail_texture.as_ref(),
        now,
        &mut gpu.renderer,
        &mut gpu.text,
    );
    gpu.renderer.end_frame();

    let desired = desired_feedback_input_rect(fb, now);
    if desired != fb.applied_input_rect {
        client.set_input_region(fb.ids.surface_id, desired.as_slice());
        fb.applied_input_rect = desired;
    }

    if fb.view.needs_animation_frame(now) && !fb.frame_pending {
        client.request_frame(fb.ids.surface_id);
        fb.frame_pending = true;
    }

    let wl_buffer_id = fb.swapchain.slot(slot_idx).wl_buffer_id;
    client.present_buffer(&fb.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_screenshot_feedback(
    screenshot_feedback: &mut Option<ScreenshotFeedbackSurface>,
    client: &mut WaylandClient,
    config: &ShellConfig,
    bars: &[BarSurface],
    tema: &TemaState,
    output_id: Option<u32>,
    saved_path: PathBuf,
    thumbnail_texture: Option<GlesTexture>,
    source_rect: Option<(RectF, f32)>,
    now: Instant,
) -> Result<(), String> {
    cleanup_screenshot_feedback(screenshot_feedback, client);

    let resolved_output_id = resolve_screenshot_output_id(output_id, bars, client);
    let output_name = resolved_output_name(resolved_output_id, bars, client);
    let bar_cfg = config.bar_for_output(output_name.as_deref());

    let ids = client
        .create_layer_surface(
            resolved_output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-screenshot-feedback",
            0,
            0,
            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            -1,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface screenshot feedback: {e}"))?;

    client.set_input_region(ids.surface_id, &[]);

    let initial_scale_120 =
        resolved_output_scale_120(resolved_output_id, output_name.as_deref(), bars, tema, client);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let (src_rect, src_scale) = match source_rect {
        Some((rect, scale)) => (Some(rect), scale),
        None => (None, initial_scale_120 as f32 / 120.0),
    };
    *screenshot_feedback = Some(ScreenshotFeedbackSurface {
        ids,
        output_id: resolved_output_id,
        bar_position: bar_cfg.position,
        bar_height: bar_cfg.height,
        scale_120: initial_scale_120,
        configured: None,
        saved_path,
        thumbnail_texture,
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view: ScreenshotFeedbackView::new(src_rect, src_scale, now),
        applied_input_rect: None,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        frame_pending: false,
        dirty: false,
    });
    Ok(())
}

fn resolved_output_name(
    output_id: Option<u32>,
    bars: &[BarSurface],
    client: &WaylandClient,
) -> Option<String> {
    let id = output_id?;
    client
        .outputs()
        .iter()
        .find(|o| o.wl_output_id == id)
        .and_then(|o| o.name.clone())
        .or_else(|| {
            bars.iter()
                .find(|b| b.output_id == id)
                .and_then(|b| b.output_name.clone())
        })
}

fn resolved_output_scale_120(
    output_id: Option<u32>,
    output_name: Option<&str>,
    bars: &[BarSurface],
    tema: &TemaState,
    client: &WaylandClient,
) -> u32 {
    if let Some(bar) = output_id.and_then(|id| bars.iter().find(|b| b.output_id == id)) {
        return bar.scale_120.max(1);
    }
    let resolved_name = output_name
        .map(str::to_owned)
        .or_else(|| resolved_output_name(output_id, bars, client));
    resolved_name
        .as_deref()
        .and_then(|name| tema.outputs.iter().find(|o| o.name == name))
        .map(|o| (o.scale * 120.0).round().max(1.0) as u32)
        .or_else(|| {
            output_id
                .and_then(|id| client.outputs().iter().find(|o| o.wl_output_id == id))
                .map(|o| o.scale.max(1) as u32 * 120)
        })
        .unwrap_or(120)
}

fn collect_active_workspace_windows<'a>(
    tema: &'a TemaState,
    output_name: Option<&str>,
    scale: f32,
) -> Vec<(&'a tema_ipc::Window, RectF)> {
    let active_ws_id = output_name
        .and_then(|name| tema.outputs.iter().find(|o| o.name == name))
        .and_then(|o| o.active_workspace.as_deref())
        .or_else(|| {
            tema.workspaces
                .iter()
                .find(|ws| {
                    ws.active
                        && output_name.is_none_or(|name| ws.outputs.iter().any(|on| on == name))
                })
                .map(|ws| ws.id.as_str())
        });
    let Some(active_ws_id) = active_ws_id else {
        return Vec::new();
    };
    let s = scale.max(0.5);
    tema.windows
        .iter()
        .filter(|w| {
            w.workspace.as_deref() == Some(active_ws_id)
                && (output_name.is_none()
                    || w.output.is_none()
                    || w.output.as_deref() == output_name)
        })
        .filter_map(|w| {
            let r = w.rect?;
            if r.width == 0 || r.height == 0 {
                return None;
            }
            Some((
                w,
                RectF {
                    x: r.x as f32 * s,
                    y: r.y as f32 * s,
                    width: r.width as f32 * s,
                    height: r.height as f32 * s,
                },
            ))
        })
        .collect()
}

fn collect_window_pick_targets(
    tema: &TemaState,
    output_name: Option<&str>,
    scale: f32,
) -> Vec<WindowPickTarget> {
    collect_active_workspace_windows(tema, output_name, scale)
        .into_iter()
        .map(|(w, rect)| {
            let title = if !w.title.is_empty() { w.title.clone() } else { w.app_id.clone() };
            WindowPickTarget {
                window_id: w.id,
                title,
                foreign_toplevel_id: w.foreign_toplevel_id.clone(),
                rect,
                floating: w.floating,
            }
        })
        .collect()
}

fn collect_window_inspect_targets(
    tema: &TemaState,
    output_name: Option<&str>,
    scale: f32,
) -> Vec<WindowInspectTarget> {
    collect_active_workspace_windows(tema, output_name, scale)
        .into_iter()
        .map(|(w, rect)| WindowInspectTarget { window: w.clone(), rect })
        .collect()
}

fn capture_window_output_fallback(
    output_id: Option<u32>,
    active_screenshot_capture: &mut Option<ActiveScreenshotCapture>,
    client: &mut WaylandClient,
) {
    if client.can_capture_outputs() {
        if let Some(out_id) = output_id {
            match client.create_output_capture_session(out_id, true) {
                Ok((source_id, session_id)) => {
                    *active_screenshot_capture = Some(ActiveScreenshotCapture {
                        mode: ScreenshotMode::Window,
                        output_id: Some(out_id),
                        source_id,
                        session_id,
                        frame_id: None,
                        shm_buf: None,
                        crop: None,
                        feedback_source_rect: None,
                    });
                }
                Err(err) => log::warn!("fallback output capture failed: {err}"),
            }
        } else {
            log::warn!("cannot capture window screenshot: no Wayland output available");
        }
    } else {
        log::warn!("cannot capture window screenshot: capture protocols unavailable");
    }
}

#[allow(clippy::too_many_arguments)]
fn start_screenshot_capture(
    pending: PendingScreenshot,
    active_screenshot_capture: &mut Option<ActiveScreenshotCapture>,
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    screenshot_countdown: &mut Option<ScreenshotCountdownSurface>,
    screenshot_feedback: &mut Option<ScreenshotFeedbackSurface>,
    window_inspector: &mut Option<WindowInspectorSurface>,
    client: &mut WaylandClient,
    bars: &[BarSurface],
    tema_ipc: &TemaIpcClient,
) -> Option<PendingScreenshot> {
    cleanup_active_screenshot_capture(active_screenshot_capture, client);
    cleanup_screenshot_overlay(screenshot_overlay, client);
    cleanup_screenshot_countdown(screenshot_countdown, client);
    cleanup_screenshot_feedback(screenshot_feedback, client);
    cleanup_window_inspector(window_inspector, client);

    let output_id = resolve_screenshot_output_id(pending.output_id, bars, client);

    match pending.mode {
        ScreenshotMode::Full => {
            if !client.can_capture_outputs() {
                log::warn!(
                    "cannot capture output screenshot: missing ext_output_image_capture_source_manager_v1"
                );
                return None;
            }
            let Some(out_id) = output_id else {
                log::warn!("cannot capture output screenshot: no Wayland output available");
                return None;
            };
            match client.create_output_capture_session(out_id, true) {
                Ok((source_id, session_id)) => {
                    *active_screenshot_capture = Some(ActiveScreenshotCapture {
                        mode: ScreenshotMode::Full,
                        output_id: Some(out_id),
                        source_id,
                        session_id,
                        frame_id: None,
                        shm_buf: None,
                        crop: None,
                        feedback_source_rect: pending.feedback_source_rect,
                    });
                }
                Err(err) => log::warn!("failed to create output capture session: {err}"),
            }
        }
        ScreenshotMode::Zone => {
            if !client.can_capture_outputs() {
                log::warn!(
                    "cannot capture output screenshot: missing ext_output_image_capture_source_manager_v1"
                );
                return None;
            }
            let Some(out_id) = output_id else {
                log::warn!("cannot capture output screenshot: no Wayland output available");
                return None;
            };
            if let Some(crop) = pending.crop {
                if let Some(orig_id) = pending.output_id {
                    if out_id != orig_id {
                        log::warn!(
                            "canceling zone screenshot: target output {orig_id} is no longer available"
                        );
                        return None;
                    }
                }
                match client.create_output_capture_session(out_id, true) {
                    Ok((source_id, session_id)) => {
                        *active_screenshot_capture = Some(ActiveScreenshotCapture {
                            mode: ScreenshotMode::Zone,
                            output_id: Some(out_id),
                            source_id,
                            session_id,
                            frame_id: None,
                            shm_buf: None,
                            crop: Some(crop),
                            feedback_source_rect: pending.feedback_source_rect,
                        });
                    }
                    Err(err) => log::warn!("failed to create output capture session: {err}"),
                }
            } else if let Err(err) = open_screenshot_overlay(
                screenshot_overlay,
                client,
                bars,
                tema_ipc.state(),
                Some(out_id),
                ScreenshotOverlayView::new(),
                pending.delay_secs,
            ) {
                log::warn!("failed to open zone screenshot overlay: {err}");
            }
        }
        ScreenshotMode::Window => {
            if let Some(target_id) = pending.target_toplevel_id.as_deref() {
                if let Some(handle) = client.toplevel_handle_by_identifier(target_id) {
                    if client.can_capture_toplevels() {
                        match client.create_toplevel_capture_session(handle, true) {
                            Ok((source_id, session_id)) => {
                                *active_screenshot_capture = Some(ActiveScreenshotCapture {
                                    mode: ScreenshotMode::Window,
                                    output_id,
                                    source_id,
                                    session_id,
                                    frame_id: None,
                                    shm_buf: None,
                                    crop: None,
                                    feedback_source_rect: pending.feedback_source_rect,
                                });
                                return None;
                            }
                            Err(err) => {
                                log::warn!(
                                    "toplevel capture session failed ({err}), falling back to output capture"
                                );
                            }
                        }
                    }
                } else {
                    log::warn!(
                        "selected window `{target_id}` is no longer available, falling back to output capture"
                    );
                }
                capture_window_output_fallback(output_id, active_screenshot_capture, client);
                return None;
            }

            let output_name = resolved_output_name(output_id, bars, client);
            let scale_120 = resolved_output_scale_120(
                output_id,
                output_name.as_deref(),
                bars,
                tema_ipc.state(),
                client,
            );
            let initial_scale = scale_120 as f32 / 120.0;
            let targets = collect_window_pick_targets(
                tema_ipc.state(),
                output_name.as_deref(),
                initial_scale,
            );
            if !targets.is_empty() {
                match open_screenshot_overlay(
                    screenshot_overlay,
                    client,
                    bars,
                    tema_ipc.state(),
                    output_id,
                    ScreenshotOverlayView::new_window_pick(targets),
                    pending.delay_secs,
                ) {
                    Ok(()) => {
                        if let Some(ov) = screenshot_overlay.as_mut() {
                            let actual_scale = effective_scale(&ov.ids, ov.scale_120);
                            if (actual_scale - initial_scale).abs() > 0.001 {
                                ov.view.rescale_targets(actual_scale / initial_scale);
                            }
                        }
                        return None;
                    }
                    Err(err) => {
                        log::warn!("failed to open window pick overlay ({err}), falling back");
                    }
                }
            }

            if pending.delay_secs > 0 {
                let focused_toplevel_id = tema_ipc
                    .state()
                    .focused_window
                    .as_ref()
                    .and_then(|w| w.foreign_toplevel_id.clone());
                let run_at = Instant::now() + Duration::from_secs(u64::from(pending.delay_secs));
                if let Some(toplevel_id) = focused_toplevel_id {
                    return Some(PendingScreenshot {
                        mode: ScreenshotMode::Window,
                        output_id,
                        run_at,
                        delay_secs: 0,
                        target_toplevel_id: Some(toplevel_id),
                        crop: None,
                        feedback_source_rect: None,
                    });
                } else {
                    return Some(PendingScreenshot {
                        mode: ScreenshotMode::Full,
                        output_id,
                        run_at,
                        delay_secs: 0,
                        target_toplevel_id: None,
                        crop: None,
                        feedback_source_rect: None,
                    });
                }
            }

            let toplevel_handle = tema_ipc
                .state()
                .focused_window
                .as_ref()
                .and_then(|w| w.foreign_toplevel_id.as_deref())
                .and_then(|id| client.toplevel_handle_by_identifier(id));
            if let Some(handle) = toplevel_handle {
                if client.can_capture_toplevels() {
                    match client.create_toplevel_capture_session(handle, true) {
                        Ok((source_id, session_id)) => {
                            *active_screenshot_capture = Some(ActiveScreenshotCapture {
                                mode: ScreenshotMode::Window,
                                output_id,
                                source_id,
                                session_id,
                                frame_id: None,
                                shm_buf: None,
                                crop: None,
                                feedback_source_rect: None,
                            });
                            return None;
                        }
                        Err(err) => {
                            log::warn!(
                                "toplevel capture session failed ({err}), falling back to output capture"
                            );
                        }
                    }
                }
            }
            capture_window_output_fallback(output_id, active_screenshot_capture, client);
        }
    }
    None
}

fn select_preview_dmabuf_format(
    constraints: &CaptureConstraints,
    gpu_device: libc::dev_t,
) -> Option<(u32, &[u64])> {
    if constraints.width == 0
        || constraints.height == 0
        || constraints.dmabuf_device != Some(gpu_device)
    {
        return None;
    }
    for fourcc in [DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888] {
        if let Some(mods) = constraints.dmabuf_modifiers_for(fourcc) {
            if !mods.is_empty() {
                return Some((fourcc, mods));
            }
        }
    }
    None
}

fn try_prepare_dmabuf_capture(
    gpu: &GpuState,
    client: &mut WaylandClient,
    constraints: &CaptureConstraints,
) -> Result<Option<DmabufCaptureBuffer>, String> {
    let Some((fourcc, mods)) = select_preview_dmabuf_format(constraints, gpu.drm_device()) else {
        return Ok(None);
    };
    let bo = gpu
        .gbm()
        .allocate_format(constraints.width, constraints.height, fourcc, mods)
        .map_err(|e| format!("allocate_format: {e}"))?;
    let planes = bo
        .export_planes()
        .map_err(|e| format!("export_planes: {e}"))?;
    let buffer_id = client
        .import_dmabuf_buffer(bo.width(), bo.height(), bo.fourcc(), bo.modifier(), &planes)
        .map_err(|e| format!("import_dmabuf_buffer: {e}"))?;
    Ok(Some(DmabufCaptureBuffer {
        texture: None,
        bo,
        buffer_id,
        width: constraints.width,
        height: constraints.height,
    }))
}

fn cached_dmabuf_texture(
    buf: &mut DmabufCaptureBuffer,
    renderer: &GlesRenderer,
) -> Result<Rc<GlesTexture>, tema_shell::render::RenderError> {
    if let Some(tex) = buf.texture.as_ref() {
        return Ok(Rc::clone(tex));
    }
    let tex = Rc::new(renderer.import_dmabuf_texture(&buf.bo)?);
    buf.texture = Some(Rc::clone(&tex));
    Ok(tex)
}

fn next_preview_capture_deadline(closing: bool, jobs: &[CaptureJob]) -> Option<Instant> {
    if closing {
        return None;
    }
    jobs.iter().filter_map(|job| job.next_capture_at).min()
}

fn pump_due_capture_jobs(
    jobs: &mut Vec<CaptureJob>,
    now: Instant,
    gpu: Option<&GpuState>,
    client: &mut WaylandClient,
) {
    let mut idx = 0;
    while idx < jobs.len() {
        let due = {
            let job = &jobs[idx];
            job.frame_id.is_none() && job.next_capture_at.is_some_and(|at| now >= at)
        };
        if !due {
            idx += 1;
            continue;
        }
        let remove = {
            let job = &mut jobs[idx];
            job.next_capture_at = None;
            if let Some(constraints) = job.pending_constraints.take() {
                !apply_preview_capture_constraints(job, &constraints, gpu, client)
            } else {
                if let Some(buf) = job.dmabuf_slots[job.active_slot].as_ref() {
                    job.frame_id = Some(client.start_capture_frame(
                        job.session_id,
                        buf.buffer_id,
                        buf.width,
                        buf.height,
                        false,
                    ));
                }
                false
            }
        };
        if remove {
            let job = jobs.remove(idx);
            cleanup_capture_job(job, client);
        } else {
            idx += 1;
        }
    }
}

fn apply_preview_capture_constraints(
    job: &mut CaptureJob,
    constraints: &CaptureConstraints,
    gpu: Option<&GpuState>,
    client: &mut WaylandClient,
) -> bool {
    cleanup_dmabuf_slots(&mut job.dmabuf_slots, client);
    job.active_slot = 0;
    job.next_capture_at = None;
    job.pending_constraints = None;

    if let Some(gpu_state) = gpu {
        match try_prepare_dmabuf_capture(gpu_state, client, constraints) {
            Ok(Some(slot0)) => {
                let slot1 = match try_prepare_dmabuf_capture(gpu_state, client, constraints) {
                    Ok(opt) => opt,
                    Err(err) => {
                        log::debug!(
                            "DMA-BUF ping-pong second buffer ({}x{}, session={}) failed: {err}; using single-buffer DMA-BUF",
                            constraints.width,
                            constraints.height,
                            job.session_id
                        );
                        None
                    }
                };
                let frame_id = client.start_capture_frame(
                    job.session_id,
                    slot0.buffer_id,
                    slot0.width,
                    slot0.height,
                    true,
                );
                job.frame_id = Some(frame_id);
                job.dmabuf_slots = [Some(slot0), slot1];
                job.active_slot = 0;
                return true;
            }
            Ok(None) => {}
            Err(err) => {
                log::debug!(
                    "DMA-BUF capture setup ({}x{}, session={}) failed: {err}; falling back to wl_shm",
                    constraints.width,
                    constraints.height,
                    job.session_id
                );
            }
        }
    }

    let format = if constraints.width == 0 || constraints.height == 0 {
        None
    } else if constraints.shm_formats.contains(&wl_shm::FORMAT_XRGB8888) {
        Some(wl_shm::FORMAT_XRGB8888)
    } else if constraints.shm_formats.contains(&wl_shm::FORMAT_ARGB8888) {
        Some(wl_shm::FORMAT_ARGB8888)
    } else {
        None
    };
    let Some(fmt) = format else {
        log::debug!(
            "unsupported or empty capture constraints for session={}: {:?}",
            job.session_id,
            constraints
        );
        return false;
    };
    if let Some(prev) = job.shm_buf.take() {
        client.destroy_buffer(prev.buffer_id);
    }
    match client.create_capture_shm_buffer(constraints.width, constraints.height, fmt) {
        Ok(buf) => {
            let frame_id = client.start_capture_frame(
                job.session_id,
                buf.buffer_id,
                constraints.width,
                constraints.height,
                true,
            );
            job.frame_id = Some(frame_id);
            job.shm_buf = Some(buf);
            true
        }
        Err(err) => {
            log::debug!(
                "create_capture_shm_buffer({}x{}, fmt={fmt}) failed: {err}",
                constraints.width,
                constraints.height
            );
            false
        }
    }
}

fn stash_preview_textures<T>(
    cache: &mut HashMap<String, T>,
    textures: &mut HashMap<String, T>,
    max_entries: usize,
) {
    for (id, tex) in textures.drain() {
        cache.insert(id, tex);
    }
    while cache.len() > max_entries {
        if let Some(k) = cache.keys().next().cloned() {
            cache.remove(&k);
        }
    }
}

fn cleanup_preview(
    preview: &mut PreviewSurface,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    client: &mut WaylandClient,
) {
    for job in preview.capture_jobs.drain(..) {
        cleanup_capture_job(job, client);
    }
    stash_preview_textures(preview_texture_cache, &mut preview.textures, MAX_PREVIEW_TEXTURE_CACHE);
    preview.targets.clear();
    preview.swapchain.clear(client);
    for buf in preview.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&preview.ids);
}

fn close_preview_popup(
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    client: &mut WaylandClient,
) {
    if let Some(mut preview) = preview_popup.take() {
        cleanup_preview(&mut preview, preview_texture_cache, client);
    }
}

fn request_close_preview(
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    now: Instant,
) -> Result<(), String> {
    let Some(preview) = preview_popup.as_mut() else {
        return Ok(());
    };
    preview.close_at = None;
    let Some((w, h)) = preview.configured else {
        close_preview_popup(preview_popup, preview_texture_cache, client);
        return Ok(());
    };
    if preview.closing {
        return Ok(());
    }
    preview.closing = true;
    preview.view.set_open(false, config.animations.style, now);
    if preview.view.is_fully_closed() {
        close_preview_popup(preview_popup, preview_texture_cache, client);
        return Ok(());
    }
    present_preview(client, gpu, preview, config, None, w, h, preview.view.has_active_animations())
}

fn cleanup_notifications(notif: &mut NotificationSurface, client: &mut WaylandClient) {
    notif.icon_textures.clear();
    notif.targets.clear();
    notif.swapchain.clear(client);
    for buf in notif.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&notif.ids);
}

fn close_notification_surface(
    notif_surface: &mut Option<NotificationSurface>,
    hover_pause: &mut NotifHoverPause,
    client: &mut WaylandClient,
) {
    hover_pause.clear_pause();
    if let Some(mut notif) = notif_surface.take() {
        cleanup_notifications(&mut notif, client);
    }
}

#[allow(clippy::too_many_arguments)]
fn close_backdrop_if_unused(
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
) {
    if polkit_modal.is_none()
        && pinentry_modal.is_none()
        && anr_modal.is_none()
        && luks_modal.is_none()
        && control_center.is_none()
        && tray_menu_popup.is_none()
        && launcher_popup.is_none()
        && audio_popup.is_none()
    {
        backdrop.close(client);
    }
}

fn close_monitor_popup(
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
) {
    if let Some(mut monitor) = monitor_popup.take() {
        cleanup_monitor(&mut monitor, client);
    }
    monitor_hover.reset_popup();
    collector.set_full_mode(false);
}

#[allow(clippy::too_many_arguments)]
fn request_close_monitor(
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    now: Instant,
) -> Result<(), String> {
    monitor_hover.grace = None;
    monitor_hover.pinned = false;
    let Some(monitor) = monitor_popup.as_mut() else {
        return Ok(());
    };
    monitor.view.set_pinned(false);
    let Some((w, h)) = monitor.configured else {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
        return Ok(());
    };
    if monitor.closing {
        return Ok(());
    }
    monitor.closing = true;
    monitor.view.set_open(false, config.animations.style, now);
    if monitor.view.is_fully_closed() {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
        return Ok(());
    }
    present_monitor(
        client,
        gpu,
        monitor,
        config,
        collector,
        None,
        w,
        h,
        monitor.view.has_active_animations(),
    )
}

fn cleanup_tray_menu(menu: &mut TrayMenuSurface, client: &mut WaylandClient) {
    menu.targets.clear();
    menu.swapchain.clear(client);
    for buf in menu.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&menu.ids);
}

#[allow(clippy::too_many_arguments)]
fn close_tray_menu_popup(
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    dbus: &DbusRuntime,
    pending_anchor: &mut Option<TrayMenuAnchor>,
    notify_dbus: bool,
) {
    let had_pending = pending_anchor.take().is_some();
    let had_menu = if let Some(mut menu) = tray_menu_popup.take() {
        cleanup_tray_menu(&mut menu, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
        true
    } else {
        false
    };
    if notify_dbus && (had_menu || had_pending) {
        dbus.send_tray(TrayCommand::CloseMenu);
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_tray_menu(
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    dbus: &DbusRuntime,
    pending_anchor: &mut Option<TrayMenuAnchor>,
    notify_dbus: bool,
    now: Instant,
) -> Result<(), String> {
    let had_pending = pending_anchor.take().is_some();
    let Some(menu) = tray_menu_popup.as_mut() else {
        if notify_dbus && had_pending {
            dbus.send_tray(TrayCommand::CloseMenu);
        }
        return Ok(());
    };
    let Some((w, h)) = menu.configured else {
        close_tray_menu_popup(
            tray_menu_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            launcher_popup,
            audio_popup,
            client,
            dbus,
            pending_anchor,
            notify_dbus,
        );
        return Ok(());
    };
    if menu.closing {
        if notify_dbus && had_pending {
            dbus.send_tray(TrayCommand::CloseMenu);
        }
        return Ok(());
    }
    if notify_dbus {
        dbus.send_tray(TrayCommand::CloseMenu);
    }
    menu.closing = true;
    menu.view.set_open(false, config.animations.style, now);
    if menu.view.is_fully_closed() {
        close_tray_menu_popup(
            tray_menu_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            launcher_popup,
            audio_popup,
            client,
            dbus,
            pending_anchor,
            false,
        );
        return Ok(());
    }
    present_tray_menu(client, gpu, menu, config, None, w, h, menu.view.has_active_animations())
}

fn pixmap_hash(w: u32, h: u32, rgba: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    w.hash(&mut hasher);
    h.hash(&mut hasher);
    rgba.hash(&mut hasher);
    hasher.finish()
}

fn sync_media_art_texture(
    art_url: Option<&str>,
    media_art: &MediaArtLoader,
    cache: &mut MediaArtTextureCache,
    gpu: Option<&mut GpuState>,
) -> bool {
    let Some(url) = art_url else {
        let had_tex = cache.texture.is_some();
        cache.url = None;
        cache.texture = None;
        return had_tex;
    };
    if cache.url.as_deref() == Some(url) && cache.texture.is_some() {
        return false;
    }
    let had_tex = cache.texture.is_some();
    if cache.url.as_deref() != Some(url) {
        cache.texture = None;
        cache.url = None;
    }
    match media_art.request_and_get(url) {
        ArtEntry::Ready(img) => {
            let Some(gpu) = gpu else {
                return had_tex;
            };
            match gpu
                .renderer
                .upload_rgba_texture(img.width, img.height, &img.rgba)
            {
                Ok(tex) => {
                    cache.url = Some(url.to_string());
                    cache.texture = Some(tex);
                    true
                }
                Err(err) => {
                    log::debug!("upload media art texture ({url}) failed: {err}");
                    cache.url = Some(url.to_string());
                    had_tex
                }
            }
        }
        ArtEntry::Loading | ArtEntry::Failed => had_tex,
    }
}

fn sync_tray_icon_textures(
    gpu: Option<&mut GpuState>,
    items: &[TrayItem],
    textures: &mut HashMap<String, GlesTexture>,
    hashes: &mut HashMap<String, u64>,
) {
    textures.retain(|service, _| {
        items
            .iter()
            .any(|i| i.service == *service && !i.passive && i.icon_pixmap.is_some())
    });
    hashes.retain(|service, _| {
        items
            .iter()
            .any(|i| i.service == *service && !i.passive && i.icon_pixmap.is_some())
    });
    let Some(gpu) = gpu else {
        return;
    };
    for item in items {
        if item.passive {
            continue;
        }
        let Some((w, h, rgba)) = item.icon_pixmap.as_ref() else {
            continue;
        };
        let hash = pixmap_hash(*w, *h, rgba);
        if hashes.get(&item.service).copied() == Some(hash) && textures.contains_key(&item.service)
        {
            continue;
        }
        match gpu.renderer.upload_rgba_texture(*w, *h, rgba) {
            Ok(tex) => {
                textures.insert(item.service.clone(), tex);
                hashes.insert(item.service.clone(), hash);
            }
            Err(err) => {
                log::debug!("upload tray icon texture ({}) failed: {err}", item.service);
            }
        }
    }
}

fn fit_icon_rect(bounds: RectF, tex_w: u32, tex_h: u32) -> RectF {
    if tex_w == 0 || tex_h == 0 || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return bounds;
    }
    let scale = (bounds.width / tex_w as f32).min(bounds.height / tex_h as f32);
    let w = tex_w as f32 * scale;
    let h = tex_h as f32 * scale;
    RectF {
        x: bounds.x + (bounds.width - w) * 0.5,
        y: bounds.y + (bounds.height - h) * 0.5,
        width: w,
        height: h,
    }
}

fn cleanup_polkit_modal(modal: &mut PolkitModalSurface, client: &mut WaylandClient) {
    modal.targets.clear();
    modal.swapchain.clear(client);
    for buf in modal.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&modal.ids);
}

#[allow(clippy::too_many_arguments)]
fn close_polkit_modal(
    polkit_modal: &mut Option<PolkitModalSurface>,
    backdrop: &mut PopupBackdrop,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut modal) = polkit_modal.take() {
        cleanup_polkit_modal(&mut modal, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_polkit_modal(
    polkit_modal: &mut Option<PolkitModalSurface>,
    backdrop: &mut PopupBackdrop,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    now: Instant,
) -> Result<(), String> {
    let should_destroy = if let Some(modal) = polkit_modal.as_mut() {
        if !modal.view.is_closing() {
            modal.view.start_close(config.animations.style, now);
        }
        if modal.view.close_complete() || modal.configured.is_none() {
            true
        } else {
            let _ = backdrop.set_opacity(client, modal.view.open_progress());
            if let Some((w, h)) = modal.configured {
                present_polkit_modal(client, gpu, modal, config, None, w, h, true)?;
            }
            false
        }
    } else {
        false
    };
    if should_destroy {
        close_polkit_modal(
            polkit_modal,
            backdrop,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
    Ok(())
}

fn cleanup_luks_modal(modal: &mut LuksModalSurface, client: &mut WaylandClient) {
    modal.targets.clear();
    modal.swapchain.clear(client);
    for buf in modal.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&modal.ids);
}

#[allow(clippy::too_many_arguments)]
fn close_luks_modal(
    luks_modal: &mut Option<LuksModalSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut modal) = luks_modal.take() {
        cleanup_luks_modal(&mut modal, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_luks_modal(
    luks_modal: &mut Option<LuksModalSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    now: Instant,
) -> Result<(), String> {
    let should_destroy = if let Some(modal) = luks_modal.as_mut() {
        if !modal.view.is_closing() {
            modal.view.start_close(config.animations.style, now);
        }
        if modal.view.close_complete() || modal.configured.is_none() {
            true
        } else {
            let _ = backdrop.set_opacity(client, modal.view.open_progress());
            if let Some((w, h)) = modal.configured {
                present_luks_modal(client, gpu, modal, config, None, w, h, true)?;
            }
            false
        }
    } else {
        false
    };
    if should_destroy {
        close_luks_modal(
            luks_modal,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
    Ok(())
}

fn cleanup_pinentry_modal(modal: &mut PinentryModalSurface, client: &mut WaylandClient) {
    modal.targets.clear();
    modal.swapchain.clear(client);
    for buf in modal.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&modal.ids);
}

#[allow(clippy::too_many_arguments)]
fn finish_pinentry_modal(
    pinentry_modal: &mut Option<PinentryModalSurface>,
    reply: Option<PinentryReply>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut modal) = pinentry_modal.take() {
        cleanup_pinentry_modal(&mut modal, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
        if let Some(reply) = reply {
            if let Some(pending) = modal.client.take() {
                pending.send_reply(reply);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_pinentry_modal(
    pinentry_modal: &mut Option<PinentryModalSurface>,
    reply: Option<PinentryReply>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    now: Instant,
) -> Result<(), String> {
    let should_destroy = if let Some(modal) = pinentry_modal.as_mut() {
        if let Some(reply) = reply {
            if let Some(pending) = modal.client.take() {
                pending.send_reply(reply);
            }
        }
        if !modal.view.is_closing() {
            modal.view.start_close(config.animations.style, now);
        }
        if modal.view.close_complete() || modal.configured.is_none() {
            true
        } else {
            let _ = backdrop.set_opacity(client, modal.view.open_progress());
            if let Some((w, h)) = modal.configured {
                present_pinentry_modal(client, gpu, modal, config, None, w, h, true)?;
            }
            false
        }
    } else {
        false
    };
    if should_destroy {
        finish_pinentry_modal(
            pinentry_modal,
            None,
            backdrop,
            polkit_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
    Ok(())
}

fn cleanup_anr_modal(modal: &mut AnrModalSurface, client: &mut WaylandClient) {
    modal.targets.clear();
    modal.swapchain.clear(client);
    for buf in modal.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&modal.ids);
}

#[allow(clippy::too_many_arguments)]
fn close_anr_modal(
    anr_modal: &mut Option<AnrModalSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut modal) = anr_modal.take() {
        cleanup_anr_modal(&mut modal, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_anr_modal(
    anr_modal: &mut Option<AnrModalSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    now: Instant,
) -> Result<(), String> {
    let should_destroy = if let Some(modal) = anr_modal.as_mut() {
        if !modal.view.is_closing() {
            modal.view.start_close(config.animations.style, now);
        }
        if modal.view.close_complete() || modal.configured.is_none() {
            true
        } else {
            let _ = backdrop.set_opacity(client, modal.view.open_progress());
            if let Some((w, h)) = modal.configured {
                present_anr_modal(client, gpu, modal, config, None, w, h, true)?;
            }
            false
        }
    } else {
        false
    };
    if should_destroy {
        close_anr_modal(
            anr_modal,
            backdrop,
            polkit_modal,
            pinentry_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dismiss_anr_wait(
    window_id: u64,
    anr_modal: &mut Option<AnrModalSurface>,
    dismissed_anr_window_id: &mut Option<u64>,
    tema_ipc: &TemaIpcClient,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
) -> Result<(), String> {
    if let Err(err) = tema_ipc.send_request(&tema_ipc::Request::WaitWindow { id: window_id }) {
        log::warn!("WaitWindow({window_id}) failed: {err}");
    }
    *dismissed_anr_window_id = Some(window_id);
    request_close_anr_modal(
        anr_modal,
        backdrop,
        polkit_modal,
        pinentry_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        gpu,
        config,
        Instant::now(),
    )
}

#[allow(clippy::too_many_arguments)]
fn dismiss_anr_force_quit(
    window_id: u64,
    anr_modal: &mut Option<AnrModalSurface>,
    dismissed_anr_window_id: &mut Option<u64>,
    tema_ipc: &TemaIpcClient,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
) -> Result<(), String> {
    if let Err(err) = tema_ipc.send_request(&tema_ipc::Request::KillWindow { id: window_id }) {
        log::warn!("KillWindow({window_id}) failed: {err}");
    }
    *dismissed_anr_window_id = Some(window_id);
    request_close_anr_modal(
        anr_modal,
        backdrop,
        polkit_modal,
        pinentry_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        gpu,
        config,
        Instant::now(),
    )
}

fn cleanup_control_center(cc: &mut ControlCenterSurface, client: &mut WaylandClient) {
    cc.targets.clear();
    cc.swapchain.clear(client);
    for buf in cc.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&cc.ids);
}

fn should_send_throttled_brightness(last_sent: Option<Instant>, now: Instant) -> bool {
    last_sent.is_none_or(|t| now.saturating_duration_since(t) >= BRIGHTNESS_DRAG_THROTTLE)
}

fn next_brightness_flush_deadline(
    last_sent: Option<Instant>,
    pending_pct: Option<u8>,
) -> Option<Instant> {
    pending_pct?;
    Some(last_sent.map_or_else(Instant::now, |t| t + BRIGHTNESS_DRAG_THROTTLE))
}

fn step_clamped_pct(current: u8, delta: i8) -> u8 {
    (i16::from(current) + i16::from(delta)).clamp(0, 100) as u8
}

fn finish_control_center_slider_drag(
    cc: &mut ControlCenterSurface,
    dbus: &DbusRuntime,
    now: Instant,
) -> bool {
    let was_dragging = cc.view.end_slider_drag(now).is_some();
    if let Some(pct) = cc.brightness_pending_pct.take() {
        dbus.send_system(SystemCommand::SetBrightnessPct(pct));
    }
    cc.brightness_last_sent = None;
    was_dragging
}

#[allow(clippy::too_many_arguments)]
fn close_control_center(
    control_center: &mut Option<ControlCenterSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    dbus: &DbusRuntime,
) {
    if let Some(mut cc) = control_center.take() {
        finish_control_center_slider_drag(&mut cc, dbus, Instant::now());
        cleanup_control_center(&mut cc, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_control_center(
    control_center: &mut Option<ControlCenterSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    dbus: &DbusRuntime,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema: &TemaState,
    now: Instant,
) -> Result<(), String> {
    let Some(cc) = control_center.as_mut() else {
        return Ok(());
    };
    let Some((w, h)) = cc.configured else {
        close_control_center(
            control_center,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
            dbus,
        );
        return Ok(());
    };
    if cc.closing {
        return Ok(());
    }
    finish_control_center_slider_drag(cc, dbus, now);
    cc.closing = true;
    cc.view.set_open(false, config.animations.style, now);
    if cc.view.is_fully_closed() {
        close_control_center(
            control_center,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
            dbus,
        );
        return Ok(());
    }
    present_control_center(
        client,
        gpu,
        cc,
        config,
        audio,
        dbus_snap,
        tema,
        None,
        w,
        h,
        cc.view.has_active_animations(),
    )
}

fn cleanup_audio_popup(ap: &mut AudioPopupSurface, client: &mut WaylandClient) {
    ap.targets.clear();
    ap.swapchain.clear(client);
    for buf in ap.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&ap.ids);
}

fn audio_popup_slider_node_id(
    audio: &tema_shell::audio::AudioState,
    slider: AudioPopupSlider,
) -> Option<u32> {
    match slider {
        AudioPopupSlider::Output => audio.default_sink().map(|d| d.id),
        AudioPopupSlider::Input => audio.default_source().map(|d| d.id),
        AudioPopupSlider::Stream(id) => Some(id),
    }
}

#[allow(clippy::too_many_arguments)]
fn close_audio_popup(
    audio_popup: &mut Option<AudioPopupSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut ap) = audio_popup.take() {
        let _ = ap.view.end_slider_drag(Instant::now());
        cleanup_audio_popup(&mut ap, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_audio_popup(
    audio_popup: &mut Option<AudioPopupSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    now: Instant,
) -> Result<(), String> {
    let Some(ap) = audio_popup.as_mut() else {
        return Ok(());
    };
    let Some((w, h)) = ap.configured else {
        close_audio_popup(
            audio_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            client,
        );
        return Ok(());
    };
    if ap.closing {
        return Ok(());
    }
    let _ = ap.view.end_slider_drag(now);
    ap.closing = true;
    ap.view.set_open(false, config.animations.style, now);
    if ap.view.is_fully_closed() {
        close_audio_popup(
            audio_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            client,
        );
        return Ok(());
    }
    present_audio_popup(client, gpu, ap, config, audio, None, w, h, ap.view.has_active_animations())
}

fn cleanup_launcher(launcher: &mut LauncherSurface, client: &mut WaylandClient) {
    launcher.targets.clear();
    launcher.swapchain.clear(client);
    for buf in launcher.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&launcher.ids);
}

#[allow(clippy::too_many_arguments)]
fn close_launcher(
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
) {
    key_repeat.clear();
    if let Some(mut launcher) = launcher_popup.take() {
        cleanup_launcher(&mut launcher, client);
        close_backdrop_if_unused(
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn present_launcher(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    launcher: &mut LauncherSurface,
    config: &ShellConfig,
    icons: &mut LauncherIconCache,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&launcher.ids, launcher.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            launcher.ids.surface_id,
            &mut launcher.swapchain,
            &mut launcher.swapchain_generation,
            &mut launcher.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = launcher.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        launcher.view.build_and_render(
            config,
            &launcher.state,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
            icons,
        );
        gpu.renderer.end_frame();

        if request_frame && !launcher.frame_pending {
            client.request_frame(launcher.ids.surface_id);
            launcher.frame_pending = true;
        }

        let wl_buffer_id = launcher.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &launcher.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !launcher.frame_pending {
            client.request_frame(launcher.ids.surface_id);
            launcher.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &launcher.ids,
                serial,
                logical_w,
                logical_h,
                launcher.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid launcher: {e}"))?;
        launcher.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn request_close_launcher(
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    icons: &mut LauncherIconCache,
    now: Instant,
) -> Result<(), String> {
    key_repeat.clear();
    let Some(launcher) = launcher_popup.as_mut() else {
        return Ok(());
    };
    let Some((w, h)) = launcher.configured else {
        close_launcher(
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            audio_popup,
            client,
        );
        return Ok(());
    };
    if launcher.view.is_closing() {
        return Ok(());
    }
    launcher.view.start_close(config.animations.style, now);
    let active = launcher.view.tick(now);
    if launcher.view.close_complete() {
        close_launcher(
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            audio_popup,
            client,
        );
        return Ok(());
    }
    present_launcher(client, gpu, launcher, config, icons, None, w, h, active)
}

#[allow(clippy::too_many_arguments)]
fn close_backdrop_popups(
    control_center: &mut Option<ControlCenterSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    launcher_popup: &mut Option<LauncherSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    client: &mut WaylandClient,
    dbus: &DbusRuntime,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
) {
    if control_center.is_some() {
        close_control_center(
            control_center,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
            dbus,
        );
    }
    if tray_menu_popup.is_some() || pending_tray_menu_anchor.is_some() {
        close_tray_menu_popup(
            tray_menu_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            launcher_popup,
            audio_popup,
            client,
            dbus,
            pending_tray_menu_anchor,
            true,
        );
    }
    if launcher_popup.is_some() {
        close_launcher(
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            audio_popup,
            client,
        );
    }
    if audio_popup.is_some() {
        close_audio_popup(
            audio_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            client,
        );
    }
    if backdrop.is_open() {
        backdrop.close(client);
    }
}

#[allow(clippy::too_many_arguments)]
fn request_close_backdrop_popups(
    control_center: &mut Option<ControlCenterSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    launcher_popup: &mut Option<LauncherSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    dbus: &DbusRuntime,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema: &TemaState,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_icons: &mut LauncherIconCache,
    now: Instant,
) -> Result<(), String> {
    if control_center.is_some() {
        request_close_control_center(
            control_center,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
            gpu.as_deref_mut(),
            config,
            audio,
            dbus,
            dbus_snap,
            tema,
            now,
        )?;
    }
    if tray_menu_popup.is_some() || pending_tray_menu_anchor.is_some() {
        request_close_tray_menu(
            tray_menu_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            launcher_popup,
            audio_popup,
            client,
            gpu.as_deref_mut(),
            config,
            dbus,
            pending_tray_menu_anchor,
            true,
            now,
        )?;
    }
    if launcher_popup.is_some() {
        request_close_launcher(
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            audio_popup,
            client,
            gpu.as_deref_mut(),
            config,
            launcher_icons,
            now,
        )?;
    }
    if audio_popup.is_some() {
        request_close_audio_popup(
            audio_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            client,
            gpu,
            config,
            audio,
            now,
        )?;
    }
    close_backdrop_if_unused(
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
    );
    Ok(())
}

fn spawn_lock_screen() {
    let lock_bin = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("tema-lock")))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("tema-lock"));
    match Command::new(&lock_bin).stdin(Stdio::null()).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => {
            log::error!("failed to spawn {}: {err}", lock_bin.display());
        }
    }
}

fn spawn_settings(page: Option<&str>) {
    let settings_bin = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("tema-settings")))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("tema-settings"));
    let mut cmd = Command::new(&settings_bin);
    if let Some(page) = page {
        cmd.args(["--page", page]);
    }
    match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => {
            log::error!("failed to spawn {}: {err}", settings_bin.display());
        }
    }
}

fn effective_scale(ids: &LayerSurfaceIds, scale_120: u32) -> f32 {
    if ids.viewport_id.is_some() {
        scale_120.max(1) as f32 / 120.0
    } else {
        1.0
    }
}

fn compute_surface_size(
    ids: &LayerSurfaceIds,
    scale_120: u32,
    logical_w: u32,
    logical_h: u32,
) -> (f32, u32, u32) {
    if ids.viewport_id.is_some() {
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
            log::debug!("swapchain exhausted for surface={surface_id}, skipping frame");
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

fn map_bar_for_output(
    client: &mut WaylandClient,
    config: &ShellConfig,
    output_id: u32,
    output_name: Option<String>,
    audio: &AudioBackend,
    dbus: &DbusRuntime,
) -> Result<BarSurface, String> {
    let bar_cfg = config.bar_for_output(output_name.as_deref());
    let anchor = bar_anchor(bar_cfg.position);
    let ids = client
        .create_layer_surface(
            Some(output_id),
            zwlr_layer_shell_v1::LAYER_TOP,
            "tema-shell-bar",
            0,
            bar_cfg.height,
            anchor,
            bar_cfg.height as i32,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface bar: {e}"))?;

    log::info!(
        "mapped bar surface={} on output={} ({:?}) position={:?} height={}",
        ids.surface_id,
        output_id,
        output_name,
        bar_cfg.position,
        bar_cfg.height
    );

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut view = BarView::new();
    view.set_audio_state(audio.state());
    view.set_dbus_snapshot(dbus.snapshot());
    Ok(BarSurface {
        output_id,
        output_name,
        ids,
        configured: None,
        scale_120: 120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        frame_pending: false,
    })
}

fn map_wallpaper_for_output(
    client: &mut WaylandClient,
    output_id: u32,
    output_name: Option<&str>,
) -> Result<WallpaperSurface, String> {
    let ids = client
        .create_layer_surface(
            Some(output_id),
            zwlr_layer_shell_v1::LAYER_BACKGROUND,
            "tema-shell-wallpaper",
            0,
            0,
            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            -1,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface wallpaper: {e}"))?;

    client.set_input_region(ids.surface_id, &[]);

    log::info!(
        "mapped wallpaper surface={} on output={} ({:?})",
        ids.surface_id,
        output_id,
        output_name
    );

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    Ok(WallpaperSurface {
        output_id,
        ids,
        configured: None,
        scale_120: 120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
    })
}

#[allow(clippy::too_many_arguments)]
fn present_bar(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    bar: &mut BarSurface,
    config: &ShellConfig,
    tema: &TemaState,
    tray_icon_textures: &HashMap<String, GlesTexture>,
    media_art_tex: &MediaArtTextureCache,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&bar.ids, bar.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            bar.ids.surface_id,
            &mut bar.swapchain,
            &mut bar.swapchain_generation,
            &mut bar.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = bar.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        let bar_cfg = config.bar_for_output(bar.output_name.as_deref());
        let output_label = bar.output_name.as_deref().unwrap_or("");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        bar.view.build_and_render(
            config,
            &bar_cfg,
            output_label,
            tema,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        for (rect, service) in bar.view.tray_icon_rects() {
            if let Some(tex) = tray_icon_textures.get(service) {
                let fitted = fit_icon_rect(*rect, tex.width(), tex.height());
                gpu.renderer
                    .draw_texture(fitted, 3.0 * scale, tex, Rgba::rgb(0xFF, 0xFF, 0xFF));
            }
        }
        if let (Some(rect), Some(tex)) = (bar.view.media_art_rect(), media_art_tex.texture.as_ref())
        {
            gpu.renderer
                .draw_texture(rect, 4.0 * scale, tex, Rgba::rgb(0xFF, 0xFF, 0xFF));
        }
        gpu.renderer.end_frame();

        if request_frame && !bar.frame_pending {
            client.request_frame(bar.ids.surface_id);
            bar.frame_pending = true;
        }

        let wl_buffer_id = bar.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(&bar.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);
    } else {
        if request_frame && !bar.frame_pending {
            client.request_frame(bar.ids.surface_id);
            bar.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &bar.ids,
                serial,
                logical_w,
                logical_h,
                bar.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid bar: {e}"))?;
        bar.shm_buffers.push(buf);
    }

    Ok(())
}

fn present_wallpaper_parts(
    client: &mut WaylandClient,
    wp: &mut WallpaperSurface,
    gpu_parts: Option<(&GbmAllocator, &mut GlesRenderer, &mut WallpaperRenderer)>,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some((gbm, renderer, wallpaper)) = gpu_parts {
        let (_scale, phys_w, phys_h) =
            compute_surface_size(&wp.ids, wp.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gbm,
            renderer,
            wp.ids.surface_id,
            &mut wp.swapchain,
            &mut wp.swapchain_generation,
            &mut wp.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = wp.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        wallpaper.draw(renderer, phys_w as f32, phys_h as f32);
        renderer.end_frame();

        let wl_buffer_id = wp.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(&wp.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);
    } else {
        let buf = client
            .ack_and_present_solid(
                &wp.ids,
                serial,
                logical_w,
                logical_h,
                wp.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid wallpaper: {e}"))?;
        wp.shm_buffers.push(buf);
    }

    Ok(())
}

fn present_wallpaper(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    wp: &mut WallpaperSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    present_wallpaper_parts(
        client,
        wp,
        gpu.map(|g| (&*g._gbm, &mut g.renderer, &mut g.wallpaper)),
        config,
        serial,
        logical_w,
        logical_h,
    )
}

#[allow(clippy::too_many_arguments)]
fn present_monitor(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    monitor: &mut MonitorSurface,
    config: &ShellConfig,
    collector: &TelemetryCollector,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&monitor.ids, monitor.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            monitor.ids.surface_id,
            &mut monitor.swapchain,
            &mut monitor.swapchain_generation,
            &mut monitor.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = monitor.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        monitor.view.build_and_render(
            config,
            collector.snapshot(),
            collector.process_sort(),
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !monitor.frame_pending {
            client.request_frame(monitor.ids.surface_id);
            monitor.frame_pending = true;
        }

        let wl_buffer_id = monitor.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &monitor.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !monitor.frame_pending {
            client.request_frame(monitor.ids.surface_id);
            monitor.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &monitor.ids,
                serial,
                logical_w,
                logical_h,
                monitor.scale_120,
                config.theme.surface,
            )
            .map_err(|e| format!("present solid monitor: {e}"))?;
        monitor.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn present_media_popup(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    media: &mut MediaSurface,
    config: &ShellConfig,
    media_state: &MediaState,
    media_art_tex: &MediaArtTextureCache,
    now: Instant,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&media.ids, media.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            media.ids.surface_id,
            &mut media.swapchain,
            &mut media.swapchain_generation,
            &mut media.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = media.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        let has_art_texture = media_art_tex.texture.is_some();
        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        media.view.layout(
            config,
            media.bar_pos,
            media_state,
            has_art_texture,
            now,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.text,
        );
        media.view.render(&mut gpu.renderer, &mut gpu.text);
        if let (Some(rect), Some(tex)) = (media.view.art_rect(), media_art_tex.texture.as_ref()) {
            gpu.renderer.draw_texture(
                rect,
                10.0 * scale,
                tex,
                fade_rgba(Rgba::rgb(0xFF, 0xFF, 0xFF), media.view.open_progress()),
            );
        }
        gpu.renderer.end_frame();

        if request_frame && !media.frame_pending {
            client.request_frame(media.ids.surface_id);
            media.frame_pending = true;
        }

        let wl_buffer_id = media.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &media.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !media.frame_pending {
            client.request_frame(media.ids.surface_id);
            media.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &media.ids,
                serial,
                logical_w,
                logical_h,
                media.scale_120,
                config.theme.surface,
            )
            .map_err(|e| format!("present solid media popup: {e}"))?;
        media.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn present_preview(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    preview: &mut PreviewSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&preview.ids, preview.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            preview.ids.surface_id,
            &mut preview.swapchain,
            &mut preview.swapchain_generation,
            &mut preview.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = preview.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        preview.view.build_and_render(
            config,
            preview.workspace_index,
            &preview.cards,
            preview.card_width,
            &preview.textures,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !preview.frame_pending {
            client.request_frame(preview.ids.surface_id);
            preview.frame_pending = true;
        }

        let wl_buffer_id = preview.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &preview.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !preview.frame_pending {
            client.request_frame(preview.ids.surface_id);
            preview.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &preview.ids,
                serial,
                logical_w,
                logical_h,
                preview.scale_120,
                config.theme.surface,
            )
            .map_err(|e| format!("present solid preview: {e}"))?;
        preview.shm_buffers.push(buf);
    }

    Ok(())
}

fn has_expiring_visible_toast(
    notifs: &NotificationState,
    cfg: &NotificationsConfig,
    hover_pause: &NotifHoverPause,
) -> bool {
    if hover_pause.is_paused() || !cfg.show_countdown {
        return false;
    }
    let max_visible = (cfg.max_visible as usize).clamp(1, 8);
    notifs
        .active
        .iter()
        .take(max_visible)
        .any(|n| n.expires_at.is_some())
}

fn toast_anchor_and_margins(
    config: &ShellConfig,
    output_name: Option<&str>,
) -> (Anchor, (i32, i32, i32, i32)) {
    let bar_pos = config.bar_for_output(output_name).position;
    let resolved = match config.notifications.position {
        NotificationPosition::Auto => match bar_pos {
            BarPosition::Top => NotificationPosition::TopRight,
            BarPosition::Bottom => NotificationPosition::BottomRight,
        },
        explicit => explicit,
    };
    let top_gap = if bar_pos == BarPosition::Top { POPUP_BAR_GAP } else { NOTIF_MARGIN_GAP };
    let bottom_gap = if bar_pos == BarPosition::Bottom { POPUP_BAR_GAP } else { NOTIF_MARGIN_GAP };
    match resolved {
        NotificationPosition::TopRight => {
            (Anchor::TOP | Anchor::RIGHT, (top_gap, NOTIF_MARGIN_GAP, 0, 0))
        }
        NotificationPosition::TopLeft => {
            (Anchor::TOP | Anchor::LEFT, (top_gap, 0, 0, NOTIF_MARGIN_GAP))
        }
        NotificationPosition::TopCenter => (Anchor::TOP, (top_gap, 0, 0, 0)),
        NotificationPosition::BottomRight => {
            (Anchor::BOTTOM | Anchor::RIGHT, (0, NOTIF_MARGIN_GAP, bottom_gap, 0))
        }
        NotificationPosition::BottomLeft => {
            (Anchor::BOTTOM | Anchor::LEFT, (0, 0, bottom_gap, NOTIF_MARGIN_GAP))
        }
        NotificationPosition::BottomCenter => (Anchor::BOTTOM, (0, 0, bottom_gap, 0)),
        NotificationPosition::Auto => unreachable!("Auto resolved above"),
    }
}

fn resolve_toast_placement(
    config: &ShellConfig,
    bars: &[BarSurface],
    client: &WaylandClient,
    tema_state: &TemaState,
) -> ToastPlacement {
    let focused_target = if config.notifications.monitor == NotificationMonitor::Focused {
        tema_state
            .focused_window
            .as_ref()
            .and_then(|w| w.output.as_deref())
            .and_then(|name| {
                bars.iter()
                    .find(|b| b.output_name.as_deref() == Some(name))
                    .map(|b| (Some(b.output_id), b.output_name.clone(), b.scale_120))
                    .or_else(|| {
                        client
                            .outputs()
                            .iter()
                            .find(|o| o.name.as_deref() == Some(name))
                            .map(|o| (Some(o.wl_output_id), o.name.clone(), 120))
                    })
            })
    } else {
        None
    };

    let (output_id, output_name, initial_scale_120) = focused_target.unwrap_or_else(|| {
        bars.first()
            .map(|b| (Some(b.output_id), b.output_name.clone(), b.scale_120))
            .or_else(|| {
                client
                    .outputs()
                    .first()
                    .map(|o| (Some(o.wl_output_id), o.name.clone(), 120))
            })
            .unwrap_or((None, None, 120))
    });

    let (anchor, margins) = toast_anchor_and_margins(config, output_name.as_deref());
    ToastPlacement { output_id, output_name, initial_scale_120, anchor, margins }
}

fn notification_anchor_and_margins(
    config: &ShellConfig,
    output_name: Option<&str>,
) -> (BarPosition, Anchor, i32, i32) {
    let bar_cfg = config.bar_for_output(output_name);
    let (anchor, top_margin, bottom_margin) = match bar_cfg.position {
        BarPosition::Top => (Anchor::TOP | Anchor::RIGHT, POPUP_BAR_GAP, 0),
        BarPosition::Bottom => (Anchor::BOTTOM | Anchor::RIGHT, 0, POPUP_BAR_GAP),
    };
    (bar_cfg.position, anchor, top_margin, bottom_margin)
}

#[allow(clippy::too_many_arguments)]
fn present_control_center(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    cc: &mut ControlCenterSurface,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    dbus: &tema_shell::dbus::DbusSnapshot,
    tema: &TemaState,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&cc.ids, cc.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            cc.ids.surface_id,
            &mut cc.swapchain,
            &mut cc.swapchain_generation,
            &mut cc.targets,
            phys_w,
            phys_h,
        )?
        else {
            cc.dirty = true;
            return Ok(());
        };

        let target = cc.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        cc.view.build_and_render(
            config,
            audio,
            dbus,
            tema,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !cc.frame_pending {
            client.request_frame(cc.ids.surface_id);
            cc.frame_pending = true;
        }

        let wl_buffer_id = cc.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(&cc.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);
    } else {
        if request_frame && !cc.frame_pending {
            client.request_frame(cc.ids.surface_id);
            cc.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &cc.ids,
                serial,
                logical_w,
                logical_h,
                cc.scale_120,
                config.theme.surface,
            )
            .map_err(|e| format!("present solid control center: {e}"))?;
        cc.shm_buffers.push(buf);
    }

    cc.dirty = false;
    Ok(())
}

fn sync_control_center_height(
    cc: &mut ControlCenterSurface,
    audio: &tema_shell::audio::AudioState,
    dbus: &tema_shell::dbus::DbusSnapshot,
    client: &mut WaylandClient,
) {
    let new_h = cc.view.preferred_height(audio, dbus);
    if new_h != cc.logical_h {
        cc.logical_h = new_h;
        client.set_layer_size(cc.ids.layer_surface_id, CC_LOGICAL_W, new_h);
        if let Some((w, _)) = cc.configured {
            cc.configured = Some((w, new_h));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn present_audio_popup(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    ap: &mut AudioPopupSurface,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&ap.ids, ap.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            ap.ids.surface_id,
            &mut ap.swapchain,
            &mut ap.swapchain_generation,
            &mut ap.targets,
            phys_w,
            phys_h,
        )?
        else {
            ap.dirty = true;
            return Ok(());
        };

        let target = ap.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        ap.view.render(
            config,
            audio,
            ap.bar_pos,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !ap.frame_pending {
            client.request_frame(ap.ids.surface_id);
            ap.frame_pending = true;
        }

        let wl_buffer_id = ap.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(&ap.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);
    } else {
        if request_frame && !ap.frame_pending {
            client.request_frame(ap.ids.surface_id);
            ap.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &ap.ids,
                serial,
                logical_w,
                logical_h,
                ap.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid audio popup: {e}"))?;
        ap.shm_buffers.push(buf);
    }

    ap.dirty = false;
    Ok(())
}

fn resize_audio_popup(
    ap: &mut AudioPopupSurface,
    audio: &tema_shell::audio::AudioState,
    client: &mut WaylandClient,
) -> bool {
    let new_h = ap.view.preferred_logical_height(audio);
    if new_h != ap.logical_h {
        ap.logical_h = new_h;
        client.set_layer_size(ap.ids.layer_surface_id, AUDIO_POPUP_LOGICAL_W, new_h);
        if let Some((w, _)) = ap.configured {
            ap.configured = Some((w, new_h));
        }
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn present_notifications(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    notif: &mut NotificationSurface,
    config: &ShellConfig,
    toasts: &[Notification],
    hover_pause: &NotifHoverPause,
    now: Instant,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let max_visible = (config.notifications.max_visible as usize).clamp(1, 8);
    let visible = &toasts[..toasts.len().min(max_visible)];

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&notif.ids, notif.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            notif.ids.surface_id,
            &mut notif.swapchain,
            &mut notif.swapchain_generation,
            &mut notif.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        notif.icon_textures.retain(|&(id, created_at), _| {
            visible
                .iter()
                .any(|n| n.id == id && n.created_at == created_at && n.icon_rgba.is_some())
        });
        for n in visible {
            let key = (n.id, n.created_at);
            if notif.icon_textures.contains_key(&key) {
                continue;
            }
            if let Some((iw, ih, rgba)) = n.icon_rgba.as_ref() {
                match gpu.renderer.upload_rgba_texture(*iw, *ih, rgba) {
                    Ok(tex) => {
                        notif.icon_textures.insert(key, tex);
                    }
                    Err(err) => {
                        log::debug!("upload_rgba_texture(notif {}) failed: {err}", n.id);
                    }
                }
            }
        }

        let target = notif.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        notif.view.build_and_render_with_pause(
            config,
            toasts,
            now,
            hover_pause.paused_at,
            &hover_pause.accumulated,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        let icon_tint = fade_rgba(Rgba::new(255, 255, 255, 255), notif.view.open_progress());
        for &(rect, id) in notif.view.icon_rects() {
            if let Some(n) = visible.iter().find(|n| n.id == id) {
                if let Some(tex) = notif.icon_textures.get(&(n.id, n.created_at)) {
                    gpu.renderer.draw_texture(rect, 8.0 * scale, tex, icon_tint);
                }
            }
        }
        gpu.renderer.end_frame();

        if request_frame && !notif.frame_pending {
            client.request_frame(notif.ids.surface_id);
            notif.frame_pending = true;
        }

        let wl_buffer_id = notif.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &notif.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !notif.frame_pending {
            client.request_frame(notif.ids.surface_id);
            notif.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &notif.ids,
                serial,
                logical_w,
                logical_h,
                notif.scale_120,
                config.theme.surface,
            )
            .map_err(|e| format!("present solid notifications: {e}"))?;
        notif.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn present_polkit_modal(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    modal: &mut PolkitModalSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&modal.ids, modal.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            modal.ids.surface_id,
            &mut modal.swapchain,
            &mut modal.swapchain_generation,
            &mut modal.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = modal.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        modal.view.build_and_render(
            config,
            &modal.request,
            &modal.password,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
            modal.last_frame_at = Instant::now();
        }

        let wl_buffer_id = modal.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &modal.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
            modal.last_frame_at = Instant::now();
        }
        let buf = client
            .ack_and_present_solid(
                &modal.ids,
                serial,
                logical_w,
                logical_h,
                modal.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid polkit modal: {e}"))?;
        modal.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn present_luks_modal(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    modal: &mut LuksModalSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&modal.ids, modal.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            modal.ids.surface_id,
            &mut modal.swapchain,
            &mut modal.swapchain_generation,
            &mut modal.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = modal.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        modal.view.build_and_render(
            config,
            &modal.request,
            &modal.password,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
            modal.last_frame_at = Instant::now();
        }

        let wl_buffer_id = modal.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &modal.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
            modal.last_frame_at = Instant::now();
        }
        let buf = client
            .ack_and_present_solid(
                &modal.ids,
                serial,
                logical_w,
                logical_h,
                modal.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid luks modal: {e}"))?;
        modal.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn present_pinentry_modal(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    modal: &mut PinentryModalSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&modal.ids, modal.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            modal.ids.surface_id,
            &mut modal.swapchain,
            &mut modal.swapchain_generation,
            &mut modal.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = modal.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        modal.view.build_and_render(
            config,
            &modal.request,
            &modal.state,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
            modal.last_frame_at = Instant::now();
        }

        let wl_buffer_id = modal.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &modal.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
            modal.last_frame_at = Instant::now();
        }
        let buf = client
            .ack_and_present_solid(
                &modal.ids,
                serial,
                logical_w,
                logical_h,
                modal.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid pinentry modal: {e}"))?;
        modal.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn present_anr_modal(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    modal: &mut AnrModalSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&modal.ids, modal.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            modal.ids.surface_id,
            &mut modal.swapchain,
            &mut modal.swapchain_generation,
            &mut modal.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = modal.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        modal.view.build_and_render(
            config,
            &modal.window,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
        }

        let wl_buffer_id = modal.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &modal.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !modal.frame_pending {
            client.request_frame(modal.ids.surface_id);
            modal.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &modal.ids,
                serial,
                logical_w,
                logical_h,
                modal.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid anr modal: {e}"))?;
        modal.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_anr_modal(
    anr_modal: &mut Option<AnrModalSurface>,
    dismissed_anr_window_id: &mut Option<u64>,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    tema: &TemaState,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    switcher_popup: &mut Option<WindowSwitcherSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    window_inspector: &mut Option<WindowInspectorSurface>,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    dbus: &DbusRuntime,
) -> Result<(), String> {
    if polkit_modal.is_some() || pinentry_modal.is_some() || luks_modal.is_some() {
        close_anr_modal(
            anr_modal,
            backdrop,
            polkit_modal,
            pinentry_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
        return Ok(());
    }

    let Some(target) = tema.anr_windows.iter().find(|w| !w.snoozed) else {
        *dismissed_anr_window_id = None;
        if anr_modal.as_ref().is_some_and(|m| !m.view.is_closing()) {
            request_close_anr_modal(
                anr_modal,
                backdrop,
                polkit_modal,
                pinentry_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
                gpu,
                config,
                Instant::now(),
            )?;
        }
        return Ok(());
    };

    if *dismissed_anr_window_id == Some(target.window_id) {
        return Ok(());
    }
    *dismissed_anr_window_id = None;

    if let Some(modal) = anr_modal.as_mut() {
        if !modal.view.is_closing() {
            if modal.window != *target {
                modal.window = target.clone();
                if let Some((w, h)) = modal.configured {
                    present_anr_modal(
                        client,
                        gpu,
                        modal,
                        config,
                        None,
                        w,
                        h,
                        modal.view.is_animating(),
                    )?;
                }
            }
            return Ok(());
        }
    }
    close_anr_modal(
        anr_modal,
        backdrop,
        polkit_modal,
        pinentry_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
    );

    close_preview_popup(preview_popup, preview_texture_cache, client);
    close_window_switcher(switcher_popup, client);
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    close_media_popup(media_popup, media_hover, client);
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );
    close_launcher(
        launcher_popup,
        key_repeat,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        audio_popup,
        client,
    );
    if screenshot_overlay.is_some() {
        cleanup_screenshot_overlay(screenshot_overlay, client);
    }
    if window_inspector.is_some() {
        cleanup_window_inspector(window_inspector, client);
    }

    backdrop
        .open_dimmed(client, None)
        .map_err(|e| format!("open anr backdrop: {e}"))?;

    let ids = match client.create_layer_surface(
        None,
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-anr",
        ANR_LOGICAL_W,
        ANR_LOGICAL_H,
        Anchor::empty(),
        0,
        zwlr_layer_surface_v1::KB_EXCLUSIVE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            close_backdrop_if_unused(
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
            );
            return Err(format!("create_layer_surface anr: {err}"));
        }
    };

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut view = AnrModalView::new();
    view.start_open(config.animations.style, Instant::now());
    *anr_modal = Some(AnrModalSurface {
        window: target.clone(),
        ids,
        configured: None,
        scale_120: 120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        frame_pending: false,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
    });
    log::info!(
        "opened ANR modal for window_id={} app_id={:?} title={:?}",
        target.window_id,
        target.app_id,
        target.title
    );

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_pinentry_modal(
    pinentry_modal: &mut Option<PinentryModalSurface>,
    polkit_modal: &Option<PolkitModalSurface>,
    anr_modal: &mut Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    request: PinentryRequest,
    pending_client: PendingPinentryClient,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    switcher_popup: &mut Option<WindowSwitcherSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    window_inspector: &mut Option<WindowInspectorSurface>,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    config: &ShellConfig,
    dbus: &DbusRuntime,
) -> Result<(), String> {
    if pinentry_modal.as_ref().is_some_and(|m| m.view.is_closing()) {
        finish_pinentry_modal(
            pinentry_modal,
            None,
            backdrop,
            polkit_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }
    if polkit_modal.as_ref().is_some_and(|m| !m.view.is_closing())
        || pinentry_modal.is_some()
        || luks_modal.is_some()
    {
        pending_client.send_reply(PinentryReply::Busy);
        return Ok(());
    }

    close_anr_modal(
        anr_modal,
        backdrop,
        polkit_modal,
        pinentry_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
    );
    close_preview_popup(preview_popup, preview_texture_cache, client);
    close_window_switcher(switcher_popup, client);
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    close_media_popup(media_popup, media_hover, client);
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );
    close_launcher(
        launcher_popup,
        key_repeat,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        audio_popup,
        client,
    );
    if screenshot_overlay.is_some() {
        cleanup_screenshot_overlay(screenshot_overlay, client);
    }
    if window_inspector.is_some() {
        cleanup_window_inspector(window_inspector, client);
    }

    if let Err(err) = backdrop.open_dimmed(client, None) {
        pending_client
            .send_reply(PinentryReply::Error { message: format!("open pinentry backdrop: {err}") });
        return Ok(());
    }

    let mut view = PinentryModalView::new();
    let open_now = Instant::now();
    view.start_open(config.animations.style, open_now);
    if request.error.is_some() {
        view.trigger_shake(open_now);
    }
    let state = PinentryModalState::from_request(&request);
    let logical_h = view.preferred_height(&request, &state);

    let ids = match client.create_layer_surface(
        None,
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-pinentry",
        PINENTRY_LOGICAL_W,
        logical_h,
        Anchor::empty(),
        0,
        zwlr_layer_surface_v1::KB_EXCLUSIVE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            backdrop.close(client);
            pending_client.send_reply(PinentryReply::Error {
                message: format!("create_layer_surface pinentry: {err}"),
            });
            return Ok(());
        }
    };

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let kind = request.kind;
    *pinentry_modal = Some(PinentryModalSurface {
        request,
        client: Some(pending_client),
        ids,
        configured: None,
        logical_h,
        scale_120: 120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        state,
        frame_pending: false,
        last_frame_at: open_now,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
    });
    log::info!("opened GPG pinentry modal kind={kind:?} {PINENTRY_LOGICAL_W}x{logical_h}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_pinentry_submit(
    pinentry_modal: &mut Option<PinentryModalSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    control_center: &Option<ControlCenterSurface>,
    tray_menu_popup: &Option<TrayMenuSurface>,
    launcher_popup: &Option<LauncherSurface>,
    audio_popup: &Option<AudioPopupSurface>,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
) -> Result<(), String> {
    let outcome = {
        let Some(modal) = pinentry_modal.as_mut() else {
            return Ok(());
        };
        modal.state.try_submit(&modal.request)
    };
    match outcome {
        PinentrySubmitOutcome::Reply(reply) => {
            request_close_pinentry_modal(
                pinentry_modal,
                Some(reply),
                backdrop,
                polkit_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
                gpu,
                config,
                Instant::now(),
            )?;
        }
        PinentrySubmitOutcome::MismatchRedraw => {
            if let Some(modal) = pinentry_modal.as_mut() {
                let now = Instant::now();
                modal.view.trigger_shake(now);
                let new_h = modal.view.preferred_height(&modal.request, &modal.state);
                if new_h != modal.logical_h {
                    modal.logical_h = new_h;
                    client.set_layer_size(modal.ids.layer_surface_id, PINENTRY_LOGICAL_W, new_h);
                    modal.configured = modal.configured.map(|(w, _)| (w, new_h));
                }
                modal.last_frame_at = now;
                if let Some((w, h)) = modal.configured {
                    present_pinentry_modal(
                        client,
                        gpu,
                        modal,
                        config,
                        None,
                        w,
                        h,
                        modal.view.is_animating() || modal.state.is_animating(),
                    )?;
                }
            }
        }
    }
    Ok(())
}

const SOUND_DEBOUNCE: Duration = Duration::from_millis(250);

fn play_notification_sound(audio: &AudioBackend, cfg: &NotificationsConfig) {
    if cfg.sound_volume == 0 {
        return;
    }
    match cfg.sound_preset {
        NotificationSoundPreset::Subtle
        | NotificationSoundPreset::Chime
        | NotificationSoundPreset::Pop => {
            audio.play_pcm(synthesize_notification_chime(cfg.sound_preset, cfg.sound_volume));
        }
        NotificationSoundPreset::Custom => {
            let Some(path) = cfg.sound_file.clone() else {
                return;
            };
            let vol_arg = format!("{:.2}", cfg.sound_volume.min(100) as f32 / 100.0);
            if let Err(err) = std::thread::Builder::new()
                .name("tema-notif-sound".into())
                .spawn(move || {
                    match Command::new("pw-play")
                        .arg("--volume")
                        .arg(&vol_arg)
                        .arg("--")
                        .arg(&path)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                    {
                        Ok(status) if !status.success() => {
                            log::debug!("pw-play exited with {status} for {}", path.display());
                        }
                        Err(err) => {
                            log::warn!("failed to run pw-play for {}: {err}", path.display());
                        }
                        Ok(_) => {}
                    }
                })
            {
                log::warn!("failed to spawn tema-notif-sound thread: {err}");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_notification_surface(
    notif_surface: &mut Option<NotificationSurface>,
    notifs: &NotificationState,
    config: &ShellConfig,
    bars: &[BarSurface],
    tema_state: &TemaState,
    hover_pause: &mut NotifHoverPause,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    now: Instant,
) -> Result<(), String> {
    if notifs.active.is_empty() {
        if let Some(notif) = notif_surface.as_mut() {
            let Some((w, h)) = notif.configured else {
                close_notification_surface(notif_surface, hover_pause, client);
                return Ok(());
            };
            if notif.last_toasts.is_empty() {
                close_notification_surface(notif_surface, hover_pause, client);
                return Ok(());
            }
            notif.view.set_open(false, config.animations.style, now);
            if notif.view.is_fully_closed() {
                close_notification_surface(notif_surface, hover_pause, client);
                return Ok(());
            }
            let toasts = notif.last_toasts.clone();
            present_notifications(
                client,
                gpu,
                notif,
                config,
                &toasts,
                hover_pause,
                now,
                None,
                w,
                h,
                notif.view.has_active_animations(),
            )?;
        }
        return Ok(());
    }

    let logical_w = config.notifications.width;
    let logical_h =
        NotificationStackView::preferred_height_for_config(&notifs.active, &config.notifications)
            .max(1);
    let placement = resolve_toast_placement(config, bars, client, tema_state);

    let recreate = notif_surface.as_ref().is_some_and(|notif| {
        placement.anchor != notif.anchor
            || placement.output_id != notif.output_id
            || placement.output_name != notif.output_name
    });
    if recreate {
        close_notification_surface(notif_surface, hover_pause, client);
    }

    if let Some(notif) = notif_surface.as_mut() {
        if placement.margins != notif.margins {
            client.set_layer_margins(
                notif.ids.layer_surface_id,
                placement.margins.0,
                placement.margins.1,
                placement.margins.2,
                placement.margins.3,
            );
            notif.margins = placement.margins;
        }
        notif.last_toasts = notifs.active.clone();
        notif.view.set_open(true, config.animations.style, now);
        if notif.logical_size != (logical_w, logical_h) {
            notif.logical_size = (logical_w, logical_h);
            client.set_layer_size(notif.ids.layer_surface_id, logical_w, logical_h);
            if notif.configured.is_some() {
                notif.configured = Some((logical_w, logical_h));
            }
        }
        let expiring = has_expiring_visible_toast(notifs, &config.notifications, hover_pause);
        if let Some((w, h)) = notif.configured {
            present_notifications(
                client,
                gpu,
                notif,
                config,
                &notifs.active,
                hover_pause,
                now,
                None,
                w,
                h,
                expiring || notif.view.has_active_animations(),
            )?;
        }
        return Ok(());
    }

    let ids = client
        .create_layer_surface(
            placement.output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-notifications",
            logical_w,
            logical_h,
            placement.anchor,
            0,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface notifications: {e}"))?;

    client.set_layer_margins(
        ids.layer_surface_id,
        placement.margins.0,
        placement.margins.1,
        placement.margins.2,
        placement.margins.3,
    );

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut view = NotificationStackView::new();
    view.set_open(true, config.animations.style, now);
    *notif_surface = Some(NotificationSurface {
        output_id: placement.output_id,
        output_name: placement.output_name,
        anchor: placement.anchor,
        margins: placement.margins,
        ids,
        configured: None,
        logical_size: (logical_w, logical_h),
        scale_120: placement.initial_scale_120,
        icon_textures: HashMap::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        shm_buffers: Vec::new(),
        view,
        last_toasts: notifs.active.clone(),
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
    });

    Ok(())
}

fn sync_polkit_error(
    password: &mut PasswordInput,
    last_error_seq: &mut u64,
    polkit: &PolkitState,
) -> bool {
    if polkit.error_seq == *last_error_seq {
        return false;
    }
    *last_error_seq = polkit.error_seq;
    if let Some(msg) = polkit.last_error.as_deref() {
        password.trigger_error(msg);
        return true;
    }
    false
}

fn polkit_hit_is_interactive(modal: &PolkitModalSurface, phys_x: f32, phys_y: f32) -> bool {
    match modal.view.hit_test(phys_x, phys_y) {
        Some(PolkitModalAction::Cancel | PolkitModalAction::ToggleReveal) => true,
        Some(PolkitModalAction::Submit) => {
            !modal.password.is_submitting() && !modal.password.is_empty()
        }
        None => false,
    }
}

fn luks_hit_is_interactive(modal: &LuksModalSurface, phys_x: f32, phys_y: f32) -> bool {
    match modal.view.hit_test(phys_x, phys_y) {
        Some(LuksModalAction::Cancel | LuksModalAction::ToggleReveal) => true,
        Some(LuksModalAction::Submit) => {
            !modal.password.is_submitting() && !modal.password.is_empty()
        }
        None => false,
    }
}

fn submit_luks_passphrase(
    modal: &mut LuksModalSurface,
    dbus: &DbusRuntime,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
) -> Result<(), String> {
    modal.password.set_submitting(true);
    let passphrase = ZeroizePassphrase::new(modal.password.take_password());
    dbus.send_storage(StorageCommand::Unlock {
        object_path: modal.request.object_path.clone(),
        passphrase,
        mount_after: true,
        open_after: modal.request.open_after,
    });
    if let Some((w, h)) = modal.configured {
        present_luks_modal(
            client,
            gpu,
            modal,
            config,
            None,
            w,
            h,
            modal.view.is_animating() || modal.password.is_animating(),
        )?;
    }
    Ok(())
}

fn build_luks_unlock_request(
    storage: &StorageState,
    object_path: &str,
    open_after: bool,
) -> Option<LuksUnlockRequest> {
    let vol = storage
        .volumes
        .iter()
        .find(|v| v.object_path == object_path && v.kind == VolumeKind::Encrypted && v.locked)?;
    let drive_name = storage
        .drives
        .iter()
        .find(|d| d.object_path == vol.drive_path)
        .map(|d| d.display_name());
    Some(LuksUnlockRequest {
        object_path: vol.object_path.clone(),
        drive_path: vol.drive_path.clone(),
        label: vol.display_label(drive_name.as_deref()),
        size_label: format_capacity_bytes(vol.size_bytes),
        open_after,
    })
}

#[allow(clippy::too_many_arguments)]
fn open_luks_modal(
    luks_modal: &mut Option<LuksModalSurface>,
    request: LuksUnlockRequest,
    session_locked: bool,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &mut Option<AnrModalSurface>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    switcher_popup: &mut Option<WindowSwitcherSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    window_inspector: &mut Option<WindowInspectorSurface>,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    config: &ShellConfig,
    dbus: &DbusRuntime,
) -> Result<(), String> {
    if polkit_modal.is_some() || pinentry_modal.is_some() || session_locked {
        return Ok(());
    }
    if luks_modal.is_some() {
        close_luks_modal(
            luks_modal,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
    }

    close_anr_modal(
        anr_modal,
        backdrop,
        polkit_modal,
        pinentry_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
    );
    close_preview_popup(preview_popup, preview_texture_cache, client);
    close_window_switcher(switcher_popup, client);
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    close_media_popup(media_popup, media_hover, client);
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );
    close_launcher(
        launcher_popup,
        key_repeat,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        audio_popup,
        client,
    );
    if screenshot_overlay.is_some() {
        cleanup_screenshot_overlay(screenshot_overlay, client);
    }
    if window_inspector.is_some() {
        cleanup_window_inspector(window_inspector, client);
    }

    backdrop
        .open_dimmed(client, None)
        .map_err(|e| format!("open luks backdrop: {e}"))?;

    let ids = match client.create_layer_surface(
        None,
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-luks",
        LUKS_LOGICAL_W,
        LUKS_LOGICAL_H,
        Anchor::empty(),
        0,
        zwlr_layer_surface_v1::KB_EXCLUSIVE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            close_backdrop_if_unused(
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
            );
            return Err(format!("create_layer_surface luks: {err}"));
        }
    };

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut view = LuksModalView::new();
    let open_now = Instant::now();
    view.start_open(config.animations.style, open_now);
    let object_path = request.object_path.clone();
    let label = request.label.clone();
    *luks_modal = Some(LuksModalSurface {
        request,
        ids,
        configured: None,
        scale_120: 120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        password: PasswordInput::new(),
        frame_pending: false,
        last_frame_at: open_now,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
    });
    log::info!("opened LUKS unlock modal object={object_path} label={label}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_polkit_modal(
    polkit_modal: &mut Option<PolkitModalSurface>,
    pinentry_modal: &mut Option<PinentryModalSurface>,
    anr_modal: &mut Option<AnrModalSurface>,
    luks_modal: &mut Option<LuksModalSurface>,
    cancelled_polkit_cookie: &mut Option<String>,
    polkit: &PolkitState,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    switcher_popup: &mut Option<WindowSwitcherSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    dbus: &DbusRuntime,
) -> Result<(), String> {
    let Some(req) = polkit.active.as_ref() else {
        *cancelled_polkit_cookie = None;
        if polkit_modal.as_ref().is_some_and(|m| !m.view.is_closing()) {
            request_close_polkit_modal(
                polkit_modal,
                backdrop,
                pinentry_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
                gpu,
                config,
                Instant::now(),
            )?;
        }
        return Ok(());
    };

    if cancelled_polkit_cookie.as_deref() == Some(req.cookie.as_str()) {
        return Ok(());
    }
    *cancelled_polkit_cookie = None;

    let same_cookie = polkit_modal
        .as_ref()
        .is_some_and(|m| m.request.cookie == req.cookie && !m.view.is_closing());

    if !same_cookie {
        close_polkit_modal(
            polkit_modal,
            backdrop,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
        if pinentry_modal.is_some() {
            finish_pinentry_modal(
                pinentry_modal,
                Some(PinentryReply::Cancelled),
                backdrop,
                polkit_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
            );
        }
        close_anr_modal(
            anr_modal,
            backdrop,
            polkit_modal,
            pinentry_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
        close_luks_modal(
            luks_modal,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
        );
        close_preview_popup(preview_popup, preview_texture_cache, client);
        close_window_switcher(switcher_popup, client);
        close_control_center(
            control_center,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
            dbus,
        );
        close_audio_popup(
            audio_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            client,
        );
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
        close_media_popup(media_popup, media_hover, client);
        close_tray_menu_popup(
            tray_menu_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            launcher_popup,
            audio_popup,
            client,
            dbus,
            pending_tray_menu_anchor,
            true,
        );
        close_launcher(
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            audio_popup,
            client,
        );

        backdrop
            .open_dimmed(client, None)
            .map_err(|e| format!("open polkit backdrop: {e}"))?;

        let ids = match client.create_layer_surface(
            None,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-polkit",
            POLKIT_LOGICAL_W,
            POLKIT_LOGICAL_H,
            Anchor::empty(),
            0,
            zwlr_layer_surface_v1::KB_EXCLUSIVE,
        ) {
            Ok(ids) => ids,
            Err(err) => {
                backdrop.close(client);
                return Err(format!("create_layer_surface polkit: {err}"));
            }
        };

        let swapchain = DmabufSwapchain::new();
        let swapchain_generation = swapchain.generation();
        let mut view = PolkitModalView::new();
        let open_now = Instant::now();
        view.start_open(config.animations.style, open_now);
        *polkit_modal = Some(PolkitModalSurface {
            request: req.clone(),
            ids,
            configured: None,
            scale_120: 120,
            shm_buffers: Vec::new(),
            targets: Vec::new(),
            swapchain,
            swapchain_generation,
            view,
            password: PasswordInput::new(),
            last_error_seq: polkit.error_seq,
            frame_pending: false,
            last_frame_at: open_now,
            pointer_enter_serial: None,
            last_cursor_shape: None,
            pointer_pos: None,
        });
        log::info!(
            "opened Polkit authentication modal for action={} user={}",
            req.action_id,
            req.username
        );
        return Ok(());
    }

    if let Some(modal) = polkit_modal.as_mut() {
        modal.request = req.clone();
        if sync_polkit_error(&mut modal.password, &mut modal.last_error_seq, polkit) {
            let now = Instant::now();
            modal.view.trigger_shake(now);
            modal.last_frame_at = now;
            if let Some((w, h)) = modal.configured {
                present_polkit_modal(
                    client,
                    gpu,
                    modal,
                    config,
                    None,
                    w,
                    h,
                    modal.view.is_animating() || modal.password.is_animating(),
                )?;
            }
        }
    }

    Ok(())
}

fn collect_preview_cards(
    tema: &TemaState,
    bar_output_name: Option<&str>,
    ws_idx: u32,
    aspect_ratios: &HashMap<String, f32>,
) -> Vec<PreviewCardData> {
    let focused_id = tema.focused_window.as_ref().map(|w| w.id);
    tema.windows
        .iter()
        .filter(|w| {
            w.workspace_index == Some(ws_idx)
                && (bar_output_name.is_none()
                    || w.output.is_none()
                    || w.output.as_deref() == bar_output_name)
        })
        .map(|w| PreviewCardData {
            window_id: w.id,
            title: w.title.clone(),
            app_id: w.app_id.clone(),
            foreign_toplevel_id: w.foreign_toplevel_id.clone(),
            focused: focused_id == Some(w.id),
            aspect_ratio: w
                .foreign_toplevel_id
                .as_deref()
                .and_then(|id| aspect_ratios.get(id).copied())
                .or_else(|| {
                    w.rect
                        .filter(|r| r.width > 0 && r.height > 0)
                        .map(|r| r.width as f32 / r.height as f32)
                }),
            xwayland: w.xwayland,
        })
        .collect()
}

fn compute_preview_target_x(bar: &BarSurface, hit: HitId, popup_w: u32) -> f32 {
    let scale = effective_scale(&bar.ids, bar.scale_120);
    let badge_center_x = bar
        .view
        .last_layout()
        .hit_rects
        .iter()
        .find(|hr| hr.id == hit)
        .map(|hr| (hr.rect.x + hr.rect.width * 0.5) / scale)
        .unwrap_or(0.0);
    let edge_pad = 8.0_f32;
    let bar_w = bar
        .configured
        .map(|(w, _)| w as f32)
        .unwrap_or(popup_w as f32);
    let max_x = (bar_w - popup_w as f32 - edge_pad).max(0.0);
    let min_x = edge_pad.min(max_x);
    (badge_center_x - popup_w as f32 * 0.5).clamp(min_x, max_x)
}

fn sync_preview_margins(preview: &PreviewSurface, client: &mut WaylandClient) {
    client.set_layer_margins(
        preview.ids.layer_surface_id,
        preview.top_margin,
        0,
        preview.bottom_margin,
        preview.view.glide_x().round() as i32,
    );
}

fn start_preview_captures(
    preview: &mut PreviewSurface,
    client: &mut WaylandClient,
    live_capture: bool,
) {
    if !live_capture || !client.can_capture_toplevels() {
        return;
    }
    for card in preview.cards.iter().take(5) {
        let Some(toplevel_id) = card.foreign_toplevel_id.as_deref() else {
            continue;
        };
        if preview.refreshed_toplevels.contains(toplevel_id)
            || preview
                .capture_jobs
                .iter()
                .any(|job| job.toplevel_id == toplevel_id)
        {
            continue;
        }
        let Some(handle_id) = client.toplevel_handle_by_identifier(toplevel_id) else {
            continue;
        };
        match client.create_toplevel_capture_session(handle_id, false) {
            Ok((source_id, session_id)) => {
                preview.capture_jobs.push(CaptureJob {
                    toplevel_id: toplevel_id.to_string(),
                    source_id,
                    session_id,
                    frame_id: None,
                    shm_buf: None,
                    dmabuf_slots: [None, None],
                    active_slot: 0,
                    next_capture_at: None,
                    pending_constraints: None,
                });
            }
            Err(err) => {
                log::debug!("create_toplevel_capture_session({toplevel_id}) failed: {err}");
            }
        }
    }
}

fn build_switcher_cards(
    state: &TemaState,
    desktop_entries: &[DesktopEntry],
) -> (Vec<SwitcherCardData>, usize) {
    let mut cards = Vec::with_capacity(state.window_switcher.window_ids.len());
    let mut selected_index = 0;
    for &id in &state.window_switcher.window_ids {
        let Some(w) = state.windows.iter().find(|w| w.id == id) else {
            continue;
        };
        let selected = state.window_switcher.selected_id == Some(w.id);
        if selected {
            selected_index = cards.len();
        }
        let aspect_ratio = w
            .rect
            .filter(|r| r.width > 0 && r.height > 0)
            .map(|r| r.width as f32 / r.height as f32);
        cards.push(SwitcherCardData {
            window_id: w.id,
            title: w.title.clone(),
            app_id: w.app_id.clone(),
            workspace_index: w.workspace_index,
            foreign_toplevel_id: w.foreign_toplevel_id.clone(),
            icon_key: tema_shell::launcher::query::resolve_window_icon_name(w, desktop_entries),
            aspect_ratio,
            selected,
            xwayland: w.xwayland,
        });
    }
    (cards, selected_index)
}

fn close_window_switcher(
    switcher_popup: &mut Option<WindowSwitcherSurface>,
    client: &mut WaylandClient,
) {
    if let Some(mut switcher) = switcher_popup.take() {
        for job in switcher.capture_jobs.drain(..) {
            cleanup_capture_job(job, client);
        }
        switcher.textures.clear();
        switcher.targets.clear();
        switcher.swapchain.clear(client);
        for buf in switcher.shm_buffers.drain(..) {
            client.destroy_buffer(buf.buffer_id);
        }
        client.destroy_layer_surface(&switcher.ids);
    }
}

fn start_window_switcher_captures(
    switcher: &mut WindowSwitcherSurface,
    client: &mut WaylandClient,
    gpu_available: bool,
    switcher_cfg: &SwitcherConfig,
) {
    let wanted_indices = switcher.view.capture_indices(
        switcher_cfg.style,
        switcher.cards.len(),
        switcher.selected_index,
    );
    let wanted_ids: HashSet<String> = wanted_indices
        .iter()
        .filter_map(|&idx| switcher.cards.get(idx))
        .filter_map(|card| card.foreign_toplevel_id.clone())
        .collect();
    let mut idx = 0;
    while idx < switcher.capture_jobs.len() {
        if wanted_ids.contains(&switcher.capture_jobs[idx].toplevel_id) {
            idx += 1;
        } else {
            let job = switcher.capture_jobs.remove(idx);
            cleanup_capture_job(job, client);
        }
    }
    if wanted_ids.is_empty() || !gpu_available || !client.can_capture_toplevels() {
        return;
    }
    for idx in wanted_indices {
        let Some(card) = switcher.cards.get(idx) else {
            continue;
        };
        let Some(toplevel_id) = card.foreign_toplevel_id.as_deref() else {
            continue;
        };
        if switcher
            .capture_jobs
            .iter()
            .any(|job| job.toplevel_id == toplevel_id)
        {
            continue;
        }
        let Some(handle_id) = client.toplevel_handle_by_identifier(toplevel_id) else {
            continue;
        };
        match client.create_toplevel_capture_session(handle_id, false) {
            Ok((source_id, session_id)) => {
                switcher.capture_jobs.push(CaptureJob {
                    toplevel_id: toplevel_id.to_string(),
                    source_id,
                    session_id,
                    frame_id: None,
                    shm_buf: None,
                    dmabuf_slots: [None, None],
                    active_slot: 0,
                    next_capture_at: None,
                    pending_constraints: None,
                });
            }
            Err(err) => {
                log::debug!("create_toplevel_capture_session({toplevel_id}) failed: {err}");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn present_window_switcher(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    switcher: &mut WindowSwitcherSurface,
    config: &ShellConfig,
    launcher_icons: &mut LauncherIconCache,
    now: Instant,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&switcher.ids, switcher.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            switcher.ids.surface_id,
            &mut switcher.swapchain,
            &mut switcher.swapchain_generation,
            &mut switcher.targets,
            phys_w,
            phys_h,
        )?
        else {
            switcher.dirty = true;
            return Ok(());
        };

        switcher.dirty = false;
        let target = switcher.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        switcher.view.paint(
            &mut gpu.renderer,
            &mut gpu.text,
            config,
            &switcher.cards,
            switcher.selected_index,
            &switcher.textures,
            launcher_icons,
            phys_w,
            phys_h,
            scale,
            now,
        );
        gpu.renderer.end_frame();

        if switcher.view.has_active_animations() && !switcher.frame_pending {
            client.request_frame(switcher.ids.surface_id);
            switcher.frame_pending = true;
        }

        let wl_buffer_id = switcher.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &switcher.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        switcher.dirty = false;
        if switcher.view.has_active_animations() && !switcher.frame_pending {
            client.request_frame(switcher.ids.surface_id);
            switcher.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &switcher.ids,
                serial,
                logical_w,
                logical_h,
                switcher.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid window switcher: {e}"))?;
        switcher.shm_buffers.push(buf);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_window_switcher(
    switcher_popup: &mut Option<WindowSwitcherSurface>,
    tema: &TemaState,
    desktop_entries: &[DesktopEntry],
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu_available: bool,
    config: &ShellConfig,
    dbus: &DbusRuntime,
    bars: &[BarSurface],
) -> Result<(), String> {
    if !tema.window_switcher.active
        || polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
    {
        close_window_switcher(switcher_popup, client);
        return Ok(());
    }

    let (cards, selected_index) = build_switcher_cards(tema, desktop_entries);
    if cards.is_empty() {
        close_window_switcher(switcher_popup, client);
        return Ok(());
    }

    let output_id = tema.window_switcher.output.as_deref().and_then(|name| {
        client
            .outputs()
            .iter()
            .find(|o| o.name.as_deref() == Some(name))
            .map(|o| o.wl_output_id)
    });
    let output_name = tema
        .window_switcher
        .output
        .clone()
        .or_else(|| resolved_output_name(output_id, bars, client));
    let is_strip = config.switcher.style == SwitcherStyle::Strip;
    let (w, h) = if is_strip {
        (0, 0)
    } else {
        let visible_range = switcher_popup
            .as_ref()
            .map(|s| s.view.visible_range(cards.len(), selected_index))
            .unwrap_or_else(|| {
                let len = cards
                    .len()
                    .min(tema_shell::ui::SWITCHER_MAX_VISIBLE_STRIP_CARDS);
                let start = selected_index.saturating_add(1).saturating_sub(len);
                start..(start + len)
            });
        switcher_logical_size_for_cards(&cards, visible_range, &config.switcher)
    };

    let needs_recreate = switcher_popup.as_ref().is_some_and(|s| {
        s.output_id != output_id || s.output_name != output_name || s.style != config.switcher.style
    });
    if needs_recreate {
        close_window_switcher(switcher_popup, client);
    }

    if let Some(switcher) = switcher_popup.as_mut() {
        if !is_strip && switcher.logical_size != (w, h) {
            switcher.logical_size = (w, h);
            client.set_layer_size(switcher.ids.layer_surface_id, w, h);
            if switcher.configured.is_some() {
                switcher.configured = Some((w, h));
            }
        }
        switcher.cards = cards;
        switcher.selected_index = selected_index;
        switcher.dirty = true;
        start_window_switcher_captures(switcher, client, gpu_available, &config.switcher);
        return Ok(());
    }

    close_launcher(
        launcher_popup,
        key_repeat,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        audio_popup,
        client,
    );
    close_preview_popup(preview_popup, preview_texture_cache, client);
    if monitor_popup.is_some() {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    }
    if media_popup.is_some() {
        close_media_popup(media_popup, media_hover, client);
    }
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );

    let (anchors, exclusive_zone) = if is_strip {
        (Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT, -1)
    } else {
        (Anchor::empty(), 0)
    };
    let ids = client
        .create_layer_surface(
            output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-window-switcher",
            w,
            h,
            anchors,
            exclusive_zone,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface window-switcher: {e}"))?;

    let initial_scale_120 =
        resolved_output_scale_120(output_id, output_name.as_deref(), bars, tema, client);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut view = WindowSwitcherView::new();
    if is_strip {
        view.start_open(config.animations.style, Instant::now());
    }
    let mut switcher = WindowSwitcherSurface {
        output_id,
        output_name,
        style: config.switcher.style,
        ids,
        configured: None,
        logical_size: (w, h),
        scale_120: initial_scale_120,
        cards,
        selected_index,
        textures: HashMap::new(),
        capture_jobs: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        shm_buffers: Vec::new(),
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        dirty: true,
        frame_pending: false,
    };
    start_window_switcher_captures(&mut switcher, client, gpu_available, &config.switcher);
    log::debug!(
        "opened window switcher output={:?} ({:?}) {}x{}",
        switcher.output_id,
        switcher.output_name,
        w,
        h
    );
    *switcher_popup = Some(switcher);

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_bar_hover(
    bar: &BarSurface,
    hit: Option<HitId>,
    now: Instant,
    config: &ShellConfig,
    tema: &TemaState,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    preview_aspect_ratios: &HashMap<String, f32>,
) -> Result<(), String> {
    let (preview_enabled, preview_live, card_width) = workspaces_preview_settings(config);
    let ws_idx = hit
        .and_then(|id| bar.view.action_for_hit(id))
        .and_then(|action| match action {
            BarAction::SwitchWorkspace(idx) => Some(idx),
            _ => None,
        });

    if !preview_enabled {
        close_preview_popup(preview_popup, preview_texture_cache, client);
        return Ok(());
    }

    let (Some(hit_id), Some(ws_idx)) = (hit, ws_idx) else {
        if let Some(preview) = preview_popup.as_mut() {
            if !preview.pointer_inside && !preview.closing {
                preview.close_at.get_or_insert(now + PREVIEW_GRACE_DURATION);
            }
        }
        return Ok(());
    };

    let cards =
        collect_preview_cards(tema, bar.output_name.as_deref(), ws_idx, preview_aspect_ratios);
    if cards.is_empty() {
        request_close_preview(preview_popup, preview_texture_cache, client, gpu, config, now)?;
        return Ok(());
    }
    if media_popup.is_some() {
        close_media_popup(media_popup, media_hover, client);
    }

    let (popup_w, popup_h) = WorkspacePreviewView::preferred_size_for_cards(&cards, card_width);
    let target_x = compute_preview_target_x(bar, hit_id, popup_w);
    let live_capture = preview_live && gpu.is_some();

    if preview_popup
        .as_ref()
        .is_some_and(|p| p.output_id != bar.output_id)
    {
        close_preview_popup(preview_popup, preview_texture_cache, client);
    }

    if let Some(preview) = preview_popup.as_mut() {
        preview.close_at = None;
        preview.view.set_animation_style(config.animations.style);
        if preview.workspace_index == ws_idx {
            if preview.closing {
                preview.closing = false;
                preview.view.set_open(true, config.animations.style, now);
                if let Some((w, h)) = preview.configured {
                    present_preview(
                        client,
                        gpu,
                        preview,
                        config,
                        None,
                        w,
                        h,
                        preview.view.has_active_animations(),
                    )?;
                }
            }
            return Ok(());
        }

        preview.closing = false;
        for job in preview.capture_jobs.drain(..) {
            cleanup_capture_job(job, client);
        }
        stash_preview_textures(
            preview_texture_cache,
            &mut preview.textures,
            MAX_PREVIEW_TEXTURE_CACHE,
        );
        preview.refreshed_toplevels.clear();
        for card in &cards {
            if let Some(id) = card.foreign_toplevel_id.as_deref() {
                if let Some(tex) = preview_texture_cache.remove(id) {
                    preview.textures.insert(id.to_string(), tex);
                }
            }
        }
        preview.workspace_index = ws_idx;
        preview.cards = cards;
        preview.card_width = card_width;
        preview.view.open_or_glide(target_x, now);

        if preview.logical_size != (popup_w, popup_h) {
            preview.logical_size = (popup_w, popup_h);
            client.set_layer_size(preview.ids.layer_surface_id, popup_w, popup_h);
            if preview.configured.is_some() {
                preview.configured = Some((popup_w, popup_h));
            }
        }
        sync_preview_margins(preview, client);
        start_preview_captures(preview, client, live_capture);

        if let Some((w, h)) = preview.configured {
            present_preview(
                client,
                gpu,
                preview,
                config,
                None,
                w,
                h,
                preview.view.has_active_animations(),
            )?;
        }
        return Ok(());
    }

    let bar_cfg = config.bar_for_output(bar.output_name.as_deref());
    let (anchor, top_margin, bottom_margin) = match bar_cfg.position {
        BarPosition::Top => (Anchor::LEFT | Anchor::TOP, POPUP_BAR_GAP, 0),
        BarPosition::Bottom => (Anchor::LEFT | Anchor::BOTTOM, 0, POPUP_BAR_GAP),
    };

    let mut view = WorkspacePreviewView::new();
    view.set_animation_style(config.animations.style);
    view.open_or_glide(target_x, now);

    let ids = client
        .create_layer_surface(
            Some(bar.output_id),
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-preview",
            popup_w,
            popup_h,
            anchor,
            0,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface preview: {e}"))?;

    let mut textures = HashMap::new();
    for card in &cards {
        if let Some(id) = card.foreign_toplevel_id.as_deref() {
            if let Some(tex) = preview_texture_cache.remove(id) {
                textures.insert(id.to_string(), tex);
            }
        }
    }

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut preview = PreviewSurface {
        output_id: bar.output_id,
        output_name: bar.output_name.clone(),
        workspace_index: ws_idx,
        bar_position: bar_cfg.position,
        top_margin,
        bottom_margin,
        ids,
        configured: None,
        logical_size: (popup_w, popup_h),
        scale_120: bar.scale_120,
        cards,
        card_width,
        textures,
        refreshed_toplevels: HashSet::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        shm_buffers: Vec::new(),
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        pointer_inside: false,
        frame_pending: false,
        closing: false,
        close_at: None,
        capture_jobs: Vec::new(),
    };
    sync_preview_margins(&preview, client);
    start_preview_captures(&mut preview, client, live_capture);
    *preview_popup = Some(preview);

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_bar_monitor_hover(
    bar_idx: usize,
    hit: Option<HitId>,
    now: Instant,
    config: &ShellConfig,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    dbus: &DbusRuntime,
    next_sample_at: &mut Instant,
    bars: &mut [BarSurface],
    bars_dirty: &mut bool,
) -> Result<(), String> {
    let over_stats = hit.is_some_and(|id| bars[bar_idx].view.is_stats_hit(id));
    if over_stats
        && polkit_modal.is_none()
        && pinentry_modal.is_none()
        && anr_modal.is_none()
        && luks_modal.is_none()
    {
        let was_hovered_pill = monitor_hover.hovered_pill;
        monitor_hover.on_enter_pill();
        if !was_hovered_pill {
            let pinned = monitor_hover.pinned;
            let target_output = Some((bars[bar_idx].output_id, bars[bar_idx].output_name.clone()));
            open_monitor_popup(
                monitor_popup,
                monitor_hover,
                media_popup,
                media_hover,
                control_center,
                audio_popup,
                preview_popup,
                preview_texture_cache,
                tray_menu_popup,
                pending_tray_menu_anchor,
                launcher_popup,
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                collector,
                client,
                gpu,
                config,
                dbus,
                target_output,
                next_sample_at,
                bars,
                bars_dirty,
                pinned,
                now,
            )?;
        }
    } else if monitor_hover.hovered_pill {
        monitor_hover.on_leave_pill(monitor_popup.as_ref().is_some_and(|m| !m.closing), now);
    }
    Ok(())
}

fn popup_horizontal_alignment(
    bar_pos: BarPosition,
    default_anchor: Anchor,
    pill_center_phys: Option<f32>,
    scale: f32,
    output_logical_w: Option<u32>,
    popup_logical_w: u32,
) -> (Anchor, i32, i32) {
    if let (Some(center_phys), Some(output_logical_w)) = (pill_center_phys, output_logical_w) {
        let center_logical = (center_phys / scale).round() as i32;
        let max_left = (output_logical_w as i32 - popup_logical_w as i32 - 12).max(12);
        let left_margin = (center_logical - (popup_logical_w as i32 / 2)).clamp(12, max_left);
        let anchor = match bar_pos {
            BarPosition::Top => Anchor::TOP | Anchor::LEFT,
            BarPosition::Bottom => Anchor::BOTTOM | Anchor::LEFT,
        };
        (anchor, 0, left_margin)
    } else {
        (default_anchor, NOTIF_MARGIN_GAP, 0)
    }
}

fn monitor_popup_horizontal_alignment(
    bar_pos: BarPosition,
    default_anchor: Anchor,
    stats_center_phys: Option<f32>,
    scale: f32,
    output_logical_w: Option<u32>,
) -> (Anchor, i32, i32) {
    popup_horizontal_alignment(
        bar_pos,
        default_anchor,
        stats_center_phys,
        scale,
        output_logical_w,
        BENTO_LOGICAL_W,
    )
}

fn media_popup_horizontal_alignment(
    bar_pos: BarPosition,
    default_anchor: Anchor,
    media_center_phys: Option<f32>,
    scale: f32,
    output_logical_w: Option<u32>,
) -> (Anchor, i32, i32) {
    popup_horizontal_alignment(
        bar_pos,
        default_anchor,
        media_center_phys,
        scale,
        output_logical_w,
        MEDIA_LOGICAL_W,
    )
}

fn audio_popup_horizontal_alignment(
    bar_pos: BarPosition,
    default_anchor: Anchor,
    audio_center_phys: Option<f32>,
    scale: f32,
    output_logical_w: Option<u32>,
) -> (Anchor, i32, i32) {
    popup_horizontal_alignment(
        bar_pos,
        default_anchor,
        audio_center_phys,
        scale,
        output_logical_w,
        AUDIO_POPUP_LOGICAL_W,
    )
}

fn audio_popup_anchor_and_margins(
    config: &ShellConfig,
    output_id: Option<u32>,
    output_name: Option<&str>,
    bars: &[BarSurface],
) -> (BarPosition, i32, i32, Anchor, i32, i32) {
    let (bar_pos, default_anchor, top_margin, bottom_margin) =
        notification_anchor_and_margins(config, output_name);
    let target_bar = output_id
        .and_then(|id| bars.iter().find(|b| b.output_id == id))
        .or_else(|| bars.first());
    let (audio_center_phys, bar_scale, output_logical_w) = match target_bar {
        Some(bar) => (
            bar.view.audio_pill_center_x(),
            effective_scale(&bar.ids, bar.scale_120),
            bar.configured.map(|(w, _)| w),
        ),
        None => (None, 1.0, None),
    };
    let (anchor, right_margin, left_margin) = audio_popup_horizontal_alignment(
        bar_pos,
        default_anchor,
        audio_center_phys,
        bar_scale,
        output_logical_w,
    );
    (bar_pos, top_margin, bottom_margin, anchor, right_margin, left_margin)
}

#[allow(clippy::too_many_arguments)]
fn open_monitor_popup(
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    dbus: &DbusRuntime,
    target_output: Option<(u32, Option<String>)>,
    next_sample_at: &mut Instant,
    bars: &mut [BarSurface],
    bars_dirty: &mut bool,
    pinned: bool,
    now: Instant,
) -> Result<(), String> {
    if polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
    {
        return Ok(());
    }

    if preview_popup.is_some() {
        request_close_preview(
            preview_popup,
            preview_texture_cache,
            client,
            gpu.as_deref_mut(),
            config,
            now,
        )?;
    }
    if media_popup.is_some() {
        close_media_popup(media_popup, media_hover, client);
    }
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );

    let (output_id, output_name) = match target_output {
        Some((id, name)) => (Some(id), name),
        None => (None, None),
    };

    if monitor_popup
        .as_ref()
        .is_some_and(|m| m.output_id != output_id)
    {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    }

    if let Some(monitor) = monitor_popup.as_mut() {
        let was_closing = monitor.closing;
        let pin_changed = monitor_hover.pinned != pinned;
        monitor_hover.grace = None;
        monitor_hover.pinned = pinned;
        monitor.closing = false;
        monitor.view.set_pinned(pinned);
        monitor.view.set_open(true, config.animations.style, now);
        collector.set_full_mode(true);
        if was_closing || pin_changed {
            if let Some((w, h)) = monitor.configured {
                present_monitor(
                    client,
                    gpu,
                    monitor,
                    config,
                    collector,
                    None,
                    w,
                    h,
                    monitor.view.has_active_animations(),
                )?;
            }
        }
        return Ok(());
    }

    let (bar_pos, default_anchor, top_margin, bottom_margin) =
        notification_anchor_and_margins(config, output_name.as_deref());
    let target_bar = output_id
        .and_then(|id| bars.iter().find(|b| b.output_id == id))
        .or_else(|| bars.first());
    let (stats_center_phys, bar_scale, output_logical_w) = match target_bar {
        Some(bar) => (
            bar.view.stats_pill_center_x(),
            effective_scale(&bar.ids, bar.scale_120),
            bar.configured.map(|(w, _)| w),
        ),
        None => (None, 1.0, None),
    };
    let (anchor, right_margin, left_margin) = monitor_popup_horizontal_alignment(
        bar_pos,
        default_anchor,
        stats_center_phys,
        bar_scale,
        output_logical_w,
    );

    let ids = client
        .create_layer_surface(
            output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-monitor",
            BENTO_LOGICAL_W,
            BENTO_LOGICAL_H,
            anchor,
            0,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface monitor: {e}"))?;

    client.set_layer_margins(
        ids.layer_surface_id,
        top_margin,
        right_margin,
        bottom_margin,
        left_margin,
    );

    collector.set_full_mode(true);
    collector.sample(now);
    *next_sample_at = now + Duration::from_millis(stats_interval_ms(config));
    let snap = collector.snapshot();
    for bar in bars.iter_mut() {
        bar.view.set_telemetry(snap.clone());
    }
    *bars_dirty = true;

    let initial_scale_120 = output_id
        .and_then(|id| bars.iter().find(|b| b.output_id == id))
        .map(|b| b.scale_120)
        .unwrap_or(120);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut view = BentoMonitorView::new();
    view.set_pinned(pinned);
    view.set_open(true, config.animations.style, now);
    monitor_hover.grace = None;
    monitor_hover.pinned = pinned;

    *monitor_popup = Some(MonitorSurface {
        output_id,
        ids,
        configured: None,
        scale_120: initial_scale_120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        closing: false,
    });

    log::info!(
        "opened Bento system monitor on output={:?} ({:?}) {}x{} pinned={pinned}",
        output_id,
        output_name,
        BENTO_LOGICAL_W,
        BENTO_LOGICAL_H
    );

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn toggle_monitor_popup(
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    dbus: &DbusRuntime,
    target_output: Option<(u32, Option<String>)>,
    next_sample_at: &mut Instant,
    bars: &mut [BarSurface],
    bars_dirty: &mut bool,
    now: Instant,
) -> Result<(), String> {
    if monitor_popup.as_ref().is_some_and(|m| !m.closing) {
        if monitor_hover.toggle_pin() {
            let monitor = monitor_popup.as_mut().expect("checked");
            monitor.view.set_pinned(monitor_hover.pinned);
            if let Some((w, h)) = monitor.configured {
                present_monitor(
                    client,
                    gpu,
                    monitor,
                    config,
                    collector,
                    None,
                    w,
                    h,
                    monitor.view.has_active_animations(),
                )?;
            }
        } else {
            request_close_monitor(
                monitor_popup,
                monitor_hover,
                collector,
                client,
                gpu,
                config,
                now,
            )?;
        }
        return Ok(());
    }

    open_monitor_popup(
        monitor_popup,
        monitor_hover,
        media_popup,
        media_hover,
        control_center,
        audio_popup,
        preview_popup,
        preview_texture_cache,
        tray_menu_popup,
        pending_tray_menu_anchor,
        launcher_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        collector,
        client,
        gpu,
        config,
        dbus,
        target_output,
        next_sample_at,
        bars,
        bars_dirty,
        true,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_bar_media_hover(
    bar_idx: usize,
    hit: Option<HitId>,
    now: Instant,
    config: &ShellConfig,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    dbus: &DbusRuntime,
    media_state: &MediaState,
    media_art_tex: &MediaArtTextureCache,
    bars: &[BarSurface],
) -> Result<(), String> {
    let over_media = hit.is_some_and(|id| bars[bar_idx].view.is_media_hit(id));
    if over_media
        && polkit_modal.is_none()
        && pinentry_modal.is_none()
        && anr_modal.is_none()
        && luks_modal.is_none()
    {
        let was_hovered_pill = media_hover.hovered_pill;
        media_hover.on_enter_pill();
        if !was_hovered_pill {
            let pinned = media_hover.pinned;
            let target_output = Some((bars[bar_idx].output_id, bars[bar_idx].output_name.clone()));
            open_media_popup(
                media_popup,
                media_hover,
                monitor_popup,
                monitor_hover,
                control_center,
                audio_popup,
                preview_popup,
                preview_texture_cache,
                tray_menu_popup,
                pending_tray_menu_anchor,
                launcher_popup,
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                collector,
                client,
                gpu,
                config,
                dbus,
                media_state,
                media_art_tex,
                target_output,
                bars,
                pinned,
                now,
            )?;
        }
    } else if media_hover.hovered_pill {
        media_hover.on_leave_pill(media_popup.as_ref().is_some_and(|m| !m.closing), now);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_media_popup(
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    dbus: &DbusRuntime,
    media_state: &MediaState,
    media_art_tex: &MediaArtTextureCache,
    target_output: Option<(u32, Option<String>)>,
    bars: &[BarSurface],
    pinned: bool,
    now: Instant,
) -> Result<(), String> {
    if polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
        || media_state.player_name.is_none()
        || media_state.status == PlaybackStatus::Stopped
    {
        return Ok(());
    }

    if preview_popup.is_some() {
        request_close_preview(
            preview_popup,
            preview_texture_cache,
            client,
            gpu.as_deref_mut(),
            config,
            now,
        )?;
    }
    if monitor_popup.is_some() {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    }
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );

    let (output_id, output_name) = match target_output {
        Some((id, name)) => (Some(id), name),
        None => (None, None),
    };

    if media_popup
        .as_ref()
        .is_some_and(|m| m.output_id != output_id)
    {
        close_media_popup(media_popup, media_hover, client);
    }

    if let Some(media) = media_popup.as_mut() {
        let was_closing = media.closing;
        let pin_changed = media_hover.pinned != pinned;
        media_hover.grace = None;
        media_hover.pinned = pinned;
        media.closing = false;
        media.view.set_pinned(pinned);
        media.view.set_open(true, config.animations.style, now);
        if was_closing {
            dbus.send_media(MediaCommand::RefreshPosition);
        }
        if was_closing || pin_changed {
            if let Some((w, h)) = media.configured {
                present_media_popup(
                    client,
                    gpu,
                    media,
                    config,
                    media_state,
                    media_art_tex,
                    now,
                    None,
                    w,
                    h,
                    media.view.has_active_animations(),
                )?;
            }
        }
        return Ok(());
    }

    let (bar_pos, default_anchor, top_margin, bottom_margin) =
        notification_anchor_and_margins(config, output_name.as_deref());
    let target_bar = output_id
        .and_then(|id| bars.iter().find(|b| b.output_id == id))
        .or_else(|| bars.first());
    let (media_center_phys, bar_scale, output_logical_w) = match target_bar {
        Some(bar) => (
            bar.view.media_pill_center_x(),
            effective_scale(&bar.ids, bar.scale_120),
            bar.configured.map(|(w, _)| w),
        ),
        None => (None, 1.0, None),
    };
    let (anchor, right_margin, left_margin) = media_popup_horizontal_alignment(
        bar_pos,
        default_anchor,
        media_center_phys,
        bar_scale,
        output_logical_w,
    );

    let initial_h = MediaPopupView::preferred_logical_height(media_state);
    let ids = client
        .create_layer_surface(
            output_id,
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-shell-media",
            MEDIA_LOGICAL_W,
            initial_h,
            anchor,
            0,
            zwlr_layer_surface_v1::KB_NONE,
        )
        .map_err(|e| format!("create_layer_surface media: {e}"))?;

    client.set_layer_margins(
        ids.layer_surface_id,
        top_margin,
        right_margin,
        bottom_margin,
        left_margin,
    );

    dbus.send_media(MediaCommand::RefreshPosition);

    let initial_scale_120 = output_id
        .and_then(|id| bars.iter().find(|b| b.output_id == id))
        .map(|b| b.scale_120)
        .unwrap_or(120);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let mut view = MediaPopupView::new();
    view.set_pinned(pinned);
    view.set_open(true, config.animations.style, now);
    media_hover.grace = None;
    media_hover.pinned = pinned;

    *media_popup = Some(MediaSurface {
        output_id,
        output_name,
        bar_pos,
        ids,
        configured: None,
        logical_size: (MEDIA_LOGICAL_W, initial_h),
        scale_120: initial_scale_120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        closing: false,
    });

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn toggle_media_popup(
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    dbus: &DbusRuntime,
    media_state: &MediaState,
    media_art_tex: &MediaArtTextureCache,
    target_output: Option<(u32, Option<String>)>,
    bars: &[BarSurface],
    now: Instant,
) -> Result<(), String> {
    if media_popup.as_ref().is_some_and(|m| !m.closing) {
        if media_hover.toggle_pin() {
            let media = media_popup.as_mut().expect("checked");
            media.view.set_pinned(media_hover.pinned);
            if let Some((w, h)) = media.configured {
                present_media_popup(
                    client,
                    gpu,
                    media,
                    config,
                    media_state,
                    media_art_tex,
                    now,
                    None,
                    w,
                    h,
                    media.view.has_active_animations(),
                )?;
            }
        } else {
            request_close_media_popup(
                media_popup,
                media_hover,
                client,
                gpu,
                config,
                media_state,
                media_art_tex,
                now,
            )?;
        }
        return Ok(());
    }

    open_media_popup(
        media_popup,
        media_hover,
        monitor_popup,
        monitor_hover,
        control_center,
        audio_popup,
        preview_popup,
        preview_texture_cache,
        tray_menu_popup,
        pending_tray_menu_anchor,
        launcher_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        collector,
        client,
        gpu,
        config,
        dbus,
        media_state,
        media_art_tex,
        target_output,
        bars,
        true,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn toggle_control_center(
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    dbus: &DbusRuntime,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema: &TemaState,
    bars: &[BarSurface],
    target_output: Option<(u32, Option<String>)>,
    screenshot_delay_secs: u8,
    now: Instant,
) -> Result<(), String> {
    toggle_control_center_with_drawer(
        control_center,
        audio_popup,
        monitor_popup,
        monitor_hover,
        media_popup,
        media_hover,
        preview_popup,
        preview_texture_cache,
        tray_menu_popup,
        pending_tray_menu_anchor,
        launcher_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        collector,
        client,
        gpu,
        config,
        audio,
        dbus,
        dbus_snap,
        tema,
        bars,
        target_output,
        screenshot_delay_secs,
        None,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn toggle_control_center_with_drawer(
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    dbus: &DbusRuntime,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema: &TemaState,
    bars: &[BarSurface],
    target_output: Option<(u32, Option<String>)>,
    screenshot_delay_secs: u8,
    initial_drawer: Option<ControlCenterDrawer>,
    now: Instant,
) -> Result<(), String> {
    if polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
    {
        return Ok(());
    }
    if control_center.as_ref().is_some_and(|cc| !cc.closing) {
        if let Some(drawer) = initial_drawer {
            let cc = control_center.as_mut().expect("checked is_some_and");
            if cc.view.expanded_drawer() != Some(drawer) {
                cc.view.set_expanded(Some(drawer));
                if drawer == ControlCenterDrawer::Drives {
                    dbus.send_storage(StorageCommand::Refresh);
                }
                sync_control_center_height(cc, audio, dbus_snap, client);
                if let Some((w, h)) = cc.configured {
                    present_control_center(
                        client,
                        gpu,
                        cc,
                        config,
                        audio,
                        dbus_snap,
                        tema,
                        None,
                        w,
                        h,
                        cc.view.has_active_animations(),
                    )?;
                }
                return Ok(());
            }
        }
        return request_close_control_center(
            control_center,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            tray_menu_popup,
            launcher_popup,
            audio_popup,
            client,
            gpu,
            config,
            audio,
            dbus,
            dbus_snap,
            tema,
            now,
        );
    }

    close_preview_popup(preview_popup, preview_texture_cache, client);
    if monitor_popup.is_some() {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    }
    if media_popup.is_some() {
        close_media_popup(media_popup, media_hover, client);
    }
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );

    if let Some(cc) = control_center.as_mut() {
        cc.closing = false;
        cc.view.set_screenshot_delay(screenshot_delay_secs);
        if let Some(d) = initial_drawer {
            cc.view.set_expanded(Some(d));
        }
        if initial_drawer == Some(ControlCenterDrawer::Drives) {
            dbus.send_storage(StorageCommand::Refresh);
        }
        cc.view.set_open(true, config.animations.style, now);
        sync_control_center_height(cc, audio, dbus_snap, client);
        if let Some((w, h)) = cc.configured {
            present_control_center(
                client,
                gpu.as_deref_mut(),
                cc,
                config,
                audio,
                dbus_snap,
                tema,
                None,
                w,
                h,
                cc.view.has_active_animations(),
            )?;
        }
        return Ok(());
    }

    dbus.send_system(SystemCommand::RefreshBrightness);
    dbus.send_network(NetworkCommand::Refresh);
    dbus.send_bluetooth(BluetoothCommand::Refresh);
    if initial_drawer == Some(ControlCenterDrawer::Drives) {
        dbus.send_storage(StorageCommand::Refresh);
    }

    let (output_id, output_name) = match target_output {
        Some((id, name)) => (Some(id), name),
        None => (None, None),
    };

    backdrop
        .open(client, output_id)
        .map_err(|e| format!("open control center backdrop: {e}"))?;

    let (bar_position, anchor, top_margin, bottom_margin) =
        notification_anchor_and_margins(config, output_name.as_deref());
    let margin_gap = NOTIF_MARGIN_GAP;

    let mut view = ControlCenterView::new();
    view.set_screenshot_delay(screenshot_delay_secs);
    if let Some(d) = initial_drawer {
        view.set_expanded(Some(d));
    }
    view.set_open(true, config.animations.style, now);
    let initial_h = view.preferred_height(audio, dbus_snap);

    let ids = match client.create_layer_surface(
        output_id,
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-control-center",
        CC_LOGICAL_W,
        initial_h,
        anchor,
        0,
        zwlr_layer_surface_v1::KB_NONE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            close_backdrop_if_unused(
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
            );
            return Err(format!("create_layer_surface control center: {err}"));
        }
    };

    client.set_layer_margins(ids.layer_surface_id, top_margin, margin_gap, bottom_margin, 0);

    let initial_scale_120 = output_id
        .and_then(|id| bars.iter().find(|b| b.output_id == id))
        .map(|b| b.scale_120)
        .unwrap_or(120);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *control_center = Some(ControlCenterSurface {
        output_id,
        output_name: output_name.clone(),
        bar_position,
        ids,
        configured: None,
        logical_h: initial_h,
        scale_120: initial_scale_120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        closing: false,
        dirty: false,
        brightness_last_sent: None,
        brightness_pending_pct: None,
    });

    log::info!(
        "opened Control Center on output={:?} ({:?}) {}x{}",
        output_id,
        output_name,
        CC_LOGICAL_W,
        initial_h
    );

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_audio_popup(
    audio_popup: &mut Option<AudioPopupSurface>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    dbus: &DbusRuntime,
    bars: &[BarSurface],
    target_output: Option<(u32, Option<String>)>,
    now: Instant,
) -> Result<(), String> {
    if polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
    {
        return Ok(());
    }

    let (output_id, output_name) = match target_output {
        Some((id, name)) => (Some(id), name),
        None => (None, None),
    };

    if audio_popup
        .as_ref()
        .is_some_and(|ap| ap.output_id != output_id)
    {
        close_audio_popup(
            audio_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            client,
        );
    }

    if let Some(ap) = audio_popup.as_mut() {
        ap.closing = false;
        ap.view.set_open(true, config.animations.style, now);
        resize_audio_popup(ap, audio, client);
        if let Some((w, h)) = ap.configured {
            present_audio_popup(
                client,
                gpu,
                ap,
                config,
                audio,
                None,
                w,
                h,
                ap.view.has_active_animations(),
            )?;
        }
        return Ok(());
    }

    // Dismiss non-modal popups before opening the backdrop so close_backdrop_if_unused
    // never tears down the newly opened backdrop.
    close_preview_popup(preview_popup, preview_texture_cache, client);
    if monitor_popup.is_some() {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    }
    if media_popup.is_some() {
        close_media_popup(media_popup, media_hover, client);
    }
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );
    close_launcher(
        launcher_popup,
        key_repeat,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        audio_popup,
        client,
    );

    backdrop
        .open(client, output_id)
        .map_err(|e| format!("open audio popup backdrop: {e}"))?;

    let (bar_pos, top_margin, bottom_margin, anchor, right_margin, left_margin) =
        audio_popup_anchor_and_margins(config, output_id, output_name.as_deref(), bars);

    let mut view = AudioPopupView::new();
    view.set_active_tab(AudioPopupTab::Output);
    view.set_open(true, config.animations.style, now);
    let initial_h = view.preferred_logical_height(audio);

    let ids = match client.create_layer_surface(
        output_id,
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-audio",
        AUDIO_POPUP_LOGICAL_W,
        initial_h,
        anchor,
        0,
        zwlr_layer_surface_v1::KB_EXCLUSIVE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            close_backdrop_if_unused(
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
            );
            return Err(format!("create_layer_surface audio popup: {err}"));
        }
    };

    client.set_layer_margins(
        ids.layer_surface_id,
        top_margin,
        right_margin,
        bottom_margin,
        left_margin,
    );

    let initial_scale_120 = output_id
        .and_then(|id| bars.iter().find(|b| b.output_id == id))
        .map(|b| b.scale_120)
        .unwrap_or(120);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *audio_popup = Some(AudioPopupSurface {
        output_id,
        output_name: output_name.clone(),
        bar_pos,
        ids,
        configured: None,
        logical_h: initial_h,
        scale_120: initial_scale_120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        dirty: false,
        closing: false,
    });

    log::info!(
        "opened Audio Popup on output={:?} ({:?}) {}x{}",
        output_id,
        output_name,
        AUDIO_POPUP_LOGICAL_W,
        initial_h
    );

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn toggle_audio_popup(
    audio_popup: &mut Option<AudioPopupSurface>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    audio: &tema_shell::audio::AudioState,
    dbus: &DbusRuntime,
    bars: &[BarSurface],
    target_output: Option<(u32, Option<String>)>,
    now: Instant,
) -> Result<(), String> {
    if polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
    {
        return Ok(());
    }
    if audio_popup.as_ref().is_some_and(|ap| !ap.closing) {
        return request_close_audio_popup(
            audio_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            launcher_popup,
            client,
            gpu,
            config,
            audio,
            now,
        );
    }

    open_audio_popup(
        audio_popup,
        monitor_popup,
        monitor_hover,
        media_popup,
        media_hover,
        control_center,
        preview_popup,
        preview_texture_cache,
        tray_menu_popup,
        pending_tray_menu_anchor,
        launcher_popup,
        key_repeat,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        collector,
        client,
        gpu,
        config,
        audio,
        dbus,
        bars,
        target_output,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn present_tray_menu(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    menu: &mut TrayMenuSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    request_frame: bool,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&menu.ids, menu.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            menu.ids.surface_id,
            &mut menu.swapchain,
            &mut menu.swapchain_generation,
            &mut menu.targets,
            phys_w,
            phys_h,
        )?
        else {
            return Ok(());
        };

        let target = menu.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        menu.view.build_and_render(
            config,
            &menu.items,
            phys_w as f32,
            phys_h as f32,
            scale,
            &mut gpu.renderer,
            &mut gpu.text,
        );
        gpu.renderer.end_frame();

        if request_frame && !menu.frame_pending {
            client.request_frame(menu.ids.surface_id);
            menu.frame_pending = true;
        }

        let wl_buffer_id = menu.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &menu.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if request_frame && !menu.frame_pending {
            client.request_frame(menu.ids.surface_id);
            menu.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &menu.ids,
                serial,
                logical_w,
                logical_h,
                menu.scale_120,
                config.theme.surface,
            )
            .map_err(|e| format!("present solid tray menu: {e}"))?;
        menu.shm_buffers.push(buf);
    }

    Ok(())
}

fn tray_menu_margins(
    bar_position: BarPosition,
    _bar_height: u32,
    bar_width: u32,
    slot_center_x: f32,
    popup_w: u32,
) -> (Anchor, i32, i32, i32) {
    let (anchor, top_margin, bottom_margin) = match bar_position {
        BarPosition::Top => (Anchor::LEFT | Anchor::TOP, POPUP_BAR_GAP, 0),
        BarPosition::Bottom => (Anchor::LEFT | Anchor::BOTTOM, 0, POPUP_BAR_GAP),
    };
    let edge_pad = 8.0_f32;
    let bar_w = bar_width.max(popup_w) as f32;
    let max_x = (bar_w - popup_w as f32 - edge_pad).max(0.0);
    let min_x = edge_pad.min(max_x);
    let left_margin = (slot_center_x - popup_w as f32 * 0.5)
        .clamp(min_x, max_x)
        .round() as i32;
    (anchor, top_margin, bottom_margin, left_margin)
}

fn apply_tray_menu_margins(menu: &TrayMenuSurface, client: &mut WaylandClient) {
    let (_, top_margin, bottom_margin, left_margin) = tray_menu_margins(
        menu.bar_position,
        menu.bar_height,
        menu.bar_width,
        menu.slot_center_x,
        menu.logical_size.0,
    );
    client.set_layer_margins(menu.ids.layer_surface_id, top_margin, 0, bottom_margin, left_margin);
}

#[allow(clippy::too_many_arguments)]
fn sync_open_tray_menu(
    open_menu: Option<OpenTrayMenu>,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_anchor: &mut Option<TrayMenuAnchor>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    launcher_popup: &Option<LauncherSurface>,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    config: &ShellConfig,
    bars: &[BarSurface],
    dbus: &DbusRuntime,
    now: Instant,
) -> Result<(), String> {
    if polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
    {
        return Ok(());
    }
    let Some(open_menu) = open_menu else {
        return request_close_tray_menu(
            tray_menu_popup,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            launcher_popup,
            audio_popup,
            client,
            gpu,
            config,
            dbus,
            pending_anchor,
            false,
            now,
        );
    };

    if let Some(menu) = tray_menu_popup.as_mut() {
        if menu.bus_name == open_menu.bus_name && menu.menu_path == open_menu.menu_path {
            menu.closing = false;
            menu.view.set_open(true, config.animations.style, now);
            menu.items = open_menu.items;
            let (popup_w, popup_h) = TrayMenuView::preferred_size(&menu.items);
            if menu.logical_size != (popup_w, popup_h) {
                menu.logical_size = (popup_w, popup_h);
                client.set_layer_size(menu.ids.layer_surface_id, popup_w, popup_h);
                if menu.configured.is_some() {
                    menu.configured = Some((popup_w, popup_h));
                }
                apply_tray_menu_margins(menu, client);
            }
            if let Some((w, h)) = menu.configured {
                present_tray_menu(
                    client,
                    gpu.as_deref_mut(),
                    menu,
                    config,
                    None,
                    w,
                    h,
                    menu.view.has_active_animations(),
                )?;
            }
            return Ok(());
        }
    }

    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        &mut None,
        false,
    );
    close_preview_popup(preview_popup, preview_texture_cache, client);
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    if monitor_popup.is_some() {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    }
    if media_popup.is_some() {
        close_media_popup(media_popup, media_hover, client);
    }

    let anchor = pending_anchor
        .take()
        .filter(|a| a.bus_name == open_menu.bus_name && a.menu_path == open_menu.menu_path)
        .or_else(|| {
            bars.first().map(|bar| {
                let bar_cfg = config.bar_for_output(bar.output_name.as_deref());
                let bar_w = bar.configured.map(|(w, _)| w).unwrap_or(1280);
                TrayMenuAnchor {
                    output_id: bar.output_id,
                    output_name: bar.output_name.clone(),
                    bar_position: bar_cfg.position,
                    bar_height: bar_cfg.height,
                    bar_width: bar_w,
                    slot_center_x: 16.0,
                    bus_name: open_menu.bus_name.clone(),
                    menu_path: open_menu.menu_path.clone(),
                }
            })
        });
    let Some(anchor) = anchor else {
        return Ok(());
    };

    backdrop
        .open(client, Some(anchor.output_id))
        .map_err(|e| format!("open tray menu backdrop: {e}"))?;

    let (popup_w, popup_h) = TrayMenuView::preferred_size(&open_menu.items);
    let (anchor_flags, top_margin, bottom_margin, left_margin) = tray_menu_margins(
        anchor.bar_position,
        anchor.bar_height,
        anchor.bar_width,
        anchor.slot_center_x,
        popup_w,
    );

    let ids = match client.create_layer_surface(
        Some(anchor.output_id),
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-tray-menu",
        popup_w,
        popup_h,
        anchor_flags,
        0,
        zwlr_layer_surface_v1::KB_NONE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            close_backdrop_if_unused(
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
            );
            return Err(format!("create_layer_surface tray menu: {err}"));
        }
    };

    client.set_layer_margins(ids.layer_surface_id, top_margin, 0, bottom_margin, left_margin);

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    let scale_120 = bars
        .iter()
        .find(|b| b.output_id == anchor.output_id)
        .map(|b| b.scale_120)
        .unwrap_or(120);
    let mut view = TrayMenuView::new();
    view.set_open(true, config.animations.style, now);

    *tray_menu_popup = Some(TrayMenuSurface {
        output_id: anchor.output_id,
        output_name: anchor.output_name,
        bus_name: open_menu.bus_name,
        menu_path: open_menu.menu_path,
        bar_position: anchor.bar_position,
        bar_height: anchor.bar_height,
        bar_width: anchor.bar_width,
        slot_center_x: anchor.slot_center_x,
        ids,
        configured: None,
        logical_size: (popup_w, popup_h),
        scale_120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view,
        items: open_menu.items,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        closing: false,
    });

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reload_config(
    config_path: &Path,
    config: &mut ShellConfig,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    bars: &mut [BarSurface],
    wallpapers: &mut [WallpaperSurface],
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    launcher_popup: &mut Option<LauncherSurface>,
    launcher_icons: &mut LauncherIconCache,
    desktop_entries: &[DesktopEntry],
    frecency: &FrecencyStore,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    backdrop: &mut PopupBackdrop,
    dbus: &DbusRuntime,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    tray_icon_textures: &HashMap<String, GlesTexture>,
    media_art_tex: &MediaArtTextureCache,
    notif_surface: &mut Option<NotificationSurface>,
    notif_hover_pause: &mut NotifHoverPause,
    audio: &AudioBackend,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema: &TemaState,
) -> Result<bool, String> {
    match config::load_from_path(config_path) {
        Ok(new_config) => {
            log::info!("reloaded config from {}", config_path.display());
            *config = new_config;
            dbus.send_notification(NotificationCommand::SetPolicy(NotificationPolicy::from(
                &config.notifications,
            )));
            if !config.notifications.pause_on_hover && notif_hover_pause.is_paused() {
                notif_hover_pause.resume(&dbus_snap.notifications.active, Instant::now());
            }
            if let Some(gpu) = gpu.as_deref_mut() {
                gpu.wallpaper =
                    WallpaperRenderer::from_config(&config.wallpaper, &mut gpu.renderer);
            }
            for wp in wallpapers.iter_mut() {
                if let Some((w, h)) = wp.configured {
                    present_wallpaper(client, gpu.as_deref_mut(), wp, config, None, w, h)?;
                }
            }
            for bar in bars.iter_mut() {
                let bar_cfg = config.bar_for_output(bar.output_name.as_deref());
                let anchor = bar_anchor(bar_cfg.position);
                client.update_layer_surface_bar(
                    &bar.ids,
                    anchor,
                    bar_cfg.height,
                    bar_cfg.height as i32,
                );
                if let Some((w, _)) = bar.configured {
                    let new_h = bar_cfg.height.max(1);
                    bar.configured = Some((w, new_h));
                    present_bar(
                        client,
                        gpu.as_deref_mut(),
                        bar,
                        config,
                        tema,
                        tray_icon_textures,
                        media_art_tex,
                        None,
                        w,
                        new_h,
                        bar.view.has_active_animations(),
                    )?;
                }
            }
            let (preview_enabled, _, card_width) = workspaces_preview_settings(config);
            if !preview_enabled {
                close_preview_popup(preview_popup, preview_texture_cache, client);
            } else if let Some(preview) = preview_popup.as_mut() {
                let bar_cfg = config.bar_for_output(preview.output_name.as_deref());
                if bar_cfg.position != preview.bar_position {
                    close_preview_popup(preview_popup, preview_texture_cache, client);
                } else {
                    match bar_cfg.position {
                        BarPosition::Top => {
                            preview.top_margin = POPUP_BAR_GAP;
                            preview.bottom_margin = 0;
                        }
                        BarPosition::Bottom => {
                            preview.top_margin = 0;
                            preview.bottom_margin = POPUP_BAR_GAP;
                        }
                    }
                    preview.card_width = card_width;
                    preview.view.set_animation_style(config.animations.style);
                    let (popup_w, popup_h) =
                        WorkspacePreviewView::preferred_size_for_cards(&preview.cards, card_width);
                    if preview.logical_size != (popup_w, popup_h) {
                        preview.logical_size = (popup_w, popup_h);
                        client.set_layer_size(preview.ids.layer_surface_id, popup_w, popup_h);
                        if preview.configured.is_some() {
                            preview.configured = Some((popup_w, popup_h));
                        }
                    }
                    sync_preview_margins(preview, client);
                    if let Some((w, h)) = preview.configured {
                        present_preview(
                            client,
                            gpu.as_deref_mut(),
                            preview,
                            config,
                            None,
                            w,
                            h,
                            preview.view.has_active_animations(),
                        )?;
                    }
                }
            }
            if let Some(menu) = tray_menu_popup.as_mut() {
                let bar_cfg = config.bar_for_output(menu.output_name.as_deref());
                if bar_cfg.position != menu.bar_position {
                    close_tray_menu_popup(
                        tray_menu_popup,
                        backdrop,
                        polkit_modal,
                        pinentry_modal,
                        anr_modal,
                        luks_modal,
                        control_center,
                        launcher_popup,
                        audio_popup,
                        client,
                        dbus,
                        pending_tray_menu_anchor,
                        true,
                    );
                } else {
                    menu.bar_height = bar_cfg.height;
                    apply_tray_menu_margins(menu, client);
                    if let Some((w, h)) = menu.configured {
                        present_tray_menu(
                            client,
                            gpu.as_deref_mut(),
                            menu,
                            config,
                            None,
                            w,
                            h,
                            menu.view.has_active_animations(),
                        )?;
                    }
                }
            }
            sync_notification_surface(
                notif_surface,
                &dbus_snap.notifications,
                config,
                bars,
                tema,
                notif_hover_pause,
                client,
                gpu.as_deref_mut(),
                Instant::now(),
            )?;
            if let Some(cc) = control_center.as_mut() {
                let (bar_position, _, top_margin, bottom_margin) =
                    notification_anchor_and_margins(config, cc.output_name.as_deref());
                if bar_position != cc.bar_position {
                    close_control_center(
                        control_center,
                        backdrop,
                        polkit_modal,
                        pinentry_modal,
                        anr_modal,
                        luks_modal,
                        tray_menu_popup,
                        launcher_popup,
                        audio_popup,
                        client,
                        dbus,
                    );
                } else {
                    client.set_layer_margins(
                        cc.ids.layer_surface_id,
                        top_margin,
                        NOTIF_MARGIN_GAP,
                        bottom_margin,
                        0,
                    );
                    if let Some((w, h)) = cc.configured {
                        let audio_state = audio.state();
                        present_control_center(
                            client,
                            gpu.as_deref_mut(),
                            cc,
                            config,
                            &audio_state,
                            dbus_snap,
                            tema,
                            None,
                            w,
                            h,
                            cc.view.has_active_animations(),
                        )?;
                    }
                }
            }
            if let Some(ap) = audio_popup.as_mut() {
                let (bar_pos, top_margin, bottom_margin, _anchor, right_margin, left_margin) =
                    audio_popup_anchor_and_margins(
                        config,
                        ap.output_id,
                        ap.output_name.as_deref(),
                        bars,
                    );
                if bar_pos != ap.bar_pos {
                    close_audio_popup(
                        audio_popup,
                        backdrop,
                        polkit_modal,
                        pinentry_modal,
                        anr_modal,
                        luks_modal,
                        control_center,
                        tray_menu_popup,
                        launcher_popup,
                        client,
                    );
                } else {
                    client.set_layer_margins(
                        ap.ids.layer_surface_id,
                        top_margin,
                        right_margin,
                        bottom_margin,
                        left_margin,
                    );
                    let audio_state = audio.state();
                    if !ap.closing {
                        resize_audio_popup(ap, &audio_state, client);
                    }
                    if let Some((w, h)) = ap.configured {
                        present_audio_popup(
                            client,
                            gpu.as_deref_mut(),
                            ap,
                            config,
                            &audio_state,
                            None,
                            w,
                            h,
                            ap.view.has_active_animations(),
                        )?;
                    }
                }
            }
            if let Some(media) = media_popup.as_mut() {
                let (bar_pos, default_anchor, top_margin, bottom_margin) =
                    notification_anchor_and_margins(config, media.output_name.as_deref());
                if bar_pos != media.bar_pos {
                    close_media_popup(media_popup, media_hover, client);
                } else {
                    let target_bar = media
                        .output_id
                        .and_then(|id| bars.iter().find(|b| b.output_id == id))
                        .or_else(|| bars.first());
                    let (media_center_phys, bar_scale, output_logical_w) = match target_bar {
                        Some(bar) => (
                            bar.view.media_pill_center_x(),
                            effective_scale(&bar.ids, bar.scale_120),
                            bar.configured.map(|(w, _)| w),
                        ),
                        None => (None, 1.0, None),
                    };
                    let (_anchor, right_margin, left_margin) = media_popup_horizontal_alignment(
                        bar_pos,
                        default_anchor,
                        media_center_phys,
                        bar_scale,
                        output_logical_w,
                    );
                    client.set_layer_margins(
                        media.ids.layer_surface_id,
                        top_margin,
                        right_margin,
                        bottom_margin,
                        left_margin,
                    );
                    if let Some((w, h)) = media.configured {
                        present_media_popup(
                            client,
                            gpu.as_deref_mut(),
                            media,
                            config,
                            &dbus_snap.media,
                            media_art_tex,
                            Instant::now(),
                            None,
                            w,
                            h,
                            media.view.has_active_animations(),
                        )?;
                    }
                }
            }
            if let Some(launcher) = launcher_popup.as_mut().filter(|l| !l.view.is_closing()) {
                let new_size = launcher_logical_size(config.launcher.layout);
                launcher
                    .state
                    .set_layout(config.launcher.layout, config.launcher.max_results);
                let ctx = QueryContext {
                    entries: desktop_entries,
                    windows: &tema.windows,
                    workspaces: &tema.workspaces,
                    frecency,
                    show_actions: config.launcher.show_actions,
                    now_unix_secs: unix_now_secs(),
                };
                launcher.state.refresh(&ctx);
                if launcher.logical_size != new_size {
                    launcher.logical_size = new_size;
                    client.set_layer_size(launcher.ids.layer_surface_id, new_size.0, new_size.1);
                    if launcher.configured.is_some() {
                        launcher.configured = Some(new_size);
                    }
                }
                if let Some((w, h)) = launcher.configured {
                    let active = launcher.view.tick(Instant::now());
                    present_launcher(
                        client,
                        gpu.as_deref_mut(),
                        launcher,
                        config,
                        launcher_icons,
                        None,
                        w,
                        h,
                        active,
                    )?;
                }
            }
            Ok(true)
        }
        Err(err) => {
            log::error!("config reload error (keeping previous config): {err}");
            Ok(false)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_launcher(
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    window_inspector: &mut Option<WindowInspectorSurface>,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &Option<PolkitModalSurface>,
    pinentry_modal: &Option<PinentryModalSurface>,
    anr_modal: &Option<AnrModalSurface>,
    luks_modal: &Option<LuksModalSurface>,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    config: &ShellConfig,
    dbus: &DbusRuntime,
    tema: &TemaState,
    bars: &[BarSurface],
    desktop_entries: &[DesktopEntry],
    frecency: &FrecencyStore,
    mode: LauncherMode,
    now: Instant,
) -> Result<(), String> {
    if polkit_modal.is_some()
        || pinentry_modal.is_some()
        || anr_modal.is_some()
        || luks_modal.is_some()
    {
        return Ok(());
    }

    if launcher_popup.is_some() {
        close_launcher(
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            audio_popup,
            client,
        );
    }

    // Dismiss non-modal popups before opening the backdrop so close_backdrop_if_unused
    // never tears down the newly opened backdrop.
    close_preview_popup(preview_popup, preview_texture_cache, client);
    if monitor_popup.is_some() {
        close_monitor_popup(monitor_popup, monitor_hover, collector, client);
    }
    if media_popup.is_some() {
        close_media_popup(media_popup, media_hover, client);
    }
    if screenshot_overlay.is_some() {
        cleanup_screenshot_overlay(screenshot_overlay, client);
    }
    if window_inspector.is_some() {
        cleanup_window_inspector(window_inspector, client);
    }
    close_control_center(
        control_center,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        tray_menu_popup,
        launcher_popup,
        audio_popup,
        client,
        dbus,
    );
    close_audio_popup(
        audio_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        launcher_popup,
        client,
    );
    close_tray_menu_popup(
        tray_menu_popup,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        launcher_popup,
        audio_popup,
        client,
        dbus,
        pending_tray_menu_anchor,
        true,
    );

    let focused_output_id = tema
        .focused_window
        .as_ref()
        .and_then(|w| w.output.as_deref())
        .and_then(|name| {
            client
                .outputs()
                .iter()
                .find(|o| o.name.as_deref() == Some(name))
                .map(|o| o.wl_output_id)
        });
    let output_id = focused_output_id
        .or_else(|| bars.first().map(|b| b.output_id))
        .or_else(|| client.outputs().first().map(|o| o.wl_output_id));

    backdrop
        .open(client, output_id)
        .map_err(|e| format!("open launcher backdrop: {e}"))?;

    let (w, h) = launcher_logical_size(config.launcher.layout);
    let ids = match client.create_layer_surface(
        output_id,
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-launcher",
        w,
        h,
        Anchor::empty(),
        0,
        zwlr_layer_surface_v1::KB_EXCLUSIVE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            close_backdrop_if_unused(
                backdrop,
                polkit_modal,
                pinentry_modal,
                anr_modal,
                luks_modal,
                control_center,
                tray_menu_popup,
                launcher_popup,
                audio_popup,
                client,
            );
            return Err(format!("create_layer_surface launcher: {err}"));
        }
    };

    let initial_scale_120 = resolved_output_scale_120(output_id, None, bars, tema, client);
    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();

    let visible_rows = layout_visible_cap(config.launcher.layout, config.launcher.max_results);
    let mut state = LauncherState::new(mode, visible_rows);
    state.set_layout(config.launcher.layout, config.launcher.max_results);
    let ctx = QueryContext {
        entries: desktop_entries,
        windows: &tema.windows,
        workspaces: &tema.workspaces,
        frecency,
        show_actions: config.launcher.show_actions,
        now_unix_secs: unix_now_secs(),
    };
    state.refresh(&ctx);

    let mut view = LauncherView::new();
    view.start_open(config.animations.style, now);

    *launcher_popup = Some(LauncherSurface {
        ids,
        output_id,
        logical_size: (w, h),
        scale_120: initial_scale_120,
        configured: None,
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        shm_buffers: Vec::new(),
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
        frame_pending: false,
        state,
        view,
    });

    log::info!("opened launcher mode={mode:?} output={output_id:?} {w}x{h}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_reload_config(
    config_path: &Path,
    config: &mut ShellConfig,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    bars: &mut [BarSurface],
    wallpapers: &mut [WallpaperSurface],
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    monitor_popup: &mut Option<MonitorSurface>,
    launcher_popup: &mut Option<LauncherSurface>,
    launcher_icons: &mut LauncherIconCache,
    desktop_entries: &[DesktopEntry],
    frecency: &FrecencyStore,
    polkit_modal: &mut Option<PolkitModalSurface>,
    pinentry_modal: &mut Option<PinentryModalSurface>,
    anr_modal: &mut Option<AnrModalSurface>,
    luks_modal: &mut Option<LuksModalSurface>,
    backdrop: &mut PopupBackdrop,
    dbus: &DbusRuntime,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    tray_icon_textures: &HashMap<String, GlesTexture>,
    media_art_tex: &MediaArtTextureCache,
    notif_surface: &mut Option<NotificationSurface>,
    notif_hover_pause: &mut NotifHoverPause,
    audio: &AudioBackend,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema: &TemaState,
    collector: &TelemetryCollector,
    next_clock_tick: &mut Instant,
    next_sample_at: &mut Instant,
    bars_dirty: &mut bool,
    device_rule_engine: &mut DeviceRuleEngine,
) -> Result<(), String> {
    if reload_config(
        config_path,
        config,
        client,
        gpu.as_deref_mut(),
        bars,
        wallpapers,
        preview_popup,
        preview_texture_cache,
        tray_menu_popup,
        control_center,
        audio_popup,
        media_popup,
        media_hover,
        launcher_popup,
        launcher_icons,
        desktop_entries,
        frecency,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        backdrop,
        dbus,
        pending_tray_menu_anchor,
        tray_icon_textures,
        media_art_tex,
        notif_surface,
        notif_hover_pause,
        audio,
        dbus_snap,
        tema,
    )? {
        device_rule_engine.clear();
        let now = Instant::now();
        *next_clock_tick =
            now + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(config)));
        *next_sample_at = now + Duration::from_millis(stats_interval_ms(config));
        if let Some(monitor) = monitor_popup.as_mut() {
            if let Some((w, h)) = monitor.configured {
                present_monitor(
                    client,
                    gpu.as_deref_mut(),
                    monitor,
                    config,
                    collector,
                    None,
                    w,
                    h,
                    monitor.view.has_active_animations(),
                )?;
            }
        }
        if let Some(modal) = polkit_modal.as_mut() {
            if let Some((w, h)) = modal.configured {
                present_polkit_modal(
                    client,
                    gpu.as_deref_mut(),
                    modal,
                    config,
                    None,
                    w,
                    h,
                    modal.view.is_animating() || modal.password.is_animating(),
                )?;
            }
        }
        if let Some(modal) = pinentry_modal.as_mut() {
            if let Some((w, h)) = modal.configured {
                present_pinentry_modal(
                    client,
                    gpu.as_deref_mut(),
                    modal,
                    config,
                    None,
                    w,
                    h,
                    modal.view.is_animating() || modal.state.is_animating(),
                )?;
            }
        }
        if let Some(modal) = anr_modal.as_mut() {
            if let Some((w, h)) = modal.configured {
                present_anr_modal(
                    client,
                    gpu.as_deref_mut(),
                    modal,
                    config,
                    None,
                    w,
                    h,
                    modal.view.is_animating(),
                )?;
            }
        }
        if let Some(modal) = luks_modal.as_mut() {
            if let Some((w, h)) = modal.configured {
                present_luks_modal(
                    client,
                    gpu,
                    modal,
                    config,
                    None,
                    w,
                    h,
                    modal.view.is_animating() || modal.password.is_animating(),
                )?;
            }
        }
        *bars_dirty = false;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_launcher_activation(
    item: LauncherItem,
    action_idx: Option<usize>,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &mut Option<PolkitModalSurface>,
    pinentry_modal: &mut Option<PinentryModalSurface>,
    anr_modal: &mut Option<AnrModalSurface>,
    luks_modal: &mut Option<LuksModalSurface>,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    notif_surface: &mut Option<NotificationSurface>,
    notif_hover_pause: &mut NotifHoverPause,
    pending_screenshot: &mut Option<PendingScreenshot>,
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    screenshot_countdown: &mut Option<ScreenshotCountdownSurface>,
    screenshot_feedback: &mut Option<ScreenshotFeedbackSurface>,
    config_path: &Path,
    config: &mut ShellConfig,
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    bars: &mut [BarSurface],
    wallpapers: &mut [WallpaperSurface],
    collector: &mut TelemetryCollector,
    audio: &AudioBackend,
    dbus: &DbusRuntime,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema_ipc: &TemaIpcClient,
    tray_icon_textures: &HashMap<String, GlesTexture>,
    media_art_tex: &MediaArtTextureCache,
    desktop_entries: &[DesktopEntry],
    frecency: &mut FrecencyStore,
    launcher_icons: &mut LauncherIconCache,
    next_clock_tick: &mut Instant,
    next_sample_at: &mut Instant,
    bars_dirty: &mut bool,
    device_rule_engine: &mut DeviceRuleEngine,
    screenshot_delay_secs: u8,
) -> Result<(), String> {
    if let LauncherItemKind::ShellRun { command } = &item.kind {
        if command.trim().is_empty() {
            return Ok(());
        }
    }

    let launcher_output_id = launcher_popup.as_ref().and_then(|l| l.output_id);
    close_launcher(
        launcher_popup,
        key_repeat,
        backdrop,
        polkit_modal,
        pinentry_modal,
        anr_modal,
        luks_modal,
        control_center,
        tray_menu_popup,
        audio_popup,
        client,
    );
    let _ = client.flush();

    if matches!(item.kind, LauncherItemKind::App { .. } | LauncherItemKind::Action(_)) {
        frecency.record_use(&item.id, unix_now_secs());
    }

    let target_output = launcher_output_id
        .and_then(|id| {
            bars.iter()
                .find(|b| b.output_id == id)
                .map(|b| (b.output_id, b.output_name.clone()))
                .or_else(|| {
                    client
                        .outputs()
                        .iter()
                        .find(|o| o.wl_output_id == id)
                        .map(|o| (o.wl_output_id, o.name.clone()))
                })
        })
        .or_else(|| bars.first().map(|b| (b.output_id, b.output_name.clone())))
        .or_else(|| {
            client
                .outputs()
                .first()
                .map(|o| (o.wl_output_id, o.name.clone()))
        });

    match item.kind {
        LauncherItemKind::App { desktop_id, .. } => {
            if let Some(entry) = desktop_entries.iter().find(|e| e.id == desktop_id) {
                let action_exec = match action_idx {
                    Some(idx) => {
                        let Some(act) = entry.actions.get(idx) else {
                            log::warn!("desktop action {idx} missing for {desktop_id}");
                            return Ok(());
                        };
                        Some(act.exec.as_str())
                    }
                    None => None,
                };
                if let Err(err) = desktop::spawn_desktop_entry(
                    entry,
                    action_exec,
                    config.launcher.terminal.as_deref(),
                ) {
                    log::warn!("failed to launch desktop entry {desktop_id}: {err}");
                }
            } else {
                log::warn!("desktop entry not found for activation: {desktop_id}");
            }
        }
        LauncherItemKind::Window { window_id, .. } => {
            if let Err(err) = tema_ipc.focus_window(window_id) {
                log::warn!("focus_window({window_id}) failed: {err}");
            }
        }
        LauncherItemKind::Calc(res) => {
            calc::copy_text_to_clipboard(&res.formatted);
        }
        LauncherItemKind::ShellRun { command } => {
            if let Err(err) = desktop::spawn_shell_command(&command) {
                log::warn!("failed to spawn shell command: {err}");
            }
        }
        LauncherItemKind::Action(kind) => match kind {
            ShellActionKind::Power(PowerAction::Lock) => {
                spawn_lock_screen();
            }
            ShellActionKind::Power(other) => {
                dbus.send_system(SystemCommand::Power(other));
            }
            ShellActionKind::ToggleNightLight => {
                if let Err(err) = tema_ipc.toggle_night_light() {
                    log::warn!("toggle_night_light failed: {err}");
                }
            }
            ShellActionKind::ToggleDnd => {
                dbus.send_notification(NotificationCommand::ToggleDnd);
            }
            ShellActionKind::Screenshot(mode) => {
                if screenshot_overlay.is_some() {
                    cleanup_screenshot_overlay(screenshot_overlay, client);
                }
                if screenshot_countdown.is_some() {
                    cleanup_screenshot_countdown(screenshot_countdown, client);
                }
                if screenshot_feedback.is_some() {
                    cleanup_screenshot_feedback(screenshot_feedback, client);
                }
                let _ = client.flush();
                let output_id = resolve_screenshot_output_id(launcher_output_id, bars, client);
                let act_now = Instant::now();
                let delay = screenshot_initial_delay(mode, 0, true);
                *pending_screenshot = Some(PendingScreenshot {
                    mode,
                    output_id,
                    run_at: act_now + delay,
                    delay_secs: 0,
                    target_toplevel_id: None,
                    crop: None,
                    feedback_source_rect: None,
                });
                sync_screenshot_countdown(
                    screenshot_countdown,
                    pending_screenshot.as_ref(),
                    client,
                    gpu,
                    config,
                    bars,
                    tema_ipc.state(),
                    act_now,
                )?;
            }
            ShellActionKind::ToggleControlCenter => {
                let audio_state = audio.state();
                toggle_control_center(
                    control_center,
                    audio_popup,
                    monitor_popup,
                    monitor_hover,
                    media_popup,
                    media_hover,
                    preview_popup,
                    preview_texture_cache,
                    tray_menu_popup,
                    pending_tray_menu_anchor,
                    launcher_popup,
                    backdrop,
                    polkit_modal,
                    pinentry_modal,
                    anr_modal,
                    luks_modal,
                    collector,
                    client,
                    gpu,
                    config,
                    &audio_state,
                    dbus,
                    dbus_snap,
                    tema_ipc.state(),
                    bars,
                    target_output,
                    screenshot_delay_secs,
                    Instant::now(),
                )?;
            }
            ShellActionKind::ToggleStats => {
                toggle_monitor_popup(
                    monitor_popup,
                    monitor_hover,
                    media_popup,
                    media_hover,
                    control_center,
                    audio_popup,
                    preview_popup,
                    preview_texture_cache,
                    tray_menu_popup,
                    pending_tray_menu_anchor,
                    launcher_popup,
                    backdrop,
                    polkit_modal,
                    pinentry_modal,
                    anr_modal,
                    luks_modal,
                    collector,
                    client,
                    gpu,
                    config,
                    dbus,
                    target_output,
                    next_sample_at,
                    bars,
                    bars_dirty,
                    Instant::now(),
                )?;
            }
            ShellActionKind::ReloadConfig => {
                apply_reload_config(
                    config_path,
                    config,
                    client,
                    gpu,
                    bars,
                    wallpapers,
                    preview_popup,
                    preview_texture_cache,
                    tray_menu_popup,
                    control_center,
                    audio_popup,
                    media_popup,
                    media_hover,
                    monitor_popup,
                    launcher_popup,
                    launcher_icons,
                    desktop_entries,
                    frecency,
                    polkit_modal,
                    pinentry_modal,
                    anr_modal,
                    luks_modal,
                    backdrop,
                    dbus,
                    pending_tray_menu_anchor,
                    tray_icon_textures,
                    media_art_tex,
                    notif_surface,
                    notif_hover_pause,
                    audio,
                    dbus_snap,
                    tema_ipc.state(),
                    collector,
                    next_clock_tick,
                    next_sample_at,
                    bars_dirty,
                    device_rule_engine,
                )?;
            }
        },
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_launcher_key_dispatch(
    keysym: u32,
    utf8: &str,
    modifiers: KeyModifiers,
    launcher_popup: &mut Option<LauncherSurface>,
    key_repeat: &mut KeyRepeatState,
    backdrop: &mut PopupBackdrop,
    polkit_modal: &mut Option<PolkitModalSurface>,
    pinentry_modal: &mut Option<PinentryModalSurface>,
    anr_modal: &mut Option<AnrModalSurface>,
    luks_modal: &mut Option<LuksModalSurface>,
    control_center: &mut Option<ControlCenterSurface>,
    audio_popup: &mut Option<AudioPopupSurface>,
    tray_menu_popup: &mut Option<TrayMenuSurface>,
    pending_tray_menu_anchor: &mut Option<TrayMenuAnchor>,
    monitor_popup: &mut Option<MonitorSurface>,
    monitor_hover: &mut MonitorHoverState,
    media_popup: &mut Option<MediaSurface>,
    media_hover: &mut MonitorHoverState,
    preview_popup: &mut Option<PreviewSurface>,
    preview_texture_cache: &mut HashMap<String, Rc<GlesTexture>>,
    notif_surface: &mut Option<NotificationSurface>,
    notif_hover_pause: &mut NotifHoverPause,
    pending_screenshot: &mut Option<PendingScreenshot>,
    screenshot_overlay: &mut Option<ScreenshotOverlaySurface>,
    screenshot_countdown: &mut Option<ScreenshotCountdownSurface>,
    screenshot_feedback: &mut Option<ScreenshotFeedbackSurface>,
    config_path: &Path,
    config: &mut ShellConfig,
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    bars: &mut [BarSurface],
    wallpapers: &mut [WallpaperSurface],
    collector: &mut TelemetryCollector,
    audio: &AudioBackend,
    dbus: &DbusRuntime,
    dbus_snap: &tema_shell::dbus::DbusSnapshot,
    tema_ipc: &TemaIpcClient,
    tray_icon_textures: &HashMap<String, GlesTexture>,
    media_art_tex: &MediaArtTextureCache,
    desktop_entries: &[DesktopEntry],
    frecency: &mut FrecencyStore,
    launcher_icons: &mut LauncherIconCache,
    next_clock_tick: &mut Instant,
    next_sample_at: &mut Instant,
    bars_dirty: &mut bool,
    device_rule_engine: &mut DeviceRuleEngine,
    screenshot_delay_secs: u8,
    now: Instant,
) -> Result<(), String> {
    let Some(launcher) = launcher_popup.as_mut().filter(|l| !l.view.is_closing()) else {
        return Ok(());
    };
    let cmd = {
        let ctx = QueryContext {
            entries: desktop_entries,
            windows: &tema_ipc.state().windows,
            workspaces: &tema_ipc.state().workspaces,
            frecency,
            show_actions: config.launcher.show_actions,
            now_unix_secs: unix_now_secs(),
        };
        launcher
            .state
            .handle_key(keysym, utf8, true, modifiers, &ctx)
    };
    match cmd {
        LauncherCommand::None => Ok(()),
        LauncherCommand::Redraw => {
            if let Some((w, h)) = launcher.configured {
                let active = launcher.view.tick(now);
                present_launcher(
                    client,
                    gpu,
                    launcher,
                    config,
                    launcher_icons,
                    None,
                    w,
                    h,
                    active,
                )?;
            }
            Ok(())
        }
        LauncherCommand::Close => request_close_launcher(
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            tray_menu_popup,
            audio_popup,
            client,
            gpu,
            config,
            launcher_icons,
            now,
        ),
        LauncherCommand::Activate { item, action_idx } => execute_launcher_activation(
            item,
            action_idx,
            launcher_popup,
            key_repeat,
            backdrop,
            polkit_modal,
            pinentry_modal,
            anr_modal,
            luks_modal,
            control_center,
            audio_popup,
            tray_menu_popup,
            pending_tray_menu_anchor,
            monitor_popup,
            monitor_hover,
            media_popup,
            media_hover,
            preview_popup,
            preview_texture_cache,
            notif_surface,
            notif_hover_pause,
            pending_screenshot,
            screenshot_overlay,
            screenshot_countdown,
            screenshot_feedback,
            config_path,
            config,
            client,
            gpu.as_deref_mut(),
            bars,
            wallpapers,
            collector,
            audio,
            dbus,
            dbus_snap,
            tema_ipc,
            tray_icon_textures,
            media_art_tex,
            desktop_entries,
            frecency,
            launcher_icons,
            next_clock_tick,
            next_sample_at,
            bars_dirty,
            device_rule_engine,
            screenshot_delay_secs,
        ),
    }
}

fn run_ctl(req: CtlRequest) -> ExitCode {
    let sock_path = ctl::default_ctl_socket_path();
    match ctl::send_ctl_request(&sock_path, &req) {
        Ok(CtlReply::Ok) => ExitCode::SUCCESS,
        Ok(CtlReply::Dnd { .. }) => ExitCode::SUCCESS,
        Ok(CtlReply::NotificationApps { .. }) => ExitCode::SUCCESS,
        Ok(CtlReply::LockNotifications { .. }) => ExitCode::SUCCESS,
        Ok(CtlReply::Error { message }) => {
            eprintln!("tema-shell ctl error: {message}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("tema-shell ctl error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn collect_lock_notification_items<'a>(
    mode: LockScreenNotificationMode,
    source: impl ExactSizeIterator<Item = &'a Notification>,
    now: Instant,
) -> (usize, Vec<LockNotificationItem>) {
    let total_count = source.len();
    let items = source
        .take(3)
        .map(|n| {
            let body = match mode {
                LockScreenNotificationMode::Full if !n.body.trim().is_empty() => {
                    Some(n.body.clone())
                }
                _ => None,
            };
            LockNotificationItem {
                app_name: n.app_name.clone(),
                summary: n.summary.clone(),
                body,
                urgency: n.urgency as u8,
                age_secs: now.saturating_duration_since(n.created_at).as_secs(),
            }
        })
        .collect();
    (total_count, items)
}

fn build_lock_notifications_reply(
    mode: LockScreenNotificationMode,
    state: &NotificationState,
    now: Instant,
) -> CtlReply {
    if mode == LockScreenNotificationMode::Off {
        return CtlReply::LockNotifications {
            mode: "off".to_string(),
            total_count: 0,
            items: Vec::new(),
        };
    }

    let mode_str = match mode {
        LockScreenNotificationMode::Off => unreachable!(),
        LockScreenNotificationMode::Private => "private",
        LockScreenNotificationMode::Full => "full",
    };

    let (total_count, items) = if state.policy.history_limit > 0 {
        collect_lock_notification_items(mode, state.history.iter(), now)
    } else {
        collect_lock_notification_items(mode, state.active.iter().rev(), now)
    };

    CtlReply::LockNotifications { mode: mode_str.to_string(), total_count, items }
}

/// Shell-local action executed when an internal notification toast button is clicked.
/// Subsequent milestones (M4b–M5) extend this enum with audio and MTP actions.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ShellNotificationAction {
    StorageMount { object_path: String, open_after: bool },
    StorageOpen { mount_point: String },
    StorageEject { drive_path: String },
    StorageUnlock { object_path: String },
    MonitorExtend { output: String },
    MonitorMirror { output: String, source: String },
    MonitorExternalOnly { disable_output: String, keep_output: String },
    OpenSettingsPage { page: String },
    AudioSwitchSink { sink_name: String },
    MtpOpenUri { uri: String },
}

fn is_bluetooth_gamepad(dev: &BluetoothDevice) -> bool {
    dev.icon.as_deref() == Some("input-gaming")
}

fn lookup_gaming_battery(name: &str, batteries: &[PeripheralBattery]) -> Option<u8> {
    let name_trimmed = name.trim();
    if name_trimmed.is_empty() {
        return None;
    }
    let name_lc = name_trimmed.to_ascii_lowercase();
    for bat in batteries {
        let model_trimmed = bat.model.trim();
        if model_trimmed.is_empty() {
            continue;
        }
        let model_lc = model_trimmed.to_ascii_lowercase();
        if name_lc.contains(&model_lc) || model_lc.contains(&name_lc) {
            return Some(bat.percentage);
        }
    }
    None
}

fn format_gamepad_toast_body(name: &str, battery_pct: Option<u8>) -> String {
    match battery_pct {
        Some(pct) => format!("{name} — {pct}%"),
        None => name.to_string(),
    }
}

fn is_physical_output(o: &tema_ipc::Output) -> bool {
    !(o.make == "tema" && o.model == "virtual")
}

fn is_internal_connector(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("edp-") || lower.starts_with("lvds-") || lower.starts_with("dsi-")
}

fn physical_output_names(outputs: &[tema_ipc::Output]) -> HashSet<String> {
    outputs
        .iter()
        .filter(|o| is_physical_output(o))
        .map(|o| o.name.clone())
        .collect()
}

fn pick_primary_or_internal_output(
    outputs: &[tema_ipc::Output],
    exclude_name: &str,
) -> Option<String> {
    let mut fallback: Option<&str> = None;
    for o in outputs {
        if !o.enabled || o.name == exclude_name || !is_physical_output(o) {
            continue;
        }
        if is_internal_connector(&o.name) {
            return Some(o.name.clone());
        }
        if fallback.is_none() {
            fallback = Some(&o.name);
        }
    }
    fallback.map(str::to_string)
}

fn open_path_in_file_manager(config: &ShellConfig, path: &str) {
    let program = config
        .devices
        .file_manager
        .as_deref()
        .unwrap_or("xdg-open")
        .to_string();
    let path = path.to_string();
    if let Err(err) = std::thread::Builder::new()
        .name("tema-open-dir".into())
        .spawn(move || {
            let mut child = match Command::new(&program)
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(err) => {
                    log::warn!("failed to launch file manager {program} for {path}: {err}");
                    return;
                }
            };
            if let Err(err) = child.wait() {
                log::debug!("failed to wait on file manager {program}: {err}");
            }
        })
    {
        log::warn!("failed to spawn tema-open-dir thread: {err}");
    }
}

fn open_path_in_terminal(config: &ShellConfig, path: &str) {
    let configured = config
        .devices
        .terminal
        .as_deref()
        .or(config.launcher.terminal.as_deref());
    let mut argv = match desktop::resolve_terminal_argv(configured) {
        Ok(argv) if !argv.is_empty() => argv,
        Ok(_) => {
            log::warn!("failed to launch terminal for {path}: resolved empty command");
            return;
        }
        Err(err) => {
            log::warn!("failed to launch terminal for {path}: {err}");
            return;
        }
    };
    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    argv.push(shell);
    let path = path.to_string();
    if let Err(err) = std::thread::Builder::new()
        .name("tema-open-term".into())
        .spawn(move || {
            let mut child = match Command::new(&argv[0])
                .args(&argv[1..])
                .current_dir(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(err) => {
                    log::warn!("failed to launch terminal {} for {path}: {err}", argv[0]);
                    return;
                }
            };
            if let Err(err) = child.wait() {
                log::debug!("failed to wait on terminal {}: {err}", argv[0]);
            }
        })
    {
        log::warn!("failed to spawn tema-open-term thread: {err}");
    }
}

fn push_internal_toast(
    dbus: &DbusRuntime,
    session_locked: bool,
    summary: impl Into<String>,
    body: impl Into<String>,
    actions: Vec<(&str, &str, ShellNotificationAction)>,
    expire_timeout_ms: i32,
    internal_toast_actions: &mut InternalActionRegistry<ShellNotificationAction>,
) -> bool {
    let notif_actions = actions
        .iter()
        .map(|(key, label, _)| NotificationAction {
            key: (*key).to_string(),
            label: (*label).to_string(),
        })
        .collect();
    let spec = InternalNotificationSpec {
        replaces_id: 0,
        app_name: "tema-shell".to_string(),
        summary: summary.into(),
        body: body.into(),
        urgency: Urgency::Normal,
        resident: false,
        actions: notif_actions,
        expire_timeout_ms,
        suppress_when_locked: true,
    };
    if let Some(id) = dbus.push_internal_notification(spec, session_locked) {
        if !actions.is_empty() {
            let registry_actions = actions
                .into_iter()
                .map(|(key, _, action)| (key.to_string(), action))
                .collect();
            internal_toast_actions.register(id, registry_actions);
        }
        return true;
    }
    false
}

fn push_storage_toast(
    dbus: &DbusRuntime,
    session_locked: bool,
    summary: impl Into<String>,
    body: impl Into<String>,
    actions: Vec<(&str, &str, ShellNotificationAction)>,
    internal_toast_actions: &mut InternalActionRegistry<ShellNotificationAction>,
) -> bool {
    push_internal_toast(dbus, session_locked, summary, body, actions, -1, internal_toast_actions)
}

#[allow(clippy::too_many_arguments)]
fn sync_monitor_hotplug_toasts(
    tema_state: &TemaState,
    notify_monitors: bool,
    known_physical_outputs: &mut HashSet<String>,
    dbus: &DbusRuntime,
    dbus_snap: &mut DbusSnapshot,
    internal_toast_actions: &mut InternalActionRegistry<ShellNotificationAction>,
    notif_surface: &mut Option<NotificationSurface>,
    notif_hover_pause: &mut NotifHoverPause,
    config: &ShellConfig,
    bars: &[BarSurface],
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    device_rule_engine: &mut DeviceRuleEngine,
    now: Instant,
) -> Result<(), String> {
    let outputs = &tema_state.outputs;
    let session_locked = tema_state.session_locked;
    let current_physical = physical_output_names(outputs);
    let mut pushed_toast = false;
    for o in outputs {
        if !is_physical_output(o) || known_physical_outputs.contains(&o.name) {
            continue;
        }
        let ctx = DeviceEventContext {
            event: Some(DeviceRuleEvent::Plug),
            category: Some(DeviceRuleCategory::Monitor),
            name: o.name.clone(),
            ..Default::default()
        };
        device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
    }
    for name in known_physical_outputs.iter() {
        if !current_physical.contains(name) {
            let ctx = DeviceEventContext {
                event: Some(DeviceRuleEvent::Unplug),
                category: Some(DeviceRuleCategory::Monitor),
                name: name.clone(),
                ..Default::default()
            };
            device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
        }
    }
    if notify_monitors && current_physical.len() >= 2 {
        for o in outputs {
            if !is_physical_output(o) || known_physical_outputs.contains(&o.name) {
                continue;
            }
            let other = pick_primary_or_internal_output(outputs, &o.name);
            let label =
                if !o.description.is_empty() { o.description.as_str() } else { o.name.as_str() };
            let mut actions = vec![(
                "extend",
                "Extend",
                ShellNotificationAction::MonitorExtend { output: o.name.clone() },
            )];
            if let Some(src) = other {
                actions.push((
                    "mirror",
                    "Mirror",
                    ShellNotificationAction::MonitorMirror {
                        output: o.name.clone(),
                        source: src.clone(),
                    },
                ));
                actions.push((
                    "external_only",
                    "External Only",
                    ShellNotificationAction::MonitorExternalOnly {
                        disable_output: src,
                        keep_output: o.name.clone(),
                    },
                ));
            }
            actions.push((
                "settings",
                "Display Settings",
                ShellNotificationAction::OpenSettingsPage { page: "displays".to_string() },
            ));
            pushed_toast |= push_internal_toast(
                dbus,
                session_locked,
                "Display Connected",
                label,
                actions,
                8000,
                internal_toast_actions,
            );
        }
    }
    *known_physical_outputs = current_physical;
    if pushed_toast {
        *dbus_snap = dbus.snapshot();
        sync_notification_surface(
            notif_surface,
            &dbus_snap.notifications,
            config,
            bars,
            tema_state,
            notif_hover_pause,
            client,
            gpu,
            now,
        )?;
    }
    Ok(())
}

fn build_storage_volume_context(
    v: &RemovableVolume,
    drives: &[RemovableDrive],
) -> DeviceEventContext {
    let drive_name = drives
        .iter()
        .find(|d| d.object_path == v.drive_path)
        .map(|d| d.display_name());
    DeviceEventContext {
        event: None,
        category: Some(DeviceRuleCategory::Storage),
        name: v.display_label(drive_name.as_deref()),
        vid: None,
        pid: None,
        label: (!v.label.is_empty()).then(|| v.label.clone()),
        uuid: (!v.uuid.is_empty()).then(|| v.uuid.clone()),
        mount_point: v.mount_points.first().cloned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_storage_events(
    dbus: &DbusRuntime,
    dbus_snap: &mut DbusSnapshot,
    config: &ShellConfig,
    session_locked: bool,
    storage_baseline_initialized: &mut bool,
    known_storage_volumes: &mut HashMap<String, (String, DeviceEventContext)>,
    last_storage_feedback_seq: &mut u64,
    internal_toast_actions: &mut InternalActionRegistry<ShellNotificationAction>,
    luks_modal_target: Option<(&str, &str, bool)>,
    device_rule_engine: &mut DeviceRuleEngine,
    now: Instant,
) -> LuksFeedbackOutcome {
    if !dbus_snap.storage.initial_sync_done {
        return LuksFeedbackOutcome::None;
    }

    if !*storage_baseline_initialized {
        *known_storage_volumes = dbus_snap
            .storage
            .volumes
            .iter()
            .map(|v| {
                (
                    v.object_path.clone(),
                    (
                        v.drive_path.clone(),
                        build_storage_volume_context(v, &dbus_snap.storage.drives),
                    ),
                )
            })
            .collect();
        *last_storage_feedback_seq = dbus_snap
            .storage
            .recent_feedback
            .last()
            .map_or(0, |f| f.seq);
        *storage_baseline_initialized = true;
        return LuksFeedbackOutcome::None;
    }

    let mut pushed_toast = false;
    let mut current_volumes = HashMap::with_capacity(dbus_snap.storage.volumes.len());
    for v in &dbus_snap.storage.volumes {
        let vol_ctx = build_storage_volume_context(v, &dbus_snap.storage.drives);
        current_volumes.insert(v.object_path.clone(), (v.drive_path.clone(), vol_ctx.clone()));
        if known_storage_volumes.contains_key(&v.object_path) {
            continue;
        }
        if v.crypto_backing_path
            .as_deref()
            .is_some_and(|p| known_storage_volumes.contains_key(p))
        {
            continue;
        }
        let mut plug_ctx = vol_ctx;
        plug_ctx.event = Some(DeviceRuleEvent::Plug);
        device_rule_engine.dispatch(&config.devices.rules, &plug_ctx, session_locked, now);
        let label = &plug_ctx.name;
        let cap = format_capacity_bytes(v.size_bytes);
        match v.kind {
            VolumeKind::Filesystem => {
                if !v.is_mounted() && config.devices.auto_mount && !session_locked {
                    dbus.send_storage(StorageCommand::Mount {
                        object_path: v.object_path.clone(),
                        open_after: config.devices.auto_open,
                    });
                } else if config.devices.notify_storage {
                    if v.is_mounted() {
                        let mount_point = v.mount_points.first().cloned().unwrap_or_default();
                        pushed_toast |= push_storage_toast(
                            dbus,
                            session_locked,
                            "USB Drive Connected",
                            format!("{label} ({cap})"),
                            vec![
                                (
                                    "open",
                                    "Open",
                                    ShellNotificationAction::StorageOpen { mount_point },
                                ),
                                (
                                    "eject",
                                    "Eject",
                                    ShellNotificationAction::StorageEject {
                                        drive_path: v.drive_path.clone(),
                                    },
                                ),
                            ],
                            internal_toast_actions,
                        );
                    } else {
                        pushed_toast |= push_storage_toast(
                            dbus,
                            session_locked,
                            "USB Drive Connected",
                            format!("{label} ({cap})"),
                            vec![
                                (
                                    "mount_open",
                                    "Mount & Open",
                                    ShellNotificationAction::StorageMount {
                                        object_path: v.object_path.clone(),
                                        open_after: true,
                                    },
                                ),
                                (
                                    "mount",
                                    "Mount",
                                    ShellNotificationAction::StorageMount {
                                        object_path: v.object_path.clone(),
                                        open_after: false,
                                    },
                                ),
                            ],
                            internal_toast_actions,
                        );
                    }
                }
            }
            VolumeKind::Encrypted if v.locked => {
                if config.devices.notify_storage {
                    pushed_toast |= push_storage_toast(
                        dbus,
                        session_locked,
                        "Encrypted Drive Connected",
                        format!("{label} ({cap})"),
                        vec![(
                            "unlock",
                            "Unlock",
                            ShellNotificationAction::StorageUnlock {
                                object_path: v.object_path.clone(),
                            },
                        )],
                        internal_toast_actions,
                    );
                }
            }
            VolumeKind::Encrypted => {}
        }
    }
    for (object_path, (_, cached_ctx)) in known_storage_volumes.iter() {
        if !current_volumes.contains_key(object_path) {
            let mut unplug_ctx = cached_ctx.clone();
            unplug_ctx.event = Some(DeviceRuleEvent::Unplug);
            unplug_ctx.category = Some(DeviceRuleCategory::Storage);
            device_rule_engine.dispatch(&config.devices.rules, &unplug_ctx, session_locked, now);
        }
    }

    let mut outcome = LuksFeedbackOutcome::None;
    if let Some((obj, _, _)) = luks_modal_target {
        let still_locked = dbus_snap
            .storage
            .volumes
            .iter()
            .any(|v| v.object_path == obj && v.kind == VolumeKind::Encrypted && v.locked);
        if !still_locked {
            outcome = LuksFeedbackOutcome::Close;
        }
    }
    for fb in &dbus_snap.storage.recent_feedback {
        if fb.seq <= *last_storage_feedback_seq {
            continue;
        }
        *last_storage_feedback_seq = fb.seq;
        match &fb.kind {
            StorageFeedbackKind::Mounted {
                object_path,
                drive_path,
                label,
                mount_point,
                open_after,
            } => {
                let cached = current_volumes
                    .get(object_path)
                    .or_else(|| known_storage_volumes.get(object_path))
                    .map(|(_, ctx)| ctx);
                let mount_ctx = DeviceEventContext {
                    event: Some(DeviceRuleEvent::Mount),
                    category: Some(DeviceRuleCategory::Storage),
                    name: if !label.is_empty() {
                        label.clone()
                    } else {
                        cached.map(|c| c.name.clone()).unwrap_or_default()
                    },
                    label: cached.map_or_else(
                        || (!label.is_empty()).then(|| label.clone()),
                        |c| c.label.clone(),
                    ),
                    uuid: cached.and_then(|c| c.uuid.clone()),
                    mount_point: (!mount_point.is_empty()).then(|| mount_point.clone()),
                    ..Default::default()
                };
                device_rule_engine.dispatch(&config.devices.rules, &mount_ctx, session_locked, now);
                if luks_modal_target.is_some_and(|(obj, drv, _)| {
                    object_path == obj || (!drv.is_empty() && drive_path == drv)
                }) {
                    outcome = LuksFeedbackOutcome::Close;
                }
                if *open_after && !session_locked {
                    open_path_in_file_manager(config, mount_point);
                }
                if config.devices.notify_storage {
                    pushed_toast |= push_storage_toast(
                        dbus,
                        session_locked,
                        "Drive Mounted",
                        format!("{label} — {mount_point}"),
                        vec![
                            (
                                "open",
                                "Open",
                                ShellNotificationAction::StorageOpen {
                                    mount_point: mount_point.clone(),
                                },
                            ),
                            (
                                "eject",
                                "Eject",
                                ShellNotificationAction::StorageEject {
                                    drive_path: drive_path.clone(),
                                },
                            ),
                        ],
                        internal_toast_actions,
                    );
                }
            }
            StorageFeedbackKind::Unmounted { object_path, label } => {
                let cached = current_volumes
                    .get(object_path)
                    .or_else(|| known_storage_volumes.get(object_path))
                    .map(|(_, ctx)| ctx);
                let unmount_ctx = DeviceEventContext {
                    event: Some(DeviceRuleEvent::Unmount),
                    category: Some(DeviceRuleCategory::Storage),
                    name: if !label.is_empty() {
                        label.clone()
                    } else {
                        cached.map(|c| c.name.clone()).unwrap_or_default()
                    },
                    label: cached.map_or_else(
                        || (!label.is_empty()).then(|| label.clone()),
                        |c| c.label.clone(),
                    ),
                    uuid: cached.and_then(|c| c.uuid.clone()),
                    mount_point: cached.and_then(|c| c.mount_point.clone()).or_else(|| {
                        known_storage_volumes
                            .get(object_path)
                            .and_then(|(_, c)| c.mount_point.clone())
                    }),
                    ..Default::default()
                };
                device_rule_engine.dispatch(
                    &config.devices.rules,
                    &unmount_ctx,
                    session_locked,
                    now,
                );
                if config.devices.notify_storage {
                    pushed_toast |= push_storage_toast(
                        dbus,
                        session_locked,
                        "Drive Unmounted",
                        label,
                        Vec::new(),
                        internal_toast_actions,
                    );
                }
            }
            StorageFeedbackKind::Ejected { drive_path, drive_name } => {
                let cached = dbus_snap
                    .storage
                    .volumes
                    .iter()
                    .find(|v| v.drive_path == *drive_path)
                    .map(|v| build_storage_volume_context(v, &dbus_snap.storage.drives))
                    .or_else(|| {
                        known_storage_volumes
                            .values()
                            .find(|(dp, _)| dp == drive_path)
                            .map(|(_, ctx)| ctx.clone())
                    });
                let eject_ctx = DeviceEventContext {
                    event: Some(DeviceRuleEvent::Unmount),
                    category: Some(DeviceRuleCategory::Storage),
                    name: drive_name.clone(),
                    label: cached.as_ref().and_then(|c| c.label.clone()),
                    uuid: cached.as_ref().and_then(|c| c.uuid.clone()),
                    mount_point: cached.as_ref().and_then(|c| c.mount_point.clone()),
                    ..Default::default()
                };
                device_rule_engine.dispatch(&config.devices.rules, &eject_ctx, session_locked, now);
                if config.devices.notify_storage {
                    pushed_toast |= push_storage_toast(
                        dbus,
                        session_locked,
                        "Safe to Remove",
                        format!("{drive_name} can now be unplugged."),
                        Vec::new(),
                        internal_toast_actions,
                    );
                }
            }
            StorageFeedbackKind::Unlocked { object_path, label, .. } => {
                if luks_modal_target.is_some_and(|(obj, _, _)| object_path == obj) {
                    outcome = LuksFeedbackOutcome::Close;
                }
                if config.devices.notify_storage {
                    pushed_toast |= push_storage_toast(
                        dbus,
                        session_locked,
                        "Drive Unlocked",
                        label,
                        Vec::new(),
                        internal_toast_actions,
                    );
                }
            }
            StorageFeedbackKind::Busy { target_name, message } => {
                pushed_toast |= push_storage_toast(
                    dbus,
                    session_locked,
                    "Device Is Busy",
                    format!("{target_name}: {message}"),
                    Vec::new(),
                    internal_toast_actions,
                );
            }
            StorageFeedbackKind::Error { target_name, message } => {
                if !matches!(outcome, LuksFeedbackOutcome::Close)
                    && luks_modal_target.is_some_and(|(_, _, submitting)| submitting)
                {
                    outcome = LuksFeedbackOutcome::Error(message.clone());
                } else {
                    pushed_toast |= push_storage_toast(
                        dbus,
                        session_locked,
                        "Storage Error",
                        format!("{target_name}: {message}"),
                        Vec::new(),
                        internal_toast_actions,
                    );
                }
            }
        }
    }
    *known_storage_volumes = current_volumes;

    if pushed_toast {
        *dbus_snap = dbus.snapshot();
    }
    outcome
}

fn build_usb_audio_context(s: &tema_shell::audio::AudioDevice) -> DeviceEventContext {
    let label = if !s.description.is_empty() { s.description.as_str() } else { s.name.as_str() };
    DeviceEventContext {
        event: None,
        category: Some(DeviceRuleCategory::Audio),
        name: label.to_string(),
        vid: s.vendor_id.clone(),
        pid: s.product_id.clone(),
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_usb_audio_hotplug_toasts(
    audio: &AudioBackend,
    state: &tema_shell::audio::AudioState,
    config: &ShellConfig,
    tema_state: &TemaState,
    audio_baseline_initialized: &mut bool,
    known_usb_audio_sinks: &mut HashMap<String, DeviceEventContext>,
    dbus: &DbusRuntime,
    dbus_snap: &mut DbusSnapshot,
    internal_toast_actions: &mut InternalActionRegistry<ShellNotificationAction>,
    notif_surface: &mut Option<NotificationSurface>,
    notif_hover_pause: &mut NotifHoverPause,
    bars: &[BarSurface],
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    device_rule_engine: &mut DeviceRuleEngine,
    now: Instant,
) -> Result<(), String> {
    let session_locked = tema_state.session_locked;
    if !state.initial_sync_done {
        return Ok(());
    }
    if !*audio_baseline_initialized {
        *known_usb_audio_sinks = state
            .sinks
            .iter()
            .filter(|s| s.is_usb())
            .map(|s| (s.name.clone(), build_usb_audio_context(s)))
            .collect();
        *audio_baseline_initialized = true;
        return Ok(());
    }

    let mut current_usb_sinks = HashMap::new();
    let mut pushed_toast = false;
    for s in &state.sinks {
        if !s.is_usb() {
            continue;
        }
        let sink_ctx = build_usb_audio_context(s);
        current_usb_sinks.insert(s.name.clone(), sink_ctx.clone());
        if known_usb_audio_sinks.contains_key(&s.name) {
            continue;
        }
        let mut plug_ctx = sink_ctx;
        plug_ctx.event = Some(DeviceRuleEvent::Plug);
        device_rule_engine.dispatch(&config.devices.rules, &plug_ctx, session_locked, now);
        let label = plug_ctx.name.as_str();
        let already_default = state.default_sink_name.as_deref() == Some(s.name.as_str());
        if config.devices.auto_switch_usb_audio && !already_default && !session_locked {
            audio.send(AudioCommand::SetDefaultSink { name: s.name.clone() });
            if config.devices.notify_usb_audio {
                pushed_toast |= push_internal_toast(
                    dbus,
                    session_locked,
                    "USB Audio Connected",
                    format!("Switched output to {label}"),
                    Vec::new(),
                    -1,
                    internal_toast_actions,
                );
            }
        } else if config.devices.notify_usb_audio && !already_default {
            pushed_toast |= push_internal_toast(
                dbus,
                session_locked,
                "USB Audio Connected",
                label,
                vec![(
                    "switch",
                    "Switch Output",
                    ShellNotificationAction::AudioSwitchSink { sink_name: s.name.clone() },
                )],
                -1,
                internal_toast_actions,
            );
        } else if config.devices.notify_usb_audio {
            pushed_toast |= push_internal_toast(
                dbus,
                session_locked,
                "USB Audio Connected",
                label,
                Vec::new(),
                -1,
                internal_toast_actions,
            );
        }
    }

    for (sink_name, cached_ctx) in known_usb_audio_sinks.iter() {
        if !current_usb_sinks.contains_key(sink_name) {
            let mut unplug_ctx = cached_ctx.clone();
            unplug_ctx.event = Some(DeviceRuleEvent::Unplug);
            unplug_ctx.category = Some(DeviceRuleCategory::Audio);
            device_rule_engine.dispatch(&config.devices.rules, &unplug_ctx, session_locked, now);
        }
    }
    *known_usb_audio_sinks = current_usb_sinks;
    if pushed_toast {
        *dbus_snap = dbus.snapshot();
        sync_notification_surface(
            notif_surface,
            &dbus_snap.notifications,
            config,
            bars,
            tema_state,
            notif_hover_pause,
            client,
            gpu,
            now,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_bluetooth_gamepad_toasts(
    dbus: &DbusRuntime,
    dbus_snap: &mut DbusSnapshot,
    config: &ShellConfig,
    session_locked: bool,
    bt_gamepad_baseline_initialized: &mut bool,
    known_bt_connected_gamepads: &mut HashMap<String, String>,
    internal_toast_actions: &mut InternalActionRegistry<ShellNotificationAction>,
    device_rule_engine: &mut DeviceRuleEngine,
    now: Instant,
) {
    if !dbus_snap.bluetooth.available {
        return;
    }
    let current_connected: HashMap<String, String> = dbus_snap
        .bluetooth
        .devices
        .iter()
        .filter(|dev| dev.connected && is_bluetooth_gamepad(dev))
        .map(|dev| (dev.address.clone(), dev.name.clone()))
        .collect();
    if !*bt_gamepad_baseline_initialized {
        *known_bt_connected_gamepads = current_connected;
        *bt_gamepad_baseline_initialized = true;
        return;
    }
    let mut pushed_toast = false;
    for dev in &dbus_snap.bluetooth.devices {
        if !dev.connected
            || !is_bluetooth_gamepad(dev)
            || known_bt_connected_gamepads.contains_key(&dev.address)
        {
            continue;
        }
        let ctx = DeviceEventContext {
            event: Some(DeviceRuleEvent::Plug),
            category: Some(DeviceRuleCategory::Gamepad),
            name: dev.name.clone(),
            ..Default::default()
        };
        device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
        if config.devices.notify_gamepads {
            let battery_pct = dev
                .battery_pct
                .or_else(|| lookup_gaming_battery(&dev.name, &dbus_snap.gaming_batteries));
            let body = format_gamepad_toast_body(&dev.name, battery_pct);
            pushed_toast |= push_internal_toast(
                dbus,
                session_locked,
                "Controller Connected",
                body,
                Vec::new(),
                -1,
                internal_toast_actions,
            );
        }
    }
    for (address, name) in known_bt_connected_gamepads.iter() {
        if !current_connected.contains_key(address) {
            let ctx = DeviceEventContext {
                event: Some(DeviceRuleEvent::Unplug),
                category: Some(DeviceRuleCategory::Gamepad),
                name: name.clone(),
                ..Default::default()
            };
            device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
        }
    }
    *known_bt_connected_gamepads = current_connected;
    if pushed_toast {
        *dbus_snap = dbus.snapshot();
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_udev_hotplug_toasts(
    udev_monitor: &mut UdevHotplugMonitor,
    config: &ShellConfig,
    tema_state: &TemaState,
    dbus: &DbusRuntime,
    dbus_snap: &mut DbusSnapshot,
    internal_toast_actions: &mut InternalActionRegistry<ShellNotificationAction>,
    notif_surface: &mut Option<NotificationSurface>,
    notif_hover_pause: &mut NotifHoverPause,
    bars: &[BarSurface],
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    device_rule_engine: &mut DeviceRuleEngine,
    now: Instant,
) -> Result<(), String> {
    let session_locked = tema_state.session_locked;
    let mut pushed_toast = false;
    for event in udev_monitor.drain_events() {
        match event {
            UdevHotplugEvent::MtpDevice { name, uri, vid, pid, .. } => {
                let ctx = DeviceEventContext {
                    event: Some(DeviceRuleEvent::Plug),
                    category: Some(DeviceRuleCategory::Mtp),
                    name: name.clone(),
                    vid,
                    pid,
                    ..Default::default()
                };
                device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
                if config.devices.notify_mtp {
                    pushed_toast |= push_internal_toast(
                        dbus,
                        session_locked,
                        "Phone Connected",
                        name,
                        vec![(
                            "browse",
                            "Browse Files",
                            ShellNotificationAction::MtpOpenUri { uri },
                        )],
                        -1,
                        internal_toast_actions,
                    );
                }
            }
            UdevHotplugEvent::CameraDevice { name, uri, vid, pid, .. } => {
                let ctx = DeviceEventContext {
                    event: Some(DeviceRuleEvent::Plug),
                    category: Some(DeviceRuleCategory::Camera),
                    name: name.clone(),
                    vid,
                    pid,
                    ..Default::default()
                };
                device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
                if config.devices.notify_mtp {
                    pushed_toast |= push_internal_toast(
                        dbus,
                        session_locked,
                        "Camera Connected",
                        name,
                        vec![
                            (
                                "browse",
                                "Browse Files",
                                ShellNotificationAction::MtpOpenUri { uri: uri.clone() },
                            ),
                            (
                                "import",
                                "Import Photos",
                                ShellNotificationAction::MtpOpenUri { uri },
                            ),
                        ],
                        -1,
                        internal_toast_actions,
                    );
                }
            }
            UdevHotplugEvent::UsbGamepad { name, vid, pid, .. } => {
                let ctx = DeviceEventContext {
                    event: Some(DeviceRuleEvent::Plug),
                    category: Some(DeviceRuleCategory::Gamepad),
                    name: name.clone(),
                    vid,
                    pid,
                    ..Default::default()
                };
                device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
                if config.devices.notify_gamepads {
                    let battery_pct = lookup_gaming_battery(&name, &dbus_snap.gaming_batteries);
                    let body = format_gamepad_toast_body(&name, battery_pct);
                    pushed_toast |= push_internal_toast(
                        dbus,
                        session_locked,
                        "Controller Connected",
                        body,
                        Vec::new(),
                        -1,
                        internal_toast_actions,
                    );
                }
            }
            UdevHotplugEvent::UsbDeviceChanged { action, name, vid, pid, .. } => {
                let rule_event = match action {
                    HotplugEventAction::Add => DeviceRuleEvent::Plug,
                    HotplugEventAction::Remove => DeviceRuleEvent::Unplug,
                };
                let ctx = DeviceEventContext {
                    event: Some(rule_event),
                    category: Some(DeviceRuleCategory::Usb),
                    name,
                    vid,
                    pid,
                    ..Default::default()
                };
                device_rule_engine.dispatch(&config.devices.rules, &ctx, session_locked, now);
            }
        }
    }
    if pushed_toast {
        *dbus_snap = dbus.snapshot();
        sync_notification_surface(
            notif_surface,
            &dbus_snap.notifications,
            config,
            bars,
            tema_state,
            notif_hover_pause,
            client,
            gpu,
            now,
        )?;
    }
    Ok(())
}

fn run_daemon(config_path: PathBuf) -> Result<(), String> {
    init_logger();
    install_signal_handlers()?;

    let mut config = match config::load_from_path(&config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::warn!(
                "failed to load config {}: {err}; starting with defaults",
                config_path.display()
            );
            ShellConfig::default()
        }
    };

    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;
    let mut wallpapers = Vec::new();
    let initial_outputs = client.outputs().to_vec();
    for output in &initial_outputs {
        log::info!(
            "output ready: id={} name={:?} {}x{} scale={}",
            output.wl_output_id,
            output.name,
            output.width,
            output.height,
            output.scale
        );
        wallpapers.push(map_wallpaper_for_output(
            &mut client,
            output.wl_output_id,
            output.name.as_deref(),
        )?);
    }
    client.flush().map_err(|e| format!("Wayland flush: {e}"))?;

    let mut wallpaper_gpu = init_wallpaper_gpu(&client, &config.wallpaper);

    let deadline = Instant::now() + Duration::from_millis(500);
    let mut pending_startup_events: Vec<ShellEvent> = Vec::new();
    while RUNNING.load(Ordering::SeqCst)
        && !wallpapers.is_empty()
        && wallpapers.iter().any(|w| w.configured.is_none())
    {
        client.flush().map_err(|e| format!("Wayland flush: {e}"))?;
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if rem.is_zero() {
            break;
        }
        let wl_events = if client.has_pending_write() {
            PollFlags::POLLIN | PollFlags::POLLOUT
        } else {
            PollFlags::POLLIN
        };
        let wl_fd = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
        let mut pollfds = [PollFd::new(wl_fd, wl_events)];
        let timeout_ms = (rem.as_millis().max(1)).min(u16::MAX as u128) as u16;
        let poll_timeout = PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::ZERO);
        match poll(&mut pollfds, poll_timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(format!("poll failed: {e}")),
        }
        for event in client
            .dispatch_pending()
            .map_err(|e| format!("Wayland dispatch: {e}"))?
        {
            match event {
                ShellEvent::FractionalScale { surface_id, scale_120 } => {
                    if let Some(wp) = wallpapers
                        .iter_mut()
                        .find(|w| w.ids.surface_id == surface_id)
                    {
                        log::info!(
                            "fractional scale: surface={surface_id} scale_120={scale_120} ({:.2}x)",
                            scale_120 as f64 / 120.0
                        );
                        wp.scale_120 = scale_120;
                        if let Some((w, h)) = wp.configured {
                            let gpu_parts = wallpaper_gpu
                                .as_mut()
                                .map(|g| (&*g.gbm, &mut g.renderer, &mut g.wallpaper));
                            present_wallpaper_parts(
                                &mut client,
                                wp,
                                gpu_parts,
                                &config,
                                None,
                                w,
                                h,
                            )?;
                            client.flush().map_err(|e| format!("Wayland flush: {e}"))?;
                        }
                    } else {
                        pending_startup_events
                            .push(ShellEvent::FractionalScale { surface_id, scale_120 });
                    }
                }
                ShellEvent::LayerConfigured { surface_id, serial, width, height } => {
                    if let Some(wp) = wallpapers
                        .iter_mut()
                        .find(|w| w.ids.surface_id == surface_id)
                    {
                        log::info!(
                            "layer configured: surface={surface_id} serial={serial} {width}x{height}"
                        );
                        wp.configured = Some((width, height));
                        let gpu_parts = wallpaper_gpu
                            .as_mut()
                            .map(|g| (&*g.gbm, &mut g.renderer, &mut g.wallpaper));
                        present_wallpaper_parts(
                            &mut client,
                            wp,
                            gpu_parts,
                            &config,
                            Some(serial),
                            width,
                            height,
                        )?;
                        client.flush().map_err(|e| format!("Wayland flush: {e}"))?;
                    } else {
                        pending_startup_events.push(ShellEvent::LayerConfigured {
                            surface_id,
                            serial,
                            width,
                            height,
                        });
                    }
                }
                other => pending_startup_events.push(other),
            }
        }
    }

    let mut gpu = wallpaper_gpu.map(WallpaperGpu::into_gpu_state);

    let mut watcher =
        ConfigWatcher::new(config_path.clone()).map_err(|e| format!("config watcher: {e}"))?;
    let mut ctl_server = CtlServer::bind(ctl::default_ctl_socket_path())
        .map_err(|e| format!("ctl socket bind: {e}"))?;
    let pinentry_socket_path = pinentry::default_pinentry_socket_path();
    let pinentry_server = match PinentryServer::bind(pinentry_socket_path.clone()) {
        Ok(server) => Some(server),
        Err(err) => {
            log::warn!(
                "failed to bind pinentry socket {}: {err}; GPG pinentry disabled",
                pinentry_socket_path.display()
            );
            None
        }
    };
    let mut pinentry_modal: Option<PinentryModalSurface> = None;
    let audio = AudioBackend::start();
    let dbus = DbusRuntime::start_with_notification_policy(NotificationPolicy::from(
        &config.notifications,
    ));
    let mut media_art = MediaArtLoader::start();
    let mut dbus_snap = dbus.snapshot();
    let mut last_sound_seq = dbus_snap.notifications.sound_seq;
    let mut last_sound_played_at: Option<Instant> = None;
    let mut pending_expired: HashSet<u32> = HashSet::new();
    let mut notif_hover_pause = NotifHoverPause::default();
    let mut last_fullscreen_active = false;
    let mut internal_toast_actions: InternalActionRegistry<ShellNotificationAction> =
        InternalActionRegistry::new();
    let mut device_rule_engine = DeviceRuleEngine::new();
    let mut storage_baseline_initialized = false;
    let mut known_storage_volumes: HashMap<String, (String, DeviceEventContext)> = HashMap::new();
    let mut last_storage_feedback_seq: u64 = 0;
    let mut audio_baseline_initialized = false;
    let mut known_usb_audio_sinks: HashMap<String, DeviceEventContext> = HashMap::new();
    let mut bt_gamepad_baseline_initialized = false;
    let mut known_bt_connected_gamepads: HashMap<String, String> = HashMap::new();
    let mut udev_monitor = match UdevHotplugMonitor::start() {
        Ok(m) => Some(m),
        Err(err) => {
            log::warn!("udev hotplug monitor unavailable: {err}");
            None
        }
    };
    let (gio_err_tx, gio_err_rx) = std::sync::mpsc::channel::<String>();
    let gio_wakeup = dbus.wakeup_handle();

    let mut tema_ipc = TemaIpcClient::connect_default();
    let mut known_physical_outputs = physical_output_names(&tema_ipc.state().outputs);
    let boot_now = Instant::now();
    let mut next_clock_tick =
        boot_now + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(&config)));
    let mut collector = TelemetryCollector::new();
    collector.sample(boot_now);
    let mut next_sample_at = boot_now + Duration::from_millis(stats_interval_ms(&config));
    let mut next_media_progress_at: Option<Instant> = None;
    let mut next_media_refresh_at: Option<Instant> = None;

    let mut bars = Vec::new();
    let mut backdrop = PopupBackdrop::new();
    let mut monitor_popup: Option<MonitorSurface> = None;
    let mut monitor_hover = MonitorHoverState::default();
    let mut media_popup: Option<MediaSurface> = None;
    let mut media_hover = MonitorHoverState::default();
    let mut media_art_tex = MediaArtTextureCache::default();
    let mut control_center: Option<ControlCenterSurface> = None;
    let mut audio_popup: Option<AudioPopupSurface> = None;
    let mut preview_popup: Option<PreviewSurface> = None;
    let mut switcher_popup: Option<WindowSwitcherSurface> = None;
    let mut preview_aspect_ratios: HashMap<String, f32> = HashMap::new();
    let mut preview_texture_cache: HashMap<String, Rc<GlesTexture>> = HashMap::new();
    let mut tray_menu_popup: Option<TrayMenuSurface> = None;
    let mut pending_tray_menu_anchor: Option<TrayMenuAnchor> = None;
    let mut tray_icon_textures: HashMap<String, GlesTexture> = HashMap::new();
    let mut tray_icon_hashes: HashMap<String, u64> = HashMap::new();
    let mut notif_surface: Option<NotificationSurface> = None;
    let mut polkit_modal: Option<PolkitModalSurface> = None;
    let mut cancelled_polkit_cookie: Option<String> = None;
    let mut anr_modal: Option<AnrModalSurface> = None;
    let mut luks_modal: Option<LuksModalSurface> = None;
    let mut anr_badge: Option<AnrBadgeSurface> = None;
    let mut dismissed_anr_window_id: Option<u64> = None;
    let mut pending_screenshot: Option<PendingScreenshot> = None;
    let mut active_screenshot_capture: Option<ActiveScreenshotCapture> = None;
    let mut screenshot_overlay: Option<ScreenshotOverlaySurface> = None;
    let mut screenshot_countdown: Option<ScreenshotCountdownSurface> = None;
    let mut screenshot_feedback: Option<ScreenshotFeedbackSurface> = None;
    let mut window_inspector: Option<WindowInspectorSurface> = None;
    let mut config_error_banner: Option<ConfigErrorBannerSurface> = None;
    let mut dismissed_config_errors: Option<Vec<String>> = None;

    let desktop_dirs = desktop::xdg_application_dirs();
    let mut desktop_entries: Vec<DesktopEntry> = Vec::new();
    let (desktop_scan_tx, desktop_scan_rx) = std::sync::mpsc::channel::<Vec<DesktopEntry>>();
    let desktop_dirs_bg = desktop_dirs.clone();
    let desktop_wakeup = dbus.wakeup_handle();
    let mut desktop_scan_rx = match std::thread::Builder::new()
        .name("tema-desktop-scan".into())
        .spawn(move || {
            let entries = desktop::scan_desktop_dirs(&desktop_dirs_bg);
            let _ = desktop_scan_tx.send(entries);
            desktop_wakeup.wake();
        }) {
        Ok(_) => Some(desktop_scan_rx),
        Err(err) => {
            log::warn!("failed to spawn desktop scan thread, falling back to sync scan: {err}");
            desktop_entries = desktop::scan_desktop_dirs(&desktop_dirs);
            None
        }
    };
    let mut desktop_watcher = match DesktopWatcher::new(&desktop_dirs) {
        Ok(dw) => Some(dw),
        Err(err) => {
            log::warn!("desktop watcher unavailable: {err}");
            None
        }
    };
    let mut frecency = FrecencyStore::load(frecency::default_frecency_path());
    let screenshot_state_path = screenshot::default_screenshot_state_path();
    let mut screenshot_delay_secs = screenshot::load_screenshot_delay(&screenshot_state_path);
    let mut launcher_icons = LauncherIconCache::new();
    let mut launcher_popup: Option<LauncherSurface> = None;
    let mut key_repeat = KeyRepeatState::default();

    sync_media_art_texture(
        dbus_snap.media.art_url.as_deref(),
        &media_art,
        &mut media_art_tex,
        gpu.as_mut(),
    );

    for output in client.outputs().to_vec() {
        let mut bar = map_bar_for_output(
            &mut client,
            &config,
            output.wl_output_id,
            output.name,
            &audio,
            &dbus,
        )?;
        bar.view.set_telemetry(collector.snapshot().clone());
        bar.view.set_has_media_art(media_art_tex.texture.is_some());
        bars.push(bar);
    }
    sync_config_error_banner(
        &mut config_error_banner,
        &mut dismissed_config_errors,
        &config,
        &bars,
        tema_ipc.state(),
        &mut client,
        gpu.as_mut(),
    )?;

    'main_loop: while RUNNING.load(Ordering::SeqCst) {
        client.flush().map_err(|e| format!("Wayland flush: {e}"))?;

        let wl_events = if client.has_pending_write() {
            PollFlags::POLLIN | PollFlags::POLLOUT
        } else {
            PollFlags::POLLIN
        };
        let wl_fd = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
        let inotify_fd = unsafe { BorrowedFd::borrow_raw(watcher.as_raw_fd()) };
        let ctl_fd = unsafe { BorrowedFd::borrow_raw(ctl_server.as_raw_fd()) };
        let ipc_fd = tema_ipc
            .as_raw_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let audio_fd = audio
            .wakeup_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let dbus_fd = dbus
            .wakeup_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let media_art_fd = media_art
            .wakeup_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let desktop_watcher_fd = desktop_watcher
            .as_ref()
            .map(|dw| unsafe { BorrowedFd::borrow_raw(dw.as_raw_fd()) });
        let pinentry_server_fd = pinentry_server
            .as_ref()
            .map(|s| unsafe { BorrowedFd::borrow_raw(s.as_raw_fd()) });
        let pinentry_client_fd = pinentry_modal
            .as_ref()
            .and_then(|m| m.client.as_ref())
            .map(|c| unsafe { BorrowedFd::borrow_raw(c.as_raw_fd()) });
        let udev_fd = udev_monitor
            .as_ref()
            .map(|m| unsafe { BorrowedFd::borrow_raw(m.as_raw_fd()) });
        let mut pollfds = Vec::with_capacity(11);
        pollfds.push(PollFd::new(wl_fd, wl_events));
        pollfds.push(PollFd::new(inotify_fd, PollFlags::POLLIN));
        pollfds.push(PollFd::new(ctl_fd, PollFlags::POLLIN));
        let ipc_poll_idx = ipc_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });
        if let Some(fd) = audio_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = dbus_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = media_art_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        let desktop_poll_idx = desktop_watcher_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });
        let pinentry_server_poll_idx = pinentry_server_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });
        let pinentry_client_poll_idx = pinentry_client_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN | PollFlags::POLLHUP));
            idx
        });
        let udev_poll_idx = udev_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });

        let now = Instant::now();
        let clock_timeout_ms = ms_until_deadline(next_clock_tick, now);
        let sample_timeout_ms = ms_until_deadline(next_sample_at, now);
        let mut timeout_ms = clock_timeout_ms.min(sample_timeout_ms);
        if let Some(reconnect_ms) = tema_ipc.ms_until_reconnect(now) {
            timeout_ms = timeout_ms.min(reconnect_ms);
        }
        if let Some(close_at) = preview_popup.as_ref().and_then(|p| p.close_at) {
            timeout_ms = timeout_ms.min(ms_until_deadline(close_at, now));
        }
        if let Some(capture_at) = preview_popup
            .as_ref()
            .and_then(|p| next_preview_capture_deadline(p.closing, &p.capture_jobs))
        {
            timeout_ms = timeout_ms.min(ms_until_deadline(capture_at, now));
        }
        if let Some(capture_at) = switcher_popup
            .as_ref()
            .and_then(|s| next_preview_capture_deadline(false, &s.capture_jobs))
        {
            timeout_ms = timeout_ms.min(ms_until_deadline(capture_at, now));
        }
        if let Some(deadline) = monitor_hover.grace {
            timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
        }
        if let Some(deadline) = media_hover.grace {
            timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
        }
        if media_popup.as_ref().is_some_and(|m| !m.closing)
            && dbus_snap.media.status == PlaybackStatus::Playing
        {
            let refresh_deadline =
                *next_media_refresh_at.get_or_insert(now + MEDIA_POSITION_REFRESH);
            timeout_ms = timeout_ms.min(ms_until_deadline(refresh_deadline, now));
            if dbus_snap.media.length_us.is_some_and(|len| len > 0) {
                let progress_deadline =
                    *next_media_progress_at.get_or_insert(now + MEDIA_PROGRESS_TICK);
                timeout_ms = timeout_ms.min(ms_until_deadline(progress_deadline, now));
            } else {
                next_media_progress_at = None;
            }
        } else {
            next_media_refresh_at = None;
            next_media_progress_at = None;
        }
        if let Some(expiry) =
            notif_hover_pause.next_expiry(&dbus_snap.notifications.active, &pending_expired)
        {
            timeout_ms = timeout_ms.min(ms_until_deadline(expiry, now));
        }
        if let Some(pending) = pending_screenshot.as_ref() {
            timeout_ms = timeout_ms.min(ms_until_deadline(pending.run_at, now));
        }
        if let Some(cd) = screenshot_countdown.as_ref() {
            timeout_ms = timeout_ms.min(ms_until_deadline(cd.view.next_wakeup(now), now));
        }
        if let Some(deadline) = screenshot_feedback
            .as_ref()
            .and_then(|fb| fb.view.next_deadline(now))
        {
            timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
        }
        if let Some(deadline) = window_inspector
            .as_ref()
            .and_then(|ov| ov.view.feedback_deadline())
        {
            timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
        }
        if let Some(deadline) = control_center.as_ref().and_then(|cc| {
            next_brightness_flush_deadline(cc.brightness_last_sent, cc.brightness_pending_pct)
        }) {
            timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
        }
        if let Some(deadline) = control_center
            .as_ref()
            .and_then(|cc| cc.view.slider_override_deadline())
        {
            timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
        }
        if let Some(deadline) = audio_popup
            .as_ref()
            .and_then(|ap| ap.view.slider_override_deadline())
        {
            timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
        }
        if launcher_popup
            .as_ref()
            .is_some_and(|l| !l.view.is_closing())
        {
            if let Some(deadline) = key_repeat.next_deadline() {
                timeout_ms = timeout_ms.min(ms_until_deadline(deadline, now));
            }
        }
        if !pending_startup_events.is_empty() {
            timeout_ms = 0;
        }
        let poll_timeout = PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::MAX);

        match poll(&mut pollfds, poll_timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(format!("poll failed: {e}")),
        }

        let now = Instant::now();
        let pinentry_server_ready = pinentry_server_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        let pinentry_client_hup = pinentry_client_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| {
                flags.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR)
            });
        let desktop_ready = desktop_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        if desktop_ready {
            if let Some(dw) = desktop_watcher.as_mut() {
                if dw.drain_changed() {
                    desktop_scan_rx = None;
                    desktop_entries = desktop::scan_desktop_dirs(&desktop_dirs);
                    if let Some(launcher) = launcher_popup.as_mut().filter(|l| !l.view.is_closing())
                    {
                        let ctx = QueryContext {
                            entries: &desktop_entries,
                            windows: &tema_ipc.state().windows,
                            workspaces: &tema_ipc.state().workspaces,
                            frecency: &frecency,
                            show_actions: config.launcher.show_actions,
                            now_unix_secs: unix_now_secs(),
                        };
                        launcher.state.refresh(&ctx);
                        if let Some((w, h)) = launcher.configured {
                            let active = launcher.view.tick(now);
                            present_launcher(
                                &mut client,
                                gpu.as_mut(),
                                launcher,
                                &config,
                                &mut launcher_icons,
                                None,
                                w,
                                h,
                                active,
                            )?;
                        }
                    }
                }
            }
        }
        let ipc_ready = ipc_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| {
                flags.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR)
            });
        let udev_ready = udev_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        drop(pollfds);

        if pinentry_client_hup
            || pinentry_modal
                .as_ref()
                .is_some_and(|modal| modal.client.as_ref().is_some_and(|c| c.is_disconnected()))
        {
            log::info!("pinentry client disconnected; closing pinentry modal");
            request_close_pinentry_modal(
                &mut pinentry_modal,
                None,
                &mut backdrop,
                &polkit_modal,
                &anr_modal,
                &luks_modal,
                &control_center,
                &tray_menu_popup,
                &launcher_popup,
                &audio_popup,
                &mut client,
                gpu.as_mut(),
                &config,
                Instant::now(),
            )?;
        }
        if pinentry_server_ready {
            if let Some(server) = pinentry_server.as_ref() {
                while let Ok(Some((req, pending_client))) = server.accept_request() {
                    open_pinentry_modal(
                        &mut pinentry_modal,
                        &polkit_modal,
                        &mut anr_modal,
                        &luks_modal,
                        req,
                        pending_client,
                        &mut monitor_popup,
                        &mut monitor_hover,
                        &mut media_popup,
                        &mut media_hover,
                        &mut control_center,
                        &mut audio_popup,
                        &mut preview_popup,
                        &mut preview_texture_cache,
                        &mut switcher_popup,
                        &mut tray_menu_popup,
                        &mut pending_tray_menu_anchor,
                        &mut launcher_popup,
                        &mut key_repeat,
                        &mut screenshot_overlay,
                        &mut window_inspector,
                        &mut backdrop,
                        &mut collector,
                        &mut client,
                        &config,
                        &dbus,
                    )?;
                }
            }
        }

        let mut bars_dirty = false;
        let mut ipc_changed = false;
        if !tema_ipc.is_connected() {
            if tema_ipc.try_connect(now) {
                bars_dirty = true;
                ipc_changed = true;
                known_physical_outputs = physical_output_names(&tema_ipc.state().outputs);
            }
        } else if ipc_ready && tema_ipc.drain_events(now) {
            bars_dirty = true;
            ipc_changed = true;
            if tema_ipc.is_connected() {
                sync_monitor_hotplug_toasts(
                    tema_ipc.state(),
                    config.devices.notify_monitors,
                    &mut known_physical_outputs,
                    &dbus,
                    &mut dbus_snap,
                    &mut internal_toast_actions,
                    &mut notif_surface,
                    &mut notif_hover_pause,
                    &config,
                    &bars,
                    &mut client,
                    gpu.as_mut(),
                    &mut device_rule_engine,
                    now,
                )?;
            }
        }
        if ipc_changed {
            let fs = tema_ipc
                .state()
                .focused_window
                .as_ref()
                .is_some_and(|w| w.fullscreen);
            if fs != last_fullscreen_active {
                last_fullscreen_active = fs;
                dbus.send_notification(NotificationCommand::SetFullscreen(fs));
            }
            if config.notifications.monitor == NotificationMonitor::Focused
                && notif_surface.is_some()
            {
                sync_notification_surface(
                    &mut notif_surface,
                    &dbus_snap.notifications,
                    &config,
                    &bars,
                    tema_ipc.state(),
                    &mut notif_hover_pause,
                    &mut client,
                    gpu.as_mut(),
                    now,
                )?;
            }
            if tema_ipc.state().session_locked && luks_modal.is_some() {
                close_luks_modal(
                    &mut luks_modal,
                    &mut backdrop,
                    &polkit_modal,
                    &pinentry_modal,
                    &anr_modal,
                    &control_center,
                    &tray_menu_popup,
                    &launcher_popup,
                    &audio_popup,
                    &mut client,
                );
            }
            sync_window_switcher(
                &mut switcher_popup,
                tema_ipc.state(),
                &desktop_entries,
                &polkit_modal,
                &pinentry_modal,
                &anr_modal,
                &luks_modal,
                &mut launcher_popup,
                &mut key_repeat,
                &mut control_center,
                &mut audio_popup,
                &mut monitor_popup,
                &mut monitor_hover,
                &mut media_popup,
                &mut media_hover,
                &mut preview_popup,
                &mut preview_texture_cache,
                &mut tray_menu_popup,
                &mut pending_tray_menu_anchor,
                &mut backdrop,
                &mut collector,
                &mut client,
                gpu.is_some(),
                &config,
                &dbus,
                &bars,
            )?;
            sync_config_error_banner(
                &mut config_error_banner,
                &mut dismissed_config_errors,
                &config,
                &bars,
                tema_ipc.state(),
                &mut client,
                gpu.as_mut(),
            )?;
            sync_anr_modal(
                &mut anr_modal,
                &mut dismissed_anr_window_id,
                &polkit_modal,
                &pinentry_modal,
                &luks_modal,
                tema_ipc.state(),
                &mut monitor_popup,
                &mut monitor_hover,
                &mut media_popup,
                &mut media_hover,
                &mut control_center,
                &mut audio_popup,
                &mut preview_popup,
                &mut preview_texture_cache,
                &mut switcher_popup,
                &mut tray_menu_popup,
                &mut pending_tray_menu_anchor,
                &mut launcher_popup,
                &mut key_repeat,
                &mut screenshot_overlay,
                &mut window_inspector,
                &mut backdrop,
                &mut collector,
                &mut client,
                gpu.as_mut(),
                &config,
                &dbus,
            )?;
            sync_anr_badge(
                &mut anr_badge,
                &mut client,
                gpu.as_mut(),
                &config,
                &bars,
                tema_ipc.state(),
                backdrop.surface_id(),
                now,
            )?;
            if let Some(preview) = preview_popup.as_mut() {
                let cards = collect_preview_cards(
                    tema_ipc.state(),
                    preview.output_name.as_deref(),
                    preview.workspace_index,
                    &preview_aspect_ratios,
                );
                if cards.is_empty() {
                    close_preview_popup(
                        &mut preview_popup,
                        &mut preview_texture_cache,
                        &mut client,
                    );
                } else {
                    preview.cards = cards;
                    let (popup_w, popup_h) = WorkspacePreviewView::preferred_size_for_cards(
                        &preview.cards,
                        preview.card_width,
                    );
                    if preview.logical_size != (popup_w, popup_h) {
                        preview.logical_size = (popup_w, popup_h);
                        client.set_layer_size(preview.ids.layer_surface_id, popup_w, popup_h);
                        if preview.configured.is_some() {
                            preview.configured = Some((popup_w, popup_h));
                        }
                    }
                    let (_, preview_live, _) = workspaces_preview_settings(&config);
                    start_preview_captures(preview, &mut client, preview_live && gpu.is_some());
                    if let Some((w, h)) = preview.configured {
                        sync_preview_margins(preview, &mut client);
                        present_preview(
                            &mut client,
                            gpu.as_mut(),
                            preview,
                            &config,
                            None,
                            w,
                            h,
                            preview.view.has_active_animations(),
                        )?;
                    }
                }
            }
            if let Some(cc) = control_center.as_mut() {
                if let Some((w, h)) = cc.configured {
                    let audio_state = audio.state();
                    present_control_center(
                        &mut client,
                        gpu.as_mut(),
                        cc,
                        &config,
                        &audio_state,
                        &dbus_snap,
                        tema_ipc.state(),
                        None,
                        w,
                        h,
                        cc.view.has_active_animations(),
                    )?;
                }
            }
            if let Some(launcher) = launcher_popup.as_mut().filter(|l| !l.view.is_closing()) {
                let ctx = QueryContext {
                    entries: &desktop_entries,
                    windows: &tema_ipc.state().windows,
                    workspaces: &tema_ipc.state().workspaces,
                    frecency: &frecency,
                    show_actions: config.launcher.show_actions,
                    now_unix_secs: unix_now_secs(),
                };
                launcher.state.refresh(&ctx);
                if let Some((w, h)) = launcher.configured {
                    let active = launcher.view.tick(now);
                    present_launcher(
                        &mut client,
                        gpu.as_mut(),
                        launcher,
                        &config,
                        &mut launcher_icons,
                        None,
                        w,
                        h,
                        active,
                    )?;
                }
            }
        }
        if launcher_popup
            .as_ref()
            .is_some_and(|l| !l.view.is_closing())
        {
            if let Some((keysym, utf8, modifiers)) = key_repeat.poll_due(now) {
                handle_launcher_key_dispatch(
                    keysym,
                    &utf8,
                    modifiers,
                    &mut launcher_popup,
                    &mut key_repeat,
                    &mut backdrop,
                    &mut polkit_modal,
                    &mut pinentry_modal,
                    &mut anr_modal,
                    &mut luks_modal,
                    &mut control_center,
                    &mut audio_popup,
                    &mut tray_menu_popup,
                    &mut pending_tray_menu_anchor,
                    &mut monitor_popup,
                    &mut monitor_hover,
                    &mut media_popup,
                    &mut media_hover,
                    &mut preview_popup,
                    &mut preview_texture_cache,
                    &mut notif_surface,
                    &mut notif_hover_pause,
                    &mut pending_screenshot,
                    &mut screenshot_overlay,
                    &mut screenshot_countdown,
                    &mut screenshot_feedback,
                    &config_path,
                    &mut config,
                    &mut client,
                    gpu.as_mut(),
                    &mut bars,
                    &mut wallpapers,
                    &mut collector,
                    &audio,
                    &dbus,
                    &dbus_snap,
                    &tema_ipc,
                    &tray_icon_textures,
                    &media_art_tex,
                    &desktop_entries,
                    &mut frecency,
                    &mut launcher_icons,
                    &mut next_clock_tick,
                    &mut next_sample_at,
                    &mut bars_dirty,
                    &mut device_rule_engine,
                    screenshot_delay_secs,
                    now,
                )?;
            }
        } else if key_repeat.active.is_some() {
            key_repeat.clear();
        }
        if now >= next_clock_tick {
            next_clock_tick =
                now + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(&config)));
            bars_dirty = true;
        }
        if now >= next_sample_at {
            collector.sample(now);
            next_sample_at = now + Duration::from_millis(stats_interval_ms(&config));
            let snap = collector.snapshot();
            for bar in &mut bars {
                bar.view.set_telemetry(snap.clone());
            }
            bars_dirty = true;
            if let Some(monitor) = monitor_popup.as_mut() {
                if let Some((w, h)) = monitor.configured {
                    present_monitor(
                        &mut client,
                        gpu.as_mut(),
                        monitor,
                        &config,
                        &collector,
                        None,
                        w,
                        h,
                        monitor.view.has_active_animations(),
                    )?;
                }
            }
        }
        if media_popup.as_ref().is_some_and(|m| !m.closing)
            && dbus_snap.media.status == PlaybackStatus::Playing
        {
            if next_media_progress_at.is_some_and(|d| now >= d) {
                next_media_progress_at = Some(now + MEDIA_PROGRESS_TICK);
                if dbus_snap.media.length_us.is_some_and(|len| len > 0) {
                    if let Some(media) = media_popup.as_mut() {
                        if let Some((w, h)) = media.configured {
                            present_media_popup(
                                &mut client,
                                gpu.as_mut(),
                                media,
                                &config,
                                &dbus_snap.media,
                                &media_art_tex,
                                now,
                                None,
                                w,
                                h,
                                media.view.has_active_animations(),
                            )?;
                        }
                    }
                }
            }
            if next_media_refresh_at.is_some_and(|d| now >= d) {
                next_media_refresh_at = Some(now + MEDIA_POSITION_REFRESH);
                dbus.send_media(MediaCommand::RefreshPosition);
            }
        }

        let mut events = std::mem::take(&mut pending_startup_events);
        events.extend(
            client
                .dispatch_pending()
                .map_err(|e| format!("Wayland dispatch: {e}"))?,
        );
        for event in events {
            match event {
                ShellEvent::OutputReady(info) => {
                    log::info!(
                        "output ready: id={} name={:?} {}x{} scale={}",
                        info.wl_output_id,
                        info.name,
                        info.width,
                        info.height,
                        info.scale
                    );
                    if !wallpapers.iter().any(|w| w.output_id == info.wl_output_id) {
                        wallpapers.push(map_wallpaper_for_output(
                            &mut client,
                            info.wl_output_id,
                            info.name.as_deref(),
                        )?);
                    }
                    if !bars.iter().any(|b| b.output_id == info.wl_output_id) {
                        let mut bar = map_bar_for_output(
                            &mut client,
                            &config,
                            info.wl_output_id,
                            info.name,
                            &audio,
                            &dbus,
                        )?;
                        bar.view.set_telemetry(collector.snapshot().clone());
                        bar.view.set_has_media_art(media_art_tex.texture.is_some());
                        bars.push(bar);
                    }
                    if notif_surface.is_none() {
                        sync_notification_surface(
                            &mut notif_surface,
                            &dbus_snap.notifications,
                            &config,
                            &bars,
                            tema_ipc.state(),
                            &mut notif_hover_pause,
                            &mut client,
                            gpu.as_mut(),
                            Instant::now(),
                        )?;
                    }
                    if config_error_banner.is_none() {
                        sync_config_error_banner(
                            &mut config_error_banner,
                            &mut dismissed_config_errors,
                            &config,
                            &bars,
                            tema_ipc.state(),
                            &mut client,
                            gpu.as_mut(),
                        )?;
                    }
                    if anr_badge.is_none() {
                        sync_anr_badge(
                            &mut anr_badge,
                            &mut client,
                            gpu.as_mut(),
                            &config,
                            &bars,
                            tema_ipc.state(),
                            backdrop.surface_id(),
                            Instant::now(),
                        )?;
                    }
                }
                ShellEvent::OutputRemoved { wl_output_id } => {
                    log::info!("output removed: id={wl_output_id}");
                    if pending_screenshot
                        .as_ref()
                        .is_some_and(|p| p.output_id == Some(wl_output_id))
                    {
                        pending_screenshot = None;
                    }
                    if active_screenshot_capture
                        .as_ref()
                        .is_some_and(|c| c.output_id == Some(wl_output_id))
                    {
                        cleanup_active_screenshot_capture(
                            &mut active_screenshot_capture,
                            &mut client,
                        );
                    }
                    if screenshot_overlay
                        .as_ref()
                        .is_some_and(|o| o.output_id == Some(wl_output_id))
                    {
                        cleanup_screenshot_overlay(&mut screenshot_overlay, &mut client);
                    }
                    if window_inspector
                        .as_ref()
                        .is_some_and(|o| o.output_id == Some(wl_output_id))
                    {
                        cleanup_window_inspector(&mut window_inspector, &mut client);
                    }
                    if screenshot_countdown
                        .as_ref()
                        .is_some_and(|c| c.output_id == Some(wl_output_id))
                    {
                        cleanup_screenshot_countdown(&mut screenshot_countdown, &mut client);
                    }
                    if anr_badge
                        .as_ref()
                        .is_some_and(|b| b.output_id == Some(wl_output_id))
                    {
                        cleanup_anr_badge(&mut anr_badge, &mut client);
                    }
                    if screenshot_feedback
                        .as_ref()
                        .is_some_and(|fb| fb.output_id == Some(wl_output_id))
                    {
                        cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                    }
                    if monitor_popup
                        .as_ref()
                        .is_some_and(|m| m.output_id == Some(wl_output_id))
                    {
                        close_monitor_popup(
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut collector,
                            &mut client,
                        );
                    }
                    if media_popup
                        .as_ref()
                        .is_some_and(|m| m.output_id == Some(wl_output_id))
                    {
                        close_media_popup(&mut media_popup, &mut media_hover, &mut client);
                    }
                    if control_center
                        .as_ref()
                        .is_some_and(|cc| cc.output_id == Some(wl_output_id))
                    {
                        close_control_center(
                            &mut control_center,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &tray_menu_popup,
                            &launcher_popup,
                            &audio_popup,
                            &mut client,
                            &dbus,
                        );
                    }
                    if audio_popup
                        .as_ref()
                        .is_some_and(|ap| ap.output_id == Some(wl_output_id))
                    {
                        close_audio_popup(
                            &mut audio_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &tray_menu_popup,
                            &launcher_popup,
                            &mut client,
                        );
                    }
                    if preview_popup
                        .as_ref()
                        .is_some_and(|p| p.output_id == wl_output_id)
                    {
                        close_preview_popup(
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut client,
                        );
                    }
                    if switcher_popup
                        .as_ref()
                        .is_some_and(|s| s.output_id == Some(wl_output_id))
                    {
                        close_window_switcher(&mut switcher_popup, &mut client);
                    }
                    if tray_menu_popup
                        .as_ref()
                        .is_some_and(|m| m.output_id == wl_output_id)
                    {
                        close_tray_menu_popup(
                            &mut tray_menu_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &launcher_popup,
                            &audio_popup,
                            &mut client,
                            &dbus,
                            &mut pending_tray_menu_anchor,
                            true,
                        );
                    }
                    if launcher_popup
                        .as_ref()
                        .is_some_and(|l| l.output_id == Some(wl_output_id))
                    {
                        close_launcher(
                            &mut launcher_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &tray_menu_popup,
                            &audio_popup,
                            &mut client,
                        );
                    }
                    let removed_notif_output = notif_surface
                        .as_ref()
                        .is_some_and(|n| n.output_id == Some(wl_output_id));
                    if removed_notif_output {
                        close_notification_surface(
                            &mut notif_surface,
                            &mut notif_hover_pause,
                            &mut client,
                        );
                    }
                    let removed_banner_output = config_error_banner
                        .as_ref()
                        .is_some_and(|b| b.output_id == Some(wl_output_id));
                    if removed_banner_output {
                        cleanup_config_error_banner(&mut config_error_banner, &mut client);
                    }
                    let mut idx = 0;
                    while idx < bars.len() {
                        if bars[idx].output_id == wl_output_id {
                            let mut bar = bars.remove(idx);
                            cleanup_bar(&mut bar, &mut client);
                        } else {
                            idx += 1;
                        }
                    }
                    let mut idx = 0;
                    while idx < wallpapers.len() {
                        if wallpapers[idx].output_id == wl_output_id {
                            let mut wp = wallpapers.remove(idx);
                            cleanup_wallpaper(&mut wp, &mut client);
                        } else {
                            idx += 1;
                        }
                    }
                    if removed_notif_output && !bars.is_empty() {
                        sync_notification_surface(
                            &mut notif_surface,
                            &dbus_snap.notifications,
                            &config,
                            &bars,
                            tema_ipc.state(),
                            &mut notif_hover_pause,
                            &mut client,
                            gpu.as_mut(),
                            Instant::now(),
                        )?;
                    }
                    if removed_banner_output && !bars.is_empty() {
                        sync_config_error_banner(
                            &mut config_error_banner,
                            &mut dismissed_config_errors,
                            &config,
                            &bars,
                            tema_ipc.state(),
                            &mut client,
                            gpu.as_mut(),
                        )?;
                    }
                }
                ShellEvent::LayerConfigured { surface_id, serial, width, height } => {
                    log::info!(
                        "layer configured: surface={surface_id} serial={serial} {width}x{height}"
                    );
                    if backdrop
                        .handle_configure(&mut client, surface_id, serial, width, height)
                        .map_err(|e| format!("backdrop configure: {e}"))?
                    {
                        continue;
                    }
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.configured = Some((width, height));
                        present_bar(
                            &mut client,
                            gpu.as_mut(),
                            bar,
                            &config,
                            tema_ipc.state(),
                            &tray_icon_textures,
                            &media_art_tex,
                            Some(serial),
                            width,
                            height,
                            bar.view.has_active_animations(),
                        )?;
                    } else if let Some(wp) = wallpapers
                        .iter_mut()
                        .find(|w| w.ids.surface_id == surface_id)
                    {
                        wp.configured = Some((width, height));
                        present_wallpaper(
                            &mut client,
                            gpu.as_mut(),
                            wp,
                            &config,
                            Some(serial),
                            width,
                            height,
                        )?;
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { BENTO_LOGICAL_W } else { width };
                        let h = if height == 0 { BENTO_LOGICAL_H } else { height };
                        monitor.configured = Some((w, h));
                        monitor.view.step_animations(Instant::now());
                        if monitor.view.is_fully_closed() {
                            close_monitor_popup(
                                &mut monitor_popup,
                                &mut monitor_hover,
                                &mut collector,
                                &mut client,
                            );
                        } else {
                            present_monitor(
                                &mut client,
                                gpu.as_mut(),
                                monitor,
                                &config,
                                &collector,
                                Some(serial),
                                w,
                                h,
                                monitor.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(media) = media_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { media.logical_size.0 } else { width };
                        let h = if height == 0 { media.logical_size.1 } else { height };
                        media.configured = Some((w, h));
                        let cfg_now = Instant::now();
                        media.view.step_animations(cfg_now);
                        if media.view.is_fully_closed() {
                            close_media_popup(&mut media_popup, &mut media_hover, &mut client);
                        } else {
                            present_media_popup(
                                &mut client,
                                gpu.as_mut(),
                                media,
                                &config,
                                &dbus_snap.media,
                                &media_art_tex,
                                cfg_now,
                                Some(serial),
                                w,
                                h,
                                media.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(cc) = control_center
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { CC_LOGICAL_W } else { width };
                        let h = if height == 0 { cc.logical_h } else { height };
                        cc.configured = Some((w, h));
                        cc.view.step_animations(Instant::now());
                        if cc.view.is_fully_closed() {
                            close_control_center(
                                &mut control_center,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                                &dbus,
                            );
                        } else {
                            let audio_state = audio.state();
                            present_control_center(
                                &mut client,
                                gpu.as_mut(),
                                cc,
                                &config,
                                &audio_state,
                                &dbus_snap,
                                tema_ipc.state(),
                                Some(serial),
                                w,
                                h,
                                cc.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(ap) = audio_popup
                        .as_mut()
                        .filter(|a| a.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { AUDIO_POPUP_LOGICAL_W } else { width };
                        let h = if height == 0 { ap.logical_h } else { height };
                        ap.configured = Some((w, h));
                        ap.view.step_animations(Instant::now());
                        if ap.view.is_fully_closed() {
                            close_audio_popup(
                                &mut audio_popup,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &mut client,
                            );
                        } else {
                            let audio_state = audio.state();
                            present_audio_popup(
                                &mut client,
                                gpu.as_mut(),
                                ap,
                                &config,
                                &audio_state,
                                Some(serial),
                                w,
                                h,
                                ap.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(menu) = tray_menu_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { menu.logical_size.0 } else { width };
                        let h = if height == 0 { menu.logical_size.1 } else { height };
                        menu.configured = Some((w, h));
                        menu.view.step_animations(Instant::now());
                        if menu.view.is_fully_closed() {
                            close_tray_menu_popup(
                                &mut tray_menu_popup,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                                &dbus,
                                &mut pending_tray_menu_anchor,
                                false,
                            );
                        } else {
                            present_tray_menu(
                                &mut client,
                                gpu.as_mut(),
                                menu,
                                &config,
                                Some(serial),
                                w,
                                h,
                                menu.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(preview) = preview_popup
                        .as_mut()
                        .filter(|p| p.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { preview.logical_size.0 } else { width };
                        let h = if height == 0 { preview.logical_size.1 } else { height };
                        preview.configured = Some((w, h));
                        preview.view.step_animations(Instant::now());
                        if preview.view.is_fully_closed() {
                            close_preview_popup(
                                &mut preview_popup,
                                &mut preview_texture_cache,
                                &mut client,
                            );
                        } else {
                            sync_preview_margins(preview, &mut client);
                            present_preview(
                                &mut client,
                                gpu.as_mut(),
                                preview,
                                &config,
                                Some(serial),
                                w,
                                h,
                                preview.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(switcher) = switcher_popup
                        .as_mut()
                        .filter(|s| s.ids.surface_id == surface_id)
                    {
                        let fallback = if switcher.style == SwitcherStyle::Strip {
                            switcher
                                .output_id
                                .and_then(|id| {
                                    client.outputs().iter().find(|o| o.wl_output_id == id)
                                })
                                .map(|o| (o.width.max(1) as u32, o.height.max(1) as u32))
                                .unwrap_or((1280, 720))
                        } else {
                            switcher.logical_size
                        };
                        let w = if width == 0 { fallback.0 } else { width };
                        let h = if height == 0 { fallback.1 } else { height };
                        switcher.configured = Some((w, h));
                        switcher.dirty = true;
                        let cfg_now = Instant::now();
                        switcher.view.step_animations(cfg_now);
                        present_window_switcher(
                            &mut client,
                            gpu.as_mut(),
                            switcher,
                            &config,
                            &mut launcher_icons,
                            cfg_now,
                            Some(serial),
                            w,
                            h,
                        )?;
                    } else if let Some(notif) = notif_surface
                        .as_mut()
                        .filter(|n| n.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { notif.logical_size.0 } else { width };
                        let h = if height == 0 { notif.logical_size.1 } else { height };
                        notif.configured = Some((w, h));
                        let cfg_now = Instant::now();
                        notif.view.step_animations(cfg_now);
                        let closing = dbus_snap.notifications.active.is_empty();
                        if closing && notif.view.is_fully_closed() {
                            close_notification_surface(
                                &mut notif_surface,
                                &mut notif_hover_pause,
                                &mut client,
                            );
                        } else {
                            let toasts = if !closing {
                                notif.last_toasts = dbus_snap.notifications.active.clone();
                                dbus_snap.notifications.active.clone()
                            } else {
                                notif.last_toasts.clone()
                            };
                            let expiring = !closing
                                && has_expiring_visible_toast(
                                    &dbus_snap.notifications,
                                    &config.notifications,
                                    &notif_hover_pause,
                                );
                            present_notifications(
                                &mut client,
                                gpu.as_mut(),
                                notif,
                                &config,
                                &toasts,
                                &notif_hover_pause,
                                cfg_now,
                                Some(serial),
                                w,
                                h,
                                expiring || notif.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(modal) = polkit_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { POLKIT_LOGICAL_W } else { width };
                        let h = if height == 0 { POLKIT_LOGICAL_H } else { height };
                        modal.configured = Some((w, h));
                        let motion_active = modal.view.tick(Instant::now());
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        present_polkit_modal(
                            &mut client,
                            gpu.as_mut(),
                            modal,
                            &config,
                            Some(serial),
                            w,
                            h,
                            motion_active || modal.password.is_animating(),
                        )?;
                    } else if let Some(modal) = pinentry_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { PINENTRY_LOGICAL_W } else { width };
                        let h = if height == 0 { modal.logical_h } else { height };
                        modal.configured = Some((w, h));
                        let motion_active = modal.view.tick(Instant::now());
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        present_pinentry_modal(
                            &mut client,
                            gpu.as_mut(),
                            modal,
                            &config,
                            Some(serial),
                            w,
                            h,
                            motion_active || modal.state.is_animating(),
                        )?;
                    } else if let Some(modal) = anr_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { ANR_LOGICAL_W } else { width };
                        let h = if height == 0 { ANR_LOGICAL_H } else { height };
                        modal.configured = Some((w, h));
                        let motion_active = modal.view.tick(Instant::now());
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        present_anr_modal(
                            &mut client,
                            gpu.as_mut(),
                            modal,
                            &config,
                            Some(serial),
                            w,
                            h,
                            motion_active,
                        )?;
                    } else if let Some(modal) = luks_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { LUKS_LOGICAL_W } else { width };
                        let h = if height == 0 { LUKS_LOGICAL_H } else { height };
                        modal.configured = Some((w, h));
                        let motion_active = modal.view.tick(Instant::now());
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        present_luks_modal(
                            &mut client,
                            gpu.as_mut(),
                            modal,
                            &config,
                            Some(serial),
                            w,
                            h,
                            motion_active || modal.password.is_animating(),
                        )?;
                    } else if let Some(launcher) = launcher_popup
                        .as_mut()
                        .filter(|l| l.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { launcher.logical_size.0 } else { width }.max(1);
                        let h = if height == 0 { launcher.logical_size.1 } else { height }.max(1);
                        launcher.configured = Some((w, h));
                        let active = launcher.view.tick(Instant::now());
                        if launcher.view.close_complete() {
                            close_launcher(
                                &mut launcher_popup,
                                &mut key_repeat,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &audio_popup,
                                &mut client,
                            );
                        } else {
                            present_launcher(
                                &mut client,
                                gpu.as_mut(),
                                launcher,
                                &config,
                                &mut launcher_icons,
                                Some(serial),
                                w,
                                h,
                                active,
                            )?;
                        }
                    } else if let Some(ov) = screenshot_overlay
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        let fallback = ov
                            .output_id
                            .and_then(|id| client.outputs().iter().find(|o| o.wl_output_id == id))
                            .map(|o| (o.width.max(1) as u32, o.height.max(1) as u32))
                            .unwrap_or((1280, 720));
                        let w = if width == 0 { fallback.0 } else { width };
                        let h = if height == 0 { fallback.1 } else { height };
                        ov.configured = Some((w, h));
                        present_screenshot_overlay(
                            &mut client,
                            gpu.as_mut(),
                            ov,
                            &config,
                            Some(serial),
                            w,
                            h,
                        )?;
                    } else if let Some(ov) = window_inspector
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        let fallback = ov
                            .output_id
                            .and_then(|id| client.outputs().iter().find(|o| o.wl_output_id == id))
                            .map(|o| (o.width.max(1) as u32, o.height.max(1) as u32))
                            .unwrap_or((1280, 720));
                        let w = if width == 0 { fallback.0 } else { width };
                        let h = if height == 0 { fallback.1 } else { height };
                        ov.configured = Some((w, h));
                        present_window_inspector(
                            &mut client,
                            gpu.as_mut(),
                            ov,
                            &config,
                            Some(serial),
                            w,
                            h,
                            Instant::now(),
                        )?;
                    } else if let Some(cd) = screenshot_countdown
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { COUNTDOWN_LOGICAL_W } else { width };
                        let h = if height == 0 { COUNTDOWN_LOGICAL_H } else { height };
                        cd.configured = Some((w, h));
                        let cfg_now = Instant::now();
                        if cd.view.should_hide(cfg_now) {
                            cleanup_screenshot_countdown(&mut screenshot_countdown, &mut client);
                            let _ = client.flush();
                        } else {
                            present_screenshot_countdown(
                                &mut client,
                                gpu.as_mut(),
                                cd,
                                &config,
                                Some(serial),
                                w,
                                h,
                                cfg_now,
                            )?;
                        }
                    } else if let Some(badge) = anr_badge
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        let w = if width == 0 { ANR_BADGE_LOGICAL_W } else { width };
                        let h = if height == 0 { ANR_BADGE_LOGICAL_H } else { height };
                        badge.configured = Some((w, h));
                        present_anr_badge(
                            &mut client,
                            gpu.as_mut(),
                            badge,
                            &config,
                            Some(serial),
                            w,
                            h,
                            Instant::now(),
                        )?;
                    } else if let Some(fb) = screenshot_feedback
                        .as_mut()
                        .filter(|f| f.ids.surface_id == surface_id)
                    {
                        let fallback = fb
                            .output_id
                            .and_then(|id| client.outputs().iter().find(|o| o.wl_output_id == id))
                            .map(|o| (o.width.max(1) as u32, o.height.max(1) as u32))
                            .unwrap_or((1280, 720));
                        let w = if width == 0 { fallback.0 } else { width };
                        let h = if height == 0 { fallback.1 } else { height };
                        fb.configured = Some((w, h));
                        let cfg_now = Instant::now();
                        if fb.view.is_finished(cfg_now) {
                            cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                        } else {
                            present_screenshot_feedback(
                                &mut client,
                                gpu.as_mut(),
                                fb,
                                &config,
                                Some(serial),
                                w,
                                h,
                                cfg_now,
                            )?;
                        }
                    } else if let Some(banner) = config_error_banner
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        let output_width_fallback = banner
                            .output_id
                            .and_then(|id| client.outputs().iter().find(|o| o.wl_output_id == id))
                            .filter(|o| o.width > 0)
                            .map(|o| o.width as u32)
                            .unwrap_or(1280);
                        let w = if width == 0 { output_width_fallback } else { width };
                        let h = if height == 0 { banner.logical_h } else { height };
                        banner.configured = Some((w, h));
                        present_config_error_banner(
                            &mut client,
                            gpu.as_mut(),
                            banner,
                            &config,
                            &tema_ipc.state().config_errors,
                            Some(serial),
                            w,
                            h,
                        )?;
                    }
                }
                ShellEvent::LayerClosed { surface_id } => {
                    log::info!("layer closed: surface={surface_id}");
                    if let Some(modal) = polkit_modal.as_ref() {
                        if backdrop.surface_id() == Some(surface_id)
                            || modal.ids.surface_id == surface_id
                        {
                            let cookie = modal.request.cookie.clone();
                            dbus.send_polkit(PolkitCommand::Cancel { cookie: cookie.clone() });
                            cancelled_polkit_cookie = Some(cookie);
                            close_polkit_modal(
                                &mut polkit_modal,
                                &mut backdrop,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                            continue;
                        }
                    }
                    if pinentry_modal.as_ref().is_some_and(|m| {
                        backdrop.surface_id() == Some(surface_id) || m.ids.surface_id == surface_id
                    }) {
                        finish_pinentry_modal(
                            &mut pinentry_modal,
                            Some(PinentryReply::Cancelled),
                            &mut backdrop,
                            &polkit_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &tray_menu_popup,
                            &launcher_popup,
                            &audio_popup,
                            &mut client,
                        );
                        continue;
                    }
                    if let Some(modal) = anr_modal.as_ref() {
                        if backdrop.surface_id() == Some(surface_id)
                            || modal.ids.surface_id == surface_id
                        {
                            let window_id = modal.window.window_id;
                            if let Err(err) = tema_ipc
                                .send_request(&tema_ipc::Request::WaitWindow { id: window_id })
                            {
                                log::warn!("WaitWindow({window_id}) failed: {err}");
                            }
                            dismissed_anr_window_id = Some(window_id);
                            close_anr_modal(
                                &mut anr_modal,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                            continue;
                        }
                    }
                    if luks_modal.as_ref().is_some_and(|m| {
                        backdrop.surface_id() == Some(surface_id) || m.ids.surface_id == surface_id
                    }) {
                        close_luks_modal(
                            &mut luks_modal,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &control_center,
                            &tray_menu_popup,
                            &launcher_popup,
                            &audio_popup,
                            &mut client,
                        );
                        continue;
                    }
                    if backdrop.surface_id() == Some(surface_id) {
                        close_backdrop_popups(
                            &mut control_center,
                            &mut tray_menu_popup,
                            &mut launcher_popup,
                            &mut audio_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut client,
                            &dbus,
                            &mut pending_tray_menu_anchor,
                        );
                        continue;
                    }
                    if monitor_popup
                        .as_ref()
                        .is_some_and(|m| m.ids.surface_id == surface_id)
                    {
                        close_monitor_popup(
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut collector,
                            &mut client,
                        );
                        continue;
                    }
                    if media_popup
                        .as_ref()
                        .is_some_and(|m| m.ids.surface_id == surface_id)
                    {
                        close_media_popup(&mut media_popup, &mut media_hover, &mut client);
                        continue;
                    }
                    if control_center
                        .as_ref()
                        .is_some_and(|cc| cc.ids.surface_id == surface_id)
                    {
                        close_control_center(
                            &mut control_center,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &tray_menu_popup,
                            &launcher_popup,
                            &audio_popup,
                            &mut client,
                            &dbus,
                        );
                        continue;
                    }
                    if audio_popup
                        .as_ref()
                        .is_some_and(|ap| ap.ids.surface_id == surface_id)
                    {
                        close_audio_popup(
                            &mut audio_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &tray_menu_popup,
                            &launcher_popup,
                            &mut client,
                        );
                        continue;
                    }
                    if tray_menu_popup
                        .as_ref()
                        .is_some_and(|m| m.ids.surface_id == surface_id)
                    {
                        close_tray_menu_popup(
                            &mut tray_menu_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &launcher_popup,
                            &audio_popup,
                            &mut client,
                            &dbus,
                            &mut pending_tray_menu_anchor,
                            true,
                        );
                        continue;
                    }
                    if launcher_popup
                        .as_ref()
                        .is_some_and(|l| l.ids.surface_id == surface_id)
                    {
                        close_launcher(
                            &mut launcher_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &tray_menu_popup,
                            &audio_popup,
                            &mut client,
                        );
                        continue;
                    }
                    if preview_popup
                        .as_ref()
                        .is_some_and(|p| p.ids.surface_id == surface_id)
                    {
                        close_preview_popup(
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut client,
                        );
                        continue;
                    }
                    if switcher_popup
                        .as_ref()
                        .is_some_and(|s| s.ids.surface_id == surface_id)
                    {
                        close_window_switcher(&mut switcher_popup, &mut client);
                        continue;
                    }
                    if notif_surface
                        .as_ref()
                        .is_some_and(|n| n.ids.surface_id == surface_id)
                    {
                        close_notification_surface(
                            &mut notif_surface,
                            &mut notif_hover_pause,
                            &mut client,
                        );
                        continue;
                    }
                    if screenshot_overlay
                        .as_ref()
                        .is_some_and(|o| o.ids.surface_id == surface_id)
                    {
                        cleanup_screenshot_overlay(&mut screenshot_overlay, &mut client);
                        continue;
                    }
                    if window_inspector
                        .as_ref()
                        .is_some_and(|o| o.ids.surface_id == surface_id)
                    {
                        cleanup_window_inspector(&mut window_inspector, &mut client);
                        continue;
                    }
                    if screenshot_countdown
                        .as_ref()
                        .is_some_and(|c| c.ids.surface_id == surface_id)
                    {
                        cleanup_screenshot_countdown(&mut screenshot_countdown, &mut client);
                        continue;
                    }
                    if anr_badge
                        .as_ref()
                        .is_some_and(|b| b.ids.surface_id == surface_id)
                    {
                        cleanup_anr_badge(&mut anr_badge, &mut client);
                        continue;
                    }
                    if screenshot_feedback
                        .as_ref()
                        .is_some_and(|fb| fb.ids.surface_id == surface_id)
                    {
                        cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                        continue;
                    }
                    if config_error_banner
                        .as_ref()
                        .is_some_and(|b| b.ids.surface_id == surface_id)
                    {
                        cleanup_config_error_banner(&mut config_error_banner, &mut client);
                        continue;
                    }
                    let mut idx = 0;
                    while idx < bars.len() {
                        if bars[idx].ids.surface_id == surface_id {
                            let mut bar = bars.remove(idx);
                            cleanup_bar(&mut bar, &mut client);
                        } else {
                            idx += 1;
                        }
                    }
                    let mut idx = 0;
                    while idx < wallpapers.len() {
                        if wallpapers[idx].ids.surface_id == surface_id {
                            let mut wp = wallpapers.remove(idx);
                            cleanup_wallpaper(&mut wp, &mut client);
                        } else {
                            idx += 1;
                        }
                    }
                }
                ShellEvent::FractionalScale { surface_id, scale_120 } => {
                    log::info!(
                        "fractional scale: surface={surface_id} scale_120={scale_120} ({:.2}x)",
                        scale_120 as f64 / 120.0
                    );
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.scale_120 = scale_120;
                        if let Some((w, h)) = bar.configured {
                            present_bar(
                                &mut client,
                                gpu.as_mut(),
                                bar,
                                &config,
                                tema_ipc.state(),
                                &tray_icon_textures,
                                &media_art_tex,
                                None,
                                w,
                                h,
                                bar.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(wp) = wallpapers
                        .iter_mut()
                        .find(|w| w.ids.surface_id == surface_id)
                    {
                        wp.scale_120 = scale_120;
                        if let Some((w, h)) = wp.configured {
                            present_wallpaper(&mut client, gpu.as_mut(), wp, &config, None, w, h)?;
                        }
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        monitor.scale_120 = scale_120;
                        if let Some((w, h)) = monitor.configured {
                            present_monitor(
                                &mut client,
                                gpu.as_mut(),
                                monitor,
                                &config,
                                &collector,
                                None,
                                w,
                                h,
                                monitor.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(media) = media_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        media.scale_120 = scale_120;
                        if let Some((w, h)) = media.configured {
                            present_media_popup(
                                &mut client,
                                gpu.as_mut(),
                                media,
                                &config,
                                &dbus_snap.media,
                                &media_art_tex,
                                Instant::now(),
                                None,
                                w,
                                h,
                                media.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(cc) = control_center
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        cc.scale_120 = scale_120;
                        if let Some((w, h)) = cc.configured {
                            let audio_state = audio.state();
                            present_control_center(
                                &mut client,
                                gpu.as_mut(),
                                cc,
                                &config,
                                &audio_state,
                                &dbus_snap,
                                tema_ipc.state(),
                                None,
                                w,
                                h,
                                cc.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(ap) = audio_popup
                        .as_mut()
                        .filter(|a| a.ids.surface_id == surface_id)
                    {
                        ap.scale_120 = scale_120;
                        if let Some((w, h)) = ap.configured {
                            let audio_state = audio.state();
                            present_audio_popup(
                                &mut client,
                                gpu.as_mut(),
                                ap,
                                &config,
                                &audio_state,
                                None,
                                w,
                                h,
                                ap.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(menu) = tray_menu_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        menu.scale_120 = scale_120;
                        if let Some((w, h)) = menu.configured {
                            present_tray_menu(
                                &mut client,
                                gpu.as_mut(),
                                menu,
                                &config,
                                None,
                                w,
                                h,
                                menu.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(preview) = preview_popup
                        .as_mut()
                        .filter(|p| p.ids.surface_id == surface_id)
                    {
                        preview.scale_120 = scale_120;
                        if let Some((w, h)) = preview.configured {
                            present_preview(
                                &mut client,
                                gpu.as_mut(),
                                preview,
                                &config,
                                None,
                                w,
                                h,
                                preview.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(switcher) = switcher_popup
                        .as_mut()
                        .filter(|s| s.ids.surface_id == surface_id)
                    {
                        switcher.scale_120 = scale_120;
                        switcher.dirty = true;
                        if let Some((w, h)) = switcher.configured {
                            present_window_switcher(
                                &mut client,
                                gpu.as_mut(),
                                switcher,
                                &config,
                                &mut launcher_icons,
                                Instant::now(),
                                None,
                                w,
                                h,
                            )?;
                        }
                    } else if let Some(notif) = notif_surface
                        .as_mut()
                        .filter(|n| n.ids.surface_id == surface_id)
                    {
                        notif.scale_120 = scale_120;
                        if let Some((w, h)) = notif.configured {
                            let closing = dbus_snap.notifications.active.is_empty();
                            let toasts = if !closing {
                                dbus_snap.notifications.active.clone()
                            } else {
                                notif.last_toasts.clone()
                            };
                            let expiring = !closing
                                && has_expiring_visible_toast(
                                    &dbus_snap.notifications,
                                    &config.notifications,
                                    &notif_hover_pause,
                                );
                            present_notifications(
                                &mut client,
                                gpu.as_mut(),
                                notif,
                                &config,
                                &toasts,
                                &notif_hover_pause,
                                Instant::now(),
                                None,
                                w,
                                h,
                                expiring || notif.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(modal) = polkit_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.scale_120 = scale_120;
                        if let Some((w, h)) = modal.configured {
                            present_polkit_modal(
                                &mut client,
                                gpu.as_mut(),
                                modal,
                                &config,
                                None,
                                w,
                                h,
                                modal.view.is_animating() || modal.password.is_animating(),
                            )?;
                        }
                    } else if let Some(modal) = pinentry_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.scale_120 = scale_120;
                        if let Some((w, h)) = modal.configured {
                            present_pinentry_modal(
                                &mut client,
                                gpu.as_mut(),
                                modal,
                                &config,
                                None,
                                w,
                                h,
                                modal.view.is_animating() || modal.state.is_animating(),
                            )?;
                        }
                    } else if let Some(modal) = anr_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.scale_120 = scale_120;
                        if let Some((w, h)) = modal.configured {
                            present_anr_modal(
                                &mut client,
                                gpu.as_mut(),
                                modal,
                                &config,
                                None,
                                w,
                                h,
                                modal.view.is_animating(),
                            )?;
                        }
                    } else if let Some(modal) = luks_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.scale_120 = scale_120;
                        if let Some((w, h)) = modal.configured {
                            present_luks_modal(
                                &mut client,
                                gpu.as_mut(),
                                modal,
                                &config,
                                None,
                                w,
                                h,
                                modal.view.is_animating() || modal.password.is_animating(),
                            )?;
                        }
                    } else if let Some(launcher) = launcher_popup
                        .as_mut()
                        .filter(|l| l.ids.surface_id == surface_id)
                    {
                        launcher.scale_120 = scale_120;
                        if let Some((w, h)) = launcher.configured {
                            let active = launcher.view.tick(Instant::now());
                            present_launcher(
                                &mut client,
                                gpu.as_mut(),
                                launcher,
                                &config,
                                &mut launcher_icons,
                                None,
                                w,
                                h,
                                active,
                            )?;
                        }
                    } else if let Some(ov) = screenshot_overlay
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        let old_scale = effective_scale(&ov.ids, ov.scale_120);
                        ov.scale_120 = scale_120;
                        let new_scale = effective_scale(&ov.ids, ov.scale_120);
                        if (new_scale - old_scale).abs() > 0.001 {
                            ov.view.rescale_targets(new_scale / old_scale);
                        }
                        if let Some((w, h)) = ov.configured {
                            present_screenshot_overlay(
                                &mut client,
                                gpu.as_mut(),
                                ov,
                                &config,
                                None,
                                w,
                                h,
                            )?;
                        }
                    } else if let Some(ov) = window_inspector
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        let old_scale = effective_scale(&ov.ids, ov.scale_120);
                        ov.scale_120 = scale_120;
                        let new_scale = effective_scale(&ov.ids, ov.scale_120);
                        if (new_scale - old_scale).abs() > 0.001 {
                            ov.view.rescale_targets(new_scale / old_scale);
                        }
                        if let Some((w, h)) = ov.configured {
                            present_window_inspector(
                                &mut client,
                                gpu.as_mut(),
                                ov,
                                &config,
                                None,
                                w,
                                h,
                                Instant::now(),
                            )?;
                        }
                    } else if let Some(cd) = screenshot_countdown
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        cd.scale_120 = scale_120;
                        cd.dirty = true;
                        if !cd.frame_pending {
                            if let Some((w, h)) = cd.configured {
                                let scale_now = Instant::now();
                                if !cd.view.should_hide(scale_now) {
                                    present_screenshot_countdown(
                                        &mut client,
                                        gpu.as_mut(),
                                        cd,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        scale_now,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(badge) = anr_badge
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        badge.scale_120 = scale_120;
                        badge.dirty = true;
                        if !badge.frame_pending {
                            if let Some((w, h)) = badge.configured {
                                present_anr_badge(
                                    &mut client,
                                    gpu.as_mut(),
                                    badge,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    Instant::now(),
                                )?;
                            }
                        }
                    } else if let Some(fb) = screenshot_feedback
                        .as_mut()
                        .filter(|f| f.ids.surface_id == surface_id)
                    {
                        fb.scale_120 = scale_120;
                        fb.dirty = true;
                        if !fb.frame_pending {
                            if let Some((w, h)) = fb.configured {
                                let scale_now = Instant::now();
                                if fb.view.is_finished(scale_now) {
                                    cleanup_screenshot_feedback(
                                        &mut screenshot_feedback,
                                        &mut client,
                                    );
                                } else {
                                    present_screenshot_feedback(
                                        &mut client,
                                        gpu.as_mut(),
                                        fb,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        scale_now,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(banner) = config_error_banner
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        banner.scale_120 = scale_120;
                        banner.dirty = true;
                        if !banner.frame_pending {
                            if let Some((w, h)) = banner.configured {
                                present_config_error_banner(
                                    &mut client,
                                    gpu.as_mut(),
                                    banner,
                                    &config,
                                    &tema_ipc.state().config_errors,
                                    None,
                                    w,
                                    h,
                                )?;
                            }
                        }
                    }
                }
                ShellEvent::BufferReleased { buffer_id } => {
                    let mut handled = false;
                    let mut released_bar_idx = None;
                    let mut released_monitor = false;
                    let mut released_media = false;
                    let mut released_cc = false;
                    let mut released_audio = false;
                    let mut released_menu = false;
                    let mut released_preview = false;
                    let mut released_switcher = false;
                    let mut released_notif = false;
                    let mut released_polkit = false;
                    let mut released_pinentry = false;
                    let mut released_luks = false;
                    let mut released_launcher = false;
                    let mut released_screenshot_overlay = false;
                    let mut released_window_inspector = false;
                    let mut released_screenshot_countdown = false;
                    let mut released_anr_badge = false;
                    let mut released_screenshot_feedback = false;
                    let mut released_config_error_banner = false;
                    if gpu.is_some() {
                        for (idx, bar) in bars.iter_mut().enumerate() {
                            if bar.swapchain.mark_released(buffer_id) {
                                handled = true;
                                released_bar_idx = Some(idx);
                                break;
                            }
                        }
                        if !handled {
                            for wp in &mut wallpapers {
                                if wp.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    break;
                                }
                            }
                        }
                        if !handled {
                            if let Some(monitor) = monitor_popup.as_mut() {
                                if monitor.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_monitor = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(media) = media_popup.as_mut() {
                                if media.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_media = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(cc) = control_center.as_mut() {
                                if cc.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_cc = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(ap) = audio_popup.as_mut() {
                                if ap.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_audio = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(menu) = tray_menu_popup.as_mut() {
                                if menu.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_menu = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(preview) = preview_popup.as_mut() {
                                if preview.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_preview = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(switcher) = switcher_popup.as_mut() {
                                if switcher.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_switcher = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(notif) = notif_surface.as_mut() {
                                if notif.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_notif = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(modal) = polkit_modal.as_mut() {
                                if modal.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_polkit = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(modal) = pinentry_modal.as_mut() {
                                if modal.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_pinentry = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(modal) = anr_modal.as_mut() {
                                if modal.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(modal) = luks_modal.as_mut() {
                                if modal.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_luks = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(launcher) = launcher_popup.as_mut() {
                                if launcher.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_launcher = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(ov) = screenshot_overlay.as_mut() {
                                if ov.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_screenshot_overlay = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(ov) = window_inspector.as_mut() {
                                if ov.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_window_inspector = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(cd) = screenshot_countdown.as_mut() {
                                if cd.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_screenshot_countdown = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(badge) = anr_badge.as_mut() {
                                if badge.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_anr_badge = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(fb) = screenshot_feedback.as_mut() {
                                if fb.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_screenshot_feedback = true;
                                }
                            }
                        }
                        if !handled {
                            if let Some(banner) = config_error_banner.as_mut() {
                                if banner.swapchain.mark_released(buffer_id) {
                                    handled = true;
                                    released_config_error_banner = true;
                                }
                            }
                        }
                    }
                    if !handled {
                        for (idx, bar) in bars.iter_mut().enumerate() {
                            if let Some(pos) = bar
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                bar.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_bar_idx = Some(idx);
                                break;
                            }
                        }
                    }
                    if !handled {
                        for wp in &mut wallpapers {
                            if let Some(pos) = wp
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                wp.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                break;
                            }
                        }
                    }
                    if !handled {
                        if let Some(monitor) = monitor_popup.as_mut() {
                            if let Some(pos) = monitor
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                monitor.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_monitor = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(media) = media_popup.as_mut() {
                            if let Some(pos) = media
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                media.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_media = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(cc) = control_center.as_mut() {
                            if let Some(pos) = cc
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                cc.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_cc = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(ap) = audio_popup.as_mut() {
                            if let Some(pos) = ap
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                ap.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_audio = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(menu) = tray_menu_popup.as_mut() {
                            if let Some(pos) = menu
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                menu.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_menu = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(preview) = preview_popup.as_mut() {
                            if let Some(pos) = preview
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                preview.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_preview = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(switcher) = switcher_popup.as_mut() {
                            if let Some(pos) = switcher
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                switcher.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_switcher = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(notif) = notif_surface.as_mut() {
                            if let Some(pos) = notif
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                notif.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_notif = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(modal) = polkit_modal.as_mut() {
                            if let Some(pos) = modal
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                modal.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_polkit = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(modal) = pinentry_modal.as_mut() {
                            if let Some(pos) = modal
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                modal.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_pinentry = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(modal) = anr_modal.as_mut() {
                            if let Some(pos) = modal
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                modal.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(modal) = luks_modal.as_mut() {
                            if let Some(pos) = modal
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                modal.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_luks = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(launcher) = launcher_popup.as_mut() {
                            if let Some(pos) = launcher
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                launcher.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_launcher = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(ov) = screenshot_overlay.as_mut() {
                            if let Some(pos) = ov
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                ov.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                handled = true;
                                released_screenshot_overlay = true;
                            }
                        }
                    }
                    if !handled {
                        if let Some(ov) = window_inspector.as_mut() {
                            if let Some(pos) = ov
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                ov.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                released_window_inspector = true;
                            }
                        }
                    }
                    if let Some(idx) = released_bar_idx {
                        let bar = &mut bars[idx];
                        if bar.view.has_active_animations() && !bar.frame_pending {
                            let changed = bar.view.step_animations(Instant::now());
                            let active = bar.view.has_active_animations();
                            if changed || active {
                                if let Some((w, h)) = bar.configured {
                                    present_bar(
                                        &mut client,
                                        gpu.as_mut(),
                                        bar,
                                        &config,
                                        tema_ipc.state(),
                                        &tray_icon_textures,
                                        &media_art_tex,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            }
                        }
                    }
                    if released_monitor {
                        if let Some(monitor) = monitor_popup.as_mut() {
                            if (monitor.view.has_active_animations() || monitor.closing)
                                && !monitor.frame_pending
                            {
                                let changed = monitor.view.step_animations(Instant::now());
                                if monitor.view.is_fully_closed() {
                                    close_monitor_popup(
                                        &mut monitor_popup,
                                        &mut monitor_hover,
                                        &mut collector,
                                        &mut client,
                                    );
                                } else {
                                    let active = monitor.view.has_active_animations();
                                    if changed || active {
                                        if let Some((w, h)) = monitor.configured {
                                            present_monitor(
                                                &mut client,
                                                gpu.as_mut(),
                                                monitor,
                                                &config,
                                                &collector,
                                                None,
                                                w,
                                                h,
                                                active,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if released_media {
                        if let Some(media) = media_popup.as_mut() {
                            if (media.view.has_active_animations() || media.closing)
                                && !media.frame_pending
                            {
                                let release_now = Instant::now();
                                let changed = media.view.step_animations(release_now);
                                if media.view.is_fully_closed() {
                                    close_media_popup(
                                        &mut media_popup,
                                        &mut media_hover,
                                        &mut client,
                                    );
                                } else {
                                    let active = media.view.has_active_animations();
                                    if changed || active {
                                        if let Some((w, h)) = media.configured {
                                            present_media_popup(
                                                &mut client,
                                                gpu.as_mut(),
                                                media,
                                                &config,
                                                &dbus_snap.media,
                                                &media_art_tex,
                                                release_now,
                                                None,
                                                w,
                                                h,
                                                active,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if released_cc {
                        if let Some(cc) = control_center.as_mut() {
                            if (cc.view.has_active_animations() || cc.closing || cc.dirty)
                                && !cc.frame_pending
                            {
                                let changed = cc.view.step_animations(Instant::now());
                                if cc.view.is_fully_closed() {
                                    close_control_center(
                                        &mut control_center,
                                        &mut backdrop,
                                        &polkit_modal,
                                        &pinentry_modal,
                                        &anr_modal,
                                        &luks_modal,
                                        &tray_menu_popup,
                                        &launcher_popup,
                                        &audio_popup,
                                        &mut client,
                                        &dbus,
                                    );
                                } else {
                                    let active = cc.view.has_active_animations();
                                    if changed || active || cc.dirty {
                                        if let Some((w, h)) = cc.configured {
                                            let audio_state = audio.state();
                                            present_control_center(
                                                &mut client,
                                                gpu.as_mut(),
                                                cc,
                                                &config,
                                                &audio_state,
                                                &dbus_snap,
                                                tema_ipc.state(),
                                                None,
                                                w,
                                                h,
                                                active || cc.view.dragging_slider().is_some(),
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if released_audio {
                        if let Some(ap) = audio_popup.as_mut() {
                            if (ap.view.has_active_animations() || ap.closing || ap.dirty)
                                && !ap.frame_pending
                            {
                                let changed = ap.view.step_animations(Instant::now());
                                if ap.view.is_fully_closed() {
                                    close_audio_popup(
                                        &mut audio_popup,
                                        &mut backdrop,
                                        &polkit_modal,
                                        &pinentry_modal,
                                        &anr_modal,
                                        &luks_modal,
                                        &control_center,
                                        &tray_menu_popup,
                                        &launcher_popup,
                                        &mut client,
                                    );
                                } else {
                                    let active = ap.view.has_active_animations();
                                    if changed || active || ap.dirty {
                                        if let Some((w, h)) = ap.configured {
                                            let audio_state = audio.state();
                                            present_audio_popup(
                                                &mut client,
                                                gpu.as_mut(),
                                                ap,
                                                &config,
                                                &audio_state,
                                                None,
                                                w,
                                                h,
                                                active || ap.view.dragging_slider().is_some(),
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if released_menu {
                        if let Some(menu) = tray_menu_popup.as_mut() {
                            if (menu.view.has_active_animations() || menu.closing)
                                && !menu.frame_pending
                            {
                                let changed = menu.view.step_animations(Instant::now());
                                if menu.view.is_fully_closed() {
                                    close_tray_menu_popup(
                                        &mut tray_menu_popup,
                                        &mut backdrop,
                                        &polkit_modal,
                                        &pinentry_modal,
                                        &anr_modal,
                                        &luks_modal,
                                        &control_center,
                                        &launcher_popup,
                                        &audio_popup,
                                        &mut client,
                                        &dbus,
                                        &mut pending_tray_menu_anchor,
                                        false,
                                    );
                                } else {
                                    let active = menu.view.has_active_animations();
                                    if changed || active {
                                        if let Some((w, h)) = menu.configured {
                                            present_tray_menu(
                                                &mut client,
                                                gpu.as_mut(),
                                                menu,
                                                &config,
                                                None,
                                                w,
                                                h,
                                                active,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if released_preview {
                        if let Some(preview) = preview_popup.as_mut() {
                            if (preview.view.has_active_animations() || preview.closing)
                                && !preview.frame_pending
                            {
                                let changed = preview.view.step_animations(Instant::now());
                                if preview.view.is_fully_closed() {
                                    close_preview_popup(
                                        &mut preview_popup,
                                        &mut preview_texture_cache,
                                        &mut client,
                                    );
                                } else {
                                    let active = preview.view.has_active_animations();
                                    if changed || active {
                                        sync_preview_margins(preview, &mut client);
                                        if let Some((w, h)) = preview.configured {
                                            present_preview(
                                                &mut client,
                                                gpu.as_mut(),
                                                preview,
                                                &config,
                                                None,
                                                w,
                                                h,
                                                active,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if released_switcher {
                        if let Some(switcher) = switcher_popup.as_mut() {
                            if switcher.dirty
                                || (!switcher.frame_pending
                                    && switcher.view.has_active_animations())
                            {
                                if let Some((w, h)) = switcher.configured {
                                    let release_now = Instant::now();
                                    switcher.view.step_animations(release_now);
                                    present_window_switcher(
                                        &mut client,
                                        gpu.as_mut(),
                                        switcher,
                                        &config,
                                        &mut launcher_icons,
                                        release_now,
                                        None,
                                        w,
                                        h,
                                    )?;
                                }
                            }
                        }
                    }
                    if released_notif {
                        if let Some(notif) = notif_surface.as_mut() {
                            if !notif.frame_pending {
                                let release_now = Instant::now();
                                let anim_changed = notif.view.step_animations(release_now);
                                if notif.view.is_fully_closed() {
                                    close_notification_surface(
                                        &mut notif_surface,
                                        &mut notif_hover_pause,
                                        &mut client,
                                    );
                                } else {
                                    let anim_active = notif.view.has_active_animations();
                                    let closing = dbus_snap.notifications.active.is_empty();
                                    let expiring = !closing
                                        && has_expiring_visible_toast(
                                            &dbus_snap.notifications,
                                            &config.notifications,
                                            &notif_hover_pause,
                                        );
                                    if anim_changed || anim_active || expiring {
                                        if let Some((w, h)) = notif.configured {
                                            let toasts = if !closing {
                                                dbus_snap.notifications.active.clone()
                                            } else {
                                                notif.last_toasts.clone()
                                            };
                                            present_notifications(
                                                &mut client,
                                                gpu.as_mut(),
                                                notif,
                                                &config,
                                                &toasts,
                                                &notif_hover_pause,
                                                release_now,
                                                None,
                                                w,
                                                h,
                                                anim_active || expiring,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if released_polkit {
                        let mut close_now = false;
                        if let Some(modal) = polkit_modal.as_mut() {
                            if (modal.view.is_animating() || modal.password.is_animating())
                                && !modal.frame_pending
                            {
                                let release_now = Instant::now();
                                let dt = release_now
                                    .saturating_duration_since(modal.last_frame_at)
                                    .as_secs_f32()
                                    .clamp(0.001, 0.05);
                                modal.last_frame_at = release_now;
                                let motion_active = modal.view.tick(release_now);
                                let _ =
                                    backdrop.set_opacity(&mut client, modal.view.open_progress());
                                if modal.view.close_complete() {
                                    close_now = true;
                                } else {
                                    let changed = modal.password.step_animation(dt);
                                    let active = motion_active || modal.password.is_animating();
                                    if changed || active || modal.view.is_closing() {
                                        if let Some((w, h)) = modal.configured {
                                            present_polkit_modal(
                                                &mut client,
                                                gpu.as_mut(),
                                                modal,
                                                &config,
                                                None,
                                                w,
                                                h,
                                                active,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                        if close_now {
                            close_polkit_modal(
                                &mut polkit_modal,
                                &mut backdrop,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                        }
                    }
                    if released_pinentry {
                        let mut close_now = false;
                        if let Some(modal) = pinentry_modal.as_mut() {
                            if (modal.view.is_animating() || modal.state.is_animating())
                                && !modal.frame_pending
                            {
                                let release_now = Instant::now();
                                let dt = release_now
                                    .saturating_duration_since(modal.last_frame_at)
                                    .as_secs_f32()
                                    .clamp(0.001, 0.05);
                                modal.last_frame_at = release_now;
                                let motion_active = modal.view.tick(release_now);
                                let _ =
                                    backdrop.set_opacity(&mut client, modal.view.open_progress());
                                if modal.view.close_complete() {
                                    close_now = true;
                                } else {
                                    let changed = modal.state.step_animations(dt);
                                    let active = motion_active || modal.state.is_animating();
                                    if changed || active || modal.view.is_closing() {
                                        if let Some((w, h)) = modal.configured {
                                            present_pinentry_modal(
                                                &mut client,
                                                gpu.as_mut(),
                                                modal,
                                                &config,
                                                None,
                                                w,
                                                h,
                                                active,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                        if close_now {
                            finish_pinentry_modal(
                                &mut pinentry_modal,
                                None,
                                &mut backdrop,
                                &polkit_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                        }
                    }
                    if released_luks {
                        let mut close_now = false;
                        if let Some(modal) = luks_modal.as_mut() {
                            if (modal.view.is_animating() || modal.password.is_animating())
                                && !modal.frame_pending
                            {
                                let release_now = Instant::now();
                                let dt = release_now
                                    .saturating_duration_since(modal.last_frame_at)
                                    .as_secs_f32()
                                    .clamp(0.001, 0.05);
                                modal.last_frame_at = release_now;
                                let motion_active = modal.view.tick(release_now);
                                let _ =
                                    backdrop.set_opacity(&mut client, modal.view.open_progress());
                                if modal.view.close_complete() {
                                    close_now = true;
                                } else {
                                    let changed = modal.password.step_animation(dt);
                                    let active = motion_active || modal.password.is_animating();
                                    if changed || active || modal.view.is_closing() {
                                        if let Some((w, h)) = modal.configured {
                                            present_luks_modal(
                                                &mut client,
                                                gpu.as_mut(),
                                                modal,
                                                &config,
                                                None,
                                                w,
                                                h,
                                                active,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                        if close_now {
                            close_luks_modal(
                                &mut luks_modal,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                        }
                    }
                    if released_launcher {
                        if let Some(launcher) = launcher_popup.as_mut() {
                            if !launcher.frame_pending {
                                let release_now = Instant::now();
                                let active = launcher.view.tick(release_now);
                                if launcher.view.close_complete() {
                                    close_launcher(
                                        &mut launcher_popup,
                                        &mut key_repeat,
                                        &mut backdrop,
                                        &polkit_modal,
                                        &pinentry_modal,
                                        &anr_modal,
                                        &luks_modal,
                                        &control_center,
                                        &tray_menu_popup,
                                        &audio_popup,
                                        &mut client,
                                    );
                                } else if active {
                                    if let Some((w, h)) = launcher.configured {
                                        present_launcher(
                                            &mut client,
                                            gpu.as_mut(),
                                            launcher,
                                            &config,
                                            &mut launcher_icons,
                                            None,
                                            w,
                                            h,
                                            true,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                    if released_screenshot_overlay {
                        if let Some(ov) = screenshot_overlay.as_mut() {
                            if ov.dirty && !ov.frame_pending {
                                if let Some((w, h)) = ov.configured {
                                    present_screenshot_overlay(
                                        &mut client,
                                        gpu.as_mut(),
                                        ov,
                                        &config,
                                        None,
                                        w,
                                        h,
                                    )?;
                                }
                            }
                        }
                    }
                    if released_window_inspector {
                        if let Some(ov) = window_inspector.as_mut() {
                            if ov.dirty && !ov.frame_pending {
                                if let Some((w, h)) = ov.configured {
                                    present_window_inspector(
                                        &mut client,
                                        gpu.as_mut(),
                                        ov,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        Instant::now(),
                                    )?;
                                }
                            }
                        }
                    }
                    if released_screenshot_countdown {
                        if let Some(cd) = screenshot_countdown.as_mut() {
                            if cd.dirty && !cd.frame_pending {
                                if let Some((w, h)) = cd.configured {
                                    let rel_now = Instant::now();
                                    if !cd.view.should_hide(rel_now) {
                                        present_screenshot_countdown(
                                            &mut client,
                                            gpu.as_mut(),
                                            cd,
                                            &config,
                                            None,
                                            w,
                                            h,
                                            rel_now,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                    if released_anr_badge {
                        if let Some(badge) = anr_badge.as_mut() {
                            if badge.dirty && !badge.frame_pending {
                                if let Some((w, h)) = badge.configured {
                                    present_anr_badge(
                                        &mut client,
                                        gpu.as_mut(),
                                        badge,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        Instant::now(),
                                    )?;
                                }
                            }
                        }
                    }
                    if released_screenshot_feedback {
                        if let Some(fb) = screenshot_feedback.as_mut() {
                            if fb.dirty && !fb.frame_pending {
                                if let Some((w, h)) = fb.configured {
                                    let rel_now = Instant::now();
                                    if fb.view.is_finished(rel_now) {
                                        cleanup_screenshot_feedback(
                                            &mut screenshot_feedback,
                                            &mut client,
                                        );
                                    } else {
                                        present_screenshot_feedback(
                                            &mut client,
                                            gpu.as_mut(),
                                            fb,
                                            &config,
                                            None,
                                            w,
                                            h,
                                            rel_now,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                    if released_config_error_banner {
                        if let Some(banner) = config_error_banner.as_mut() {
                            if banner.dirty && !banner.frame_pending {
                                if let Some((w, h)) = banner.configured {
                                    present_config_error_banner(
                                        &mut client,
                                        gpu.as_mut(),
                                        banner,
                                        &config,
                                        &tema_ipc.state().config_errors,
                                        None,
                                        w,
                                        h,
                                    )?;
                                }
                            }
                        }
                    }
                }
                ShellEvent::PointerEnter { surface_id, serial, x, y } => {
                    log::debug!(
                        "pointer enter: surface={surface_id} serial={serial} ({x:.1}, {y:.1})"
                    );
                    if let Some(bar_idx) = bars.iter().position(|b| b.ids.surface_id == surface_id)
                    {
                        let enter_now = Instant::now();
                        let bar = &mut bars[bar_idx];
                        bar.pointer_enter_serial = Some(serial);
                        let scale = effective_scale(&bar.ids, bar.scale_120);
                        let hit = bar.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        bar.last_cursor_shape = Some(shape);
                        if bar.view.set_hovered(hit, enter_now) {
                            if let Some((w, h)) = bar.configured {
                                present_bar(
                                    &mut client,
                                    gpu.as_mut(),
                                    bar,
                                    &config,
                                    tema_ipc.state(),
                                    &tray_icon_textures,
                                    &media_art_tex,
                                    None,
                                    w,
                                    h,
                                    bar.view.has_active_animations(),
                                )?;
                            }
                        }
                        handle_bar_hover(
                            &bars[bar_idx],
                            hit,
                            enter_now,
                            &config,
                            tema_ipc.state(),
                            &mut client,
                            gpu.as_mut(),
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut media_popup,
                            &mut media_hover,
                            &preview_aspect_ratios,
                        )?;
                        handle_bar_monitor_hover(
                            bar_idx,
                            hit,
                            enter_now,
                            &config,
                            &mut client,
                            gpu.as_mut(),
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut media_popup,
                            &mut media_hover,
                            &mut control_center,
                            &mut audio_popup,
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut tray_menu_popup,
                            &mut pending_tray_menu_anchor,
                            &launcher_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut collector,
                            &dbus,
                            &mut next_sample_at,
                            &mut bars,
                            &mut bars_dirty,
                        )?;
                        handle_bar_media_hover(
                            bar_idx,
                            hit,
                            enter_now,
                            &config,
                            &mut client,
                            gpu.as_mut(),
                            &mut media_popup,
                            &mut media_hover,
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut control_center,
                            &mut audio_popup,
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut tray_menu_popup,
                            &mut pending_tray_menu_anchor,
                            &launcher_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut collector,
                            &dbus,
                            &dbus_snap.media,
                            &media_art_tex,
                            &bars,
                        )?;
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let enter_now = Instant::now();
                        monitor_hover.on_enter_popup();
                        if monitor.closing && !monitor_hover.pinned {
                            monitor.closing = false;
                            monitor
                                .view
                                .set_open(true, config.animations.style, enter_now);
                            if let Some((w, h)) = monitor.configured {
                                present_monitor(
                                    &mut client,
                                    gpu.as_mut(),
                                    monitor,
                                    &config,
                                    &collector,
                                    None,
                                    w,
                                    h,
                                    monitor.view.has_active_animations(),
                                )?;
                            }
                        }
                        monitor.pointer_enter_serial = Some(serial);
                        monitor.pointer_pos = Some((x, y));
                        let scale = effective_scale(&monitor.ids, monitor.scale_120);
                        let hit = monitor
                            .view
                            .hit_test((x as f32) * scale, (y as f32) * scale);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        monitor.last_cursor_shape = Some(shape);
                    } else if let Some(media) = media_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        let enter_now = Instant::now();
                        media_hover.on_enter_popup();
                        if media.closing && !media_hover.pinned {
                            media.closing = false;
                            media
                                .view
                                .set_open(true, config.animations.style, enter_now);
                            if let Some((w, h)) = media.configured {
                                present_media_popup(
                                    &mut client,
                                    gpu.as_mut(),
                                    media,
                                    &config,
                                    &dbus_snap.media,
                                    &media_art_tex,
                                    enter_now,
                                    None,
                                    w,
                                    h,
                                    media.view.has_active_animations(),
                                )?;
                            }
                        }
                        media.pointer_enter_serial = Some(serial);
                        media.pointer_pos = Some((x, y));
                        let scale = effective_scale(&media.ids, media.scale_120);
                        let hit = media.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        media.last_cursor_shape = Some(shape);
                    } else if let Some(cc) = control_center
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        cc.pointer_enter_serial = Some(serial);
                        cc.pointer_pos = Some((x, y));
                        let scale = effective_scale(&cc.ids, cc.scale_120);
                        let hit = cc.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        let shape = if hit.is_some() || cc.view.dragging_slider().is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        cc.last_cursor_shape = Some(shape);
                    } else if let Some(ap) = audio_popup
                        .as_mut()
                        .filter(|a| a.ids.surface_id == surface_id)
                    {
                        ap.pointer_enter_serial = Some(serial);
                        ap.pointer_pos = Some((x, y));
                        let scale = effective_scale(&ap.ids, ap.scale_120);
                        let hit = ap.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        let shape = if hit.is_some() || ap.view.dragging_slider().is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        ap.last_cursor_shape = Some(shape);
                    } else if let Some(menu) = tray_menu_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        menu.pointer_enter_serial = Some(serial);
                        menu.pointer_pos = Some((x, y));
                        let scale = effective_scale(&menu.ids, menu.scale_120);
                        let hit = menu.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        menu.last_cursor_shape = Some(shape);
                        let hovered_id = hit.map(|TrayMenuAction::ClickItem(id)| id);
                        if menu.view.set_hovered(hovered_id) {
                            if let Some((w, h)) = menu.configured {
                                present_tray_menu(
                                    &mut client,
                                    gpu.as_mut(),
                                    menu,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    menu.view.has_active_animations(),
                                )?;
                            }
                        }
                    } else if let Some(preview) = preview_popup
                        .as_mut()
                        .filter(|p| p.ids.surface_id == surface_id)
                    {
                        preview.pointer_inside = true;
                        preview.close_at = None;
                        let mut needs_present = false;
                        if preview.closing {
                            preview.closing = false;
                            preview
                                .view
                                .set_open(true, config.animations.style, Instant::now());
                            needs_present = true;
                        }
                        preview.pointer_enter_serial = Some(serial);
                        preview.pointer_pos = Some((x, y));
                        let scale = effective_scale(&preview.ids, preview.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        if preview.view.set_hovered(phys_x, phys_y, Instant::now()) {
                            needs_present = true;
                        }
                        if needs_present {
                            if let Some((w, h)) = preview.configured {
                                present_preview(
                                    &mut client,
                                    gpu.as_mut(),
                                    preview,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    preview.view.has_active_animations(),
                                )?;
                            }
                        }
                        let hit = preview.view.hit_test(phys_x, phys_y);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        preview.last_cursor_shape = Some(shape);
                    } else if let Some(switcher) = switcher_popup
                        .as_mut()
                        .filter(|s| s.ids.surface_id == surface_id)
                    {
                        switcher.pointer_enter_serial = Some(serial);
                        switcher.pointer_pos = Some((x, y));
                        let scale = effective_scale(&switcher.ids, switcher.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        if switcher.view.set_hovered(phys_x, phys_y) {
                            switcher.dirty = true;
                        }
                        let hit = switcher.view.hit_test(phys_x, phys_y);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        switcher.last_cursor_shape = Some(shape);
                        if switcher.dirty {
                            if let Some((w, h)) = switcher.configured {
                                present_window_switcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    switcher,
                                    &config,
                                    &mut launcher_icons,
                                    Instant::now(),
                                    None,
                                    w,
                                    h,
                                )?;
                            }
                        }
                    } else if let Some(notif) = notif_surface
                        .as_mut()
                        .filter(|n| n.ids.surface_id == surface_id)
                    {
                        notif.pointer_enter_serial = Some(serial);
                        notif.pointer_pos = Some((x, y));
                        if config.notifications.pause_on_hover {
                            notif_hover_pause.pause(Instant::now());
                        }
                        let scale = effective_scale(&notif.ids, notif.scale_120);
                        let hit = notif.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        notif.last_cursor_shape = Some(shape);
                    } else if let Some(modal) = polkit_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = Some(serial);
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        let shape = if polkit_hit_is_interactive(
                            modal,
                            (x as f32) * scale,
                            (y as f32) * scale,
                        ) {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        modal.last_cursor_shape = Some(shape);
                    } else if let Some(modal) = pinentry_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = Some(serial);
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        let shape = if modal
                            .view
                            .hit_test((x as f32) * scale, (y as f32) * scale)
                            .is_some()
                        {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        modal.last_cursor_shape = Some(shape);
                    } else if let Some(modal) = anr_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = Some(serial);
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        let shape = if modal
                            .view
                            .hit_test((x as f32) * scale, (y as f32) * scale)
                            .is_some()
                        {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        modal.last_cursor_shape = Some(shape);
                    } else if let Some(modal) = luks_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = Some(serial);
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        let shape = if luks_hit_is_interactive(
                            modal,
                            (x as f32) * scale,
                            (y as f32) * scale,
                        ) {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        modal.last_cursor_shape = Some(shape);
                    } else if let Some(launcher) = launcher_popup
                        .as_mut()
                        .filter(|l| l.ids.surface_id == surface_id)
                    {
                        launcher.pointer_enter_serial = Some(serial);
                        launcher.pointer_pos = Some((x, y));
                        let scale = effective_scale(&launcher.ids, launcher.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        let hit = launcher.view.hit_test(phys_x, phys_y);
                        let shape = if hit.is_some() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        launcher.last_cursor_shape = Some(shape);
                        if !launcher.view.is_closing() && launcher.view.set_hover(phys_x, phys_y) {
                            if let Some((w, h)) = launcher.configured {
                                let active = launcher.view.tick(Instant::now());
                                present_launcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    launcher,
                                    &config,
                                    &mut launcher_icons,
                                    None,
                                    w,
                                    h,
                                    active,
                                )?;
                            }
                        }
                    } else if let Some(ov) = screenshot_overlay
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.pointer_enter_serial = Some(serial);
                        ov.pointer_pos = Some((x, y));
                        let shape = if ov.view.is_window_pick() {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_CROSSHAIR
                        };
                        client.set_cursor_shape(serial, shape);
                        ov.last_cursor_shape = Some(shape);
                        let scale = effective_scale(&ov.ids, ov.scale_120);
                        if ov.view.on_motion((x as f32) * scale, (y as f32) * scale) {
                            ov.dirty = true;
                            if !ov.frame_pending {
                                if let Some((w, h)) = ov.configured {
                                    present_screenshot_overlay(
                                        &mut client,
                                        gpu.as_mut(),
                                        ov,
                                        &config,
                                        None,
                                        w,
                                        h,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(ov) = window_inspector
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.pointer_enter_serial = Some(serial);
                        ov.pointer_pos = Some((x, y));
                        let scale = effective_scale(&ov.ids, ov.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        let shape = window_inspector_cursor_shape(&ov.view, phys_x, phys_y);
                        client.set_cursor_shape(serial, shape);
                        ov.last_cursor_shape = Some(shape);
                        if ov.view.on_motion(phys_x, phys_y) {
                            ov.dirty = true;
                            if !ov.frame_pending {
                                if let Some((w, h)) = ov.configured {
                                    present_window_inspector(
                                        &mut client,
                                        gpu.as_mut(),
                                        ov,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        Instant::now(),
                                    )?;
                                }
                            }
                        }
                    } else if let Some(fb) = screenshot_feedback
                        .as_mut()
                        .filter(|f| f.ids.surface_id == surface_id)
                    {
                        let enter_now = Instant::now();
                        fb.pointer_enter_serial = Some(serial);
                        let interactive = fb.view.is_card_interactive(enter_now);
                        let shape = if interactive {
                            wp_cursor_shape_device_v1::SHAPE_POINTER
                        } else {
                            wp_cursor_shape_device_v1::SHAPE_DEFAULT
                        };
                        client.set_cursor_shape(serial, shape);
                        fb.last_cursor_shape = Some(shape);
                        if fb.view.set_hovered(interactive) {
                            fb.dirty = true;
                            if fb.view.is_finished(enter_now) {
                                cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                            } else if !fb.frame_pending {
                                if let Some((w, h)) = fb.configured {
                                    present_screenshot_feedback(
                                        &mut client,
                                        gpu.as_mut(),
                                        fb,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        enter_now,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(banner) = config_error_banner
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        banner.pointer_enter_serial = Some(serial);
                        let shape = wp_cursor_shape_device_v1::SHAPE_POINTER;
                        client.set_cursor_shape(serial, shape);
                        banner.last_cursor_shape = Some(shape);
                        if banner.view.set_hovered(true) {
                            banner.dirty = true;
                            if !banner.frame_pending {
                                if let Some((w, h)) = banner.configured {
                                    present_config_error_banner(
                                        &mut client,
                                        gpu.as_mut(),
                                        banner,
                                        &config,
                                        &tema_ipc.state().config_errors,
                                        None,
                                        w,
                                        h,
                                    )?;
                                }
                            }
                        }
                    } else {
                        client.set_cursor_shape(serial, wp_cursor_shape_device_v1::SHAPE_DEFAULT);
                    }
                }
                ShellEvent::PointerLeave { surface_id } => {
                    log::debug!("pointer leave: surface={surface_id}");
                    let leave_now = Instant::now();
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.pointer_enter_serial = None;
                        bar.last_cursor_shape = None;
                        if bar.view.set_hovered(None, leave_now) {
                            if let Some((w, h)) = bar.configured {
                                present_bar(
                                    &mut client,
                                    gpu.as_mut(),
                                    bar,
                                    &config,
                                    tema_ipc.state(),
                                    &tray_icon_textures,
                                    &media_art_tex,
                                    None,
                                    w,
                                    h,
                                    bar.view.has_active_animations(),
                                )?;
                            }
                        }
                        if let Some(preview) = preview_popup.as_mut() {
                            if !preview.pointer_inside && !preview.closing {
                                preview
                                    .close_at
                                    .get_or_insert(leave_now + PREVIEW_GRACE_DURATION);
                            }
                        }
                        monitor_hover.on_leave_pill(
                            monitor_popup.as_ref().is_some_and(|m| !m.closing),
                            leave_now,
                        );
                        media_hover.on_leave_pill(
                            media_popup.as_ref().is_some_and(|m| !m.closing),
                            leave_now,
                        );
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        monitor.pointer_enter_serial = None;
                        monitor.last_cursor_shape = None;
                        monitor.pointer_pos = None;
                        monitor_hover.on_leave_popup(!monitor.closing, leave_now);
                    } else if let Some(media) = media_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        media.pointer_enter_serial = None;
                        media.last_cursor_shape = None;
                        media.pointer_pos = None;
                        media_hover.on_leave_popup(!media.closing, leave_now);
                    } else if let Some(cc) = control_center
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        cc.pointer_enter_serial = None;
                        cc.last_cursor_shape = None;
                        cc.pointer_pos = None;
                    } else if let Some(ap) = audio_popup
                        .as_mut()
                        .filter(|a| a.ids.surface_id == surface_id)
                    {
                        ap.pointer_enter_serial = None;
                        ap.last_cursor_shape = None;
                        if ap.view.dragging_slider().is_none() {
                            ap.pointer_pos = None;
                        }
                    } else if let Some(menu) = tray_menu_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        menu.pointer_enter_serial = None;
                        menu.last_cursor_shape = None;
                        menu.pointer_pos = None;
                        if menu.view.set_hovered(None) {
                            if let Some((w, h)) = menu.configured {
                                present_tray_menu(
                                    &mut client,
                                    gpu.as_mut(),
                                    menu,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    menu.view.has_active_animations(),
                                )?;
                            }
                        }
                    } else if let Some(preview) = preview_popup
                        .as_mut()
                        .filter(|p| p.ids.surface_id == surface_id)
                    {
                        preview.pointer_inside = false;
                        preview.pointer_enter_serial = None;
                        preview.last_cursor_shape = None;
                        preview.pointer_pos = None;
                        if preview.view.clear_hover(leave_now) {
                            if let Some((w, h)) = preview.configured {
                                present_preview(
                                    &mut client,
                                    gpu.as_mut(),
                                    preview,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    preview.view.has_active_animations(),
                                )?;
                            }
                        }
                        if !preview.closing {
                            preview
                                .close_at
                                .get_or_insert(leave_now + PREVIEW_GRACE_DURATION);
                        }
                    } else if let Some(switcher) = switcher_popup
                        .as_mut()
                        .filter(|s| s.ids.surface_id == surface_id)
                    {
                        switcher.pointer_enter_serial = None;
                        switcher.last_cursor_shape = None;
                        switcher.pointer_pos = None;
                        if switcher.view.clear_hover() {
                            switcher.dirty = true;
                            if let Some((w, h)) = switcher.configured {
                                present_window_switcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    switcher,
                                    &config,
                                    &mut launcher_icons,
                                    Instant::now(),
                                    None,
                                    w,
                                    h,
                                )?;
                            }
                        }
                    } else if let Some(notif) = notif_surface
                        .as_mut()
                        .filter(|n| n.ids.surface_id == surface_id)
                    {
                        notif.pointer_enter_serial = None;
                        notif.last_cursor_shape = None;
                        notif.pointer_pos = None;
                        if notif_hover_pause.resume(&dbus_snap.notifications.active, leave_now)
                            && has_expiring_visible_toast(
                                &dbus_snap.notifications,
                                &config.notifications,
                                &notif_hover_pause,
                            )
                        {
                            if let Some((w, h)) = notif.configured {
                                present_notifications(
                                    &mut client,
                                    gpu.as_mut(),
                                    notif,
                                    &config,
                                    &dbus_snap.notifications.active,
                                    &notif_hover_pause,
                                    leave_now,
                                    None,
                                    w,
                                    h,
                                    true,
                                )?;
                            }
                        }
                    } else if let Some(modal) = polkit_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = None;
                        modal.last_cursor_shape = None;
                        modal.pointer_pos = None;
                    } else if let Some(modal) = pinentry_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = None;
                        modal.last_cursor_shape = None;
                        modal.pointer_pos = None;
                    } else if let Some(modal) = anr_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = None;
                        modal.last_cursor_shape = None;
                        modal.pointer_pos = None;
                    } else if let Some(modal) = luks_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_enter_serial = None;
                        modal.last_cursor_shape = None;
                        modal.pointer_pos = None;
                    } else if let Some(launcher) = launcher_popup
                        .as_mut()
                        .filter(|l| l.ids.surface_id == surface_id)
                    {
                        launcher.pointer_enter_serial = None;
                        launcher.last_cursor_shape = None;
                        launcher.pointer_pos = None;
                        if launcher.view.clear_hover() {
                            if let Some((w, h)) = launcher.configured {
                                let active = launcher.view.tick(leave_now);
                                present_launcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    launcher,
                                    &config,
                                    &mut launcher_icons,
                                    None,
                                    w,
                                    h,
                                    active,
                                )?;
                            }
                        }
                    } else if let Some(ov) = screenshot_overlay
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.pointer_enter_serial = None;
                        ov.last_cursor_shape = None;
                        ov.pointer_pos = None;
                    } else if let Some(ov) = window_inspector
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.pointer_enter_serial = None;
                        ov.last_cursor_shape = None;
                        ov.pointer_pos = None;
                    } else if let Some(fb) = screenshot_feedback
                        .as_mut()
                        .filter(|f| f.ids.surface_id == surface_id)
                    {
                        fb.pointer_enter_serial = None;
                        fb.last_cursor_shape = None;
                        if fb.view.set_hovered(false) {
                            fb.dirty = true;
                            if fb.view.is_finished(leave_now) {
                                cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                            } else if !fb.frame_pending {
                                if let Some((w, h)) = fb.configured {
                                    present_screenshot_feedback(
                                        &mut client,
                                        gpu.as_mut(),
                                        fb,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        leave_now,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(banner) = config_error_banner
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        banner.pointer_enter_serial = None;
                        banner.last_cursor_shape = None;
                        if banner.view.set_hovered(false) {
                            banner.dirty = true;
                            if !banner.frame_pending {
                                if let Some((w, h)) = banner.configured {
                                    present_config_error_banner(
                                        &mut client,
                                        gpu.as_mut(),
                                        banner,
                                        &config,
                                        &tema_ipc.state().config_errors,
                                        None,
                                        w,
                                        h,
                                    )?;
                                }
                            }
                        }
                    }
                }
                ShellEvent::PointerMotion { surface_id, x, y } => {
                    if let Some(bar_idx) = bars.iter().position(|b| b.ids.surface_id == surface_id)
                    {
                        let motion_now = Instant::now();
                        let bar = &mut bars[bar_idx];
                        let scale = effective_scale(&bar.ids, bar.scale_120);
                        let hit = bar.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        if let Some(serial) = bar.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if bar.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                bar.last_cursor_shape = Some(shape);
                            }
                        }
                        if bar.view.set_hovered(hit, motion_now) {
                            if let Some((w, h)) = bar.configured {
                                present_bar(
                                    &mut client,
                                    gpu.as_mut(),
                                    bar,
                                    &config,
                                    tema_ipc.state(),
                                    &tray_icon_textures,
                                    &media_art_tex,
                                    None,
                                    w,
                                    h,
                                    bar.view.has_active_animations(),
                                )?;
                            }
                        }
                        handle_bar_hover(
                            &bars[bar_idx],
                            hit,
                            motion_now,
                            &config,
                            tema_ipc.state(),
                            &mut client,
                            gpu.as_mut(),
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut media_popup,
                            &mut media_hover,
                            &preview_aspect_ratios,
                        )?;
                        handle_bar_monitor_hover(
                            bar_idx,
                            hit,
                            motion_now,
                            &config,
                            &mut client,
                            gpu.as_mut(),
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut media_popup,
                            &mut media_hover,
                            &mut control_center,
                            &mut audio_popup,
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut tray_menu_popup,
                            &mut pending_tray_menu_anchor,
                            &launcher_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut collector,
                            &dbus,
                            &mut next_sample_at,
                            &mut bars,
                            &mut bars_dirty,
                        )?;
                        handle_bar_media_hover(
                            bar_idx,
                            hit,
                            motion_now,
                            &config,
                            &mut client,
                            gpu.as_mut(),
                            &mut media_popup,
                            &mut media_hover,
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut control_center,
                            &mut audio_popup,
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut tray_menu_popup,
                            &mut pending_tray_menu_anchor,
                            &launcher_popup,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut collector,
                            &dbus,
                            &dbus_snap.media,
                            &media_art_tex,
                            &bars,
                        )?;
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        monitor.pointer_pos = Some((x, y));
                        let scale = effective_scale(&monitor.ids, monitor.scale_120);
                        let hit = monitor
                            .view
                            .hit_test((x as f32) * scale, (y as f32) * scale);
                        if let Some(serial) = monitor.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if monitor.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                monitor.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(media) = media_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        media.pointer_pos = Some((x, y));
                        let scale = effective_scale(&media.ids, media.scale_120);
                        let hit = media.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        if let Some(serial) = media.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if media.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                media.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(cc) = control_center
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        cc.pointer_pos = Some((x, y));
                        let scale = effective_scale(&cc.ids, cc.scale_120);
                        if !cc.closing && cc.view.dragging_slider().is_some() {
                            if let Some(serial) = cc.pointer_enter_serial {
                                let shape = wp_cursor_shape_device_v1::SHAPE_POINTER;
                                if cc.last_cursor_shape != Some(shape) {
                                    client.set_cursor_shape(serial, shape);
                                    cc.last_cursor_shape = Some(shape);
                                }
                            }
                            if let Some((slider, pct)) =
                                cc.view.update_slider_drag((x as f32) * scale)
                            {
                                match slider {
                                    ControlCenterSlider::Volume => {
                                        if let Some(node_id) =
                                            audio.state().default_sink().map(|d| d.id)
                                        {
                                            audio.send(AudioCommand::SetVolume {
                                                node_id,
                                                volume_pct: pct,
                                            });
                                        }
                                    }
                                    ControlCenterSlider::Brightness => {
                                        let drag_now = Instant::now();
                                        if should_send_throttled_brightness(
                                            cc.brightness_last_sent,
                                            drag_now,
                                        ) {
                                            dbus.send_system(SystemCommand::SetBrightnessPct(pct));
                                            cc.brightness_last_sent = Some(drag_now);
                                            cc.brightness_pending_pct = None;
                                        } else {
                                            cc.brightness_pending_pct = Some(pct);
                                        }
                                    }
                                }
                                cc.dirty = true;
                                if !cc.frame_pending {
                                    if let Some((w, h)) = cc.configured {
                                        let audio_state = audio.state();
                                        present_control_center(
                                            &mut client,
                                            gpu.as_mut(),
                                            cc,
                                            &config,
                                            &audio_state,
                                            &dbus_snap,
                                            tema_ipc.state(),
                                            None,
                                            w,
                                            h,
                                            true,
                                        )?;
                                    }
                                }
                            }
                        } else {
                            let hit = cc.view.hit_test((x as f32) * scale, (y as f32) * scale);
                            if let Some(serial) = cc.pointer_enter_serial {
                                let shape = if hit.is_some() {
                                    wp_cursor_shape_device_v1::SHAPE_POINTER
                                } else {
                                    wp_cursor_shape_device_v1::SHAPE_DEFAULT
                                };
                                if cc.last_cursor_shape != Some(shape) {
                                    client.set_cursor_shape(serial, shape);
                                    cc.last_cursor_shape = Some(shape);
                                }
                            }
                        }
                    } else if let Some(ap) = audio_popup
                        .as_mut()
                        .filter(|a| a.ids.surface_id == surface_id)
                    {
                        ap.pointer_pos = Some((x, y));
                        let scale = effective_scale(&ap.ids, ap.scale_120);
                        if !ap.closing && ap.view.dragging_slider().is_some() {
                            if let Some(serial) = ap.pointer_enter_serial {
                                let shape = wp_cursor_shape_device_v1::SHAPE_POINTER;
                                if ap.last_cursor_shape != Some(shape) {
                                    client.set_cursor_shape(serial, shape);
                                    ap.last_cursor_shape = Some(shape);
                                }
                            }
                            if let Some((slider, pct)) =
                                ap.view.update_slider_drag((x as f32) * scale)
                            {
                                let audio_state = audio.state();
                                if let Some(node_id) =
                                    audio_popup_slider_node_id(&audio_state, slider)
                                {
                                    audio
                                        .send(AudioCommand::SetVolume { node_id, volume_pct: pct });
                                }
                                ap.dirty = true;
                                if !ap.frame_pending {
                                    if let Some((w, h)) = ap.configured {
                                        present_audio_popup(
                                            &mut client,
                                            gpu.as_mut(),
                                            ap,
                                            &config,
                                            &audio_state,
                                            None,
                                            w,
                                            h,
                                            true,
                                        )?;
                                    }
                                }
                            }
                        } else {
                            let hit = ap.view.hit_test((x as f32) * scale, (y as f32) * scale);
                            if let Some(serial) = ap.pointer_enter_serial {
                                let shape = if hit.is_some() {
                                    wp_cursor_shape_device_v1::SHAPE_POINTER
                                } else {
                                    wp_cursor_shape_device_v1::SHAPE_DEFAULT
                                };
                                if ap.last_cursor_shape != Some(shape) {
                                    client.set_cursor_shape(serial, shape);
                                    ap.last_cursor_shape = Some(shape);
                                }
                            }
                        }
                    } else if let Some(menu) = tray_menu_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        menu.pointer_pos = Some((x, y));
                        let scale = effective_scale(&menu.ids, menu.scale_120);
                        let hit = menu.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        if let Some(serial) = menu.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if menu.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                menu.last_cursor_shape = Some(shape);
                            }
                        }
                        let hovered_id = hit.map(|TrayMenuAction::ClickItem(id)| id);
                        if menu.view.set_hovered(hovered_id) {
                            if let Some((w, h)) = menu.configured {
                                present_tray_menu(
                                    &mut client,
                                    gpu.as_mut(),
                                    menu,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    menu.view.has_active_animations(),
                                )?;
                            }
                        }
                    } else if let Some(preview) = preview_popup
                        .as_mut()
                        .filter(|p| p.ids.surface_id == surface_id)
                    {
                        preview.pointer_pos = Some((x, y));
                        let scale = effective_scale(&preview.ids, preview.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        if preview.view.set_hovered(phys_x, phys_y, Instant::now()) {
                            if let Some((w, h)) = preview.configured {
                                present_preview(
                                    &mut client,
                                    gpu.as_mut(),
                                    preview,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    preview.view.has_active_animations(),
                                )?;
                            }
                        }
                        let hit = preview.view.hit_test(phys_x, phys_y);
                        if let Some(serial) = preview.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if preview.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                preview.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(switcher) = switcher_popup
                        .as_mut()
                        .filter(|s| s.ids.surface_id == surface_id)
                    {
                        switcher.pointer_pos = Some((x, y));
                        let scale = effective_scale(&switcher.ids, switcher.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        if switcher.view.set_hovered(phys_x, phys_y) {
                            switcher.dirty = true;
                        }
                        let hit = switcher.view.hit_test(phys_x, phys_y);
                        if let Some(serial) = switcher.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if switcher.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                switcher.last_cursor_shape = Some(shape);
                            }
                        }
                        if switcher.dirty {
                            if let Some((w, h)) = switcher.configured {
                                present_window_switcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    switcher,
                                    &config,
                                    &mut launcher_icons,
                                    Instant::now(),
                                    None,
                                    w,
                                    h,
                                )?;
                            }
                        }
                    } else if let Some(notif) = notif_surface
                        .as_mut()
                        .filter(|n| n.ids.surface_id == surface_id)
                    {
                        notif.pointer_pos = Some((x, y));
                        let scale = effective_scale(&notif.ids, notif.scale_120);
                        let hit = notif.view.hit_test((x as f32) * scale, (y as f32) * scale);
                        if let Some(serial) = notif.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if notif.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                notif.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(modal) = polkit_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        if let Some(serial) = modal.pointer_enter_serial {
                            let shape = if polkit_hit_is_interactive(
                                modal,
                                (x as f32) * scale,
                                (y as f32) * scale,
                            ) {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if modal.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                modal.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(modal) = pinentry_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        if let Some(serial) = modal.pointer_enter_serial {
                            let shape = if modal
                                .view
                                .hit_test((x as f32) * scale, (y as f32) * scale)
                                .is_some()
                            {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if modal.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                modal.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(modal) = anr_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        if let Some(serial) = modal.pointer_enter_serial {
                            let shape = if modal
                                .view
                                .hit_test((x as f32) * scale, (y as f32) * scale)
                                .is_some()
                            {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if modal.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                modal.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(modal) = luks_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.pointer_pos = Some((x, y));
                        let scale = effective_scale(&modal.ids, modal.scale_120);
                        if let Some(serial) = modal.pointer_enter_serial {
                            let shape = if luks_hit_is_interactive(
                                modal,
                                (x as f32) * scale,
                                (y as f32) * scale,
                            ) {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if modal.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                modal.last_cursor_shape = Some(shape);
                            }
                        }
                    } else if let Some(launcher) = launcher_popup
                        .as_mut()
                        .filter(|l| l.ids.surface_id == surface_id)
                    {
                        launcher.pointer_pos = Some((x, y));
                        let scale = effective_scale(&launcher.ids, launcher.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        let hit = launcher.view.hit_test(phys_x, phys_y);
                        if let Some(serial) = launcher.pointer_enter_serial {
                            let shape = if hit.is_some() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if launcher.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                launcher.last_cursor_shape = Some(shape);
                            }
                        }
                        if !launcher.view.is_closing() && launcher.view.set_hover(phys_x, phys_y) {
                            if let Some((w, h)) = launcher.configured {
                                let active = launcher.view.tick(Instant::now());
                                present_launcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    launcher,
                                    &config,
                                    &mut launcher_icons,
                                    None,
                                    w,
                                    h,
                                    active,
                                )?;
                            }
                        }
                    } else if let Some(ov) = screenshot_overlay
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.pointer_pos = Some((x, y));
                        if let Some(serial) = ov.pointer_enter_serial {
                            let shape = if ov.view.is_window_pick() {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_CROSSHAIR
                            };
                            if ov.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                ov.last_cursor_shape = Some(shape);
                            }
                        }
                        let scale = effective_scale(&ov.ids, ov.scale_120);
                        if ov.view.on_motion((x as f32) * scale, (y as f32) * scale) {
                            ov.dirty = true;
                            if !ov.frame_pending {
                                if let Some((w, h)) = ov.configured {
                                    present_screenshot_overlay(
                                        &mut client,
                                        gpu.as_mut(),
                                        ov,
                                        &config,
                                        None,
                                        w,
                                        h,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(ov) = window_inspector
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.pointer_pos = Some((x, y));
                        let scale = effective_scale(&ov.ids, ov.scale_120);
                        let phys_x = (x as f32) * scale;
                        let phys_y = (y as f32) * scale;
                        if let Some(serial) = ov.pointer_enter_serial {
                            let shape = window_inspector_cursor_shape(&ov.view, phys_x, phys_y);
                            if ov.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                ov.last_cursor_shape = Some(shape);
                            }
                        }
                        if ov.view.on_motion(phys_x, phys_y) {
                            ov.dirty = true;
                            if !ov.frame_pending {
                                if let Some((w, h)) = ov.configured {
                                    present_window_inspector(
                                        &mut client,
                                        gpu.as_mut(),
                                        ov,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        Instant::now(),
                                    )?;
                                }
                            }
                        }
                    } else if let Some(fb) = screenshot_feedback
                        .as_mut()
                        .filter(|f| f.ids.surface_id == surface_id)
                    {
                        let motion_now = Instant::now();
                        let interactive = fb.view.is_card_interactive(motion_now);
                        if let Some(serial) = fb.pointer_enter_serial {
                            let shape = if interactive {
                                wp_cursor_shape_device_v1::SHAPE_POINTER
                            } else {
                                wp_cursor_shape_device_v1::SHAPE_DEFAULT
                            };
                            if fb.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                fb.last_cursor_shape = Some(shape);
                            }
                        }
                        if fb.view.set_hovered(interactive) {
                            fb.dirty = true;
                            if fb.view.is_finished(motion_now) {
                                cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                            } else if !fb.frame_pending {
                                if let Some((w, h)) = fb.configured {
                                    present_screenshot_feedback(
                                        &mut client,
                                        gpu.as_mut(),
                                        fb,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        motion_now,
                                    )?;
                                }
                            }
                        }
                    }
                }
                ShellEvent::PointerButton { surface_id, button, pressed } => {
                    log::info!(
                        "pointer button: surface={surface_id} button={button} pressed={pressed}"
                    );
                    if !pressed && button == wl_pointer::BTN_LEFT {
                        let release_now = Instant::now();
                        if let Some(cc) = control_center.as_mut() {
                            finish_control_center_slider_drag(cc, &dbus, release_now);
                        }
                        if let Some(ap) = audio_popup.as_mut() {
                            if let Some((slider, pct)) = ap.view.end_slider_drag(release_now) {
                                let audio_state = audio.state();
                                if let Some(node_id) =
                                    audio_popup_slider_node_id(&audio_state, slider)
                                {
                                    audio
                                        .send(AudioCommand::SetVolume { node_id, volume_pct: pct });
                                }
                                ap.dirty = true;
                                if !ap.frame_pending {
                                    if let Some((w, h)) = ap.configured {
                                        present_audio_popup(
                                            &mut client,
                                            gpu.as_mut(),
                                            ap,
                                            &config,
                                            &audio_state,
                                            None,
                                            w,
                                            h,
                                            ap.view.has_active_animations(),
                                        )?;
                                    }
                                }
                            }
                            if ap.pointer_enter_serial.is_none() {
                                ap.pointer_pos = None;
                            }
                        }
                    }
                    if window_inspector
                        .as_ref()
                        .is_some_and(|ov| ov.ids.surface_id == surface_id)
                    {
                        if pressed {
                            if button == wl_pointer::BTN_RIGHT {
                                cleanup_window_inspector(&mut window_inspector, &mut client);
                            } else if button == wl_pointer::BTN_LEFT {
                                let action_result = window_inspector.as_mut().and_then(|ov| {
                                    let (x, y) = ov.pointer_pos?;
                                    let scale = effective_scale(&ov.ids, ov.scale_120);
                                    let phys_x = (x as f32) * scale;
                                    let phys_y = (y as f32) * scale;
                                    Some((ov.view.on_click(phys_x, phys_y), phys_x, phys_y, scale))
                                });
                                if let Some((outcome, phys_x, phys_y, scale)) = action_result {
                                    let click_now = Instant::now();
                                    match outcome {
                                        None => {
                                            if let Some(ov) = window_inspector.as_mut() {
                                                ov.dirty = true;
                                                if !ov.frame_pending {
                                                    if let Some((w, h)) = ov.configured {
                                                        present_window_inspector(
                                                            &mut client,
                                                            gpu.as_mut(),
                                                            ov,
                                                            &config,
                                                            None,
                                                            w,
                                                            h,
                                                            click_now,
                                                        )?;
                                                    }
                                                }
                                                if let Some(serial) = ov.pointer_enter_serial {
                                                    let shape = window_inspector_cursor_shape(
                                                        &ov.view, phys_x, phys_y,
                                                    );
                                                    if ov.last_cursor_shape != Some(shape) {
                                                        client.set_cursor_shape(serial, shape);
                                                        ov.last_cursor_shape = Some(shape);
                                                    }
                                                }
                                            }
                                        }
                                        Some(WindowInspectorAction::Copy { label, value }) => {
                                            calc::copy_text_to_clipboard(&value);
                                            if let Some(ov) = window_inspector.as_mut() {
                                                ov.view.note_copied(label, click_now);
                                                ov.dirty = true;
                                                if !ov.frame_pending {
                                                    if let Some((w, h)) = ov.configured {
                                                        present_window_inspector(
                                                            &mut client,
                                                            gpu.as_mut(),
                                                            ov,
                                                            &config,
                                                            None,
                                                            w,
                                                            h,
                                                            click_now,
                                                        )?;
                                                    }
                                                }
                                            }
                                        }
                                        Some(WindowInspectorAction::PickAnother) => {
                                            if let Some(ov) = window_inspector.as_mut() {
                                                let output_name = resolved_output_name(
                                                    ov.output_id,
                                                    &bars,
                                                    &client,
                                                );
                                                let fresh_targets = collect_window_inspect_targets(
                                                    tema_ipc.state(),
                                                    output_name.as_deref(),
                                                    scale,
                                                );
                                                ov.view.start_picking(fresh_targets);
                                                ov.view.on_motion(phys_x, phys_y);
                                                if let Some(serial) = ov.pointer_enter_serial {
                                                    let shape =
                                                        wp_cursor_shape_device_v1::SHAPE_CROSSHAIR;
                                                    if ov.last_cursor_shape != Some(shape) {
                                                        client.set_cursor_shape(serial, shape);
                                                        ov.last_cursor_shape = Some(shape);
                                                    }
                                                }
                                                ov.dirty = true;
                                                if !ov.frame_pending {
                                                    if let Some((w, h)) = ov.configured {
                                                        present_window_inspector(
                                                            &mut client,
                                                            gpu.as_mut(),
                                                            ov,
                                                            &config,
                                                            None,
                                                            w,
                                                            h,
                                                            click_now,
                                                        )?;
                                                    }
                                                }
                                            }
                                        }
                                        Some(WindowInspectorAction::Close) => {
                                            cleanup_window_inspector(
                                                &mut window_inspector,
                                                &mut client,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if screenshot_overlay
                        .as_ref()
                        .is_some_and(|ov| ov.ids.surface_id == surface_id)
                    {
                        if pressed {
                            if button == wl_pointer::BTN_RIGHT {
                                cleanup_screenshot_overlay(&mut screenshot_overlay, &mut client);
                            } else if button == wl_pointer::BTN_LEFT {
                                let is_window_pick = screenshot_overlay
                                    .as_ref()
                                    .is_some_and(|ov| ov.view.is_window_pick());
                                if is_window_pick {
                                    let picked = screenshot_overlay.as_mut().and_then(|ov| {
                                        if let Some((x, y)) = ov.pointer_pos {
                                            let scale = effective_scale(&ov.ids, ov.scale_120);
                                            ov.view
                                                .on_motion((x as f32) * scale, (y as f32) * scale);
                                        }
                                        ov.view.hovered_window_target().map(|target| {
                                            (
                                                target.foreign_toplevel_id.clone(),
                                                ov.output_id,
                                                ov.pick_delay_secs,
                                                target.rect,
                                                effective_scale(&ov.ids, ov.scale_120),
                                            )
                                        })
                                    });
                                    if let Some((
                                        target_toplevel_id,
                                        output_id,
                                        delay_secs,
                                        target_rect,
                                        ov_scale,
                                    )) = picked
                                    {
                                        cleanup_screenshot_overlay(
                                            &mut screenshot_overlay,
                                            &mut client,
                                        );
                                        let _ = client.flush();
                                        let click_now = Instant::now();
                                        let delay = screenshot_post_pick_delay(delay_secs);
                                        if let Some(toplevel_id) = target_toplevel_id {
                                            pending_screenshot = Some(PendingScreenshot {
                                                mode: ScreenshotMode::Window,
                                                output_id,
                                                run_at: click_now + delay,
                                                delay_secs,
                                                target_toplevel_id: Some(toplevel_id),
                                                crop: None,
                                                feedback_source_rect: Some((target_rect, ov_scale)),
                                            });
                                        } else {
                                            log::warn!(
                                                "clicked window has no foreign_toplevel_id; falling back to output capture"
                                            );
                                            pending_screenshot = Some(PendingScreenshot {
                                                mode: ScreenshotMode::Full,
                                                output_id,
                                                run_at: click_now + delay,
                                                delay_secs,
                                                target_toplevel_id: None,
                                                crop: None,
                                                feedback_source_rect: None,
                                            });
                                        }
                                        sync_screenshot_countdown(
                                            &mut screenshot_countdown,
                                            pending_screenshot.as_ref(),
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                            &bars,
                                            tema_ipc.state(),
                                            click_now,
                                        )?;
                                    }
                                } else if let Some(ov) = screenshot_overlay.as_mut() {
                                    if let Some((x, y)) = ov.pointer_pos {
                                        let scale = effective_scale(&ov.ids, ov.scale_120);
                                        ov.view.on_press((x as f32) * scale, (y as f32) * scale);
                                        ov.dirty = true;
                                        if !ov.frame_pending {
                                            if let Some((w, h)) = ov.configured {
                                                present_screenshot_overlay(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    ov,
                                                    &config,
                                                    None,
                                                    w,
                                                    h,
                                                )?;
                                            }
                                        }
                                    }
                                }
                            }
                        } else if button == wl_pointer::BTN_LEFT
                            && screenshot_overlay
                                .as_ref()
                                .is_some_and(|ov| !ov.view.is_window_pick())
                        {
                            let selection = screenshot_overlay
                                .as_mut()
                                .and_then(|ov| ov.view.on_release());
                            if let Some(rect) = selection {
                                if let Some(mut ov) = screenshot_overlay.take() {
                                    let output_id = ov.output_id;
                                    let delay_secs = ov.pick_delay_secs;
                                    let ov_scale = effective_scale(&ov.ids, ov.scale_120);
                                    let surf_phys = ov.configured.map(|(lw, lh)| {
                                        let (_, surf_phys_w, surf_phys_h) =
                                            compute_surface_size(&ov.ids, ov.scale_120, lw, lh);
                                        (surf_phys_w, surf_phys_h)
                                    });
                                    cleanup_screenshot_overlay_surface(&mut ov, &mut client);
                                    drop(ov);
                                    let _ = client.flush();
                                    if let Some((surf_phys_w, surf_phys_h)) = surf_phys {
                                        let release_now = Instant::now();
                                        let delay = screenshot_post_pick_delay(delay_secs);
                                        pending_screenshot = Some(PendingScreenshot {
                                            mode: ScreenshotMode::Zone,
                                            output_id,
                                            run_at: release_now + delay,
                                            delay_secs,
                                            target_toplevel_id: None,
                                            crop: Some(PendingZoneCrop {
                                                rect,
                                                surf_phys_w,
                                                surf_phys_h,
                                            }),
                                            feedback_source_rect: Some((
                                                RectF {
                                                    x: rect.0 as f32,
                                                    y: rect.1 as f32,
                                                    width: rect.2 as f32,
                                                    height: rect.3 as f32,
                                                },
                                                ov_scale,
                                            )),
                                        });
                                        sync_screenshot_countdown(
                                            &mut screenshot_countdown,
                                            pending_screenshot.as_ref(),
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                            &bars,
                                            tema_ipc.state(),
                                            release_now,
                                        )?;
                                    } else {
                                        log::warn!(
                                            "dropping zone screenshot: overlay was never configured"
                                        );
                                    }
                                }
                            } else if let Some(ov) = screenshot_overlay.as_mut() {
                                ov.dirty = true;
                                if !ov.frame_pending {
                                    if let Some((w, h)) = ov.configured {
                                        present_screenshot_overlay(
                                            &mut client,
                                            gpu.as_mut(),
                                            ov,
                                            &config,
                                            None,
                                            w,
                                            h,
                                        )?;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if let Some(fb) = screenshot_feedback
                        .as_mut()
                        .filter(|f| f.ids.surface_id == surface_id)
                    {
                        let btn_now = Instant::now();
                        if pressed && fb.view.is_card_interactive(btn_now) {
                            if button == wl_pointer::BTN_LEFT {
                                screenshot::open_screenshot_file(&fb.saved_path);
                                fb.view.dismiss(btn_now);
                                fb.dirty = true;
                                if !fb.frame_pending {
                                    if let Some((w, h)) = fb.configured {
                                        present_screenshot_feedback(
                                            &mut client,
                                            gpu.as_mut(),
                                            fb,
                                            &config,
                                            None,
                                            w,
                                            h,
                                            btn_now,
                                        )?;
                                    }
                                }
                            } else if button == wl_pointer::BTN_RIGHT {
                                fb.view.dismiss(btn_now);
                                fb.dirty = true;
                                if !fb.frame_pending {
                                    if let Some((w, h)) = fb.configured {
                                        present_screenshot_feedback(
                                            &mut client,
                                            gpu.as_mut(),
                                            fb,
                                            &config,
                                            None,
                                            w,
                                            h,
                                            btn_now,
                                        )?;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if config_error_banner
                        .as_ref()
                        .is_some_and(|b| b.ids.surface_id == surface_id)
                    {
                        if pressed
                            && (button == wl_pointer::BTN_LEFT || button == wl_pointer::BTN_RIGHT)
                        {
                            dismissed_config_errors = Some(tema_ipc.state().config_errors.clone());
                            cleanup_config_error_banner(&mut config_error_banner, &mut client);
                        }
                        continue;
                    }
                    if pressed && backdrop.surface_id() == Some(surface_id) {
                        if let Some(modal) = polkit_modal.as_mut() {
                            if !modal.view.is_closing() {
                                let now = Instant::now();
                                modal.view.trigger_nudge(now);
                                modal.last_frame_at = now;
                                if let Some((w, h)) = modal.configured {
                                    present_polkit_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        true,
                                    )?;
                                }
                            }
                        } else if let Some(modal) = pinentry_modal.as_mut() {
                            if !modal.view.is_closing() {
                                let now = Instant::now();
                                modal.view.trigger_nudge(now);
                                modal.last_frame_at = now;
                                if let Some((w, h)) = modal.configured {
                                    present_pinentry_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        true,
                                    )?;
                                }
                            }
                        } else if let Some(modal) = anr_modal.as_mut() {
                            if !modal.view.is_closing() {
                                modal.view.trigger_nudge(Instant::now());
                                if let Some((w, h)) = modal.configured {
                                    present_anr_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        true,
                                    )?;
                                }
                            }
                        } else if let Some(modal) = luks_modal.as_mut() {
                            if !modal.view.is_closing() {
                                let now = Instant::now();
                                modal.view.trigger_nudge(now);
                                modal.last_frame_at = now;
                                if let Some((w, h)) = modal.configured {
                                    present_luks_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        true,
                                    )?;
                                }
                            }
                        } else {
                            let audio_state = audio.state();
                            request_close_backdrop_popups(
                                &mut control_center,
                                &mut tray_menu_popup,
                                &mut launcher_popup,
                                &mut audio_popup,
                                &mut key_repeat,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                &audio_state,
                                &dbus,
                                &dbus_snap,
                                tema_ipc.state(),
                                &mut pending_tray_menu_anchor,
                                &mut launcher_icons,
                                Instant::now(),
                            )?;
                        }
                    } else if pressed {
                        if let Some(modal) = polkit_modal
                            .as_mut()
                            .filter(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT {
                                if let Some((x, y)) = modal.pointer_pos {
                                    let scale = effective_scale(&modal.ids, modal.scale_120);
                                    match modal
                                        .view
                                        .hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        Some(PolkitModalAction::ToggleReveal) => {
                                            modal.view.toggle_reveal();
                                            if let Some((w, h)) = modal.configured {
                                                present_polkit_modal(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    modal,
                                                    &config,
                                                    None,
                                                    w,
                                                    h,
                                                    modal.view.is_animating()
                                                        || modal.password.is_animating(),
                                                )?;
                                            }
                                        }
                                        Some(PolkitModalAction::Cancel) => {
                                            let cookie = modal.request.cookie.clone();
                                            dbus.send_polkit(PolkitCommand::Cancel {
                                                cookie: cookie.clone(),
                                            });
                                            cancelled_polkit_cookie = Some(cookie);
                                            request_close_polkit_modal(
                                                &mut polkit_modal,
                                                &mut backdrop,
                                                &pinentry_modal,
                                                &anr_modal,
                                                &luks_modal,
                                                &control_center,
                                                &tray_menu_popup,
                                                &launcher_popup,
                                                &audio_popup,
                                                &mut client,
                                                gpu.as_mut(),
                                                &config,
                                                Instant::now(),
                                            )?;
                                        }
                                        Some(PolkitModalAction::Submit) => {
                                            if !modal.password.is_submitting()
                                                && !modal.password.is_empty()
                                            {
                                                modal.password.set_submitting(true);
                                                let pw = modal.password.take_password();
                                                let cookie = modal.request.cookie.clone();
                                                dbus.send_polkit(PolkitCommand::Submit {
                                                    cookie,
                                                    password: pw,
                                                });
                                                if let Some((w, h)) = modal.configured {
                                                    present_polkit_modal(
                                                        &mut client,
                                                        gpu.as_mut(),
                                                        modal,
                                                        &config,
                                                        None,
                                                        w,
                                                        h,
                                                        modal.view.is_animating()
                                                            || modal.password.is_animating(),
                                                    )?;
                                                }
                                            }
                                        }
                                        None => {}
                                    }
                                }
                            }
                        } else if pinentry_modal
                            .as_ref()
                            .is_some_and(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT {
                                let action = pinentry_modal.as_ref().and_then(|modal| {
                                    let (x, y) = modal.pointer_pos?;
                                    let scale = effective_scale(&modal.ids, modal.scale_120);
                                    modal.view.hit_test((x as f32) * scale, (y as f32) * scale)
                                });
                                match action {
                                    Some(PinentryModalAction::Cancel) => {
                                        request_close_pinentry_modal(
                                            &mut pinentry_modal,
                                            Some(PinentryReply::Cancelled),
                                            &mut backdrop,
                                            &polkit_modal,
                                            &anr_modal,
                                            &luks_modal,
                                            &control_center,
                                            &tray_menu_popup,
                                            &launcher_popup,
                                            &audio_popup,
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                            Instant::now(),
                                        )?;
                                    }
                                    Some(PinentryModalAction::NotOk) => {
                                        request_close_pinentry_modal(
                                            &mut pinentry_modal,
                                            Some(PinentryReply::NotConfirmed),
                                            &mut backdrop,
                                            &polkit_modal,
                                            &anr_modal,
                                            &luks_modal,
                                            &control_center,
                                            &tray_menu_popup,
                                            &launcher_popup,
                                            &audio_popup,
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                            Instant::now(),
                                        )?;
                                    }
                                    Some(PinentryModalAction::ToggleReveal) => {
                                        if let Some(modal) = pinentry_modal.as_mut() {
                                            modal.state.reveal_pin = !modal.state.reveal_pin;
                                            if let Some((w, h)) = modal.configured {
                                                present_pinentry_modal(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    modal,
                                                    &config,
                                                    None,
                                                    w,
                                                    h,
                                                    modal.view.is_animating()
                                                        || modal.state.is_animating(),
                                                )?;
                                            }
                                        }
                                    }
                                    Some(PinentryModalAction::FocusPrimary) => {
                                        if let Some(modal) = pinentry_modal.as_mut() {
                                            modal.state.focus_repeat = false;
                                            if let Some((w, h)) = modal.configured {
                                                present_pinentry_modal(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    modal,
                                                    &config,
                                                    None,
                                                    w,
                                                    h,
                                                    modal.view.is_animating()
                                                        || modal.state.is_animating(),
                                                )?;
                                            }
                                        }
                                    }
                                    Some(PinentryModalAction::FocusRepeat) => {
                                        if let Some(modal) = pinentry_modal.as_mut() {
                                            modal.state.focus_repeat = true;
                                            if let Some((w, h)) = modal.configured {
                                                present_pinentry_modal(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    modal,
                                                    &config,
                                                    None,
                                                    w,
                                                    h,
                                                    modal.view.is_animating()
                                                        || modal.state.is_animating(),
                                                )?;
                                            }
                                        }
                                    }
                                    Some(PinentryModalAction::Submit) => {
                                        handle_pinentry_submit(
                                            &mut pinentry_modal,
                                            &mut backdrop,
                                            &polkit_modal,
                                            &anr_modal,
                                            &luks_modal,
                                            &control_center,
                                            &tray_menu_popup,
                                            &launcher_popup,
                                            &audio_popup,
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                        )?;
                                    }
                                    None => {}
                                }
                            }
                        } else if let Some(modal) = anr_modal
                            .as_ref()
                            .filter(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT {
                                let action = modal.pointer_pos.and_then(|(x, y)| {
                                    let scale = effective_scale(&modal.ids, modal.scale_120);
                                    modal.view.hit_test((x as f32) * scale, (y as f32) * scale)
                                });
                                let window_id = modal.window.window_id;
                                match action {
                                    Some(AnrModalAction::Wait) => {
                                        dismiss_anr_wait(
                                            window_id,
                                            &mut anr_modal,
                                            &mut dismissed_anr_window_id,
                                            &tema_ipc,
                                            &mut backdrop,
                                            &polkit_modal,
                                            &pinentry_modal,
                                            &luks_modal,
                                            &control_center,
                                            &tray_menu_popup,
                                            &launcher_popup,
                                            &audio_popup,
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                        )?;
                                    }
                                    Some(AnrModalAction::ForceQuit) => {
                                        dismiss_anr_force_quit(
                                            window_id,
                                            &mut anr_modal,
                                            &mut dismissed_anr_window_id,
                                            &tema_ipc,
                                            &mut backdrop,
                                            &polkit_modal,
                                            &pinentry_modal,
                                            &luks_modal,
                                            &control_center,
                                            &tray_menu_popup,
                                            &launcher_popup,
                                            &audio_popup,
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                        )?;
                                    }
                                    None => {}
                                }
                            }
                        } else if let Some(modal) = luks_modal
                            .as_mut()
                            .filter(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT {
                                if let Some((x, y)) = modal.pointer_pos {
                                    let scale = effective_scale(&modal.ids, modal.scale_120);
                                    match modal
                                        .view
                                        .hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        Some(LuksModalAction::ToggleReveal) => {
                                            modal.view.toggle_reveal();
                                            if let Some((w, h)) = modal.configured {
                                                present_luks_modal(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    modal,
                                                    &config,
                                                    None,
                                                    w,
                                                    h,
                                                    modal.view.is_animating()
                                                        || modal.password.is_animating(),
                                                )?;
                                            }
                                        }
                                        Some(LuksModalAction::Cancel) => {
                                            request_close_luks_modal(
                                                &mut luks_modal,
                                                &mut backdrop,
                                                &polkit_modal,
                                                &pinentry_modal,
                                                &anr_modal,
                                                &control_center,
                                                &tray_menu_popup,
                                                &launcher_popup,
                                                &audio_popup,
                                                &mut client,
                                                gpu.as_mut(),
                                                &config,
                                                Instant::now(),
                                            )?;
                                        }
                                        Some(LuksModalAction::Submit) => {
                                            if !modal.password.is_submitting()
                                                && !modal.password.is_empty()
                                            {
                                                submit_luks_passphrase(
                                                    modal,
                                                    &dbus,
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    &config,
                                                )?;
                                            }
                                        }
                                        None => {}
                                    }
                                }
                            }
                        } else if let Some(launcher) = launcher_popup
                            .as_mut()
                            .filter(|l| l.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT && !launcher.view.is_closing() {
                                if let Some((x, y)) = launcher.pointer_pos {
                                    let scale = effective_scale(&launcher.ids, launcher.scale_120);
                                    let phys_x = (x as f32) * scale;
                                    let phys_y = (y as f32) * scale;
                                    if let Some(ui_action) = launcher.view.hit_test(phys_x, phys_y)
                                    {
                                        let mut selection_changed = false;
                                        let activation = match ui_action {
                                            LauncherUiAction::SelectAndActivate(idx) => {
                                                if let Some(item) =
                                                    launcher.state.items.get(idx).cloned()
                                                {
                                                    selection_changed =
                                                        launcher.state.select_index(idx);
                                                    Some((item, None))
                                                } else {
                                                    None
                                                }
                                            }
                                            LauncherUiAction::ActivateDesktopAction(action_idx) => {
                                                if action_idx
                                                    < launcher.state.selected_app_actions().len()
                                                {
                                                    launcher
                                                        .state
                                                        .selected_item()
                                                        .cloned()
                                                        .map(|item| (item, Some(action_idx)))
                                                } else {
                                                    None
                                                }
                                            }
                                            LauncherUiAction::SelectBentoTab(tab) => {
                                                let ctx = QueryContext {
                                                    entries: &desktop_entries,
                                                    windows: &tema_ipc.state().windows,
                                                    workspaces: &tema_ipc.state().workspaces,
                                                    frecency: &frecency,
                                                    show_actions: config.launcher.show_actions,
                                                    now_unix_secs: unix_now_secs(),
                                                };
                                                launcher.state.set_bento_tab(tab, &ctx);
                                                selection_changed = true;
                                                None
                                            }
                                        };
                                        if let Some((item, action_idx)) = activation {
                                            execute_launcher_activation(
                                                item,
                                                action_idx,
                                                &mut launcher_popup,
                                                &mut key_repeat,
                                                &mut backdrop,
                                                &mut polkit_modal,
                                                &mut pinentry_modal,
                                                &mut anr_modal,
                                                &mut luks_modal,
                                                &mut control_center,
                                                &mut audio_popup,
                                                &mut tray_menu_popup,
                                                &mut pending_tray_menu_anchor,
                                                &mut monitor_popup,
                                                &mut monitor_hover,
                                                &mut media_popup,
                                                &mut media_hover,
                                                &mut preview_popup,
                                                &mut preview_texture_cache,
                                                &mut notif_surface,
                                                &mut notif_hover_pause,
                                                &mut pending_screenshot,
                                                &mut screenshot_overlay,
                                                &mut screenshot_countdown,
                                                &mut screenshot_feedback,
                                                &config_path,
                                                &mut config,
                                                &mut client,
                                                gpu.as_mut(),
                                                &mut bars,
                                                &mut wallpapers,
                                                &mut collector,
                                                &audio,
                                                &dbus,
                                                &dbus_snap,
                                                &tema_ipc,
                                                &tray_icon_textures,
                                                &media_art_tex,
                                                &desktop_entries,
                                                &mut frecency,
                                                &mut launcher_icons,
                                                &mut next_clock_tick,
                                                &mut next_sample_at,
                                                &mut bars_dirty,
                                                &mut device_rule_engine,
                                                screenshot_delay_secs,
                                            )?;
                                        }
                                        if selection_changed {
                                            if let Some(launcher) = launcher_popup.as_mut() {
                                                if let Some((w, h)) = launcher.configured {
                                                    let active = launcher.view.tick(Instant::now());
                                                    present_launcher(
                                                        &mut client,
                                                        gpu.as_mut(),
                                                        launcher,
                                                        &config,
                                                        &mut launcher_icons,
                                                        None,
                                                        w,
                                                        h,
                                                        active,
                                                    )?;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(monitor) = monitor_popup
                            .as_mut()
                            .filter(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT && !monitor.closing {
                                if let Some((x, y)) = monitor.pointer_pos {
                                    let scale = effective_scale(&monitor.ids, monitor.scale_120);
                                    if let Some(action) = monitor
                                        .view
                                        .hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        match action {
                                            MonitorAction::SortCpu | MonitorAction::SortRam => {
                                                let sort = match action {
                                                    MonitorAction::SortCpu => ProcessSort::Cpu,
                                                    MonitorAction::SortRam => ProcessSort::Memory,
                                                    MonitorAction::TogglePin => unreachable!(),
                                                };
                                                let now = Instant::now();
                                                collector.set_process_sort(sort);
                                                collector.sample(now);
                                                next_sample_at = now
                                                    + Duration::from_millis(stats_interval_ms(
                                                        &config,
                                                    ));
                                                let snap = collector.snapshot();
                                                for bar in &mut bars {
                                                    bar.view.set_telemetry(snap.clone());
                                                }
                                                bars_dirty = true;
                                                if let Some((w, h)) = monitor.configured {
                                                    present_monitor(
                                                        &mut client,
                                                        gpu.as_mut(),
                                                        monitor,
                                                        &config,
                                                        &collector,
                                                        None,
                                                        w,
                                                        h,
                                                        monitor.view.has_active_animations(),
                                                    )?;
                                                }
                                            }
                                            MonitorAction::TogglePin => {
                                                let click_now = Instant::now();
                                                let keep_open = monitor_hover.toggle_pin();
                                                monitor.view.set_pinned(monitor_hover.pinned);
                                                if keep_open {
                                                    if let Some((w, h)) = monitor.configured {
                                                        present_monitor(
                                                            &mut client,
                                                            gpu.as_mut(),
                                                            monitor,
                                                            &config,
                                                            &collector,
                                                            None,
                                                            w,
                                                            h,
                                                            monitor.view.has_active_animations(),
                                                        )?;
                                                    }
                                                } else {
                                                    request_close_monitor(
                                                        &mut monitor_popup,
                                                        &mut monitor_hover,
                                                        &mut collector,
                                                        &mut client,
                                                        gpu.as_mut(),
                                                        &config,
                                                        click_now,
                                                    )?;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(media) = media_popup
                            .as_mut()
                            .filter(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT && !media.closing {
                                if let Some((x, y)) = media.pointer_pos {
                                    let scale = effective_scale(&media.ids, media.scale_120);
                                    let phys_x = (x as f32) * scale;
                                    let phys_y = (y as f32) * scale;
                                    let action = media
                                        .view
                                        .hit_test(phys_x, phys_y)
                                        .and_then(|hit| media.view.action_for_hit(hit).cloned());
                                    if let Some(action) = action {
                                        match action {
                                            MediaPopupAction::Previous => {
                                                dbus.send_media(MediaCommand::Previous);
                                            }
                                            MediaPopupAction::PlayPause => {
                                                dbus.send_media(MediaCommand::PlayPause);
                                            }
                                            MediaPopupAction::Next => {
                                                dbus.send_media(MediaCommand::Next);
                                            }
                                            MediaPopupAction::TogglePin => {
                                                let click_now = Instant::now();
                                                let keep_open = media_hover.toggle_pin();
                                                media.view.set_pinned(media_hover.pinned);
                                                if keep_open {
                                                    if let Some((w, h)) = media.configured {
                                                        present_media_popup(
                                                            &mut client,
                                                            gpu.as_mut(),
                                                            media,
                                                            &config,
                                                            &dbus_snap.media,
                                                            &media_art_tex,
                                                            click_now,
                                                            None,
                                                            w,
                                                            h,
                                                            media.view.has_active_animations(),
                                                        )?;
                                                    }
                                                } else {
                                                    request_close_media_popup(
                                                        &mut media_popup,
                                                        &mut media_hover,
                                                        &mut client,
                                                        gpu.as_mut(),
                                                        &config,
                                                        &dbus_snap.media,
                                                        &media_art_tex,
                                                        click_now,
                                                    )?;
                                                }
                                            }
                                            MediaPopupAction::SelectPlayer(bus_name) => {
                                                dbus.send_media(MediaCommand::SelectPlayer(
                                                    bus_name,
                                                ));
                                            }
                                            MediaPopupAction::Seek => {
                                                if dbus_snap.media.can_seek {
                                                    if let Some(length_us) = dbus_snap
                                                        .media
                                                        .length_us
                                                        .filter(|&len| len > 0)
                                                    {
                                                        if let Some(target_us) =
                                                            media.view.seek_position_us_for_x(
                                                                phys_x, length_us,
                                                            )
                                                        {
                                                            dbus.send_media(
                                                                MediaCommand::SetPosition(
                                                                    target_us,
                                                                ),
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(cc) = control_center
                            .as_ref()
                            .filter(|c| c.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT && !cc.closing {
                                if let Some((x, y)) = cc.pointer_pos {
                                    let scale = effective_scale(&cc.ids, cc.scale_120);
                                    if let Some(action) =
                                        cc.view.hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        match action {
                                            ControlCenterAction::ToggleDrawer(drawer) => {
                                                if let Some(cc) = control_center.as_mut() {
                                                    cc.view.toggle_drawer(drawer);
                                                    match cc.view.expanded_drawer() {
                                                        Some(ControlCenterDrawer::Wifi) => {
                                                            dbus.send_network(
                                                                NetworkCommand::Refresh,
                                                            );
                                                        }
                                                        Some(ControlCenterDrawer::Bluetooth) => {
                                                            dbus.send_bluetooth(
                                                                BluetoothCommand::Refresh,
                                                            );
                                                        }
                                                        Some(ControlCenterDrawer::Drives) => {
                                                            dbus.send_storage(
                                                                StorageCommand::Refresh,
                                                            );
                                                        }
                                                        Some(
                                                            ControlCenterDrawer::Audio
                                                            | ControlCenterDrawer::Screenshot,
                                                        )
                                                        | None => {}
                                                    }
                                                    let audio_state = audio.state();
                                                    sync_control_center_height(
                                                        cc,
                                                        &audio_state,
                                                        &dbus_snap,
                                                        &mut client,
                                                    );
                                                    if let Some((w, h)) = cc.configured {
                                                        present_control_center(
                                                            &mut client,
                                                            gpu.as_mut(),
                                                            cc,
                                                            &config,
                                                            &audio_state,
                                                            &dbus_snap,
                                                            tema_ipc.state(),
                                                            None,
                                                            w,
                                                            h,
                                                            cc.view.has_active_animations(),
                                                        )?;
                                                    }
                                                }
                                            }
                                            ControlCenterAction::ToggleNightLight => {
                                                if let Err(err) = tema_ipc.toggle_night_light() {
                                                    log::warn!("toggle_night_light failed: {err}");
                                                }
                                            }
                                            ControlCenterAction::ToggleDnd => {
                                                dbus.send_notification(
                                                    NotificationCommand::ToggleDnd,
                                                );
                                            }
                                            ControlCenterAction::ClearNotifications => {
                                                dbus.send_notification(
                                                    NotificationCommand::ClearHistory,
                                                );
                                            }
                                            ControlCenterAction::ToggleWifi(enabled) => {
                                                dbus.send_network(NetworkCommand::SetWifiEnabled(
                                                    enabled,
                                                ));
                                            }
                                            ControlCenterAction::ScanWifi => {
                                                dbus.send_network(NetworkCommand::Scan);
                                            }
                                            ControlCenterAction::ConnectWifi(ssid) => {
                                                dbus.send_network(NetworkCommand::ConnectSsid(
                                                    ssid,
                                                ));
                                            }
                                            ControlCenterAction::DisconnectWifi => {
                                                dbus.send_network(NetworkCommand::Disconnect);
                                            }
                                            ControlCenterAction::ToggleBluetooth(powered) => {
                                                dbus.send_bluetooth(BluetoothCommand::SetPowered(
                                                    powered,
                                                ));
                                            }
                                            ControlCenterAction::ToggleBtDiscovery => {
                                                dbus.send_bluetooth(
                                                    BluetoothCommand::ToggleDiscovery,
                                                );
                                            }
                                            ControlCenterAction::ConnectBluetooth(path) => {
                                                dbus.send_bluetooth(BluetoothCommand::Connect(
                                                    path,
                                                ));
                                            }
                                            ControlCenterAction::DisconnectBluetooth(path) => {
                                                dbus.send_bluetooth(BluetoothCommand::Disconnect(
                                                    path,
                                                ));
                                            }
                                            ControlCenterAction::ToggleMute => {
                                                audio.send(AudioCommand::ToggleDefaultSinkMute);
                                            }
                                            ControlCenterAction::SetVolumePct(pct) => {
                                                if let Some(node_id) =
                                                    audio.state().default_sink().map(|d| d.id)
                                                {
                                                    audio.send(AudioCommand::SetVolume {
                                                        node_id,
                                                        volume_pct: pct,
                                                    });
                                                }
                                                if let Some(cc) = control_center.as_mut() {
                                                    cc.view.begin_slider_drag(
                                                        ControlCenterSlider::Volume,
                                                        pct,
                                                    );
                                                    cc.dirty = true;
                                                    if !cc.frame_pending {
                                                        if let Some((w, h)) = cc.configured {
                                                            let audio_state = audio.state();
                                                            present_control_center(
                                                                &mut client,
                                                                gpu.as_mut(),
                                                                cc,
                                                                &config,
                                                                &audio_state,
                                                                &dbus_snap,
                                                                tema_ipc.state(),
                                                                None,
                                                                w,
                                                                h,
                                                                true,
                                                            )?;
                                                        }
                                                    }
                                                }
                                            }
                                            ControlCenterAction::SelectSink(name) => {
                                                audio.send(AudioCommand::SetDefaultSink { name });
                                            }
                                            ControlCenterAction::SelectSource(name) => {
                                                audio.send(AudioCommand::SetDefaultSource { name });
                                            }
                                            ControlCenterAction::SetBrightnessPct(pct) => {
                                                dbus.send_system(SystemCommand::SetBrightnessPct(
                                                    pct,
                                                ));
                                                if let Some(cc) = control_center.as_mut() {
                                                    cc.view.begin_slider_drag(
                                                        ControlCenterSlider::Brightness,
                                                        pct,
                                                    );
                                                    cc.brightness_last_sent = Some(Instant::now());
                                                    cc.brightness_pending_pct = None;
                                                    cc.dirty = true;
                                                    if !cc.frame_pending {
                                                        if let Some((w, h)) = cc.configured {
                                                            let audio_state = audio.state();
                                                            present_control_center(
                                                                &mut client,
                                                                gpu.as_mut(),
                                                                cc,
                                                                &config,
                                                                &audio_state,
                                                                &dbus_snap,
                                                                tema_ipc.state(),
                                                                None,
                                                                w,
                                                                h,
                                                                true,
                                                            )?;
                                                        }
                                                    }
                                                }
                                            }
                                            ControlCenterAction::SetScreenshotDelay(secs) => {
                                                let secs =
                                                    screenshot::normalize_screenshot_delay(secs);
                                                if secs != screenshot_delay_secs {
                                                    screenshot_delay_secs = secs;
                                                    screenshot::save_screenshot_delay(
                                                        &screenshot_state_path,
                                                        secs,
                                                    );
                                                }
                                                if let Some(cc) = control_center.as_mut() {
                                                    if cc.view.screenshot_delay() != secs {
                                                        cc.view.set_screenshot_delay(secs);
                                                        if let Some((w, h)) = cc.configured {
                                                            let audio_state = audio.state();
                                                            present_control_center(
                                                                &mut client,
                                                                gpu.as_mut(),
                                                                cc,
                                                                &config,
                                                                &audio_state,
                                                                &dbus_snap,
                                                                tema_ipc.state(),
                                                                None,
                                                                w,
                                                                h,
                                                                cc.view.has_active_animations(),
                                                            )?;
                                                        }
                                                    }
                                                }
                                            }
                                            ControlCenterAction::TakeScreenshot {
                                                mode,
                                                delay_secs,
                                            } => {
                                                let output_id = control_center
                                                    .as_ref()
                                                    .and_then(|cc| cc.output_id)
                                                    .or_else(|| bars.first().map(|b| b.output_id))
                                                    .or_else(|| {
                                                        client
                                                            .outputs()
                                                            .first()
                                                            .map(|o| o.wl_output_id)
                                                    });
                                                if screenshot_countdown.is_some() {
                                                    cleanup_screenshot_countdown(
                                                        &mut screenshot_countdown,
                                                        &mut client,
                                                    );
                                                }
                                                if screenshot_feedback.is_some() {
                                                    cleanup_screenshot_feedback(
                                                        &mut screenshot_feedback,
                                                        &mut client,
                                                    );
                                                }
                                                let audio_state = audio.state();
                                                let click_now = Instant::now();
                                                request_close_control_center(
                                                    &mut control_center,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &audio_popup,
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    &config,
                                                    &audio_state,
                                                    &dbus,
                                                    &dbus_snap,
                                                    tema_ipc.state(),
                                                    click_now,
                                                )?;
                                                let delay = screenshot_initial_delay(
                                                    mode, delay_secs, true,
                                                );
                                                pending_screenshot = Some(PendingScreenshot {
                                                    mode,
                                                    output_id,
                                                    run_at: click_now + delay,
                                                    delay_secs,
                                                    target_toplevel_id: None,
                                                    crop: None,
                                                    feedback_source_rect: None,
                                                });
                                                sync_screenshot_countdown(
                                                    &mut screenshot_countdown,
                                                    pending_screenshot.as_ref(),
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    &config,
                                                    &bars,
                                                    tema_ipc.state(),
                                                    click_now,
                                                )?;
                                            }
                                            ControlCenterAction::InspectWindow => {
                                                let output_id = control_center
                                                    .as_ref()
                                                    .and_then(|cc| cc.output_id)
                                                    .or_else(|| bars.first().map(|b| b.output_id))
                                                    .or_else(|| {
                                                        client
                                                            .outputs()
                                                            .first()
                                                            .map(|o| o.wl_output_id)
                                                    });
                                                close_control_center(
                                                    &mut control_center,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &audio_popup,
                                                    &mut client,
                                                    &dbus,
                                                );
                                                if screenshot_overlay.is_some() {
                                                    cleanup_screenshot_overlay(
                                                        &mut screenshot_overlay,
                                                        &mut client,
                                                    );
                                                }
                                                let _ = client.flush();
                                                open_window_inspector(
                                                    &mut window_inspector,
                                                    &mut client,
                                                    &bars,
                                                    tema_ipc.state(),
                                                    output_id,
                                                )?;
                                            }
                                            ControlCenterAction::OpenSettings => {
                                                close_control_center(
                                                    &mut control_center,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &audio_popup,
                                                    &mut client,
                                                    &dbus,
                                                );
                                                spawn_settings(None);
                                            }
                                            ControlCenterAction::Power(PowerAction::Lock) => {
                                                close_control_center(
                                                    &mut control_center,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &audio_popup,
                                                    &mut client,
                                                    &dbus,
                                                );
                                                spawn_lock_screen();
                                            }
                                            ControlCenterAction::Power(act) => {
                                                close_control_center(
                                                    &mut control_center,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &audio_popup,
                                                    &mut client,
                                                    &dbus,
                                                );
                                                dbus.send_system(SystemCommand::Power(act));
                                            }
                                            ControlCenterAction::RefreshDrives => {
                                                dbus.send_storage(StorageCommand::Refresh);
                                            }
                                            ControlCenterAction::OpenDriveMount(mount_point) => {
                                                open_path_in_file_manager(&config, &mount_point);
                                            }
                                            ControlCenterAction::OpenDriveTerminal(mount_point) => {
                                                open_path_in_terminal(&config, &mount_point);
                                            }
                                            ControlCenterAction::MountDriveVolume(object_path) => {
                                                dbus.send_storage(StorageCommand::Mount {
                                                    object_path,
                                                    open_after: false,
                                                });
                                            }
                                            ControlCenterAction::UnlockDriveVolume(object_path) => {
                                                if let Some(req) = build_luks_unlock_request(
                                                    &dbus_snap.storage,
                                                    &object_path,
                                                    false,
                                                ) {
                                                    open_luks_modal(
                                                        &mut luks_modal,
                                                        req,
                                                        tema_ipc.state().session_locked,
                                                        &polkit_modal,
                                                        &pinentry_modal,
                                                        &mut anr_modal,
                                                        &mut monitor_popup,
                                                        &mut monitor_hover,
                                                        &mut media_popup,
                                                        &mut media_hover,
                                                        &mut control_center,
                                                        &mut audio_popup,
                                                        &mut preview_popup,
                                                        &mut preview_texture_cache,
                                                        &mut switcher_popup,
                                                        &mut tray_menu_popup,
                                                        &mut pending_tray_menu_anchor,
                                                        &mut launcher_popup,
                                                        &mut key_repeat,
                                                        &mut screenshot_overlay,
                                                        &mut window_inspector,
                                                        &mut backdrop,
                                                        &mut collector,
                                                        &mut client,
                                                        &config,
                                                        &dbus,
                                                    )?;
                                                }
                                            }
                                            ControlCenterAction::EjectDrive(drive_path) => {
                                                dbus.send_storage(StorageCommand::PowerOffDrive {
                                                    drive_path,
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(ap) = audio_popup
                            .as_ref()
                            .filter(|a| a.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT && !ap.closing {
                                if let Some((x, y)) = ap.pointer_pos {
                                    let scale = effective_scale(&ap.ids, ap.scale_120);
                                    if let Some(action) =
                                        ap.view.hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        match action {
                                            AudioPopupAction::SelectTab(tab) => {
                                                if let Some(ap) = audio_popup.as_mut() {
                                                    ap.view.set_active_tab(tab);
                                                    let audio_state = audio.state();
                                                    resize_audio_popup(
                                                        ap,
                                                        &audio_state,
                                                        &mut client,
                                                    );
                                                    ap.dirty = true;
                                                    if !ap.frame_pending {
                                                        if let Some((w, h)) = ap.configured {
                                                            present_audio_popup(
                                                                &mut client,
                                                                gpu.as_mut(),
                                                                ap,
                                                                &config,
                                                                &audio_state,
                                                                None,
                                                                w,
                                                                h,
                                                                ap.view.has_active_animations(),
                                                            )?;
                                                        }
                                                    }
                                                }
                                            }
                                            AudioPopupAction::ToggleDefaultSinkMute => {
                                                audio.send(AudioCommand::ToggleDefaultSinkMute);
                                            }
                                            AudioPopupAction::ToggleDefaultSourceMute => {
                                                if let Some(src) = audio.state().default_source() {
                                                    audio.send(AudioCommand::SetMute {
                                                        node_id: src.id,
                                                        muted: !src.muted,
                                                    });
                                                }
                                            }
                                            AudioPopupAction::SetSinkVolume(pct)
                                            | AudioPopupAction::SetSourceVolume(pct)
                                            | AudioPopupAction::SetStreamVolume {
                                                volume_pct: pct,
                                                ..
                                            } => {
                                                let (slider, node_id) = match action {
                                                    AudioPopupAction::SetSinkVolume(_) => (
                                                        AudioPopupSlider::Output,
                                                        audio.state().default_sink().map(|d| d.id),
                                                    ),
                                                    AudioPopupAction::SetSourceVolume(_) => (
                                                        AudioPopupSlider::Input,
                                                        audio
                                                            .state()
                                                            .default_source()
                                                            .map(|d| d.id),
                                                    ),
                                                    AudioPopupAction::SetStreamVolume {
                                                        node_id,
                                                        ..
                                                    } => (
                                                        AudioPopupSlider::Stream(node_id),
                                                        Some(node_id),
                                                    ),
                                                    _ => unreachable!(),
                                                };
                                                if let Some(node_id) = node_id {
                                                    audio.send(AudioCommand::SetVolume {
                                                        node_id,
                                                        volume_pct: pct,
                                                    });
                                                }
                                                if let Some(ap) = audio_popup.as_mut() {
                                                    ap.view.begin_slider_drag(slider, pct);
                                                    ap.dirty = true;
                                                    if !ap.frame_pending {
                                                        if let Some((w, h)) = ap.configured {
                                                            let audio_state = audio.state();
                                                            present_audio_popup(
                                                                &mut client,
                                                                gpu.as_mut(),
                                                                ap,
                                                                &config,
                                                                &audio_state,
                                                                None,
                                                                w,
                                                                h,
                                                                true,
                                                            )?;
                                                        }
                                                    }
                                                }
                                            }
                                            AudioPopupAction::SelectSink(name) => {
                                                audio.send(AudioCommand::SetDefaultSink { name });
                                            }
                                            AudioPopupAction::SelectSource(name) => {
                                                audio.send(AudioCommand::SetDefaultSource { name });
                                            }
                                            AudioPopupAction::ToggleStreamMute(node_id) => {
                                                if let Some(stream) = audio
                                                    .state()
                                                    .streams
                                                    .iter()
                                                    .find(|s| s.id == node_id)
                                                {
                                                    audio.send(AudioCommand::SetMute {
                                                        node_id,
                                                        muted: !stream.muted,
                                                    });
                                                }
                                            }
                                            AudioPopupAction::OpenSoundSettings => {
                                                close_audio_popup(
                                                    &mut audio_popup,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &control_center,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &mut client,
                                                );
                                                spawn_settings(None);
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(menu) = tray_menu_popup
                            .as_ref()
                            .filter(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT && !menu.closing {
                                if let Some((x, y)) = menu.pointer_pos {
                                    let scale = effective_scale(&menu.ids, menu.scale_120);
                                    if let Some(TrayMenuAction::ClickItem(id)) =
                                        menu.view.hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        dbus.send_tray(TrayCommand::ClickMenuItem {
                                            bus_name: menu.bus_name.clone(),
                                            menu_path: menu.menu_path.clone(),
                                            id,
                                        });
                                        request_close_tray_menu(
                                            &mut tray_menu_popup,
                                            &mut backdrop,
                                            &polkit_modal,
                                            &pinentry_modal,
                                            &anr_modal,
                                            &luks_modal,
                                            &control_center,
                                            &launcher_popup,
                                            &audio_popup,
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                            &dbus,
                                            &mut pending_tray_menu_anchor,
                                            false,
                                            Instant::now(),
                                        )?;
                                    }
                                }
                            }
                        } else if let Some(preview) = preview_popup
                            .as_ref()
                            .filter(|p| p.ids.surface_id == surface_id)
                        {
                            if !preview.closing {
                                if let Some((x, y)) = preview.pointer_pos {
                                    let scale = effective_scale(&preview.ids, preview.scale_120);
                                    if let Some(PreviewAction::FocusWindow(id)) = preview
                                        .view
                                        .hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        if let Err(e) = tema_ipc.focus_window(id) {
                                            log::warn!("focus_window({id}) failed: {e}");
                                        }
                                        request_close_preview(
                                            &mut preview_popup,
                                            &mut preview_texture_cache,
                                            &mut client,
                                            gpu.as_mut(),
                                            &config,
                                            Instant::now(),
                                        )?;
                                    }
                                }
                            }
                        } else if let Some(switcher) = switcher_popup
                            .as_ref()
                            .filter(|s| s.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT {
                                if let Some((x, y)) = switcher.pointer_pos {
                                    let scale = effective_scale(&switcher.ids, switcher.scale_120);
                                    if let Some(WindowSwitcherAction::FocusWindow(id)) = switcher
                                        .view
                                        .hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        if let Err(e) = tema_ipc.focus_window(id) {
                                            log::warn!("focus_window({id}) failed: {e}");
                                        }
                                    }
                                }
                            }
                        } else if let Some(notif) = notif_surface
                            .as_ref()
                            .filter(|n| n.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT {
                                if let Some((x, y)) = notif.pointer_pos {
                                    let scale = effective_scale(&notif.ids, notif.scale_120);
                                    if let Some(action) =
                                        notif.view.hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        match action {
                                            ToastAction::Dismiss(id) => {
                                                if dbus_snap.notifications.is_internal(id) {
                                                    internal_toast_actions.remove(id);
                                                    dbus.dismiss_internal_notification(id);
                                                } else {
                                                    dbus.send_notification(
                                                        NotificationCommand::Dismiss {
                                                            id,
                                                            reason: CLOSE_REASON_DISMISSED,
                                                        },
                                                    );
                                                }
                                            }
                                            ToastAction::Invoke { id, key } => {
                                                if dbus_snap.notifications.is_internal(id) {
                                                    let resident = dbus_snap
                                                        .notifications
                                                        .active
                                                        .iter()
                                                        .find(|n| n.id == id)
                                                        .is_some_and(|n| n.resident);
                                                    let action = internal_toast_actions
                                                        .resolve(id, &key, resident);
                                                    if !resident {
                                                        dbus.dismiss_internal_notification(id);
                                                    }
                                                    if let Some(action) = action {
                                                        match action {
                                                            ShellNotificationAction::StorageMount {
                                                                object_path,
                                                                open_after,
                                                            } => {
                                                                dbus.send_storage(
                                                                    StorageCommand::Mount {
                                                                        object_path,
                                                                        open_after,
                                                                    },
                                                                );
                                                            }
                                                            ShellNotificationAction::StorageOpen {
                                                                mount_point,
                                                            } => {
                                                                open_path_in_file_manager(
                                                                    &config,
                                                                    &mount_point,
                                                                );
                                                            }
                                                            ShellNotificationAction::StorageEject {
                                                                drive_path,
                                                            } => {
                                                                dbus.send_storage(
                                                                    StorageCommand::PowerOffDrive {
                                                                        drive_path,
                                                                    },
                                                                );
                                                            }
                                                            ShellNotificationAction::StorageUnlock {
                                                                object_path,
                                                            } => {
                                                                if let Some(req) =
                                                                    build_luks_unlock_request(
                                                                        &dbus_snap.storage,
                                                                        &object_path,
                                                                        config.devices.auto_open,
                                                                    )
                                                                {
                                                                    open_luks_modal(
                                                                        &mut luks_modal,
                                                                        req,
                                                                        tema_ipc
                                                                            .state()
                                                                            .session_locked,
                                                                        &polkit_modal,
                                                                        &pinentry_modal,
                                                                        &mut anr_modal,
                                                                        &mut monitor_popup,
                                                                        &mut monitor_hover,
                                                                        &mut media_popup,
                                                                        &mut media_hover,
                                                                        &mut control_center,
                                                                        &mut audio_popup,
                                                                        &mut preview_popup,
                                                                        &mut preview_texture_cache,
                                                                        &mut switcher_popup,
                                                                        &mut tray_menu_popup,
                                                                        &mut pending_tray_menu_anchor,
                                                                        &mut launcher_popup,
                                                                        &mut key_repeat,
                                                                        &mut screenshot_overlay,
                                                                        &mut window_inspector,
                                                                        &mut backdrop,
                                                                        &mut collector,
                                                                        &mut client,
                                                                        &config,
                                                                        &dbus,
                                                                    )?;
                                                                }
                                                            }
                                                            ShellNotificationAction::MonitorExtend {
                                                                output,
                                                            } => {
                                                                if let Err(err) = tema_ipc
                                                                    .set_output_mirror(&output, None)
                                                                {
                                                                    log::warn!("set_output_mirror({output}, None) failed: {err}");
                                                                }
                                                                if let Err(err) = tema_ipc
                                                                    .set_output_enabled(&output, true)
                                                                {
                                                                    log::warn!("set_output_enabled({output}, true) failed: {err}");
                                                                }
                                                                let disabled_internals: Vec<String> = tema_ipc
                                                                    .state()
                                                                    .outputs
                                                                    .iter()
                                                                    .filter(|o| {
                                                                        o.name != output
                                                                            && is_physical_output(o)
                                                                            && is_internal_connector(&o.name)
                                                                            && !o.enabled
                                                                    })
                                                                    .map(|o| o.name.clone())
                                                                    .collect();
                                                                for internal in disabled_internals {
                                                                    if let Err(err) = tema_ipc
                                                                        .set_output_enabled(&internal, true)
                                                                    {
                                                                        log::warn!("set_output_enabled({internal}, true) failed: {err}");
                                                                    }
                                                                }
                                                            }
                                                            ShellNotificationAction::MonitorMirror {
                                                                output,
                                                                source,
                                                            } => {
                                                                if let Err(err) = tema_ipc
                                                                    .set_output_mirror(
                                                                        &output,
                                                                        Some(&source),
                                                                    )
                                                                {
                                                                    log::warn!("set_output_mirror({output}, Some({source})) failed: {err}");
                                                                }
                                                            }
                                                            ShellNotificationAction::MonitorExternalOnly {
                                                                disable_output,
                                                                keep_output,
                                                            } => {
                                                                if let Err(err) = tema_ipc
                                                                    .set_output_mirror(
                                                                        &keep_output,
                                                                        None,
                                                                    )
                                                                {
                                                                    log::warn!("set_output_mirror({keep_output}, None) failed: {err}");
                                                                }
                                                                if let Err(err) = tema_ipc
                                                                    .set_output_enabled(
                                                                        &keep_output,
                                                                        true,
                                                                    )
                                                                {
                                                                    log::warn!("set_output_enabled({keep_output}, true) failed: {err}");
                                                                }
                                                                if let Err(err) = tema_ipc
                                                                    .set_output_enabled(
                                                                        &disable_output,
                                                                        false,
                                                                    )
                                                                {
                                                                    log::warn!("set_output_enabled({disable_output}, false) failed: {err}");
                                                                }
                                                            }
                                                            ShellNotificationAction::OpenSettingsPage {
                                                                page,
                                                            } => {
                                                                spawn_settings(Some(&page));
                                                            }
                                                            ShellNotificationAction::AudioSwitchSink {
                                                                sink_name,
                                                            } => {
                                                                audio.send(
                                                                    AudioCommand::SetDefaultSink {
                                                                        name: sink_name,
                                                                    },
                                                                );
                                                            }
                                                            ShellNotificationAction::MtpOpenUri {
                                                                uri,
                                                            } => {
                                                                let err_tx = gio_err_tx.clone();
                                                                let wake = gio_wakeup.clone();
                                                                spawn_gio_mount_and_open(
                                                                    uri,
                                                                    config
                                                                        .devices
                                                                        .file_manager
                                                                        .clone(),
                                                                    move |err| {
                                                                        let _ = err_tx.send(err);
                                                                        wake.wake();
                                                                    },
                                                                );
                                                            }
                                                        }
                                                    }
                                                } else {
                                                    dbus.send_notification(
                                                        NotificationCommand::InvokeAction {
                                                            id,
                                                            action_key: key,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            let bar_click = bars
                                .iter()
                                .find(|b| b.ids.surface_id == surface_id)
                                .map(|bar| {
                                    let hovered = bar.view.hovered();
                                    let is_media =
                                        hovered.is_some_and(|hit| bar.view.is_media_hit(hit));
                                    let is_audio = hovered
                                        .and_then(|hit| bar.view.audio_step_for_hit(hit))
                                        .is_some();
                                    let action =
                                        hovered.and_then(|hit| bar.view.action_for_hit(hit));
                                    let tray_hit = hovered.and_then(|hit| {
                                        let item = bar.view.tray_item_for_hit(hit)?.clone();
                                        let scale = effective_scale(&bar.ids, bar.scale_120);
                                        let slot_center = bar
                                            .view
                                            .last_layout()
                                            .hit_rects
                                            .iter()
                                            .find(|hr| hr.id == hit)
                                            .map(|hr| {
                                                (
                                                    (hr.rect.x + hr.rect.width * 0.5) / scale,
                                                    (hr.rect.y + hr.rect.height * 0.5) / scale,
                                                )
                                            })
                                            .unwrap_or((0.0, 0.0));
                                        let bar_w = bar.configured.map(|(w, _)| w).unwrap_or(1280);
                                        let bar_cfg =
                                            config.bar_for_output(bar.output_name.as_deref());
                                        Some((
                                            item,
                                            slot_center,
                                            bar_w,
                                            bar_cfg.position,
                                            bar_cfg.height,
                                        ))
                                    });
                                    (
                                        bar.output_id,
                                        bar.output_name.clone(),
                                        is_media,
                                        is_audio,
                                        action,
                                        tray_hit,
                                    )
                                });
                            if let Some((
                                output_id,
                                output_name,
                                is_media,
                                is_audio,
                                action,
                                tray_hit,
                            )) = bar_click
                            {
                                if is_media {
                                    match button {
                                        0x110 => {
                                            if polkit_modal.is_some()
                                                || pinentry_modal.is_some()
                                                || anr_modal.is_some()
                                                || luks_modal.is_some()
                                            {
                                                continue;
                                            }
                                            toggle_media_popup(
                                                &mut media_popup,
                                                &mut media_hover,
                                                &mut monitor_popup,
                                                &mut monitor_hover,
                                                &mut control_center,
                                                &mut audio_popup,
                                                &mut preview_popup,
                                                &mut preview_texture_cache,
                                                &mut tray_menu_popup,
                                                &mut pending_tray_menu_anchor,
                                                &launcher_popup,
                                                &mut backdrop,
                                                &polkit_modal,
                                                &pinentry_modal,
                                                &anr_modal,
                                                &luks_modal,
                                                &mut collector,
                                                &mut client,
                                                gpu.as_mut(),
                                                &config,
                                                &dbus,
                                                &dbus_snap.media,
                                                &media_art_tex,
                                                Some((output_id, output_name)),
                                                &bars,
                                                Instant::now(),
                                            )?;
                                        }
                                        0x111 => dbus.send_media(MediaCommand::PlayPause),
                                        0x112 => dbus.send_media(MediaCommand::Next),
                                        _ => {}
                                    }
                                } else if let Some((item, (cx, cy), bar_w, bar_pos, bar_h)) =
                                    tray_hit
                                {
                                    match button {
                                        0x110 => {
                                            dbus.send_tray(TrayCommand::Activate {
                                                bus_name: item.bus_name,
                                                object_path: item.object_path,
                                                x: cx.round() as i32,
                                                y: cy.round() as i32,
                                            });
                                        }
                                        0x111 => {
                                            if polkit_modal.is_some()
                                                || pinentry_modal.is_some()
                                                || anr_modal.is_some()
                                                || luks_modal.is_some()
                                            {
                                                continue;
                                            }
                                            if let Some(menu_path) = item.menu_path {
                                                close_preview_popup(
                                                    &mut preview_popup,
                                                    &mut preview_texture_cache,
                                                    &mut client,
                                                );
                                                close_control_center(
                                                    &mut control_center,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &audio_popup,
                                                    &mut client,
                                                    &dbus,
                                                );
                                                close_audio_popup(
                                                    &mut audio_popup,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &control_center,
                                                    &tray_menu_popup,
                                                    &launcher_popup,
                                                    &mut client,
                                                );
                                                if monitor_popup.is_some() {
                                                    close_monitor_popup(
                                                        &mut monitor_popup,
                                                        &mut monitor_hover,
                                                        &mut collector,
                                                        &mut client,
                                                    );
                                                }
                                                if media_popup.is_some() {
                                                    close_media_popup(
                                                        &mut media_popup,
                                                        &mut media_hover,
                                                        &mut client,
                                                    );
                                                }
                                                close_tray_menu_popup(
                                                    &mut tray_menu_popup,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &control_center,
                                                    &launcher_popup,
                                                    &audio_popup,
                                                    &mut client,
                                                    &dbus,
                                                    &mut pending_tray_menu_anchor,
                                                    false,
                                                );
                                                pending_tray_menu_anchor = Some(TrayMenuAnchor {
                                                    output_id,
                                                    output_name,
                                                    bar_position: bar_pos,
                                                    bar_height: bar_h,
                                                    bar_width: bar_w,
                                                    slot_center_x: cx,
                                                    bus_name: item.bus_name.clone(),
                                                    menu_path: menu_path.clone(),
                                                });
                                                dbus.send_tray(TrayCommand::OpenMenu {
                                                    bus_name: item.bus_name,
                                                    menu_path,
                                                });
                                            }
                                        }
                                        _ => {}
                                    }
                                } else if is_audio {
                                    match button {
                                        wl_pointer::BTN_LEFT => {
                                            if polkit_modal.is_some()
                                                || pinentry_modal.is_some()
                                                || anr_modal.is_some()
                                                || luks_modal.is_some()
                                            {
                                                continue;
                                            }
                                            let audio_state = audio.state();
                                            toggle_audio_popup(
                                                &mut audio_popup,
                                                &mut monitor_popup,
                                                &mut monitor_hover,
                                                &mut media_popup,
                                                &mut media_hover,
                                                &mut control_center,
                                                &mut preview_popup,
                                                &mut preview_texture_cache,
                                                &mut tray_menu_popup,
                                                &mut pending_tray_menu_anchor,
                                                &mut launcher_popup,
                                                &mut key_repeat,
                                                &mut backdrop,
                                                &polkit_modal,
                                                &pinentry_modal,
                                                &anr_modal,
                                                &luks_modal,
                                                &mut collector,
                                                &mut client,
                                                gpu.as_mut(),
                                                &config,
                                                &audio_state,
                                                &dbus,
                                                &bars,
                                                Some((output_id, output_name)),
                                                Instant::now(),
                                            )?;
                                        }
                                        BTN_MIDDLE => {
                                            audio.send(AudioCommand::ToggleDefaultSinkMute);
                                        }
                                        _ => {}
                                    }
                                } else if button == wl_pointer::BTN_LEFT {
                                    if let Some(action) = action {
                                        match action {
                                            BarAction::SwitchWorkspace(idx) => {
                                                if let Err(e) = tema_ipc.switch_workspace(idx) {
                                                    log::warn!(
                                                        "switch_workspace({idx}) failed: {e}"
                                                    );
                                                }
                                            }
                                            BarAction::ToggleStats => {
                                                if polkit_modal.is_some()
                                                    || pinentry_modal.is_some()
                                                    || anr_modal.is_some()
                                                    || luks_modal.is_some()
                                                {
                                                    continue;
                                                }
                                                toggle_monitor_popup(
                                                    &mut monitor_popup,
                                                    &mut monitor_hover,
                                                    &mut media_popup,
                                                    &mut media_hover,
                                                    &mut control_center,
                                                    &mut audio_popup,
                                                    &mut preview_popup,
                                                    &mut preview_texture_cache,
                                                    &mut tray_menu_popup,
                                                    &mut pending_tray_menu_anchor,
                                                    &launcher_popup,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &mut collector,
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    &config,
                                                    &dbus,
                                                    Some((output_id, output_name)),
                                                    &mut next_sample_at,
                                                    &mut bars,
                                                    &mut bars_dirty,
                                                    Instant::now(),
                                                )?;
                                            }
                                            BarAction::ToggleDrives => {
                                                if polkit_modal.is_some()
                                                    || pinentry_modal.is_some()
                                                    || anr_modal.is_some()
                                                    || luks_modal.is_some()
                                                {
                                                    continue;
                                                }
                                                let audio_state = audio.state();
                                                toggle_control_center_with_drawer(
                                                    &mut control_center,
                                                    &mut audio_popup,
                                                    &mut monitor_popup,
                                                    &mut monitor_hover,
                                                    &mut media_popup,
                                                    &mut media_hover,
                                                    &mut preview_popup,
                                                    &mut preview_texture_cache,
                                                    &mut tray_menu_popup,
                                                    &mut pending_tray_menu_anchor,
                                                    &launcher_popup,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &mut collector,
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    &config,
                                                    &audio_state,
                                                    &dbus,
                                                    &dbus_snap,
                                                    tema_ipc.state(),
                                                    &bars,
                                                    Some((output_id, output_name)),
                                                    screenshot_delay_secs,
                                                    Some(ControlCenterDrawer::Drives),
                                                    Instant::now(),
                                                )?;
                                            }
                                            BarAction::ToggleControlCenter => {
                                                if polkit_modal.is_some()
                                                    || pinentry_modal.is_some()
                                                    || anr_modal.is_some()
                                                    || luks_modal.is_some()
                                                {
                                                    continue;
                                                }
                                                let audio_state = audio.state();
                                                toggle_control_center(
                                                    &mut control_center,
                                                    &mut audio_popup,
                                                    &mut monitor_popup,
                                                    &mut monitor_hover,
                                                    &mut media_popup,
                                                    &mut media_hover,
                                                    &mut preview_popup,
                                                    &mut preview_texture_cache,
                                                    &mut tray_menu_popup,
                                                    &mut pending_tray_menu_anchor,
                                                    &launcher_popup,
                                                    &mut backdrop,
                                                    &polkit_modal,
                                                    &pinentry_modal,
                                                    &anr_modal,
                                                    &luks_modal,
                                                    &mut collector,
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    &config,
                                                    &audio_state,
                                                    &dbus,
                                                    &dbus_snap,
                                                    tema_ipc.state(),
                                                    &bars,
                                                    Some((output_id, output_name)),
                                                    screenshot_delay_secs,
                                                    Instant::now(),
                                                )?;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                ShellEvent::PointerAxis { surface_id, axis, value } => {
                    if axis == wl_pointer::AXIS_VERTICAL_SCROLL && value != 0.0 {
                        if let Some(launcher) = launcher_popup
                            .as_mut()
                            .filter(|l| l.ids.surface_id == surface_id && !l.view.is_closing())
                        {
                            let delta_rows = if value > 0.0 { 1 } else { -1 };
                            if launcher.state.scroll_by(delta_rows) {
                                if let Some((w, h)) = launcher.configured {
                                    let active = launcher.view.tick(Instant::now());
                                    present_launcher(
                                        &mut client,
                                        gpu.as_mut(),
                                        launcher,
                                        &config,
                                        &mut launcher_icons,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            }
                        } else if let Some(bar) =
                            bars.iter().find(|b| b.ids.surface_id == surface_id)
                        {
                            if let Some(hit) = bar.view.hovered() {
                                if let Some(step) = bar.view.audio_step_for_hit(hit) {
                                    let delta_pct =
                                        if value < 0.0 { step as i8 } else { -(step as i8) };
                                    audio.send(AudioCommand::StepDefaultSinkVolume { delta_pct });
                                }
                            }
                        } else if let Some(cc) = control_center.as_mut().filter(|c| {
                            c.ids.surface_id == surface_id
                                && !c.closing
                                && c.view.dragging_slider().is_none()
                        }) {
                            if let Some((x, y)) = cc.pointer_pos {
                                let scale = effective_scale(&cc.ids, cc.scale_120);
                                let delta: i8 = if value < 0.0 { 5 } else { -5 };
                                match cc.view.slider_at((x as f32) * scale, (y as f32) * scale) {
                                    Some(ControlCenterSlider::Volume) => {
                                        cc.view.clear_slider_override(ControlCenterSlider::Volume);
                                        audio.send(AudioCommand::StepDefaultSinkVolume {
                                            delta_pct: delta,
                                        });
                                    }
                                    Some(ControlCenterSlider::Brightness) => {
                                        let scroll_now = Instant::now();
                                        let cur = cc.view.displayed_brightness_pct(
                                            dbus_snap.brightness.percent(),
                                        );
                                        let next = step_clamped_pct(cur, delta);
                                        cc.view.set_slider_optimistic(
                                            ControlCenterSlider::Brightness,
                                            next,
                                            scroll_now,
                                        );
                                        dbus.send_system(SystemCommand::SetBrightnessPct(next));
                                        cc.dirty = true;
                                        if !cc.frame_pending {
                                            if let Some((w, h)) = cc.configured {
                                                let audio_state = audio.state();
                                                present_control_center(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    cc,
                                                    &config,
                                                    &audio_state,
                                                    &dbus_snap,
                                                    tema_ipc.state(),
                                                    None,
                                                    w,
                                                    h,
                                                    cc.view.has_active_animations(),
                                                )?;
                                            }
                                        }
                                    }
                                    None => {}
                                }
                            }
                        } else if let Some(ap) = audio_popup.as_mut().filter(|a| {
                            a.ids.surface_id == surface_id
                                && !a.closing
                                && a.view.dragging_slider().is_none()
                        }) {
                            if let Some((x, y)) = ap.pointer_pos {
                                let scale = effective_scale(&ap.ids, ap.scale_120);
                                let delta: i8 = if value < 0.0 { 5 } else { -5 };
                                if let Some(slider) =
                                    ap.view.slider_at((x as f32) * scale, (y as f32) * scale)
                                {
                                    let audio_state = audio.state();
                                    let target = match slider {
                                        AudioPopupSlider::Output => {
                                            audio_state.default_sink().map(|d| (d.id, d.volume_pct))
                                        }
                                        AudioPopupSlider::Input => audio_state
                                            .default_source()
                                            .map(|d| (d.id, d.volume_pct)),
                                        AudioPopupSlider::Stream(id) => audio_state
                                            .streams
                                            .iter()
                                            .find(|s| s.id == id)
                                            .map(|s| (s.id, s.volume_pct)),
                                    };
                                    if let Some((node_id, actual_pct)) = target {
                                        let scroll_now = Instant::now();
                                        let cur = ap.view.displayed_slider_pct(slider, actual_pct);
                                        let next_pct = step_clamped_pct(cur, delta);
                                        ap.view.set_slider_optimistic(slider, next_pct, scroll_now);
                                        audio.send(AudioCommand::SetVolume {
                                            node_id,
                                            volume_pct: next_pct,
                                        });
                                        ap.dirty = true;
                                        if !ap.frame_pending {
                                            if let Some((w, h)) = ap.configured {
                                                present_audio_popup(
                                                    &mut client,
                                                    gpu.as_mut(),
                                                    ap,
                                                    &config,
                                                    &audio_state,
                                                    None,
                                                    w,
                                                    h,
                                                    ap.view.has_active_animations(),
                                                )?;
                                            }
                                        }
                                    }
                                } else if ap.view.scroll_by((value as f32) * 2.5 * scale) {
                                    ap.dirty = true;
                                    if !ap.frame_pending {
                                        if let Some((w, h)) = ap.configured {
                                            let audio_state = audio.state();
                                            present_audio_popup(
                                                &mut client,
                                                gpu.as_mut(),
                                                ap,
                                                &config,
                                                &audio_state,
                                                None,
                                                w,
                                                h,
                                                ap.view.has_active_animations(),
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                ShellEvent::Key { keysym, utf8, pressed, modifiers } => {
                    if let Some(modal) = polkit_modal.as_mut() {
                        if modal.view.is_closing() {
                            continue;
                        }
                        if pressed && keysym == 0xff1b {
                            let cookie = modal.request.cookie.clone();
                            dbus.send_polkit(PolkitCommand::Cancel { cookie: cookie.clone() });
                            cancelled_polkit_cookie = Some(cookie);
                            request_close_polkit_modal(
                                &mut polkit_modal,
                                &mut backdrop,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                Instant::now(),
                            )?;
                            continue;
                        }
                        match modal.password.handle_key(keysym, &utf8, pressed) {
                            PasswordEvent::Changed | PasswordEvent::Cleared => {
                                if let Some((w, h)) = modal.configured {
                                    present_polkit_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        modal.view.is_animating() || modal.password.is_animating(),
                                    )?;
                                }
                            }
                            PasswordEvent::Submit => {
                                let pw = modal.password.take_password();
                                let cookie = modal.request.cookie.clone();
                                dbus.send_polkit(PolkitCommand::Submit { cookie, password: pw });
                                if let Some((w, h)) = modal.configured {
                                    present_polkit_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        modal.view.is_animating() || modal.password.is_animating(),
                                    )?;
                                }
                            }
                            PasswordEvent::None => {}
                        }
                        continue;
                    }
                    if let Some(outcome) = pinentry_modal.as_mut().map(|modal| {
                        if modal.view.is_closing() {
                            PinentryKeyOutcome::None
                        } else {
                            modal
                                .state
                                .handle_key(&modal.request, keysym, &utf8, pressed)
                        }
                    }) {
                        match outcome {
                            PinentryKeyOutcome::Cancel => {
                                request_close_pinentry_modal(
                                    &mut pinentry_modal,
                                    Some(PinentryReply::Cancelled),
                                    &mut backdrop,
                                    &polkit_modal,
                                    &anr_modal,
                                    &luks_modal,
                                    &control_center,
                                    &tray_menu_popup,
                                    &launcher_popup,
                                    &audio_popup,
                                    &mut client,
                                    gpu.as_mut(),
                                    &config,
                                    Instant::now(),
                                )?;
                            }
                            PinentryKeyOutcome::Submit => {
                                handle_pinentry_submit(
                                    &mut pinentry_modal,
                                    &mut backdrop,
                                    &polkit_modal,
                                    &anr_modal,
                                    &luks_modal,
                                    &control_center,
                                    &tray_menu_popup,
                                    &launcher_popup,
                                    &audio_popup,
                                    &mut client,
                                    gpu.as_mut(),
                                    &config,
                                )?;
                            }
                            PinentryKeyOutcome::Redraw => {
                                if let Some(modal) = pinentry_modal.as_mut() {
                                    let new_h =
                                        modal.view.preferred_height(&modal.request, &modal.state);
                                    if new_h != modal.logical_h {
                                        modal.logical_h = new_h;
                                        client.set_layer_size(
                                            modal.ids.layer_surface_id,
                                            PINENTRY_LOGICAL_W,
                                            new_h,
                                        );
                                        modal.configured =
                                            modal.configured.map(|(w, _)| (w, new_h));
                                    }
                                    if let Some((w, h)) = modal.configured {
                                        present_pinentry_modal(
                                            &mut client,
                                            gpu.as_mut(),
                                            modal,
                                            &config,
                                            None,
                                            w,
                                            h,
                                            modal.view.is_animating() || modal.state.is_animating(),
                                        )?;
                                    }
                                }
                            }
                            PinentryKeyOutcome::None => {}
                        }
                        continue;
                    }
                    if let Some(modal) = anr_modal.as_ref() {
                        if !modal.view.is_closing()
                            && pressed
                            && matches!(keysym, 0xff1b | 0xff0d | 0xff8d)
                        {
                            let window_id = modal.window.window_id;
                            dismiss_anr_wait(
                                window_id,
                                &mut anr_modal,
                                &mut dismissed_anr_window_id,
                                &tema_ipc,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                            )?;
                        }
                        continue;
                    }
                    if let Some(modal) = luks_modal.as_mut() {
                        if modal.view.is_closing() {
                            continue;
                        }
                        if pressed && keysym == 0xff1b {
                            request_close_luks_modal(
                                &mut luks_modal,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                Instant::now(),
                            )?;
                            continue;
                        }
                        match modal.password.handle_key(keysym, &utf8, pressed) {
                            PasswordEvent::Changed | PasswordEvent::Cleared => {
                                if let Some((w, h)) = modal.configured {
                                    present_luks_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        modal.view.is_animating() || modal.password.is_animating(),
                                    )?;
                                }
                            }
                            PasswordEvent::Submit => {
                                submit_luks_passphrase(
                                    modal,
                                    &dbus,
                                    &mut client,
                                    gpu.as_mut(),
                                    &config,
                                )?;
                            }
                            PasswordEvent::None => {}
                        }
                        continue;
                    }
                    if !pressed {
                        key_repeat.on_release(keysym);
                        if launcher_popup
                            .as_ref()
                            .is_some_and(|l| !l.view.is_closing())
                        {
                            continue;
                        }
                    } else if launcher_popup
                        .as_ref()
                        .is_some_and(|l| !l.view.is_closing())
                    {
                        let key_now = Instant::now();
                        key_repeat.on_press(keysym, &utf8, modifiers, key_now);
                        handle_launcher_key_dispatch(
                            keysym,
                            &utf8,
                            modifiers,
                            &mut launcher_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &mut polkit_modal,
                            &mut pinentry_modal,
                            &mut anr_modal,
                            &mut luks_modal,
                            &mut control_center,
                            &mut audio_popup,
                            &mut tray_menu_popup,
                            &mut pending_tray_menu_anchor,
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut media_popup,
                            &mut media_hover,
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut notif_surface,
                            &mut notif_hover_pause,
                            &mut pending_screenshot,
                            &mut screenshot_overlay,
                            &mut screenshot_countdown,
                            &mut screenshot_feedback,
                            &config_path,
                            &mut config,
                            &mut client,
                            gpu.as_mut(),
                            &mut bars,
                            &mut wallpapers,
                            &mut collector,
                            &audio,
                            &dbus,
                            &dbus_snap,
                            &tema_ipc,
                            &tray_icon_textures,
                            &media_art_tex,
                            &desktop_entries,
                            &mut frecency,
                            &mut launcher_icons,
                            &mut next_clock_tick,
                            &mut next_sample_at,
                            &mut bars_dirty,
                            &mut device_rule_engine,
                            screenshot_delay_secs,
                            key_now,
                        )?;
                        continue;
                    }
                    log::info!("key: keysym=0x{keysym:04x} utf8={utf8:?} pressed={pressed}");
                    if pressed && keysym == 0xff1b {
                        if window_inspector.is_some() {
                            cleanup_window_inspector(&mut window_inspector, &mut client);
                            continue;
                        }
                        if screenshot_overlay.is_some() {
                            cleanup_screenshot_overlay(&mut screenshot_overlay, &mut client);
                            continue;
                        }
                        let esc_now = Instant::now();
                        let audio_state = audio.state();
                        request_close_backdrop_popups(
                            &mut control_center,
                            &mut tray_menu_popup,
                            &mut launcher_popup,
                            &mut audio_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut client,
                            gpu.as_mut(),
                            &config,
                            &audio_state,
                            &dbus,
                            &dbus_snap,
                            tema_ipc.state(),
                            &mut pending_tray_menu_anchor,
                            &mut launcher_icons,
                            esc_now,
                        )?;
                        if monitor_popup.is_some() {
                            request_close_monitor(
                                &mut monitor_popup,
                                &mut monitor_hover,
                                &mut collector,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                esc_now,
                            )?;
                        }
                        if media_popup.is_some() {
                            request_close_media_popup(
                                &mut media_popup,
                                &mut media_hover,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                &dbus_snap.media,
                                &media_art_tex,
                                esc_now,
                            )?;
                        }
                        if preview_popup.is_some() {
                            request_close_preview(
                                &mut preview_popup,
                                &mut preview_texture_cache,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                esc_now,
                            )?;
                        }
                    }
                }
                ShellEvent::FrameDone { surface_id } => {
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.frame_pending = false;
                        let changed = bar.view.step_animations(Instant::now());
                        let active = bar.view.has_active_animations();
                        if changed || active {
                            if let Some((w, h)) = bar.configured {
                                present_bar(
                                    &mut client,
                                    gpu.as_mut(),
                                    bar,
                                    &config,
                                    tema_ipc.state(),
                                    &tray_icon_textures,
                                    &media_art_tex,
                                    None,
                                    w,
                                    h,
                                    active,
                                )?;
                            }
                        }
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        monitor.frame_pending = false;
                        let frame_now = Instant::now();
                        let changed = monitor.view.step_animations(frame_now);
                        if monitor.view.is_fully_closed() {
                            close_monitor_popup(
                                &mut monitor_popup,
                                &mut monitor_hover,
                                &mut collector,
                                &mut client,
                            );
                        } else {
                            let active = monitor.view.has_active_animations();
                            if changed || active {
                                if let Some((w, h)) = monitor.configured {
                                    present_monitor(
                                        &mut client,
                                        gpu.as_mut(),
                                        monitor,
                                        &config,
                                        &collector,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(media) = media_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        media.frame_pending = false;
                        let frame_now = Instant::now();
                        let changed = media.view.step_animations(frame_now);
                        if media.view.is_fully_closed() {
                            close_media_popup(&mut media_popup, &mut media_hover, &mut client);
                        } else {
                            let active = media.view.has_active_animations();
                            if changed || active {
                                if let Some((w, h)) = media.configured {
                                    present_media_popup(
                                        &mut client,
                                        gpu.as_mut(),
                                        media,
                                        &config,
                                        &dbus_snap.media,
                                        &media_art_tex,
                                        frame_now,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(cc) = control_center
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        cc.frame_pending = false;
                        let frame_now = Instant::now();
                        let changed = cc.view.step_animations(frame_now);
                        if cc.view.is_fully_closed() {
                            close_control_center(
                                &mut control_center,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                                &dbus,
                            );
                        } else {
                            let active = cc.view.has_active_animations();
                            if changed || active || cc.dirty {
                                if let Some((w, h)) = cc.configured {
                                    let audio_state = audio.state();
                                    present_control_center(
                                        &mut client,
                                        gpu.as_mut(),
                                        cc,
                                        &config,
                                        &audio_state,
                                        &dbus_snap,
                                        tema_ipc.state(),
                                        None,
                                        w,
                                        h,
                                        active || cc.view.dragging_slider().is_some(),
                                    )?;
                                }
                            }
                        }
                    } else if let Some(ap) = audio_popup
                        .as_mut()
                        .filter(|a| a.ids.surface_id == surface_id)
                    {
                        ap.frame_pending = false;
                        let frame_now = Instant::now();
                        let changed = ap.view.step_animations(frame_now);
                        if ap.view.is_fully_closed() {
                            close_audio_popup(
                                &mut audio_popup,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &mut client,
                            );
                        } else {
                            let active = ap.view.has_active_animations();
                            if changed || active || ap.dirty {
                                if let Some((w, h)) = ap.configured {
                                    let audio_state = audio.state();
                                    present_audio_popup(
                                        &mut client,
                                        gpu.as_mut(),
                                        ap,
                                        &config,
                                        &audio_state,
                                        None,
                                        w,
                                        h,
                                        active || ap.view.dragging_slider().is_some(),
                                    )?;
                                }
                            }
                        }
                    } else if let Some(menu) = tray_menu_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        menu.frame_pending = false;
                        let frame_now = Instant::now();
                        let changed = menu.view.step_animations(frame_now);
                        if menu.view.is_fully_closed() {
                            close_tray_menu_popup(
                                &mut tray_menu_popup,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                                &dbus,
                                &mut pending_tray_menu_anchor,
                                false,
                            );
                        } else {
                            let active = menu.view.has_active_animations();
                            if changed || active {
                                if let Some((w, h)) = menu.configured {
                                    present_tray_menu(
                                        &mut client,
                                        gpu.as_mut(),
                                        menu,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(preview) = preview_popup
                        .as_mut()
                        .filter(|p| p.ids.surface_id == surface_id)
                    {
                        preview.frame_pending = false;
                        let frame_now = Instant::now();
                        let changed = preview.view.step_animations(frame_now);
                        if preview.view.is_fully_closed() {
                            close_preview_popup(
                                &mut preview_popup,
                                &mut preview_texture_cache,
                                &mut client,
                            );
                        } else {
                            let active = preview.view.has_active_animations();
                            if changed || active {
                                sync_preview_margins(preview, &mut client);
                                if let Some((w, h)) = preview.configured {
                                    present_preview(
                                        &mut client,
                                        gpu.as_mut(),
                                        preview,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(switcher) = switcher_popup
                        .as_mut()
                        .filter(|s| s.ids.surface_id == surface_id)
                    {
                        switcher.frame_pending = false;
                        let frame_now = Instant::now();
                        let changed = switcher.view.step_animations(frame_now);
                        let active = switcher.view.has_active_animations();
                        if changed || active || switcher.dirty {
                            if let Some((w, h)) = switcher.configured {
                                present_window_switcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    switcher,
                                    &config,
                                    &mut launcher_icons,
                                    frame_now,
                                    None,
                                    w,
                                    h,
                                )?;
                            }
                        }
                    } else if let Some(notif) = notif_surface
                        .as_mut()
                        .filter(|n| n.ids.surface_id == surface_id)
                    {
                        notif.frame_pending = false;
                        let frame_now = Instant::now();
                        let anim_changed = notif.view.step_animations(frame_now);
                        if notif.view.is_fully_closed() {
                            close_notification_surface(
                                &mut notif_surface,
                                &mut notif_hover_pause,
                                &mut client,
                            );
                        } else {
                            let anim_active = notif.view.has_active_animations();
                            let closing = dbus_snap.notifications.active.is_empty();
                            let expiring = !closing
                                && has_expiring_visible_toast(
                                    &dbus_snap.notifications,
                                    &config.notifications,
                                    &notif_hover_pause,
                                );
                            if anim_changed || anim_active || expiring {
                                if let Some((w, h)) = notif.configured {
                                    let toasts = if !closing {
                                        dbus_snap.notifications.active.clone()
                                    } else {
                                        notif.last_toasts.clone()
                                    };
                                    present_notifications(
                                        &mut client,
                                        gpu.as_mut(),
                                        notif,
                                        &config,
                                        &toasts,
                                        &notif_hover_pause,
                                        frame_now,
                                        None,
                                        w,
                                        h,
                                        anim_active || expiring,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(modal) = polkit_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.frame_pending = false;
                        let frame_now = Instant::now();
                        let dt = frame_now
                            .saturating_duration_since(modal.last_frame_at)
                            .as_secs_f32()
                            .clamp(0.001, 0.05);
                        modal.last_frame_at = frame_now;
                        let motion_active = modal.view.tick(frame_now);
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        if modal.view.close_complete() {
                            close_polkit_modal(
                                &mut polkit_modal,
                                &mut backdrop,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                        } else {
                            let changed = modal.password.step_animation(dt);
                            let active = motion_active || modal.password.is_animating();
                            if changed || active || modal.view.is_closing() {
                                if let Some((w, h)) = modal.configured {
                                    present_polkit_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            } else if let Some((w, h)) = modal.configured {
                                // Final settled frame (alpha=1.0, scale=1.0, dx=0, dy=0).
                                present_polkit_modal(
                                    &mut client,
                                    gpu.as_mut(),
                                    modal,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    false,
                                )?;
                            }
                        }
                    } else if let Some(modal) = pinentry_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.frame_pending = false;
                        let frame_now = Instant::now();
                        let dt = frame_now
                            .saturating_duration_since(modal.last_frame_at)
                            .as_secs_f32()
                            .clamp(0.001, 0.05);
                        modal.last_frame_at = frame_now;
                        let motion_active = modal.view.tick(frame_now);
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        if modal.view.close_complete() {
                            finish_pinentry_modal(
                                &mut pinentry_modal,
                                None,
                                &mut backdrop,
                                &polkit_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                        } else {
                            let changed = modal.state.step_animations(dt);
                            let active = motion_active || modal.state.is_animating();
                            if changed || active || modal.view.is_closing() {
                                if let Some((w, h)) = modal.configured {
                                    present_pinentry_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            } else if let Some((w, h)) = modal.configured {
                                present_pinentry_modal(
                                    &mut client,
                                    gpu.as_mut(),
                                    modal,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    false,
                                )?;
                            }
                        }
                    } else if let Some(modal) = anr_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.frame_pending = false;
                        let frame_now = Instant::now();
                        let motion_active = modal.view.tick(frame_now);
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        if modal.view.close_complete() {
                            close_anr_modal(
                                &mut anr_modal,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                        } else if let Some((w, h)) = modal.configured {
                            present_anr_modal(
                                &mut client,
                                gpu.as_mut(),
                                modal,
                                &config,
                                None,
                                w,
                                h,
                                motion_active,
                            )?;
                        }
                    } else if let Some(modal) = luks_modal
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        modal.frame_pending = false;
                        let frame_now = Instant::now();
                        let dt = frame_now
                            .saturating_duration_since(modal.last_frame_at)
                            .as_secs_f32()
                            .clamp(0.001, 0.05);
                        modal.last_frame_at = frame_now;
                        let motion_active = modal.view.tick(frame_now);
                        let _ = backdrop.set_opacity(&mut client, modal.view.open_progress());
                        if modal.view.close_complete() {
                            close_luks_modal(
                                &mut luks_modal,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &control_center,
                                &tray_menu_popup,
                                &launcher_popup,
                                &audio_popup,
                                &mut client,
                            );
                        } else {
                            let changed = modal.password.step_animation(dt);
                            let active = motion_active || modal.password.is_animating();
                            if changed || active || modal.view.is_closing() {
                                if let Some((w, h)) = modal.configured {
                                    present_luks_modal(
                                        &mut client,
                                        gpu.as_mut(),
                                        modal,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            } else if let Some((w, h)) = modal.configured {
                                present_luks_modal(
                                    &mut client,
                                    gpu.as_mut(),
                                    modal,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    false,
                                )?;
                            }
                        }
                    } else if let Some(launcher) = launcher_popup
                        .as_mut()
                        .filter(|l| l.ids.surface_id == surface_id)
                    {
                        launcher.frame_pending = false;
                        let frame_now = Instant::now();
                        let active = launcher.view.tick(frame_now);
                        if launcher.view.close_complete() {
                            close_launcher(
                                &mut launcher_popup,
                                &mut key_repeat,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &audio_popup,
                                &mut client,
                            );
                        } else if active {
                            if let Some((w, h)) = launcher.configured {
                                present_launcher(
                                    &mut client,
                                    gpu.as_mut(),
                                    launcher,
                                    &config,
                                    &mut launcher_icons,
                                    None,
                                    w,
                                    h,
                                    true,
                                )?;
                            }
                        }
                    } else if let Some(ov) = screenshot_overlay
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.frame_pending = false;
                        if ov.dirty {
                            if let Some((w, h)) = ov.configured {
                                present_screenshot_overlay(
                                    &mut client,
                                    gpu.as_mut(),
                                    ov,
                                    &config,
                                    None,
                                    w,
                                    h,
                                )?;
                            }
                        }
                    } else if let Some(ov) = window_inspector
                        .as_mut()
                        .filter(|o| o.ids.surface_id == surface_id)
                    {
                        ov.frame_pending = false;
                        if ov.dirty {
                            if let Some((w, h)) = ov.configured {
                                present_window_inspector(
                                    &mut client,
                                    gpu.as_mut(),
                                    ov,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    Instant::now(),
                                )?;
                            }
                        }
                    } else if let Some(cd) = screenshot_countdown
                        .as_mut()
                        .filter(|c| c.ids.surface_id == surface_id)
                    {
                        cd.frame_pending = false;
                        if cd.dirty {
                            if let Some((w, h)) = cd.configured {
                                let frame_now = Instant::now();
                                if cd.view.should_hide(frame_now) {
                                    cleanup_screenshot_countdown(
                                        &mut screenshot_countdown,
                                        &mut client,
                                    );
                                    let _ = client.flush();
                                } else {
                                    present_screenshot_countdown(
                                        &mut client,
                                        gpu.as_mut(),
                                        cd,
                                        &config,
                                        None,
                                        w,
                                        h,
                                        frame_now,
                                    )?;
                                }
                            }
                        }
                    } else if let Some(badge) = anr_badge
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        badge.frame_pending = false;
                        if let Some((w, h)) = badge.configured {
                            present_anr_badge(
                                &mut client,
                                gpu.as_mut(),
                                badge,
                                &config,
                                None,
                                w,
                                h,
                                Instant::now(),
                            )?;
                        }
                    } else if let Some(fb) = screenshot_feedback
                        .as_mut()
                        .filter(|f| f.ids.surface_id == surface_id)
                    {
                        fb.frame_pending = false;
                        let frame_now = Instant::now();
                        if fb.view.is_finished(frame_now) {
                            cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                        } else if fb.dirty
                            || fb.view.needs_animation_frame(frame_now)
                            || desired_feedback_input_rect(fb, frame_now) != fb.applied_input_rect
                        {
                            if let Some((w, h)) = fb.configured {
                                present_screenshot_feedback(
                                    &mut client,
                                    gpu.as_mut(),
                                    fb,
                                    &config,
                                    None,
                                    w,
                                    h,
                                    frame_now,
                                )?;
                            }
                        }
                    } else if let Some(banner) = config_error_banner
                        .as_mut()
                        .filter(|b| b.ids.surface_id == surface_id)
                    {
                        banner.frame_pending = false;
                        if banner.dirty {
                            if let Some((w, h)) = banner.configured {
                                present_config_error_banner(
                                    &mut client,
                                    gpu.as_mut(),
                                    banner,
                                    &config,
                                    &tema_ipc.state().config_errors,
                                    None,
                                    w,
                                    h,
                                )?;
                            }
                        }
                    }
                }
                ShellEvent::ToplevelClosed { identifier, .. } => {
                    if !identifier.is_empty() {
                        preview_texture_cache.remove(&identifier);
                        if let Some(preview) = preview_popup.as_mut() {
                            preview.textures.remove(&identifier);
                            preview.refreshed_toplevels.remove(&identifier);
                            while let Some(pos) = preview
                                .capture_jobs
                                .iter()
                                .position(|job| job.toplevel_id == identifier)
                            {
                                let job = preview.capture_jobs.remove(pos);
                                cleanup_capture_job(job, &mut client);
                            }
                        }
                        if let Some(switcher) = switcher_popup.as_mut() {
                            if switcher.textures.remove(&identifier).is_some() {
                                switcher.dirty = true;
                            }
                            while let Some(pos) = switcher
                                .capture_jobs
                                .iter()
                                .position(|job| job.toplevel_id == identifier)
                            {
                                let job = switcher.capture_jobs.remove(pos);
                                cleanup_capture_job(job, &mut client);
                            }
                        }
                    }
                }
                ShellEvent::CaptureConstraints { session_id, constraints } => {
                    if let Some(pos) = preview_popup.as_ref().and_then(|p| {
                        p.capture_jobs
                            .iter()
                            .position(|job| job.session_id == session_id)
                    }) {
                        let preview = preview_popup.as_mut().expect("checked");
                        if preview.capture_jobs[pos].frame_id.is_some() {
                            preview.capture_jobs[pos].pending_constraints = Some(constraints);
                            continue;
                        }
                        if !apply_preview_capture_constraints(
                            &mut preview.capture_jobs[pos],
                            &constraints,
                            gpu.as_ref(),
                            &mut client,
                        ) {
                            let job = preview.capture_jobs.remove(pos);
                            cleanup_capture_job(job, &mut client);
                        }
                    } else if let Some(pos) = switcher_popup.as_ref().and_then(|s| {
                        s.capture_jobs
                            .iter()
                            .position(|job| job.session_id == session_id)
                    }) {
                        let switcher = switcher_popup.as_mut().expect("checked");
                        if switcher.capture_jobs[pos].frame_id.is_some() {
                            switcher.capture_jobs[pos].pending_constraints = Some(constraints);
                            continue;
                        }
                        if !apply_preview_capture_constraints(
                            &mut switcher.capture_jobs[pos],
                            &constraints,
                            gpu.as_ref(),
                            &mut client,
                        ) {
                            let job = switcher.capture_jobs.remove(pos);
                            cleanup_capture_job(job, &mut client);
                        }
                    } else if active_screenshot_capture
                        .as_ref()
                        .is_some_and(|cap| cap.session_id == session_id)
                    {
                        if active_screenshot_capture
                            .as_ref()
                            .is_some_and(|cap| cap.frame_id.is_some())
                        {
                            continue;
                        }
                        let format = if constraints.width == 0 || constraints.height == 0 {
                            None
                        } else if constraints.shm_formats.contains(&wl_shm::FORMAT_XRGB8888) {
                            Some(wl_shm::FORMAT_XRGB8888)
                        } else if constraints.shm_formats.contains(&wl_shm::FORMAT_ARGB8888) {
                            Some(wl_shm::FORMAT_ARGB8888)
                        } else {
                            None
                        };
                        let Some(fmt) = format else {
                            log::warn!(
                                "unsupported or empty screenshot capture constraints for session={session_id}: {:?}",
                                constraints
                            );
                            cleanup_active_screenshot_capture(
                                &mut active_screenshot_capture,
                                &mut client,
                            );
                            continue;
                        };
                        match client.create_capture_shm_buffer(
                            constraints.width,
                            constraints.height,
                            fmt,
                        ) {
                            Ok(buf) => {
                                let frame_id = client.start_capture_frame(
                                    session_id,
                                    buf.buffer_id,
                                    constraints.width,
                                    constraints.height,
                                    true,
                                );
                                if let Some(cap) = active_screenshot_capture.as_mut() {
                                    cap.frame_id = Some(frame_id);
                                    cap.shm_buf = Some(buf);
                                }
                            }
                            Err(err) => {
                                log::warn!(
                                    "screenshot create_capture_shm_buffer({}x{}, fmt={fmt}) failed: {err}",
                                    constraints.width,
                                    constraints.height
                                );
                                cleanup_active_screenshot_capture(
                                    &mut active_screenshot_capture,
                                    &mut client,
                                );
                            }
                        }
                    }
                }
                ShellEvent::CaptureFrameReady { frame_id } => {
                    if let Some(pos) = preview_popup.as_ref().and_then(|p| {
                        p.capture_jobs
                            .iter()
                            .position(|job| job.frame_id == Some(frame_id))
                    }) {
                        let preview = preview_popup.as_mut().expect("checked");
                        let toplevel_id = preview.capture_jobs[pos].toplevel_id.clone();
                        preview.refreshed_toplevels.insert(toplevel_id.clone());
                        let active_slot = preview.capture_jobs[pos].active_slot;
                        let is_dmabuf =
                            preview.capture_jobs[pos].dmabuf_slots[active_slot].is_some();
                        let captured_dims = if is_dmabuf {
                            client.destroy_capture_frame(frame_id);
                            let job = &mut preview.capture_jobs[pos];
                            job.frame_id = None;
                            let buf = job.dmabuf_slots[active_slot].as_mut().expect("checked");
                            if let Some(gpu_state) = gpu.as_ref() {
                                match cached_dmabuf_texture(buf, &gpu_state.renderer) {
                                    Ok(tex) => {
                                        preview.textures.insert(toplevel_id.clone(), tex);
                                    }
                                    Err(err) => {
                                        log::debug!(
                                            "import_dmabuf_texture({toplevel_id}) failed: {err}"
                                        );
                                    }
                                }
                            }
                            let dims = (buf.width, buf.height);
                            if job.dmabuf_slots[job.active_slot ^ 1].is_some() {
                                job.active_slot ^= 1;
                            }
                            job.next_capture_at =
                                Some(Instant::now() + LIVE_PREVIEW_REFRESH_INTERVAL);
                            Some(dims)
                        } else {
                            let job = preview.capture_jobs.remove(pos);
                            let dims = if let Some(buf) = job.shm_buf.as_ref() {
                                if let Some(gpu_state) = gpu.as_mut() {
                                    let (tw, th, rgba) = buf.read_rgba_downsampled(680, 400);
                                    match gpu_state.renderer.upload_rgba_texture(tw, th, &rgba) {
                                        Ok(tex) => {
                                            preview
                                                .textures
                                                .insert(toplevel_id.clone(), Rc::new(tex));
                                        }
                                        Err(err) => {
                                            log::debug!(
                                                "upload_rgba_texture({toplevel_id}) failed: {err}"
                                            );
                                        }
                                    }
                                }
                                Some((buf.width, buf.height))
                            } else {
                                None
                            };
                            cleanup_capture_job(job, &mut client);
                            dims
                        };
                        if let Some((buf_w, buf_h)) = captured_dims {
                            let aspect = buf_w as f32 / buf_h.max(1) as f32;
                            preview_aspect_ratios.insert(toplevel_id.clone(), aspect);
                            for card in &mut preview.cards {
                                if card.foreign_toplevel_id.as_deref() == Some(toplevel_id.as_str())
                                {
                                    card.aspect_ratio = Some(aspect);
                                }
                            }
                            let (new_w, new_h) = WorkspacePreviewView::preferred_size_for_cards(
                                &preview.cards,
                                preview.card_width,
                            );
                            if (new_w, new_h) != preview.logical_size {
                                preview.logical_size = (new_w, new_h);
                                client.set_layer_size(preview.ids.layer_surface_id, new_w, new_h);
                                if preview.configured.is_some() {
                                    preview.configured = Some((new_w, new_h));
                                }
                            }
                        }
                        if let Some((w, h)) = preview.configured {
                            sync_preview_margins(preview, &mut client);
                            present_preview(
                                &mut client,
                                gpu.as_mut(),
                                preview,
                                &config,
                                None,
                                w,
                                h,
                                preview.view.has_active_animations(),
                            )?;
                        }
                    } else if let Some(pos) = switcher_popup.as_ref().and_then(|s| {
                        s.capture_jobs
                            .iter()
                            .position(|job| job.frame_id == Some(frame_id))
                    }) {
                        let switcher = switcher_popup.as_mut().expect("checked");
                        let toplevel_id = switcher.capture_jobs[pos].toplevel_id.clone();
                        let active_slot = switcher.capture_jobs[pos].active_slot;
                        let is_dmabuf =
                            switcher.capture_jobs[pos].dmabuf_slots[active_slot].is_some();
                        let captured_dims = if is_dmabuf {
                            client.destroy_capture_frame(frame_id);
                            let job = &mut switcher.capture_jobs[pos];
                            job.frame_id = None;
                            let buf = job.dmabuf_slots[active_slot].as_mut().expect("checked");
                            if let Some(gpu_state) = gpu.as_ref() {
                                match cached_dmabuf_texture(buf, &gpu_state.renderer) {
                                    Ok(tex) => {
                                        switcher.textures.insert(toplevel_id.clone(), tex);
                                        switcher.dirty = true;
                                    }
                                    Err(err) => {
                                        log::debug!(
                                            "switcher import_dmabuf_texture({toplevel_id}) failed: {err}"
                                        );
                                    }
                                }
                            }
                            let dims = (buf.width, buf.height);
                            if job.dmabuf_slots[job.active_slot ^ 1].is_some() {
                                job.active_slot ^= 1;
                            }
                            job.next_capture_at =
                                Some(Instant::now() + LIVE_PREVIEW_REFRESH_INTERVAL);
                            Some(dims)
                        } else {
                            let job = switcher.capture_jobs.remove(pos);
                            let dims = if let Some(buf) = job.shm_buf.as_ref() {
                                if let Some(gpu_state) = gpu.as_mut() {
                                    let (tw, th, rgba) = buf.read_rgba_downsampled(680, 400);
                                    match gpu_state.renderer.upload_rgba_texture(tw, th, &rgba) {
                                        Ok(tex) => {
                                            switcher
                                                .textures
                                                .insert(toplevel_id.clone(), Rc::new(tex));
                                            switcher.dirty = true;
                                        }
                                        Err(err) => {
                                            log::debug!(
                                                "switcher upload_rgba_texture({toplevel_id}) failed: {err}"
                                            );
                                        }
                                    }
                                }
                                Some((buf.width, buf.height))
                            } else {
                                None
                            };
                            cleanup_capture_job(job, &mut client);
                            dims
                        };
                        if let Some((bw, bh)) = captured_dims.filter(|&(bw, bh)| bw > 0 && bh > 0) {
                            let ar = bw as f32 / bh as f32;
                            preview_aspect_ratios.insert(toplevel_id.clone(), ar);
                            for card in &mut switcher.cards {
                                if card.foreign_toplevel_id.as_deref() == Some(toplevel_id.as_str())
                                    && card.aspect_ratio != Some(ar)
                                {
                                    card.aspect_ratio = Some(ar);
                                    switcher.dirty = true;
                                }
                            }
                        }
                    } else if active_screenshot_capture
                        .as_ref()
                        .is_some_and(|cap| cap.frame_id == Some(frame_id))
                    {
                        let cap = active_screenshot_capture.take().expect("checked");
                        let captured = cap
                            .shm_buf
                            .as_ref()
                            .map(|buf| (buf.read_rgba(), buf.width, buf.height));
                        client.destroy_capture_frame(frame_id);
                        client.destroy_capture_session(cap.source_id, cap.session_id);
                        if let Some(buf) = cap.shm_buf {
                            client.destroy_buffer(buf.buffer_id);
                            drop(buf);
                        }
                        if let Some((rgba, w, h)) = captured {
                            let final_image = match cap.mode {
                                ScreenshotMode::Full | ScreenshotMode::Window => Ok((rgba, w, h)),
                                ScreenshotMode::Zone => {
                                    let crop = cap.crop.map(|pending_crop| {
                                        scale_crop_rect(
                                            pending_crop.rect,
                                            pending_crop.surf_phys_w,
                                            pending_crop.surf_phys_h,
                                            w,
                                            h,
                                        )
                                    });
                                    match crop {
                                        Some(crop_rect) => {
                                            screenshot::crop_rgba(&rgba, w, h, crop_rect)
                                        }
                                        None => Ok((rgba, w, h)),
                                    }
                                }
                            };
                            match final_image {
                                Ok((final_rgba, final_w, final_h)) => {
                                    match screenshot::save_and_copy_screenshot(
                                        &final_rgba,
                                        final_w,
                                        final_h,
                                        None,
                                    ) {
                                        Ok(saved_path) => {
                                            if cap.mode == ScreenshotMode::Zone {
                                                log::info!(
                                                    "saved zone screenshot to {}",
                                                    saved_path.display()
                                                );
                                            } else {
                                                log::info!(
                                                    "saved screenshot to {}",
                                                    saved_path.display()
                                                );
                                            }
                                            if let Some(gpu_state) = gpu.as_mut() {
                                                let thumbnail_texture =
                                                    match screenshot::resize_rgba_thumbnail(
                                                        &final_rgba,
                                                        final_w,
                                                        final_h,
                                                        480,
                                                        300,
                                                    ) {
                                                        Ok((thumb_rgba, tw, th)) => match gpu_state
                                                            .renderer
                                                            .upload_rgba_texture(
                                                                tw,
                                                                th,
                                                                &thumb_rgba,
                                                            ) {
                                                            Ok(tex) => Some(tex),
                                                            Err(err) => {
                                                                log::warn!(
                                                                        "failed to upload screenshot thumbnail texture: {err}"
                                                                    );
                                                                None
                                                            }
                                                        },
                                                        Err(err) => {
                                                            log::warn!(
                                                                "failed to resize screenshot thumbnail: {err}"
                                                            );
                                                            None
                                                        }
                                                    };
                                                if let Err(err) = open_screenshot_feedback(
                                                    &mut screenshot_feedback,
                                                    &mut client,
                                                    &config,
                                                    &bars,
                                                    tema_ipc.state(),
                                                    cap.output_id,
                                                    saved_path,
                                                    thumbnail_texture,
                                                    cap.feedback_source_rect,
                                                    Instant::now(),
                                                ) {
                                                    log::warn!(
                                                        "failed to open screenshot feedback surface: {err}"
                                                    );
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            if cap.mode == ScreenshotMode::Zone {
                                                log::error!(
                                                    "failed to save zone screenshot: {err}"
                                                );
                                            } else {
                                                log::error!("failed to save screenshot: {err}");
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    log::error!("failed to save zone screenshot: {err}");
                                }
                            }
                        }
                    }
                }
                ShellEvent::CaptureFrameFailed { frame_id, reason } => {
                    if let Some(preview) = preview_popup.as_mut() {
                        if let Some(pos) = preview
                            .capture_jobs
                            .iter()
                            .position(|job| job.frame_id == Some(frame_id))
                        {
                            log::debug!("capture frame failed: frame={frame_id} reason={reason}");
                            if reason == ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS
                                && preview.capture_jobs[pos]
                                    .dmabuf_slots
                                    .iter()
                                    .any(Option::is_some)
                            {
                                client.destroy_capture_frame(frame_id);
                                let job = &mut preview.capture_jobs[pos];
                                job.frame_id = None;
                                cleanup_dmabuf_slots(&mut job.dmabuf_slots, &mut client);
                                job.next_capture_at = None;
                                if let Some(constraints) = job.pending_constraints.take() {
                                    if !apply_preview_capture_constraints(
                                        job,
                                        &constraints,
                                        gpu.as_ref(),
                                        &mut client,
                                    ) {
                                        let job = preview.capture_jobs.remove(pos);
                                        cleanup_capture_job(job, &mut client);
                                    }
                                }
                            } else {
                                let job = preview.capture_jobs.remove(pos);
                                cleanup_capture_job(job, &mut client);
                            }
                            continue;
                        }
                    }
                    if let Some(switcher) = switcher_popup.as_mut() {
                        if let Some(pos) = switcher
                            .capture_jobs
                            .iter()
                            .position(|job| job.frame_id == Some(frame_id))
                        {
                            log::debug!(
                                "switcher capture frame failed: frame={frame_id} reason={reason}"
                            );
                            if reason == ext_image_copy_capture_frame_v1::FAILURE_BUFFER_CONSTRAINTS
                                && switcher.capture_jobs[pos]
                                    .dmabuf_slots
                                    .iter()
                                    .any(Option::is_some)
                            {
                                client.destroy_capture_frame(frame_id);
                                let job = &mut switcher.capture_jobs[pos];
                                job.frame_id = None;
                                cleanup_dmabuf_slots(&mut job.dmabuf_slots, &mut client);
                                job.next_capture_at = None;
                                if let Some(constraints) = job.pending_constraints.take() {
                                    if !apply_preview_capture_constraints(
                                        job,
                                        &constraints,
                                        gpu.as_ref(),
                                        &mut client,
                                    ) {
                                        let job = switcher.capture_jobs.remove(pos);
                                        cleanup_capture_job(job, &mut client);
                                    }
                                }
                            } else {
                                let job = switcher.capture_jobs.remove(pos);
                                cleanup_capture_job(job, &mut client);
                            }
                            continue;
                        }
                    }
                    if active_screenshot_capture
                        .as_ref()
                        .is_some_and(|cap| cap.frame_id == Some(frame_id))
                    {
                        log::warn!(
                            "screenshot capture frame failed: frame={frame_id} reason={reason}"
                        );
                        cleanup_active_screenshot_capture(
                            &mut active_screenshot_capture,
                            &mut client,
                        );
                    }
                }
                ShellEvent::CaptureSessionStopped { session_id } => {
                    if let Some(preview) = preview_popup.as_mut() {
                        if let Some(pos) = preview
                            .capture_jobs
                            .iter()
                            .position(|job| job.session_id == session_id)
                        {
                            log::debug!("capture session stopped: session={session_id}");
                            let job = preview.capture_jobs.remove(pos);
                            cleanup_capture_job(job, &mut client);
                            continue;
                        }
                    }
                    if let Some(switcher) = switcher_popup.as_mut() {
                        if let Some(pos) = switcher
                            .capture_jobs
                            .iter()
                            .position(|job| job.session_id == session_id)
                        {
                            log::debug!("switcher capture session stopped: session={session_id}");
                            let job = switcher.capture_jobs.remove(pos);
                            cleanup_capture_job(job, &mut client);
                            continue;
                        }
                    }
                    if active_screenshot_capture
                        .as_ref()
                        .is_some_and(|cap| cap.session_id == session_id)
                    {
                        log::warn!("screenshot capture session stopped: session={session_id}");
                        cleanup_active_screenshot_capture(
                            &mut active_screenshot_capture,
                            &mut client,
                        );
                    }
                }
                ShellEvent::KeyboardLeave => {
                    key_repeat.clear();
                }
                ShellEvent::KeyboardRepeatInfo { rate, delay } => {
                    key_repeat.update_info(rate, delay);
                }
                ShellEvent::SessionLocked
                | ShellEvent::SessionFinished
                | ShellEvent::LockSurfaceConfigured { .. }
                | ShellEvent::ToplevelUpdated(_)
                | ShellEvent::XdgToplevelConfigured { .. }
                | ShellEvent::XdgToplevelClosed { .. } => {}
            }
        }

        let grace_now = Instant::now();
        if pending_screenshot
            .as_ref()
            .is_some_and(|p| grace_now >= p.run_at)
        {
            if let Some(pending) = pending_screenshot.take() {
                pending_screenshot = start_screenshot_capture(
                    pending,
                    &mut active_screenshot_capture,
                    &mut screenshot_overlay,
                    &mut screenshot_countdown,
                    &mut screenshot_feedback,
                    &mut window_inspector,
                    &mut client,
                    &bars,
                    &tema_ipc,
                );
            }
        }
        sync_screenshot_countdown(
            &mut screenshot_countdown,
            pending_screenshot.as_ref(),
            &mut client,
            gpu.as_mut(),
            &config,
            &bars,
            tema_ipc.state(),
            Instant::now(),
        )?;
        if screenshot_feedback.is_some() {
            let fb_now = Instant::now();
            let finished = screenshot_feedback
                .as_ref()
                .is_some_and(|fb| fb.view.is_finished(fb_now));
            if finished {
                cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
            } else if let Some(fb) = screenshot_feedback.as_mut() {
                if !fb.frame_pending
                    && (fb.dirty
                        || fb.view.needs_animation_frame(fb_now)
                        || desired_feedback_input_rect(fb, fb_now) != fb.applied_input_rect)
                {
                    if let Some((w, h)) = fb.configured {
                        present_screenshot_feedback(
                            &mut client,
                            gpu.as_mut(),
                            fb,
                            &config,
                            None,
                            w,
                            h,
                            fb_now,
                        )?;
                    }
                }
            }
        }
        if let Some(ov) = window_inspector.as_mut() {
            let tick_now = Instant::now();
            if ov.view.tick(tick_now) {
                ov.dirty = true;
                if !ov.frame_pending {
                    if let Some((w, h)) = ov.configured {
                        present_window_inspector(
                            &mut client,
                            gpu.as_mut(),
                            ov,
                            &config,
                            None,
                            w,
                            h,
                            tick_now,
                        )?;
                    }
                }
            }
        }
        if preview_popup
            .as_ref()
            .and_then(|p| p.close_at)
            .is_some_and(|deadline| grace_now >= deadline)
        {
            request_close_preview(
                &mut preview_popup,
                &mut preview_texture_cache,
                &mut client,
                gpu.as_mut(),
                &config,
                grace_now,
            )?;
        }
        if let Some(preview) = preview_popup.as_mut().filter(|p| !p.closing) {
            pump_due_capture_jobs(&mut preview.capture_jobs, grace_now, gpu.as_ref(), &mut client);
        }
        if let Some(switcher) = switcher_popup.as_mut() {
            pump_due_capture_jobs(&mut switcher.capture_jobs, grace_now, gpu.as_ref(), &mut client);
        }
        if monitor_hover
            .grace
            .is_some_and(|deadline| grace_now >= deadline)
        {
            monitor_hover.grace = None;
            if !monitor_hover.pinned && !monitor_hover.hovered_pill && !monitor_hover.hovered_popup
            {
                request_close_monitor(
                    &mut monitor_popup,
                    &mut monitor_hover,
                    &mut collector,
                    &mut client,
                    gpu.as_mut(),
                    &config,
                    grace_now,
                )?;
            }
        }
        if media_hover
            .grace
            .is_some_and(|deadline| grace_now >= deadline)
        {
            media_hover.grace = None;
            if !media_hover.pinned && !media_hover.hovered_pill && !media_hover.hovered_popup {
                request_close_media_popup(
                    &mut media_popup,
                    &mut media_hover,
                    &mut client,
                    gpu.as_mut(),
                    &config,
                    &dbus_snap.media,
                    &media_art_tex,
                    grace_now,
                )?;
            }
        }
        if let Some(cc) = control_center.as_mut() {
            if cc.brightness_pending_pct.is_some()
                && should_send_throttled_brightness(cc.brightness_last_sent, grace_now)
            {
                if let Some(pct) = cc.brightness_pending_pct.take() {
                    dbus.send_system(SystemCommand::SetBrightnessPct(pct));
                    cc.brightness_last_sent = Some(grace_now);
                }
            }
            let actual_vol = audio
                .state()
                .default_sink()
                .map(|d| d.volume_pct)
                .unwrap_or(0);
            if cc
                .view
                .expire_slider_override(grace_now, actual_vol, dbus_snap.brightness.percent())
            {
                cc.dirty = true;
                if !cc.frame_pending {
                    if let Some((w, h)) = cc.configured {
                        let audio_state = audio.state();
                        present_control_center(
                            &mut client,
                            gpu.as_mut(),
                            cc,
                            &config,
                            &audio_state,
                            &dbus_snap,
                            tema_ipc.state(),
                            None,
                            w,
                            h,
                            cc.view.has_active_animations(),
                        )?;
                    }
                }
            }
        }

        if let Some(ap) = audio_popup.as_mut() {
            let audio_state = audio.state();
            if ap.view.reconcile_slider_overrides(&audio_state, grace_now) {
                ap.dirty = true;
                if !ap.frame_pending {
                    if let Some((w, h)) = ap.configured {
                        present_audio_popup(
                            &mut client,
                            gpu.as_mut(),
                            ap,
                            &config,
                            &audio_state,
                            None,
                            w,
                            h,
                            ap.view.has_active_animations(),
                        )?;
                    }
                }
            }
        }

        if audio.drain_wakeup() {
            let state = audio.state();
            for bar in &mut bars {
                bar.view.set_audio_state(state.clone());
                if let Some((w, h)) = bar.configured {
                    present_bar(
                        &mut client,
                        gpu.as_mut(),
                        bar,
                        &config,
                        tema_ipc.state(),
                        &tray_icon_textures,
                        &media_art_tex,
                        None,
                        w,
                        h,
                        bar.view.has_active_animations(),
                    )?;
                }
            }
            if let Some(cc) = control_center.as_mut() {
                sync_control_center_height(cc, &state, &dbus_snap, &mut client);
                if let Some((w, h)) = cc.configured {
                    present_control_center(
                        &mut client,
                        gpu.as_mut(),
                        cc,
                        &config,
                        &state,
                        &dbus_snap,
                        tema_ipc.state(),
                        None,
                        w,
                        h,
                        cc.view.has_active_animations(),
                    )?;
                }
            }
            if let Some(ap) = audio_popup.as_mut() {
                ap.view.reconcile_slider_overrides(&state, Instant::now());
                if !ap.closing {
                    resize_audio_popup(ap, &state, &mut client);
                }
                ap.dirty = true;
                if !ap.frame_pending {
                    if let Some((w, h)) = ap.configured {
                        present_audio_popup(
                            &mut client,
                            gpu.as_mut(),
                            ap,
                            &config,
                            &state,
                            None,
                            w,
                            h,
                            ap.view.has_active_animations(),
                        )?;
                    }
                }
            }
            sync_usb_audio_hotplug_toasts(
                &audio,
                &state,
                &config,
                tema_ipc.state(),
                &mut audio_baseline_initialized,
                &mut known_usb_audio_sinks,
                &dbus,
                &mut dbus_snap,
                &mut internal_toast_actions,
                &mut notif_surface,
                &mut notif_hover_pause,
                &bars,
                &mut client,
                gpu.as_mut(),
                &mut device_rule_engine,
                Instant::now(),
            )?;
        }

        if dbus.drain_wakeup() {
            dbus_snap = dbus.snapshot();
            let wakeup_now = Instant::now();
            if dbus_snap.notifications.sound_seq != last_sound_seq {
                last_sound_seq = dbus_snap.notifications.sound_seq;
                if config.notifications.sound_enabled
                    && last_sound_played_at
                        .is_none_or(|t| wakeup_now.saturating_duration_since(t) >= SOUND_DEBOUNCE)
                {
                    last_sound_played_at = Some(wakeup_now);
                    play_notification_sound(&audio, &config.notifications);
                }
            }
            notif_hover_pause.retain_active(&dbus_snap.notifications.active);
            pending_expired.retain(|id| {
                dbus_snap.notifications.active.iter().any(|n| {
                    n.id == *id
                        && notif_hover_pause
                            .effective_expiry(n)
                            .is_some_and(|exp| exp <= wakeup_now)
                })
            });
            let active_ids: Vec<u32> = dbus_snap
                .notifications
                .active
                .iter()
                .map(|n| n.id)
                .collect();
            internal_toast_actions.retain_active(&active_ids);
            let luks_feedback = {
                let luks_modal_target =
                    luks_modal
                        .as_ref()
                        .filter(|m| !m.view.is_closing())
                        .map(|m| {
                            (
                                m.request.object_path.as_str(),
                                m.request.drive_path.as_str(),
                                m.password.is_submitting(),
                            )
                        });
                sync_storage_events(
                    &dbus,
                    &mut dbus_snap,
                    &config,
                    tema_ipc.state().session_locked,
                    &mut storage_baseline_initialized,
                    &mut known_storage_volumes,
                    &mut last_storage_feedback_seq,
                    &mut internal_toast_actions,
                    luks_modal_target,
                    &mut device_rule_engine,
                    wakeup_now,
                )
            };
            match luks_feedback {
                LuksFeedbackOutcome::None => {}
                LuksFeedbackOutcome::Close => {
                    request_close_luks_modal(
                        &mut luks_modal,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &control_center,
                        &tray_menu_popup,
                        &launcher_popup,
                        &audio_popup,
                        &mut client,
                        gpu.as_mut(),
                        &config,
                        wakeup_now,
                    )?;
                }
                LuksFeedbackOutcome::Error(msg) => {
                    if let Some(modal) = luks_modal.as_mut() {
                        modal.last_frame_at = wakeup_now;
                        modal.password.trigger_error(msg);
                        modal.view.trigger_shake(wakeup_now);
                        if let Some((w, h)) = modal.configured {
                            present_luks_modal(
                                &mut client,
                                gpu.as_mut(),
                                modal,
                                &config,
                                None,
                                w,
                                h,
                                true,
                            )?;
                        }
                    }
                }
            }
            sync_bluetooth_gamepad_toasts(
                &dbus,
                &mut dbus_snap,
                &config,
                tema_ipc.state().session_locked,
                &mut bt_gamepad_baseline_initialized,
                &mut known_bt_connected_gamepads,
                &mut internal_toast_actions,
                &mut device_rule_engine,
                wakeup_now,
            );
            sync_tray_icon_textures(
                gpu.as_mut(),
                &dbus_snap.tray.items,
                &mut tray_icon_textures,
                &mut tray_icon_hashes,
            );
            sync_media_art_texture(
                dbus_snap.media.art_url.as_deref(),
                &media_art,
                &mut media_art_tex,
                gpu.as_mut(),
            );
            let open_menu = dbus_snap.tray.open_menu.clone();
            for bar in &mut bars {
                bar.view.set_has_media_art(media_art_tex.texture.is_some());
                bar.view.set_dbus_snapshot(dbus_snap.clone());
                if let Some((w, h)) = bar.configured {
                    present_bar(
                        &mut client,
                        gpu.as_mut(),
                        bar,
                        &config,
                        tema_ipc.state(),
                        &tray_icon_textures,
                        &media_art_tex,
                        None,
                        w,
                        h,
                        bar.view.has_active_animations(),
                    )?;
                }
            }
            sync_notification_surface(
                &mut notif_surface,
                &dbus_snap.notifications,
                &config,
                &bars,
                tema_ipc.state(),
                &mut notif_hover_pause,
                &mut client,
                gpu.as_mut(),
                wakeup_now,
            )?;
            sync_polkit_modal(
                &mut polkit_modal,
                &mut pinentry_modal,
                &mut anr_modal,
                &mut luks_modal,
                &mut cancelled_polkit_cookie,
                &dbus_snap.polkit,
                &mut monitor_popup,
                &mut monitor_hover,
                &mut media_popup,
                &mut media_hover,
                &mut control_center,
                &mut audio_popup,
                &mut preview_popup,
                &mut preview_texture_cache,
                &mut switcher_popup,
                &mut tray_menu_popup,
                &mut pending_tray_menu_anchor,
                &mut launcher_popup,
                &mut key_repeat,
                &mut backdrop,
                &mut collector,
                &mut client,
                gpu.as_mut(),
                &config,
                &dbus,
            )?;
            sync_anr_badge(
                &mut anr_badge,
                &mut client,
                gpu.as_mut(),
                &config,
                &bars,
                tema_ipc.state(),
                backdrop.surface_id(),
                now,
            )?;
            sync_open_tray_menu(
                open_menu,
                &polkit_modal,
                &pinentry_modal,
                &anr_modal,
                &luks_modal,
                &mut tray_menu_popup,
                &mut pending_tray_menu_anchor,
                &mut monitor_popup,
                &mut monitor_hover,
                &mut media_popup,
                &mut media_hover,
                &mut control_center,
                &mut audio_popup,
                &mut preview_popup,
                &mut preview_texture_cache,
                &launcher_popup,
                &mut backdrop,
                &mut collector,
                &mut client,
                gpu.as_mut(),
                &config,
                &bars,
                &dbus,
                wakeup_now,
            )?;
            let media_unavailable = dbus_snap.media.player_name.is_none()
                || dbus_snap.media.status == PlaybackStatus::Stopped;
            if media_unavailable {
                if media_popup.is_some() {
                    request_close_media_popup(
                        &mut media_popup,
                        &mut media_hover,
                        &mut client,
                        gpu.as_mut(),
                        &config,
                        &dbus_snap.media,
                        &media_art_tex,
                        wakeup_now,
                    )?;
                }
            } else if let Some(media) = media_popup.as_mut() {
                if !media.closing {
                    let new_h = MediaPopupView::preferred_logical_height(&dbus_snap.media);
                    if media.logical_size != (MEDIA_LOGICAL_W, new_h) {
                        media.logical_size = (MEDIA_LOGICAL_W, new_h);
                        client.set_layer_size(media.ids.layer_surface_id, MEDIA_LOGICAL_W, new_h);
                        if let Some((w, _)) = media.configured {
                            media.configured = Some((w, new_h));
                        }
                    }
                    if let Some((w, h)) = media.configured {
                        present_media_popup(
                            &mut client,
                            gpu.as_mut(),
                            media,
                            &config,
                            &dbus_snap.media,
                            &media_art_tex,
                            wakeup_now,
                            None,
                            w,
                            h,
                            media.view.has_active_animations(),
                        )?;
                    }
                }
            }
            if let Some(cc) = control_center.as_mut() {
                let audio_state = audio.state();
                sync_control_center_height(cc, &audio_state, &dbus_snap, &mut client);
                if let Some((w, h)) = cc.configured {
                    present_control_center(
                        &mut client,
                        gpu.as_mut(),
                        cc,
                        &config,
                        &audio_state,
                        &dbus_snap,
                        tema_ipc.state(),
                        None,
                        w,
                        h,
                        cc.view.has_active_animations(),
                    )?;
                }
            }
        }

        if udev_ready {
            if let Some(monitor) = udev_monitor.as_mut() {
                sync_udev_hotplug_toasts(
                    monitor,
                    &config,
                    tema_ipc.state(),
                    &dbus,
                    &mut dbus_snap,
                    &mut internal_toast_actions,
                    &mut notif_surface,
                    &mut notif_hover_pause,
                    &bars,
                    &mut client,
                    gpu.as_mut(),
                    &mut device_rule_engine,
                    now,
                )?;
            }
        }

        let mut pushed_gio_err = false;
        while let Ok(err) = gio_err_rx.try_recv() {
            pushed_gio_err |= push_internal_toast(
                &dbus,
                tema_ipc.state().session_locked,
                "Device Error",
                err,
                Vec::new(),
                -1,
                &mut internal_toast_actions,
            );
        }
        if pushed_gio_err {
            dbus_snap = dbus.snapshot();
            sync_notification_surface(
                &mut notif_surface,
                &dbus_snap.notifications,
                &config,
                &bars,
                tema_ipc.state(),
                &mut notif_hover_pause,
                &mut client,
                gpu.as_mut(),
                Instant::now(),
            )?;
        }

        if let Some(rx) = desktop_scan_rx.as_ref() {
            match rx.try_recv() {
                Ok(entries) => {
                    desktop_entries = entries;
                    desktop_scan_rx = None;
                    if let Some(launcher) = launcher_popup.as_mut().filter(|l| !l.view.is_closing())
                    {
                        let ctx = QueryContext {
                            entries: &desktop_entries,
                            windows: &tema_ipc.state().windows,
                            workspaces: &tema_ipc.state().workspaces,
                            frecency: &frecency,
                            show_actions: config.launcher.show_actions,
                            now_unix_secs: unix_now_secs(),
                        };
                        launcher.state.refresh(&ctx);
                        if let Some((w, h)) = launcher.configured {
                            let active = launcher.view.tick(Instant::now());
                            present_launcher(
                                &mut client,
                                gpu.as_mut(),
                                launcher,
                                &config,
                                &mut launcher_icons,
                                None,
                                w,
                                h,
                                active,
                            )?;
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    desktop_scan_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        if media_art.drain_wakeup() {
            if sync_media_art_texture(
                dbus_snap.media.art_url.as_deref(),
                &media_art,
                &mut media_art_tex,
                gpu.as_mut(),
            ) {
                for bar in &mut bars {
                    bar.view.set_has_media_art(media_art_tex.texture.is_some());
                }
                bars_dirty = true;
                if let Some(media) = media_popup.as_mut() {
                    if let Some((w, h)) = media.configured {
                        present_media_popup(
                            &mut client,
                            gpu.as_mut(),
                            media,
                            &config,
                            &dbus_snap.media,
                            &media_art_tex,
                            Instant::now(),
                            None,
                            w,
                            h,
                            media.view.has_active_animations(),
                        )?;
                    }
                }
            }
        }

        if !notif_hover_pause.is_paused() {
            let expire_now = Instant::now();
            for n in &dbus_snap.notifications.active {
                if notif_hover_pause
                    .effective_expiry(n)
                    .is_some_and(|exp| exp <= expire_now)
                    && pending_expired.insert(n.id)
                {
                    dbus.send_notification(NotificationCommand::Dismiss {
                        id: n.id,
                        reason: CLOSE_REASON_EXPIRED,
                    });
                }
            }
        }

        if watcher.drain_changed() {
            apply_reload_config(
                &config_path,
                &mut config,
                &mut client,
                gpu.as_mut(),
                &mut bars,
                &mut wallpapers,
                &mut preview_popup,
                &mut preview_texture_cache,
                &mut tray_menu_popup,
                &mut control_center,
                &mut audio_popup,
                &mut media_popup,
                &mut media_hover,
                &mut monitor_popup,
                &mut launcher_popup,
                &mut launcher_icons,
                &desktop_entries,
                &frecency,
                &mut polkit_modal,
                &mut pinentry_modal,
                &mut anr_modal,
                &mut luks_modal,
                &mut backdrop,
                &dbus,
                &mut pending_tray_menu_anchor,
                &tray_icon_textures,
                &media_art_tex,
                &mut notif_surface,
                &mut notif_hover_pause,
                &audio,
                &dbus_snap,
                tema_ipc.state(),
                &collector,
                &mut next_clock_tick,
                &mut next_sample_at,
                &mut bars_dirty,
                &mut device_rule_engine,
            )?;
            if switcher_popup.is_some() || tema_ipc.state().window_switcher.active {
                sync_window_switcher(
                    &mut switcher_popup,
                    tema_ipc.state(),
                    &desktop_entries,
                    &polkit_modal,
                    &pinentry_modal,
                    &anr_modal,
                    &luks_modal,
                    &mut launcher_popup,
                    &mut key_repeat,
                    &mut control_center,
                    &mut audio_popup,
                    &mut monitor_popup,
                    &mut monitor_hover,
                    &mut media_popup,
                    &mut media_hover,
                    &mut preview_popup,
                    &mut preview_texture_cache,
                    &mut tray_menu_popup,
                    &mut pending_tray_menu_anchor,
                    &mut backdrop,
                    &mut collector,
                    &mut client,
                    gpu.is_some(),
                    &config,
                    &dbus,
                    &bars,
                )?;
            }
        }

        for pending in ctl_server.drain_pending_requests() {
            match pending.request.clone() {
                CtlRequest::GetDnd => {
                    pending.reply(CtlReply::Dnd { enabled: dbus_snap.notifications.dnd });
                }
                CtlRequest::SetDnd { enabled } => {
                    log::info!("ctl set-dnd requested: {enabled}");
                    dbus.send_notification(NotificationCommand::SetDnd(enabled));
                    pending.reply(CtlReply::Dnd { enabled });
                }
                CtlRequest::SendTestNotification => {
                    log::info!("ctl send-test-notification requested");
                    dbus.send_notification(NotificationCommand::SendTest);
                }
                CtlRequest::ListNotificationApps => {
                    pending.reply(CtlReply::NotificationApps {
                        apps: dbus_snap.notifications.sorted_seen_apps(),
                    });
                }
                CtlRequest::PreviewNotificationSound => {
                    log::info!("ctl preview-notification-sound requested");
                    play_notification_sound(&audio, &config.notifications);
                }
                CtlRequest::GetLockNotifications => {
                    pending.reply(build_lock_notifications_reply(
                        config.notifications.lock_screen,
                        &dbus_snap.notifications,
                        Instant::now(),
                    ));
                }
                CtlRequest::Reload => {
                    log::info!("ctl reload requested");
                    apply_reload_config(
                        &config_path,
                        &mut config,
                        &mut client,
                        gpu.as_mut(),
                        &mut bars,
                        &mut wallpapers,
                        &mut preview_popup,
                        &mut preview_texture_cache,
                        &mut tray_menu_popup,
                        &mut control_center,
                        &mut audio_popup,
                        &mut media_popup,
                        &mut media_hover,
                        &mut monitor_popup,
                        &mut launcher_popup,
                        &mut launcher_icons,
                        &desktop_entries,
                        &frecency,
                        &mut polkit_modal,
                        &mut pinentry_modal,
                        &mut anr_modal,
                        &mut luks_modal,
                        &mut backdrop,
                        &dbus,
                        &mut pending_tray_menu_anchor,
                        &tray_icon_textures,
                        &media_art_tex,
                        &mut notif_surface,
                        &mut notif_hover_pause,
                        &audio,
                        &dbus_snap,
                        tema_ipc.state(),
                        &collector,
                        &mut next_clock_tick,
                        &mut next_sample_at,
                        &mut bars_dirty,
                        &mut device_rule_engine,
                    )?;
                    if switcher_popup.is_some() || tema_ipc.state().window_switcher.active {
                        sync_window_switcher(
                            &mut switcher_popup,
                            tema_ipc.state(),
                            &desktop_entries,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut launcher_popup,
                            &mut key_repeat,
                            &mut control_center,
                            &mut audio_popup,
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut media_popup,
                            &mut media_hover,
                            &mut preview_popup,
                            &mut preview_texture_cache,
                            &mut tray_menu_popup,
                            &mut pending_tray_menu_anchor,
                            &mut backdrop,
                            &mut collector,
                            &mut client,
                            gpu.is_some(),
                            &config,
                            &dbus,
                            &bars,
                        )?;
                    }
                }
                CtlRequest::ToggleStats => {
                    if polkit_modal.is_some()
                        || pinentry_modal.is_some()
                        || anr_modal.is_some()
                        || luks_modal.is_some()
                    {
                        log::debug!("ignoring ctl toggle-stats while modal is open");
                        continue;
                    }
                    if launcher_popup.is_some() {
                        close_launcher(
                            &mut launcher_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &tray_menu_popup,
                            &audio_popup,
                            &mut client,
                        );
                    }
                    let target_output = bars
                        .first()
                        .map(|b| (b.output_id, b.output_name.clone()))
                        .or_else(|| {
                            client
                                .outputs()
                                .first()
                                .map(|o| (o.wl_output_id, o.name.clone()))
                        });
                    toggle_monitor_popup(
                        &mut monitor_popup,
                        &mut monitor_hover,
                        &mut media_popup,
                        &mut media_hover,
                        &mut control_center,
                        &mut audio_popup,
                        &mut preview_popup,
                        &mut preview_texture_cache,
                        &mut tray_menu_popup,
                        &mut pending_tray_menu_anchor,
                        &launcher_popup,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &luks_modal,
                        &mut collector,
                        &mut client,
                        gpu.as_mut(),
                        &config,
                        &dbus,
                        target_output,
                        &mut next_sample_at,
                        &mut bars,
                        &mut bars_dirty,
                        Instant::now(),
                    )?;
                }
                CtlRequest::ToggleDnd => {
                    log::info!("ctl toggle-dnd requested");
                    dbus.send_notification(NotificationCommand::ToggleDnd);
                }
                CtlRequest::ToggleLauncher { mode } => {
                    if polkit_modal.is_some()
                        || pinentry_modal.is_some()
                        || anr_modal.is_some()
                        || luks_modal.is_some()
                    {
                        log::debug!("ignoring ctl toggle-launcher while modal is open");
                        continue;
                    }
                    let ctl_now = Instant::now();
                    match decide_launcher_toggle(
                        launcher_popup.as_ref().map(|l| l.state.base_mode),
                        launcher_popup.as_ref().is_some_and(|l| l.view.is_closing()),
                        mode,
                    ) {
                        LauncherToggleAction::Close => {
                            request_close_launcher(
                                &mut launcher_popup,
                                &mut key_repeat,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &control_center,
                                &tray_menu_popup,
                                &audio_popup,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                &mut launcher_icons,
                                ctl_now,
                            )?;
                        }
                        LauncherToggleAction::SwitchMode(new_mode) => {
                            if let Some(launcher) = launcher_popup.as_mut() {
                                launcher.state.set_mode(new_mode);
                                let ctx = QueryContext {
                                    entries: &desktop_entries,
                                    windows: &tema_ipc.state().windows,
                                    workspaces: &tema_ipc.state().workspaces,
                                    frecency: &frecency,
                                    show_actions: config.launcher.show_actions,
                                    now_unix_secs: unix_now_secs(),
                                };
                                launcher.state.refresh(&ctx);
                                if let Some((w, h)) = launcher.configured {
                                    let active = launcher.view.tick(ctl_now);
                                    present_launcher(
                                        &mut client,
                                        gpu.as_mut(),
                                        launcher,
                                        &config,
                                        &mut launcher_icons,
                                        None,
                                        w,
                                        h,
                                        active,
                                    )?;
                                }
                            }
                        }
                        LauncherToggleAction::Open(new_mode) => {
                            open_launcher(
                                &mut launcher_popup,
                                &mut key_repeat,
                                &mut monitor_popup,
                                &mut monitor_hover,
                                &mut media_popup,
                                &mut media_hover,
                                &mut control_center,
                                &mut audio_popup,
                                &mut preview_popup,
                                &mut preview_texture_cache,
                                &mut tray_menu_popup,
                                &mut pending_tray_menu_anchor,
                                &mut screenshot_overlay,
                                &mut window_inspector,
                                &mut backdrop,
                                &polkit_modal,
                                &pinentry_modal,
                                &anr_modal,
                                &luks_modal,
                                &mut collector,
                                &mut client,
                                &config,
                                &dbus,
                                tema_ipc.state(),
                                &bars,
                                &desktop_entries,
                                &frecency,
                                new_mode,
                                ctl_now,
                            )?;
                        }
                    }
                }
                CtlRequest::ToggleAudio => {
                    if polkit_modal.is_some()
                        || pinentry_modal.is_some()
                        || anr_modal.is_some()
                        || luks_modal.is_some()
                    {
                        log::debug!("ignoring ctl toggle-audio while modal is open");
                        continue;
                    }
                    let focused_output = tema_ipc
                        .state()
                        .focused_window
                        .as_ref()
                        .and_then(|w| w.output.as_deref())
                        .and_then(|name| {
                            client
                                .outputs()
                                .iter()
                                .find(|o| o.name.as_deref() == Some(name))
                                .map(|o| (o.wl_output_id, o.name.clone()))
                        });
                    let target_output = focused_output
                        .or_else(|| bars.first().map(|b| (b.output_id, b.output_name.clone())))
                        .or_else(|| {
                            client
                                .outputs()
                                .first()
                                .map(|o| (o.wl_output_id, o.name.clone()))
                        });
                    let audio_state = audio.state();
                    toggle_audio_popup(
                        &mut audio_popup,
                        &mut monitor_popup,
                        &mut monitor_hover,
                        &mut media_popup,
                        &mut media_hover,
                        &mut control_center,
                        &mut preview_popup,
                        &mut preview_texture_cache,
                        &mut tray_menu_popup,
                        &mut pending_tray_menu_anchor,
                        &mut launcher_popup,
                        &mut key_repeat,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &luks_modal,
                        &mut collector,
                        &mut client,
                        gpu.as_mut(),
                        &config,
                        &audio_state,
                        &dbus,
                        &bars,
                        target_output,
                        Instant::now(),
                    )?;
                }
                CtlRequest::ToggleControlCenter => {
                    if polkit_modal.is_some()
                        || pinentry_modal.is_some()
                        || anr_modal.is_some()
                        || luks_modal.is_some()
                    {
                        log::debug!("ignoring ctl toggle-control-center while modal is open");
                        continue;
                    }
                    if launcher_popup.is_some() {
                        close_launcher(
                            &mut launcher_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &control_center,
                            &tray_menu_popup,
                            &audio_popup,
                            &mut client,
                        );
                    }
                    let target_output = bars
                        .first()
                        .map(|b| (b.output_id, b.output_name.clone()))
                        .or_else(|| {
                            client
                                .outputs()
                                .first()
                                .map(|o| (o.wl_output_id, o.name.clone()))
                        });
                    let audio_state = audio.state();
                    toggle_control_center(
                        &mut control_center,
                        &mut audio_popup,
                        &mut monitor_popup,
                        &mut monitor_hover,
                        &mut media_popup,
                        &mut media_hover,
                        &mut preview_popup,
                        &mut preview_texture_cache,
                        &mut tray_menu_popup,
                        &mut pending_tray_menu_anchor,
                        &launcher_popup,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &luks_modal,
                        &mut collector,
                        &mut client,
                        gpu.as_mut(),
                        &config,
                        &audio_state,
                        &dbus,
                        &dbus_snap,
                        tema_ipc.state(),
                        &bars,
                        target_output,
                        screenshot_delay_secs,
                        Instant::now(),
                    )?;
                }
                CtlRequest::Screenshot { mode, delay_secs } => {
                    if polkit_modal.is_some()
                        || pinentry_modal.is_some()
                        || anr_modal.is_some()
                        || luks_modal.is_some()
                    {
                        log::debug!("ignoring ctl screenshot while modal is open");
                        continue;
                    }
                    let ctl_now = Instant::now();
                    let had_open_popup = control_center.is_some()
                        || audio_popup.is_some()
                        || tray_menu_popup.is_some()
                        || pending_tray_menu_anchor.is_some()
                        || monitor_popup.is_some()
                        || media_popup.is_some()
                        || preview_popup.is_some()
                        || launcher_popup.is_some()
                        || screenshot_overlay.is_some()
                        || window_inspector.is_some()
                        || screenshot_countdown.is_some()
                        || screenshot_feedback.is_some();
                    if had_open_popup {
                        let audio_state = audio.state();
                        request_close_backdrop_popups(
                            &mut control_center,
                            &mut tray_menu_popup,
                            &mut launcher_popup,
                            &mut audio_popup,
                            &mut key_repeat,
                            &mut backdrop,
                            &polkit_modal,
                            &pinentry_modal,
                            &anr_modal,
                            &luks_modal,
                            &mut client,
                            gpu.as_mut(),
                            &config,
                            &audio_state,
                            &dbus,
                            &dbus_snap,
                            tema_ipc.state(),
                            &mut pending_tray_menu_anchor,
                            &mut launcher_icons,
                            ctl_now,
                        )?;
                        if monitor_popup.is_some() {
                            request_close_monitor(
                                &mut monitor_popup,
                                &mut monitor_hover,
                                &mut collector,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                ctl_now,
                            )?;
                        }
                        if media_popup.is_some() {
                            request_close_media_popup(
                                &mut media_popup,
                                &mut media_hover,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                &dbus_snap.media,
                                &media_art_tex,
                                ctl_now,
                            )?;
                        }
                        if preview_popup.is_some() {
                            request_close_preview(
                                &mut preview_popup,
                                &mut preview_texture_cache,
                                &mut client,
                                gpu.as_mut(),
                                &config,
                                ctl_now,
                            )?;
                        }
                        if screenshot_overlay.is_some() {
                            cleanup_screenshot_overlay(&mut screenshot_overlay, &mut client);
                            let _ = client.flush();
                        }
                        if window_inspector.is_some() {
                            cleanup_window_inspector(&mut window_inspector, &mut client);
                            let _ = client.flush();
                        }
                        if screenshot_countdown.is_some() {
                            cleanup_screenshot_countdown(&mut screenshot_countdown, &mut client);
                            let _ = client.flush();
                        }
                        if screenshot_feedback.is_some() {
                            cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                            let _ = client.flush();
                        }
                    }
                    let focused_output_id = tema_ipc
                        .state()
                        .focused_window
                        .as_ref()
                        .and_then(|w| w.output.as_deref())
                        .and_then(|name| {
                            client
                                .outputs()
                                .iter()
                                .find(|o| o.name.as_deref() == Some(name))
                                .map(|o| o.wl_output_id)
                        });
                    let output_id = focused_output_id
                        .or_else(|| bars.first().map(|b| b.output_id))
                        .or_else(|| client.outputs().first().map(|o| o.wl_output_id));
                    let effective_delay =
                        screenshot_initial_delay(mode, delay_secs, had_open_popup);
                    pending_screenshot = Some(PendingScreenshot {
                        mode,
                        output_id,
                        run_at: ctl_now + effective_delay,
                        delay_secs,
                        target_toplevel_id: None,
                        crop: None,
                        feedback_source_rect: None,
                    });
                    sync_screenshot_countdown(
                        &mut screenshot_countdown,
                        pending_screenshot.as_ref(),
                        &mut client,
                        gpu.as_mut(),
                        &config,
                        &bars,
                        tema_ipc.state(),
                        ctl_now,
                    )?;
                }
                CtlRequest::Inspect => {
                    if polkit_modal.is_some()
                        || pinentry_modal.is_some()
                        || anr_modal.is_some()
                        || luks_modal.is_some()
                    {
                        log::debug!("ignoring ctl inspect while modal is open");
                        continue;
                    }
                    close_preview_popup(
                        &mut preview_popup,
                        &mut preview_texture_cache,
                        &mut client,
                    );
                    close_window_switcher(&mut switcher_popup, &mut client);
                    close_control_center(
                        &mut control_center,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &luks_modal,
                        &tray_menu_popup,
                        &launcher_popup,
                        &audio_popup,
                        &mut client,
                        &dbus,
                    );
                    close_audio_popup(
                        &mut audio_popup,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &luks_modal,
                        &control_center,
                        &tray_menu_popup,
                        &launcher_popup,
                        &mut client,
                    );
                    if monitor_popup.is_some() {
                        close_monitor_popup(
                            &mut monitor_popup,
                            &mut monitor_hover,
                            &mut collector,
                            &mut client,
                        );
                    }
                    if media_popup.is_some() {
                        close_media_popup(&mut media_popup, &mut media_hover, &mut client);
                    }
                    close_tray_menu_popup(
                        &mut tray_menu_popup,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &luks_modal,
                        &control_center,
                        &launcher_popup,
                        &audio_popup,
                        &mut client,
                        &dbus,
                        &mut pending_tray_menu_anchor,
                        true,
                    );
                    close_launcher(
                        &mut launcher_popup,
                        &mut key_repeat,
                        &mut backdrop,
                        &polkit_modal,
                        &pinentry_modal,
                        &anr_modal,
                        &luks_modal,
                        &control_center,
                        &tray_menu_popup,
                        &audio_popup,
                        &mut client,
                    );
                    if screenshot_overlay.is_some() {
                        cleanup_screenshot_overlay(&mut screenshot_overlay, &mut client);
                    }
                    pending_screenshot = None;
                    if screenshot_countdown.is_some() {
                        cleanup_screenshot_countdown(&mut screenshot_countdown, &mut client);
                    }
                    if screenshot_feedback.is_some() {
                        cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
                    }
                    let _ = client.flush();
                    let focused_output_id = tema_ipc
                        .state()
                        .focused_window
                        .as_ref()
                        .and_then(|w| w.output.as_deref())
                        .and_then(|name| {
                            client
                                .outputs()
                                .iter()
                                .find(|o| o.name.as_deref() == Some(name))
                                .map(|o| o.wl_output_id)
                        });
                    open_window_inspector(
                        &mut window_inspector,
                        &mut client,
                        &bars,
                        tema_ipc.state(),
                        focused_output_id,
                    )?;
                }
                CtlRequest::Quit => {
                    log::info!("ctl quit requested");
                    break 'main_loop;
                }
            }
        }

        if anr_modal.is_none()
            && polkit_modal.is_none()
            && pinentry_modal.is_none()
            && luks_modal.is_none()
            && tema_ipc.state().anr_windows.iter().any(|w| !w.snoozed)
        {
            sync_anr_modal(
                &mut anr_modal,
                &mut dismissed_anr_window_id,
                &polkit_modal,
                &pinentry_modal,
                &luks_modal,
                tema_ipc.state(),
                &mut monitor_popup,
                &mut monitor_hover,
                &mut media_popup,
                &mut media_hover,
                &mut control_center,
                &mut audio_popup,
                &mut preview_popup,
                &mut preview_texture_cache,
                &mut switcher_popup,
                &mut tray_menu_popup,
                &mut pending_tray_menu_anchor,
                &mut launcher_popup,
                &mut key_repeat,
                &mut screenshot_overlay,
                &mut window_inspector,
                &mut backdrop,
                &mut collector,
                &mut client,
                gpu.as_mut(),
                &config,
                &dbus,
            )?;
            sync_anr_badge(
                &mut anr_badge,
                &mut client,
                gpu.as_mut(),
                &config,
                &bars,
                tema_ipc.state(),
                backdrop.surface_id(),
                now,
            )?;
        }
        if let Some(switcher) = switcher_popup.as_mut() {
            if switcher.dirty {
                if let Some((w, h)) = switcher.configured {
                    present_window_switcher(
                        &mut client,
                        gpu.as_mut(),
                        switcher,
                        &config,
                        &mut launcher_icons,
                        Instant::now(),
                        None,
                        w,
                        h,
                    )?;
                }
            }
        }
        if bars_dirty {
            for bar in &mut bars {
                if let Some((w, h)) = bar.configured {
                    present_bar(
                        &mut client,
                        gpu.as_mut(),
                        bar,
                        &config,
                        tema_ipc.state(),
                        &tray_icon_textures,
                        &media_art_tex,
                        None,
                        w,
                        h,
                        bar.view.has_active_animations(),
                    )?;
                }
            }
        }
    }

    log::info!("shutting down");
    close_polkit_modal(
        &mut polkit_modal,
        &mut backdrop,
        &pinentry_modal,
        &anr_modal,
        &luks_modal,
        &control_center,
        &tray_menu_popup,
        &launcher_popup,
        &audio_popup,
        &mut client,
    );
    finish_pinentry_modal(
        &mut pinentry_modal,
        Some(PinentryReply::Cancelled),
        &mut backdrop,
        &polkit_modal,
        &anr_modal,
        &luks_modal,
        &control_center,
        &tray_menu_popup,
        &launcher_popup,
        &audio_popup,
        &mut client,
    );
    close_anr_modal(
        &mut anr_modal,
        &mut backdrop,
        &polkit_modal,
        &pinentry_modal,
        &luks_modal,
        &control_center,
        &tray_menu_popup,
        &launcher_popup,
        &audio_popup,
        &mut client,
    );
    close_luks_modal(
        &mut luks_modal,
        &mut backdrop,
        &polkit_modal,
        &pinentry_modal,
        &anr_modal,
        &control_center,
        &tray_menu_popup,
        &launcher_popup,
        &audio_popup,
        &mut client,
    );
    close_launcher(
        &mut launcher_popup,
        &mut key_repeat,
        &mut backdrop,
        &polkit_modal,
        &pinentry_modal,
        &anr_modal,
        &luks_modal,
        &control_center,
        &tray_menu_popup,
        &audio_popup,
        &mut client,
    );
    close_preview_popup(&mut preview_popup, &mut preview_texture_cache, &mut client);
    close_window_switcher(&mut switcher_popup, &mut client);
    close_control_center(
        &mut control_center,
        &mut backdrop,
        &polkit_modal,
        &pinentry_modal,
        &anr_modal,
        &luks_modal,
        &tray_menu_popup,
        &launcher_popup,
        &audio_popup,
        &mut client,
        &dbus,
    );
    close_audio_popup(
        &mut audio_popup,
        &mut backdrop,
        &polkit_modal,
        &pinentry_modal,
        &anr_modal,
        &luks_modal,
        &control_center,
        &tray_menu_popup,
        &launcher_popup,
        &mut client,
    );
    close_monitor_popup(&mut monitor_popup, &mut monitor_hover, &mut collector, &mut client);
    close_media_popup(&mut media_popup, &mut media_hover, &mut client);
    close_tray_menu_popup(
        &mut tray_menu_popup,
        &mut backdrop,
        &polkit_modal,
        &pinentry_modal,
        &anr_modal,
        &luks_modal,
        &control_center,
        &launcher_popup,
        &audio_popup,
        &mut client,
        &dbus,
        &mut pending_tray_menu_anchor,
        false,
    );
    close_notification_surface(&mut notif_surface, &mut notif_hover_pause, &mut client);
    cleanup_active_screenshot_capture(&mut active_screenshot_capture, &mut client);
    cleanup_screenshot_overlay(&mut screenshot_overlay, &mut client);
    cleanup_window_inspector(&mut window_inspector, &mut client);
    cleanup_screenshot_countdown(&mut screenshot_countdown, &mut client);
    cleanup_anr_badge(&mut anr_badge, &mut client);
    cleanup_screenshot_feedback(&mut screenshot_feedback, &mut client);
    cleanup_config_error_banner(&mut config_error_banner, &mut client);
    launcher_icons.clear();
    tray_icon_textures.clear();
    preview_texture_cache.clear();
    media_art_tex.url = None;
    media_art_tex.texture = None;
    for bar in &mut bars {
        cleanup_bar(bar, &mut client);
    }
    for wp in &mut wallpapers {
        cleanup_wallpaper(wp, &mut client);
    }
    let _ = client.flush();
    drop(launcher_icons);
    drop(tray_icon_textures);
    drop(preview_texture_cache);
    drop(media_art_tex);
    drop(launcher_popup);
    drop(screenshot_overlay);
    drop(window_inspector);
    drop(screenshot_countdown);
    drop(anr_badge);
    drop(screenshot_feedback);
    drop(config_error_banner);
    drop(tray_menu_popup);
    drop(polkit_modal);
    drop(pinentry_modal);
    drop(anr_modal);
    drop(luks_modal);
    drop(preview_popup);
    drop(switcher_popup);
    drop(control_center);
    drop(audio_popup);
    drop(monitor_popup);
    drop(media_popup);
    drop(notif_surface);
    drop(bars);
    drop(wallpapers);
    drop(ctl_server);
    drop(pinentry_server);
    drop(gpu);
    media_art.shutdown();
    drop(audio);
    drop(dbus);
    Ok(())
}

fn main() -> ExitCode {
    match parse_cli_args() {
        Ok(CliMode::Ctl(req)) => run_ctl(req),
        Ok(CliMode::Daemon { config_path }) => match run_daemon(config_path) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                log::error!("{err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            eprintln!("tema-shell: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_clock_format_prefers_seconds_and_recurses_into_pills() {
        let mut cfg = ShellConfig::default();
        assert_eq!(bar_clock_format(&cfg), "%H:%M");

        cfg.bar.left = vec![BarModule::Pill {
            spacing: 8,
            children: vec![BarModule::Clock { format: "%H:%M:%S".to_string() }],
        }];
        assert_eq!(bar_clock_format(&cfg), "%H:%M:%S");

        cfg.bar.left.clear();
        cfg.bar.center.clear();
        cfg.bar.right = vec![BarModule::Title];
        assert_eq!(bar_clock_format(&cfg), "%H:%M");
    }

    #[test]
    fn stats_interval_ms_uses_minimum_across_pills_and_clamps() {
        let mut cfg = ShellConfig::default();
        assert_eq!(stats_interval_ms(&cfg), 1000);

        cfg.bar.left = vec![BarModule::Pill {
            spacing: 8,
            children: vec![BarModule::Stats {
                interval_ms: 500,
                show_cpu: true,
                show_memory: true,
                show_temp: true,
                show_net: true,
            }],
        }];
        assert_eq!(stats_interval_ms(&cfg), 500);

        cfg.bar.center = vec![BarModule::Stats {
            interval_ms: 50,
            show_cpu: true,
            show_memory: false,
            show_temp: false,
            show_net: false,
        }];
        assert_eq!(stats_interval_ms(&cfg), 250);

        cfg.bar.left.clear();
        cfg.bar.center.clear();
        cfg.bar.right = vec![BarModule::Stats {
            interval_ms: 120_000,
            show_cpu: true,
            show_memory: false,
            show_temp: false,
            show_net: false,
        }];
        assert_eq!(stats_interval_ms(&cfg), 60_000);

        cfg.bar.right = vec![BarModule::Title];
        assert_eq!(stats_interval_ms(&cfg), 1000);
    }

    #[test]
    fn workspaces_preview_settings_recurses_into_pills_and_defaults() {
        let mut cfg = ShellConfig::default();
        assert_eq!(workspaces_preview_settings(&cfg), (true, true, 248));

        cfg.bar.left.clear();
        cfg.bar.center = vec![BarModule::Pill {
            spacing: 6,
            children: vec![BarModule::Workspaces {
                count: Some(6),
                preview_enabled: false,
                preview_live: false,
                card_width: 300,
            }],
        }];
        assert_eq!(workspaces_preview_settings(&cfg), (false, false, 300));

        cfg.bar.center.clear();
        cfg.bar.right = vec![BarModule::Title];
        assert_eq!(workspaces_preview_settings(&cfg), (true, true, 248));
    }

    #[test]
    fn collect_preview_cards_filters_by_workspace_and_output_with_optional_bar_output() {
        use tema_ipc::Window;

        let make_win = |id: u64, ws: Option<u32>, output: Option<&str>| Window {
            id,
            title: format!("win-{id}"),
            app_id: "app".to_string(),
            workspace: ws.map(|i| format!("ws-{i}")),
            output: output.map(str::to_string),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: ws,
            foreign_toplevel_id: Some(format!("tl-{id}")),
            rect: None,
            xwayland: false,
        };

        let mut xw_win = make_win(3, Some(2), None);
        xw_win.xwayland = true;
        let state = TemaState {
            windows: vec![
                make_win(1, Some(2), Some("DP-1")),
                make_win(2, Some(2), Some("HDMI-A-1")),
                xw_win.clone(),
                make_win(4, Some(1), Some("DP-1")),
            ],
            focused_window: Some(xw_win),
            ..Default::default()
        };

        let mut aspect_ratios = HashMap::new();
        aspect_ratios.insert("tl-1".to_string(), 16.0 / 9.0);

        let dp1_cards = collect_preview_cards(&state, Some("DP-1"), 2, &aspect_ratios);
        assert_eq!(dp1_cards.len(), 2);
        assert_eq!(dp1_cards[0].window_id, 1);
        assert!(!dp1_cards[0].focused);
        assert!(!dp1_cards[0].xwayland);
        assert_eq!(dp1_cards[0].aspect_ratio, Some(16.0 / 9.0));
        assert_eq!(dp1_cards[1].window_id, 3);
        assert!(dp1_cards[1].focused);
        assert!(dp1_cards[1].xwayland);
        assert_eq!(dp1_cards[1].aspect_ratio, None);

        let unnamed_bar_cards = collect_preview_cards(&state, None, 2, &aspect_ratios);
        assert_eq!(unnamed_bar_cards.len(), 3);

        let mut rect_state = state;
        rect_state.windows[2].rect =
            Some(tema_ipc::WindowRect { x: 10, y: 20, width: 800, height: 400 });
        let cards_with_rect = collect_preview_cards(&rect_state, Some("DP-1"), 2, &aspect_ratios);
        assert_eq!(cards_with_rect[1].aspect_ratio, Some(2.0));
    }

    #[test]
    fn collect_window_pick_targets_filters_active_workspace_and_scales_rects() {
        use tema_ipc::{Output, Window, WindowRect, Workspace};

        let make_win = |id: u64,
                        title: &str,
                        ws: &str,
                        output: Option<&str>,
                        floating: bool,
                        rect: Option<WindowRect>| Window {
            id,
            title: title.to_string(),
            app_id: format!("app-{id}"),
            workspace: Some(ws.to_string()),
            output: output.map(str::to_string),
            floating,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: Some(1),
            foreign_toplevel_id: Some(format!("tl-{id}")),
            rect,
            xwayland: false,
        };

        let state = TemaState {
            outputs: vec![Output {
                name: "DP-1".to_string(),
                make: String::new(),
                model: String::new(),
                description: String::new(),
                enabled: true,
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                refresh_mhz: 60_000,
                scale: 1.5,
                active_workspace: Some("ws-1".to_string()),
                powered: true,
                modes: Vec::new(),
                mirror_of: None,
            }],
            workspaces: vec![Workspace {
                id: "ws-1".to_string(),
                name: "1".to_string(),
                index: 1,
                coordinates: vec![1],
                outputs: vec!["DP-1".to_string()],
                active: true,
                focused: true,
                windows: 2,
            }],
            windows: vec![
                make_win(
                    1,
                    "Editor",
                    "ws-1",
                    Some("DP-1"),
                    false,
                    Some(WindowRect { x: 10, y: 20, width: 1000, height: 800 }),
                ),
                make_win(
                    2,
                    "",
                    "ws-1",
                    Some("DP-1"),
                    true,
                    Some(WindowRect { x: 100, y: 120, width: 400, height: 300 }),
                ),
                make_win(
                    3,
                    "Other WS",
                    "ws-2",
                    Some("DP-1"),
                    false,
                    Some(WindowRect { x: 0, y: 0, width: 500, height: 500 }),
                ),
                make_win(4, "No Rect", "ws-1", Some("DP-1"), false, None),
            ],
            ..Default::default()
        };

        let targets = collect_window_pick_targets(&state, Some("DP-1"), 1.5);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].window_id, 1);
        assert_eq!(targets[0].title, "Editor");
        assert!(!targets[0].floating);
        assert_eq!(targets[0].rect.x, 15.0);
        assert_eq!(targets[0].rect.y, 30.0);
        assert_eq!(targets[0].rect.width, 1500.0);
        assert_eq!(targets[0].rect.height, 1200.0);

        assert_eq!(targets[1].window_id, 2);
        assert_eq!(targets[1].title, "app-2");
        assert!(targets[1].floating);
        assert_eq!(targets[1].rect.x, 150.0);
        assert_eq!(targets[1].rect.y, 180.0);

        let inspect_targets = collect_window_inspect_targets(&state, Some("DP-1"), 1.5);
        assert_eq!(inspect_targets.len(), 2);
        assert_eq!(inspect_targets[0].window.id, 1);
        assert_eq!(inspect_targets[0].window.app_id, "app-1");
        assert_eq!(inspect_targets[0].window.title, "Editor");
        assert_eq!(
            (
                inspect_targets[0].rect.x,
                inspect_targets[0].rect.y,
                inspect_targets[0].rect.width,
                inspect_targets[0].rect.height,
            ),
            (targets[0].rect.x, targets[0].rect.y, targets[0].rect.width, targets[0].rect.height,)
        );
        assert_eq!(inspect_targets[1].window.id, 2);
        assert!(inspect_targets[1].window.floating);
        assert_eq!(
            (
                inspect_targets[1].rect.x,
                inspect_targets[1].rect.y,
                inspect_targets[1].rect.width,
                inspect_targets[1].rect.height,
            ),
            (targets[1].rect.x, targets[1].rect.y, targets[1].rect.width, targets[1].rect.height,)
        );
    }

    #[test]
    fn notification_helpers_detect_expiring_toasts_and_compute_anchor_margins() {
        use tema_shell::notifications::Urgency;

        let t0 = Instant::now();
        let notif_cfg = NotificationsConfig::default();
        let hover_pause = NotifHoverPause::default();
        let mut state = NotificationState::default();
        assert!(!has_expiring_visible_toast(&state, &notif_cfg, &hover_pause));

        state.push_or_replace(
            0,
            "app".to_string(),
            "Critical".to_string(),
            String::new(),
            Urgency::Critical,
            false,
            vec![],
            None,
            -1,
            t0,
        );
        assert!(!has_expiring_visible_toast(&state, &notif_cfg, &hover_pause));

        state.push_or_replace(
            0,
            "app".to_string(),
            "Normal".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            5_000,
            t0,
        );
        assert!(has_expiring_visible_toast(&state, &notif_cfg, &hover_pause));

        let mut paused = hover_pause.clone();
        paused.pause(t0);
        assert!(!has_expiring_visible_toast(&state, &notif_cfg, &paused));

        let mut no_countdown = notif_cfg.clone();
        no_countdown.show_countdown = false;
        assert!(!has_expiring_visible_toast(&state, &no_countdown, &hover_pause));

        let mut cfg = ShellConfig::default();
        cfg.bar.position = BarPosition::Top;
        cfg.bar.height = 36;
        let (pos, anchor, top_m, bottom_m) = notification_anchor_and_margins(&cfg, None);
        assert_eq!(pos, BarPosition::Top);
        assert_eq!(anchor, Anchor::TOP | Anchor::RIGHT);
        assert_eq!(top_m, 8);
        assert_eq!(bottom_m, 0);

        cfg.bar.position = BarPosition::Bottom;
        cfg.bar.height = 40;
        let (pos, anchor, top_m, bottom_m) = notification_anchor_and_margins(&cfg, None);
        assert_eq!(pos, BarPosition::Bottom);
        assert_eq!(anchor, Anchor::BOTTOM | Anchor::RIGHT);
        assert_eq!(top_m, 0);
        assert_eq!(bottom_m, 8);
    }

    #[test]
    fn notif_hover_pause_freezes_and_accrues_from_max_created_at() {
        use tema_shell::notifications::Urgency;

        let t0 = Instant::now();
        let mut state = NotificationState::default();
        let id1 = state.push_or_replace(
            0,
            "app".to_string(),
            "First".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            5_000,
            t0,
        );
        let first = state.active.iter().find(|n| n.id == id1).unwrap().clone();
        let orig_exp1 = first.expires_at.unwrap();

        let mut pause = NotifHoverPause::default();
        let exclude = HashSet::new();
        assert_eq!(pause.next_expiry(&state.active, &exclude), Some(orig_exp1));

        // Pause at t0 + 1s
        let t_pause = t0 + Duration::from_secs(1);
        pause.pause(t_pause);
        assert!(pause.is_paused());
        assert_eq!(pause.next_expiry(&state.active, &exclude), None);

        // New toast arrives while hovered at t0 + 3s
        let t_arrive = t0 + Duration::from_secs(3);
        let id2 = state.push_or_replace(
            0,
            "app".to_string(),
            "Second".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            4_000,
            t_arrive,
        );
        let second = state.active.iter().find(|n| n.id == id2).unwrap().clone();
        let orig_exp2 = second.expires_at.unwrap();

        // Resume at t0 + 5s:
        // - first was paused for 4s (t_pause -> t_resume)
        // - second was only paused for 2s (t_arrive -> t_resume), not 4s
        let t_resume = t0 + Duration::from_secs(5);
        assert!(pause.resume(&state.active, t_resume));
        assert!(!pause.is_paused());

        let eff1 = pause.effective_expiry(&first).unwrap();
        let eff2 = pause.effective_expiry(&second).unwrap();
        assert_eq!(eff1, orig_exp1 + Duration::from_secs(4));
        assert_eq!(eff2, orig_exp2 + Duration::from_secs(2));
        assert_eq!(pause.next_expiry(&state.active, &exclude), Some(eff2.min(eff1)));
    }

    #[test]
    fn toast_anchor_and_margins_all_positions() {
        let mut cfg = ShellConfig::default();

        // Auto follows bar position
        cfg.bar.position = BarPosition::Top;
        cfg.notifications.position = NotificationPosition::Auto;
        assert_eq!(
            toast_anchor_and_margins(&cfg, None),
            (Anchor::TOP | Anchor::RIGHT, (POPUP_BAR_GAP, NOTIF_MARGIN_GAP, 0, 0))
        );

        cfg.bar.position = BarPosition::Bottom;
        assert_eq!(
            toast_anchor_and_margins(&cfg, None),
            (Anchor::BOTTOM | Anchor::RIGHT, (0, NOTIF_MARGIN_GAP, POPUP_BAR_GAP, 0))
        );

        // Explicit positions with top bar
        cfg.bar.position = BarPosition::Top;
        let cases = [
            (
                NotificationPosition::TopRight,
                Anchor::TOP | Anchor::RIGHT,
                (POPUP_BAR_GAP, NOTIF_MARGIN_GAP, 0, 0),
            ),
            (
                NotificationPosition::TopLeft,
                Anchor::TOP | Anchor::LEFT,
                (POPUP_BAR_GAP, 0, 0, NOTIF_MARGIN_GAP),
            ),
            (NotificationPosition::TopCenter, Anchor::TOP, (POPUP_BAR_GAP, 0, 0, 0)),
            (
                NotificationPosition::BottomRight,
                Anchor::BOTTOM | Anchor::RIGHT,
                (0, NOTIF_MARGIN_GAP, NOTIF_MARGIN_GAP, 0),
            ),
            (
                NotificationPosition::BottomLeft,
                Anchor::BOTTOM | Anchor::LEFT,
                (0, 0, NOTIF_MARGIN_GAP, NOTIF_MARGIN_GAP),
            ),
            (NotificationPosition::BottomCenter, Anchor::BOTTOM, (0, 0, NOTIF_MARGIN_GAP, 0)),
        ];
        for (pos, expected_anchor, expected_margins) in cases {
            cfg.notifications.position = pos;
            assert_eq!(
                toast_anchor_and_margins(&cfg, None),
                (expected_anchor, expected_margins),
                "top bar mismatch for {pos:?}"
            );
        }

        // Explicit top/bottom with bottom bar flips snug gap to bottom
        cfg.bar.position = BarPosition::Bottom;
        cfg.notifications.position = NotificationPosition::TopCenter;
        assert_eq!(
            toast_anchor_and_margins(&cfg, None),
            (Anchor::TOP, (NOTIF_MARGIN_GAP, 0, 0, 0))
        );
        cfg.notifications.position = NotificationPosition::BottomCenter;
        assert_eq!(
            toast_anchor_and_margins(&cfg, None),
            (Anchor::BOTTOM, (0, 0, POPUP_BAR_GAP, 0))
        );
    }

    #[test]
    fn tray_menu_and_monitor_alignment_use_snug_bar_gap_and_stats_pill_center() {
        let (anchor, top_m, bottom_m, left_m) =
            tray_menu_margins(BarPosition::Top, 36, 1920, 1600.0, 220);
        assert_eq!(anchor, Anchor::LEFT | Anchor::TOP);
        assert_eq!(top_m, 8);
        assert_eq!(bottom_m, 0);
        assert_eq!(left_m, 1490);

        let (anchor, top_m, bottom_m, left_m) =
            tray_menu_margins(BarPosition::Bottom, 40, 1920, 1600.0, 220);
        assert_eq!(anchor, Anchor::LEFT | Anchor::BOTTOM);
        assert_eq!(top_m, 0);
        assert_eq!(bottom_m, 8);
        assert_eq!(left_m, 1490);

        // Monitor aligns under Stats pill on top bar (HiDPI scale = 2.0).
        let (anchor, right_m, left_m) = monitor_popup_horizontal_alignment(
            BarPosition::Top,
            Anchor::TOP | Anchor::RIGHT,
            Some(3000.0),
            2.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::TOP | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 1500 - (BENTO_LOGICAL_W as i32 / 2));

        // Clamps to max_left when Stats pill is near the right edge on bottom bar.
        let (anchor, right_m, left_m) = monitor_popup_horizontal_alignment(
            BarPosition::Bottom,
            Anchor::BOTTOM | Anchor::RIGHT,
            Some(1880.0),
            1.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::BOTTOM | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 1920 - BENTO_LOGICAL_W as i32 - 12);

        // Falls back to RIGHT anchor with 12 px margin when pill center or output width is missing.
        assert_eq!(
            monitor_popup_horizontal_alignment(
                BarPosition::Top,
                Anchor::TOP | Anchor::RIGHT,
                None,
                1.0,
                Some(1920),
            ),
            (Anchor::TOP | Anchor::RIGHT, 12, 0)
        );
        assert_eq!(
            monitor_popup_horizontal_alignment(
                BarPosition::Bottom,
                Anchor::BOTTOM | Anchor::RIGHT,
                Some(1500.0),
                1.0,
                None,
            ),
            (Anchor::BOTTOM | Anchor::RIGHT, 12, 0)
        );
    }

    #[test]
    fn sync_polkit_error_ignores_stale_seq_and_triggers_only_on_increment() {
        let mut pw = PasswordInput::new();
        let mut polkit = PolkitState {
            active: Some(PolkitRequest {
                cookie: "cookie-1".to_string(),
                action_id: "org.example.action".to_string(),
                message: "Auth required".to_string(),
                username: "alice".to_string(),
            }),
            last_error: Some("stale error".to_string()),
            error_seq: 7,
        };

        // Initializing last_error_seq from snapshot prevents spurious shake on open.
        let mut last_error_seq = polkit.error_seq;
        assert!(!sync_polkit_error(&mut pw, &mut last_error_seq, &polkit));
        assert_eq!(pw.error_message(), None);
        assert!(!pw.is_animating());

        // Incrementing error_seq triggers shake and records the new message.
        polkit.error_seq = 8;
        polkit.last_error = Some("Incorrect password".to_string());
        assert!(sync_polkit_error(&mut pw, &mut last_error_seq, &polkit));
        assert_eq!(last_error_seq, 8);
        assert_eq!(pw.error_message(), Some("Incorrect password"));
        assert!(pw.is_animating());
    }

    #[test]
    fn monitor_hover_state_arms_grace_only_when_unpinned_and_outside_both_surfaces() {
        let t0 = Instant::now();
        let mut hover = MonitorHoverState::default();

        hover.on_enter_pill();
        assert!(hover.hovered_pill);
        assert_eq!(hover.grace, None);

        // Moving from pill to popup starts grace, then entering popup cancels it.
        hover.on_leave_pill(true, t0);
        assert!(!hover.hovered_pill);
        assert_eq!(hover.grace, Some(t0 + MONITOR_GRACE_DURATION));

        hover.on_enter_popup();
        assert!(hover.hovered_popup);
        assert_eq!(hover.grace, None);

        // Leaving popup while not over pill arms grace.
        let t1 = t0 + Duration::from_millis(50);
        hover.on_leave_popup(true, t1);
        assert!(!hover.hovered_popup);
        assert_eq!(hover.grace, Some(t1 + MONITOR_GRACE_DURATION));

        // Pinned monitor never arms grace when leaving pill or popup.
        hover.grace = None;
        hover.pinned = true;
        hover.on_enter_popup();
        hover.on_leave_popup(true, t1);
        assert_eq!(hover.grace, None);

        hover.reset_popup();
        assert!(!hover.pinned);
        assert!(!hover.hovered_popup);
        assert_eq!(hover.grace, None);
    }

    #[test]
    fn screenshot_crop_scaling_maps_overlay_pixels_to_captured_buffer() {
        assert_eq!(
            scale_crop_rect((100, 200, 300, 400), 1920, 1080, 1920, 1080),
            CropRect { x: 100, y: 200, width: 300, height: 400 }
        );
        assert_eq!(
            scale_crop_rect((100, 50, 200, 100), 1280, 720, 2560, 1440),
            CropRect { x: 200, y: 100, width: 400, height: 200 }
        );
    }

    #[test]
    fn media_popup_horizontal_alignment_centers_on_pill_and_clamps_to_edges() {
        // Centers below top bar media pill at 2.0x HiDPI scale.
        let (anchor, right_m, left_m) = media_popup_horizontal_alignment(
            BarPosition::Top,
            Anchor::TOP | Anchor::RIGHT,
            Some(1920.0),
            2.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::TOP | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 960 - (MEDIA_LOGICAL_W as i32 / 2));

        // Clamps to left edge (12 px) when media pill is near left edge.
        let (anchor, right_m, left_m) = media_popup_horizontal_alignment(
            BarPosition::Bottom,
            Anchor::BOTTOM | Anchor::RIGHT,
            Some(40.0),
            1.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::BOTTOM | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 12);

        // Clamps to right edge when media pill is near right edge.
        let (anchor, right_m, left_m) = media_popup_horizontal_alignment(
            BarPosition::Bottom,
            Anchor::BOTTOM | Anchor::RIGHT,
            Some(1880.0),
            1.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::BOTTOM | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 1920 - MEDIA_LOGICAL_W as i32 - 12);

        // Falls back to default anchor with 12 px margin when center or output width is missing.
        assert_eq!(
            media_popup_horizontal_alignment(
                BarPosition::Top,
                Anchor::TOP | Anchor::RIGHT,
                None,
                1.0,
                Some(1920),
            ),
            (Anchor::TOP | Anchor::RIGHT, 12, 0)
        );
        assert_eq!(
            media_popup_horizontal_alignment(
                BarPosition::Bottom,
                Anchor::BOTTOM | Anchor::RIGHT,
                Some(960.0),
                1.0,
                None,
            ),
            (Anchor::BOTTOM | Anchor::RIGHT, 12, 0)
        );
    }

    #[test]
    fn audio_popup_horizontal_alignment_centers_on_pill_and_clamps_to_edges() {
        assert_eq!(AudioPopupTab::default(), AudioPopupTab::Output);
        let (anchor, right_m, left_m) = audio_popup_horizontal_alignment(
            BarPosition::Top,
            Anchor::TOP | Anchor::RIGHT,
            Some(1920.0),
            2.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::TOP | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 960 - (AUDIO_POPUP_LOGICAL_W as i32 / 2));

        let (anchor, right_m, left_m) = audio_popup_horizontal_alignment(
            BarPosition::Bottom,
            Anchor::BOTTOM | Anchor::RIGHT,
            Some(40.0),
            1.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::BOTTOM | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 12);

        let (anchor, right_m, left_m) = audio_popup_horizontal_alignment(
            BarPosition::Bottom,
            Anchor::BOTTOM | Anchor::RIGHT,
            Some(1880.0),
            1.0,
            Some(1920),
        );
        assert_eq!(anchor, Anchor::BOTTOM | Anchor::LEFT);
        assert_eq!(right_m, 0);
        assert_eq!(left_m, 1920 - AUDIO_POPUP_LOGICAL_W as i32 - 12);
    }

    #[test]
    fn screenshot_delay_waits_after_selection_for_zone_and_window() {
        // Zone and Window open their selection overlay immediately (only waiting
        // for any open popup to finish closing) regardless of configured delay.
        assert_eq!(
            screenshot_initial_delay(ScreenshotMode::Zone, 5, true),
            Duration::from_millis(220)
        );
        assert_eq!(screenshot_initial_delay(ScreenshotMode::Zone, 5, false), Duration::ZERO);
        assert_eq!(
            screenshot_initial_delay(ScreenshotMode::Window, 5, true),
            Duration::from_millis(220)
        );
        assert_eq!(screenshot_initial_delay(ScreenshotMode::Window, 5, false), Duration::ZERO);

        // Full screenshot waits the full configured delay upfront.
        assert_eq!(screenshot_initial_delay(ScreenshotMode::Full, 5, true), Duration::from_secs(5));
        assert_eq!(
            screenshot_initial_delay(ScreenshotMode::Full, 0, true),
            Duration::from_millis(220)
        );
        assert_eq!(screenshot_initial_delay(ScreenshotMode::Full, 0, false), Duration::ZERO);

        // Post-pick delay honors configured seconds with a 120ms floor so the
        // overlay unmaps before capture.
        assert_eq!(screenshot_post_pick_delay(0), Duration::from_millis(120));
        assert_eq!(screenshot_post_pick_delay(3), Duration::from_secs(3));
        assert_eq!(screenshot_post_pick_delay(10), Duration::from_secs(10));
    }

    #[test]
    fn countdown_shows_only_for_delayed_capture_waits() {
        let now = Instant::now();
        let make = |mode, delay_ms, target_toplevel_id, crop| PendingScreenshot {
            mode,
            output_id: Some(1),
            run_at: now + Duration::from_millis(delay_ms),
            delay_secs: 0,
            target_toplevel_id,
            crop,
            feedback_source_rect: None,
        };
        let zone_crop = Some(PendingZoneCrop {
            rect: (10, 20, 300, 200),
            surf_phys_w: 1920,
            surf_phys_h: 1080,
        });

        // Popup-close grace (220ms), unmap floor (120ms), and <=500ms boundary never show countdown.
        assert!(!should_show_countdown_for_pending(
            &make(ScreenshotMode::Full, 220, None, None),
            now
        ));
        assert!(!should_show_countdown_for_pending(
            &make(ScreenshotMode::Zone, 120, None, zone_crop),
            now
        ));
        assert!(!should_show_countdown_for_pending(
            &make(ScreenshotMode::Window, 120, Some("tl-1".to_string()), None),
            now
        ));
        assert!(!should_show_countdown_for_pending(
            &make(ScreenshotMode::Full, 500, None, None),
            now
        ));

        // Pre-selection waits for Zone (crop: None) and Window (target_toplevel_id: None) never show countdown.
        assert!(!should_show_countdown_for_pending(
            &make(ScreenshotMode::Zone, 3000, None, None),
            now
        ));
        assert!(!should_show_countdown_for_pending(
            &make(ScreenshotMode::Window, 3000, None, None),
            now
        ));

        // Capture-ready delayed waits > 500ms show countdown across all modes.
        assert!(should_show_countdown_for_pending(
            &make(ScreenshotMode::Full, 3000, None, None),
            now
        ));
        assert!(should_show_countdown_for_pending(
            &make(ScreenshotMode::Zone, 3000, None, zone_crop),
            now
        ));
        assert!(should_show_countdown_for_pending(
            &make(ScreenshotMode::Window, 3000, Some("tl-1".to_string()), None),
            now
        ));
    }

    #[test]
    fn select_preview_dmabuf_format_prefers_argb_then_xrgb() {
        let gpu_dev: libc::dev_t = 0x00e2_0080;
        let other_dev: libc::dev_t = 0x00e2_0081;

        // Prefers ARGB8888 over XRGB8888 when both have non-empty modifiers.
        let both = CaptureConstraints {
            width: 800,
            height: 600,
            shm_formats: vec![],
            dmabuf_device: Some(gpu_dev),
            dmabuf_formats: vec![
                (DRM_FORMAT_XRGB8888, vec![10]),
                (DRM_FORMAT_ARGB8888, vec![20, 21]),
            ],
        };
        assert_eq!(
            select_preview_dmabuf_format(&both, gpu_dev),
            Some((DRM_FORMAT_ARGB8888, &[20, 21][..]))
        );

        // Falls back to XRGB8888 when ARGB8888 is absent or has empty modifiers.
        let xrgb_only = CaptureConstraints {
            width: 800,
            height: 600,
            shm_formats: vec![],
            dmabuf_device: Some(gpu_dev),
            dmabuf_formats: vec![(DRM_FORMAT_ARGB8888, vec![]), (DRM_FORMAT_XRGB8888, vec![42])],
        };
        assert_eq!(
            select_preview_dmabuf_format(&xrgb_only, gpu_dev),
            Some((DRM_FORMAT_XRGB8888, &[42][..]))
        );

        // Rejects device mismatch or None.
        assert_eq!(select_preview_dmabuf_format(&both, other_dev), None);
        let no_dev = CaptureConstraints { dmabuf_device: None, ..both.clone() };
        assert_eq!(select_preview_dmabuf_format(&no_dev, gpu_dev), None);

        // Rejects empty modifiers across both formats.
        let empty_mods = CaptureConstraints {
            dmabuf_formats: vec![(DRM_FORMAT_ARGB8888, vec![]), (DRM_FORMAT_XRGB8888, vec![])],
            ..both.clone()
        };
        assert_eq!(select_preview_dmabuf_format(&empty_mods, gpu_dev), None);

        // Rejects zero dimensions.
        let zero_w = CaptureConstraints { width: 0, ..both.clone() };
        let zero_h = CaptureConstraints { height: 0, ..both.clone() };
        assert_eq!(select_preview_dmabuf_format(&zero_w, gpu_dev), None);
        assert_eq!(select_preview_dmabuf_format(&zero_h, gpu_dev), None);

        // Rejects unsupported formats.
        let unsupported =
            CaptureConstraints { dmabuf_formats: vec![(0x3033_5241, vec![0])], ..both };
        assert_eq!(select_preview_dmabuf_format(&unsupported, gpu_dev), None);
    }

    #[test]
    fn stash_preview_textures_caps_at_max_entries() {
        let mut cache: HashMap<String, u32> = HashMap::new();
        cache.insert("tl-1".to_string(), 1);
        cache.insert("tl-2".to_string(), 2);

        let mut textures: HashMap<String, u32> = HashMap::new();
        textures.insert("tl-2".to_string(), 20);
        textures.insert("tl-3".to_string(), 30);
        textures.insert("tl-4".to_string(), 40);

        stash_preview_textures(&mut cache, &mut textures, 3);
        assert!(textures.is_empty());
        assert!(cache.len() <= 3);
        assert_eq!(cache.len(), 3);
        if let Some(&v) = cache.get("tl-2") {
            assert_eq!(v, 20);
        }

        let mut more: HashMap<String, u32> = HashMap::new();
        more.insert("tl-5".to_string(), 50);
        more.insert("tl-6".to_string(), 60);
        stash_preview_textures(&mut cache, &mut more, 3);
        assert!(more.is_empty());
        assert_eq!(cache.len(), 3);
    }

    #[test]
    fn next_preview_capture_deadline_picks_earliest_and_skips_closing() {
        let t0 = Instant::now();
        let make_job = |id: &str, next_capture_at: Option<Instant>| CaptureJob {
            toplevel_id: id.to_string(),
            source_id: 1,
            session_id: 2,
            frame_id: None,
            shm_buf: None,
            dmabuf_slots: [None, None],
            active_slot: 0,
            next_capture_at,
            pending_constraints: None,
        };

        let unarmed = vec![make_job("tl-1", None), make_job("tl-2", None)];
        assert_eq!(next_preview_capture_deadline(false, &unarmed), None);

        let t1 = t0 + Duration::from_millis(50);
        let t2 = t0 + Duration::from_millis(20);
        let armed =
            vec![make_job("tl-1", None), make_job("tl-2", Some(t1)), make_job("tl-3", Some(t2))];
        assert_eq!(next_preview_capture_deadline(false, &armed), Some(t2));
        assert_eq!(next_preview_capture_deadline(true, &armed), None);
    }

    #[test]
    fn monitor_hover_toggle_pin_keeps_open_while_hovered_and_closes_when_outside() {
        let now = Instant::now();
        let mut hover = MonitorHoverState::default();

        // Hovering the bar pill: pin keeps open, unpin also keeps open until pointer leaves.
        hover.on_enter_pill();
        assert!(hover.toggle_pin());
        assert!(hover.pinned);
        assert!(hover.toggle_pin());
        assert!(!hover.pinned);
        assert!(hover.grace.is_none());

        // Leaving the pill after unpinning starts the grace timer.
        hover.on_leave_pill(true, now);
        assert!(hover.grace.is_some());

        // Hovering the popup: pin and unpin both keep open.
        hover.on_enter_popup();
        assert!(hover.toggle_pin());
        assert!(hover.pinned);
        assert!(hover.toggle_pin());
        assert!(!hover.pinned);
        hover.on_leave_popup(true, now);
        assert!(hover.grace.is_some());

        // Pointer outside both pill and popup (e.g. ctl toggle): pin keeps open, unpin closes.
        let mut outside = MonitorHoverState { pinned: true, ..Default::default() };
        assert!(!outside.toggle_pin());
        assert!(!outside.pinned);
    }

    #[test]
    fn brightness_drag_throttle_and_scroll_step_clamp() {
        let t0 = Instant::now();
        assert!(should_send_throttled_brightness(None, t0));
        assert!(!should_send_throttled_brightness(Some(t0), t0 + Duration::from_millis(10),));
        assert!(should_send_throttled_brightness(Some(t0), t0 + BRIGHTNESS_DRAG_THROTTLE,));

        assert_eq!(next_brightness_flush_deadline(None, None), None);
        assert_eq!(next_brightness_flush_deadline(Some(t0), None), None);
        assert_eq!(
            next_brightness_flush_deadline(Some(t0), Some(42)),
            Some(t0 + BRIGHTNESS_DRAG_THROTTLE),
        );

        assert_eq!(step_clamped_pct(0, -5), 0);
        assert_eq!(step_clamped_pct(98, 5), 100);
        assert_eq!(step_clamped_pct(50, 5), 55);
    }

    #[test]
    fn key_repeat_state_arms_fires_and_cancels_cleanly() {
        let t0 = Instant::now();
        let no_mods = KeyModifiers::default();
        let mut repeat = KeyRepeatState::default();

        // Non-repeatable keysyms (modifiers, Escape, Tab, ISO_Left_Tab, Return, KP_Enter) never arm repeat.
        for keysym in
            [0xffe1, 0xffe3, 0xffe9, 0xffeb, 0xfe03, 0xff1b, 0xff09, 0xfe20, 0xff0d, 0xff8d]
        {
            assert!(!is_repeatable_keysym(keysym));
            repeat.on_press(keysym, "", no_mods, t0);
            assert_eq!(repeat.next_deadline(), None);
        }

        // Repeatable key arms with delay_ms (default 400ms) and fires at rate_hz (default 25Hz -> 40ms).
        assert!(is_repeatable_keysym(0x0061));
        repeat.on_press(0x0061, "a", no_mods, t0);
        assert_eq!(repeat.next_deadline(), Some(t0 + Duration::from_millis(400)));
        assert_eq!(repeat.poll_due(t0 + Duration::from_millis(399)), None);
        assert_eq!(
            repeat.poll_due(t0 + Duration::from_millis(400)),
            Some((0x0061, "a".to_string(), no_mods))
        );
        assert_eq!(repeat.next_deadline(), Some(t0 + Duration::from_millis(440)));

        // Releasing a modifier (e.g. Super) does not cancel the active repeat.
        repeat.on_release(0xffeb);
        assert!(repeat.next_deadline().is_some());

        // Releasing the active keysym cancels repeat.
        repeat.on_release(0x0061);
        assert_eq!(repeat.next_deadline(), None);

        // Shift+A -> release Shift (stays armed) -> release 'a' (cancels despite keysym change).
        let shift_mods = KeyModifiers { shift: true, ..no_mods };
        repeat.on_press(0xffe1, "", shift_mods, t0);
        repeat.on_press(0x0041, "A", shift_mods, t0);
        assert_eq!(repeat.next_deadline(), Some(t0 + Duration::from_millis(400)));
        repeat.on_release(0xffe1);
        assert!(repeat.next_deadline().is_some());
        repeat.on_release(0x0061);
        assert_eq!(repeat.next_deadline(), None);

        // Pressing a non-repeatable non-modifier key (e.g. Tab) cancels any active repeat.
        repeat.on_press(0x0061, "a", no_mods, t0);
        assert!(repeat.next_deadline().is_some());
        repeat.on_press(0xff09, "", no_mods, t0);
        assert_eq!(repeat.next_deadline(), None);

        // RepeatInfo updates rate/delay, avoids stall bursts, and disables repeat when rate <= 0.
        repeat.update_info(50, 250);
        repeat.on_press(0xff08, "", no_mods, t0);
        assert_eq!(repeat.next_deadline(), Some(t0 + Duration::from_millis(250)));
        assert_eq!(
            repeat.poll_due(t0 + Duration::from_millis(250)),
            Some((0xff08, String::new(), no_mods))
        );
        assert_eq!(repeat.next_deadline(), Some(t0 + Duration::from_millis(270)));
        assert_eq!(
            repeat.poll_due(t0 + Duration::from_millis(500)),
            Some((0xff08, String::new(), no_mods))
        );
        assert_eq!(repeat.next_deadline(), Some(t0 + Duration::from_millis(520)));

        repeat.clear();
        assert_eq!(repeat.next_deadline(), None);

        repeat.update_info(0, 250);
        repeat.on_press(0x0061, "a", no_mods, t0);
        assert_eq!(repeat.next_deadline(), None);
    }

    #[test]
    fn launcher_toggle_transitions_between_open_switch_and_close() {
        assert_eq!(
            decide_launcher_toggle(None, false, LauncherMode::All),
            LauncherToggleAction::Open(LauncherMode::All)
        );
        assert_eq!(
            decide_launcher_toggle(Some(LauncherMode::Apps), true, LauncherMode::Apps),
            LauncherToggleAction::Open(LauncherMode::Apps)
        );
        assert_eq!(
            decide_launcher_toggle(Some(LauncherMode::Apps), false, LauncherMode::Apps),
            LauncherToggleAction::Close
        );
        assert_eq!(
            decide_launcher_toggle(Some(LauncherMode::Apps), false, LauncherMode::Windows),
            LauncherToggleAction::SwitchMode(LauncherMode::Windows)
        );
    }

    #[test]
    fn launcher_reload_updates_layout_and_visible_cap() {
        use tema_shell::config::LauncherLayout;

        let mut state =
            LauncherState::new(LauncherMode::All, layout_visible_cap(LauncherLayout::Palette, 20));
        assert_eq!(state.layout, LauncherLayout::Palette);
        assert_eq!(state.visible_rows, 6);
        assert_eq!(launcher_logical_size(state.layout), (620, 480));

        let cases = [
            (LauncherLayout::Split, 20, 7, (760, 440)),
            (LauncherLayout::Bento, 20, 8, (660, 480)),
            (LauncherLayout::Minimal, 20, 8, (480, 360)),
            (LauncherLayout::Palette, 20, 6, (620, 480)),
            (LauncherLayout::Minimal, 4, 4, (480, 360)),
            (LauncherLayout::Bento, 0, 1, (660, 480)),
        ];

        for (layout, max_results, expected_cap, expected_size) in cases {
            state.set_layout(layout, max_results);
            assert_eq!(state.layout, layout);
            assert_eq!(state.visible_rows, expected_cap);
            assert_eq!(launcher_logical_size(layout), expected_size);
            assert!(!state.actions_popover_open);
            assert!(!state.split_actions_focused);
            assert_eq!(state.action_selected, 0);
        }
    }

    #[test]
    fn build_switcher_cards_preserves_order_skips_missing_and_tracks_selected() {
        use tema_ipc::{Window, WindowSwitcherState};

        let make_win = |id: u64, app_id: &str, ws: Option<u32>, xwayland: bool| Window {
            id,
            title: format!("Title {id}"),
            app_id: app_id.to_string(),
            workspace: ws.map(|i| format!("ws-{i}")),
            output: Some("DP-1".to_string()),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: ws,
            foreign_toplevel_id: Some(format!("tl-{id}")),
            rect: None,
            xwayland,
        };

        let state = TemaState {
            windows: vec![
                make_win(10, "foot", Some(1), false),
                make_win(20, "chromium", Some(2), true),
                make_win(30, "firefox", Some(3), false),
            ],
            window_switcher: WindowSwitcherState {
                active: true,
                selected_id: Some(20),
                window_ids: vec![30, 999, 20, 10],
                output: Some("DP-1".to_string()),
            },
            ..Default::default()
        };

        let (cards, selected_idx) = build_switcher_cards(&state, &[]);
        assert_eq!(selected_idx, 1);
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].window_id, 30);
        assert!(!cards[0].selected);
        assert_eq!(cards[1].window_id, 20);
        assert!(cards[1].selected);
        assert!(cards[1].xwayland);
        assert_eq!(cards[1].workspace_index, Some(2));
        assert_eq!(cards[1].icon_key.as_deref(), Some("chromium"));
        assert_eq!(cards[2].window_id, 10);
        assert!(!cards[2].selected);

        let mut missing_selected = state;
        missing_selected.window_switcher.selected_id = Some(999);
        let (cards, fallback_idx) = build_switcher_cards(&missing_selected, &[]);
        assert_eq!(fallback_idx, 0);
        assert!(cards.iter().all(|c| !c.selected));
    }

    #[test]
    fn config_error_banner_dismiss_reopens_on_different_errors() {
        assert!(!should_show_config_error_banner(&[], None));

        let err_a = vec!["line 1: unknown key `foo`".to_string()];
        assert!(should_show_config_error_banner(&err_a, None));
        assert!(!should_show_config_error_banner(&err_a, Some(&err_a)));

        let err_b = vec!["line 2: unknown key `bar`".to_string()];
        assert!(should_show_config_error_banner(&err_b, Some(&err_a)));

        assert!(!should_show_config_error_banner(&[], Some(&err_a)));
    }

    #[test]
    fn build_lock_notifications_reply_redacts_private_and_falls_back_when_history_disabled() {
        use tema_shell::notifications::Urgency;

        let t0 = Instant::now();
        let mut state = NotificationState::default();
        for (idx, (app, summary, body, urgency, offset_secs)) in [
            ("Mail", "First", "Secret body 1", Urgency::Low, 100u64),
            ("Chat", "Second", "   ", Urgency::Normal, 40),
            ("Calendar", "Third", "Meeting at 3pm", Urgency::Normal, 20),
            ("System", "Fourth", "Update ready", Urgency::Critical, 5),
        ]
        .into_iter()
        .enumerate()
        {
            let created_at = t0 + Duration::from_secs(120 - offset_secs);
            state.push_or_replace(
                0,
                app.into(),
                summary.into(),
                body.into(),
                urgency,
                false,
                vec![],
                None,
                -1,
                created_at,
            );
            assert_eq!(state.active.len(), idx + 1);
        }
        let now = t0 + Duration::from_secs(120);

        // Off mode returns empty regardless of history.
        assert_eq!(
            build_lock_notifications_reply(LockScreenNotificationMode::Off, &state, now),
            CtlReply::LockNotifications {
                mode: "off".to_string(),
                total_count: 0,
                items: Vec::new(),
            }
        );

        // Private mode strips body to None, preserves newest-first order and caps at 3.
        assert_eq!(
            build_lock_notifications_reply(LockScreenNotificationMode::Private, &state, now),
            CtlReply::LockNotifications {
                mode: "private".to_string(),
                total_count: 4,
                items: vec![
                    LockNotificationItem {
                        app_name: "System".to_string(),
                        summary: "Fourth".to_string(),
                        body: None,
                        urgency: Urgency::Critical as u8,
                        age_secs: 5,
                    },
                    LockNotificationItem {
                        app_name: "Calendar".to_string(),
                        summary: "Third".to_string(),
                        body: None,
                        urgency: Urgency::Normal as u8,
                        age_secs: 20,
                    },
                    LockNotificationItem {
                        app_name: "Chat".to_string(),
                        summary: "Second".to_string(),
                        body: None,
                        urgency: Urgency::Normal as u8,
                        age_secs: 40,
                    },
                ],
            }
        );

        // Full mode includes non-empty bodies and treats whitespace-only body as None.
        assert_eq!(
            build_lock_notifications_reply(LockScreenNotificationMode::Full, &state, now),
            CtlReply::LockNotifications {
                mode: "full".to_string(),
                total_count: 4,
                items: vec![
                    LockNotificationItem {
                        app_name: "System".to_string(),
                        summary: "Fourth".to_string(),
                        body: Some("Update ready".to_string()),
                        urgency: Urgency::Critical as u8,
                        age_secs: 5,
                    },
                    LockNotificationItem {
                        app_name: "Calendar".to_string(),
                        summary: "Third".to_string(),
                        body: Some("Meeting at 3pm".to_string()),
                        urgency: Urgency::Normal as u8,
                        age_secs: 20,
                    },
                    LockNotificationItem {
                        app_name: "Chat".to_string(),
                        summary: "Second".to_string(),
                        body: None,
                        urgency: Urgency::Normal as u8,
                        age_secs: 40,
                    },
                ],
            }
        );

        // When history_limit == 0, history is cleared and fallback reads from active (newest-first).
        let mut no_hist_cfg = NotificationsConfig::default();
        no_hist_cfg.history_limit = 0;
        let _ = state.set_policy(NotificationPolicy::from(&no_hist_cfg));
        assert!(state.history.is_empty());

        let reply = build_lock_notifications_reply(LockScreenNotificationMode::Full, &state, now);
        assert_eq!(
            reply,
            CtlReply::LockNotifications {
                mode: "full".to_string(),
                total_count: 4,
                items: vec![
                    LockNotificationItem {
                        app_name: "System".to_string(),
                        summary: "Fourth".to_string(),
                        body: Some("Update ready".to_string()),
                        urgency: Urgency::Critical as u8,
                        age_secs: 5,
                    },
                    LockNotificationItem {
                        app_name: "Calendar".to_string(),
                        summary: "Third".to_string(),
                        body: Some("Meeting at 3pm".to_string()),
                        urgency: Urgency::Normal as u8,
                        age_secs: 20,
                    },
                    LockNotificationItem {
                        app_name: "Chat".to_string(),
                        summary: "Second".to_string(),
                        body: None,
                        urgency: Urgency::Normal as u8,
                        age_secs: 40,
                    },
                ],
            }
        );
    }

    #[test]
    fn monitor_hotplug_helpers_filter_virtual_and_prefer_internal_connector() {
        let make_output = |name: &str, make: &str, model: &str, enabled: bool| tema_ipc::Output {
            name: name.to_string(),
            make: make.to_string(),
            model: model.to_string(),
            description: format!("{make} {model}"),
            enabled,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale: 1.0,
            active_workspace: None,
            powered: true,
            modes: Vec::new(),
            mirror_of: None,
        };

        let physical_edp = make_output("eDP-1", "BOE", "Panel", true);
        let physical_dp = make_output("DP-1", "Dell", "U2723QE", true);
        let physical_hdmi = make_output("HDMI-A-1", "LG", "27GN950", true);
        let virtual_out = make_output("VIRTUAL-1", "tema", "virtual", true);
        let tema_non_virtual = make_output("DP-2", "tema", "custom", true);

        assert!(is_physical_output(&physical_edp));
        assert!(is_physical_output(&tema_non_virtual));
        assert!(!is_physical_output(&virtual_out));

        assert!(is_internal_connector("eDP-1"));
        assert!(is_internal_connector("edp-2"));
        assert!(is_internal_connector("LVDS-1"));
        assert!(is_internal_connector("lvds-0"));
        assert!(is_internal_connector("DSI-1"));
        assert!(is_internal_connector("dsi-2"));
        assert!(!is_internal_connector("DP-1"));
        assert!(!is_internal_connector("HDMI-A-1"));
        assert!(!is_internal_connector("VIRTUAL-1"));
        assert!(!is_internal_connector("eDP"));

        let outputs = vec![
            virtual_out.clone(),
            physical_dp.clone(),
            physical_edp.clone(),
            physical_hdmi.clone(),
        ];
        assert_eq!(
            pick_primary_or_internal_output(&outputs, "HDMI-A-1"),
            Some("eDP-1".to_string())
        );
        assert_eq!(pick_primary_or_internal_output(&outputs, "eDP-1"), Some("DP-1".to_string()));

        let disabled_edp = make_output("eDP-1", "BOE", "Panel", false);
        let outputs_disabled_edp =
            vec![virtual_out.clone(), disabled_edp, physical_dp, physical_hdmi.clone()];
        assert_eq!(
            pick_primary_or_internal_output(&outputs_disabled_edp, "HDMI-A-1"),
            Some("DP-1".to_string())
        );

        let only_virtual_and_excluded = vec![virtual_out, physical_hdmi];
        assert_eq!(pick_primary_or_internal_output(&only_virtual_and_excluded, "HDMI-A-1"), None);
    }

    #[test]
    fn bluetooth_gamepad_helper_matches_input_gaming_icon() {
        let mut dev = BluetoothDevice {
            object_path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".to_string(),
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "DualSense Wireless Controller".to_string(),
            icon: Some("input-gaming".to_string()),
            paired: true,
            trusted: true,
            connected: true,
            battery_pct: Some(85),
        };
        assert!(is_bluetooth_gamepad(&dev));

        dev.icon = Some("audio-headphones".to_string());
        assert!(!is_bluetooth_gamepad(&dev));

        dev.icon = None;
        assert!(!is_bluetooth_gamepad(&dev));

        let batteries = vec![
            PeripheralBattery { model: "".to_string(), percentage: 50 },
            PeripheralBattery {
                model: "DualSense Wireless Controller".to_string(),
                percentage: 85,
            },
        ];
        assert_eq!(lookup_gaming_battery("", &batteries), None);
        assert_eq!(lookup_gaming_battery("   ", &batteries), None);
        assert_eq!(lookup_gaming_battery("dualsense", &batteries), Some(85));
        assert_eq!(
            lookup_gaming_battery("Sony DualSense Wireless Controller", &batteries),
            Some(85)
        );
        assert_eq!(lookup_gaming_battery("Xbox Wireless Controller", &batteries), None);
        assert_eq!(
            format_gamepad_toast_body("DualSense Wireless Controller", Some(85)),
            "DualSense Wireless Controller — 85%"
        );
        assert_eq!(
            format_gamepad_toast_body("Xbox Wireless Controller", None),
            "Xbox Wireless Controller"
        );
    }
}
