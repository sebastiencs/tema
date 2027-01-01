use std::{
    env,
    ffi::OsString,
    io::Write,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
};

use tema_dbus::{
    blocking::BlockingClient,
    wire::{Message, Value},
};

use tema_shell::{
    about::SystemAboutInfo,
    audio::{AudioBackend, AudioCommand, AudioState},
    autostart::{self, current_desktops, system_autostart_dirs, user_autostart_dir},
    bluetooth::{BluetoothCommand, BluetoothPairingKind},
    config::{
        self, ConfigWatcher, GeoCoord, NotificationAppMode, NotificationAppRule, ShellConfig,
        TextRenderingMode, WallpaperMode,
    },
    ctl::{default_ctl_socket_path, send_ctl_request, CtlReply, CtlRequest},
    dbus::{
        validate_firewall_port, DbusRuntime, DbusSnapshot, FingerprintCommand, FirewallCommand,
        FirmwareCommand, FirmwareState, LocaleCommand, LocaleState, PermissionCommand,
        SharingCommand,
    },
    ddc::{
        external_output_label, is_external_physical_output, DdcRuntime, DdcSnapshot,
        ExternalOutputHint,
    },
    ipc::TemaIpcClient,
    launcher::desktop,
    network::{validate_wpa_psk, NetworkCommand, VpnConnectionState},
    printers::PrinterCommand,
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, SwapchainError,
        TextEngine, INITIAL_ATLAS_SIZE,
    },
    settings::{
        default_apps,
        kdl_edit::{
            default_tema_config_path, edit_compositor_config_file, edit_shell_config_file,
            edit_unified_shell_config_file, read_compositor_settings, CompositorSettings,
            CompositorSettingsPatch, OutputScaleSetting, ShellSettingsPatch,
        },
    },
    system::SystemCommand,
    ui::{
        settings::{find_bar_clock_format, output_logical_size, DesktopUiData, LocaleCategory},
        CompositorUiData, SettingsAction, SettingsKeyOutcome, SettingsPage, SettingsSlider,
        SettingsStatus, SettingsView,
    },
    vpn::{
        MullvadConnectionState, TailscaleBackendState, VpnCommand, VpnServicesState,
        WarpConnectionState,
    },
    wayland::{
        client::{ShellEvent, WaylandClient, XdgToplevelIds},
        proto::{wl_pointer, wp_cursor_shape_device_v1, DRM_FORMAT_ARGB8888},
        shm::ShmBuffer,
    },
    weather::{search_locations_blocking, GeoSearchResult},
};

const DEFAULT_WINDOW_WIDTH: u32 = 920;
const DEFAULT_WINDOW_HEIGHT: u32 = 640;
const MIN_WINDOW_WIDTH: u32 = 720;
const MIN_WINDOW_HEIGHT: u32 = 480;
const WINDOW_TITLE: &str = "Tema Settings";
const WINDOW_APP_ID: &str = "tema-settings";

static RUNNING: AtomicBool = AtomicBool::new(true);
static SIGNAL_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

fn create_nonblocking_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!("pipe2 wakeup: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn drain_pipe(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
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

fn signal_pipe(fd: &OwnedFd) {
    let byte = [1u8; 1];
    loop {
        let n = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

extern "C" fn handle_signal(_: libc::c_int) {
    RUNNING.store(false, Ordering::SeqCst);
    let fd = SIGNAL_PIPE_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = [1u8; 1];
        loop {
            let n = unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
            if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
    }
}

fn install_signal_handlers(sig_write_fd: BorrowedFd<'_>) -> Result<(), String> {
    SIGNAL_PIPE_WRITE_FD.store(sig_write_fd.as_raw_fd(), Ordering::Release);
    let action =
        SigAction::new(SigHandler::Handler(handle_signal), SaFlags::empty(), SigSet::empty());
    unsafe {
        if let Err(err) = sigaction(Signal::SIGINT, &action) {
            SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::Release);
            return Err(format!("sigaction SIGINT: {err}"));
        }
        if let Err(err) = sigaction(Signal::SIGTERM, &action) {
            SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::Release);
            return Err(format!("sigaction SIGTERM: {err}"));
        }
    }
    Ok(())
}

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
    config_path: PathBuf,
    tema_config_path: PathBuf,
    initial_page: Option<SettingsPage>,
    show_help: bool,
}

fn parse_cli_args_from<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut config_path = None;
    let mut tema_config_path = None;
    let mut initial_page = None;
    let mut show_help = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else if arg == "--tema-config" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path after --tema-config".to_string())?;
            tema_config_path = Some(PathBuf::from(path));
        } else if arg == "--page" {
            let raw = iter
                .next()
                .ok_or_else(|| "missing page name after --page".to_string())?;
            let name = raw.to_string_lossy();
            let page = SettingsPage::from_cli_name(&name)
                .ok_or_else(|| format!("unknown settings page: {name}"))?;
            initial_page = Some(page);
        } else if arg == "--help" || arg == "-h" {
            show_help = true;
        } else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        }
    }

    Ok(CliOptions {
        config_path: config_path.unwrap_or_else(config::default_config_path),
        tema_config_path: tema_config_path.unwrap_or_else(default_tema_config_path),
        initial_page,
        show_help,
    })
}

fn print_usage() {
    println!(
        "Usage: tema-settings [--config <path>] [--tema-config <path>] [--page <NAME>] [-h|--help]\n\
         \n\
         Options:\n\
               --config <path>       Path to tema-shell KDL config file\n\
               --tema-config <path>  Path to tema compositor KDL config file\n\
               --page <NAME>         Initial settings page (e.g. displays, wifi, sound)\n\
           -h, --help                Show this help message"
    );
}

struct GpuState {
    _gbm: Rc<GbmAllocator>,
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
    let mut text = TextEngine::with_config(primary_font, INITIAL_ATLAS_SIZE);
    text.set_text_rendering(text_rendering);

    log::info!("initialized GLES3 GPU renderer via GBM + zwp_linux_dmabuf_v1");
    Some(GpuState { _gbm: gbm, renderer, text })
}

struct WindowState {
    configured: bool,
    pending_serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    scale_120: u32,
    dirty: bool,
    layout_dirty: bool,
    frame_pending: bool,
    view: SettingsView,
    status: SettingsStatus,
    pointer_pos: Option<(f64, f64)>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    dragging_slider: Option<SettingsSlider>,
    shm_buffers: Vec<ShmBuffer>,
    // `targets` must be declared before `swapchain` so EGLImage targets drop before GBM BOs.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
}

impl WindowState {
    fn new() -> Self {
        let swapchain = DmabufSwapchain::new();
        let swapchain_generation = swapchain.generation();
        Self {
            configured: false,
            pending_serial: None,
            logical_w: DEFAULT_WINDOW_WIDTH,
            logical_h: DEFAULT_WINDOW_HEIGHT,
            scale_120: 120,
            dirty: false,
            layout_dirty: true,
            frame_pending: false,
            view: SettingsView::new(),
            status: SettingsStatus::default(),
            pointer_pos: None,
            pointer_enter_serial: None,
            last_cursor_shape: None,
            dragging_slider: None,
            shm_buffers: Vec::new(),
            targets: Vec::new(),
            swapchain,
            swapchain_generation,
        }
    }
}

fn settings_cursor_shape(view: &SettingsView, phys_x: f32, phys_y: f32) -> u32 {
    if view.is_dragging_scrollbar() {
        wp_cursor_shape_device_v1::SHAPE_GRABBING
    } else if view.is_over_text_input(phys_x, phys_y) {
        wp_cursor_shape_device_v1::SHAPE_TEXT
    } else if view.is_over_interactive(phys_x, phys_y) {
        wp_cursor_shape_device_v1::SHAPE_POINTER
    } else {
        wp_cursor_shape_device_v1::SHAPE_DEFAULT
    }
}

fn update_settings_cursor_shape(
    client: &mut WaylandClient,
    window: &mut WindowState,
    phys_x: f32,
    phys_y: f32,
) {
    if let Some(serial) = window.pointer_enter_serial {
        let shape = settings_cursor_shape(&window.view, phys_x, phys_y);
        if window.last_cursor_shape != Some(shape) {
            client.set_cursor_shape(serial, shape);
            window.last_cursor_shape = Some(shape);
        }
    }
}

fn resolve_configured_size(width: u32, height: u32, current_w: u32, current_h: u32) -> (u32, u32) {
    (
        if width == 0 { current_w.max(MIN_WINDOW_WIDTH) } else { width.max(MIN_WINDOW_WIDTH) },
        if height == 0 { current_h.max(MIN_WINDOW_HEIGHT) } else { height.max(MIN_WINDOW_HEIGHT) },
    )
}

fn effective_scale(has_viewport: bool, scale_120: u32) -> f32 {
    if has_viewport {
        scale_120.max(1) as f32 / 120.0
    } else {
        1.0
    }
}

fn physical_size(has_viewport: bool, logical_w: u32, logical_h: u32, scale_120: u32) -> (u32, u32) {
    if has_viewport {
        let w =
            ((u64::from(logical_w.max(1)) * u64::from(scale_120.max(1)) + 60) / 120).max(1) as u32;
        let h =
            ((u64::from(logical_h.max(1)) * u64::from(scale_120.max(1)) + 60) / 120).max(1) as u32;
        (w, h)
    } else {
        (logical_w.max(1), logical_h.max(1))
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
            log::debug!("swapchain exhausted for xdg surface={surface_id}, skipping frame");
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

fn is_unified_config_path(shell_path: &Path, tema_path: &Path) -> bool {
    shell_path == tema_path || shell_path == config::default_config_path()
}

fn apply_shell_action(
    action: SettingsAction,
    config: &mut ShellConfig,
    config_path: &Path,
    unified: bool,
    status: &mut SettingsStatus,
) -> bool {
    let patch = match action {
        SettingsAction::SetThemePreset(preset) => {
            if config.theme.preset == preset {
                return false;
            }
            ShellSettingsPatch { theme_preset: Some(preset), ..Default::default() }
        }
        SettingsAction::ResetWallpaperDefault => {
            if config.wallpaper == WallpaperMode::for_preset(config.theme.preset) {
                return false;
            }
            ShellSettingsPatch { wallpaper: Some(None), ..Default::default() }
        }
        SettingsAction::SetAnimationStyle(style) => {
            if config.animations.style == style {
                return false;
            }
            ShellSettingsPatch { animations_style: Some(style), ..Default::default() }
        }
        SettingsAction::SetBarPosition(position) => {
            if config.bar.position == position {
                return false;
            }
            ShellSettingsPatch { bar_position: Some(position), ..Default::default() }
        }
        SettingsAction::SetBarWorkspacesPosition(pos) => {
            if config.bar.workspaces_position() == pos {
                return false;
            }
            ShellSettingsPatch { bar_workspaces_position: Some(pos), ..Default::default() }
        }
        SettingsAction::SetBarHeight(height) => {
            if config.bar.height == height {
                return false;
            }
            ShellSettingsPatch { bar_height: Some(height), ..Default::default() }
        }
        SettingsAction::SetBarRadius(radius) => {
            if config.bar.radius == radius {
                return false;
            }
            ShellSettingsPatch { bar_radius: Some(radius), ..Default::default() }
        }
        SettingsAction::SetBarClockFormat(fmt) => {
            if find_bar_clock_format(&config.bar).unwrap_or("%H:%M") == fmt {
                return false;
            }
            ShellSettingsPatch { bar_clock_format: Some(fmt), ..Default::default() }
        }
        SettingsAction::SetWeatherEnabled(enabled) => {
            if config.weather.enabled == enabled {
                return false;
            }
            ShellSettingsPatch { weather_enabled: Some(enabled), ..Default::default() }
        }
        SettingsAction::SetWeatherShowInBar(show_in_bar) => {
            if config.weather.show_in_bar == show_in_bar {
                return false;
            }
            ShellSettingsPatch { weather_show_in_bar: Some(show_in_bar), ..Default::default() }
        }
        SettingsAction::SetWeatherAutoLocation(auto_location) => {
            if config.weather.auto_location == auto_location {
                return false;
            }
            ShellSettingsPatch {
                weather_auto_location: Some(auto_location),
                ..Default::default()
            }
        }
        SettingsAction::SetWeatherTempUnit(unit) => {
            if config.weather.temperature_unit == unit {
                return false;
            }
            ShellSettingsPatch { weather_temperature_unit: Some(unit), ..Default::default() }
        }
        SettingsAction::SetWeatherWindUnit(unit) => {
            if config.weather.wind_unit == unit {
                return false;
            }
            ShellSettingsPatch { weather_wind_unit: Some(unit), ..Default::default() }
        }
        SettingsAction::SelectWeatherLocation { name, lat_e4, lon_e4 } => {
            let coord = GeoCoord {
                lat_e4: lat_e4.clamp(-900_000, 900_000),
                lon_e4: lon_e4.clamp(-1_800_000, 1_800_000),
            };
            let trimmed = name.trim().to_string();
            let loc_name = (!trimmed.is_empty()).then_some(trimmed);
            if config.weather.location == Some(coord)
                && config.weather.location_name == loc_name
                && config.weather.enabled
            {
                return false;
            }
            ShellSettingsPatch {
                weather_enabled: Some(true),
                weather_location: Some(Some(coord)),
                weather_location_name: Some(loc_name),
                ..Default::default()
            }
        }
        SettingsAction::ClearWeatherLocation => {
            if config.weather.location.is_none() && config.weather.location_name.is_none() {
                return false;
            }
            ShellSettingsPatch {
                weather_location: Some(None),
                weather_location_name: Some(None),
                ..Default::default()
            }
        }
        SettingsAction::SetLauncherLayout(layout) => {
            if config.launcher.layout == layout {
                return false;
            }
            ShellSettingsPatch { launcher_layout: Some(layout), ..Default::default() }
        }
        SettingsAction::SetLauncherMaxResults(max_results) => {
            if config.launcher.max_results == max_results {
                return false;
            }
            ShellSettingsPatch {
                launcher_max_results: Some(max_results),
                ..Default::default()
            }
        }
        SettingsAction::SetLauncherShowActions(show_actions) => {
            if config.launcher.show_actions == show_actions {
                return false;
            }
            ShellSettingsPatch {
                launcher_show_actions: Some(show_actions),
                ..Default::default()
            }
        }
        SettingsAction::SetLauncherTerminal(terminal) => {
            let normalized = terminal.as_deref().map(str::trim).map(str::to_string);
            if config.launcher.terminal == normalized {
                return false;
            }
            ShellSettingsPatch { launcher_terminal: Some(normalized), ..Default::default() }
        }
        SettingsAction::SetSwitcherStyle(style) => {
            if config.switcher.style == style {
                return false;
            }
            ShellSettingsPatch { switcher_style: Some(style), ..Default::default() }
        }
        SettingsAction::SetSwitcherAnimation(animation) => {
            if config.switcher.animation == animation {
                return false;
            }
            ShellSettingsPatch { switcher_animation: Some(animation), ..Default::default() }
        }
        SettingsAction::SetSwitcherCardWidth(card_width) => {
            if config.switcher.card_width == card_width {
                return false;
            }
            ShellSettingsPatch { switcher_card_width: Some(card_width), ..Default::default() }
        }
        SettingsAction::SetDevicesAutoMount(v) => {
            if config.devices.auto_mount == v {
                return false;
            }
            ShellSettingsPatch { devices_auto_mount: Some(v), ..Default::default() }
        }
        SettingsAction::SetDevicesAutoOpen(v) => {
            if config.devices.auto_open == v {
                return false;
            }
            ShellSettingsPatch { devices_auto_open: Some(v), ..Default::default() }
        }
        SettingsAction::SetDevicesNotifyStorage(v) => {
            if config.devices.notify_storage == v {
                return false;
            }
            ShellSettingsPatch { devices_notify_storage: Some(v), ..Default::default() }
        }
        SettingsAction::SetDevicesNotifyMonitors(v) => {
            if config.devices.notify_monitors == v {
                return false;
            }
            ShellSettingsPatch { devices_notify_monitors: Some(v), ..Default::default() }
        }
        SettingsAction::SetDevicesNotifyUsbAudio(v) => {
            if config.devices.notify_usb_audio == v {
                return false;
            }
            ShellSettingsPatch { devices_notify_usb_audio: Some(v), ..Default::default() }
        }
        SettingsAction::SetDevicesAutoSwitchUsbAudio(v) => {
            if config.devices.auto_switch_usb_audio == v {
                return false;
            }
            ShellSettingsPatch { devices_auto_switch_usb_audio: Some(v), ..Default::default() }
        }
        SettingsAction::SetDevicesNotifyMtp(v) => {
            if config.devices.notify_mtp == v {
                return false;
            }
            ShellSettingsPatch { devices_notify_mtp: Some(v), ..Default::default() }
        }
        SettingsAction::SetDevicesNotifyGamepads(v) => {
            if config.devices.notify_gamepads == v {
                return false;
            }
            ShellSettingsPatch { devices_notify_gamepads: Some(v), ..Default::default() }
        }
        SettingsAction::SetNotificationsEnabled(enabled) => {
            if config.notifications.enabled == enabled {
                return false;
            }
            ShellSettingsPatch { notifications_enabled: Some(enabled), ..Default::default() }
        }
        SettingsAction::SetNotificationsPosition(position) => {
            if config.notifications.position == position {
                return false;
            }
            ShellSettingsPatch { notifications_position: Some(position), ..Default::default() }
        }
        SettingsAction::SetNotificationsMonitor(monitor) => {
            if config.notifications.monitor == monitor {
                return false;
            }
            ShellSettingsPatch { notifications_monitor: Some(monitor), ..Default::default() }
        }
        SettingsAction::SetNotificationsWidth(width) => {
            if config.notifications.width == width {
                return false;
            }
            ShellSettingsPatch { notifications_width: Some(width), ..Default::default() }
        }
        SettingsAction::SetNotificationsMaxVisible(max_visible) => {
            if config.notifications.max_visible == max_visible {
                return false;
            }
            ShellSettingsPatch {
                notifications_max_visible: Some(max_visible),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsHistoryLimit(history_limit) => {
            if config.notifications.history_limit == history_limit {
                return false;
            }
            ShellSettingsPatch {
                notifications_history_limit: Some(history_limit),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsTimeoutLowMs(timeout_low_ms) => {
            if config.notifications.timeout_low_ms == timeout_low_ms {
                return false;
            }
            ShellSettingsPatch {
                notifications_timeout_low_ms: Some(timeout_low_ms),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsTimeoutNormalMs(timeout_normal_ms) => {
            if config.notifications.timeout_normal_ms == timeout_normal_ms {
                return false;
            }
            ShellSettingsPatch {
                notifications_timeout_normal_ms: Some(timeout_normal_ms),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsCriticalBypassDnd(critical_bypass_dnd) => {
            if config.notifications.critical_bypass_dnd == critical_bypass_dnd {
                return false;
            }
            ShellSettingsPatch {
                notifications_critical_bypass_dnd: Some(critical_bypass_dnd),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsSilenceInFullscreen(silence_in_fullscreen) => {
            if config.notifications.silence_in_fullscreen == silence_in_fullscreen {
                return false;
            }
            ShellSettingsPatch {
                notifications_silence_in_fullscreen: Some(silence_in_fullscreen),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsShowCountdown(show_countdown) => {
            if config.notifications.show_countdown == show_countdown {
                return false;
            }
            ShellSettingsPatch {
                notifications_show_countdown: Some(show_countdown),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsHideBody(hide_body) => {
            if config.notifications.hide_body == hide_body {
                return false;
            }
            ShellSettingsPatch {
                notifications_hide_body: Some(hide_body),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsLockScreen(mode) => {
            if config.notifications.lock_screen == mode {
                return false;
            }
            ShellSettingsPatch { notifications_lock_screen: Some(mode), ..Default::default() }
        }
        SettingsAction::SetNotificationsPauseOnHover(pause_on_hover) => {
            if config.notifications.pause_on_hover == pause_on_hover {
                return false;
            }
            ShellSettingsPatch {
                notifications_pause_on_hover: Some(pause_on_hover),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsSoundEnabled(sound_enabled) => {
            if config.notifications.sound_enabled == sound_enabled {
                return false;
            }
            ShellSettingsPatch {
                notifications_sound_enabled: Some(sound_enabled),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsSoundPreset(sound_preset) => {
            if config.notifications.sound_preset == sound_preset {
                return false;
            }
            ShellSettingsPatch {
                notifications_sound_preset: Some(sound_preset),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsSoundFile(sound_file) => {
            let normalized = sound_file
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let current = config
                .notifications
                .sound_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            if current == normalized {
                return false;
            }
            ShellSettingsPatch {
                notifications_sound_file: Some(normalized),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationsSoundVolume(sound_volume) => {
            if config.notifications.sound_volume == sound_volume {
                return false;
            }
            ShellSettingsPatch {
                notifications_sound_volume: Some(sound_volume),
                ..Default::default()
            }
        }
        SettingsAction::SetNotificationAppRule(rule) => {
            if config.notifications.app_rules.iter().any(|r| r == &rule) {
                return false;
            }
            ShellSettingsPatch {
                notifications_app_rule_upsert: Some(rule),
                ..Default::default()
            }
        }
        SettingsAction::RemoveNotificationAppRule(name) => {
            if !config
                .notifications
                .app_rules
                .iter()
                .any(|r| r.app_name.eq_ignore_ascii_case(name.trim()))
            {
                return false;
            }
            ShellSettingsPatch {
                notifications_app_rule_remove: Some(name),
                ..Default::default()
            }
        }
        SettingsAction::SetClipboardClearOnLock(enabled) => {
            if config.clipboard.clear_on_lock == enabled {
                return false;
            }
            ShellSettingsPatch { clipboard_clear_on_lock: Some(enabled), ..Default::default() }
        }
        SettingsAction::SetPowerLidCloseAc(action) => {
            if config.power.lid_close_ac == action {
                return false;
            }
            ShellSettingsPatch { power_lid_close_ac: Some(action), ..Default::default() }
        }
        SettingsAction::SetPowerLidCloseBattery(action) => {
            if config.power.lid_close_battery == action {
                return false;
            }
            ShellSettingsPatch { power_lid_close_battery: Some(action), ..Default::default() }
        }
        SettingsAction::SetPowerIgnoreLidWhenDocked(ignore) => {
            if config.power.ignore_lid_when_docked == ignore {
                return false;
            }
            ShellSettingsPatch {
                power_ignore_lid_when_docked: Some(ignore),
                ..Default::default()
            }
        }
        SettingsAction::SetPowerLockBeforeSuspend(lock) => {
            if config.power.lock_before_suspend == lock {
                return false;
            }
            ShellSettingsPatch { power_lock_before_suspend: Some(lock), ..Default::default() }
        }
        SettingsAction::SetPowerLowBatteryPct(pct) => {
            if config.power.low_battery_percent == pct {
                return false;
            }
            ShellSettingsPatch { power_low_battery_percent: Some(pct), ..Default::default() }
        }
        SettingsAction::SetPowerCriticalBatteryPct(pct) => {
            if config.power.critical_battery_percent == pct {
                return false;
            }
            ShellSettingsPatch {
                power_critical_battery_percent: Some(pct),
                ..Default::default()
            }
        }
        SettingsAction::SetPowerCriticalActionPct(pct) => {
            if config.power.critical_action_percent == pct {
                return false;
            }
            ShellSettingsPatch {
                power_critical_action_percent: Some(pct),
                ..Default::default()
            }
        }
        SettingsAction::SetPowerCriticalBatteryAction(action) => {
            if config.power.critical_battery_action == action {
                return false;
            }
            ShellSettingsPatch {
                power_critical_battery_action: Some(action),
                ..Default::default()
            }
        }
        SettingsAction::SelectPage(_)
        | SettingsAction::CloseWindow
        | SettingsAction::DragWindow
        | SettingsAction::SetOuterGap(_)
        | SettingsAction::SetInnerGap(_)
        | SettingsAction::SetVrr(_)
        | SettingsAction::SetOutputScale(_, _)
        | SettingsAction::SelectDisplayOutput(_)
        | SettingsAction::SetOutputMode(_, _)
        | SettingsAction::SetOutputPosition(_, _, _)
        | SettingsAction::AlignOutputsSideBySide
        | SettingsAction::SetOutputEnabled(_, _)
        | SettingsAction::KeepDisplayChanges
        | SettingsAction::RevertDisplayChanges
        | SettingsAction::SetNightLightEnabled(_)
        | SettingsAction::SetNightLightTemperature(_)
        | SettingsAction::SetNightLightBrightness(_)
        | SettingsAction::SetTouchpadTap(_)
        | SettingsAction::SetTouchpadNaturalScroll(_)
        | SettingsAction::SetTouchpadDwt(_)
        | SettingsAction::SetTouchpadLeftHanded(_)
        | SettingsAction::SetTouchpadScrollMethod(_)
        | SettingsAction::SetTouchpadAccelProfile(_)
        | SettingsAction::SetTouchpadAccelSpeed(_)
        | SettingsAction::SetMouseNaturalScroll(_)
        | SettingsAction::SetMouseLeftHanded(_)
        | SettingsAction::SetMouseAccelProfile(_)
        | SettingsAction::SetMouseAccelSpeed(_)
        | SettingsAction::SetKeyboardLayout(_)
        | SettingsAction::SetKeyboardVariant(_)
        | SettingsAction::SetKeyboardOptions(_)
        | SettingsAction::SetKeyboardRepeatRate(_)
        | SettingsAction::SetKeyboardRepeatDelay(_)
        | SettingsAction::OpenShortcutCapture { .. }
        | SettingsAction::RebindShortcut { .. }
        | SettingsAction::ToggleWifi(_)
        | SettingsAction::ScanWifi
        | SettingsAction::ConnectWifi { .. }
        | SettingsAction::DisconnectWifi
        | SettingsAction::CancelWifiConnect
        | SettingsAction::DismissWifiError
        | SettingsAction::ForgetWifi(_)
        | SettingsAction::ConnectVpn(_)
        | SettingsAction::DisconnectVpn(_)
        | SettingsAction::CancelVpnConnect(_)
        | SettingsAction::ClearVpnError
        | SettingsAction::OpenImportVpnModal
        | SettingsAction::SetImportVpnKind(_)
        | SettingsAction::SubmitImportVpn
        | SettingsAction::SetVpnAutoconnect { .. }
        | SettingsAction::RequestRemoveVpn(_)
        | SettingsAction::CancelRemoveVpn
        | SettingsAction::ConfirmRemoveVpn(_)
        | SettingsAction::TailscaleSetRunning(_)
        | SettingsAction::TailscaleLogin
        | SettingsAction::OpenTailscaleAuthUrl(_)
        | SettingsAction::TailscaleSetExitNode(_)
        | SettingsAction::TailscaleSetExitNodeAllowLan(_)
        | SettingsAction::TailscaleSetCorpDns(_)
        | SettingsAction::TailscaleSetRouteAll(_)
        | SettingsAction::TailscaleSetShieldsUp(_)
        | SettingsAction::TailscaleSwitchProfile(_)
        | SettingsAction::ClearTailscaleError
        | SettingsAction::ToggleTailscalePeers
        | SettingsAction::CopyToClipboard(_)
        | SettingsAction::MullvadConnect
        | SettingsAction::MullvadDisconnect
        | SettingsAction::MullvadSetCountry(_)
        | SettingsAction::MullvadSetLockdown(_)
        | SettingsAction::MullvadSetQuantum(_)
        | SettingsAction::ClearMullvadError
        | SettingsAction::WarpConnect
        | SettingsAction::WarpDisconnect
        | SettingsAction::WarpSetMode(_)
        | SettingsAction::ClearWarpError
        | SettingsAction::SubmitWifiPassword
        | SettingsAction::CancelModal
        | SettingsAction::ToggleShowPassword
        | SettingsAction::ToggleBluetooth(_)
        | SettingsAction::ToggleBluetoothScan
        | SettingsAction::ConnectBluetooth(_)
        | SettingsAction::DisconnectBluetooth(_)
        | SettingsAction::PairBluetooth(_)
        | SettingsAction::SetBluetoothTrusted { .. }
        | SettingsAction::RemoveBluetooth(_)
        | SettingsAction::CancelBluetoothOp(_)
        | SettingsAction::SetBluetoothBlocked { .. }
        | SettingsAction::SetBluetoothDiscoverable(_)
        | SettingsAction::ClearBluetoothError
        | SettingsAction::ConfirmBluetoothPairing { .. }
        | SettingsAction::CancelBluetoothPairing(_)
        | SettingsAction::SetDefaultAudioSink(_)
        | SettingsAction::SetDefaultAudioSource(_)
        | SettingsAction::SetOutputVolume(_)
        | SettingsAction::SetInputVolume(_)
        | SettingsAction::SetAudioNodeVolume { .. }
        | SettingsAction::SetAudioNodeMute { .. }
        | SettingsAction::SetBrightnessPct(_)
        | SettingsAction::SetDdcBrightnessPct { .. }
        | SettingsAction::SetPowerProfile(_)
        | SettingsAction::SetIdleScreenBlank(_)
        | SettingsAction::SetIdleLock(_)
        | SettingsAction::SetIdleSuspend(_)
        | SettingsAction::SetDnd(_)
        | SettingsAction::SendTestNotification
        | SettingsAction::OpenAddNotificationAppModal
        | SettingsAction::SubmitAddNotificationApp
        | SettingsAction::OpenNotificationSoundFileModal
        | SettingsAction::SubmitNotificationSoundFile
        | SettingsAction::PreviewNotificationSound
        | SettingsAction::SetDefaultApp { .. }
        | SettingsAction::ToggleAutostartEntry { .. }
        | SettingsAction::RemoveAutostartEntry(_)
        | SettingsAction::AddAutostartFromApp { .. }
        | SettingsAction::OpenAddAutostartModal
        | SettingsAction::FocusAddAutostartField(_)
        | SettingsAction::SubmitAddAutostart
        | SettingsAction::SetNtp(_)
        | SettingsAction::SetTimezone(_)
        | SettingsAction::OpenWeatherLocationModal
        | SettingsAction::SearchWeatherLocation
        | SettingsAction::RefreshPrinters
        | SettingsAction::OpenAddPrinterModal
        | SettingsAction::DiscoverPrinters
        | SettingsAction::SelectDiscoveredPrinter { .. }
        | SettingsAction::FocusAddPrinterField(_)
        | SettingsAction::SubmitAddPrinter
        | SettingsAction::SetDefaultPrinter(_)
        | SettingsAction::SetPrinterEnabled { .. }
        | SettingsAction::PrintTestPage(_)
        | SettingsAction::RequestRemovePrinter(_)
        | SettingsAction::CancelRemovePrinter
        | SettingsAction::ConfirmRemovePrinter(_)
        | SettingsAction::CancelPrintJob(_)
        | SettingsAction::HoldPrintJob(_)
        | SettingsAction::ResumePrintJob(_)
        | SettingsAction::RestartPrintJob(_)
        | SettingsAction::DismissPrinterFeedback
        | SettingsAction::OpenPrinterOptions(_)
        | SettingsAction::SelectPrinterOption { .. }
        | SettingsAction::SubmitPrinterOptions
        | SettingsAction::OpenPrinterDetails(_)
        | SettingsAction::FocusPrinterDetailsField(_)
        | SettingsAction::TogglePrinterDetailsShared
        | SettingsAction::SelectPrinterDetailsPpd(_)
        | SettingsAction::SubmitPrinterDetails
        | SettingsAction::SelectAddPrinterPpd(_)
        | SettingsAction::LoadPrinterPpds
        | SettingsAction::SetLocaleLang(_)
        | SettingsAction::SetLocaleCategory { .. }
        | SettingsAction::LaunchImeConfig(_)
        | SettingsAction::SelectFingerprintFinger(_)
        | SettingsAction::StartFingerprintEnroll(_)
        | SettingsAction::CancelFingerprintEnroll
        | SettingsAction::DeleteAllFingerprints
        | SettingsAction::SetAppPermission { .. }
        | SettingsAction::SetPortalCameraDenied(_)
        | SettingsAction::RevokeScreencastTokens
        | SettingsAction::RefreshPermissions
        | SettingsAction::RefreshFirmware
        | SettingsAction::RefreshFirmwareMetadata
        | SettingsAction::InstallFirmwareUpdates
        | SettingsAction::InstallFirmwareDevice(_)
        | SettingsAction::SelectFirewallZone(_)
        | SettingsAction::SetFirewallPanicMode(_)
        | SettingsAction::ToggleFirewallService { .. }
        | SettingsAction::OpenAddFirewallPortModal(_)
        | SettingsAction::SetFirewallModalProtocol(_)
        | SettingsAction::SubmitAddFirewallPort
        | SettingsAction::RemoveFirewallPort { .. }
        | SettingsAction::RefreshFirewall
        | SettingsAction::RefreshSharing
        | SettingsAction::ToggleSharingService { .. }
        | SettingsAction::ToggleDropdown(_)
        | SettingsAction::CloseDropdown
        | SettingsAction::PickWallpaperImage
        | SettingsAction::PickWallpaperDirectory => return false,
    };

    apply_shell_patch(&patch, config, config_path, unified, status)
}

fn apply_shell_patch(
    patch: &ShellSettingsPatch,
    config: &mut ShellConfig,
    config_path: &Path,
    unified: bool,
    status: &mut SettingsStatus,
) -> bool {
    let edit_res = if unified {
        edit_unified_shell_config_file(config_path, patch)
    } else {
        edit_shell_config_file(config_path, patch)
    };
    match edit_res {
        Ok(updated) => {
            let parsed_res = if unified {
                config::load_unified_from_path(config_path).map(|(cfg, _)| cfg)
            } else {
                config::parse_kdl(&updated)
            };
            match parsed_res {
                Ok(parsed) => {
                    *config = parsed;
                    *status = SettingsStatus { message: Some("Saved".into()), is_error: false };
                    if config_path == config::default_config_path() {
                        let ctl_path = tema_shell::ctl::default_ctl_socket_path();
                        let _ = tema_shell::ctl::send_ctl_request(
                            &ctl_path,
                            &tema_shell::ctl::CtlRequest::Reload,
                        );
                    }
                }
                Err(err) => {
                    log::warn!("failed to parse updated config {}: {err}", config_path.display());
                    *status = SettingsStatus { message: Some(err.to_string()), is_error: true };
                }
            }
        }
        Err(err) => {
            log::warn!("failed to update config {}: {err}", config_path.display());
            *status = SettingsStatus { message: Some(err.to_string()), is_error: true };
        }
    }

    true
}

fn output_scale_equal(current: Option<&OutputScaleSetting>, target: OutputScaleSetting) -> bool {
    match (current, target) {
        (None | Some(OutputScaleSetting::Auto), OutputScaleSetting::Auto) => true,
        (Some(OutputScaleSetting::Factor(a)), OutputScaleSetting::Factor(b)) => {
            (a - b).abs() < 1e-3
        }
        _ => false,
    }
}

fn capture_live_display_patch(compositor: &CompositorUiData) -> CompositorSettingsPatch {
    let mut patch = CompositorSettingsPatch::default();
    for o in &compositor.outputs {
        let enabled = compositor
            .settings
            .output_enabled
            .get(&o.name)
            .copied()
            .unwrap_or(o.enabled);
        patch.output_enabled.insert(o.name.clone(), enabled);

        let pos = compositor
            .settings
            .output_positions
            .get(&o.name)
            .copied()
            .unwrap_or((o.x, o.y));
        patch.output_positions.insert(o.name.clone(), pos);

        let mode = compositor
            .settings
            .output_modes
            .get(&o.name)
            .cloned()
            .or_else(|| {
                (o.width > 0 && o.height > 0).then(|| {
                    if o.refresh_mhz > 0 {
                        format!("{}x{}@{}", o.width, o.height, (o.refresh_mhz + 500) / 1000)
                    } else {
                        format!("{}x{}", o.width, o.height)
                    }
                })
            });
        if let Some(mode) = mode {
            patch.output_modes.insert(o.name.clone(), mode);
        }

        let scale = compositor
            .settings
            .output_scales
            .get(&o.name)
            .copied()
            .unwrap_or(OutputScaleSetting::Auto);
        patch.output_scales.insert(o.name.clone(), scale);
    }
    patch
}

fn revert_pending_display_changes(
    pending_display_revert: &mut Option<(CompositorSettingsPatch, Instant)>,
    compositor_ui: &mut CompositorUiData,
    tema_config_path: &Path,
    status: &mut SettingsStatus,
    dirty: &mut bool,
) {
    let Some((prior_patch, _)) = pending_display_revert.take() else {
        return;
    };
    match edit_compositor_config_file(tema_config_path, &prior_patch) {
        Ok(_) => {
            if let Ok(reloaded) = read_compositor_settings(tema_config_path) {
                compositor_ui.settings = reloaded;
            } else {
                for (conn, mode) in prior_patch.output_modes {
                    compositor_ui.settings.output_modes.insert(conn, mode);
                }
                for (conn, pos) in prior_patch.output_positions {
                    compositor_ui.settings.output_positions.insert(conn, pos);
                }
                for (conn, enabled) in prior_patch.output_enabled {
                    compositor_ui.settings.output_enabled.insert(conn, enabled);
                }
                for (conn, scale) in prior_patch.output_scales {
                    compositor_ui.settings.output_scales.insert(conn, scale);
                }
            }
            *status = SettingsStatus {
                message: Some("Display changes reverted".into()),
                is_error: false,
            };
            compositor_ui.display_revert_secs_left = None;
        }
        Err(err) => {
            log::warn!("failed to revert compositor config {}: {err}", tema_config_path.display());
            *status = SettingsStatus { message: Some(err.to_string()), is_error: true };
            *pending_display_revert = Some((prior_patch, Instant::now() + Duration::from_secs(15)));
            compositor_ui.display_revert_secs_left = Some(15);
        }
    }
    *dirty = true;
}

fn apply_compositor_action(
    action: SettingsAction,
    compositor: &mut CompositorUiData,
    tema_config_path: &Path,
    tema_ipc: Option<&TemaIpcClient>,
    status: &mut SettingsStatus,
) -> bool {
    let mut patch = CompositorSettingsPatch::default();
    match action {
        SettingsAction::SetOuterGap(gap) => {
            if compositor.settings.outer_gap == gap {
                return false;
            }
            patch.outer_gap = Some(gap);
        }
        SettingsAction::SetInnerGap(gap) => {
            if compositor.settings.inner_gap == gap {
                return false;
            }
            patch.inner_gap = Some(gap);
        }
        SettingsAction::SetVrr(vrr) => {
            if compositor.settings.vrr == vrr {
                return false;
            }
            patch.vrr = Some(vrr);
        }
        SettingsAction::SetOutputScale(conn, scale) => {
            if output_scale_equal(compositor.settings.output_scales.get(&conn), scale) {
                return false;
            }
            patch.output_scales.insert(conn, scale);
        }
        SettingsAction::SetOutputMode(conn, mode) => {
            let trimmed = mode.trim();
            if compositor
                .settings
                .output_modes
                .get(&conn)
                .map(String::as_str)
                == Some(trimmed)
            {
                return false;
            }
            patch.output_modes.insert(conn, trimmed.to_string());
        }
        SettingsAction::SetOutputPosition(conn, x, y) => {
            if compositor.settings.output_positions.get(&conn).copied() == Some((x, y)) {
                return false;
            }
            patch.output_positions.insert(conn, (x, y));
        }
        SettingsAction::AlignOutputsSideBySide => {
            let mut cursor_x: i32 = 0;
            let mut any_changed = false;
            for o in &compositor.outputs {
                let eff_enabled = compositor
                    .settings
                    .output_enabled
                    .get(&o.name)
                    .copied()
                    .unwrap_or(o.enabled);
                if !eff_enabled {
                    continue;
                }
                let cur_pos = compositor
                    .settings
                    .output_positions
                    .get(&o.name)
                    .copied()
                    .unwrap_or((o.x, o.y));
                let next_pos = (cursor_x, 0);
                if cur_pos != next_pos {
                    any_changed = true;
                }
                patch.output_positions.insert(o.name.clone(), next_pos);
                let logical_w = output_logical_size(o).0.round().max(1.0) as i32;
                cursor_x = cursor_x.saturating_add(logical_w);
            }
            if !any_changed {
                return false;
            }
        }
        SettingsAction::SetOutputEnabled(conn, enabled) => {
            if compositor.settings.output_enabled.get(&conn).copied() == Some(enabled) {
                return false;
            }
            patch.output_enabled.insert(conn, enabled);
        }
        SettingsAction::SetNightLightEnabled(enabled) => {
            if compositor.settings.night_light_enabled == enabled {
                return false;
            }
            patch.night_light_enabled = Some(enabled);
        }
        SettingsAction::SetNightLightTemperature(temp) => {
            if compositor.settings.night_light_temperature == temp {
                return false;
            }
            patch.night_light_temperature = Some(temp);
        }
        SettingsAction::SetNightLightBrightness(brightness) => {
            if (compositor.settings.night_light_brightness - brightness).abs() < 1e-3 {
                return false;
            }
            patch.night_light_brightness = Some(brightness);
        }
        SettingsAction::SetTouchpadTap(tap) => {
            if compositor.settings.touchpad_tap == tap {
                return false;
            }
            patch.touchpad_tap = Some(tap);
        }
        SettingsAction::SetTouchpadNaturalScroll(natural_scroll) => {
            if compositor.settings.touchpad_natural_scroll == natural_scroll {
                return false;
            }
            patch.touchpad_natural_scroll = Some(natural_scroll);
        }
        SettingsAction::SetTouchpadDwt(dwt) => {
            if compositor.settings.touchpad_dwt == dwt {
                return false;
            }
            patch.touchpad_dwt = Some(dwt);
        }
        SettingsAction::SetTouchpadLeftHanded(left_handed) => {
            if compositor.settings.touchpad_left_handed == left_handed {
                return false;
            }
            patch.touchpad_left_handed = Some(left_handed);
        }
        SettingsAction::SetTouchpadScrollMethod(method) => {
            if compositor.settings.touchpad_scroll_method == method {
                return false;
            }
            patch.touchpad_scroll_method = Some(method);
        }
        SettingsAction::SetTouchpadAccelProfile(profile) => {
            if compositor.settings.touchpad_accel_profile == profile {
                return false;
            }
            patch.touchpad_accel_profile = Some(profile);
        }
        SettingsAction::SetTouchpadAccelSpeed(speed) => {
            if (compositor.settings.touchpad_accel_speed - speed).abs() < 1e-3 {
                return false;
            }
            patch.touchpad_accel_speed = Some(speed);
        }
        SettingsAction::SetMouseNaturalScroll(natural_scroll) => {
            if compositor.settings.mouse_natural_scroll == natural_scroll {
                return false;
            }
            patch.mouse_natural_scroll = Some(natural_scroll);
        }
        SettingsAction::SetMouseLeftHanded(left_handed) => {
            if compositor.settings.mouse_left_handed == left_handed {
                return false;
            }
            patch.mouse_left_handed = Some(left_handed);
        }
        SettingsAction::SetMouseAccelProfile(profile) => {
            if compositor.settings.mouse_accel_profile == profile {
                return false;
            }
            patch.mouse_accel_profile = Some(profile);
        }
        SettingsAction::SetMouseAccelSpeed(speed) => {
            if (compositor.settings.mouse_accel_speed - speed).abs() < 1e-3 {
                return false;
            }
            patch.mouse_accel_speed = Some(speed);
        }
        SettingsAction::SetIdleScreenBlank(secs) => {
            if compositor.settings.idle_screen_blank_secs == secs {
                return false;
            }
            patch.idle_screen_blank_secs = Some(secs);
        }
        SettingsAction::SetIdleLock(secs) => {
            if compositor.settings.idle_lock_secs == secs {
                return false;
            }
            patch.idle_lock_secs = Some(secs);
        }
        SettingsAction::SetIdleSuspend(secs) => {
            if compositor.settings.idle_suspend_secs == secs {
                return false;
            }
            patch.idle_suspend_secs = Some(secs);
        }
        SettingsAction::SetKeyboardLayout(layout) => {
            let trimmed = layout.trim();
            if compositor.settings.keyboard_layout == trimmed {
                return false;
            }
            patch.keyboard_layout = Some(trimmed.to_string());
        }
        SettingsAction::SetKeyboardVariant(variant) => {
            let trimmed = variant.trim();
            if compositor.settings.keyboard_variant == trimmed {
                return false;
            }
            patch.keyboard_variant = Some(trimmed.to_string());
        }
        SettingsAction::SetKeyboardOptions(options) => {
            let trimmed = options.trim();
            if compositor.settings.keyboard_options == trimmed {
                return false;
            }
            patch.keyboard_options = Some(trimmed.to_string());
        }
        SettingsAction::SetKeyboardRepeatRate(rate) => {
            if compositor.settings.keyboard_repeat_rate == rate {
                return false;
            }
            patch.keyboard_repeat_rate = Some(rate);
        }
        SettingsAction::SetKeyboardRepeatDelay(delay) => {
            if compositor.settings.keyboard_repeat_delay == delay {
                return false;
            }
            patch.keyboard_repeat_delay = Some(delay);
        }
        SettingsAction::RebindShortcut { old_combo, new_combo } => {
            let old = old_combo.trim();
            let new = new_combo.trim();
            if old == new {
                return false;
            }
            if compositor.settings.bindings.iter().any(|b| b.combo == new) {
                *status = SettingsStatus {
                    message: Some(format!("shortcut `{new}` is already bound")),
                    is_error: true,
                };
                return true;
            }
            patch.rebind = Some((old.to_string(), new.to_string()));
        }
        SettingsAction::SelectPage(_)
        | SettingsAction::CloseWindow
        | SettingsAction::DragWindow
        | SettingsAction::SetThemePreset(_)
        | SettingsAction::PickWallpaperImage
        | SettingsAction::PickWallpaperDirectory
        | SettingsAction::ResetWallpaperDefault
        | SettingsAction::SetAnimationStyle(_)
        | SettingsAction::SetBarPosition(_)
        | SettingsAction::SetBarWorkspacesPosition(_)
        | SettingsAction::SetBarHeight(_)
        | SettingsAction::SetBarRadius(_)
        | SettingsAction::SetLauncherLayout(_)
        | SettingsAction::SetLauncherMaxResults(_)
        | SettingsAction::SetLauncherShowActions(_)
        | SettingsAction::SetLauncherTerminal(_)
        | SettingsAction::SetSwitcherStyle(_)
        | SettingsAction::SetSwitcherAnimation(_)
        | SettingsAction::SetSwitcherCardWidth(_)
        | SettingsAction::SelectDisplayOutput(_)
        | SettingsAction::KeepDisplayChanges
        | SettingsAction::RevertDisplayChanges
        | SettingsAction::ToggleWifi(_)
        | SettingsAction::ScanWifi
        | SettingsAction::ConnectWifi { .. }
        | SettingsAction::DisconnectWifi
        | SettingsAction::CancelWifiConnect
        | SettingsAction::DismissWifiError
        | SettingsAction::ForgetWifi(_)
        | SettingsAction::ConnectVpn(_)
        | SettingsAction::DisconnectVpn(_)
        | SettingsAction::CancelVpnConnect(_)
        | SettingsAction::ClearVpnError
        | SettingsAction::OpenImportVpnModal
        | SettingsAction::SetImportVpnKind(_)
        | SettingsAction::SubmitImportVpn
        | SettingsAction::SetVpnAutoconnect { .. }
        | SettingsAction::RequestRemoveVpn(_)
        | SettingsAction::CancelRemoveVpn
        | SettingsAction::ConfirmRemoveVpn(_)
        | SettingsAction::TailscaleSetRunning(_)
        | SettingsAction::TailscaleLogin
        | SettingsAction::OpenTailscaleAuthUrl(_)
        | SettingsAction::TailscaleSetExitNode(_)
        | SettingsAction::TailscaleSetExitNodeAllowLan(_)
        | SettingsAction::TailscaleSetCorpDns(_)
        | SettingsAction::TailscaleSetRouteAll(_)
        | SettingsAction::TailscaleSetShieldsUp(_)
        | SettingsAction::TailscaleSwitchProfile(_)
        | SettingsAction::ClearTailscaleError
        | SettingsAction::ToggleTailscalePeers
        | SettingsAction::CopyToClipboard(_)
        | SettingsAction::MullvadConnect
        | SettingsAction::MullvadDisconnect
        | SettingsAction::MullvadSetCountry(_)
        | SettingsAction::MullvadSetLockdown(_)
        | SettingsAction::MullvadSetQuantum(_)
        | SettingsAction::ClearMullvadError
        | SettingsAction::WarpConnect
        | SettingsAction::WarpDisconnect
        | SettingsAction::WarpSetMode(_)
        | SettingsAction::ClearWarpError
        | SettingsAction::SubmitWifiPassword
        | SettingsAction::CancelModal
        | SettingsAction::ToggleShowPassword
        | SettingsAction::ToggleBluetooth(_)
        | SettingsAction::ToggleBluetoothScan
        | SettingsAction::ConnectBluetooth(_)
        | SettingsAction::DisconnectBluetooth(_)
        | SettingsAction::PairBluetooth(_)
        | SettingsAction::SetBluetoothTrusted { .. }
        | SettingsAction::RemoveBluetooth(_)
        | SettingsAction::CancelBluetoothOp(_)
        | SettingsAction::SetBluetoothBlocked { .. }
        | SettingsAction::SetBluetoothDiscoverable(_)
        | SettingsAction::ClearBluetoothError
        | SettingsAction::ConfirmBluetoothPairing { .. }
        | SettingsAction::CancelBluetoothPairing(_)
        | SettingsAction::SetDefaultAudioSink(_)
        | SettingsAction::SetDefaultAudioSource(_)
        | SettingsAction::SetOutputVolume(_)
        | SettingsAction::SetInputVolume(_)
        | SettingsAction::SetAudioNodeVolume { .. }
        | SettingsAction::SetAudioNodeMute { .. }
        | SettingsAction::SetBrightnessPct(_)
        | SettingsAction::SetDdcBrightnessPct { .. }
        | SettingsAction::SetPowerProfile(_)
        | SettingsAction::SetPowerLidCloseAc(_)
        | SettingsAction::SetPowerLidCloseBattery(_)
        | SettingsAction::SetPowerIgnoreLidWhenDocked(_)
        | SettingsAction::SetPowerLockBeforeSuspend(_)
        | SettingsAction::SetPowerLowBatteryPct(_)
        | SettingsAction::SetPowerCriticalBatteryPct(_)
        | SettingsAction::SetPowerCriticalActionPct(_)
        | SettingsAction::SetPowerCriticalBatteryAction(_)
        | SettingsAction::SetDnd(_)
        | SettingsAction::SendTestNotification
        | SettingsAction::SetNotificationsEnabled(_)
        | SettingsAction::SetNotificationsPosition(_)
        | SettingsAction::SetNotificationsMonitor(_)
        | SettingsAction::SetNotificationsWidth(_)
        | SettingsAction::SetNotificationsMaxVisible(_)
        | SettingsAction::SetNotificationsHistoryLimit(_)
        | SettingsAction::SetNotificationsTimeoutLowMs(_)
        | SettingsAction::SetNotificationsTimeoutNormalMs(_)
        | SettingsAction::SetNotificationsCriticalBypassDnd(_)
        | SettingsAction::SetNotificationsSilenceInFullscreen(_)
        | SettingsAction::SetNotificationsShowCountdown(_)
        | SettingsAction::SetNotificationsHideBody(_)
        | SettingsAction::SetNotificationsLockScreen(_)
        | SettingsAction::SetNotificationsPauseOnHover(_)
        | SettingsAction::SetNotificationsSoundEnabled(_)
        | SettingsAction::SetNotificationsSoundPreset(_)
        | SettingsAction::SetNotificationsSoundFile(_)
        | SettingsAction::SetNotificationsSoundVolume(_)
        | SettingsAction::SetNotificationAppRule(_)
        | SettingsAction::RemoveNotificationAppRule(_)
        | SettingsAction::OpenAddNotificationAppModal
        | SettingsAction::SubmitAddNotificationApp
        | SettingsAction::OpenNotificationSoundFileModal
        | SettingsAction::SubmitNotificationSoundFile
        | SettingsAction::PreviewNotificationSound
        | SettingsAction::SetDefaultApp { .. }
        | SettingsAction::ToggleAutostartEntry { .. }
        | SettingsAction::RemoveAutostartEntry(_)
        | SettingsAction::AddAutostartFromApp { .. }
        | SettingsAction::OpenAddAutostartModal
        | SettingsAction::FocusAddAutostartField(_)
        | SettingsAction::SubmitAddAutostart
        | SettingsAction::SetNtp(_)
        | SettingsAction::SetTimezone(_)
        | SettingsAction::SetBarClockFormat(_)
        | SettingsAction::SetWeatherEnabled(_)
        | SettingsAction::SetWeatherShowInBar(_)
        | SettingsAction::SetWeatherAutoLocation(_)
        | SettingsAction::SetWeatherTempUnit(_)
        | SettingsAction::SetWeatherWindUnit(_)
        | SettingsAction::OpenWeatherLocationModal
        | SettingsAction::SearchWeatherLocation
        | SettingsAction::SelectWeatherLocation { .. }
        | SettingsAction::ClearWeatherLocation
        | SettingsAction::OpenShortcutCapture { .. }
        | SettingsAction::RefreshPrinters
        | SettingsAction::OpenAddPrinterModal
        | SettingsAction::DiscoverPrinters
        | SettingsAction::SelectDiscoveredPrinter { .. }
        | SettingsAction::FocusAddPrinterField(_)
        | SettingsAction::SubmitAddPrinter
        | SettingsAction::SetDefaultPrinter(_)
        | SettingsAction::SetPrinterEnabled { .. }
        | SettingsAction::PrintTestPage(_)
        | SettingsAction::RequestRemovePrinter(_)
        | SettingsAction::CancelRemovePrinter
        | SettingsAction::ConfirmRemovePrinter(_)
        | SettingsAction::CancelPrintJob(_)
        | SettingsAction::HoldPrintJob(_)
        | SettingsAction::ResumePrintJob(_)
        | SettingsAction::RestartPrintJob(_)
        | SettingsAction::DismissPrinterFeedback
        | SettingsAction::OpenPrinterOptions(_)
        | SettingsAction::SelectPrinterOption { .. }
        | SettingsAction::SubmitPrinterOptions
        | SettingsAction::OpenPrinterDetails(_)
        | SettingsAction::FocusPrinterDetailsField(_)
        | SettingsAction::TogglePrinterDetailsShared
        | SettingsAction::SelectPrinterDetailsPpd(_)
        | SettingsAction::SubmitPrinterDetails
        | SettingsAction::SelectAddPrinterPpd(_)
        | SettingsAction::LoadPrinterPpds
        | SettingsAction::SetDevicesAutoMount(_)
        | SettingsAction::SetDevicesAutoOpen(_)
        | SettingsAction::SetDevicesNotifyStorage(_)
        | SettingsAction::SetDevicesNotifyMonitors(_)
        | SettingsAction::SetDevicesNotifyUsbAudio(_)
        | SettingsAction::SetDevicesAutoSwitchUsbAudio(_)
        | SettingsAction::SetDevicesNotifyMtp(_)
        | SettingsAction::SetDevicesNotifyGamepads(_)
        | SettingsAction::SetLocaleLang(_)
        | SettingsAction::SetLocaleCategory { .. }
        | SettingsAction::LaunchImeConfig(_)
        | SettingsAction::SelectFingerprintFinger(_)
        | SettingsAction::StartFingerprintEnroll(_)
        | SettingsAction::CancelFingerprintEnroll
        | SettingsAction::DeleteAllFingerprints
        | SettingsAction::SetClipboardClearOnLock(_)
        | SettingsAction::SetAppPermission { .. }
        | SettingsAction::SetPortalCameraDenied(_)
        | SettingsAction::RevokeScreencastTokens
        | SettingsAction::RefreshPermissions
        | SettingsAction::RefreshFirmware
        | SettingsAction::RefreshFirmwareMetadata
        | SettingsAction::InstallFirmwareUpdates
        | SettingsAction::InstallFirmwareDevice(_)
        | SettingsAction::SelectFirewallZone(_)
        | SettingsAction::SetFirewallPanicMode(_)
        | SettingsAction::ToggleFirewallService { .. }
        | SettingsAction::OpenAddFirewallPortModal(_)
        | SettingsAction::SetFirewallModalProtocol(_)
        | SettingsAction::SubmitAddFirewallPort
        | SettingsAction::RemoveFirewallPort { .. }
        | SettingsAction::RefreshFirewall
        | SettingsAction::RefreshSharing
        | SettingsAction::ToggleSharingService { .. }
        | SettingsAction::ToggleDropdown(_)
        | SettingsAction::CloseDropdown => return false,
    }

    if patch.night_light_enabled.is_some()
        || patch.night_light_temperature.is_some()
        || patch.night_light_brightness.is_some()
    {
        if let Some(ipc) = tema_ipc.filter(|ipc| ipc.is_connected()) {
            let _ = ipc.set_night_light(
                patch.night_light_enabled,
                patch.night_light_temperature,
                patch.night_light_brightness,
            );
        }
    }

    match edit_compositor_config_file(tema_config_path, &patch) {
        Ok(_) => {
            if let Some(v) = patch.outer_gap {
                compositor.settings.outer_gap = v;
            }
            if let Some(v) = patch.inner_gap {
                compositor.settings.inner_gap = v;
            }
            if let Some(v) = patch.vrr {
                compositor.settings.vrr = v;
            }
            if let Some(v) = patch.night_light_enabled {
                compositor.settings.night_light_enabled = v;
            }
            if let Some(v) = patch.night_light_temperature {
                compositor.settings.night_light_temperature = v;
            }
            if let Some(v) = patch.night_light_brightness {
                compositor.settings.night_light_brightness = v;
            }
            if let Some(v) = patch.touchpad_tap {
                compositor.settings.touchpad_tap = v;
            }
            if let Some(v) = patch.touchpad_natural_scroll {
                compositor.settings.touchpad_natural_scroll = v;
            }
            if let Some(v) = patch.touchpad_dwt {
                compositor.settings.touchpad_dwt = v;
            }
            if let Some(v) = patch.touchpad_left_handed {
                compositor.settings.touchpad_left_handed = v;
            }
            if let Some(v) = patch.touchpad_scroll_method {
                compositor.settings.touchpad_scroll_method = v;
            }
            if let Some(v) = patch.touchpad_accel_profile {
                compositor.settings.touchpad_accel_profile = v;
            }
            if let Some(v) = patch.touchpad_accel_speed {
                compositor.settings.touchpad_accel_speed = v;
            }
            if let Some(v) = patch.mouse_natural_scroll {
                compositor.settings.mouse_natural_scroll = v;
            }
            if let Some(v) = patch.mouse_left_handed {
                compositor.settings.mouse_left_handed = v;
            }
            if let Some(v) = patch.mouse_accel_profile {
                compositor.settings.mouse_accel_profile = v;
            }
            if let Some(v) = patch.mouse_accel_speed {
                compositor.settings.mouse_accel_speed = v;
            }
            if let Some(v) = patch.keyboard_layout {
                compositor.settings.keyboard_layout = v;
            }
            if let Some(v) = patch.keyboard_variant {
                compositor.settings.keyboard_variant = v;
            }
            if let Some(v) = patch.keyboard_options {
                compositor.settings.keyboard_options = v;
            }
            if let Some(v) = patch.keyboard_repeat_rate {
                compositor.settings.keyboard_repeat_rate = v;
            }
            if let Some(v) = patch.keyboard_repeat_delay {
                compositor.settings.keyboard_repeat_delay = v;
            }
            for (conn, scale) in patch.output_scales {
                compositor.settings.output_scales.insert(conn, scale);
            }
            for (conn, mode) in patch.output_modes {
                compositor.settings.output_modes.insert(conn, mode);
            }
            for (conn, pos) in patch.output_positions {
                compositor.settings.output_positions.insert(conn, pos);
            }
            for (conn, enabled) in patch.output_enabled {
                compositor.settings.output_enabled.insert(conn, enabled);
            }
            if let Some(v) = patch.idle_screen_blank_secs {
                compositor.settings.idle_screen_blank_secs = v;
            }
            if let Some(v) = patch.idle_lock_secs {
                compositor.settings.idle_lock_secs = v;
            }
            if let Some(v) = patch.idle_suspend_secs {
                compositor.settings.idle_suspend_secs = v;
            }
            if let Some((old, new)) = patch.rebind {
                if let Some(entry) = compositor
                    .settings
                    .bindings
                    .iter_mut()
                    .find(|b| b.combo == old)
                {
                    entry.combo = new;
                }
            }
            *status = SettingsStatus { message: Some("Saved".into()), is_error: false };
        }
        Err(err) => {
            log::warn!("failed to update compositor config {}: {err}", tema_config_path.display());
            *status = SettingsStatus { message: Some(err.to_string()), is_error: true };
        }
    }

    true
}

fn apply_setting_action(
    action: SettingsAction,
    config: &mut ShellConfig,
    config_path: &Path,
    compositor: &mut CompositorUiData,
    tema_config_path: &Path,
    tema_ipc: Option<&TemaIpcClient>,
    status: &mut SettingsStatus,
) -> bool {
    match &action {
        SettingsAction::SetOuterGap(_)
        | SettingsAction::SetInnerGap(_)
        | SettingsAction::SetVrr(_)
        | SettingsAction::SetOutputScale(_, _)
        | SettingsAction::SetOutputMode(_, _)
        | SettingsAction::SetOutputPosition(_, _, _)
        | SettingsAction::AlignOutputsSideBySide
        | SettingsAction::SetOutputEnabled(_, _)
        | SettingsAction::SetNightLightEnabled(_)
        | SettingsAction::SetNightLightTemperature(_)
        | SettingsAction::SetNightLightBrightness(_)
        | SettingsAction::SetTouchpadTap(_)
        | SettingsAction::SetTouchpadNaturalScroll(_)
        | SettingsAction::SetTouchpadDwt(_)
        | SettingsAction::SetTouchpadLeftHanded(_)
        | SettingsAction::SetTouchpadScrollMethod(_)
        | SettingsAction::SetTouchpadAccelProfile(_)
        | SettingsAction::SetTouchpadAccelSpeed(_)
        | SettingsAction::SetMouseNaturalScroll(_)
        | SettingsAction::SetMouseLeftHanded(_)
        | SettingsAction::SetMouseAccelProfile(_)
        | SettingsAction::SetMouseAccelSpeed(_)
        | SettingsAction::SetIdleScreenBlank(_)
        | SettingsAction::SetIdleLock(_)
        | SettingsAction::SetIdleSuspend(_)
        | SettingsAction::SetKeyboardLayout(_)
        | SettingsAction::SetKeyboardVariant(_)
        | SettingsAction::SetKeyboardOptions(_)
        | SettingsAction::SetKeyboardRepeatRate(_)
        | SettingsAction::SetKeyboardRepeatDelay(_)
        | SettingsAction::RebindShortcut { .. } => {
            apply_compositor_action(action, compositor, tema_config_path, tema_ipc, status)
        }
        _ => apply_shell_action(
            action,
            config,
            config_path,
            is_unified_config_path(config_path, tema_config_path),
            status,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_submit_add_notification_app(
    window: &mut WindowState,
    config: &mut ShellConfig,
    compositor_ui: &mut CompositorUiData,
    config_path: &Path,
    tema_config_path: &Path,
    tema_ipc: Option<&TemaIpcClient>,
) {
    let name = window
        .view
        .add_notification_app_input()
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        window
            .view
            .set_modal_error(Some("Enter an application name".into()));
    } else {
        window.view.close_modal();
        apply_setting_action(
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: name,
                mode: NotificationAppMode::Silent,
                bypass_dnd: false,
                sound: None,
            }),
            config,
            config_path,
            compositor_ui,
            tema_config_path,
            tema_ipc,
            &mut window.status,
        );
    }
    window.dirty = true;
    window.layout_dirty = true;
}

#[allow(clippy::too_many_arguments)]
fn handle_submit_notification_sound_file(
    window: &mut WindowState,
    config: &mut ShellConfig,
    compositor_ui: &mut CompositorUiData,
    config_path: &Path,
    tema_config_path: &Path,
    tema_ipc: Option<&TemaIpcClient>,
) {
    let path = window
        .view
        .notification_sound_file_input()
        .unwrap_or("")
        .trim()
        .to_string();
    if path.is_empty() {
        window
            .view
            .set_modal_error(Some("Enter an audio file path".into()));
    } else {
        window.view.close_modal();
        apply_setting_action(
            SettingsAction::SetNotificationsSoundFile(Some(path)),
            config,
            config_path,
            compositor_ui,
            tema_config_path,
            tema_ipc,
            &mut window.status,
        );
    }
    window.dirty = true;
    window.layout_dirty = true;
}

fn start_weather_location_search(
    window: &mut WindowState,
    bg_wake: Arc<OwnedFd>,
    tx: &mpsc::Sender<(u64, Result<Vec<GeoSearchResult>, String>)>,
    search_seq: &mut u64,
) {
    let query = window
        .view
        .weather_location_query()
        .unwrap_or("")
        .trim()
        .to_string();
    if query.is_empty() {
        return;
    }
    *search_seq = search_seq.wrapping_add(1);
    let seq = *search_seq;
    window.view.set_weather_searching(true);
    window.dirty = true;
    window.layout_dirty = true;

    let tx = tx.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-weather-search".to_string())
        .spawn(move || {
            let res = search_locations_blocking(&query);
            let _ = tx.send((seq, res));
            signal_pipe(&bg_wake);
        })
    {
        window
            .view
            .set_weather_search_results(Err(format!("Failed to start search thread: {err}")));
    }
}

fn send_ctl_ack_action(
    req: &CtlRequest,
    ok_message: &str,
    desktop_ui: &mut DesktopUiData,
    window: &mut WindowState,
) {
    match send_ctl_request(&default_ctl_socket_path(), req) {
        Ok(CtlReply::Ok) => {
            window.status = SettingsStatus { message: Some(ok_message.into()), is_error: false };
        }
        Ok(CtlReply::Error { message }) => {
            desktop_ui.dnd = None;
            window.status = SettingsStatus { message: Some(message), is_error: true };
        }
        Ok(_) => {
            desktop_ui.dnd = None;
            window.status = SettingsStatus {
                message: Some("unexpected reply from tema-shell".into()),
                is_error: true,
            };
        }
        Err(err) => {
            desktop_ui.dnd = None;
            window.status = SettingsStatus { message: Some(err), is_error: true };
        }
    }
    window.dirty = true;
    window.layout_dirty = true;
}

fn refresh_autostart_entries(desktop_ui: &mut DesktopUiData) {
    desktop_ui.autostart_entries = autostart::scan_autostart_entries(
        &user_autostart_dir(),
        &system_autostart_dirs(),
        &current_desktops(),
    );
}

fn ensure_installed_apps_loaded(desktop_ui: &mut DesktopUiData) {
    if desktop_ui.installed_apps.is_empty() {
        desktop_ui.installed_apps = desktop::scan_desktop_dirs(&desktop::xdg_application_dirs());
    }
}

fn load_startup_apps_data(desktop_ui: &mut DesktopUiData) {
    refresh_autostart_entries(desktop_ui);
    ensure_installed_apps_loaded(desktop_ui);
}

fn find_autostart_entry(
    entries: &[autostart::AutostartEntry],
    filename: &str,
    status: &mut SettingsStatus,
) -> Option<autostart::AutostartEntry> {
    if let Some(entry) = entries.iter().find(|e| e.filename == filename) {
        Some(entry.clone())
    } else {
        *status = SettingsStatus {
            message: Some(format!("Autostart entry `{filename}` not found")),
            is_error: true,
        };
        None
    }
}

fn finish_autostart_mutation(
    result: Result<(), String>,
    desktop_ui: &mut DesktopUiData,
    status: &mut SettingsStatus,
) {
    match result {
        Ok(()) => {
            refresh_autostart_entries(desktop_ui);
            *status = SettingsStatus { message: Some("Saved".into()), is_error: false };
        }
        Err(err) => {
            *status = SettingsStatus { message: Some(err), is_error: true };
        }
    }
}

fn handle_autostart_action(
    action: SettingsAction,
    desktop_ui: &mut DesktopUiData,
    window: &mut WindowState,
) {
    match action {
        SettingsAction::ToggleAutostartEntry { filename, enabled } => {
            let Some(entry) =
                find_autostart_entry(&desktop_ui.autostart_entries, &filename, &mut window.status)
            else {
                return;
            };
            let res = autostart::set_entry_enabled(&user_autostart_dir(), &entry, enabled);
            finish_autostart_mutation(res, desktop_ui, &mut window.status);
        }
        SettingsAction::RemoveAutostartEntry(filename) => {
            let Some(entry) =
                find_autostart_entry(&desktop_ui.autostart_entries, &filename, &mut window.status)
            else {
                return;
            };
            let res = autostart::remove_user_entry(&user_autostart_dir(), &entry);
            finish_autostart_mutation(res, desktop_ui, &mut window.status);
        }
        SettingsAction::AddAutostartFromApp { name, exec, comment, icon, terminal } => {
            let res = autostart::add_custom_entry(
                &user_autostart_dir(),
                &name,
                &exec,
                comment.as_deref(),
                icon.as_deref(),
                terminal,
            )
            .map(|_| ());
            finish_autostart_mutation(res, desktop_ui, &mut window.status);
        }
        SettingsAction::OpenAddAutostartModal => {
            window.dragging_slider = None;
            window.view.open_add_autostart_modal();
        }
        SettingsAction::FocusAddAutostartField(field) => {
            window.view.focus_add_autostart_field(field);
        }
        SettingsAction::SubmitAddAutostart => {
            let Some((name, command)) = window.view.add_autostart_fields() else {
                return;
            };
            let name = name.trim().to_string();
            let command = command.trim().to_string();
            if name.is_empty() {
                window
                    .view
                    .set_modal_error(Some("Enter an application name".into()));
                return;
            }
            if command.is_empty() {
                window
                    .view
                    .set_modal_error(Some("Enter a command to run".into()));
                return;
            }
            match autostart::add_custom_entry(
                &user_autostart_dir(),
                &name,
                &command,
                None,
                None,
                false,
            ) {
                Ok(_) => {
                    window.view.close_modal();
                    refresh_autostart_entries(desktop_ui);
                    window.status =
                        SettingsStatus { message: Some("Saved".into()), is_error: false };
                }
                Err(err) => {
                    window.view.set_modal_error(Some(err));
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_shortcut_rebind_action(
    action: SettingsAction,
    config: &mut ShellConfig,
    config_path: &Path,
    compositor: &mut CompositorUiData,
    tema_config_path: &Path,
    tema_ipc: Option<&TemaIpcClient>,
    window: &mut WindowState,
) {
    let changed = apply_setting_action(
        action,
        config,
        config_path,
        compositor,
        tema_config_path,
        tema_ipc,
        &mut window.status,
    );
    if changed && window.status.is_error {
        window.view.set_modal_error(window.status.message.clone());
    } else {
        window.view.close_modal();
    }
    window.dirty = true;
    window.layout_dirty = true;
}

fn handle_wifi_action(action: SettingsAction, dbus: &DbusRuntime, window: &mut WindowState) {
    match action {
        SettingsAction::ToggleWifi(enabled) => {
            dbus.send_network(NetworkCommand::SetWifiEnabled(enabled));
        }
        SettingsAction::ScanWifi => {
            dbus.send_network(NetworkCommand::Scan);
        }
        SettingsAction::ConnectWifi { ssid, secured, saved } => {
            if saved || !secured {
                dbus.send_network(NetworkCommand::ConnectSsid(ssid));
            } else {
                window.dragging_slider = None;
                window.view.open_wifi_password_modal(ssid);
            }
        }
        SettingsAction::DisconnectWifi => {
            dbus.send_network(NetworkCommand::Disconnect);
        }
        SettingsAction::CancelWifiConnect => {
            dbus.send_network(NetworkCommand::CancelConnect);
        }
        SettingsAction::DismissWifiError => {
            dbus.send_network(NetworkCommand::ClearError);
        }
        SettingsAction::ForgetWifi(ssid) => {
            dbus.send_network(NetworkCommand::ForgetSsid(ssid));
        }
        SettingsAction::ConnectVpn(path) => {
            dbus.send_network(NetworkCommand::ConnectVpn(path));
        }
        SettingsAction::DisconnectVpn(path) => {
            dbus.send_network(NetworkCommand::DisconnectVpn(path));
        }
        SettingsAction::CancelVpnConnect(key) => {
            dbus.send_network(NetworkCommand::CancelVpnConnect(key));
        }
        SettingsAction::ClearVpnError => {
            dbus.send_network(NetworkCommand::ClearVpnError);
        }
        SettingsAction::OpenImportVpnModal => {
            window.dragging_slider = None;
            window.view.open_import_vpn_modal();
        }
        SettingsAction::SetImportVpnKind(kind) => {
            window.view.set_import_vpn_kind(kind);
        }
        SettingsAction::SubmitImportVpn => {
            if let Some((path, kind)) = window.view.import_vpn_submission() {
                if path.is_empty() {
                    window
                        .view
                        .set_modal_error(Some("Enter a VPN configuration file path".into()));
                } else if !Path::new(&path).is_file() {
                    window
                        .view
                        .set_modal_error(Some("Configuration file does not exist".into()));
                } else {
                    window.view.close_modal();
                    dbus.send_network(NetworkCommand::ImportVpn { path, kind });
                }
            }
        }
        SettingsAction::SetVpnAutoconnect { uuid, autoconnect } => {
            dbus.send_network(NetworkCommand::SetVpnAutoconnect { uuid, autoconnect });
        }
        SettingsAction::RequestRemoveVpn(conn_path) => {
            window.view.set_confirm_remove_vpn(Some(conn_path));
        }
        SettingsAction::CancelRemoveVpn => {
            window.view.set_confirm_remove_vpn(None);
        }
        SettingsAction::ConfirmRemoveVpn(conn_path) => {
            window.view.set_confirm_remove_vpn(None);
            dbus.send_network(NetworkCommand::DeleteVpn(conn_path));
        }
        SettingsAction::TailscaleSetRunning(running) => {
            dbus.send_vpn(VpnCommand::TailscaleSetRunning(running));
        }
        SettingsAction::TailscaleLogin => {
            dbus.send_vpn(VpnCommand::TailscaleLoginInteractive);
        }
        SettingsAction::OpenTailscaleAuthUrl(url) => {
            let mut cmd = Command::new("xdg-open");
            cmd.arg(&url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            tema_shell::mem_hygiene::scrub_child_env(&mut cmd);
            match cmd.spawn() {
                Ok(child) => {
                    tema_shell::reaper::global().register(child);
                }
                Err(err) => {
                    window.status = SettingsStatus {
                        message: Some(format!("Failed to open browser: {err}")),
                        is_error: true,
                    };
                }
            }
        }
        SettingsAction::TailscaleSetExitNode(exit_node_id) => {
            dbus.send_vpn(VpnCommand::TailscaleSetExitNode(exit_node_id));
        }
        SettingsAction::TailscaleSetExitNodeAllowLan(allow) => {
            dbus.send_vpn(VpnCommand::TailscaleSetExitNodeAllowLan(allow));
        }
        SettingsAction::TailscaleSetCorpDns(enabled) => {
            dbus.send_vpn(VpnCommand::TailscaleSetCorpDns(enabled));
        }
        SettingsAction::TailscaleSetRouteAll(enabled) => {
            dbus.send_vpn(VpnCommand::TailscaleSetRouteAll(enabled));
        }
        SettingsAction::TailscaleSetShieldsUp(enabled) => {
            dbus.send_vpn(VpnCommand::TailscaleSetShieldsUp(enabled));
        }
        SettingsAction::TailscaleSwitchProfile(profile_id) => {
            dbus.send_vpn(VpnCommand::TailscaleSwitchProfile(profile_id));
        }
        SettingsAction::ClearTailscaleError => {
            dbus.send_vpn(VpnCommand::ClearTailscaleError);
        }
        SettingsAction::ToggleTailscalePeers => {
            window.view.toggle_tailscale_peers_expanded();
        }
        SettingsAction::CopyToClipboard(value) => {
            match Command::new("wl-copy")
                .arg("--")
                .arg(&value)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    let summary = if value.contains('\n') {
                        "Copied to clipboard".to_string()
                    } else if value.chars().count() > 36 {
                        let truncated: String = value.chars().take(35).collect();
                        format!("Copied {truncated}…")
                    } else {
                        format!("Copied {value}")
                    };
                    window.status = SettingsStatus { message: Some(summary), is_error: false };
                    tema_shell::reaper::global().register(child);
                }
                Err(err) => {
                    window.status = SettingsStatus {
                        message: Some(format!("Failed to copy: {err}")),
                        is_error: true,
                    };
                }
            }
        }
        SettingsAction::MullvadConnect => {
            dbus.send_vpn(VpnCommand::MullvadConnect);
        }
        SettingsAction::MullvadDisconnect => {
            dbus.send_vpn(VpnCommand::MullvadDisconnect);
        }
        SettingsAction::MullvadSetCountry(code) => {
            dbus.send_vpn(VpnCommand::MullvadSetCountry(code));
        }
        SettingsAction::MullvadSetLockdown(enabled) => {
            dbus.send_vpn(VpnCommand::MullvadSetLockdown(enabled));
        }
        SettingsAction::MullvadSetQuantum(mode) => {
            dbus.send_vpn(VpnCommand::MullvadSetQuantum(mode));
        }
        SettingsAction::ClearMullvadError => {
            dbus.send_vpn(VpnCommand::ClearMullvadError);
        }
        SettingsAction::WarpConnect => {
            dbus.send_vpn(VpnCommand::WarpConnect);
        }
        SettingsAction::WarpDisconnect => {
            dbus.send_vpn(VpnCommand::WarpDisconnect);
        }
        SettingsAction::WarpSetMode(mode) => {
            dbus.send_vpn(VpnCommand::WarpSetMode(mode));
        }
        SettingsAction::ClearWarpError => {
            dbus.send_vpn(VpnCommand::ClearWarpError);
        }
        SettingsAction::SubmitWifiPassword => {
            if let Some((ssid, password)) = window.view.wifi_password_credentials() {
                if let Err(msg) = validate_wpa_psk(&password) {
                    window.view.set_modal_error(Some(msg.into()));
                    return;
                }
                dbus.send_network(NetworkCommand::ConnectWithPassword { ssid, password });
                window.view.close_modal();
            }
        }
        SettingsAction::CancelModal => {
            window.view.close_modal();
        }
        SettingsAction::ToggleShowPassword => {
            window.view.toggle_modal_show_password();
        }
        _ => {}
    }
}

fn vpn_backends_needing_poll(vpn: &VpnServicesState) -> (bool, bool, bool) {
    let poll_tailscale = vpn.tailscale.available
        && vpn.tailscale.busy_op.is_none()
        && matches!(
            vpn.tailscale.backend_state,
            TailscaleBackendState::Starting
                | TailscaleBackendState::NeedsLogin
                | TailscaleBackendState::NeedsMachineAuth
        );
    let poll_mullvad = vpn.mullvad.installed
        && vpn.mullvad.busy_op.is_none()
        && matches!(
            vpn.mullvad.state,
            MullvadConnectionState::Connecting | MullvadConnectionState::Disconnecting
        );
    let poll_warp = vpn.warp.installed
        && vpn.warp.busy_op.is_none()
        && matches!(
            vpn.warp.state,
            WarpConnectionState::Connecting | WarpConnectionState::Disconnecting
        );
    (poll_tailscale, poll_mullvad, poll_warp)
}

fn handle_bluetooth_action(action: SettingsAction, dbus: &DbusRuntime, window: &mut WindowState) {
    match action {
        SettingsAction::ToggleBluetooth(powered) => {
            dbus.send_bluetooth(BluetoothCommand::SetPowered(powered));
        }
        SettingsAction::ToggleBluetoothScan => {
            dbus.send_bluetooth(BluetoothCommand::ToggleDiscovery);
        }
        SettingsAction::ConnectBluetooth(path) => {
            dbus.send_bluetooth(BluetoothCommand::Connect(path));
        }
        SettingsAction::DisconnectBluetooth(path) => {
            dbus.send_bluetooth(BluetoothCommand::Disconnect(path));
        }
        SettingsAction::PairBluetooth(path) => {
            dbus.send_bluetooth(BluetoothCommand::Pair(path));
        }
        SettingsAction::SetBluetoothTrusted { path, trusted } => {
            dbus.send_bluetooth(BluetoothCommand::SetTrusted { path, trusted });
        }
        SettingsAction::RemoveBluetooth(path) => {
            dbus.send_bluetooth(BluetoothCommand::Remove(path));
        }
        SettingsAction::CancelBluetoothOp(path) => {
            dbus.send_bluetooth(BluetoothCommand::CancelOp(path));
        }
        SettingsAction::SetBluetoothBlocked { path, blocked } => {
            dbus.send_bluetooth(BluetoothCommand::SetBlocked { path, blocked });
        }
        SettingsAction::SetBluetoothDiscoverable(discoverable) => {
            dbus.send_bluetooth(BluetoothCommand::SetDiscoverable(discoverable));
        }
        SettingsAction::ClearBluetoothError => {
            dbus.send_bluetooth(BluetoothCommand::ClearError);
        }
        SettingsAction::ConfirmBluetoothPairing { request_id, pin } => {
            dbus.send_bluetooth(BluetoothCommand::RespondPairing {
                request_id,
                accepted: true,
                pin,
            });
            window.view.close_modal();
        }
        SettingsAction::CancelBluetoothPairing(request_id) => {
            let cancel_device = dbus
                .snapshot()
                .bluetooth
                .pending_pairing
                .as_ref()
                .and_then(|p| {
                    (p.request_id == request_id
                        && matches!(
                            p.kind,
                            BluetoothPairingKind::DisplayPasskey { .. }
                                | BluetoothPairingKind::DisplayPinCode(_)
                        ))
                    .then(|| p.device_path.clone())
                });
            dbus.send_bluetooth(BluetoothCommand::RespondPairing {
                request_id,
                accepted: false,
                pin: None,
            });
            if let Some(dev_path) = cancel_device {
                dbus.send_bluetooth(BluetoothCommand::CancelOp(dev_path));
            }
            window.view.close_modal();
        }
        _ => {}
    }
}

fn printer_command_for_action(action: &SettingsAction) -> Option<PrinterCommand> {
    match action {
        SettingsAction::RefreshPrinters => Some(PrinterCommand::Refresh),
        SettingsAction::DiscoverPrinters => Some(PrinterCommand::DiscoverDevices),
        SettingsAction::SetDefaultPrinter(name) => {
            Some(PrinterCommand::SetDefault { name: name.clone() })
        }
        SettingsAction::SetPrinterEnabled { name, enabled: true } => {
            Some(PrinterCommand::ResumePrinter { name: name.clone() })
        }
        SettingsAction::SetPrinterEnabled { name, enabled: false } => {
            Some(PrinterCommand::SetEnabled { name: name.clone(), enabled: false })
        }
        SettingsAction::PrintTestPage(name) => {
            Some(PrinterCommand::PrintTestPage { name: name.clone() })
        }
        SettingsAction::ConfirmRemovePrinter(name) => {
            Some(PrinterCommand::DeletePrinter { name: name.clone() })
        }
        SettingsAction::CancelPrintJob(job_id) => {
            Some(PrinterCommand::CancelJob { job_id: *job_id })
        }
        SettingsAction::HoldPrintJob(job_id) => Some(PrinterCommand::HoldJob { job_id: *job_id }),
        SettingsAction::ResumePrintJob(job_id) => {
            Some(PrinterCommand::ResumeJob { job_id: *job_id })
        }
        SettingsAction::RestartPrintJob(job_id) => {
            Some(PrinterCommand::RestartJob { job_id: *job_id })
        }
        SettingsAction::DismissPrinterFeedback => Some(PrinterCommand::ClearFeedback),
        SettingsAction::LoadPrinterPpds => Some(PrinterCommand::LoadPpds),
        _ => None,
    }
}

fn handle_printer_action(
    action: SettingsAction,
    dbus: &DbusRuntime,
    dbus_snap: &DbusSnapshot,
    window: &mut WindowState,
) {
    if let Some(cmd) = printer_command_for_action(&action) {
        if matches!(action, SettingsAction::ConfirmRemovePrinter(_)) {
            window.view.set_confirming_remove_printer(None);
        }
        dbus.send_printer(cmd);
        return;
    }

    match action {
        SettingsAction::OpenAddPrinterModal => {
            window.dragging_slider = None;
            window.view.open_add_printer_modal();
            if dbus_snap.printers.discovered.is_empty()
                && !dbus_snap.printers.discovering
                && dbus_snap.printers.discovery_error.is_none()
            {
                dbus.send_printer(PrinterCommand::DiscoverDevices);
            }
        }
        SettingsAction::SelectDiscoveredPrinter { uri, info, location } => {
            window
                .view
                .select_discovered_printer(&uri, &info, &location);
            if !tema_shell::printers::uri_supports_everywhere(&uri)
                && dbus_snap.printers.ppds.entries.is_empty()
                && !dbus_snap.printers.ppds_loading
                && dbus_snap.printers.ppds_error.is_none()
            {
                dbus.send_printer(PrinterCommand::LoadPpds);
            }
        }
        SettingsAction::FocusAddPrinterField(field) => {
            window.view.focus_add_printer_field(field);
        }
        SettingsAction::SelectAddPrinterPpd(ppd) => {
            window.view.select_add_printer_ppd(ppd);
        }
        SettingsAction::SubmitAddPrinter => {
            if dbus_snap.printers.busy || dbus_snap.printers.cups_pk_helper_available == Some(false)
            {
                return;
            }
            if let Ok((name, uri, ppd, info, location)) = window.view.take_add_printer_submission()
            {
                dbus.send_printer(PrinterCommand::AddPrinter { name, uri, ppd, info, location });
            }
        }
        SettingsAction::OpenPrinterOptions(name) => {
            window.dragging_slider = None;
            window.view.open_printer_options_modal(name.clone());
            dbus.send_printer(PrinterCommand::LoadPrinterOptions { name });
        }
        SettingsAction::SelectPrinterOption { key, value } => {
            window.view.select_printer_option(key, value);
        }
        SettingsAction::SubmitPrinterOptions => {
            if dbus_snap.printers.busy || dbus_snap.printers.cups_pk_helper_available == Some(false)
            {
                return;
            }
            if let Some((name, changes)) = window
                .view
                .take_printer_options_submission(&dbus_snap.printers.loaded_options)
            {
                dbus.send_printer(PrinterCommand::SaveOptions { name, changes });
            }
        }
        SettingsAction::OpenPrinterDetails(name) => {
            window.dragging_slider = None;
            if let Some(printer) = dbus_snap.printers.printers.iter().find(|p| p.name == name) {
                window.view.open_printer_details_modal(printer);
                if dbus_snap.printers.ppds.entries.is_empty()
                    && !dbus_snap.printers.ppds_loading
                    && dbus_snap.printers.ppds_error.is_none()
                {
                    dbus.send_printer(PrinterCommand::LoadPpds);
                }
            }
        }
        SettingsAction::FocusPrinterDetailsField(field) => {
            window.view.focus_printer_details_field(field);
        }
        SettingsAction::TogglePrinterDetailsShared => {
            window.view.toggle_printer_details_shared();
        }
        SettingsAction::SelectPrinterDetailsPpd(ppd) => {
            window.view.select_printer_details_ppd(ppd);
        }
        SettingsAction::SubmitPrinterDetails => {
            if dbus_snap.printers.busy || dbus_snap.printers.cups_pk_helper_available == Some(false)
            {
                return;
            }
            if let Ok((name, info, location, device_uri, shared, new_ppd)) =
                window.view.take_printer_details_submission()
            {
                dbus.send_printer(PrinterCommand::UpdateDetails {
                    name,
                    info,
                    location,
                    device_uri,
                    shared,
                    new_ppd,
                });
            }
        }
        SettingsAction::RequestRemovePrinter(name) => {
            window.view.set_confirming_remove_printer(Some(name));
        }
        SettingsAction::CancelRemovePrinter => {
            window.view.set_confirming_remove_printer(None);
        }
        _ => {}
    }
}

fn handle_sound_action(
    audio: &AudioBackend,
    audio_snap: &AudioState,
    action: SettingsAction,
) -> bool {
    match action {
        SettingsAction::SetDefaultAudioSink(name) => {
            audio.send(AudioCommand::SetDefaultSink { name });
            true
        }
        SettingsAction::SetDefaultAudioSource(name) => {
            audio.send(AudioCommand::SetDefaultSource { name });
            true
        }
        SettingsAction::SetOutputVolume(pct) => {
            if let Some(sink) = audio_snap.default_sink() {
                if sink.volume_pct != pct {
                    audio.send(AudioCommand::SetVolume { node_id: sink.id, volume_pct: pct });
                    return true;
                }
            }
            false
        }
        SettingsAction::SetInputVolume(pct) => {
            if let Some(src) = audio_snap.default_source() {
                if src.volume_pct != pct {
                    audio.send(AudioCommand::SetVolume { node_id: src.id, volume_pct: pct });
                    return true;
                }
            }
            false
        }
        SettingsAction::SetAudioNodeVolume { node_id, volume_pct } => {
            audio.send(AudioCommand::SetVolume { node_id, volume_pct });
            true
        }
        SettingsAction::SetAudioNodeMute { node_id, muted } => {
            audio.send(AudioCommand::SetMute { node_id, muted });
            true
        }
        _ => false,
    }
}

fn external_ddc_hints(outputs: &[tema_ipc::Output]) -> Vec<ExternalOutputHint> {
    outputs
        .iter()
        .filter(|o| o.enabled && is_external_physical_output(o))
        .map(|o| ExternalOutputHint { connector: o.name.clone(), label: external_output_label(o) })
        .collect()
}

fn sync_ddc_outputs(
    ddc: &DdcRuntime,
    outputs: &[tema_ipc::Output],
    last_hints: &mut Option<Vec<ExternalOutputHint>>,
    force: bool,
) {
    let hints = external_ddc_hints(outputs);
    if !force && last_hints.as_ref() == Some(&hints) {
        return;
    }
    if (force && !hints.is_empty()) || last_hints.is_some() || !hints.is_empty() {
        ddc.rediscover(hints.clone());
    }
    *last_hints = Some(hints);
}

fn handle_power_action(
    dbus: &DbusRuntime,
    dbus_snap: &DbusSnapshot,
    ddc: &DdcRuntime,
    ddc_snap: &mut DdcSnapshot,
    view: &mut SettingsView,
    action: SettingsAction,
) -> bool {
    match action {
        SettingsAction::SetBrightnessPct(pct) => {
            if dbus_snap.brightness.percent() != pct {
                dbus.send_system(SystemCommand::SetBrightnessPct(pct));
                return true;
            }
            false
        }
        SettingsAction::SetDdcBrightnessPct { connector, percent } => {
            let pct = percent.min(100);
            if let Some(display) = ddc_snap
                .displays
                .iter_mut()
                .find(|d| d.connector == connector)
            {
                if display.percent != pct {
                    display.percent = pct;
                    ddc.set_brightness_pct(connector, pct);
                    view.set_ddc(ddc_snap.clone());
                    return true;
                }
            }
            false
        }
        SettingsAction::SetPowerProfile(profile) => {
            if dbus_snap.power_profile.active != profile {
                dbus.send_system(SystemCommand::SetPowerProfile(profile));
                return true;
            }
            false
        }
        _ => false,
    }
}

fn locale_command_for_action(
    action: &SettingsAction,
    current: &LocaleState,
) -> Option<LocaleCommand> {
    match action {
        SettingsAction::SetLocaleLang(lang) => {
            let trimmed = lang.trim();
            if trimmed.is_empty() || trimmed == current.lang.trim() {
                return None;
            }
            Some(LocaleCommand::SetLocale {
                lang: trimmed.to_string(),
                lc_time: current.lc_time.clone(),
                lc_numeric: current.lc_numeric.clone(),
                lc_monetary: current.lc_monetary.clone(),
                lc_measurement: current.lc_measurement.clone(),
            })
        }
        SettingsAction::SetLocaleCategory { category, value } => {
            let normalized = value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let mut lc_time = current.lc_time.clone();
            let mut lc_numeric = current.lc_numeric.clone();
            let mut lc_monetary = current.lc_monetary.clone();
            let mut lc_measurement = current.lc_measurement.clone();
            let slot = match category {
                LocaleCategory::Time => &mut lc_time,
                LocaleCategory::Numeric => &mut lc_numeric,
                LocaleCategory::Monetary => &mut lc_monetary,
                LocaleCategory::Measurement => &mut lc_measurement,
            };
            if slot.as_deref().map(str::trim).filter(|v| !v.is_empty()) == normalized.as_deref() {
                return None;
            }
            *slot = normalized;
            Some(LocaleCommand::SetLocale {
                lang: current.lang.clone(),
                lc_time,
                lc_numeric,
                lc_monetary,
                lc_measurement,
            })
        }
        _ => None,
    }
}

fn permission_command_for_action(action: &SettingsAction) -> Option<PermissionCommand> {
    match action {
        SettingsAction::RefreshPermissions => Some(PermissionCommand::Refresh),
        SettingsAction::SetAppPermission { app_id, category, decision } => {
            Some(PermissionCommand::SetAppPermission {
                app_id: app_id.clone(),
                category: *category,
                decision: *decision,
            })
        }
        SettingsAction::SetPortalCameraDenied(denied) => {
            Some(PermissionCommand::SetPortalCameraDenied(*denied))
        }
        SettingsAction::RevokeScreencastTokens => Some(PermissionCommand::RevokeScreencastTokens),
        _ => None,
    }
}

fn firewall_command_for_action(action: &SettingsAction) -> Option<FirewallCommand> {
    match action {
        SettingsAction::SetFirewallPanicMode(enable) => {
            Some(FirewallCommand::SetPanicMode(*enable))
        }
        SettingsAction::ToggleFirewallService { zone, service, allowed } => {
            Some(FirewallCommand::SetServiceAllowed {
                zone: zone.clone(),
                service: service.clone(),
                allowed: *allowed,
            })
        }
        SettingsAction::RemoveFirewallPort { zone, port, protocol } => {
            Some(FirewallCommand::RemovePort {
                zone: zone.clone(),
                port: port.clone(),
                protocol: *protocol,
            })
        }
        SettingsAction::RefreshFirewall => Some(FirewallCommand::Refresh),
        _ => None,
    }
}

fn firmware_action_to_command(action: &SettingsAction) -> Option<FirmwareCommand> {
    match action {
        SettingsAction::RefreshFirmware => Some(FirmwareCommand::Refresh),
        SettingsAction::RefreshFirmwareMetadata => Some(FirmwareCommand::RefreshMetadata),
        SettingsAction::InstallFirmwareUpdates => {
            Some(FirmwareCommand::InstallUpdates { device_id: None })
        }
        SettingsAction::InstallFirmwareDevice(device_id) => {
            Some(FirmwareCommand::InstallUpdates { device_id: Some(device_id.clone()) })
        }
        _ => None,
    }
}

fn should_refresh_firmware_on_page_select(page: SettingsPage, fw: &FirmwareState) -> bool {
    page == SettingsPage::Firmware && !fw.initialized && !fw.busy
}

fn sharing_command_for_action(action: &SettingsAction) -> Option<SharingCommand> {
    match action {
        SettingsAction::RefreshSharing => Some(SharingCommand::Refresh),
        SettingsAction::ToggleSharingService { scope, unit_name, active } => {
            Some(SharingCommand::SetServiceActive {
                scope: *scope,
                unit_name: unit_name.clone(),
                active: *active,
            })
        }
        _ => None,
    }
}

fn handle_firewall_action(
    action: SettingsAction,
    dbus: &DbusRuntime,
    window: &mut WindowState,
) -> bool {
    match action {
        SettingsAction::SelectFirewallZone(zone) => {
            window.view.set_selected_firewall_zone(zone);
            window.dirty = true;
            window.layout_dirty = true;
            true
        }
        SettingsAction::OpenAddFirewallPortModal(zone) => {
            window.dragging_slider = None;
            window.view.open_add_firewall_port_modal(zone);
            window.dirty = true;
            window.layout_dirty = true;
            true
        }
        SettingsAction::SetFirewallModalProtocol(proto) => {
            window.view.set_firewall_modal_protocol(proto);
            window.dirty = true;
            window.layout_dirty = true;
            true
        }
        SettingsAction::SubmitAddFirewallPort => {
            if let Some((zone, raw_port, protocol)) = window.view.add_firewall_port_submission() {
                match validate_firewall_port(&raw_port) {
                    Ok(valid_port) => {
                        window.view.close_modal();
                        dbus.send_firewall(FirewallCommand::AddPort {
                            zone,
                            port: valid_port,
                            protocol,
                        });
                    }
                    Err(msg) => {
                        window.view.set_modal_error(Some(msg));
                    }
                }
                window.dirty = true;
                window.layout_dirty = true;
            }
            true
        }
        other => {
            if let Some(cmd) = firewall_command_for_action(&other) {
                dbus.send_firewall(cmd);
                window.dirty = true;
                true
            } else {
                false
            }
        }
    }
}
fn percent_decode_file_uri(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).ok()?;
    Some(PathBuf::from(decoded))
}

fn pick_wallpaper_via_portal(directory: bool) -> Result<Option<WallpaperMode>, String> {
    let timeout = Duration::from_secs(5);
    let mut client = BlockingClient::connect_session(timeout)
        .map_err(|e| format!("D-Bus session connect failed: {e}"))?;
    let token = format!(
        "tema_settings_wp_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let sender_slug = client
        .unique_name()
        .trim_start_matches(':')
        .replace('.', "_");
    let expected_path = format!("/org/freedesktop/portal/desktop/request/{sender_slug}/{token}");

    let expected_rule = format!(
        "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='{expected_path}'"
    );
    client
        .add_match(&expected_rule, timeout)
        .map_err(|e| format!("FileChooser Response signal subscribe failed: {e}"))?;

    let mut entries = vec![
        ("handle_token".to_string(), Value::String(token)),
        ("modal".to_string(), Value::Boolean(true)),
    ];
    if directory {
        entries.push(("directory".to_string(), Value::Boolean(true)));
    }
    let opts = Value::dict_sv(entries);

    let title = if directory { "Choose Wallpaper Folder" } else { "Choose Wallpaper Image" };
    let call = Message::method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.FileChooser",
        "OpenFile",
    )
    .arg("")
    .arg(title)
    .arg(opts);
    let reply = client
        .call(call, &[], timeout)
        .map_err(|e| format!("FileChooser.OpenFile failed: {e}"))?;
    let actual_path = match reply.msg.body() {
        [Value::ObjectPath(path)] => path.clone(),
        _ => return Err("FileChooser.OpenFile returned unexpected reply".to_string()),
    };
    if actual_path != expected_path {
        let actual_rule = format!(
            "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='{actual_path}'"
        );
        client
            .add_match(&actual_rule, timeout)
            .map_err(|e| format!("FileChooser Response signal subscribe failed: {e}"))?;
    }

    let Some(sig) = client
        .wait_for_signal(
            |rm| {
                rm.msg.interface() == Some("org.freedesktop.portal.Request")
                    && rm.msg.member() == Some("Response")
                    && rm.msg.path() == Some(actual_path.as_str())
            },
            None,
        )
        .map_err(|e| format!("FileChooser Response wait failed: {e}"))?
    else {
        return Ok(None);
    };

    let [Value::Uint32(code), Value::Array { items: dict_entries, .. }] = sig.msg.body() else {
        return Err("FileChooser Response parse failed: unexpected body".to_string());
    };
    if *code != 0 {
        return Ok(None);
    }
    let first = dict_entries.iter().find_map(|entry| {
        let Value::DictEntry(key, val) = entry else {
            return None;
        };
        if !matches!(key.as_ref(), Value::String(k) if k == "uris") {
            return None;
        }
        let Value::Variant(inner) = val.as_ref() else {
            return None;
        };
        let Value::Array { items, .. } = inner.as_ref() else {
            return None;
        };
        items.first().and_then(|v| match v {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        })
    });
    let Some(first) = first else {
        return Ok(None);
    };
    let path =
        percent_decode_file_uri(first).ok_or_else(|| format!("Unsupported file URI: {first}"))?;
    Ok(Some(if directory { WallpaperMode::Directory(path) } else { WallpaperMode::Image(path) }))
}

fn spawn_wallpaper_picker(
    directory: bool,
    tx: mpsc::Sender<Result<Option<WallpaperMode>, String>>,
    bg_wake: Arc<OwnedFd>,
) {
    let _ = thread::Builder::new()
        .name("tema-settings-wp-picker".into())
        .spawn(move || {
            let res = pick_wallpaper_via_portal(directory);
            let _ = tx.send(res);
            signal_pipe(&bg_wake);
        });
}

fn handle_launch_ime_config(tool: &str, window: &mut WindowState) {
    if !matches!(tool, "fcitx5-configtool" | "ibus-setup") {
        window.status = SettingsStatus {
            message: Some(format!("Unsupported IME configurator: {tool}")),
            is_error: true,
        };
        return;
    }
    let mut cmd = Command::new(tool);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    tema_shell::mem_hygiene::scrub_child_env(&mut cmd);
    match cmd.spawn() {
        Ok(child) => {
            tema_shell::reaper::global().register(child);
        }
        Err(err) => {
            window.status = SettingsStatus {
                message: Some(format!("Failed to launch {tool}: {err}")),
                is_error: true,
            };
        }
    }
}

fn sync_compositor_from_ipc(compositor: &mut CompositorUiData, tema_ipc: &TemaIpcClient) {
    let connected = tema_ipc.is_connected();
    compositor.ipc_connected = connected;
    if connected {
        let state = tema_ipc.state();
        compositor.outputs = state.outputs.clone();
        compositor.settings.night_light_enabled = state.night_light.enabled;
        compositor.settings.night_light_temperature = state.night_light.temperature;
        compositor.settings.night_light_brightness = state.night_light.brightness;
    } else {
        compositor.outputs.clear();
    }
}

fn query_shell_dnd() -> Option<bool> {
    match send_ctl_request(&default_ctl_socket_path(), &CtlRequest::GetDnd) {
        Ok(CtlReply::Dnd { enabled }) => Some(enabled),
        _ => None,
    }
}

fn query_shell_notification_apps() -> Vec<String> {
    match send_ctl_request(&default_ctl_socket_path(), &CtlRequest::ListNotificationApps) {
        Ok(CtlReply::NotificationApps { apps }) => apps,
        _ => Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn present_window(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    ids: &XdgToplevelIds,
    window: &mut WindowState,
    config: &ShellConfig,
    compositor: &CompositorUiData,
    dbus: &DbusSnapshot,
    audio: &AudioState,
    about: &SystemAboutInfo,
    desktop: &DesktopUiData,
) -> Result<(), String> {
    let logical_w = window.logical_w.max(1);
    let logical_h = window.logical_h.max(1);
    let (phys_w, phys_h) =
        physical_size(ids.viewport_id.is_some(), logical_w, logical_h, window.scale_120);

    if let Some(gpu) = gpu {
        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
            ids.surface_id,
            &mut window.swapchain,
            &mut window.swapchain_generation,
            &mut window.targets,
            phys_w,
            phys_h,
        )?
        else {
            // Keep `dirty = true` and `pending_serial` intact so the next `BufferReleased` retries.
            return Ok(());
        };

        let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
        let target = window.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");
        gpu.renderer.begin_frame(target, config.theme.background);
        if window.layout_dirty
            || !window.view.paint_scroll_only(
                &mut gpu.renderer,
                &mut gpu.text,
                config,
                phys_w,
                phys_h,
                scale,
            )
        {
            window.view.paint(
                &mut gpu.renderer,
                &mut gpu.text,
                config,
                compositor,
                dbus,
                audio,
                about,
                desktop,
                &window.status,
                phys_w,
                phys_h,
                scale,
            );
        }
        gpu.renderer.end_frame();

        if !window.frame_pending {
            client.request_frame(ids.surface_id);
            window.frame_pending = true;
        }

        let wl_buffer_id = window.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_xdg_buffer(
            ids,
            window.pending_serial.take(),
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        let mut buf = client
            .create_solid_shm_buffer(phys_w, phys_h, config.theme.background)
            .map_err(|e| format!("create_solid_shm_buffer: {e}"))?;
        buf.busy = true;
        if !window.frame_pending {
            client.request_frame(ids.surface_id);
            window.frame_pending = true;
        }
        client.present_xdg_buffer(
            ids,
            window.pending_serial.take(),
            buf.buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
        window.shm_buffers.push(buf);
    }

    window.dirty = false;
    window.layout_dirty = false;
    Ok(())
}

fn reload_compositor_settings(
    tema_config_path: &Path,
    compositor_ui: &mut CompositorUiData,
) -> bool {
    match read_compositor_settings(tema_config_path) {
        Ok(new_settings) => {
            if new_settings != compositor_ui.settings {
                compositor_ui.settings = new_settings;
                return true;
            }
        }
        Err(err) => {
            log::warn!("failed to reload compositor config {}: {err}", tema_config_path.display());
        }
    }
    false
}

fn min_timeout(acc: &mut Option<u64>, ms: u64) {
    *acc = Some(match *acc {
        Some(cur) => cur.min(ms),
        None => ms,
    });
}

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

/// Milliseconds until the next 1-second display-revert countdown tick or final auto-revert.
fn ms_until_display_revert_tick(deadline: Instant, now: Instant) -> u64 {
    let rem_ms = ms_until_deadline(deadline, now);
    if rem_ms == 0 {
        0
    } else {
        ((rem_ms - 1) % 1000) + 1
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SettingsPollDeadlines {
    spinner_next: Option<Instant>,
    wifi_connect_next: Option<Instant>,
    vpn_poll_next: Option<Instant>,
    wifi_scan_deadline: Option<Instant>,
    printer_jobs_next: Option<Instant>,
    ipc_reconnect_ms: Option<u64>,
    display_revert_deadline: Option<Instant>,
    has_buffered_wayland_events: bool,
}

fn compute_settings_poll_timeout_ms(d: &SettingsPollDeadlines, now: Instant) -> Option<u64> {
    if d.has_buffered_wayland_events {
        return Some(0);
    }
    let mut timeout_ms: Option<u64> = None;
    if let Some(t) = d.spinner_next {
        min_timeout(&mut timeout_ms, ms_until_deadline(t, now));
    }
    if let Some(t) = d.wifi_connect_next {
        min_timeout(&mut timeout_ms, ms_until_deadline(t, now));
    }
    if let Some(t) = d.vpn_poll_next {
        min_timeout(&mut timeout_ms, ms_until_deadline(t, now));
    }
    if let Some(t) = d.wifi_scan_deadline {
        min_timeout(&mut timeout_ms, ms_until_deadline(t, now));
    }
    if let Some(t) = d.printer_jobs_next {
        min_timeout(&mut timeout_ms, ms_until_deadline(t, now));
    }
    if let Some(ms) = d.ipc_reconnect_ms {
        min_timeout(&mut timeout_ms, ms);
    }
    if let Some(t) = d.display_revert_deadline {
        min_timeout(&mut timeout_ms, ms_until_display_revert_tick(t, now));
    }
    timeout_ms
}

fn run_settings(opts: CliOptions) -> Result<(), String> {
    let (sig_read_fd, sig_write_fd) = create_nonblocking_pipe()?;
    struct SignalPipeGuard;
    impl Drop for SignalPipeGuard {
        fn drop(&mut self) {
            SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::Release);
        }
    }
    let _signal_pipe_guard = SignalPipeGuard;
    install_signal_handlers(sig_write_fd.as_fd())?;
    let (bg_wake_read, bg_wake_write) = create_nonblocking_pipe()?;
    let bg_wake_write = Arc::new(bg_wake_write);

    let mut config = match config::load_from_path(&opts.config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::warn!(
                "failed to load config {}: {err}; falling back to defaults",
                opts.config_path.display()
            );
            ShellConfig::default()
        }
    };
    let mut shell_watcher = match ConfigWatcher::new(opts.config_path.clone()) {
        Ok(watcher) => Some(watcher),
        Err(err) => {
            log::warn!(
                "failed to initialize config watcher for {}: {err}; continuing without hot-reload",
                opts.config_path.display()
            );
            None
        }
    };

    let compositor_settings = match read_compositor_settings(&opts.tema_config_path) {
        Ok(settings) => settings,
        Err(err) => {
            log::warn!(
                "failed to load compositor config {}: {err}; falling back to defaults",
                opts.tema_config_path.display()
            );
            CompositorSettings::default()
        }
    };
    let mut tema_ipc = TemaIpcClient::connect_default();
    let mut compositor_ui = CompositorUiData {
        settings: compositor_settings,
        outputs: Vec::new(),
        ipc_connected: false,
        selected_output: None,
        display_revert_secs_left: None,
    };
    let mut pending_display_revert: Option<(CompositorSettingsPatch, Instant)> = None;
    sync_compositor_from_ipc(&mut compositor_ui, &tema_ipc);

    let same_config_path = opts.config_path == opts.tema_config_path;
    let mut tema_watcher = if same_config_path {
        None
    } else {
        match ConfigWatcher::new(opts.tema_config_path.clone()) {
            Ok(watcher) => Some(watcher),
            Err(err) => {
                log::warn!(
                    "failed to initialize compositor config watcher for {}: {err}; continuing without hot-reload",
                    opts.tema_config_path.display()
                );
                None
            }
        }
    };

    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;
    let ids = client
        .create_xdg_toplevel(WINDOW_TITLE, WINDOW_APP_ID, MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        .map_err(|e| format!("create_xdg_toplevel: {e}"))?;

    // Declare `gpu` before `window` so local reverse drop order drops `window` before `gpu`.
    let mut gpu = init_gpu(&client, &config.theme.font, config.theme.text_rendering);
    let mut window = WindowState::new();
    if let Some(page) = opts.initial_page {
        window.view.set_active_page(page);
    }

    let dbus = DbusRuntime::start_settings_client();
    if opts.initial_page == Some(SettingsPage::Wifi) {
        dbus.send_vpn(VpnCommand::RefreshAll);
        dbus.send_firewall(FirewallCommand::Refresh);
    } else if opts.initial_page == Some(SettingsPage::Locale) {
        dbus.send_locale(LocaleCommand::Refresh);
    } else if opts.initial_page == Some(SettingsPage::UsersAbout) {
        dbus.send_fingerprint(FingerprintCommand::Refresh);
    } else if opts.initial_page == Some(SettingsPage::Firmware) {
        dbus.send_firmware(FirmwareCommand::Refresh);
    } else if opts.initial_page == Some(SettingsPage::Privacy) {
        dbus.send_permission(PermissionCommand::Refresh);
    } else if opts.initial_page == Some(SettingsPage::Sharing) {
        dbus.send_sharing(SharingCommand::Refresh);
    } else if opts.initial_page == Some(SettingsPage::Printers) {
        dbus.send_printer(PrinterCommand::Refresh);
    }
    let mut dbus_snap = dbus.snapshot();

    let audio = AudioBackend::start();
    let mut audio_snap: AudioState = audio.state();
    let ddc = DdcRuntime::start();
    let mut ddc_snap = ddc.snapshot();
    window.view.set_ddc(ddc_snap.clone());
    let mut last_ddc_hints: Option<Vec<ExternalOutputHint>> = None;
    if opts.initial_page == Some(SettingsPage::Displays) {
        sync_ddc_outputs(&ddc, &compositor_ui.outputs, &mut last_ddc_hints, false);
    }
    let about_info = SystemAboutInfo::collect();

    let mut desktop_ui = DesktopUiData {
        dnd: query_shell_dnd(),
        default_apps: default_apps::read_default_apps(),
        notification_apps: query_shell_notification_apps(),
        ..Default::default()
    };
    if opts.initial_page == Some(SettingsPage::StartupApps) {
        load_startup_apps_data(&mut desktop_ui);
    } else if opts.initial_page == Some(SettingsPage::Privacy) {
        ensure_installed_apps_loaded(&mut desktop_ui);
    }

    let mut last_scroll_tick = Instant::now();
    let mut last_spinner_tick = Instant::now();
    let mut spinner_frame: u8 = 0;
    let mut wifi_scan_deadline: Option<Instant> = None;
    let mut last_wifi_connect_poll = Instant::now();
    let mut last_printer_jobs_poll = Instant::now();
    let mut last_vpn_poll = Instant::now();
    let (weather_search_tx, weather_search_rx) =
        mpsc::channel::<(u64, Result<Vec<GeoSearchResult>, String>)>();
    let mut weather_search_seq: u64 = 0;
    let (wallpaper_pick_tx, wallpaper_pick_rx) =
        mpsc::channel::<Result<Option<WallpaperMode>, String>>();
    let loop_result: Result<(), String> = 'main_loop: loop {
        if !RUNNING.load(Ordering::SeqCst) {
            break 'main_loop Ok(());
        }

        if let Err(err) = client.flush() {
            break 'main_loop Err(format!("Wayland flush: {err}"));
        }

        let wl_events = if client.has_pending_write() {
            PollFlags::POLLIN | PollFlags::POLLOUT
        } else {
            PollFlags::POLLIN
        };
        let wl_fd = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
        let shell_watcher_fd = shell_watcher
            .as_ref()
            .map(|w| unsafe { BorrowedFd::borrow_raw(w.as_raw_fd()) });
        let tema_watcher_fd = tema_watcher
            .as_ref()
            .map(|w| unsafe { BorrowedFd::borrow_raw(w.as_raw_fd()) });
        let ipc_fd = tema_ipc
            .as_raw_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let dbus_fd = dbus
            .wakeup_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let audio_fd = audio
            .wakeup_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let ddc_fd = ddc
            .wakeup_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let reaper_fd = tema_shell::reaper::global()
            .poll_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let mut pollfds = Vec::with_capacity(10);
        pollfds.push(PollFd::new(wl_fd, wl_events));
        pollfds.push(PollFd::new(sig_read_fd.as_fd(), PollFlags::POLLIN));
        pollfds.push(PollFd::new(bg_wake_read.as_fd(), PollFlags::POLLIN));
        if let Some(fd) = shell_watcher_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = tema_watcher_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = ipc_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = dbus_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = audio_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = ddc_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        let reaper_poll_idx = reaper_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });

        let now = Instant::now();
        let scanning_active = (window.view.active_page() == SettingsPage::Wifi
            && (dbus_snap.wifi.scanning
                || dbus_snap.wifi.connecting_ssid.is_some()
                || dbus_snap.wifi.busy_vpn.is_some()
                || dbus_snap.wifi.vpns.iter().any(|v| {
                    v.state.is_connecting() || v.state == VpnConnectionState::Deactivating
                })
                || dbus_snap.vpn.tailscale.busy_op.is_some()
                || dbus_snap.vpn.mullvad.busy_op.is_some()
                || dbus_snap.vpn.warp.busy_op.is_some()
                || matches!(
                    dbus_snap.vpn.mullvad.state,
                    MullvadConnectionState::Connecting | MullvadConnectionState::Disconnecting
                )
                || matches!(
                    dbus_snap.vpn.warp.state,
                    WarpConnectionState::Connecting | WarpConnectionState::Disconnecting
                )))
            || (window.view.active_page() == SettingsPage::Bluetooth
                && (dbus_snap.bluetooth.discovering
                    || dbus_snap.bluetooth.busy_device.is_some()
                    || dbus_snap.bluetooth.power_busy
                    || dbus_snap.bluetooth.power_state.is_transitioning()))
            || (window.view.active_page() == SettingsPage::Printers
                && (dbus_snap.printers.busy
                    || dbus_snap.printers.discovering
                    || dbus_snap.printers.ppds_loading
                    || dbus_snap.printers.options_loading_for.is_some()))
            || (window.view.active_page() == SettingsPage::Firmware && dbus_snap.firmware.busy);
        let wifi_connect_active = window.view.active_page() == SettingsPage::Wifi
            && (dbus_snap.wifi.connecting_ssid.is_some()
                || dbus_snap.wifi.busy_vpn.is_some()
                || dbus_snap.wifi.vpns.iter().any(|v| {
                    v.state.is_connecting() || v.state == VpnConnectionState::Deactivating
                }));
        let vpn_poll_active = window.view.active_page() == SettingsPage::Wifi && {
            let (ts, mv, wp) = vpn_backends_needing_poll(&dbus_snap.vpn);
            ts || mv || wp
        };
        let printer_jobs_active = window.view.active_page() == SettingsPage::Printers
            && !dbus_snap.printers.jobs.is_empty();
        let deadlines = SettingsPollDeadlines {
            spinner_next: scanning_active.then_some(last_spinner_tick + Duration::from_millis(90)),
            wifi_connect_next: wifi_connect_active
                .then_some(last_wifi_connect_poll + Duration::from_secs(2)),
            vpn_poll_next: vpn_poll_active.then_some(last_vpn_poll + Duration::from_secs(2)),
            wifi_scan_deadline,
            printer_jobs_next: printer_jobs_active
                .then_some(last_printer_jobs_poll + Duration::from_secs(2)),
            ipc_reconnect_ms: tema_ipc.ms_until_reconnect(now),
            display_revert_deadline: pending_display_revert.as_ref().map(|(_, d)| *d),
            has_buffered_wayland_events: client.has_buffered_events(),
        };
        let poll_timeout = match compute_settings_poll_timeout_ms(&deadlines, now) {
            None => PollTimeout::NONE,
            Some(ms) => PollTimeout::try_from(ms).unwrap_or(PollTimeout::MAX),
        };

        match poll(&mut pollfds, poll_timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => break 'main_loop Err(format!("poll failed: {e}")),
        }

        let sig_pipe_ready = pollfds[1]
            .revents()
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        let bg_wake_ready = pollfds[2]
            .revents()
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        let reaper_ready = reaper_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        drop(pollfds);

        if sig_pipe_ready {
            drain_pipe(sig_read_fd.as_fd());
        }
        if bg_wake_ready {
            drain_pipe(bg_wake_read.as_fd());
        }
        if reaper_ready {
            let _ = tema_shell::reaper::global().reap_ready();
        }

        if !RUNNING.load(Ordering::SeqCst) {
            break 'main_loop Ok(());
        }

        let now = Instant::now();
        if scanning_active
            && now.saturating_duration_since(last_spinner_tick) >= Duration::from_millis(90)
        {
            spinner_frame = spinner_frame.wrapping_add(1);
            window.view.set_spinner_frame(spinner_frame);
            last_spinner_tick = now;
            window.dirty = true;
            window.layout_dirty = true;
        }
        if wifi_connect_active
            && now.saturating_duration_since(last_wifi_connect_poll) >= Duration::from_secs(2)
        {
            dbus.send_network(NetworkCommand::Refresh);
            last_wifi_connect_poll = now;
        }
        if window.view.active_page() == SettingsPage::Wifi
            && now.saturating_duration_since(last_vpn_poll) >= Duration::from_secs(2)
        {
            let (ts, mv, wp) = vpn_backends_needing_poll(&dbus_snap.vpn);
            if ts {
                dbus.send_vpn(VpnCommand::RefreshTailscale);
            }
            if mv {
                dbus.send_vpn(VpnCommand::RefreshMullvad);
            }
            if wp {
                dbus.send_vpn(VpnCommand::RefreshWarp);
            }
            if ts || mv || wp {
                last_vpn_poll = now;
            }
        }
        if let Some(deadline) = wifi_scan_deadline {
            if now >= deadline {
                wifi_scan_deadline = None;
                dbus.send_network(NetworkCommand::Refresh);
            }
        }
        if printer_jobs_active
            && now.saturating_duration_since(last_printer_jobs_poll) >= Duration::from_secs(2)
        {
            dbus.send_printer(PrinterCommand::RefreshJobs);
            last_printer_jobs_poll = now;
        }
        let ipc_changed = tema_ipc.try_connect(now) | tema_ipc.drain_events(now);
        if ipc_changed || compositor_ui.ipc_connected != tema_ipc.is_connected() {
            sync_compositor_from_ipc(&mut compositor_ui, &tema_ipc);
            if window.view.active_page() == SettingsPage::Displays {
                sync_ddc_outputs(&ddc, &compositor_ui.outputs, &mut last_ddc_hints, false);
            }
            window.dirty = true;
            window.layout_dirty = true;
        }

        if dbus.drain_wakeup() {
            let next_snap = dbus.snapshot();
            if !std::sync::Arc::ptr_eq(&next_snap, &dbus_snap) && next_snap != dbus_snap {
                dbus_snap = next_snap;
                if !dbus_snap.wifi.scanning {
                    wifi_scan_deadline = None;
                }
                if window
                    .view
                    .sync_bluetooth_pairing_modal(dbus_snap.bluetooth.pending_pairing.as_ref())
                {
                    window.dragging_slider = None;
                }
                window.dirty = true;
                window.layout_dirty = true;
            }
        }

        while let Ok((seq, res)) = weather_search_rx.try_recv() {
            if seq == weather_search_seq {
                window.view.set_weather_search_results(res);
                window.dirty = true;
                window.layout_dirty = true;
            }
        }

        while let Ok(res) = wallpaper_pick_rx.try_recv() {
            match res {
                Ok(Some(mode)) => {
                    let patch =
                        ShellSettingsPatch { wallpaper: Some(Some(mode)), ..Default::default() };
                    apply_shell_patch(
                        &patch,
                        &mut config,
                        &opts.config_path,
                        is_unified_config_path(&opts.config_path, &opts.tema_config_path),
                        &mut window.status,
                    );
                    window.dirty = true;
                    window.layout_dirty = true;
                }
                Ok(None) => {}
                Err(err) => {
                    window.status = SettingsStatus { message: Some(err), is_error: true };
                    window.dirty = true;
                    window.layout_dirty = true;
                }
            }
        }

        if audio.drain_wakeup() {
            let next_snap = audio.state();
            if next_snap != audio_snap {
                audio_snap = next_snap;
                window.dirty = true;
                window.layout_dirty = true;
            }
        }

        if ddc.drain_wakeup() {
            let next_snap = ddc.snapshot();
            if next_snap != ddc_snap {
                ddc_snap = next_snap;
                window.view.set_ddc(ddc_snap.clone());
                window.dirty = true;
                window.layout_dirty = true;
            }
        }

        if let Some(watcher) = shell_watcher.as_mut() {
            if watcher.drain_changed() {
                match config::load_from_path(&opts.config_path) {
                    Ok(new_cfg) => {
                        if new_cfg != config {
                            config = new_cfg;
                            if let Some(gpu) = gpu.as_mut() {
                                gpu.renderer.set_text_rendering(config.theme.text_rendering);
                                gpu.text.set_text_rendering(config.theme.text_rendering);
                                gpu.text.ensure_font_family(&config.theme.font);
                            }
                            window.dirty = true;
                            window.layout_dirty = true;
                        }
                    }
                    Err(err) => {
                        log::warn!("failed to reload config {}: {err}", opts.config_path.display());
                    }
                }
                if same_config_path
                    && reload_compositor_settings(&opts.tema_config_path, &mut compositor_ui)
                {
                    window.dirty = true;
                    window.layout_dirty = true;
                }
            }
        }

        if let Some(watcher) = tema_watcher.as_mut() {
            if watcher.drain_changed()
                && reload_compositor_settings(&opts.tema_config_path, &mut compositor_ui)
            {
                window.dirty = true;
                window.layout_dirty = true;
            }
        }

        let events = match client.dispatch_pending() {
            Ok(events) => events,
            Err(err) => break 'main_loop Err(format!("Wayland dispatch: {err}")),
        };

        for event in events {
            match event {
                ShellEvent::XdgToplevelConfigured { surface_id, serial, width, height }
                    if surface_id == ids.surface_id =>
                {
                    let (w, h) =
                        resolve_configured_size(width, height, window.logical_w, window.logical_h);
                    window.logical_w = w;
                    window.logical_h = h;
                    window.configured = true;
                    window.pending_serial = Some(serial);
                    window.dirty = true;
                    window.layout_dirty = true;
                }
                ShellEvent::FractionalScale { surface_id, scale_120 }
                    if surface_id == ids.surface_id =>
                {
                    window.scale_120 = scale_120;
                    window.dirty = true;
                    window.layout_dirty = true;
                }
                ShellEvent::BufferReleased { buffer_id } => {
                    if gpu.is_some() {
                        window.swapchain.mark_released(buffer_id);
                    } else if let Some(pos) = window
                        .shm_buffers
                        .iter()
                        .position(|buf| buf.buffer_id == buffer_id)
                    {
                        window.shm_buffers.remove(pos);
                        client.destroy_buffer(buffer_id);
                    }
                }
                ShellEvent::XdgToplevelClosed { surface_id } if surface_id == ids.surface_id => {
                    break 'main_loop Ok(());
                }
                ShellEvent::Key { keysym, utf8, pressed: true, modifiers } => {
                    match window.view.handle_key(keysym, &utf8, modifiers) {
                        SettingsKeyOutcome::Redraw => {
                            window.dirty = true;
                            window.layout_dirty = true;
                        }
                        SettingsKeyOutcome::Action(action) => {
                            match action {
                                act @ (SettingsAction::ConfirmBluetoothPairing { .. }
                                | SettingsAction::CancelBluetoothPairing(_)) => {
                                    handle_bluetooth_action(act, &dbus, &mut window);
                                }
                                act @ SettingsAction::RebindShortcut { .. } => {
                                    handle_shortcut_rebind_action(
                                        act,
                                        &mut config,
                                        &opts.config_path,
                                        &mut compositor_ui,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                        &mut window,
                                    );
                                }
                                SettingsAction::SubmitAddNotificationApp => {
                                    handle_submit_add_notification_app(
                                        &mut window,
                                        &mut config,
                                        &mut compositor_ui,
                                        &opts.config_path,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                    );
                                }
                                SettingsAction::SubmitNotificationSoundFile => {
                                    handle_submit_notification_sound_file(
                                        &mut window,
                                        &mut config,
                                        &mut compositor_ui,
                                        &opts.config_path,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                    );
                                }
                                act @ (SettingsAction::SubmitAddPrinter
                                | SettingsAction::SubmitPrinterOptions
                                | SettingsAction::SubmitPrinterDetails) => {
                                    handle_printer_action(act, &dbus, &dbus_snap, &mut window);
                                }
                                act @ (SettingsAction::ToggleAutostartEntry { .. }
                                | SettingsAction::RemoveAutostartEntry(_)
                                | SettingsAction::AddAutostartFromApp { .. }
                                | SettingsAction::OpenAddAutostartModal
                                | SettingsAction::FocusAddAutostartField(_)
                                | SettingsAction::SubmitAddAutostart) => {
                                    handle_autostart_action(act, &mut desktop_ui, &mut window);
                                }
                                act @ (SettingsAction::SelectFirewallZone(_)
                                | SettingsAction::SetFirewallPanicMode(_)
                                | SettingsAction::ToggleFirewallService { .. }
                                | SettingsAction::OpenAddFirewallPortModal(_)
                                | SettingsAction::SetFirewallModalProtocol(_)
                                | SettingsAction::SubmitAddFirewallPort
                                | SettingsAction::RemoveFirewallPort { .. }
                                | SettingsAction::RefreshFirewall) => {
                                    handle_firewall_action(act, &dbus, &mut window);
                                }
                                SettingsAction::OpenWeatherLocationModal => {
                                    window.view.open_weather_location_modal();
                                    window.dragging_slider = None;
                                }
                                SettingsAction::SearchWeatherLocation => {
                                    start_weather_location_search(
                                        &mut window,
                                        Arc::clone(&bg_wake_write),
                                        &weather_search_tx,
                                        &mut weather_search_seq,
                                    );
                                }
                                act @ SettingsAction::SelectWeatherLocation { .. } => {
                                    window.view.close_modal();
                                    apply_setting_action(
                                        act,
                                        &mut config,
                                        &opts.config_path,
                                        &mut compositor_ui,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                        &mut window.status,
                                    );
                                }
                                act => handle_wifi_action(act, &dbus, &mut window),
                            }
                            window.dirty = true;
                            window.layout_dirty = true;
                        }
                        SettingsKeyOutcome::Unhandled => {
                            if keysym == xkbcommon::xkb::keysyms::KEY_Escape {
                                break 'main_loop Ok(());
                            }
                        }
                    }
                }
                ShellEvent::PointerEnter { surface_id, serial, x, y }
                    if surface_id == ids.surface_id =>
                {
                    window.pointer_pos = Some((x, y));
                    window.pointer_enter_serial = Some(serial);
                    window.last_cursor_shape = None;
                    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                    let phys_x = x as f32 * scale;
                    let phys_y = y as f32 * scale;
                    if window.view.set_hovered(phys_x, phys_y) {
                        window.dirty = true;
                        window.layout_dirty = true;
                    }
                    update_settings_cursor_shape(&mut client, &mut window, phys_x, phys_y);
                }
                ShellEvent::PointerLeave { surface_id } if surface_id == ids.surface_id => {
                    window.pointer_pos = None;
                    window.pointer_enter_serial = None;
                    window.last_cursor_shape = None;
                    window.dragging_slider = None;
                    if window.view.end_scrollbar_drag() {
                        window.dirty = true;
                        window.layout_dirty = true;
                    }
                    if window.view.clear_hover() {
                        window.dirty = true;
                        window.layout_dirty = true;
                    }
                }
                ShellEvent::PointerMotion { surface_id, x, y } if surface_id == ids.surface_id => {
                    window.pointer_pos = Some((x, y));
                    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                    let phys_x = x as f32 * scale;
                    let phys_y = y as f32 * scale;
                    if window.view.is_dragging_scrollbar() {
                        window.dirty |= window.view.drag_scrollbar_to(phys_y);
                    } else if let Some(slider) = window.dragging_slider {
                        if let Some(act) = window.view.slider_value_for_x(slider, phys_x) {
                            let changed = match act {
                                act @ (SettingsAction::SetOutputVolume(_)
                                | SettingsAction::SetInputVolume(_)) => {
                                    handle_sound_action(&audio, &audio_snap, act)
                                }
                                act @ (SettingsAction::SetBrightnessPct(_)
                                | SettingsAction::SetDdcBrightnessPct { .. }) => {
                                    handle_power_action(
                                        &dbus,
                                        &dbus_snap,
                                        &ddc,
                                        &mut ddc_snap,
                                        &mut window.view,
                                        act,
                                    )
                                }
                                other => apply_setting_action(
                                    other,
                                    &mut config,
                                    &opts.config_path,
                                    &mut compositor_ui,
                                    &opts.tema_config_path,
                                    Some(&tema_ipc),
                                    &mut window.status,
                                ),
                            };
                            if changed {
                                window.dirty = true;
                                window.layout_dirty = true;
                            }
                        }
                    } else if window.view.set_hovered(phys_x, phys_y) {
                        window.dirty = true;
                        window.layout_dirty = true;
                    }
                    update_settings_cursor_shape(&mut client, &mut window, phys_x, phys_y);
                }
                ShellEvent::PointerButton { surface_id, button, pressed } => {
                    if !pressed {
                        window.dragging_slider = None;
                        if window.view.end_scrollbar_drag() {
                            window.dirty = true;
                            window.layout_dirty = true;
                            if let Some((x, y)) = window.pointer_pos {
                                let scale =
                                    effective_scale(ids.viewport_id.is_some(), window.scale_120);
                                update_settings_cursor_shape(
                                    &mut client,
                                    &mut window,
                                    x as f32 * scale,
                                    y as f32 * scale,
                                );
                            }
                        }
                    } else if surface_id == ids.surface_id && button == wl_pointer::BTN_LEFT {
                        let Some((x, y)) = window.pointer_pos else {
                            continue;
                        };
                        let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                        let phys_x = x as f32 * scale;
                        let phys_y = y as f32 * scale;
                        if window.view.begin_scrollbar_drag(phys_x, phys_y) {
                            window.dragging_slider = None;
                            window.dirty = true;
                            window.layout_dirty = true;
                            update_settings_cursor_shape(&mut client, &mut window, phys_x, phys_y);
                        } else if let Some((slider, act)) = window.view.slider_at(phys_x, phys_y) {
                            window.dragging_slider = Some(slider);
                            let changed = match act {
                                act @ (SettingsAction::SetOutputVolume(_)
                                | SettingsAction::SetInputVolume(_)) => {
                                    handle_sound_action(&audio, &audio_snap, act)
                                }
                                act @ (SettingsAction::SetBrightnessPct(_)
                                | SettingsAction::SetDdcBrightnessPct { .. }) => {
                                    handle_power_action(
                                        &dbus,
                                        &dbus_snap,
                                        &ddc,
                                        &mut ddc_snap,
                                        &mut window.view,
                                        act,
                                    )
                                }
                                other => apply_setting_action(
                                    other,
                                    &mut config,
                                    &opts.config_path,
                                    &mut compositor_ui,
                                    &opts.tema_config_path,
                                    Some(&tema_ipc),
                                    &mut window.status,
                                ),
                            };
                            if changed {
                                window.dirty = true;
                                window.layout_dirty = true;
                            }
                        } else if let Some(action) = window.view.hit_test(phys_x, phys_y) {
                            match action {
                                SettingsAction::ToggleDropdown(id) => {
                                    window.view.toggle_dropdown(id);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                    continue;
                                }
                                SettingsAction::CloseDropdown => {
                                    if window.view.close_dropdown() {
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                            if window.view.close_dropdown() {
                                window.dirty = true;
                                window.layout_dirty = true;
                            }
                            match action {
                                SettingsAction::PickWallpaperImage => {
                                    spawn_wallpaper_picker(
                                        false,
                                        wallpaper_pick_tx.clone(),
                                        Arc::clone(&bg_wake_write),
                                    );
                                }
                                SettingsAction::PickWallpaperDirectory => {
                                    spawn_wallpaper_picker(
                                        true,
                                        wallpaper_pick_tx.clone(),
                                        Arc::clone(&bg_wake_write),
                                    );
                                }
                                SettingsAction::SelectPage(page) => {
                                    let prev = window.view.active_page();
                                    window.view.set_active_page(page);
                                    if prev == SettingsPage::UsersAbout
                                        && page != SettingsPage::UsersAbout
                                    {
                                        dbus.send_fingerprint(FingerprintCommand::CancelAndRelease);
                                    }
                                    if prev == SettingsPage::Bluetooth
                                        && page != SettingsPage::Bluetooth
                                        && dbus_snap.bluetooth.discovery_owned
                                    {
                                        dbus.send_bluetooth(BluetoothCommand::StopDiscovery);
                                    }
                                    if page == SettingsPage::Wifi {
                                        dbus.send_network(NetworkCommand::Refresh);
                                        dbus.send_vpn(VpnCommand::RefreshAll);
                                        dbus.send_firewall(FirewallCommand::Refresh);
                                    } else if page == SettingsPage::Bluetooth {
                                        dbus.send_bluetooth(BluetoothCommand::Refresh);
                                    } else if page == SettingsPage::Printers {
                                        dbus.send_printer(PrinterCommand::Refresh);
                                        last_printer_jobs_poll = Instant::now();
                                    } else if page == SettingsPage::Power {
                                        dbus.send_system(SystemCommand::RefreshPowerProfile);
                                    } else if page == SettingsPage::Displays {
                                        dbus.send_system(SystemCommand::RefreshBrightness);
                                        sync_ddc_outputs(
                                            &ddc,
                                            &compositor_ui.outputs,
                                            &mut last_ddc_hints,
                                            true,
                                        );
                                    } else if page == SettingsPage::DateTime {
                                        dbus.send_system(SystemCommand::RefreshDateTime);
                                    } else if page == SettingsPage::Locale {
                                        dbus.send_locale(LocaleCommand::Refresh);
                                    } else if page == SettingsPage::UsersAbout {
                                        if prev != SettingsPage::UsersAbout {
                                            dbus.send_fingerprint(FingerprintCommand::Refresh);
                                        }
                                    } else if should_refresh_firmware_on_page_select(
                                        page,
                                        &dbus_snap.firmware,
                                    ) {
                                        dbus.send_firmware(FirmwareCommand::Refresh);
                                    } else if page == SettingsPage::Sharing {
                                        dbus.send_sharing(SharingCommand::Refresh);
                                    } else if page == SettingsPage::Notifications {
                                        desktop_ui.dnd = query_shell_dnd();
                                        desktop_ui.notification_apps =
                                            query_shell_notification_apps();
                                    } else if page == SettingsPage::DefaultApps {
                                        desktop_ui.default_apps = default_apps::read_default_apps();
                                    } else if page == SettingsPage::StartupApps {
                                        load_startup_apps_data(&mut desktop_ui);
                                    } else if page == SettingsPage::Privacy {
                                        ensure_installed_apps_loaded(&mut desktop_ui);
                                        dbus.send_permission(PermissionCommand::Refresh);
                                    }
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::CloseWindow => break 'main_loop Ok(()),
                                SettingsAction::DragWindow => {
                                    if let Some(serial) = client.last_pointer_button_serial() {
                                        client.start_xdg_move(ids.toplevel_id, serial);
                                    }
                                }
                                act @ (SettingsAction::ToggleWifi(_)
                                | SettingsAction::ScanWifi
                                | SettingsAction::ConnectWifi { .. }
                                | SettingsAction::DisconnectWifi
                                | SettingsAction::CancelWifiConnect
                                | SettingsAction::DismissWifiError
                                | SettingsAction::ForgetWifi(_)
                                | SettingsAction::ConnectVpn(_)
                                | SettingsAction::DisconnectVpn(_)
                                | SettingsAction::CancelVpnConnect(_)
                                | SettingsAction::ClearVpnError
                                | SettingsAction::OpenImportVpnModal
                                | SettingsAction::SetImportVpnKind(_)
                                | SettingsAction::SubmitImportVpn
                                | SettingsAction::SetVpnAutoconnect { .. }
                                | SettingsAction::RequestRemoveVpn(_)
                                | SettingsAction::CancelRemoveVpn
                                | SettingsAction::ConfirmRemoveVpn(_)
                                | SettingsAction::TailscaleSetRunning(_)
                                | SettingsAction::TailscaleLogin
                                | SettingsAction::OpenTailscaleAuthUrl(_)
                                | SettingsAction::TailscaleSetExitNode(_)
                                | SettingsAction::TailscaleSetExitNodeAllowLan(_)
                                | SettingsAction::TailscaleSetCorpDns(_)
                                | SettingsAction::TailscaleSetRouteAll(_)
                                | SettingsAction::TailscaleSetShieldsUp(_)
                                | SettingsAction::TailscaleSwitchProfile(_)
                                | SettingsAction::ClearTailscaleError
                                | SettingsAction::ToggleTailscalePeers
                                | SettingsAction::CopyToClipboard(_)
                                | SettingsAction::MullvadConnect
                                | SettingsAction::MullvadDisconnect
                                | SettingsAction::MullvadSetCountry(_)
                                | SettingsAction::MullvadSetLockdown(_)
                                | SettingsAction::MullvadSetQuantum(_)
                                | SettingsAction::ClearMullvadError
                                | SettingsAction::WarpConnect
                                | SettingsAction::WarpDisconnect
                                | SettingsAction::WarpSetMode(_)
                                | SettingsAction::ClearWarpError
                                | SettingsAction::SubmitWifiPassword
                                | SettingsAction::CancelModal
                                | SettingsAction::ToggleShowPassword) => {
                                    if matches!(act, SettingsAction::ScanWifi) {
                                        wifi_scan_deadline =
                                            Some(Instant::now() + Duration::from_secs(4));
                                    }
                                    handle_wifi_action(act, &dbus, &mut window);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                act @ (SettingsAction::SelectFirewallZone(_)
                                | SettingsAction::SetFirewallPanicMode(_)
                                | SettingsAction::ToggleFirewallService { .. }
                                | SettingsAction::OpenAddFirewallPortModal(_)
                                | SettingsAction::SetFirewallModalProtocol(_)
                                | SettingsAction::SubmitAddFirewallPort
                                | SettingsAction::RemoveFirewallPort { .. }
                                | SettingsAction::RefreshFirewall) => {
                                    handle_firewall_action(act, &dbus, &mut window);
                                }
                                act @ (SettingsAction::ToggleBluetooth(_)
                                | SettingsAction::ToggleBluetoothScan
                                | SettingsAction::ConnectBluetooth(_)
                                | SettingsAction::DisconnectBluetooth(_)
                                | SettingsAction::PairBluetooth(_)
                                | SettingsAction::SetBluetoothTrusted { .. }
                                | SettingsAction::RemoveBluetooth(_)
                                | SettingsAction::CancelBluetoothOp(_)
                                | SettingsAction::SetBluetoothBlocked { .. }
                                | SettingsAction::SetBluetoothDiscoverable(_)
                                | SettingsAction::ClearBluetoothError
                                | SettingsAction::ConfirmBluetoothPairing { .. }
                                | SettingsAction::CancelBluetoothPairing(_)) => {
                                    handle_bluetooth_action(act, &dbus, &mut window);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                act @ (SettingsAction::RefreshPrinters
                                | SettingsAction::OpenAddPrinterModal
                                | SettingsAction::DiscoverPrinters
                                | SettingsAction::SelectDiscoveredPrinter { .. }
                                | SettingsAction::FocusAddPrinterField(_)
                                | SettingsAction::SubmitAddPrinter
                                | SettingsAction::SetDefaultPrinter(_)
                                | SettingsAction::SetPrinterEnabled { .. }
                                | SettingsAction::PrintTestPage(_)
                                | SettingsAction::RequestRemovePrinter(_)
                                | SettingsAction::CancelRemovePrinter
                                | SettingsAction::ConfirmRemovePrinter(_)
                                | SettingsAction::CancelPrintJob(_)
                                | SettingsAction::HoldPrintJob(_)
                                | SettingsAction::ResumePrintJob(_)
                                | SettingsAction::RestartPrintJob(_)
                                | SettingsAction::DismissPrinterFeedback
                                | SettingsAction::OpenPrinterOptions(_)
                                | SettingsAction::SelectPrinterOption { .. }
                                | SettingsAction::SubmitPrinterOptions
                                | SettingsAction::OpenPrinterDetails(_)
                                | SettingsAction::FocusPrinterDetailsField(_)
                                | SettingsAction::TogglePrinterDetailsShared
                                | SettingsAction::SelectPrinterDetailsPpd(_)
                                | SettingsAction::SubmitPrinterDetails
                                | SettingsAction::SelectAddPrinterPpd(_)
                                | SettingsAction::LoadPrinterPpds) => {
                                    handle_printer_action(act, &dbus, &dbus_snap, &mut window);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                act @ (SettingsAction::SetDefaultAudioSink(_)
                                | SettingsAction::SetDefaultAudioSource(_)
                                | SettingsAction::SetOutputVolume(_)
                                | SettingsAction::SetInputVolume(_)
                                | SettingsAction::SetAudioNodeVolume { .. }
                                | SettingsAction::SetAudioNodeMute { .. }) => {
                                    if handle_sound_action(&audio, &audio_snap, act) {
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                act @ (SettingsAction::SetBrightnessPct(_)
                                | SettingsAction::SetDdcBrightnessPct { .. }
                                | SettingsAction::SetPowerProfile(_)) => {
                                    if handle_power_action(
                                        &dbus,
                                        &dbus_snap,
                                        &ddc,
                                        &mut ddc_snap,
                                        &mut window.view,
                                        act,
                                    ) {
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                SettingsAction::SetNtp(enabled) => {
                                    if dbus_snap.datetime.ntp != enabled {
                                        dbus.send_system(SystemCommand::SetNtp(enabled));
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                SettingsAction::SetTimezone(tz) => {
                                    if dbus_snap.datetime.timezone != tz {
                                        dbus.send_system(SystemCommand::SetTimezone(tz));
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                act @ (SettingsAction::SetLocaleLang(_)
                                | SettingsAction::SetLocaleCategory { .. }) => {
                                    if let Some(cmd) =
                                        locale_command_for_action(&act, &dbus_snap.locale)
                                    {
                                        dbus.send_locale(cmd);
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                SettingsAction::LaunchImeConfig(tool) => {
                                    handle_launch_ime_config(&tool, &mut window);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::SelectFingerprintFinger(finger) => {
                                    window.view.set_selected_enroll_finger(finger);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::StartFingerprintEnroll(finger) => {
                                    dbus.send_fingerprint(FingerprintCommand::StartEnroll(finger));
                                }
                                SettingsAction::CancelFingerprintEnroll => {
                                    dbus.send_fingerprint(FingerprintCommand::CancelAndRelease);
                                }
                                SettingsAction::DeleteAllFingerprints => {
                                    dbus.send_fingerprint(FingerprintCommand::DeleteAll);
                                }
                                act @ (SettingsAction::RefreshPermissions
                                | SettingsAction::SetAppPermission { .. }
                                | SettingsAction::SetPortalCameraDenied(_)
                                | SettingsAction::RevokeScreencastTokens) => {
                                    if let Some(cmd) = permission_command_for_action(&act) {
                                        dbus.send_permission(cmd);
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                act @ (SettingsAction::RefreshFirmware
                                | SettingsAction::RefreshFirmwareMetadata
                                | SettingsAction::InstallFirmwareUpdates
                                | SettingsAction::InstallFirmwareDevice(_)) => {
                                    if let Some(cmd) = firmware_action_to_command(&act) {
                                        dbus.send_firmware(cmd);
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                act @ (SettingsAction::RefreshSharing
                                | SettingsAction::ToggleSharingService { .. }) => {
                                    if let Some(cmd) = sharing_command_for_action(&act) {
                                        dbus.send_sharing(cmd);
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                SettingsAction::SetDnd(enabled) => {
                                    match send_ctl_request(
                                        &default_ctl_socket_path(),
                                        &CtlRequest::SetDnd { enabled },
                                    ) {
                                        Ok(CtlReply::Dnd { enabled }) => {
                                            desktop_ui.dnd = Some(enabled);
                                            window.status = SettingsStatus {
                                                message: Some("Saved".into()),
                                                is_error: false,
                                            };
                                        }
                                        Ok(CtlReply::Error { message }) => {
                                            desktop_ui.dnd = None;
                                            window.status = SettingsStatus {
                                                message: Some(message),
                                                is_error: true,
                                            };
                                        }
                                        Ok(_) => {
                                            desktop_ui.dnd = None;
                                            window.status = SettingsStatus {
                                                message: Some(
                                                    "unexpected reply from tema-shell".into(),
                                                ),
                                                is_error: true,
                                            };
                                        }
                                        Err(err) => {
                                            desktop_ui.dnd = None;
                                            window.status = SettingsStatus {
                                                message: Some(err),
                                                is_error: true,
                                            };
                                        }
                                    }
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::SendTestNotification => {
                                    send_ctl_ack_action(
                                        &CtlRequest::SendTestNotification,
                                        "Test notification sent",
                                        &mut desktop_ui,
                                        &mut window,
                                    );
                                }
                                SettingsAction::PreviewNotificationSound => {
                                    send_ctl_ack_action(
                                        &CtlRequest::PreviewNotificationSound,
                                        "Notification sound previewed",
                                        &mut desktop_ui,
                                        &mut window,
                                    );
                                }
                                SettingsAction::OpenAddNotificationAppModal => {
                                    window.view.open_add_notification_app_modal();
                                    window.dragging_slider = None;
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::SubmitAddNotificationApp => {
                                    handle_submit_add_notification_app(
                                        &mut window,
                                        &mut config,
                                        &mut compositor_ui,
                                        &opts.config_path,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                    );
                                }
                                SettingsAction::OpenNotificationSoundFileModal => {
                                    let current = config
                                        .notifications
                                        .sound_file
                                        .as_ref()
                                        .map(|p| p.to_string_lossy().into_owned());
                                    window
                                        .view
                                        .open_notification_sound_file_modal(current.as_deref());
                                    window.dragging_slider = None;
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::SubmitNotificationSoundFile => {
                                    handle_submit_notification_sound_file(
                                        &mut window,
                                        &mut config,
                                        &mut compositor_ui,
                                        &opts.config_path,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                    );
                                }
                                SettingsAction::SetDefaultApp { category, desktop_id } => {
                                    match default_apps::set_default_app(category, &desktop_id) {
                                        Ok(()) => {
                                            desktop_ui.default_apps =
                                                default_apps::read_default_apps();
                                            window.status = SettingsStatus {
                                                message: Some("Saved".into()),
                                                is_error: false,
                                            };
                                        }
                                        Err(err) => {
                                            window.status = SettingsStatus {
                                                message: Some(err),
                                                is_error: true,
                                            };
                                        }
                                    }
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                act @ (SettingsAction::ToggleAutostartEntry { .. }
                                | SettingsAction::RemoveAutostartEntry(_)
                                | SettingsAction::AddAutostartFromApp { .. }
                                | SettingsAction::OpenAddAutostartModal
                                | SettingsAction::FocusAddAutostartField(_)
                                | SettingsAction::SubmitAddAutostart) => {
                                    handle_autostart_action(act, &mut desktop_ui, &mut window);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::SelectDisplayOutput(name) => {
                                    compositor_ui.selected_output = Some(name);
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::KeepDisplayChanges => {
                                    pending_display_revert = None;
                                    compositor_ui.display_revert_secs_left = None;
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::RevertDisplayChanges => {
                                    revert_pending_display_changes(
                                        &mut pending_display_revert,
                                        &mut compositor_ui,
                                        &opts.tema_config_path,
                                        &mut window.status,
                                        &mut window.dirty,
                                    );
                                    window.layout_dirty = true;
                                }
                                act @ (SettingsAction::SetOutputMode(_, _)
                                | SettingsAction::SetOutputPosition(_, _, _)
                                | SettingsAction::AlignOutputsSideBySide
                                | SettingsAction::SetOutputEnabled(_, _)
                                | SettingsAction::SetOutputScale(_, _)) => {
                                    let prior_patch = if pending_display_revert.is_none() {
                                        Some(capture_live_display_patch(&compositor_ui))
                                    } else {
                                        None
                                    };
                                    let changed = apply_setting_action(
                                        act,
                                        &mut config,
                                        &opts.config_path,
                                        &mut compositor_ui,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                        &mut window.status,
                                    );
                                    if changed {
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                    if changed && !window.status.is_error {
                                        let deadline = Instant::now() + Duration::from_secs(15);
                                        if let Some((_, existing_deadline)) =
                                            &mut pending_display_revert
                                        {
                                            *existing_deadline = deadline;
                                        } else if let Some(prior) = prior_patch {
                                            pending_display_revert = Some((prior, deadline));
                                        }
                                        compositor_ui.display_revert_secs_left = Some(15);
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                                SettingsAction::OpenShortcutCapture { old_combo, action_label } => {
                                    window
                                        .view
                                        .open_shortcut_capture_modal(old_combo, action_label);
                                    window.dragging_slider = None;
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                act @ SettingsAction::RebindShortcut { .. } => {
                                    handle_shortcut_rebind_action(
                                        act,
                                        &mut config,
                                        &opts.config_path,
                                        &mut compositor_ui,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                        &mut window,
                                    );
                                }
                                SettingsAction::OpenWeatherLocationModal => {
                                    window.view.open_weather_location_modal();
                                    window.dragging_slider = None;
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                SettingsAction::SearchWeatherLocation => {
                                    start_weather_location_search(
                                        &mut window,
                                        Arc::clone(&bg_wake_write),
                                        &weather_search_tx,
                                        &mut weather_search_seq,
                                    );
                                }
                                act @ SettingsAction::SelectWeatherLocation { .. } => {
                                    window.view.close_modal();
                                    apply_setting_action(
                                        act,
                                        &mut config,
                                        &opts.config_path,
                                        &mut compositor_ui,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                        &mut window.status,
                                    );
                                    window.dirty = true;
                                    window.layout_dirty = true;
                                }
                                other => {
                                    if apply_setting_action(
                                        other,
                                        &mut config,
                                        &opts.config_path,
                                        &mut compositor_ui,
                                        &opts.tema_config_path,
                                        Some(&tema_ipc),
                                        &mut window.status,
                                    ) {
                                        window.dirty = true;
                                        window.layout_dirty = true;
                                    }
                                }
                            }
                        }
                    }
                }
                ShellEvent::PointerAxis { surface_id, axis, value }
                    if surface_id == ids.surface_id && axis == wl_pointer::AXIS_VERTICAL_SCROLL =>
                {
                    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                    let pointer_phys = window
                        .pointer_pos
                        .map(|(px, py)| (px as f32 * scale, py as f32 * scale));
                    let was_animating = window.view.is_scroll_animating();
                    if !was_animating {
                        last_scroll_tick = Instant::now();
                    }
                    window.dirty |= window.view.scroll_axis_smooth(value, scale, pointer_phys);
                }
                ShellEvent::FrameDone { surface_id } if surface_id == ids.surface_id => {
                    window.frame_pending = false;
                    let frame_now = Instant::now();
                    let scroll_dt = frame_now
                        .saturating_duration_since(last_scroll_tick)
                        .as_secs_f32();
                    last_scroll_tick = frame_now;
                    if window.view.tick_scroll_animation(scroll_dt) {
                        window.dirty = true;
                    }
                }
                ShellEvent::OutputReady(_)
                | ShellEvent::OutputRemoved { .. }
                | ShellEvent::LayerConfigured { .. }
                | ShellEvent::LayerClosed { .. }
                | ShellEvent::PointerEnter { .. }
                | ShellEvent::PointerLeave { .. }
                | ShellEvent::PointerMotion { .. }
                | ShellEvent::PointerAxis { .. }
                | ShellEvent::Key { .. }
                | ShellEvent::KeyboardLeave
                | ShellEvent::KeyboardRepeatInfo { .. }
                | ShellEvent::FrameDone { .. }
                | ShellEvent::SessionLocked
                | ShellEvent::SessionFinished
                | ShellEvent::LockSurfaceConfigured { .. }
                | ShellEvent::ToplevelUpdated(_)
                | ShellEvent::ToplevelClosed { .. }
                | ShellEvent::CaptureConstraints { .. }
                | ShellEvent::CaptureFrameReady { .. }
                | ShellEvent::CaptureFrameFailed { .. }
                | ShellEvent::CaptureSessionStopped { .. }
                | ShellEvent::XdgToplevelConfigured { .. }
                | ShellEvent::XdgToplevelClosed { .. }
                | ShellEvent::FractionalScale { .. } => {}
            }
        }

        if let Some((_, deadline)) = pending_display_revert {
            let now = Instant::now();
            if now >= deadline {
                revert_pending_display_changes(
                    &mut pending_display_revert,
                    &mut compositor_ui,
                    &opts.tema_config_path,
                    &mut window.status,
                    &mut window.dirty,
                );
                window.layout_dirty = true;
            } else {
                let secs = (deadline.saturating_duration_since(now).as_millis() as u64)
                    .div_ceil(1000)
                    .clamp(1, 15) as u8;
                if compositor_ui.display_revert_secs_left != Some(secs) {
                    compositor_ui.display_revert_secs_left = Some(secs);
                    window.dirty = true;
                    window.layout_dirty = true;
                }
            }
        }

        if window.configured && window.dirty && (!window.frame_pending || window.layout_dirty) {
            if let Err(err) = present_window(
                &mut client,
                gpu.as_mut(),
                &ids,
                &mut window,
                &config,
                &compositor_ui,
                &dbus_snap,
                &audio_snap,
                &about_info,
                &desktop_ui,
            ) {
                break 'main_loop Err(err);
            }
        }
    };

    let _ = tema_shell::reaper::global().reap_ready();
    if pending_display_revert.is_some() {
        revert_pending_display_changes(
            &mut pending_display_revert,
            &mut compositor_ui,
            &opts.tema_config_path,
            &mut window.status,
            &mut window.dirty,
        );
    }

    window.targets.clear();
    window.swapchain.clear(&mut client);
    for buf in window.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_xdg_toplevel(&ids);
    let _ = client.flush();
    drop(window);
    drop(gpu);
    drop(audio);
    drop(dbus);
    loop_result
}

fn main() -> ExitCode {
    tema_shell::mem_hygiene::init_gui_process();
    init_logger();
    let opts = match parse_cli_args_from(env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("tema-settings: {err}");
            return ExitCode::FAILURE;
        }
    };
    if opts.show_help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    match run_settings(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log::error!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::AtomicU64,
        time::{SystemTime, UNIX_EPOCH},
    };

    use tema_shell::{
        config::ThemePreset,
        dbus::SharingUnitScope,
        settings::kdl_edit::{AccelProfile, ScrollMethod, VrrMode},
    };

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tema-settings-{label}-{}-{nanos}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn apply_shell_action_writes_kdl_and_updates_in_memory_config() {
        let dir = TempDir::new("apply");
        let config_path = dir.path().join("config.kdl");
        fs::write(&config_path, "theme preset=\"clear_navy\"\nbar height=38\n")
            .expect("seed config.kdl");

        let mut config = config::load_from_path(&config_path).expect("load seeded config");
        let mut status = SettingsStatus::default();

        // No-op write should short-circuit without touching status.
        assert!(!apply_shell_action(
            SettingsAction::SetThemePreset(ThemePreset::ClearNavy),
            &mut config,
            &config_path,
            false,
            &mut status,
        ));
        assert_eq!(status, SettingsStatus::default());

        assert!(apply_shell_action(
            SettingsAction::SetThemePreset(ThemePreset::TokyoNight),
            &mut config,
            &config_path,
            false,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Saved"));
        assert_eq!(config.theme.preset, ThemePreset::TokyoNight);

        assert!(apply_shell_action(
            SettingsAction::SetBarHeight(48),
            &mut config,
            &config_path,
            false,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(config.bar.height, 48);

        let reloaded = config::load_from_path(&config_path).expect("reload config.kdl");
        assert_eq!(reloaded, config);
        assert_eq!(reloaded.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(reloaded.bar.height, 48);
    }

    #[test]
    fn apply_shell_action_updates_bar_clock_format_with_noop_guard() {
        let dir = TempDir::new("apply-clock-format");
        let config_path = dir.path().join("config.kdl");
        fs::write(&config_path, "bar {\n    right {\n        clock format=\"%H:%M\"\n    }\n}\n")
            .expect("seed config.kdl");

        let mut config = config::load_from_path(&config_path).expect("load seeded config");
        let mut status = SettingsStatus::default();

        // No-op when clock format matches current format.
        assert!(!apply_shell_action(
            SettingsAction::SetBarClockFormat("%H:%M".to_string()),
            &mut config,
            &config_path,
            false,
            &mut status,
        ));
        assert_eq!(status, SettingsStatus::default());

        assert!(apply_shell_action(
            SettingsAction::SetBarClockFormat("%I:%M %p".to_string()),
            &mut config,
            &config_path,
            false,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Saved"));
        assert_eq!(find_bar_clock_format(&config.bar), Some("%I:%M %p"));

        let reloaded = config::load_from_path(&config_path).expect("reload config.kdl");
        assert_eq!(find_bar_clock_format(&reloaded.bar), Some("%I:%M %p"));
    }

    #[test]
    fn apply_shell_and_compositor_actions_share_single_unified_kdl_file() {
        let dir = TempDir::new("unified");
        let base_path = dir.path().join("base.kdl");
        let config_path = dir.path().join("config.kdl");

        fs::write(&base_path, "shell {\n    bar position=\"top\" height=40\n}\n")
            .expect("seed base.kdl");
        fs::write(&config_path, "include \"base.kdl\"\ngeneral {\n    outer-gap 4\n}\n")
            .expect("seed unified config.kdl");

        let (mut config, saw_shell) =
            config::load_unified_from_path(&config_path).expect("load unified shell config");
        assert!(saw_shell);
        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&config_path).expect("load compositor settings"),
            outputs: Vec::new(),
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: None,
        };
        let mut status = SettingsStatus::default();

        assert!(apply_setting_action(
            SettingsAction::SetThemePreset(ThemePreset::TokyoNight),
            &mut config,
            &config_path,
            &mut compositor,
            &config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Saved"));
        assert_eq!(config.theme.preset, ThemePreset::TokyoNight);
        // Included settings from base.kdl must remain intact in memory.
        assert_eq!(config.bar.position, tema_shell::config::BarPosition::Top);
        assert_eq!(config.bar.height, 40);

        assert!(apply_setting_action(
            SettingsAction::SetOuterGap(16),
            &mut config,
            &config_path,
            &mut compositor,
            &config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(compositor.settings.outer_gap, 16);

        let contents = fs::read_to_string(&config_path).expect("read unified config.kdl");
        assert!(contents.contains("include \"base.kdl\""));
        assert!(contents.contains("shell {"));
        assert!(contents.contains("outer-gap 16"));

        let (reloaded_shell, reloaded_saw_shell) =
            config::load_unified_from_path(&config_path).expect("reload unified shell");
        assert!(reloaded_saw_shell);
        assert_eq!(reloaded_shell, config);

        let reloaded_compositor =
            read_compositor_settings(&config_path).expect("reload unified compositor");
        assert_eq!(reloaded_compositor, compositor.settings);
    }

    #[test]
    fn cli_parses_default_config_and_help() {
        let defaults = parse_cli_args_from(std::iter::empty()).unwrap();
        assert_eq!(defaults.config_path, config::default_config_path());
        assert_eq!(defaults.tema_config_path, default_tema_config_path());
        assert!(!defaults.show_help);

        let custom =
            parse_cli_args_from([OsString::from("--config"), OsString::from("/tmp/foo.kdl")])
                .unwrap();
        assert_eq!(custom.config_path, PathBuf::from("/tmp/foo.kdl"));
        assert_eq!(custom.tema_config_path, default_tema_config_path());
        assert!(!custom.show_help);

        let help_long = parse_cli_args_from([OsString::from("--help")]).unwrap();
        assert!(help_long.show_help);

        let help_short = parse_cli_args_from([OsString::from("-h")]).unwrap();
        assert!(help_short.show_help);

        assert!(parse_cli_args_from([OsString::from("--config")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--tema-config")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--unknown")]).is_err());
    }

    #[test]
    fn cli_parses_tema_config_override() {
        let parsed =
            parse_cli_args_from([OsString::from("--tema-config"), OsString::from("/tmp/tema.kdl")])
                .unwrap();
        assert_eq!(parsed.tema_config_path, PathBuf::from("/tmp/tema.kdl"));
        assert_eq!(parsed.config_path, config::default_config_path());
        assert_eq!(parsed.initial_page, None);
        assert!(!parsed.show_help);
    }

    #[test]
    fn cli_parses_page_flag_and_rejects_unknown_page() {
        let displays =
            parse_cli_args_from([OsString::from("--page"), OsString::from("displays")]).unwrap();
        assert_eq!(displays.initial_page, Some(SettingsPage::Displays));

        let normalized =
            parse_cli_args_from([OsString::from("--page"), OsString::from("Window-Switcher")])
                .unwrap();
        assert_eq!(normalized.initial_page, Some(SettingsPage::WindowSwitcher));

        let alias =
            parse_cli_args_from([OsString::from("--page"), OsString::from("monitors")]).unwrap();
        assert_eq!(alias.initial_page, Some(SettingsPage::Displays));

        let devices =
            parse_cli_args_from([OsString::from("--page"), OsString::from("devices")]).unwrap();
        assert_eq!(devices.initial_page, Some(SettingsPage::Devices));

        for flag in ["firmware", "fwupd"] {
            let parsed = parse_cli_args_from([OsString::from("--page"), OsString::from(flag)])
                .unwrap_or_else(|err| panic!("failed to parse --page {flag}: {err}"));
            assert_eq!(parsed.initial_page, Some(SettingsPage::Firmware));
        }

        assert!(parse_cli_args_from([OsString::from("--page")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--page"), OsString::from("bogus")]).is_err());
    }

    #[test]
    fn cli_parses_startup_apps_page_flag() {
        for flag in ["startup", "autostart", "startup_apps", "startup-apps"] {
            let parsed = parse_cli_args_from([OsString::from("--page"), OsString::from(flag)])
                .unwrap_or_else(|err| panic!("failed to parse --page {flag}: {err}"));
            assert_eq!(parsed.initial_page, Some(SettingsPage::StartupApps));
        }
    }

    #[test]
    fn apply_compositor_action_writes_tema_kdl_and_updates_state() {
        let dir = TempDir::new("apply-compositor");
        let tema_config_path = dir.path().join("config.kdl");
        fs::write(&tema_config_path, "general {\n    outer-gap 4\n}\n")
            .expect("seed tema config.kdl");

        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&tema_config_path).expect("load seeded tema config"),
            outputs: Vec::new(),
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: None,
        };
        let mut status = SettingsStatus::default();

        // No-op writes should short-circuit without touching status.
        assert!(!apply_compositor_action(
            SettingsAction::SetOuterGap(4),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!apply_compositor_action(
            SettingsAction::SetOutputScale("eDP-1".into(), OutputScaleSetting::Auto),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(status, SettingsStatus::default());

        assert!(apply_compositor_action(
            SettingsAction::SetOuterGap(12),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Saved"));

        assert!(apply_compositor_action(
            SettingsAction::SetVrr(VrrMode::Auto),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);

        assert!(apply_compositor_action(
            SettingsAction::SetNightLightEnabled(true),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);

        assert!(apply_compositor_action(
            SettingsAction::SetTouchpadNaturalScroll(true),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);

        assert!(apply_compositor_action(
            SettingsAction::SetOutputScale("eDP-1".into(), OutputScaleSetting::Factor(1.5)),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Saved"));

        assert_eq!(compositor.settings.outer_gap, 12);
        assert_eq!(compositor.settings.vrr, VrrMode::Auto);
        assert!(compositor.settings.night_light_enabled);
        assert!(compositor.settings.touchpad_natural_scroll);
        assert_eq!(
            compositor.settings.output_scales.get("eDP-1"),
            Some(&OutputScaleSetting::Factor(1.5))
        );

        let reloaded = read_compositor_settings(&tema_config_path).expect("reload tema config.kdl");
        assert_eq!(reloaded, compositor.settings);
    }

    #[test]
    fn apply_setting_action_updates_touchpad_and_mouse_kdl() {
        let dir = TempDir::new("apply-input");
        let config_path = dir.path().join("shell.kdl");
        let tema_config_path = dir.path().join("tema.kdl");
        fs::write(&config_path, "theme preset=\"clear_navy\"\n").expect("seed shell config");
        fs::write(&tema_config_path, "general {\n    outer-gap 4\n}\n").expect("seed tema config");

        let mut config = config::load_from_path(&config_path).expect("load shell config");
        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&tema_config_path).expect("load tema config"),
            outputs: Vec::new(),
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: None,
        };
        let mut status = SettingsStatus::default();

        for action in [
            SettingsAction::SetTouchpadTap(false),
            SettingsAction::SetTouchpadDwt(false),
            SettingsAction::SetTouchpadLeftHanded(true),
            SettingsAction::SetTouchpadScrollMethod(ScrollMethod::Edge),
            SettingsAction::SetTouchpadAccelProfile(AccelProfile::Flat),
            SettingsAction::SetTouchpadAccelSpeed(-0.35),
            SettingsAction::SetMouseNaturalScroll(true),
            SettingsAction::SetMouseLeftHanded(true),
            SettingsAction::SetMouseAccelProfile(AccelProfile::Flat),
            SettingsAction::SetMouseAccelSpeed(0.45),
        ] {
            assert!(
                apply_setting_action(
                    action.clone(),
                    &mut config,
                    &config_path,
                    &mut compositor,
                    &tema_config_path,
                    None,
                    &mut status,
                ),
                "expected {action:?} to apply"
            );
            assert!(!status.is_error, "unexpected error status for {action:?}: {status:?}");
            assert_eq!(status.message.as_deref(), Some("Saved"));
        }

        // Epsilon no-op check on accel speed.
        assert!(!apply_setting_action(
            SettingsAction::SetMouseAccelSpeed(0.4502),
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));

        assert!(!compositor.settings.touchpad_tap);
        assert!(!compositor.settings.touchpad_dwt);
        assert!(compositor.settings.touchpad_left_handed);
        assert_eq!(compositor.settings.touchpad_scroll_method, ScrollMethod::Edge);
        assert_eq!(compositor.settings.touchpad_accel_profile, AccelProfile::Flat);
        assert!((compositor.settings.touchpad_accel_speed - (-0.35)).abs() < 1e-4);
        assert!(compositor.settings.mouse_natural_scroll);
        assert!(compositor.settings.mouse_left_handed);
        assert_eq!(compositor.settings.mouse_accel_profile, AccelProfile::Flat);
        assert!((compositor.settings.mouse_accel_speed - 0.45).abs() < 1e-4);

        let reloaded = read_compositor_settings(&tema_config_path).expect("reload tema config");
        assert_eq!(reloaded, compositor.settings);
    }

    #[test]
    fn apply_setting_action_updates_keyboard_kdl() {
        let dir = TempDir::new("apply-keyboard");
        let config_path = dir.path().join("shell.kdl");
        let tema_config_path = dir.path().join("tema.kdl");
        fs::write(&config_path, "theme preset=\"clear_navy\"\n").expect("seed shell config");
        fs::write(&tema_config_path, "general {\n    outer-gap 4\n}\n").expect("seed tema config");

        let mut config = config::load_from_path(&config_path).expect("load shell config");
        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&tema_config_path).expect("load tema config"),
            outputs: Vec::new(),
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: None,
        };
        let mut status = SettingsStatus::default();

        // Default values should short-circuit as no-ops before any write.
        for noop in [
            SettingsAction::SetKeyboardLayout(" us ".to_string()),
            SettingsAction::SetKeyboardVariant("   ".to_string()),
            SettingsAction::SetKeyboardOptions("  ".to_string()),
            SettingsAction::SetKeyboardRepeatRate(25),
            SettingsAction::SetKeyboardRepeatDelay(250),
        ] {
            assert!(
                !apply_setting_action(
                    noop.clone(),
                    &mut config,
                    &config_path,
                    &mut compositor,
                    &tema_config_path,
                    None,
                    &mut status,
                ),
                "expected {noop:?} to be a no-op"
            );
            assert_eq!(status, SettingsStatus::default());
        }

        for action in [
            SettingsAction::SetKeyboardLayout(" fr ".to_string()),
            SettingsAction::SetKeyboardVariant(" intl ".to_string()),
            SettingsAction::SetKeyboardOptions(" ctrl:nocaps ".to_string()),
            SettingsAction::SetKeyboardRepeatRate(35),
            SettingsAction::SetKeyboardRepeatDelay(400),
        ] {
            assert!(
                apply_setting_action(
                    action.clone(),
                    &mut config,
                    &config_path,
                    &mut compositor,
                    &tema_config_path,
                    None,
                    &mut status,
                ),
                "expected {action:?} to apply"
            );
            assert!(!status.is_error, "unexpected error status for {action:?}: {status:?}");
            assert_eq!(status.message.as_deref(), Some("Saved"));
        }

        assert_eq!(compositor.settings.keyboard_layout, "fr");
        assert_eq!(compositor.settings.keyboard_variant, "intl");
        assert_eq!(compositor.settings.keyboard_options, "ctrl:nocaps");
        assert_eq!(compositor.settings.keyboard_repeat_rate, 35);
        assert_eq!(compositor.settings.keyboard_repeat_delay, 400);

        // Trimmed matches against current state must short-circuit as no-ops.
        status = SettingsStatus::default();
        for noop in [
            SettingsAction::SetKeyboardLayout("fr".to_string()),
            SettingsAction::SetKeyboardVariant(" intl".to_string()),
            SettingsAction::SetKeyboardOptions("ctrl:nocaps ".to_string()),
            SettingsAction::SetKeyboardRepeatRate(35),
            SettingsAction::SetKeyboardRepeatDelay(400),
        ] {
            assert!(
                !apply_setting_action(
                    noop.clone(),
                    &mut config,
                    &config_path,
                    &mut compositor,
                    &tema_config_path,
                    None,
                    &mut status,
                ),
                "expected {noop:?} to be a no-op"
            );
            assert_eq!(status, SettingsStatus::default());
        }

        // Clearing variant and options back to empty persists cleanly.
        assert!(apply_setting_action(
            SettingsAction::SetKeyboardVariant(String::new()),
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(apply_setting_action(
            SettingsAction::SetKeyboardOptions(String::new()),
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(compositor.settings.keyboard_variant, "");
        assert_eq!(compositor.settings.keyboard_options, "");

        let reloaded = read_compositor_settings(&tema_config_path).expect("reload tema config");
        assert_eq!(reloaded, compositor.settings);
    }

    #[test]
    fn resolve_configured_size_handles_zero_and_clamps_minimum() {
        assert_eq!(
            resolve_configured_size(0, 0, DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
            (920, 640)
        );
        assert_eq!(
            resolve_configured_size(400, 300, DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
            (720, 480)
        );
        assert_eq!(
            resolve_configured_size(1280, 800, DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
            (1280, 800)
        );
        assert_eq!(resolve_configured_size(0, 0, 1100, 750), (1100, 750));
    }

    #[test]
    fn physical_size_scales_fractionally() {
        assert_eq!(physical_size(true, 920, 640, 120), (920, 640));
        assert_eq!(physical_size(true, 920, 640, 180), (1380, 960));
        assert_eq!(physical_size(true, 920, 640, 240), (1840, 1280));
        assert_eq!(physical_size(false, 920, 640, 240), (920, 640));
    }

    #[test]
    fn display_actions_apply_align_and_revert_via_kdl() {
        let dir = TempDir::new("display-revert");
        let tema_config_path = dir.path().join("tema.kdl");
        fs::write(&tema_config_path, "general {\n    outer-gap 4\n}\n").expect("seed tema config");

        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&tema_config_path).expect("load tema config"),
            outputs: vec![
                tema_shell::tema_ipc::Output {
                    name: "eDP-1".to_string(),
                    make: "BOE".to_string(),
                    model: "Panel".to_string(),
                    description: "Built-in".to_string(),
                    enabled: true,
                    x: 100,
                    y: 50,
                    width: 2560,
                    height: 1600,
                    refresh_mhz: 120_000,
                    scale: 2.0,
                    active_workspace: None,
                    powered: true,
                    modes: Vec::new(),
                    mirror_of: None,
                    supersample: None,
                },
                tema_shell::tema_ipc::Output {
                    name: "HDMI-A-1".to_string(),
                    make: "Dell".to_string(),
                    model: "External".to_string(),
                    description: "Monitor".to_string(),
                    enabled: true,
                    x: 2000,
                    y: 300,
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60_000,
                    scale: 1.0,
                    active_workspace: None,
                    powered: true,
                    modes: Vec::new(),
                    mirror_of: None,
                    supersample: None,
                },
            ],
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: Some(15),
        };
        let mut status = SettingsStatus::default();
        let mut dirty = false;

        let prior = capture_live_display_patch(&compositor);
        assert_eq!(prior.output_modes.get("eDP-1").map(String::as_str), Some("2560x1600@120"));
        assert_eq!(prior.output_positions.get("eDP-1").copied(), Some((100, 50)));
        assert_eq!(prior.output_enabled.get("eDP-1").copied(), Some(true));

        assert!(apply_compositor_action(
            SettingsAction::SetOutputMode("eDP-1".into(), "1920x1200@60".into()),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!apply_compositor_action(
            SettingsAction::SetOutputMode("eDP-1".into(), "1920x1200@60".into()),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(apply_compositor_action(
            SettingsAction::AlignOutputsSideBySide,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!apply_compositor_action(
            SettingsAction::AlignOutputsSideBySide,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(compositor.settings.output_positions.get("eDP-1").copied(), Some((0, 0)));
        // eDP-1 logical width = 2560 / 2.0 = 1280
        assert_eq!(
            compositor
                .settings
                .output_positions
                .get("HDMI-A-1")
                .copied(),
            Some((1280, 0))
        );

        assert!(apply_compositor_action(
            SettingsAction::SetOutputEnabled("HDMI-A-1".into(), false),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(compositor.settings.output_enabled.get("HDMI-A-1").copied(), Some(false));

        let mut pending = Some((prior, Instant::now() + Duration::from_secs(15)));
        revert_pending_display_changes(
            &mut pending,
            &mut compositor,
            &tema_config_path,
            &mut status,
            &mut dirty,
        );
        assert!(pending.is_none());
        assert!(dirty);
        assert_eq!(compositor.display_revert_secs_left, None);
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Display changes reverted"));
        assert_eq!(
            compositor
                .settings
                .output_modes
                .get("eDP-1")
                .map(String::as_str),
            Some("2560x1600@120")
        );
        assert_eq!(compositor.settings.output_positions.get("eDP-1").copied(), Some((100, 50)));
        assert_eq!(
            compositor
                .settings
                .output_positions
                .get("HDMI-A-1")
                .copied(),
            Some((2000, 300))
        );
        assert_eq!(compositor.settings.output_enabled.get("HDMI-A-1").copied(), Some(true));
    }

    #[test]
    fn display_revert_restores_scale_and_retains_patch_on_write_error() {
        let dir = TempDir::new("display-revert-scale-err");
        let tema_config_path = dir.path().join("tema.kdl");
        fs::write(&tema_config_path, "output \"eDP-1\" {\n    scale 2\n}\n")
            .expect("seed tema config");

        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&tema_config_path).expect("load tema config"),
            outputs: vec![tema_shell::tema_ipc::Output {
                name: "eDP-1".to_string(),
                make: "BOE".to_string(),
                model: "Panel".to_string(),
                description: "Built-in".to_string(),
                enabled: true,
                x: 0,
                y: 0,
                width: 2560,
                height: 1600,
                refresh_mhz: 120_000,
                scale: 2.0,
                active_workspace: None,
                powered: true,
                modes: Vec::new(),
                mirror_of: None,
                supersample: None,
            }],
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: Some(15),
        };
        let mut status = SettingsStatus::default();
        let mut dirty = false;

        let prior = capture_live_display_patch(&compositor);
        assert_eq!(
            prior.output_scales.get("eDP-1").copied(),
            Some(OutputScaleSetting::Factor(2.0))
        );

        assert!(apply_compositor_action(
            SettingsAction::SetOutputScale("eDP-1".into(), OutputScaleSetting::Factor(1.5)),
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(
            compositor.settings.output_scales.get("eDP-1").copied(),
            Some(OutputScaleSetting::Factor(1.5))
        );

        let mut pending = Some((prior, Instant::now() + Duration::from_secs(15)));

        // Point revert at a directory path so `edit_compositor_config_file` fails deterministically.
        revert_pending_display_changes(
            &mut pending,
            &mut compositor,
            dir.path(),
            &mut status,
            &mut dirty,
        );
        assert!(pending.is_some());
        assert_eq!(compositor.display_revert_secs_left, Some(15));
        assert!(status.is_error);
        assert!(dirty);

        // Retrying with the real config path succeeds and restores the original scale.
        dirty = false;
        revert_pending_display_changes(
            &mut pending,
            &mut compositor,
            &tema_config_path,
            &mut status,
            &mut dirty,
        );
        assert!(pending.is_none());
        assert_eq!(compositor.display_revert_secs_left, None);
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Display changes reverted"));
        assert!(dirty);
        assert_eq!(
            compositor.settings.output_scales.get("eDP-1").copied(),
            Some(OutputScaleSetting::Factor(2.0))
        );
    }

    #[test]
    fn apply_setting_action_updates_idle_timeouts_kdl() {
        let dir = TempDir::new("apply-idle");
        let config_path = dir.path().join("shell.kdl");
        let tema_config_path = dir.path().join("tema.kdl");
        fs::write(&config_path, "theme preset=\"clear_navy\"\n").expect("seed shell config");
        fs::write(&tema_config_path, "idle {\n    before-sleep { spawn \"my-hook\"; }\n}\n")
            .expect("seed tema config");

        let mut config = config::load_from_path(&config_path).expect("load shell config");
        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&tema_config_path).expect("load tema config"),
            outputs: Vec::new(),
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: None,
        };
        let mut status = SettingsStatus::default();

        // No-op guard when value is already None.
        assert!(!apply_setting_action(
            SettingsAction::SetIdleScreenBlank(None),
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(status, SettingsStatus::default());

        for action in [
            SettingsAction::SetIdleScreenBlank(Some(300)),
            SettingsAction::SetIdleLock(Some(600)),
            SettingsAction::SetIdleSuspend(Some(1800)),
        ] {
            assert!(
                apply_setting_action(
                    action.clone(),
                    &mut config,
                    &config_path,
                    &mut compositor,
                    &tema_config_path,
                    None,
                    &mut status,
                ),
                "expected {action:?} to apply"
            );
            assert!(!status.is_error, "unexpected error status for {action:?}: {status:?}");
            assert_eq!(status.message.as_deref(), Some("Saved"));
        }

        // No-op guard when value matches current state.
        assert!(!apply_setting_action(
            SettingsAction::SetIdleLock(Some(600)),
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));

        assert_eq!(compositor.settings.idle_screen_blank_secs, Some(300));
        assert_eq!(compositor.settings.idle_lock_secs, Some(600));
        assert_eq!(compositor.settings.idle_suspend_secs, Some(1800));

        // Remove screen blank and suspend via None.
        assert!(apply_setting_action(
            SettingsAction::SetIdleScreenBlank(None),
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(apply_setting_action(
            SettingsAction::SetIdleSuspend(None),
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(compositor.settings.idle_screen_blank_secs, None);
        assert_eq!(compositor.settings.idle_lock_secs, Some(600));
        assert_eq!(compositor.settings.idle_suspend_secs, None);

        let reloaded = read_compositor_settings(&tema_config_path).expect("reload tema config");
        assert_eq!(reloaded, compositor.settings);
        let kdl = fs::read_to_string(&tema_config_path).expect("read tema config");
        assert!(kdl.contains("before-sleep { spawn \"my-hook\"; }"), "custom hook lost:\n{kdl}");
    }

    #[test]
    fn apply_setting_action_rebinds_shortcut_in_kdl() {
        let dir = TempDir::new("apply-rebind");
        let config_path = dir.path().join("shell.kdl");
        let tema_config_path = dir.path().join("tema.kdl");
        fs::write(&config_path, "theme preset=\"clear_navy\"\n").expect("seed shell config");
        fs::write(
            &tema_config_path,
            "binds {\n    // launch terminal\n    \"Super+Return\" { spawn \"alacritty\"; }\n    \"Super+Q\" { close; }\n}\n",
        )
        .expect("seed tema config");

        let mut config = config::load_from_path(&config_path).expect("load shell config");
        let mut compositor = CompositorUiData {
            settings: read_compositor_settings(&tema_config_path).expect("load tema config"),
            outputs: Vec::new(),
            ipc_connected: false,
            selected_output: None,
            display_revert_secs_left: None,
        };
        let mut status = SettingsStatus::default();

        // No-op when old == new (even with whitespace).
        assert!(!apply_setting_action(
            SettingsAction::RebindShortcut {
                old_combo: "Super+Return".to_string(),
                new_combo: " Super+Return ".to_string(),
            },
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert_eq!(status, SettingsStatus::default());

        // Duplicate target combo sets error status and leaves bindings untouched.
        assert!(apply_setting_action(
            SettingsAction::RebindShortcut {
                old_combo: "Super+Return".to_string(),
                new_combo: "Super+Q".to_string(),
            },
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(status.is_error);
        assert!(
            status
                .message
                .as_deref()
                .is_some_and(|m| m.contains("already bound")),
            "expected duplicate error message, got {status:?}"
        );
        assert_eq!(compositor.settings.bindings[0].combo, "Super+Return");

        // Valid rebind persists to config.kdl and updates in-memory bindings.
        assert!(apply_setting_action(
            SettingsAction::RebindShortcut {
                old_combo: "Super+Return".to_string(),
                new_combo: "Super+Shift+Return".to_string(),
            },
            &mut config,
            &config_path,
            &mut compositor,
            &tema_config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error, "unexpected error status: {status:?}");
        assert_eq!(status.message.as_deref(), Some("Saved"));
        assert_eq!(compositor.settings.bindings[0].combo, "Super+Shift+Return");
        assert_eq!(compositor.settings.bindings[0].action, "spawn \"alacritty\"");

        let reloaded = read_compositor_settings(&tema_config_path).expect("reload tema config");
        assert_eq!(reloaded, compositor.settings);
        let kdl = fs::read_to_string(&tema_config_path).expect("read tema config");
        assert!(kdl.contains("Super+Shift+Return"), "missing rebound combo:\n{kdl}");
        assert!(kdl.contains("spawn \"alacritty\""), "action block lost:\n{kdl}");
        assert!(kdl.contains("// launch terminal"), "comment lost:\n{kdl}");
    }

    #[test]
    fn printer_action_maps_to_expected_command() {
        assert_eq!(
            printer_command_for_action(&SettingsAction::RefreshPrinters),
            Some(PrinterCommand::Refresh)
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::DiscoverPrinters),
            Some(PrinterCommand::DiscoverDevices)
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::SetDefaultPrinter("Office".into())),
            Some(PrinterCommand::SetDefault { name: "Office".into() })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::SetPrinterEnabled {
                name: "Office".into(),
                enabled: false,
            }),
            Some(PrinterCommand::SetEnabled { name: "Office".into(), enabled: false })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::SetPrinterEnabled {
                name: "Office".into(),
                enabled: true,
            }),
            Some(PrinterCommand::ResumePrinter { name: "Office".into() })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::PrintTestPage("Office".into())),
            Some(PrinterCommand::PrintTestPage { name: "Office".into() })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::ConfirmRemovePrinter("Office".into())),
            Some(PrinterCommand::DeletePrinter { name: "Office".into() })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::CancelPrintJob(42)),
            Some(PrinterCommand::CancelJob { job_id: 42 })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::HoldPrintJob(43)),
            Some(PrinterCommand::HoldJob { job_id: 43 })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::ResumePrintJob(44)),
            Some(PrinterCommand::ResumeJob { job_id: 44 })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::RestartPrintJob(45)),
            Some(PrinterCommand::RestartJob { job_id: 45 })
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::DismissPrinterFeedback),
            Some(PrinterCommand::ClearFeedback)
        );
        assert_eq!(printer_command_for_action(&SettingsAction::OpenAddPrinterModal), None);
        assert_eq!(printer_command_for_action(&SettingsAction::SubmitAddPrinter), None);
        assert_eq!(
            printer_command_for_action(&SettingsAction::RequestRemovePrinter("Office".into())),
            None
        );
        assert_eq!(printer_command_for_action(&SettingsAction::CancelRemovePrinter), None);
        assert_eq!(
            printer_command_for_action(&SettingsAction::LoadPrinterPpds),
            Some(PrinterCommand::LoadPpds)
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::OpenPrinterOptions("Office".into())),
            None
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::OpenPrinterDetails("Office".into())),
            None
        );
        assert_eq!(
            printer_command_for_action(&SettingsAction::SelectPrinterOption {
                key: "media".into(),
                value: "iso_a4_210x297mm".into(),
            }),
            None
        );
        assert_eq!(printer_command_for_action(&SettingsAction::TogglePrinterDetailsShared), None);
    }

    #[test]
    fn cli_parses_locale_page_flag() {
        for flag in ["locale", "language", "region", "Region"] {
            let parsed =
                parse_cli_args_from([OsString::from("--page"), OsString::from(flag)]).unwrap();
            assert_eq!(parsed.initial_page, Some(SettingsPage::Locale));
        }
    }

    #[test]
    fn cli_parses_privacy_page_flag() {
        for flag in ["privacy", "permissions", "Privacy", "Permissions"] {
            let parsed =
                parse_cli_args_from([OsString::from("--page"), OsString::from(flag)]).unwrap();
            assert_eq!(parsed.initial_page, Some(SettingsPage::Privacy));
        }
    }

    #[test]
    fn apply_shell_action_updates_clipboard_clear_on_lock_and_ignores_portal_actions() {
        let dir = TempDir::new("apply-clipboard-lock");
        let config_path = dir.path().join("config.kdl");
        fs::write(&config_path, "theme preset=\"clear_navy\"\n").expect("seed config.kdl");

        let mut config = config::load_from_path(&config_path).expect("load seeded config");
        let mut status = SettingsStatus::default();
        assert!(!config.clipboard.clear_on_lock);

        // No-op guard when value already matches.
        assert!(!apply_shell_action(
            SettingsAction::SetClipboardClearOnLock(false),
            &mut config,
            &config_path,
            false,
            &mut status,
        ));
        assert_eq!(status, SettingsStatus::default());

        assert!(apply_shell_action(
            SettingsAction::SetClipboardClearOnLock(true),
            &mut config,
            &config_path,
            false,
            &mut status,
        ));
        assert!(!status.is_error);
        assert_eq!(status.message.as_deref(), Some("Saved"));
        assert!(config.clipboard.clear_on_lock);

        let reloaded = config::load_from_path(&config_path).expect("reload config.kdl");
        assert!(reloaded.clipboard.clear_on_lock);

        let mut compositor = CompositorUiData::default();
        let tema_path = dir.path().join("tema.kdl");
        for act in [
            SettingsAction::SetClipboardClearOnLock(false),
            SettingsAction::RefreshPermissions,
            SettingsAction::SetPortalCameraDenied(true),
            SettingsAction::RevokeScreencastTokens,
            SettingsAction::SetAppPermission {
                app_id: "org.mozilla.firefox".into(),
                category: tema_shell::dbus::PermissionCategory::Camera,
                decision: tema_shell::dbus::PermissionDecision::Deny,
            },
        ] {
            assert!(!apply_compositor_action(act, &mut compositor, &tema_path, None, &mut status));
        }

        assert_eq!(
            permission_command_for_action(&SettingsAction::RefreshPermissions),
            Some(PermissionCommand::Refresh)
        );
        assert_eq!(
            permission_command_for_action(&SettingsAction::SetPortalCameraDenied(true)),
            Some(PermissionCommand::SetPortalCameraDenied(true))
        );
        assert_eq!(
            permission_command_for_action(&SettingsAction::RevokeScreencastTokens),
            Some(PermissionCommand::RevokeScreencastTokens)
        );
        assert_eq!(
            permission_command_for_action(&SettingsAction::SetAppPermission {
                app_id: "org.mozilla.firefox".into(),
                category: tema_shell::dbus::PermissionCategory::Camera,
                decision: tema_shell::dbus::PermissionDecision::Allow,
            }),
            Some(PermissionCommand::SetAppPermission {
                app_id: "org.mozilla.firefox".into(),
                category: tema_shell::dbus::PermissionCategory::Camera,
                decision: tema_shell::dbus::PermissionDecision::Allow,
            })
        );
        assert_eq!(
            permission_command_for_action(&SettingsAction::SetClipboardClearOnLock(true)),
            None
        );
    }

    #[test]
    fn locale_action_builds_expected_command() {
        let current = LocaleState {
            initialized: true,
            available: true,
            lang: "en_US.UTF-8".into(),
            lc_time: Some("en_GB.UTF-8".into()),
            lc_numeric: Some("fr_FR.UTF-8".into()),
            lc_monetary: Some("de_DE.UTF-8".into()),
            lc_measurement: None,
            ..Default::default()
        };

        // No-op guards
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleLang(" en_US.UTF-8 ".into()),
                &current
            ),
            None
        );
        assert_eq!(
            locale_command_for_action(&SettingsAction::SetLocaleLang("  ".into()), &current),
            None
        );
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleCategory {
                    category: LocaleCategory::Time,
                    value: Some(" en_GB.UTF-8 ".into()),
                },
                &current
            ),
            None
        );
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleCategory {
                    category: LocaleCategory::Measurement,
                    value: None,
                },
                &current
            ),
            None
        );
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleCategory {
                    category: LocaleCategory::Measurement,
                    value: Some("  ".into()),
                },
                &current
            ),
            None
        );

        // Changing LANG preserves all LC_* overrides.
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleLang(" ja_JP.UTF-8 ".into()),
                &current
            ),
            Some(LocaleCommand::SetLocale {
                lang: "ja_JP.UTF-8".into(),
                lc_time: Some("en_GB.UTF-8".into()),
                lc_numeric: Some("fr_FR.UTF-8".into()),
                lc_monetary: Some("de_DE.UTF-8".into()),
                lc_measurement: None,
            })
        );

        // Updating each category preserves LANG and untouched categories.
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleCategory { category: LocaleCategory::Time, value: None },
                &current
            ),
            Some(LocaleCommand::SetLocale {
                lang: "en_US.UTF-8".into(),
                lc_time: None,
                lc_numeric: Some("fr_FR.UTF-8".into()),
                lc_monetary: Some("de_DE.UTF-8".into()),
                lc_measurement: None,
            })
        );
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleCategory {
                    category: LocaleCategory::Numeric,
                    value: Some("C.UTF-8".into()),
                },
                &current
            ),
            Some(LocaleCommand::SetLocale {
                lang: "en_US.UTF-8".into(),
                lc_time: Some("en_GB.UTF-8".into()),
                lc_numeric: Some("C.UTF-8".into()),
                lc_monetary: Some("de_DE.UTF-8".into()),
                lc_measurement: None,
            })
        );
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleCategory {
                    category: LocaleCategory::Monetary,
                    value: Some("  ".into()),
                },
                &current
            ),
            Some(LocaleCommand::SetLocale {
                lang: "en_US.UTF-8".into(),
                lc_time: Some("en_GB.UTF-8".into()),
                lc_numeric: Some("fr_FR.UTF-8".into()),
                lc_monetary: None,
                lc_measurement: None,
            })
        );
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::SetLocaleCategory {
                    category: LocaleCategory::Measurement,
                    value: Some("en_GB.UTF-8".into()),
                },
                &current
            ),
            Some(LocaleCommand::SetLocale {
                lang: "en_US.UTF-8".into(),
                lc_time: Some("en_GB.UTF-8".into()),
                lc_numeric: Some("fr_FR.UTF-8".into()),
                lc_monetary: Some("de_DE.UTF-8".into()),
                lc_measurement: Some("en_GB.UTF-8".into()),
            })
        );

        // Non-locale actions return None.
        assert_eq!(
            locale_command_for_action(
                &SettingsAction::LaunchImeConfig("fcitx5-configtool".into()),
                &current
            ),
            None
        );
    }

    #[test]
    fn firmware_action_maps_to_expected_command() {
        assert_eq!(
            firmware_action_to_command(&SettingsAction::RefreshFirmware),
            Some(FirmwareCommand::Refresh)
        );
        assert_eq!(
            firmware_action_to_command(&SettingsAction::RefreshFirmwareMetadata),
            Some(FirmwareCommand::RefreshMetadata)
        );
        assert_eq!(
            firmware_action_to_command(&SettingsAction::InstallFirmwareUpdates),
            Some(FirmwareCommand::InstallUpdates { device_id: None })
        );
        assert_eq!(
            firmware_action_to_command(&SettingsAction::InstallFirmwareDevice("bios-1".into())),
            Some(FirmwareCommand::InstallUpdates { device_id: Some("bios-1".into()) })
        );
        assert_eq!(
            firmware_action_to_command(&SettingsAction::SelectPage(SettingsPage::UsersAbout)),
            None
        );
    }

    #[test]
    fn firmware_page_select_triggers_refresh_only_when_uninitialized_and_idle() {
        let idle_uninit = FirmwareState { initialized: false, busy: false, ..Default::default() };
        assert!(should_refresh_firmware_on_page_select(SettingsPage::Firmware, &idle_uninit));
        assert!(!should_refresh_firmware_on_page_select(SettingsPage::UsersAbout, &idle_uninit));

        let initialized = FirmwareState { initialized: true, busy: false, ..Default::default() };
        assert!(!should_refresh_firmware_on_page_select(SettingsPage::Firmware, &initialized));

        let busy = FirmwareState { initialized: false, busy: true, ..Default::default() };
        assert!(!should_refresh_firmware_on_page_select(SettingsPage::Firmware, &busy));
    }

    #[test]
    fn firewall_action_maps_to_expected_command() {
        use tema_shell::dbus::FirewallProtocol;

        assert_eq!(
            firewall_command_for_action(&SettingsAction::SetFirewallPanicMode(true)),
            Some(FirewallCommand::SetPanicMode(true))
        );
        assert_eq!(
            firewall_command_for_action(&SettingsAction::SetFirewallPanicMode(false)),
            Some(FirewallCommand::SetPanicMode(false))
        );
        assert_eq!(
            firewall_command_for_action(&SettingsAction::ToggleFirewallService {
                zone: "public".into(),
                service: "ssh".into(),
                allowed: true,
            }),
            Some(FirewallCommand::SetServiceAllowed {
                zone: "public".into(),
                service: "ssh".into(),
                allowed: true,
            })
        );
        assert_eq!(
            firewall_command_for_action(&SettingsAction::RemoveFirewallPort {
                zone: "home".into(),
                port: "8080".into(),
                protocol: FirewallProtocol::Tcp,
            }),
            Some(FirewallCommand::RemovePort {
                zone: "home".into(),
                port: "8080".into(),
                protocol: FirewallProtocol::Tcp,
            })
        );
        assert_eq!(
            firewall_command_for_action(&SettingsAction::RefreshFirewall),
            Some(FirewallCommand::Refresh)
        );
        assert_eq!(
            firewall_command_for_action(&SettingsAction::SelectFirewallZone("public".into())),
            None
        );
        assert_eq!(
            firewall_command_for_action(&SettingsAction::OpenAddFirewallPortModal("public".into())),
            None
        );
        assert_eq!(
            firewall_command_for_action(&SettingsAction::SetFirewallModalProtocol(
                FirewallProtocol::Udp
            )),
            None
        );
        assert_eq!(firewall_command_for_action(&SettingsAction::SubmitAddFirewallPort), None);
        assert_eq!(firewall_command_for_action(&SettingsAction::CancelModal), None);
    }

    #[test]
    fn cli_parses_sharing_page_flag() {
        for flag in ["sharing", "screen-sharing", "file-sharing", "Sharing"] {
            let parsed =
                parse_cli_args_from([OsString::from("--page"), OsString::from(flag)]).unwrap();
            assert_eq!(parsed.initial_page, Some(SettingsPage::Sharing));
        }
    }

    #[test]
    fn sharing_action_maps_to_expected_command() {
        assert_eq!(
            sharing_command_for_action(&SettingsAction::RefreshSharing),
            Some(SharingCommand::Refresh)
        );
        assert_eq!(
            sharing_command_for_action(&SettingsAction::ToggleSharingService {
                scope: SharingUnitScope::User,
                unit_name: "wayvnc.service".into(),
                active: true,
            }),
            Some(SharingCommand::SetServiceActive {
                scope: SharingUnitScope::User,
                unit_name: "wayvnc.service".into(),
                active: true,
            })
        );
        assert_eq!(
            sharing_command_for_action(&SettingsAction::ToggleSharingService {
                scope: SharingUnitScope::System,
                unit_name: "smb.service".into(),
                active: false,
            }),
            Some(SharingCommand::SetServiceActive {
                scope: SharingUnitScope::System,
                unit_name: "smb.service".into(),
                active: false,
            })
        );
        assert_eq!(
            sharing_command_for_action(&SettingsAction::SelectPage(SettingsPage::Sharing)),
            None
        );
    }

    #[test]
    fn apply_shell_action_updates_power_policy_kdl() {
        use tema_shell::config::{CriticalBatteryAction, LidCloseAction};

        let dir = TempDir::new("apply-power-policy");
        let config_path = dir.path().join("config.kdl");
        fs::write(&config_path, "theme preset=\"clear_navy\"\n").expect("seed config.kdl");

        let mut config = config::load_from_path(&config_path).expect("load seeded config");
        let mut compositor = CompositorUiData::default();
        let mut status = SettingsStatus::default();

        // No-op write for default values returns false without changing status.
        assert!(!apply_setting_action(
            SettingsAction::SetPowerLidCloseAc(LidCloseAction::Suspend),
            &mut config,
            &config_path,
            &mut compositor,
            &config_path,
            None,
            &mut status,
        ));
        assert_eq!(status, SettingsStatus::default());

        for (action, check) in [
            (
                SettingsAction::SetPowerLidCloseAc(LidCloseAction::Lock),
                Box::new(|c: &ShellConfig| c.power.lid_close_ac == LidCloseAction::Lock)
                    as Box<dyn Fn(&ShellConfig) -> bool>,
            ),
            (
                SettingsAction::SetPowerLidCloseBattery(LidCloseAction::Hibernate),
                Box::new(|c: &ShellConfig| c.power.lid_close_battery == LidCloseAction::Hibernate),
            ),
            (
                SettingsAction::SetPowerIgnoreLidWhenDocked(false),
                Box::new(|c: &ShellConfig| !c.power.ignore_lid_when_docked),
            ),
            (
                SettingsAction::SetPowerLockBeforeSuspend(false),
                Box::new(|c: &ShellConfig| !c.power.lock_before_suspend),
            ),
            (
                SettingsAction::SetPowerLowBatteryPct(25),
                Box::new(|c: &ShellConfig| c.power.low_battery_percent == 25),
            ),
            (
                SettingsAction::SetPowerCriticalBatteryPct(12),
                Box::new(|c: &ShellConfig| c.power.critical_battery_percent == 12),
            ),
            (
                SettingsAction::SetPowerCriticalActionPct(7),
                Box::new(|c: &ShellConfig| c.power.critical_action_percent == 7),
            ),
            (
                SettingsAction::SetPowerCriticalBatteryAction(CriticalBatteryAction::PowerOff),
                Box::new(|c: &ShellConfig| {
                    c.power.critical_battery_action == CriticalBatteryAction::PowerOff
                }),
            ),
        ] {
            assert!(apply_setting_action(
                action,
                &mut config,
                &config_path,
                &mut compositor,
                &config_path,
                None,
                &mut status,
            ));
            assert!(!status.is_error, "unexpected error: {:?}", status.message);
            assert!(check(&config));
        }

        let reloaded = config::load_from_path(&config_path).expect("reload config.kdl");
        assert_eq!(reloaded.power, config.power);
    }

    #[test]
    fn cli_parses_weather_and_calendar_aliases_and_weather_actions_persist_kdl() {
        for flag in ["weather", "calendar", "datetime"] {
            let parsed =
                parse_cli_args_from([OsString::from("--page"), OsString::from(flag)]).unwrap();
            assert_eq!(parsed.initial_page, Some(SettingsPage::DateTime));
        }

        let dir = TempDir::new("weather-kdl");
        let config_path = dir.path().join("config.kdl");
        fs::write(&config_path, "shell {\n    bar position=\"top\"\n}\n").expect("seed config.kdl");

        let (mut config, _) =
            config::load_unified_from_path(&config_path).expect("load unified config");
        let mut compositor = CompositorUiData::default();
        let mut status = SettingsStatus::default();

        // Choosing a city activates weather and persists location + name.
        assert!(apply_setting_action(
            SettingsAction::SelectWeatherLocation {
                name: "Paris, France".to_string(),
                lat_e4: 488_566,
                lon_e4: 23_522,
            },
            &mut config,
            &config_path,
            &mut compositor,
            &config_path,
            None,
            &mut status,
        ));
        assert!(!status.is_error);
        assert!(config.weather.enabled);
        assert_eq!(config.weather.location, GeoCoord::from_degrees(48.8566, 2.3522));
        assert_eq!(config.weather.location_name.as_deref(), Some("Paris, France"));

        // Selecting the exact same location again is a no-op.
        assert!(!apply_setting_action(
            SettingsAction::SelectWeatherLocation {
                name: "Paris, France".to_string(),
                lat_e4: 488_566,
                lon_e4: 23_522,
            },
            &mut config,
            &config_path,
            &mut compositor,
            &config_path,
            None,
            &mut status,
        ));

        // Toggles and units persist cleanly.
        for action in [
            SettingsAction::SetWeatherShowInBar(true),
            SettingsAction::SetWeatherAutoLocation(true),
            SettingsAction::SetWeatherTempUnit(tema_shell::config::TemperatureUnit::Fahrenheit),
            SettingsAction::SetWeatherWindUnit(tema_shell::config::WindSpeedUnit::Mph),
            SettingsAction::SetWeatherEnabled(false),
        ] {
            assert!(apply_setting_action(
                action,
                &mut config,
                &config_path,
                &mut compositor,
                &config_path,
                None,
                &mut status,
            ));
            assert!(!status.is_error);
        }

        let (reloaded, _) =
            config::load_unified_from_path(&config_path).expect("reload unified config");
        assert_eq!(reloaded.weather, config.weather);
        assert!(!reloaded.weather.enabled);
        assert!(reloaded.weather.show_in_bar);
        assert!(reloaded.weather.auto_location);
        assert_eq!(
            reloaded.weather.temperature_unit,
            tema_shell::config::TemperatureUnit::Fahrenheit
        );
        assert_eq!(reloaded.weather.wind_unit, tema_shell::config::WindSpeedUnit::Mph);
    }

    #[test]
    fn settings_cursor_shape_prioritizes_text_input_and_interactive_controls() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        view.open_weather_location_modal();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let input_pt = (260..660)
            .step_by(8)
            .flat_map(|x| (180..460).step_by(4).map(move |y| (x as f32, y as f32)))
            .find(|&(x, y)| view.is_over_text_input(x, y))
            .expect("expected a point over modal text input");
        assert_eq!(
            settings_cursor_shape(&view, input_pt.0, input_pt.1),
            wp_cursor_shape_device_v1::SHAPE_TEXT
        );

        let interactive_pt = (260..660)
            .step_by(8)
            .flat_map(|x| (180..460).step_by(4).map(move |y| (x as f32, y as f32)))
            .find(|&(x, y)| !view.is_over_text_input(x, y) && view.is_over_interactive(x, y))
            .expect("expected an interactive point on modal buttons");
        assert_eq!(
            settings_cursor_shape(&view, interactive_pt.0, interactive_pt.1),
            wp_cursor_shape_device_v1::SHAPE_POINTER
        );

        assert_eq!(
            settings_cursor_shape(&view, 10.0, 10.0),
            wp_cursor_shape_device_v1::SHAPE_DEFAULT
        );
    }

    #[test]
    fn settings_poll_timeout_is_none_when_idle_and_picks_min_across_all_seven_deadlines() {
        let now = Instant::now();

        // Completely idle: blocks indefinitely (`None`).
        assert_eq!(compute_settings_poll_timeout_ms(&SettingsPollDeadlines::default(), now), None);

        // Each of the 7 active timers individually produces its exact remaining ms.
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    spinner_next: Some(now + Duration::from_millis(90)),
                    ..Default::default()
                },
                now,
            ),
            Some(90)
        );
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    wifi_connect_next: Some(now + Duration::from_secs(2)),
                    ..Default::default()
                },
                now,
            ),
            Some(2_000)
        );
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    vpn_poll_next: Some(now + Duration::from_millis(1_500)),
                    ..Default::default()
                },
                now,
            ),
            Some(1_500)
        );
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    wifi_scan_deadline: Some(now + Duration::from_millis(4_200)),
                    ..Default::default()
                },
                now,
            ),
            Some(4_200)
        );
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    printer_jobs_next: Some(now + Duration::from_millis(1_800)),
                    ..Default::default()
                },
                now,
            ),
            Some(1_800)
        );
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines { ipc_reconnect_ms: Some(250), ..Default::default() },
                now,
            ),
            Some(250)
        );
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    display_revert_deadline: Some(now + Duration::from_millis(5_500)),
                    ..Default::default()
                },
                now,
            ),
            Some(500)
        );

        // Sub-millisecond deadlines round up to avoid busy-spinning before expiry.
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    spinner_next: Some(now + Duration::from_micros(250)),
                    ..Default::default()
                },
                now,
            ),
            Some(1)
        );

        // Picks minimum across multiple active timers.
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    spinner_next: Some(now + Duration::from_millis(90)),
                    wifi_connect_next: Some(now + Duration::from_millis(2_000)),
                    vpn_poll_next: Some(now + Duration::from_millis(1_500)),
                    wifi_scan_deadline: Some(now + Duration::from_millis(3_000)),
                    printer_jobs_next: Some(now + Duration::from_millis(1_200)),
                    ipc_reconnect_ms: Some(500),
                    display_revert_deadline: Some(now + Duration::from_millis(14_050)),
                    has_buffered_wayland_events: false,
                },
                now,
            ),
            Some(50)
        );

        // Past-due deadline yields `Some(0)`.
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    wifi_scan_deadline: Some(now - Duration::from_millis(10)),
                    display_revert_deadline: Some(now + Duration::from_millis(14_500)),
                    ..Default::default()
                },
                now,
            ),
            Some(0)
        );

        // Buffered Wayland events force `Some(0)` even when idle or timers are in the future.
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines { has_buffered_wayland_events: true, ..Default::default() },
                now,
            ),
            Some(0)
        );
        assert_eq!(
            compute_settings_poll_timeout_ms(
                &SettingsPollDeadlines {
                    spinner_next: Some(now + Duration::from_millis(90)),
                    has_buffered_wayland_events: true,
                    ..Default::default()
                },
                now,
            ),
            Some(0)
        );
    }

    #[test]
    fn display_revert_tick_wakes_on_each_one_second_boundary_and_expiry() {
        let now = Instant::now();
        assert_eq!(ms_until_display_revert_tick(now + Duration::from_millis(14_001), now), 1);
        assert_eq!(ms_until_display_revert_tick(now + Duration::from_millis(14_000), now), 1_000);
        assert_eq!(ms_until_display_revert_tick(now + Duration::from_millis(1_000), now), 1_000);
        assert_eq!(ms_until_display_revert_tick(now + Duration::from_millis(500), now), 500);
        assert_eq!(ms_until_display_revert_tick(now, now), 0);
        assert_eq!(ms_until_display_revert_tick(now - Duration::from_millis(5), now), 0);
    }

    #[test]
    fn vpn_backends_needing_poll_detects_all_transitional_states() {
        use tema_shell::{
            network::VpnBusyOp,
            vpn::{MullvadState, TailscaleState, WarpState},
        };

        // Unavailable/uninstalled or idle steady states should not poll.
        assert_eq!(vpn_backends_needing_poll(&VpnServicesState::default()), (false, false, false));

        let steady = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::Running,
                ..Default::default()
            },
            mullvad: MullvadState {
                installed: true,
                state: MullvadConnectionState::Connected,
                ..Default::default()
            },
            warp: WarpState {
                installed: true,
                state: WarpConnectionState::Disconnected,
                ..Default::default()
            },
        };
        assert_eq!(vpn_backends_needing_poll(&steady), (false, false, false));

        // Transitional Tailscale states trigger Tailscale polling when not busy.
        for state in [
            TailscaleBackendState::Starting,
            TailscaleBackendState::NeedsLogin,
            TailscaleBackendState::NeedsMachineAuth,
        ] {
            let mut vpn = steady.clone();
            vpn.tailscale.backend_state = state;
            assert_eq!(vpn_backends_needing_poll(&vpn), (true, false, false));

            vpn.tailscale.busy_op = Some(VpnBusyOp::Connecting);
            assert_eq!(vpn_backends_needing_poll(&vpn), (false, false, false));
        }

        // Transitional Mullvad states trigger Mullvad polling when not busy.
        for state in [MullvadConnectionState::Connecting, MullvadConnectionState::Disconnecting] {
            let mut vpn = steady.clone();
            vpn.mullvad.state = state;
            assert_eq!(vpn_backends_needing_poll(&vpn), (false, true, false));

            vpn.mullvad.busy_op = Some(VpnBusyOp::Connecting);
            assert_eq!(vpn_backends_needing_poll(&vpn), (false, false, false));
        }

        // Transitional WARP states trigger WARP polling when not busy.
        for state in [WarpConnectionState::Connecting, WarpConnectionState::Disconnecting] {
            let mut vpn = steady.clone();
            vpn.warp.state = state;
            assert_eq!(vpn_backends_needing_poll(&vpn), (false, false, true));

            vpn.warp.busy_op = Some(VpnBusyOp::Disconnecting);
            assert_eq!(vpn_backends_needing_poll(&vpn), (false, false, false));
        }
    }
}
