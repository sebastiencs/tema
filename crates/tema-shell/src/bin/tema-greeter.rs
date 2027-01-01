use std::{
    env,
    ffi::OsString,
    io::Write,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::PathBuf,
    process::{Command, ExitCode},
    rc::Rc,
    sync::mpsc::TryRecvError,
    time::{Instant, SystemTime, UNIX_EPOCH},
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
    config::{self, Rgba, ShellConfig, TextRenderingMode, WallpaperMode},
    greetd::{self, GreetdEvent, GreetdSession},
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, RoundedRectStyle,
        SwapchainError, TextEngine, COMPACT_ATLAS_SIZE,
    },
    ui::{
        compute_layout, HitId, LayoutOutput, PasswordEvent, PasswordInput, TextSpec, UiBackground,
        UiContent, UiNode, WallpaperRenderer,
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

const MAX_ANIM_DT_SECS: f32 = 0.05;
const XKB_KEY_TAB: u32 = 0xff09;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;

const HIT_USER: HitId = HitId(1);
const HIT_SESSION: HitId = HitId(2);
const HIT_REBOOT: HitId = HitId(3);
const HIT_POWEROFF: HitId = HitId(4);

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
        "Usage: tema-greeter [--config <path>]\n\
         \n\
         Options:\n\
               --config <path>  Path to tema-shell KDL config file\n\
           -h, --help           Show this help message"
    );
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

struct GreeterSurface {
    output_id: u32,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    pending_serial: Option<u32>,
    scale_120: u32,
    layout: LayoutOutput,
    pointer_pos: Option<(f64, f64)>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    needs_redraw: bool,
    frame_pending: bool,
    shm_buffers: Vec<ShmBuffer>,
    // `targets` must be declared before `swapchain` so EGLImage targets drop before GBM BOs.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
}

fn cleanup_greeter_surface(surface: &mut GreeterSurface, client: &mut WaylandClient) {
    surface.targets.clear();
    surface.swapchain.clear(client);
    for buf in surface.shm_buffers.drain(..) {
        client.destroy_buffer(buf.buffer_id);
    }
    client.destroy_layer_surface(&surface.ids);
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
            log::debug!("swapchain exhausted for greeter surface={surface_id}, skipping frame");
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

fn map_greeter_surface_for_output(
    client: &mut WaylandClient,
    output_id: u32,
    output_name: Option<&str>,
) -> Result<GreeterSurface, String> {
    let ids = client
        .create_layer_surface(
            Some(output_id),
            zwlr_layer_shell_v1::LAYER_OVERLAY,
            "tema-greeter",
            0,
            0,
            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            -1,
            zwlr_layer_surface_v1::KB_EXCLUSIVE,
        )
        .map_err(|e| format!("create_layer_surface greeter: {e}"))?;

    log::info!(
        "created greeter layer surface={} on output={} ({:?})",
        ids.surface_id,
        output_id,
        output_name
    );

    let swapchain = DmabufSwapchain::new();
    let swapchain_generation = swapchain.generation();
    Ok(GreeterSurface {
        output_id,
        ids,
        configured: None,
        pending_serial: None,
        scale_120: 120,
        layout: LayoutOutput::default(),
        pointer_pos: None,
        pointer_enter_serial: None,
        last_cursor_shape: None,
        needs_redraw: false,
        frame_pending: false,
        shm_buffers: Vec::new(),
        targets: Vec::new(),
        swapchain,
        swapchain_generation,
    })
}

fn build_selector_pill(
    label: &str,
    value: &str,
    value_color: Rgba,
    hit_id: HitId,
    config: &ShellConfig,
    inner_w: f32,
    border_w: f32,
    scale: f32,
) -> UiNode {
    let theme = &config.theme;
    let pill_h = (40.0 * scale).max(24.0);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(inner_w),
                height: Dimension::length(pill_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * scale),
                right: LengthPercentage::length(14.0 * scale),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: taffy::Rect {
                left: LengthPercentage::length(border_w),
                right: LengthPercentage::length(border_w),
                top: LengthPercentage::length(border_w),
                bottom: LengthPercentage::length(border_w),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: theme.background,
            radius: 10.0 * scale,
            border_width: border_w,
            border_color: theme.accent,
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        }),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            UiNode {
                style: Style::default(),
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Text(TextSpec {
                    text: label.to_string(),
                    font_family: theme.font.clone(),
                    font_size_px: 13.0 * scale,
                    bold: false,
                    color: theme.secondary_text,
                }),
            },
            UiNode {
                style: Style {
                    max_size: Size {
                        width: LengthPercentageAuto::length((inner_w * 0.65).max(40.0)),
                        height: LengthPercentageAuto::auto(),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Text(TextSpec {
                    text: value.to_string(),
                    font_family: theme.font.clone(),
                    font_size_px: 14.0 * scale,
                    bold: true,
                    color: value_color,
                }),
            },
        ]),
    }
}

fn build_power_button(
    label: &str,
    text_color: Rgba,
    hit_id: HitId,
    config: &ShellConfig,
    border_w: f32,
    scale: f32,
) -> UiNode {
    let theme = &config.theme;
    let btn_h = (36.0 * scale).max(22.0);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::length(btn_h) },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * scale),
                right: LengthPercentage::length(12.0 * scale),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: taffy::Rect {
                left: LengthPercentage::length(border_w),
                right: LengthPercentage::length(border_w),
                top: LengthPercentage::length(border_w),
                bottom: LengthPercentage::length(border_w),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: theme.background,
            radius: 10.0 * scale,
            border_width: border_w,
            border_color: theme.accent,
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        }),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: label.to_string(),
                font_family: theme.font.clone(),
                font_size_px: 13.0 * scale,
                bold: false,
                color: text_color,
            }),
        }]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_greeter_card_tree(
    config: &ShellConfig,
    username: &str,
    session_name: &str,
    password: &PasswordInput,
    prompt_placeholder: Option<&str>,
    clock_time: &str,
    clock_date: &str,
    phys_w: f32,
    phys_h: f32,
    scale: f32,
) -> UiNode {
    let theme = &config.theme;
    let card_w = (420.0 * scale).min((phys_w - 32.0 * scale).max(160.0));
    let pad_x = 28.0 * scale;
    let pad_y = 32.0 * scale;
    let inner_w = (card_w - 2.0 * pad_x).max(80.0);
    let border_w = (1.0 * scale).max(1.0);
    let pill_border_w = (1.5 * scale).max(1.0);
    let shake_px = password.shake_offset_px(scale);

    let (pw_text, pw_color) = if password.is_submitting() {
        ("Authenticating...".to_string(), theme.secondary_text)
    } else if !password.is_empty() {
        (password.display_text(), theme.text)
    } else {
        (prompt_placeholder.unwrap_or("Enter password").to_string(), theme.muted)
    };

    let pw_border_color = if password.error_message().is_some() {
        theme.danger
    } else if !password.is_empty() || password.is_submitting() {
        theme.highlight
    } else {
        theme.accent
    };

    let user_pill = build_selector_pill(
        "User", username, theme.text, HIT_USER, config, inner_w, border_w, scale,
    );
    let session_pill = build_selector_pill(
        "Session",
        session_name,
        theme.highlight,
        HIT_SESSION,
        config,
        inner_w,
        border_w,
        scale,
    );

    let pw_pill_h = (44.0 * scale).max(24.0);
    let password_pill = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(inner_w),
                height: Dimension::length(pw_pill_h),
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
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: theme.background,
            radius: pw_pill_h * 0.5,
            border_width: pill_border_w,
            border_color: pw_border_color,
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
                text: pw_text,
                font_family: theme.font.clone(),
                font_size_px: 15.0 * scale,
                bold: false,
                color: pw_color,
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
            style: Style {
                margin: taffy::Rect {
                    left: LengthPercentageAuto::ZERO,
                    right: LengthPercentageAuto::ZERO,
                    top: LengthPercentageAuto::ZERO,
                    bottom: LengthPercentageAuto::length(8.0 * scale),
                },
                ..Default::default()
            },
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
        user_pill,
        session_pill,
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

    let power_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(10.0 * scale),
                height: LengthPercentage::ZERO,
            },
            margin: taffy::Rect {
                left: LengthPercentageAuto::ZERO,
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::length(4.0 * scale),
                bottom: LengthPercentageAuto::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_power_button("Reboot", theme.secondary_text, HIT_REBOOT, config, border_w, scale),
            build_power_button("Power Off", theme.danger, HIT_POWEROFF, config, border_w, scale),
        ]),
    };
    card_children.push(power_row);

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
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![card]),
    }
}

#[allow(clippy::too_many_arguments)]
fn present_greeter_surface(
    client: &mut WaylandClient,
    gpu: Option<&mut GpuState>,
    surface: &mut GreeterSurface,
    config: &ShellConfig,
    username: &str,
    session_name: &str,
    password: &PasswordInput,
    prompt_placeholder: Option<&str>,
) -> Result<(), String> {
    let Some((logical_w, logical_h)) = surface.configured else {
        return Ok(());
    };
    let logical_w = logical_w.max(1);
    let logical_h = logical_h.max(1);
    let serial = surface.pending_serial.take();

    if let Some(gpu) = gpu {
        let (scale, phys_w, phys_h) =
            compute_surface_size(&surface.ids, surface.scale_120, logical_w, logical_h);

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
        let root = build_greeter_card_tree(
            config,
            username,
            session_name,
            password,
            prompt_placeholder,
            &clock_time,
            &clock_date,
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

        surface.layout = layout;
        surface.needs_redraw = false;

        if password.is_animating() && !surface.frame_pending {
            client.request_frame(surface.ids.surface_id);
            surface.frame_pending = true;
        }
        let wl_buffer_id = surface.swapchain.slot(slot_idx).wl_buffer_id;
        client.present_buffer(
            &surface.ids,
            serial,
            wl_buffer_id,
            logical_w,
            logical_h,
            phys_w,
            phys_h,
        );
    } else {
        if password.is_animating() && !surface.frame_pending {
            client.request_frame(surface.ids.surface_id);
            surface.frame_pending = true;
        }
        let buf = client
            .ack_and_present_solid(
                &surface.ids,
                serial,
                logical_w,
                logical_h,
                surface.scale_120,
                config.theme.background,
            )
            .map_err(|e| format!("present solid greeter surface: {e}"))?;
        surface.shm_buffers.push(buf);
        surface.needs_redraw = false;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn redraw_configured_surfaces(
    client: &mut WaylandClient,
    mut gpu: Option<&mut GpuState>,
    surfaces: &mut [GreeterSurface],
    config: &ShellConfig,
    username: &str,
    session_name: &str,
    password: &PasswordInput,
    prompt_placeholder: Option<&str>,
) -> Result<(), String> {
    for surface in surfaces.iter_mut() {
        if surface.configured.is_some() {
            surface.needs_redraw = true;
            present_greeter_surface(
                client,
                gpu.as_deref_mut(),
                surface,
                config,
                username,
                session_name,
                password,
                prompt_placeholder,
            )?;
        }
    }
    Ok(())
}

fn hit_test_surface(surface: &GreeterSurface, logical_x: f64, logical_y: f64) -> Option<HitId> {
    let scale = effective_scale(&surface.ids, surface.scale_120);
    surface
        .layout
        .hit_test((logical_x as f32) * scale, (logical_y as f32) * scale)
}

fn cursor_shape_for_hit(hit: Option<HitId>) -> u32 {
    if hit.is_some() {
        wp_cursor_shape_device_v1::SHAPE_POINTER
    } else {
        wp_cursor_shape_device_v1::SHAPE_DEFAULT
    }
}

fn spawn_power_action(action: &str) -> Result<(), String> {
    Command::new("systemctl")
        .arg(action)
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("systemctl {action} failed: {err}"))
}

fn run_greeter(opts: CliOptions) -> Result<(), String> {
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
    let users = greetd::discover_users();
    let sessions = greetd::discover_sessions();
    let mut selected_user = 0usize;
    let mut selected_session = 0usize;

    let (wakeup_read, wakeup_write) = create_wakeup_pipe()?;
    let mut client = WaylandClient::connect().map_err(|e| format!("Wayland connect: {e}"))?;

    // Initialize `gpu` before `surfaces` so `surfaces` drops first on exit.
    let mut gpu =
        init_gpu(&client, &config.wallpaper, &config.theme.font, config.theme.text_rendering);
    let mut surfaces: Vec<GreeterSurface> = Vec::new();

    let initial_outputs = client.outputs().to_vec();
    for output in initial_outputs {
        if !surfaces.iter().any(|s| s.output_id == output.wl_output_id) {
            surfaces.push(map_greeter_surface_for_output(
                &mut client,
                output.wl_output_id,
                output.name.as_deref(),
            )?);
        }
    }

    let mut password = PasswordInput::new();
    let mut auth_session: Option<GreetdSession> = None;
    let mut awaiting_prompt = false;
    let mut prompt_placeholder: Option<String> = None;
    let mut last_anim_tick = Instant::now();
    let mut last_clock_minute = format_local_time(b"%H:%M\0");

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
        let mut pollfds = [PollFd::new(wl_fd, wl_events), PollFd::new(wake_fd, PollFlags::POLLIN)];

        let any_frame_pending = surfaces
            .iter()
            .any(|s| s.configured.is_some() && s.frame_pending);
        let timeout = if password.is_animating() && !any_frame_pending {
            PollTimeout::from(16u16)
        } else {
            PollTimeout::from(millis_until_next_minute())
        };

        match poll(&mut pollfds, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(e) => break 'main_loop Err(format!("poll failed: {e}")),
        }

        let wakeup_ready = pollfds[1]
            .revents()
            .is_some_and(|flags| flags.contains(PollFlags::POLLIN));
        if wakeup_ready {
            drain_wakeup_pipe(wake_fd);
        }

        let events = match client.dispatch_pending() {
            Ok(events) => events,
            Err(err) => break 'main_loop Err(format!("Wayland dispatch: {err}")),
        };

        let mut frame_done_received = false;
        for event in events {
            match event {
                ShellEvent::OutputReady(info) => {
                    if let Some(gpu) = gpu.as_mut() {
                        gpu.wallpaper.set_max_dims(
                            tema_shell::ui::wallpaper::max_output_physical_dims(client.outputs()),
                        );
                    }
                    if !surfaces.iter().any(|s| s.output_id == info.wl_output_id) {
                        log::info!(
                            "hotplugged output ready in greeter: id={} name={:?}",
                            info.wl_output_id,
                            info.name
                        );
                        match map_greeter_surface_for_output(
                            &mut client,
                            info.wl_output_id,
                            info.name.as_deref(),
                        ) {
                            Ok(surface) => surfaces.push(surface),
                            Err(err) => break 'main_loop Err(err),
                        }
                    }
                }
                ShellEvent::OutputRemoved { wl_output_id } => {
                    log::info!("output removed in greeter: id={wl_output_id}");
                    let mut idx = 0;
                    while idx < surfaces.len() {
                        if surfaces[idx].output_id == wl_output_id {
                            let mut surface = surfaces.remove(idx);
                            cleanup_greeter_surface(&mut surface, &mut client);
                        } else {
                            idx += 1;
                        }
                    }
                }
                ShellEvent::LayerConfigured { surface_id, serial, width, height } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.configured = Some((width.max(1), height.max(1)));
                        surface.pending_serial = Some(serial);
                        surface.needs_redraw = true;
                        let username = &users[selected_user];
                        let session_name = &sessions[selected_session].name;
                        if let Err(err) = present_greeter_surface(
                            &mut client,
                            gpu.as_mut(),
                            surface,
                            &config,
                            username,
                            session_name,
                            &password,
                            prompt_placeholder.as_deref(),
                        ) {
                            break 'main_loop Err(err);
                        }
                    }
                }
                ShellEvent::LayerClosed { surface_id } => {
                    log::info!("greeter layer surface closed: surface={surface_id}");
                    if let Some(pos) = surfaces.iter().position(|s| s.ids.surface_id == surface_id)
                    {
                        let mut surface = surfaces.remove(pos);
                        cleanup_greeter_surface(&mut surface, &mut client);
                    }
                }
                ShellEvent::FractionalScale { surface_id, scale_120 } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.scale_120 = scale_120;
                        if surface.configured.is_some() {
                            surface.needs_redraw = true;
                            let username = &users[selected_user];
                            let session_name = &sessions[selected_session].name;
                            if let Err(err) = present_greeter_surface(
                                &mut client,
                                gpu.as_mut(),
                                surface,
                                &config,
                                username,
                                session_name,
                                &password,
                                prompt_placeholder.as_deref(),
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
                            let username = &users[selected_user];
                            let session_name = &sessions[selected_session].name;
                            if let Err(err) = present_greeter_surface(
                                &mut client,
                                gpu.as_mut(),
                                surface,
                                &config,
                                username,
                                session_name,
                                &password,
                                prompt_placeholder.as_deref(),
                            ) {
                                break 'main_loop Err(err);
                            }
                        }
                    }
                }
                ShellEvent::PointerEnter { surface_id, serial, x, y } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.pointer_pos = Some((x, y));
                        surface.pointer_enter_serial = Some(serial);
                        let hit = hit_test_surface(surface, x, y);
                        let shape = cursor_shape_for_hit(hit);
                        client.set_cursor_shape(serial, shape);
                        surface.last_cursor_shape = Some(shape);
                    } else {
                        client.set_cursor_shape(serial, wp_cursor_shape_device_v1::SHAPE_DEFAULT);
                    }
                }
                ShellEvent::PointerLeave { surface_id } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.pointer_pos = None;
                        surface.pointer_enter_serial = None;
                        surface.last_cursor_shape = None;
                    }
                }
                ShellEvent::PointerMotion { surface_id, x, y } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.pointer_pos = Some((x, y));
                        let hit = hit_test_surface(surface, x, y);
                        if let Some(serial) = surface.pointer_enter_serial {
                            let shape = cursor_shape_for_hit(hit);
                            if surface.last_cursor_shape != Some(shape) {
                                client.set_cursor_shape(serial, shape);
                                surface.last_cursor_shape = Some(shape);
                            }
                        }
                    }
                }
                ShellEvent::PointerButton { surface_id, button, pressed } => {
                    if pressed && button == wl_pointer::BTN_LEFT {
                        let hit = surfaces
                            .iter()
                            .find(|s| s.ids.surface_id == surface_id)
                            .and_then(|s| {
                                s.pointer_pos.and_then(|(x, y)| hit_test_surface(s, x, y))
                            });
                        let mut changed = false;
                        match hit {
                            Some(HIT_USER) if auth_session.is_none() => {
                                selected_user = (selected_user + 1) % users.len();
                                changed = true;
                            }
                            Some(HIT_SESSION) if auth_session.is_none() => {
                                selected_session = (selected_session + 1) % sessions.len();
                                changed = true;
                            }
                            Some(HIT_REBOOT) if auth_session.is_none() => {
                                if let Err(err) = spawn_power_action("reboot") {
                                    log::error!("{err}");
                                    password.trigger_error(err);
                                    last_anim_tick = Instant::now();
                                    changed = true;
                                }
                            }
                            Some(HIT_POWEROFF) if auth_session.is_none() => {
                                if let Err(err) = spawn_power_action("poweroff") {
                                    log::error!("{err}");
                                    password.trigger_error(err);
                                    last_anim_tick = Instant::now();
                                    changed = true;
                                }
                            }
                            _ => {}
                        }
                        if changed {
                            let username = &users[selected_user];
                            let session_name = &sessions[selected_session].name;
                            if let Err(err) = redraw_configured_surfaces(
                                &mut client,
                                gpu.as_mut(),
                                &mut surfaces,
                                &config,
                                username,
                                session_name,
                                &password,
                                prompt_placeholder.as_deref(),
                            ) {
                                break 'main_loop Err(err);
                            }
                        }
                    }
                }
                ShellEvent::Key { keysym, utf8, pressed, .. } => {
                    if !pressed {
                        continue;
                    }
                    if keysym == XKB_KEY_ESCAPE && auth_session.is_some() {
                        if let Some(session) = auth_session.take() {
                            session.cancel();
                        }
                        awaiting_prompt = false;
                        prompt_placeholder = None;
                        password.clear();
                        password.set_submitting(false);
                        password.set_echo_visible(false);
                        password.set_allow_empty_submit(false);
                        password.set_info_message(None);
                        password.set_error_message(None);
                        let username = &users[selected_user];
                        let session_name = &sessions[selected_session].name;
                        if let Err(err) = redraw_configured_surfaces(
                            &mut client,
                            gpu.as_mut(),
                            &mut surfaces,
                            &config,
                            username,
                            session_name,
                            &password,
                            prompt_placeholder.as_deref(),
                        ) {
                            break 'main_loop Err(err);
                        }
                    } else if keysym == XKB_KEY_TAB && auth_session.is_none() {
                        selected_session = (selected_session + 1) % sessions.len();
                        let username = &users[selected_user];
                        let session_name = &sessions[selected_session].name;
                        if let Err(err) = redraw_configured_surfaces(
                            &mut client,
                            gpu.as_mut(),
                            &mut surfaces,
                            &config,
                            username,
                            session_name,
                            &password,
                            prompt_placeholder.as_deref(),
                        ) {
                            break 'main_loop Err(err);
                        }
                    } else if keysym == XKB_KEY_ISO_LEFT_TAB && auth_session.is_none() {
                        selected_user = (selected_user + 1) % users.len();
                        let username = &users[selected_user];
                        let session_name = &sessions[selected_session].name;
                        if let Err(err) = redraw_configured_surfaces(
                            &mut client,
                            gpu.as_mut(),
                            &mut surfaces,
                            &config,
                            username,
                            session_name,
                            &password,
                            prompt_placeholder.as_deref(),
                        ) {
                            break 'main_loop Err(err);
                        }
                    } else {
                        match password.handle_key(keysym, &utf8, pressed) {
                            PasswordEvent::Changed | PasswordEvent::Cleared => {
                                let username = &users[selected_user];
                                let session_name = &sessions[selected_session].name;
                                if let Err(err) = redraw_configured_surfaces(
                                    &mut client,
                                    gpu.as_mut(),
                                    &mut surfaces,
                                    &config,
                                    username,
                                    session_name,
                                    &password,
                                    prompt_placeholder.as_deref(),
                                ) {
                                    break 'main_loop Err(err);
                                }
                            }
                            PasswordEvent::Submit => {
                                if let Some(session) =
                                    auth_session.as_ref().filter(|_| awaiting_prompt)
                                {
                                    let pw = password.take_password();
                                    let _ = session.respond(Some(pw));
                                    awaiting_prompt = false;
                                    prompt_placeholder = None;
                                } else if let Some(sock) = greetd::socket_path_from_env() {
                                    let pw = password.take_password();
                                    let username = users[selected_user].clone();
                                    let cmd = sessions[selected_session].cmd.clone();
                                    let wakeup = wakeup_write.try_clone().ok();
                                    awaiting_prompt = false;
                                    prompt_placeholder = None;
                                    auth_session = Some(GreetdSession::start(
                                        sock,
                                        username,
                                        Some(pw),
                                        cmd,
                                        Vec::new(),
                                        wakeup,
                                    ));
                                } else {
                                    password.trigger_error("GREETD_SOCK is not set");
                                    last_anim_tick = Instant::now();
                                }
                                let username = &users[selected_user];
                                let session_name = &sessions[selected_session].name;
                                if let Err(err) = redraw_configured_surfaces(
                                    &mut client,
                                    gpu.as_mut(),
                                    &mut surfaces,
                                    &config,
                                    username,
                                    session_name,
                                    &password,
                                    prompt_placeholder.as_deref(),
                                ) {
                                    break 'main_loop Err(err);
                                }
                            }
                            PasswordEvent::None => {}
                        }
                    }
                }
                ShellEvent::FrameDone { surface_id } => {
                    if let Some(surface) =
                        surfaces.iter_mut().find(|s| s.ids.surface_id == surface_id)
                    {
                        surface.frame_pending = false;
                        frame_done_received = true;
                    }
                }
                ShellEvent::PointerAxis { .. }
                | ShellEvent::LockSurfaceConfigured { .. }
                | ShellEvent::SessionLocked
                | ShellEvent::SessionFinished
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

        let mut auth_redraw = false;
        let mut auth_failure: Option<String> = None;
        while let Some(session) = auth_session.as_ref() {
            match session.try_recv() {
                Ok(GreetdEvent::Info(msg)) => {
                    password.set_error_message(None);
                    password.set_info_message(Some(msg));
                    auth_redraw = true;
                }
                Ok(GreetdEvent::Error(msg)) => {
                    password.set_error_message(Some(msg));
                    auth_redraw = true;
                }
                Ok(GreetdEvent::Prompt { secret, message }) => {
                    awaiting_prompt = true;
                    prompt_placeholder = (!message.trim().is_empty()).then_some(message);
                    password.set_submitting(false);
                    password.set_echo_visible(!secret);
                    password.set_allow_empty_submit(true);
                    auth_redraw = true;
                }
                Ok(GreetdEvent::Started) => {
                    log::info!("greetd session started cleanly; exiting greeter");
                    break 'main_loop Ok(());
                }
                Ok(GreetdEvent::Failed(msg)) => {
                    let normalized = if msg.trim().is_empty() {
                        "Authentication failed".to_string()
                    } else {
                        msg
                    };
                    auth_failure = Some(normalized);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    auth_failure = Some("Authentication failed".to_string());
                    break;
                }
            }
        }
        if let Some(msg) = auth_failure {
            auth_session = None;
            awaiting_prompt = false;
            prompt_placeholder = None;
            password.set_info_message(None);
            password.set_echo_visible(false);
            password.set_allow_empty_submit(false);
            password.trigger_error(msg);
            last_anim_tick = Instant::now();
            auth_redraw = true;
        }
        if auth_redraw {
            let username = &users[selected_user];
            let session_name = &sessions[selected_session].name;
            if let Err(err) = redraw_configured_surfaces(
                &mut client,
                gpu.as_mut(),
                &mut surfaces,
                &config,
                username,
                session_name,
                &password,
                prompt_placeholder.as_deref(),
            ) {
                break 'main_loop Err(err);
            }
        }

        let any_frame_pending = surfaces
            .iter()
            .any(|s| s.configured.is_some() && s.frame_pending);
        let mut anim_redraw = false;
        if password.is_animating() {
            if frame_done_received || !any_frame_pending {
                let now = Instant::now();
                let dt = now
                    .saturating_duration_since(last_anim_tick)
                    .as_secs_f32()
                    .min(MAX_ANIM_DT_SECS);
                last_anim_tick = now;
                if dt > 0.0 && password.step_animation(dt) {
                    anim_redraw = true;
                }
            }
        } else {
            last_anim_tick = Instant::now();
        }

        let mut clock_redraw = false;
        let current_clock_minute = format_local_time(b"%H:%M\0");
        if current_clock_minute != last_clock_minute {
            last_clock_minute = current_clock_minute;
            clock_redraw = true;
        }

        if clock_redraw {
            let username = &users[selected_user];
            let session_name = &sessions[selected_session].name;
            if let Err(err) = redraw_configured_surfaces(
                &mut client,
                gpu.as_mut(),
                &mut surfaces,
                &config,
                username,
                session_name,
                &password,
                prompt_placeholder.as_deref(),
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
            let username = &users[selected_user];
            let session_name = &sessions[selected_session].name;
            for surface in surfaces.iter_mut() {
                if surface.configured.is_some()
                    && !surface.frame_pending
                    && (anim_redraw || surface.needs_redraw)
                {
                    if let Err(err) = present_greeter_surface(
                        &mut client,
                        gpu.as_mut(),
                        surface,
                        &config,
                        username,
                        session_name,
                        &password,
                        prompt_placeholder.as_deref(),
                    ) {
                        break 'main_loop Err(err);
                    }
                }
            }
        }
    };

    for mut surface in surfaces.drain(..) {
        cleanup_greeter_surface(&mut surface, &mut client);
    }
    let _ = client.flush();
    drop(surfaces);
    drop(gpu);
    drop(wakeup_write);
    drop(wakeup_read);
    loop_result
}

fn main() -> ExitCode {
    tema_shell::mem_hygiene::init_gui_process();
    init_logger();
    let opts = match parse_cli_args_from(env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("tema-greeter: {err}");
            return ExitCode::FAILURE;
        }
    };
    if opts.show_help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    match run_greeter(opts) {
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
    fn greeter_cli_parses_default_and_custom_config() {
        let defaults = parse_cli_args_from(std::iter::empty()).unwrap();
        assert_eq!(defaults.config_path, config::default_config_path());
        assert!(!defaults.show_help);

        let custom = parse_cli_args_from([
            OsString::from("--config"),
            OsString::from("/etc/tema/shell.kdl"),
        ])
        .unwrap();
        assert_eq!(custom.config_path, PathBuf::from("/etc/tema/shell.kdl"));
        assert!(!custom.show_help);

        let help_short = parse_cli_args_from([OsString::from("-h")]).unwrap();
        assert!(help_short.show_help);

        let help_long = parse_cli_args_from([OsString::from("--help")]).unwrap();
        assert!(help_long.show_help);

        assert!(parse_cli_args_from([OsString::from("--config")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--unknown")]).is_err());
    }

    #[test]
    fn greeter_card_layout_emits_interactive_user_session_and_power_hit_rects() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut pw = PasswordInput::new();

        let tree = build_greeter_card_tree(
            &config,
            "alice",
            "Tema Wayland",
            &pw,
            None,
            "09:42",
            "Monday, May 04",
            1920.0,
            1080.0,
            1.0,
        );
        let out = compute_layout(&tree, 1920.0, 1080.0, &mut text);

        for expected_id in [HIT_USER, HIT_SESSION, HIT_REBOOT, HIT_POWEROFF] {
            let hr = out
                .hit_rects
                .iter()
                .find(|hr| hr.id == expected_id)
                .unwrap_or_else(|| panic!("missing hit rect for {expected_id:?}"));
            assert!(hr.rect.width > 20.0);
            assert!(hr.rect.height > 16.0);
            let cx = hr.rect.x + hr.rect.width * 0.5;
            let cy = hr.rect.y + hr.rect.height * 0.5;
            assert_eq!(out.hit_test(cx, cy), Some(expected_id));
        }

        // Error state shifts card horizontally with shake offset and still keeps hit rects valid.
        pw.trigger_error("GREETD_SOCK is not set");
        let shake_px = pw.shake_offset_px(1.0);
        assert_eq!(shake_px, 14.0);
        let err_tree = build_greeter_card_tree(
            &config,
            "alice",
            "Tema Wayland",
            &pw,
            None,
            "09:42",
            "Monday, May 04",
            1920.0,
            1080.0,
            1.0,
        );
        let err_out = compute_layout(&err_tree, 1920.0, 1080.0, &mut text);
        let idle_user = out.hit_rects.iter().find(|hr| hr.id == HIT_USER).unwrap();
        let err_user = err_out
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_USER)
            .unwrap();
        assert!(((err_user.rect.x - idle_user.rect.x) - shake_px).abs() <= 0.5);
    }
}
