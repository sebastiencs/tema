use std::{
    env,
    io::Write,
    os::fd::BorrowedFd,
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};

use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
};

use tema_shell::{
    config::{self, BarPosition, ConfigWatcher, Rgba, ShellConfig},
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, RectF,
        RoundedRectStyle, SwapchainError, TextEngine,
    },
    wayland::{
        client::{LayerSurfaceIds, ShellEvent, WaylandClient},
        proto::{
            wp_cursor_shape_device_v1, zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor,
            DRM_FORMAT_ARGB8888,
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

fn parse_config_arg() -> Result<PathBuf, String> {
    let mut args = env::args_os().skip(1);
    let mut config_path = None;
    while let Some(arg) = args.next() {
        if arg == "--config" {
            let path = args
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        }
    }
    Ok(config_path.unwrap_or_else(config::default_config_path))
}

fn bar_anchor(pos: BarPosition) -> Anchor {
    match pos {
        BarPosition::Top => Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
        BarPosition::Bottom => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
    }
}

struct GpuState {
    gbm: Rc<GbmAllocator>,
    renderer: GlesRenderer,
    text: TextEngine,
}

fn init_gpu(client: &WaylandClient) -> Option<GpuState> {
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
    Some(GpuState { gbm, renderer, text: TextEngine::new() })
}

struct BarSurface {
    output_id: u32,
    output_name: Option<String>,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    targets: Vec<Option<EglRenderTarget>>,
}

fn cleanup_bar(bar: &mut BarSurface, client: &mut WaylandClient) {
    bar.targets.clear();
    bar.swapchain.clear(client);
    for buf in bar.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
}

fn map_bar_for_output(
    client: &mut WaylandClient,
    config: &ShellConfig,
    output_id: u32,
    output_name: Option<String>,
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
        .map_err(|e| format!("create_layer_surface: {e}"))?;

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
    Ok(BarSurface {
        output_id,
        output_name,
        ids,
        configured: None,
        scale_120: 120,
        shm_buffers: Vec::new(),
        swapchain,
        swapchain_generation,
        targets: Vec::new(),
    })
}

fn present_bar(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    bar: &mut BarSurface,
    config: &ShellConfig,
    serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
) -> Result<(), String> {
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) = if bar.ids.viewport_id.is_some() {
            let scale_120 = bar.scale_120.max(1);
            let w = ((u64::from(logical_w) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            let h = ((u64::from(logical_h) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            (scale_120 as f32 / 120.0, w, h)
        } else {
            (1.0, logical_w, logical_h)
        };

        let modifiers = client
            .dmabuf_feedback()
            .map(|fb| fb.modifiers_for(DRM_FORMAT_ARGB8888))
            .unwrap_or_default();

        let slot_idx = match bar
            .swapchain
            .acquire(&gpu.gbm, client, phys_w, phys_h, &modifiers)
        {
            Ok(idx) => idx,
            Err(SwapchainError::Exhausted) => {
                log::debug!(
                    "swapchain exhausted for surface={}, skipping frame",
                    bar.ids.surface_id
                );
                return Ok(());
            }
            Err(err) => return Err(format!("swapchain acquire: {err}")),
        };

        let current_gen = bar.swapchain.generation();
        if current_gen != bar.swapchain_generation {
            bar.targets.clear();
            bar.swapchain_generation = current_gen;
        }
        if bar.targets.len() <= slot_idx {
            bar.targets.resize_with(slot_idx + 1, || None);
        }
        if bar.targets[slot_idx].is_none() {
            let target = gpu
                .renderer
                .egl()
                .import_render_target(&bar.swapchain.slot(slot_idx).bo)
                .map_err(|e| format!("EGL import render target: {e}"))?;
            bar.targets[slot_idx] = Some(target);
        }
        let target = bar.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");

        let bar_cfg = config.bar_for_output(bar.output_name.as_deref());
        let output_label = bar.output_name.as_deref().unwrap_or("unknown");
        let label = format!("tema-shell  •  {output_label}  {scale:.2}x");
        let shaped = gpu
            .text
            .shape_line(&label, &config.theme.font, 12.0 * scale, false, None);

        let outer_margin_x = 8.0 * scale;
        let outer_margin_y = 4.0 * scale;
        let pad_x = 14.0 * scale;
        let pill_h = (phys_h as f32 - 2.0 * outer_margin_y).max(1.0);
        let max_pill_w = (phys_w as f32 - 2.0 * outer_margin_x).max(1.0);
        let pill_w = (shaped.width + 2.0 * pad_x).min(max_pill_w).max(1.0);
        let pill_x = outer_margin_x;
        let pill_y = ((phys_h as f32 - pill_h) * 0.5).max(0.0);
        let pill_rect = RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h };
        let pill_radius = (bar_cfg.radius as f32 * scale).min(pill_h * 0.5);
        let border_width = (1.0 * scale).max(1.0);

        let text_x = (pill_x + pad_x).round();
        let text_y = (pill_y + (pill_h - shaped.height) * 0.5).round();

        gpu.renderer.begin_frame(target, Rgba::new(0, 0, 0, 0));
        gpu.renderer.sync_text_atlas(&mut gpu.text);
        gpu.renderer.draw_rounded_rect(
            pill_rect,
            RoundedRectStyle {
                fill: config.theme.surface,
                radius: pill_radius,
                border_width,
                border_color: config.theme.accent,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
        gpu.renderer.set_clip(Some(pill_rect));
        gpu.renderer
            .draw_text(text_x, text_y, &shaped, config.theme.text);
        gpu.renderer.set_clip(None);
        gpu.renderer.end_frame();

        let wl_buffer_id = bar.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(&bar.ids, serial, wl_buffer_id, logical_w, logical_h, phys_w, phys_h);
    } else {
        let buf = client
            .ack_and_present_solid(
                &bar.ids,
                serial,
                logical_w,
                logical_h,
                bar.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid: {e}"))?;
        bar.shm_buffers.push(buf);
    }

    Ok(())
}

fn run() -> Result<(), String> {
    init_logger();
    install_signal_handlers()?;

    let config_path = parse_config_arg()?;
    let mut config =
        config::load_from_path(&config_path).map_err(|e| format!("config error: {e}"))?;
    let mut watcher =
        ConfigWatcher::new(config_path.clone()).map_err(|e| format!("config watcher: {e}"))?;

    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;
    let mut gpu = init_gpu(&client);

    let mut bars = Vec::new();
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
        bars.push(map_bar_for_output(&mut client, &config, output.wl_output_id, output.name)?);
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
        let mut pollfds =
            [PollFd::new(wl_fd, wl_events), PollFd::new(inotify_fd, PollFlags::POLLIN)];

        match poll(&mut pollfds, PollTimeout::NONE) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(format!("poll failed: {e}")),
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
                    if !bars.iter().any(|b| b.output_id == info.wl_output_id) {
                        bars.push(map_bar_for_output(
                            &mut client,
                            &config,
                            info.wl_output_id,
                            info.name,
                        )?);
                    }
                }
                ShellEvent::OutputRemoved { wl_output_id } => {
                    log::info!("output removed: id={wl_output_id}");
                    let mut idx = 0;
                    while idx < bars.len() {
                        if bars[idx].output_id == wl_output_id {
                            let mut bar = bars.remove(idx);
                            cleanup_bar(&mut bar, &mut client);
                        } else {
                            idx += 1;
                        }
                    }
                }
                ShellEvent::LayerConfigured { surface_id, serial, width, height } => {
                    log::info!(
                        "layer configured: surface={surface_id} serial={serial} {width}x{height}"
                    );
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.configured = Some((width, height));
                        present_bar(
                            &mut client,
                            gpu.as_mut(),
                            bar,
                            &config,
                            Some(serial),
                            width,
                            height,
                        )?;
                    }
                }
                ShellEvent::LayerClosed { surface_id } => {
                    log::info!("layer closed: surface={surface_id}");
                    let mut idx = 0;
                    while idx < bars.len() {
                        if bars[idx].ids.surface_id == surface_id {
                            let mut bar = bars.remove(idx);
                            cleanup_bar(&mut bar, &mut client);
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
                            present_bar(&mut client, gpu.as_mut(), bar, &config, None, w, h)?;
                        }
                    }
                }
                ShellEvent::BufferReleased { buffer_id } => {
                    let mut handled = false;
                    if gpu.is_some() {
                        for bar in &mut bars {
                            if bar.swapchain.mark_released(buffer_id) {
                                handled = true;
                                break;
                            }
                        }
                    }
                    if !handled {
                        for bar in &mut bars {
                            if let Some(pos) = bar
                                .shm_buffers
                                .iter()
                                .position(|buf| buf.buffer_id == buffer_id)
                            {
                                bar.shm_buffers.remove(pos);
                                client.destroy_buffer(buffer_id);
                                break;
                            }
                        }
                    }
                }
                ShellEvent::PointerEnter { surface_id, serial, x, y } => {
                    log::info!(
                        "pointer enter: surface={surface_id} serial={serial} ({x:.1}, {y:.1})"
                    );
                    client.set_cursor_shape(serial, wp_cursor_shape_device_v1::SHAPE_POINTER);
                }
                ShellEvent::PointerLeave { surface_id } => {
                    log::info!("pointer leave: surface={surface_id}");
                }
                ShellEvent::PointerMotion { surface_id, x, y } => {
                    log::debug!("pointer motion: surface={surface_id} ({x:.1}, {y:.1})");
                }
                ShellEvent::PointerButton { surface_id, button, pressed } => {
                    log::info!(
                        "pointer button: surface={surface_id} button={button} pressed={pressed}"
                    );
                }
                ShellEvent::Key { keysym, utf8, pressed } => {
                    log::info!("key: keysym=0x{keysym:04x} utf8={utf8:?} pressed={pressed}");
                    if pressed && keysym == 0xff1b {
                        log::info!("Escape pressed, exiting");
                        break 'main_loop;
                    }
                }
                ShellEvent::FrameDone { .. } => {}
            }
        }

        if watcher.drain_changed() {
            match config::load_from_path(&config_path) {
                Ok(new_config) => {
                    log::info!("reloaded config from {}", config_path.display());
                    config = new_config;
                    for bar in &mut bars {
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
                            present_bar(&mut client, gpu.as_mut(), bar, &config, None, w, new_h)?;
                        }
                    }
                }
                Err(err) => {
                    log::error!("config reload error (keeping previous config): {err}");
                }
            }
        }
    }

    log::info!("shutting down");
    for bar in &mut bars {
        cleanup_bar(bar, &mut client);
    }
    let _ = client.flush();
    drop(bars);
    drop(gpu);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log::error!("{err}");
            ExitCode::FAILURE
        }
    }
}
