use std::{
    env,
    ffi::OsString,
    io::Write,
    os::fd::BorrowedFd,
    path::PathBuf,
    process::{Command, ExitCode, Stdio},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
};

use tema_shell::{
    config::{self, ConfigWatcher, ShellConfig},
    monitor_dbus::{MonitorDbusCommand, MonitorDbusEvent, MonitorDbusWorker},
    process_ctl::{send_process_signal, set_process_nice, ProcessSignal, ProcessTarget},
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, SwapchainError,
        TextEngine, INITIAL_ATLAS_SIZE,
    },
    telemetry::{read_process_details, MonitorSnapshot, TelemetryCollector},
    ui::{
        MonitorAppAction, MonitorAppView, MonitorKeyOutcome, MonitorModal, MonitorTab,
        ProcessColumn, RefreshRate,
    },
    wayland::{
        client::{ShellEvent, WaylandClient, XdgToplevelIds},
        proto::{wl_pointer, wp_cursor_shape_device_v1, DRM_FORMAT_ARGB8888},
        shm::ShmBuffer,
    },
};

const DEFAULT_WINDOW_WIDTH: u32 = 980;
const DEFAULT_WINDOW_HEIGHT: u32 = 680;
const MIN_WINDOW_WIDTH: u32 = 680;
const MIN_WINDOW_HEIGHT: u32 = 460;
const WINDOW_TITLE: &str = "Tema System Monitor";
const WINDOW_APP_ID: &str = "tema-monitor";

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_signal(_: libc::c_int) {
    RUNNING.store(false, Ordering::SeqCst);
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
    initial_tab: MonitorTab,
    initial_sort: Option<ProcessColumn>,
    show_help: bool,
}

fn parse_cli_args_from<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut config_path = None;
    let mut initial_tab = MonitorTab::Processes;
    let mut initial_sort = None;
    let mut show_help = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else if arg == "--tab" {
            let raw = iter
                .next()
                .ok_or_else(|| "missing tab name after --tab".to_string())?;
            let name = raw.to_string_lossy();
            initial_tab = MonitorTab::from_cli_name(&name)
                .ok_or_else(|| format!("unknown monitor tab: {name}"))?;
        } else if arg == "--sort" {
            let raw = iter
                .next()
                .ok_or_else(|| "missing sort column after --sort".to_string())?;
            let name = raw.to_string_lossy();
            let col = match name.trim().to_ascii_lowercase().as_str() {
                "cpu" => ProcessColumn::Cpu,
                "memory" => ProcessColumn::Memory,
                _ => return Err(format!("unknown sort column: {name}")),
            };
            initial_sort = Some(col);
        } else if arg == "--help" || arg == "-h" {
            show_help = true;
        } else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        }
    }

    Ok(CliOptions {
        config_path: config_path.unwrap_or_else(config::default_config_path),
        initial_tab,
        initial_sort,
        show_help,
    })
}

fn print_usage() {
    println!(
        "Usage: tema-monitor [--config <path>] [--tab <processes|resources|filesystems|services>] [--sort <cpu|memory>] [-h|--help]\n\
         \n\
         Options:\n\
               --config <path>      Path to tema-shell KDL config file\n\
               --tab <TAB>          Initial tab (processes, resources, filesystems, services)\n\
               --sort <cpu|memory>  Initial process sort column (cpu, memory)\n\
           -h, --help               Show this help message"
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

fn init_gpu(client: &WaylandClient, primary_font: &str) -> Option<GpuState> {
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

    let renderer = match GlesRenderer::new(egl) {
        Ok(renderer) => renderer,
        Err(err) => {
            log::warn!("GPU init failed (GLES3 renderer): {err}; falling back to wl_shm");
            return None;
        }
    };

    log::info!("initialized GLES3 GPU renderer via GBM + zwp_linux_dmabuf_v1");
    Some(GpuState {
        _gbm: gbm,
        renderer,
        text: TextEngine::with_config(primary_font, INITIAL_ATLAS_SIZE),
    })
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
    details_open: bool,
    view: MonitorAppView,
    pointer_pos: Option<(f64, f64)>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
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
            details_open: false,
            view: MonitorAppView::new(),
            pointer_pos: None,
            pointer_enter_serial: None,
            last_cursor_shape: None,
            shm_buffers: Vec::new(),
            targets: Vec::new(),
            swapchain,
            swapchain_generation,
        }
    }
}

fn monitor_cursor_shape(view: &MonitorAppView, phys_x: f32, phys_y: f32) -> u32 {
    if view.is_over_search_box(phys_x, phys_y) {
        wp_cursor_shape_device_v1::SHAPE_TEXT
    } else if view.is_over_interactive(phys_x, phys_y) {
        wp_cursor_shape_device_v1::SHAPE_POINTER
    } else {
        wp_cursor_shape_device_v1::SHAPE_DEFAULT
    }
}

fn update_cursor_shape(
    client: &mut WaylandClient,
    window: &mut WindowState,
    phys_x: f32,
    phys_y: f32,
) {
    let Some(serial) = window.pointer_enter_serial else {
        return;
    };
    let shape = monitor_cursor_shape(&window.view, phys_x, phys_y);
    if window.last_cursor_shape != Some(shape) {
        client.set_cursor_shape(serial, shape);
        window.last_cursor_shape = Some(shape);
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

fn present_window(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    ids: &XdgToplevelIds,
    window: &mut WindowState,
    snapshot: &MonitorSnapshot,
    config: &ShellConfig,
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
        window.view.paint(
            &mut gpu.renderer,
            &mut gpu.text,
            snapshot,
            &config.theme,
            phys_w,
            phys_h,
            scale,
        );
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

fn signal_label(sig: ProcessSignal) -> &'static str {
    match sig {
        ProcessSignal::Terminate => "SIGTERM",
        ProcessSignal::Kill => "SIGKILL",
        ProcessSignal::Stop => "SIGSTOP",
        ProcessSignal::Continue => "SIGCONT",
    }
}

fn signal_verb(sig: ProcessSignal) -> &'static str {
    match sig {
        ProcessSignal::Terminate => "terminate",
        ProcessSignal::Kill => "kill",
        ProcessSignal::Stop => "stop",
        ProcessSignal::Continue => "continue",
    }
}

fn selected_process_target(
    view: &MonitorAppView,
    snapshot: &MonitorSnapshot,
) -> Option<ProcessTarget> {
    let pid = view.selected_pid()?;
    snapshot
        .processes
        .iter()
        .find(|p| p.pid == pid)
        .map(|p| ProcessTarget { pid: p.pid, starttime: p.starttime, name: p.name.clone() })
}

fn refresh_telemetry(
    collector: &mut TelemetryCollector,
    snapshot: &mut MonitorSnapshot,
    window: &mut WindowState,
    last_sample_at: &mut Instant,
    now: Instant,
) {
    collector.sample(now);
    *snapshot = collector.monitor_snapshot();
    *last_sample_at = now;
    window.view.sync_visible_pids(snapshot);
    if window.details_open {
        if let Some(pid) = window.view.selected_pid() {
            let details = read_process_details(pid);
            window.details_open = details.is_some();
            window.view.set_details(details);
        } else {
            window.details_open = false;
            window.view.set_details(None);
        }
    }
}

fn execute_signal_and_update(
    target: &ProcessTarget,
    sig: ProcessSignal,
    collector: &mut TelemetryCollector,
    snapshot: &mut MonitorSnapshot,
    window: &mut WindowState,
    last_sample_at: &mut Instant,
    now: Instant,
) {
    match send_process_signal(target, sig) {
        Ok(()) => {
            window.view.set_status_banner(
                format!("Sent {} to {} (PID {})", signal_label(sig), target.name, target.pid),
                false,
            );
            refresh_telemetry(collector, snapshot, window, last_sample_at, now);
        }
        Err(err) => {
            window.view.set_status_banner(
                format!(
                    "Failed to {} {} (PID {}): {err}",
                    signal_verb(sig),
                    target.name,
                    target.pid
                ),
                true,
            );
        }
    }
}

fn ensure_dbus_worker(worker: &mut Option<MonitorDbusWorker>) -> &MonitorDbusWorker {
    worker.get_or_insert_with(MonitorDbusWorker::start)
}

fn apply_dbus_event(
    ev: MonitorDbusEvent,
    collector: &mut TelemetryCollector,
    snapshot: &mut MonitorSnapshot,
    window: &mut WindowState,
    last_sample_at: &mut Instant,
    now: Instant,
) {
    match ev {
        MonitorDbusEvent::UnmountResult { mount_point, result } => match result {
            Ok(()) => {
                window
                    .view
                    .set_status_banner(format!("Unmounted {mount_point}"), false);
                refresh_telemetry(collector, snapshot, window, last_sample_at, now);
            }
            Err(err) => {
                window
                    .view
                    .set_status_banner(format!("Failed to unmount {mount_point}: {err}"), true);
            }
        },
        MonitorDbusEvent::ServicesLoaded { systemd_available, units, error } => {
            window.view.set_services_loaded(systemd_available, units);
            if let Some(err) = error {
                window.view.set_status_banner(err, true);
            }
        }
        MonitorDbusEvent::ServiceActionResult { unit, action, result, .. } => match result {
            Ok(()) => {
                window
                    .view
                    .set_status_banner(format!("{} succeeded for {unit}", action.label()), false);
            }
            Err(err) => {
                window.view.set_status_banner(
                    format!("{} failed for {unit}: {err}", action.label()),
                    true,
                );
            }
        },
    }
    window.dirty = true;
    window.layout_dirty = true;
}

fn drain_dbus_worker(
    dbus_worker: Option<&MonitorDbusWorker>,
    collector: &mut TelemetryCollector,
    snapshot: &mut MonitorSnapshot,
    window: &mut WindowState,
    last_sample_at: &mut Instant,
    now: Instant,
) {
    let Some(worker) = dbus_worker else {
        return;
    };
    let _ = worker.drain_wakeup();
    while let Ok(ev) = worker.try_recv() {
        apply_dbus_event(ev, collector, snapshot, window, last_sample_at, now);
    }
}

/// Returns `true` when the application should close.
#[allow(clippy::too_many_arguments)]
fn handle_monitor_action(
    action: MonitorAppAction,
    client: &mut WaylandClient,
    ids: &XdgToplevelIds,
    collector: &mut TelemetryCollector,
    snapshot: &mut MonitorSnapshot,
    window: &mut WindowState,
    dbus_worker: &mut Option<MonitorDbusWorker>,
    last_sample_at: &mut Instant,
    now: Instant,
) -> bool {
    match action {
        MonitorAppAction::CloseWindow => return true,
        MonitorAppAction::StartWindowDrag => {
            if let Some(serial) = client.last_pointer_button_serial() {
                client.start_xdg_move(ids.toplevel_id, serial);
            }
            return false;
        }
        MonitorAppAction::SelectProcess(pid) => {
            window
                .view
                .apply_action(&MonitorAppAction::SelectProcess(pid));
            let details = read_process_details(pid);
            window.details_open = details.is_some();
            window.view.set_details(details);
        }
        MonitorAppAction::CloseDetails => {
            window.view.apply_action(&MonitorAppAction::CloseDetails);
            window.details_open = false;
        }
        MonitorAppAction::ToggleCpuPctMode => {
            window
                .view
                .apply_action(&MonitorAppAction::ToggleCpuPctMode);
            collector.set_cpu_pct_mode(window.view.cpu_pct_mode());
            refresh_telemetry(collector, snapshot, window, last_sample_at, now);
        }
        MonitorAppAction::ToggleDiskIoColumn => {
            window
                .view
                .apply_action(&MonitorAppAction::ToggleDiskIoColumn);
            collector.set_sample_process_io(window.view.show_disk_io());
            refresh_telemetry(collector, snapshot, window, last_sample_at, now);
        }
        MonitorAppAction::CycleRefreshRate | MonitorAppAction::TogglePause => {
            let was_paused = window.view.refresh_rate() == RefreshRate::Paused;
            window.view.apply_action(&action);
            if was_paused && window.view.refresh_rate() != RefreshRate::Paused {
                refresh_telemetry(collector, snapshot, window, last_sample_at, now);
            }
        }
        MonitorAppAction::RequestSignal(sig) => {
            let Some(target) = selected_process_target(&window.view, snapshot) else {
                if window.view.selected_pid().is_some() {
                    window
                        .view
                        .set_status_banner("Selected process no longer exists", true);
                }
                window.dirty = true;
                window.layout_dirty = true;
                return false;
            };
            match sig {
                ProcessSignal::Terminate | ProcessSignal::Kill => {
                    let child_count = snapshot
                        .processes
                        .iter()
                        .filter(|p| p.ppid == target.pid)
                        .count();
                    window.view.open_confirm_modal(target, sig, child_count);
                }
                ProcessSignal::Stop | ProcessSignal::Continue => {
                    execute_signal_and_update(
                        &target,
                        sig,
                        collector,
                        snapshot,
                        window,
                        last_sample_at,
                        now,
                    );
                }
            }
        }
        MonitorAppAction::ConfirmModal => {
            if let Some(MonitorModal::ConfirmSignal { target, signal, .. }) =
                window.view.take_modal()
            {
                execute_signal_and_update(
                    &target,
                    signal,
                    collector,
                    snapshot,
                    window,
                    last_sample_at,
                    now,
                );
            }
        }
        MonitorAppAction::SetNice(nice) => {
            let Some(target) = selected_process_target(&window.view, snapshot) else {
                if window.view.selected_pid().is_some() {
                    window
                        .view
                        .set_status_banner("Selected process no longer exists", true);
                }
                window.dirty = true;
                window.layout_dirty = true;
                return false;
            };
            match set_process_nice(&target, nice) {
                Ok(()) => {
                    let nice_str = if nice > 0 { format!("+{nice}") } else { nice.to_string() };
                    window.view.set_status_banner(
                        format!("Set nice of {} (PID {}) to {nice_str}", target.name, target.pid),
                        false,
                    );
                }
                Err(err) => {
                    window.view.set_status_banner(
                        format!(
                            "Failed to set nice for {} (PID {}): {err}",
                            target.name, target.pid
                        ),
                        true,
                    );
                }
            }
        }
        MonitorAppAction::SwitchTab(MonitorTab::Services) => {
            window
                .view
                .apply_action(&MonitorAppAction::SwitchTab(MonitorTab::Services));
            if !window.view.services.loaded && !window.view.services.loading {
                window.view.set_services_loading(true);
                ensure_dbus_worker(dbus_worker).send(MonitorDbusCommand::RefreshServices);
            }
        }
        MonitorAppAction::OpenMount(path) => {
            let mut cmd = Command::new("xdg-open");
            cmd.arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            tema_shell::mem_hygiene::scrub_child_env(&mut cmd);
            match cmd.spawn() {
                Ok(child) => {
                    tema_shell::reaper::global().register(child);
                }
                Err(err) => {
                    window
                        .view
                        .set_status_banner(format!("Failed to open {path}: {err}"), true);
                }
            }
        }
        MonitorAppAction::UnmountMount(path) => {
            window
                .view
                .set_status_banner(format!("Unmounting {path}..."), false);
            ensure_dbus_worker(dbus_worker).send(MonitorDbusCommand::UnmountMountPoint(path));
        }
        MonitorAppAction::RefreshServices => {
            window.view.set_services_loading(true);
            ensure_dbus_worker(dbus_worker).send(MonitorDbusCommand::RefreshServices);
        }
        MonitorAppAction::TriggerServiceAction { scope, unit, action } => {
            window
                .view
                .set_status_banner(format!("{} {unit}...", action.label()), false);
            ensure_dbus_worker(dbus_worker).send(MonitorDbusCommand::ControlService {
                scope,
                unit,
                action,
            });
        }
        other => {
            window.view.apply_action(&other);
        }
    }

    window.dirty = true;
    window.layout_dirty = true;
    false
}

fn run_monitor(opts: CliOptions) -> Result<(), String> {
    install_signal_handlers()?;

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

    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;
    let ids = client
        .create_xdg_toplevel(WINDOW_TITLE, WINDOW_APP_ID, MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        .map_err(|e| format!("create_xdg_toplevel: {e}"))?;

    // Declare `gpu` before `window` so local reverse drop order drops `window` before `gpu`.
    let mut gpu = init_gpu(&client, &config.theme.font);
    let mut window = WindowState::new();
    window.view.set_tab(opts.initial_tab);
    if let Some(col) = opts.initial_sort {
        window.view.set_sort_column(col);
    }
    let mut dbus_worker: Option<MonitorDbusWorker> = None;
    if opts.initial_tab == MonitorTab::Services {
        window.view.set_services_loading(true);
        ensure_dbus_worker(&mut dbus_worker).send(MonitorDbusCommand::RefreshServices);
    }

    let mut collector = TelemetryCollector::new();
    collector.set_monitor_mode(true);
    collector.set_cpu_pct_mode(window.view.cpu_pct_mode());
    collector.set_sample_process_io(window.view.show_disk_io());
    let mut last_sample_at = Instant::now();
    collector.sample(last_sample_at);
    let mut snapshot = collector.monitor_snapshot();
    window.view.sync_visible_pids(&snapshot);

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
        let dbus_wakeup_fd = dbus_worker
            .as_ref()
            .and_then(|w| w.wakeup_fd())
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });
        let reaper_fd = tema_shell::reaper::global()
            .poll_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });

        let mut pollfds = Vec::with_capacity(4);
        pollfds.push(PollFd::new(wl_fd, wl_events));
        if let Some(fd) = shell_watcher_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        if let Some(fd) = dbus_wakeup_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        let reaper_poll_idx = reaper_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });

        let now = Instant::now();
        let timeout = match window.view.refresh_rate().interval_ms() {
            None => PollTimeout::NONE,
            Some(interval_ms) => {
                let deadline = last_sample_at + Duration::from_millis(interval_ms);
                let remaining_ms = deadline.saturating_duration_since(now).as_millis();
                PollTimeout::try_from(remaining_ms).unwrap_or(PollTimeout::MAX)
            }
        };

        match poll(&mut pollfds, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => break 'main_loop Err(format!("poll failed: {e}")),
        }

        let reaper_ready = reaper_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| flags.intersects(PollFlags::POLLIN));
        drop(pollfds);

        if reaper_ready {
            let _ = tema_shell::reaper::global().reap_ready();
        }

        if !RUNNING.load(Ordering::SeqCst) {
            break 'main_loop Ok(());
        }

        let now = Instant::now();
        if let Some(interval_ms) = window.view.refresh_rate().interval_ms() {
            if now.saturating_duration_since(last_sample_at) >= Duration::from_millis(interval_ms) {
                refresh_telemetry(
                    &mut collector,
                    &mut snapshot,
                    &mut window,
                    &mut last_sample_at,
                    now,
                );
                window.dirty = true;
                window.layout_dirty = true;
            }
        }

        if let Some(watcher) = shell_watcher.as_mut() {
            if watcher.drain_changed() {
                match config::load_from_path(&opts.config_path) {
                    Ok(new_cfg) => {
                        if new_cfg != config {
                            let theme_changed = new_cfg.theme != config.theme;
                            config = new_cfg;
                            if theme_changed {
                                if let Some(gpu) = gpu.as_mut() {
                                    gpu.text.ensure_font_family(&config.theme.font);
                                }
                                window.dirty = true;
                                window.layout_dirty = true;
                            }
                        }
                    }
                    Err(err) => {
                        log::warn!("failed to reload config {}: {err}", opts.config_path.display());
                    }
                }
            }
        }

        drain_dbus_worker(
            dbus_worker.as_ref(),
            &mut collector,
            &mut snapshot,
            &mut window,
            &mut last_sample_at,
            now,
        );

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
                    let was_paused = window.view.refresh_rate() == RefreshRate::Paused;
                    match window.view.handle_key(keysym, &utf8, modifiers) {
                        MonitorKeyOutcome::Redraw => {
                            if was_paused && window.view.refresh_rate() != RefreshRate::Paused {
                                refresh_telemetry(
                                    &mut collector,
                                    &mut snapshot,
                                    &mut window,
                                    &mut last_sample_at,
                                    Instant::now(),
                                );
                            }
                            window.dirty = true;
                            window.layout_dirty = true;
                        }
                        MonitorKeyOutcome::Action(action) => {
                            if handle_monitor_action(
                                action,
                                &mut client,
                                &ids,
                                &mut collector,
                                &mut snapshot,
                                &mut window,
                                &mut dbus_worker,
                                &mut last_sample_at,
                                Instant::now(),
                            ) {
                                break 'main_loop Ok(());
                            }
                        }
                        MonitorKeyOutcome::Unhandled => {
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
                    }
                    update_cursor_shape(&mut client, &mut window, phys_x, phys_y);
                }
                ShellEvent::PointerLeave { surface_id } if surface_id == ids.surface_id => {
                    window.pointer_pos = None;
                    window.pointer_enter_serial = None;
                    window.last_cursor_shape = None;
                    if window.view.clear_hover() {
                        window.dirty = true;
                    }
                }
                ShellEvent::PointerMotion { surface_id, x, y } if surface_id == ids.surface_id => {
                    window.pointer_pos = Some((x, y));
                    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                    let phys_x = x as f32 * scale;
                    let phys_y = y as f32 * scale;
                    if window.view.set_hovered(phys_x, phys_y) {
                        window.dirty = true;
                    }
                    update_cursor_shape(&mut client, &mut window, phys_x, phys_y);
                }
                ShellEvent::PointerButton { surface_id, button, pressed: true }
                    if surface_id == ids.surface_id && button == wl_pointer::BTN_LEFT =>
                {
                    let Some((x, y)) = window.pointer_pos else {
                        continue;
                    };
                    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                    let phys_x = x as f32 * scale;
                    let phys_y = y as f32 * scale;
                    if let Some(action) = window.view.hit_test(phys_x, phys_y) {
                        if handle_monitor_action(
                            action,
                            &mut client,
                            &ids,
                            &mut collector,
                            &mut snapshot,
                            &mut window,
                            &mut dbus_worker,
                            &mut last_sample_at,
                            Instant::now(),
                        ) {
                            break 'main_loop Ok(());
                        }
                    }
                }
                ShellEvent::PointerAxis { surface_id, axis, value }
                    if surface_id == ids.surface_id
                        && axis == wl_pointer::AXIS_VERTICAL_SCROLL
                        && value.is_finite() =>
                {
                    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                    let mult = if value.abs() < 8.0 { 1.5 } else { 4.0 };
                    let delta_px = value as f32 * mult * scale;
                    window.view.scroll_by(delta_px);
                    if let Some((px, py)) = window.pointer_pos {
                        window
                            .view
                            .set_hovered(px as f32 * scale, py as f32 * scale);
                    }
                    window.dirty = true;
                    window.layout_dirty = true;
                }
                ShellEvent::FrameDone { surface_id } if surface_id == ids.surface_id => {
                    window.frame_pending = false;
                }
                ShellEvent::OutputReady(_)
                | ShellEvent::OutputRemoved { .. }
                | ShellEvent::LayerConfigured { .. }
                | ShellEvent::LayerClosed { .. }
                | ShellEvent::PointerEnter { .. }
                | ShellEvent::PointerLeave { .. }
                | ShellEvent::PointerMotion { .. }
                | ShellEvent::PointerButton { .. }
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

        if window.configured && window.dirty && (!window.frame_pending || window.layout_dirty) {
            if let Err(err) =
                present_window(&mut client, gpu.as_mut(), &ids, &mut window, &snapshot, &config)
            {
                break 'main_loop Err(err);
            }
        }
    };

    let _ = tema_shell::reaper::global().reap_ready();
    window.targets.clear();
    window.swapchain.clear(&mut client);
    for buf in window.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_xdg_toplevel(&ids);
    let _ = client.flush();
    drop(window);
    drop(gpu);
    loop_result
}

fn main() -> ExitCode {
    tema_shell::mem_hygiene::init_gui_process();
    init_logger();
    let opts = match parse_cli_args_from(env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("tema-monitor: {err}");
            return ExitCode::FAILURE;
        }
    };
    if opts.show_help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    match run_monitor(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log::error!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_defaults_tab_and_config_override() {
        let defaults = parse_cli_args_from(Vec::<OsString>::new()).expect("default args");
        assert_eq!(defaults.config_path, config::default_config_path());
        assert_eq!(defaults.initial_tab, MonitorTab::Processes);
        assert_eq!(defaults.initial_sort, None);
        assert!(!defaults.show_help);

        let custom = parse_cli_args_from([
            OsString::from("--config"),
            OsString::from("/tmp/custom-tema.kdl"),
            OsString::from("--tab"),
            OsString::from("resources"),
        ])
        .expect("custom args");
        assert_eq!(custom.config_path, PathBuf::from("/tmp/custom-tema.kdl"));
        assert_eq!(custom.initial_tab, MonitorTab::Resources);
        assert!(!custom.show_help);

        let help = parse_cli_args_from([OsString::from("-h")]).expect("help flag");
        assert!(help.show_help);

        let fs_tab = parse_cli_args_from([OsString::from("--tab"), OsString::from("file-systems")])
            .expect("filesystems tab");
        assert_eq!(fs_tab.initial_tab, MonitorTab::FileSystems);

        let svc_tab = parse_cli_args_from([OsString::from("--tab"), OsString::from("services")])
            .expect("services tab");
        assert_eq!(svc_tab.initial_tab, MonitorTab::Services);
    }

    #[test]
    fn cli_rejects_unknown_tab_and_unknown_flag() {
        let unknown_tab = parse_cli_args_from([OsString::from("--tab"), OsString::from("network")])
            .expect_err("unknown tab must fail");
        assert!(unknown_tab.contains("unknown monitor tab"));

        let missing_tab =
            parse_cli_args_from([OsString::from("--tab")]).expect_err("missing tab must fail");
        assert!(missing_tab.contains("missing tab name"));

        let missing_cfg = parse_cli_args_from([OsString::from("--config")])
            .expect_err("missing config must fail");
        assert!(missing_cfg.contains("missing path"));

        let unknown_flag =
            parse_cli_args_from([OsString::from("--bogus")]).expect_err("unknown flag must fail");
        assert!(unknown_flag.contains("unknown argument"));
    }

    #[test]
    fn parse_cli_args_accepts_sort_cpu_and_memory() {
        let cpu = parse_cli_args_from([OsString::from("--sort"), OsString::from("cpu")])
            .expect("--sort cpu");
        assert_eq!(cpu.initial_sort, Some(ProcessColumn::Cpu));

        let mem = parse_cli_args_from([OsString::from("--sort"), OsString::from("Memory")])
            .expect("--sort Memory");
        assert_eq!(mem.initial_sort, Some(ProcessColumn::Memory));

        let unknown = parse_cli_args_from([OsString::from("--sort"), OsString::from("disk")])
            .expect_err("unknown --sort value must fail");
        assert!(unknown.contains("unknown sort column"));

        let missing = parse_cli_args_from([OsString::from("--sort")])
            .expect_err("missing --sort value must fail");
        assert!(missing.contains("missing sort column"));
    }

    #[test]
    fn apply_dbus_event_updates_services_and_status_banners() {
        use tema_shell::monitor_dbus::{ServiceActionKind, ServiceScope, SystemdUnitEntry};

        let mut collector = TelemetryCollector::new();
        let mut last_sample_at = Instant::now();
        let mut snapshot = collector.monitor_snapshot();
        let mut window = WindowState::new();
        window.view.set_services_loading(true);

        apply_dbus_event(
            MonitorDbusEvent::ServicesLoaded {
                systemd_available: true,
                units: vec![SystemdUnitEntry {
                    name: "ssh.service".to_string(),
                    description: "OpenBSD Secure Shell server".to_string(),
                    load_state: "loaded".to_string(),
                    active_state: "active".to_string(),
                    sub_state: "running".to_string(),
                    scope: ServiceScope::System,
                }],
                error: None,
            },
            &mut collector,
            &mut snapshot,
            &mut window,
            &mut last_sample_at,
            Instant::now(),
        );
        assert!(window.view.services.loaded);
        assert!(!window.view.services.loading);
        assert!(window.view.services.systemd_available);
        assert_eq!(window.view.services.units.len(), 1);
        assert!(window.dirty);
        assert!(window.layout_dirty);

        window.dirty = false;
        window.layout_dirty = false;
        apply_dbus_event(
            MonitorDbusEvent::ServiceActionResult {
                scope: ServiceScope::System,
                unit: "ssh.service".to_string(),
                action: ServiceActionKind::Restart,
                result: Err("Access denied".to_string()),
            },
            &mut collector,
            &mut snapshot,
            &mut window,
            &mut last_sample_at,
            Instant::now(),
        );
        assert_eq!(
            window.view.status_banner(),
            Some(("Restart failed for ssh.service: Access denied", true))
        );
        assert!(window.dirty);
        assert!(window.layout_dirty);

        window.dirty = false;
        window.layout_dirty = false;
        apply_dbus_event(
            MonitorDbusEvent::UnmountResult { mount_point: "/mnt/usb".to_string(), result: Ok(()) },
            &mut collector,
            &mut snapshot,
            &mut window,
            &mut last_sample_at,
            Instant::now(),
        );
        assert_eq!(window.view.status_banner(), Some(("Unmounted /mnt/usb", false)));
        assert!(window.dirty);
        assert!(window.layout_dirty);
    }

    #[test]
    fn cursor_shape_matches_search_interactive_and_modal_targets() {
        use tema_shell::{
            config::{ThemeConfig, ThemePreset},
            process_ctl::{ProcessSignal, ProcessTarget},
            render::TextEngine,
            ui::monitor_app::MonitorAppAction,
        };

        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let snap = TelemetryCollector::new().monitor_snapshot();
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        let find_point = |v: &MonitorAppView, pred: &dyn Fn(Option<MonitorAppAction>) -> bool| {
            for y in (4..680).step_by(8) {
                for x in (4..980).step_by(12) {
                    if pred(v.hit_test(x as f32, y as f32)) {
                        return Some((x as f32, y as f32));
                    }
                }
            }
            None
        };

        let (sx, sy) =
            find_point(&view, &|a| a == Some(MonitorAppAction::FocusSearch)).expect("search box");
        assert_eq!(monitor_cursor_shape(&view, sx, sy), wp_cursor_shape_device_v1::SHAPE_TEXT);

        let (tx, ty) =
            find_point(&view, &|a| a == Some(MonitorAppAction::SwitchTab(MonitorTab::Services)))
                .expect("services tab button");
        assert_eq!(monitor_cursor_shape(&view, tx, ty), wp_cursor_shape_device_v1::SHAPE_POINTER);

        let (ex, ey) = find_point(&view, &|a| a.is_none()).expect("non-interactive background");
        assert_eq!(monitor_cursor_shape(&view, ex, ey), wp_cursor_shape_device_v1::SHAPE_DEFAULT);

        // Services tab also gets SHAPE_TEXT over search box.
        view.set_tab(MonitorTab::Services);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        let (sv_sx, sv_sy) = find_point(&view, &|a| a == Some(MonitorAppAction::FocusSearch))
            .expect("services search box");
        assert_eq!(
            monitor_cursor_shape(&view, sv_sx, sv_sy),
            wp_cursor_shape_device_v1::SHAPE_TEXT
        );

        // Modal open: backdrop & card get SHAPE_DEFAULT, modal buttons get SHAPE_POINTER.
        view.open_confirm_modal(
            ProcessTarget { pid: 1000, starttime: 1, name: "worker".to_string() },
            ProcessSignal::Terminate,
            0,
        );
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert_eq!(
            monitor_cursor_shape(&view, sv_sx, sv_sy),
            wp_cursor_shape_device_v1::SHAPE_DEFAULT
        );
        assert_eq!(monitor_cursor_shape(&view, 4.0, 4.0), wp_cursor_shape_device_v1::SHAPE_DEFAULT);
        assert_eq!(
            monitor_cursor_shape(&view, 490.0, 340.0),
            wp_cursor_shape_device_v1::SHAPE_DEFAULT
        );
        let (confirm_x, confirm_y) =
            find_point(&view, &|a| a == Some(MonitorAppAction::ConfirmModal))
                .expect("modal confirm button");
        assert_eq!(
            monitor_cursor_shape(&view, confirm_x, confirm_y),
            wp_cursor_shape_device_v1::SHAPE_POINTER
        );
    }
}
