use std::{
    env,
    io::Write,
    os::fd::BorrowedFd,
    path::PathBuf,
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
};

use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
};

use tema_shell::{
    config::{self, BarPosition, ConfigWatcher, ShellConfig},
    wayland::{
        client::{LayerSurfaceIds, ShellEvent, WaylandClient},
        proto::{wp_cursor_shape_device_v1, zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor},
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

struct BarSurface {
    output_id: u32,
    output_name: Option<String>,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    scale_120: u32,
    buffers: Vec<ShmBuffer>,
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

    Ok(BarSurface {
        output_id,
        output_name,
        ids,
        configured: None,
        scale_120: 120,
        buffers: Vec::new(),
    })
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

    while RUNNING.load(Ordering::SeqCst) {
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
                    bars.retain(|b| b.output_id != wl_output_id);
                }
                ShellEvent::LayerConfigured { surface_id, serial, width, height } => {
                    log::info!(
                        "layer configured: surface={surface_id} serial={serial} {width}x{height}"
                    );
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.configured = Some((width, height));
                        let buf = client
                            .ack_and_present_solid(
                                &bar.ids,
                                Some(serial),
                                width,
                                height,
                                bar.scale_120,
                                config.theme.background,
                            )
                            .map_err(|e| format!("present solid: {e}"))?;
                        bar.buffers.push(buf);
                    }
                }
                ShellEvent::LayerClosed { surface_id } => {
                    log::info!("layer closed: surface={surface_id}");
                    bars.retain(|b| b.ids.surface_id != surface_id);
                }
                ShellEvent::FractionalScale { surface_id, scale_120 } => {
                    log::info!(
                        "fractional scale: surface={surface_id} scale_120={scale_120} ({:.2}x)",
                        scale_120 as f64 / 120.0
                    );
                    if let Some(bar) = bars.iter_mut().find(|b| b.ids.surface_id == surface_id) {
                        bar.scale_120 = scale_120;
                        if let Some((w, h)) = bar.configured {
                            let buf = client
                                .ack_and_present_solid(
                                    &bar.ids,
                                    None,
                                    w,
                                    h,
                                    scale_120,
                                    config.theme.background,
                                )
                                .map_err(|e| format!("re-present on scale: {e}"))?;
                            bar.buffers.push(buf);
                        }
                    }
                }
                ShellEvent::BufferReleased { buffer_id } => {
                    for bar in &mut bars {
                        if let Some(pos) = bar
                            .buffers
                            .iter()
                            .position(|buf| buf.buffer_id == buffer_id)
                        {
                            bar.buffers.remove(pos);
                            client.destroy_buffer(buffer_id);
                            break;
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
                        return Ok(());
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
                            let buf = client
                                .ack_and_present_solid(
                                    &bar.ids,
                                    None,
                                    w,
                                    new_h,
                                    bar.scale_120,
                                    config.theme.background,
                                )
                                .map_err(|e| format!("re-present on reload: {e}"))?;
                            bar.buffers.push(buf);
                        }
                    }
                }
                Err(err) => {
                    log::error!("config reload error (keeping previous config): {err}");
                }
            }
        }
    }

    log::info!("signal received, shutting down");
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
