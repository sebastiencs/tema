use std::{
    env,
    ffi::OsString,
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
    config::{self, ShellConfig},
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, SwapchainError,
    },
    wayland::{
        client::{ShellEvent, WaylandClient, XdgToplevelIds},
        proto::{wp_cursor_shape_device_v1, DRM_FORMAT_ARGB8888},
        shm::ShmBuffer,
    },
};

const DEFAULT_WINDOW_WIDTH: u32 = 920;
const DEFAULT_WINDOW_HEIGHT: u32 = 640;
const MIN_WINDOW_WIDTH: u32 = 720;
const MIN_WINDOW_HEIGHT: u32 = 480;
const WINDOW_TITLE: &str = "Tema Settings";
const WINDOW_APP_ID: &str = "tema-settings";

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
    show_help: bool,
}

fn parse_cli_args_from<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut config_path = None;
    let mut show_help = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else if arg == "--help" || arg == "-h" {
            show_help = true;
        } else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        }
    }

    Ok(CliOptions {
        config_path: config_path.unwrap_or_else(config::default_config_path),
        show_help,
    })
}

fn print_usage() {
    println!(
        "Usage: tema-settings [--config <path>] [-h|--help]\n\
         \n\
         Options:\n\
               --config <path>  Path to tema-shell KDL config file\n\
           -h, --help           Show this help message"
    );
}

struct GpuState {
    _gbm: Rc<GbmAllocator>,
    renderer: GlesRenderer,
}

impl GpuState {
    fn gbm(&self) -> &GbmAllocator {
        &self._gbm
    }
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
    Some(GpuState { _gbm: gbm, renderer })
}

struct WindowState {
    configured: bool,
    pending_serial: Option<u32>,
    logical_w: u32,
    logical_h: u32,
    scale_120: u32,
    dirty: bool,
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
            shm_buffers: Vec::new(),
            targets: Vec::new(),
            swapchain,
            swapchain_generation,
        }
    }
}

fn resolve_configured_size(width: u32, height: u32, current_w: u32, current_h: u32) -> (u32, u32) {
    (
        if width == 0 { current_w.max(MIN_WINDOW_WIDTH) } else { width.max(MIN_WINDOW_WIDTH) },
        if height == 0 { current_h.max(MIN_WINDOW_HEIGHT) } else { height.max(MIN_WINDOW_HEIGHT) },
    )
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

        let target = window.targets[slot_idx]
            .as_ref()
            .expect("render target initialized");
        gpu.renderer.begin_frame(target, config.theme.background);
        gpu.renderer.end_frame();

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
    Ok(())
}

fn run_settings(opts: CliOptions) -> Result<(), String> {
    install_signal_handlers()?;

    let config = match config::load_from_path(&opts.config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::warn!(
                "failed to load config {}: {err}; falling back to defaults",
                opts.config_path.display()
            );
            ShellConfig::default()
        }
    };

    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;
    let ids = client
        .create_xdg_toplevel(WINDOW_TITLE, WINDOW_APP_ID, MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        .map_err(|e| format!("create_xdg_toplevel: {e}"))?;

    // Declare `gpu` before `window` so local reverse drop order drops `window` before `gpu`.
    let mut gpu = init_gpu(&client);
    let mut window = WindowState::new();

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
        let mut pollfds = [PollFd::new(wl_fd, wl_events)];

        match poll(&mut pollfds, PollTimeout::from(100u16)) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => break 'main_loop Err(format!("poll failed: {e}")),
        }

        if !RUNNING.load(Ordering::SeqCst) {
            break 'main_loop Ok(());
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
                }
                ShellEvent::FractionalScale { surface_id, scale_120 }
                    if surface_id == ids.surface_id =>
                {
                    window.scale_120 = scale_120;
                    window.dirty = true;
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
                ShellEvent::Key { keysym, pressed: true, .. }
                    if keysym == xkbcommon::xkb::keysyms::KEY_Escape =>
                {
                    break 'main_loop Ok(());
                }
                ShellEvent::PointerEnter { serial, .. } => {
                    client.set_cursor_shape(serial, wp_cursor_shape_device_v1::SHAPE_DEFAULT);
                }
                ShellEvent::OutputReady(_)
                | ShellEvent::OutputRemoved { .. }
                | ShellEvent::LayerConfigured { .. }
                | ShellEvent::LayerClosed { .. }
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

        if window.configured && window.dirty {
            if let Err(err) = present_window(&mut client, gpu.as_mut(), &ids, &mut window, &config)
            {
                break 'main_loop Err(err);
            }
        }
    };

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
    use super::*;

    #[test]
    fn cli_parses_default_config_and_help() {
        let defaults = parse_cli_args_from(std::iter::empty()).unwrap();
        assert_eq!(defaults.config_path, config::default_config_path());
        assert!(!defaults.show_help);

        let custom =
            parse_cli_args_from([OsString::from("--config"), OsString::from("/tmp/foo.kdl")])
                .unwrap();
        assert_eq!(custom.config_path, PathBuf::from("/tmp/foo.kdl"));
        assert!(!custom.show_help);

        let help_long = parse_cli_args_from([OsString::from("--help")]).unwrap();
        assert!(help_long.show_help);

        let help_short = parse_cli_args_from([OsString::from("-h")]).unwrap();
        assert!(help_short.show_help);

        assert!(parse_cli_args_from([OsString::from("--config")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--unknown")]).is_err());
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
}
