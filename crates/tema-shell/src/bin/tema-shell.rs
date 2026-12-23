use std::{
    env,
    io::Write,
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
    process::ExitCode,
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
    audio::{AudioBackend, AudioCommand},
    clock,
    config::{self, BarModule, BarPosition, ConfigWatcher, Rgba, ShellConfig, WallpaperMode},
    ctl::{self, CtlReply, CtlRequest, CtlServer},
    dbus::DbusRuntime,
    ipc::{TemaIpcClient, TemaState},
    mpris::MediaCommand,
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, SwapchainError,
        TextEngine,
    },
    telemetry::{ProcessSort, TelemetryCollector},
    ui::{
        BarAction, BarView, BentoMonitorView, MonitorAction, PopupBackdrop, WallpaperRenderer,
        BENTO_LOGICAL_H, BENTO_LOGICAL_W,
    },
    wayland::{
        client::{LayerSurfaceIds, ShellEvent, WaylandClient},
        proto::{
            wl_pointer, wp_cursor_shape_device_v1, zwlr_layer_shell_v1, zwlr_layer_surface_v1,
            Anchor, DRM_FORMAT_ARGB8888,
        },
        shm::ShmBuffer,
    },
};

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_signal(_: libc::c_int) {
    RUNNING.store(false, Ordering::SeqCst);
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
        let cmd = args.next().ok_or_else(|| {
            "missing control command after `ctl` (expected one of: reload, toggle-control-center, toggle-dnd, toggle-stats, quit)".to_string()
        })?;
        if let Some(extra) = args.next() {
            return Err(format!(
                "unexpected argument after ctl command: {}",
                extra.to_string_lossy()
            ));
        }
        let cmd_str = cmd.to_string_lossy();
        let req = ctl::parse_ctl_cli_arg(&cmd_str)?;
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
    wallpaper: WallpaperRenderer,
    renderer: GlesRenderer,
    text: TextEngine,
}

impl GpuState {
    fn gbm(&self) -> &GbmAllocator {
        &self._gbm
    }
}

fn init_gpu(client: &WaylandClient, wallpaper_mode: &WallpaperMode) -> Option<GpuState> {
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
    Some(GpuState { _gbm: gbm, wallpaper, renderer, text: TextEngine::new() })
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

fn close_monitor_popup(
    monitor_popup: &mut Option<MonitorSurface>,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
) {
    if let Some(mut monitor) = monitor_popup.take() {
        cleanup_monitor(&mut monitor, client);
    }
    backdrop.close(client);
    collector.set_full_mode(false);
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
            zwlr_layer_surface_v1::KB_ON_DEMAND,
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

fn present_wallpaper(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    wp: &mut WallpaperSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (_scale, phys_w, phys_h) =
            compute_surface_size(&wp.ids, wp.scale_120, logical_w, logical_h);

        let Some(slot_idx) = acquire_gpu_slot(
            client,
            gpu.gbm(),
            &gpu.renderer,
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

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        gpu.wallpaper
            .draw(&mut gpu.renderer, phys_w as f32, phys_h as f32);
        gpu.renderer.end_frame();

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
fn toggle_monitor_popup(
    monitor_popup: &mut Option<MonitorSurface>,
    backdrop: &mut PopupBackdrop,
    collector: &mut TelemetryCollector,
    client: &mut WaylandClient,
    config: &ShellConfig,
    target_output: Option<(u32, Option<String>)>,
    next_sample_at: &mut Instant,
    bars: &mut [BarSurface],
    bars_dirty: &mut bool,
) -> Result<(), String> {
    if monitor_popup.is_some() || backdrop.is_open() {
        close_monitor_popup(monitor_popup, backdrop, collector, client);
        return Ok(());
    }

    let (output_id, output_name) = match target_output {
        Some((id, name)) => (Some(id), name),
        None => (None, None),
    };

    backdrop
        .open(client, output_id)
        .map_err(|e| format!("open monitor backdrop: {e}"))?;

    let bar_cfg = config.bar_for_output(output_name.as_deref());
    let margin_gap = 12_i32;
    let bar_clearance = bar_cfg.height as i32 + margin_gap;
    let (anchor, top_margin, bottom_margin) = match bar_cfg.position {
        BarPosition::Top => (Anchor::RIGHT | Anchor::TOP, bar_clearance, 0),
        BarPosition::Bottom => (Anchor::RIGHT | Anchor::BOTTOM, 0, bar_clearance),
    };

    let ids = match client.create_layer_surface(
        output_id,
        zwlr_layer_shell_v1::LAYER_OVERLAY,
        "tema-shell-monitor",
        BENTO_LOGICAL_W,
        BENTO_LOGICAL_H,
        anchor,
        0,
        zwlr_layer_surface_v1::KB_NONE,
    ) {
        Ok(ids) => ids,
        Err(err) => {
            backdrop.close(client);
            return Err(format!("create_layer_surface monitor: {err}"));
        }
    };

    client.set_layer_margins(ids.layer_surface_id, top_margin, margin_gap, bottom_margin, 0);

    let now = Instant::now();
    collector.set_full_mode(true);
    collector.sample(now);
    *next_sample_at = now + Duration::from_millis(stats_interval_ms(config));
    let snap = collector.snapshot();
    for bar in bars.iter_mut() {
        bar.view.set_telemetry(snap.clone());
    }
    *bars_dirty = true;

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    *monitor_popup = Some(MonitorSurface {
        output_id,
        ids,
        configured: None,
        scale_120: 120,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
        view: BentoMonitorView::new(),
        pointer_enter_serial: None,
        last_cursor_shape: None,
        pointer_pos: None,
    });

    log::info!(
        "opened Bento system monitor on output={:?} ({:?}) {}x{}",
        output_id,
        output_name,
        BENTO_LOGICAL_W,
        BENTO_LOGICAL_H
    );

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
    tema: &TemaState,
) -> Result<bool, String> {
    match config::load_from_path(config_path) {
        Ok(new_config) => {
            log::info!("reloaded config from {}", config_path.display());
            *config = new_config;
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
                        None,
                        w,
                        new_h,
                        bar.view.has_active_animations(),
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

fn run_ctl(req: CtlRequest) -> ExitCode {
    let sock_path = ctl::default_ctl_socket_path();
    match ctl::send_ctl_request(&sock_path, &req) {
        Ok(CtlReply::Ok) => ExitCode::SUCCESS,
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

fn run_daemon(config_path: PathBuf) -> Result<(), String> {
    init_logger();
    install_signal_handlers()?;

    let mut config =
        config::load_from_path(&config_path).map_err(|e| format!("config error: {e}"))?;
    let mut watcher =
        ConfigWatcher::new(config_path.clone()).map_err(|e| format!("config watcher: {e}"))?;
    let mut ctl_server = CtlServer::bind(ctl::default_ctl_socket_path())
        .map_err(|e| format!("ctl socket bind: {e}"))?;
    let audio = AudioBackend::start();
    let dbus = DbusRuntime::start();

    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;
    let mut gpu = init_gpu(&client, &config.wallpaper);
    let mut tema_ipc = TemaIpcClient::connect_default();
    let boot_now = Instant::now();
    let mut next_clock_tick =
        boot_now + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(&config)));
    let mut collector = TelemetryCollector::new();
    collector.sample(boot_now);
    let mut next_sample_at = boot_now + Duration::from_millis(stats_interval_ms(&config));

    let mut wallpapers = Vec::new();
    let mut bars = Vec::new();
    let mut backdrop = PopupBackdrop::new();
    let mut monitor_popup: Option<MonitorSurface> = None;

    let initial_outputs = client.outputs().to_vec();
    for output in initial_outputs {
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
        let mut bar = map_bar_for_output(
            &mut client,
            &config,
            output.wl_output_id,
            output.name,
            &audio,
            &dbus,
        )?;
        bar.view.set_telemetry(collector.snapshot().clone());
        bars.push(bar);
    }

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
        let mut pollfds = Vec::with_capacity(6);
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

        let now = Instant::now();
        let clock_timeout_ms = ms_until_deadline(next_clock_tick, now);
        let sample_timeout_ms = ms_until_deadline(next_sample_at, now);
        let mut timeout_ms = clock_timeout_ms.min(sample_timeout_ms);
        if let Some(reconnect_ms) = tema_ipc.ms_until_reconnect(now) {
            timeout_ms = timeout_ms.min(reconnect_ms);
        }
        let poll_timeout = PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::MAX);

        match poll(&mut pollfds, poll_timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(format!("poll failed: {e}")),
        }

        let now = Instant::now();
        let ipc_ready = ipc_poll_idx
            .and_then(|idx| pollfds[idx].revents())
            .is_some_and(|flags| {
                flags.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR)
            });

        let mut bars_dirty = false;
        if !tema_ipc.is_connected() {
            if tema_ipc.try_connect(now) {
                bars_dirty = true;
            }
        } else if ipc_ready && tema_ipc.drain_events(now) {
            bars_dirty = true;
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
                    )?;
                }
            }
        }

        let events = client
            .dispatch_pending()
            .map_err(|e| format!("Wayland dispatch: {e}"))?;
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
                        bars.push(bar);
                    }
                }
                ShellEvent::OutputRemoved { wl_output_id } => {
                    log::info!("output removed: id={wl_output_id}");
                    if monitor_popup
                        .as_ref()
                        .is_some_and(|m| m.output_id == Some(wl_output_id))
                    {
                        close_monitor_popup(
                            &mut monitor_popup,
                            &mut backdrop,
                            &mut collector,
                            &mut client,
                        );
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
                        present_monitor(
                            &mut client,
                            gpu.as_mut(),
                            monitor,
                            &config,
                            &collector,
                            Some(serial),
                            w,
                            h,
                        )?;
                    }
                }
                ShellEvent::LayerClosed { surface_id } => {
                    log::info!("layer closed: surface={surface_id}");
                    if backdrop.surface_id() == Some(surface_id)
                        || monitor_popup
                            .as_ref()
                            .is_some_and(|m| m.ids.surface_id == surface_id)
                    {
                        close_monitor_popup(
                            &mut monitor_popup,
                            &mut backdrop,
                            &mut collector,
                            &mut client,
                        );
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
                            )?;
                        }
                    }
                }
                ShellEvent::BufferReleased { buffer_id } => {
                    let mut handled = false;
                    let mut released_bar_idx = None;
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
                ShellEvent::PointerEnter { surface_id, serial, x, y } => {
                    log::debug!(
                        "pointer enter: surface={surface_id} serial={serial} ({x:.1}, {y:.1})"
                    );
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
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
                        if bar.view.set_hovered(hit, Instant::now()) {
                            if let Some((w, h)) = bar.configured {
                                present_bar(
                                    &mut client,
                                    gpu.as_mut(),
                                    bar,
                                    &config,
                                    tema_ipc.state(),
                                    None,
                                    w,
                                    h,
                                    bar.view.has_active_animations(),
                                )?;
                            }
                        }
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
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
                    } else {
                        client.set_cursor_shape(serial, wp_cursor_shape_device_v1::SHAPE_DEFAULT);
                    }
                }
                ShellEvent::PointerLeave { surface_id } => {
                    log::debug!("pointer leave: surface={surface_id}");
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.pointer_enter_serial = None;
                        bar.last_cursor_shape = None;
                        if bar.view.set_hovered(None, Instant::now()) {
                            if let Some((w, h)) = bar.configured {
                                present_bar(
                                    &mut client,
                                    gpu.as_mut(),
                                    bar,
                                    &config,
                                    tema_ipc.state(),
                                    None,
                                    w,
                                    h,
                                    bar.view.has_active_animations(),
                                )?;
                            }
                        }
                    } else if let Some(monitor) = monitor_popup
                        .as_mut()
                        .filter(|m| m.ids.surface_id == surface_id)
                    {
                        monitor.pointer_enter_serial = None;
                        monitor.last_cursor_shape = None;
                        monitor.pointer_pos = None;
                    }
                }
                ShellEvent::PointerMotion { surface_id, x, y } => {
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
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
                        if bar.view.set_hovered(hit, Instant::now()) {
                            if let Some((w, h)) = bar.configured {
                                present_bar(
                                    &mut client,
                                    gpu.as_mut(),
                                    bar,
                                    &config,
                                    tema_ipc.state(),
                                    None,
                                    w,
                                    h,
                                    bar.view.has_active_animations(),
                                )?;
                            }
                        }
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
                    }
                }
                ShellEvent::PointerButton { surface_id, button, pressed } => {
                    log::info!(
                        "pointer button: surface={surface_id} button={button} pressed={pressed}"
                    );
                    if pressed && backdrop.surface_id() == Some(surface_id) {
                        close_monitor_popup(
                            &mut monitor_popup,
                            &mut backdrop,
                            &mut collector,
                            &mut client,
                        );
                    } else if pressed {
                        if let Some(monitor) = monitor_popup
                            .as_mut()
                            .filter(|m| m.ids.surface_id == surface_id)
                        {
                            if button == wl_pointer::BTN_LEFT {
                                if let Some((x, y)) = monitor.pointer_pos {
                                    let scale = effective_scale(&monitor.ids, monitor.scale_120);
                                    if let Some(action) = monitor
                                        .view
                                        .hit_test((x as f32) * scale, (y as f32) * scale)
                                    {
                                        let sort = match action {
                                            MonitorAction::SortCpu => ProcessSort::Cpu,
                                            MonitorAction::SortRam => ProcessSort::Memory,
                                        };
                                        let now = Instant::now();
                                        collector.set_process_sort(sort);
                                        collector.sample(now);
                                        next_sample_at =
                                            now + Duration::from_millis(stats_interval_ms(&config));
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
                                            )?;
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
                                    (
                                        bar.output_id,
                                        bar.output_name.clone(),
                                        is_media,
                                        is_audio,
                                        action,
                                    )
                                });
                            if let Some((output_id, output_name, is_media, is_audio, action)) =
                                bar_click
                            {
                                if is_media {
                                    match button {
                                        0x110 => dbus.send_media(MediaCommand::PlayPause),
                                        0x111 => dbus.send_media(MediaCommand::Next),
                                        0x112 => dbus.send_media(MediaCommand::Previous),
                                        _ => {}
                                    }
                                } else if button == wl_pointer::BTN_LEFT {
                                    if is_audio {
                                        audio.send(AudioCommand::ToggleDefaultSinkMute);
                                    } else if let Some(action) = action {
                                        match action {
                                            BarAction::SwitchWorkspace(idx) => {
                                                if let Err(e) = tema_ipc.switch_workspace(idx) {
                                                    log::warn!(
                                                        "switch_workspace({idx}) failed: {e}"
                                                    );
                                                }
                                            }
                                            BarAction::ToggleStats => {
                                                toggle_monitor_popup(
                                                    &mut monitor_popup,
                                                    &mut backdrop,
                                                    &mut collector,
                                                    &mut client,
                                                    &config,
                                                    Some((output_id, output_name)),
                                                    &mut next_sample_at,
                                                    &mut bars,
                                                    &mut bars_dirty,
                                                )?;
                                            }
                                            BarAction::ToggleControlCenter => {
                                                log::debug!(
                                                    "bar action ToggleControlCenter clicked"
                                                );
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
                        if let Some(bar) = bars.iter().find(|b| b.ids.surface_id == surface_id) {
                            if let Some(hit) = bar.view.hovered() {
                                if let Some(step) = bar.view.audio_step_for_hit(hit) {
                                    let delta_pct =
                                        if value < 0.0 { step as i8 } else { -(step as i8) };
                                    audio.send(AudioCommand::StepDefaultSinkVolume { delta_pct });
                                }
                            }
                        }
                    }
                }
                ShellEvent::Key { keysym, utf8, pressed } => {
                    log::info!("key: keysym=0x{keysym:04x} utf8={utf8:?} pressed={pressed}");
                    if pressed
                        && keysym == 0xff1b
                        && (monitor_popup.is_some() || backdrop.is_open())
                    {
                        log::info!("Escape pressed, closing Bento system monitor");
                        close_monitor_popup(
                            &mut monitor_popup,
                            &mut backdrop,
                            &mut collector,
                            &mut client,
                        );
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
                                    None,
                                    w,
                                    h,
                                    active,
                                )?;
                            }
                        }
                    }
                }
                ShellEvent::SessionLocked
                | ShellEvent::SessionFinished
                | ShellEvent::LockSurfaceConfigured { .. } => {}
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
                        None,
                        w,
                        h,
                        bar.view.has_active_animations(),
                    )?;
                }
            }
        }

        if dbus.drain_wakeup() {
            let snap = dbus.snapshot();
            for bar in &mut bars {
                bar.view.set_dbus_snapshot(snap.clone());
                if let Some((w, h)) = bar.configured {
                    present_bar(
                        &mut client,
                        gpu.as_mut(),
                        bar,
                        &config,
                        tema_ipc.state(),
                        None,
                        w,
                        h,
                        bar.view.has_active_animations(),
                    )?;
                }
            }
        }

        if watcher.drain_changed()
            && reload_config(
                &config_path,
                &mut config,
                &mut client,
                gpu.as_mut(),
                &mut bars,
                &mut wallpapers,
                tema_ipc.state(),
            )?
        {
            let now = Instant::now();
            next_clock_tick =
                now + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(&config)));
            next_sample_at = now + Duration::from_millis(stats_interval_ms(&config));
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
                    )?;
                }
            }
            bars_dirty = false;
        }

        for req in ctl_server.drain_requests() {
            match req {
                CtlRequest::Reload => {
                    log::info!("ctl reload requested");
                    if reload_config(
                        &config_path,
                        &mut config,
                        &mut client,
                        gpu.as_mut(),
                        &mut bars,
                        &mut wallpapers,
                        tema_ipc.state(),
                    )? {
                        let now = Instant::now();
                        next_clock_tick = now
                            + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(
                                &config,
                            )));
                        next_sample_at = now + Duration::from_millis(stats_interval_ms(&config));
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
                                )?;
                            }
                        }
                        bars_dirty = false;
                    }
                }
                CtlRequest::ToggleStats => {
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
                        &mut backdrop,
                        &mut collector,
                        &mut client,
                        &config,
                        target_output,
                        &mut next_sample_at,
                        &mut bars,
                        &mut bars_dirty,
                    )?;
                }
                CtlRequest::ToggleControlCenter | CtlRequest::ToggleDnd => {
                    log::info!("ctl command {req:?} received");
                }
                CtlRequest::Quit => {
                    log::info!("ctl quit requested");
                    break 'main_loop;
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
    close_monitor_popup(&mut monitor_popup, &mut backdrop, &mut collector, &mut client);
    for bar in &mut bars {
        cleanup_bar(bar, &mut client);
    }
    for wp in &mut wallpapers {
        cleanup_wallpaper(wp, &mut client);
    }
    let _ = client.flush();
    drop(monitor_popup);
    drop(bars);
    drop(wallpapers);
    drop(ctl_server);
    drop(gpu);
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
}
