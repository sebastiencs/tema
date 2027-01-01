use std::{
    env,
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{Cursor, ErrorKind, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use {
    image::{ImageReader, RgbaImage},
    nix::{
        errno::Errno,
        poll::{poll, PollFd, PollFlags, PollTimeout},
        sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
    },
    xkbcommon::xkb::keysyms,
};

use tema_dbus::{
    blocking::BlockingClient,
    wire::{Message, Value},
};

use tema_shell::{
    annotate::{
        render_annotations_to_renderer, AnnotateDocument, AnnotateTool, ANNOTATE_PALETTE,
        ANNOTATE_STROKE_WIDTHS,
    },
    config::{self, ConfigWatcher, Rgba, ShellConfig, ThemeConfig},
    render::{
        DmabufSwapchain, EglContext, EglRenderTarget, GbmAllocator, GlesRenderer, GlesTexture,
        RectF, RoundedRectStyle, SwapchainError, TextEngine, INITIAL_ATLAS_SIZE,
    },
    screenshot::{self, CropRect},
    ui::layout::fade_rgba,
    wayland::{
        client::{ShellEvent, WaylandClient, XdgToplevelIds},
        proto::{wl_pointer, wp_cursor_shape_device_v1, DRM_FORMAT_ARGB8888},
        xkb::KeyModifiers,
    },
};

const DEFAULT_WINDOW_WIDTH: u32 = 1080;
const DEFAULT_WINDOW_HEIGHT: u32 = 740;
const MIN_WINDOW_WIDTH: u32 = 640;
const MIN_WINDOW_HEIGHT: u32 = 440;
const TOOLBAR_LOGICAL_H: f32 = 52.0;
const STATUS_BANNER_DURATION: Duration = Duration::from_millis(2600);
const MAX_MEMFD_IMAGE_BYTES: usize = 256 * 1024 * 1024;
const WINDOW_TITLE: &str = "Tema Annotate";
const WINDOW_APP_ID: &str = "tema-annotate";

static RUNNING: AtomicBool = AtomicBool::new(true);
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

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
enum ImageSource {
    Path(PathBuf),
    Memfd(RawFd),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliOptions {
    config_path: PathBuf,
    source: Option<ImageSource>,
    show_help: bool,
}

fn parse_cli_args_from<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut config_path = None;
    let mut source: Option<ImageSource> = None;
    let mut show_help = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else if arg == "--memfd" {
            if source.is_some() {
                return Err("duplicate or conflicting image input (--memfd)".to_string());
            }
            let raw = iter
                .next()
                .ok_or_else(|| "missing fd after --memfd".to_string())?;
            let raw_str = raw.to_string_lossy();
            let fd: RawFd = raw_str
                .parse::<RawFd>()
                .ok()
                .filter(|&v| v >= 0)
                .ok_or_else(|| format!("invalid --memfd descriptor: {raw_str}"))?;
            source = Some(ImageSource::Memfd(fd));
        } else if arg == "--help" || arg == "-h" {
            show_help = true;
        } else if arg.to_string_lossy().starts_with('-') {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        } else {
            if source.is_some() {
                return Err(format!("unexpected extra argument: {}", arg.to_string_lossy()));
            }
            source = Some(ImageSource::Path(PathBuf::from(arg)));
        }
    }

    if !show_help && source.is_none() {
        return Err("missing <image-path> or --memfd <fd>".to_string());
    }

    Ok(CliOptions {
        config_path: config_path.unwrap_or_else(config::default_config_path),
        source,
        show_help,
    })
}

fn print_usage() {
    println!(
        "Usage: tema-annotate (<image-path> | --memfd <fd>) [--config <path>] [-h|--help]\n\
         \n\
         Options:\n\
               --memfd <fd>     Read screenshot image bytes from an inherited memfd\n\
               --config <path>  Path to tema-shell KDL config file\n\
           -h, --help           Show this help message"
    );
}

fn load_image(source: &ImageSource) -> Result<RgbaImage, String> {
    let img = match source {
        ImageSource::Path(path) => ImageReader::open(path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?
            .with_guessed_format()
            .map_err(|e| format!("failed to detect image format for {}: {e}", path.display()))?
            .decode()
            .map_err(|e| format!("failed to decode {}: {e}", path.display()))?
            .to_rgba8(),
        ImageSource::Memfd(fd) => {
            // SAFETY: `--memfd` transfers ownership of the inherited descriptor to this process.
            let mut file = unsafe { File::from_raw_fd(*fd) };
            file.seek(SeekFrom::Start(0))
                .map_err(|e| format!("failed to seek memfd {fd}: {e}"))?;
            let mut bytes = Vec::new();
            file.take((MAX_MEMFD_IMAGE_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("failed to read memfd {fd}: {e}"))?;
            if bytes.len() > MAX_MEMFD_IMAGE_BYTES {
                return Err(format!("memfd image exceeds {MAX_MEMFD_IMAGE_BYTES} byte limit"));
            }
            if bytes.is_empty() {
                return Err("memfd contains no image bytes".to_string());
            }
            ImageReader::new(Cursor::new(bytes))
                .with_guessed_format()
                .map_err(|e| format!("failed to detect memfd image format: {e}"))?
                .decode()
                .map_err(|e| format!("failed to decode memfd image: {e}"))?
                .to_rgba8()
        }
    };

    if img.width() == 0 || img.height() == 0 {
        return Err("image dimensions must be non-zero".to_string());
    }
    Ok(img)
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

fn init_gpu(client: &WaylandClient, primary_font: &str) -> Result<GpuState, String> {
    let feedback = client
        .dmabuf_feedback()
        .ok_or_else(|| "compositor did not advertise zwp_linux_dmabuf_v1 feedback".to_string())?;
    let dev = feedback
        .render_device()
        .ok_or_else(|| "DMA-BUF feedback did not include a render device".to_string())?;
    let gbm = Rc::new(
        GbmAllocator::open_device(dev)
            .map_err(|e| format!("GPU init failed (GBM open_device): {e}"))?,
    );
    let egl =
        EglContext::new(Rc::clone(&gbm)).map_err(|e| format!("GPU init failed (EGL): {e}"))?;
    let renderer =
        GlesRenderer::new(egl).map_err(|e| format!("GPU init failed (GLES3 renderer): {e}"))?;
    log::info!("initialized GLES3 GPU renderer via GBM + zwp_linux_dmabuf_v1");
    Ok(GpuState {
        _gbm: gbm,
        renderer,
        text: TextEngine::with_config(primary_font, INITIAL_ATLAS_SIZE),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolbarAction {
    Tool(AnnotateTool),
    Color(usize),
    Stroke(usize),
    Undo,
    Redo,
    Copy,
    Save,
    SaveAs,
}

#[derive(Clone, Debug)]
struct ToolbarButton {
    action: ToolbarAction,
    rect: RectF,
    label: Option<&'static str>,
}

#[derive(Clone, Debug)]
struct StatusBanner {
    message: String,
    is_error: bool,
    expires_at: Instant,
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
    pointer_pos: Option<(f64, f64)>,
    hovered_action: Option<ToolbarAction>,
    drawing_active: bool,
    last_img_pos: Option<(f32, f32)>,
    toolbar_buttons: Vec<ToolbarButton>,
    status_banner: Option<StatusBanner>,
    scratch_verts: Vec<[f32; 6]>,
    // `targets` must be declared before `swapchain` so EGLImage targets drop before GBM BOs.
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
}

impl WindowState {
    fn new(img_w: u32, img_h: u32) -> Self {
        let swapchain = DmabufSwapchain::new();
        let swapchain_generation = swapchain.generation();
        let init_w = img_w
            .max(820)
            .clamp(MIN_WINDOW_WIDTH, DEFAULT_WINDOW_WIDTH.max(1280));
        let init_h = (img_h + TOOLBAR_LOGICAL_H as u32 + 32)
            .max(520)
            .clamp(MIN_WINDOW_HEIGHT, DEFAULT_WINDOW_HEIGHT.max(860));
        Self {
            configured: false,
            pending_serial: None,
            logical_w: init_w,
            logical_h: init_h,
            scale_120: 120,
            dirty: false,
            layout_dirty: true,
            frame_pending: false,
            pointer_pos: None,
            hovered_action: None,
            drawing_active: false,
            last_img_pos: None,
            toolbar_buttons: Vec::new(),
            status_banner: None,
            scratch_verts: Vec::with_capacity(1024),
            targets: Vec::new(),
            swapchain,
            swapchain_generation,
        }
    }

    fn set_banner(&mut self, message: impl Into<String>, is_error: bool, now: Instant) {
        self.status_banner = Some(StatusBanner {
            message: message.into(),
            is_error,
            expires_at: now + STATUS_BANNER_DURATION,
        });
        self.dirty = true;
    }

    fn hit_test_toolbar(&self, phys_x: f32, phys_y: f32) -> Option<ToolbarAction> {
        self.toolbar_buttons.iter().find_map(|btn| {
            let inside = phys_x >= btn.rect.x
                && phys_x < btn.rect.x + btn.rect.width
                && phys_y >= btn.rect.y
                && phys_y < btn.rect.y + btn.rect.height;
            inside.then_some(btn.action)
        })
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

#[derive(Clone, Copy, Debug)]
struct CanvasTransform {
    origin: (f32, f32),
    zoom: f32,
    image_rect: RectF,
    canvas_clip: RectF,
    toolbar_h: f32,
}

impl CanvasTransform {
    fn compute(phys_w: f32, phys_h: f32, scale: f32, img_w: u32, img_h: u32) -> Self {
        let toolbar_h = TOOLBAR_LOGICAL_H * scale;
        let canvas_h = (phys_h - toolbar_h).max(1.0);
        let canvas_clip = RectF {
            x: 0.0,
            y: toolbar_h,
            width: phys_w.max(1.0),
            height: canvas_h,
        };
        let pad = (16.0 * scale).min((phys_w * 0.06).max(4.0));
        let avail_w = (phys_w - pad * 2.0).max(1.0);
        let avail_h = (canvas_h - pad * 2.0).max(1.0);
        let iw = img_w.max(1) as f32;
        let ih = img_h.max(1) as f32;
        let zoom = (avail_w / iw).min(avail_h / ih).max(1e-4);
        let draw_w = iw * zoom;
        let draw_h = ih * zoom;
        let ox = (phys_w - draw_w) * 0.5;
        let oy = toolbar_h + (canvas_h - draw_h) * 0.5;
        Self {
            origin: (ox, oy),
            zoom,
            image_rect: RectF { x: ox, y: oy, width: draw_w, height: draw_h },
            canvas_clip,
            toolbar_h,
        }
    }

    fn phys_to_image(&self, phys_x: f32, phys_y: f32) -> (f32, f32) {
        ((phys_x - self.origin.0) / self.zoom, (phys_y - self.origin.1) / self.zoom)
    }

    fn image_contains_phys(&self, phys_x: f32, phys_y: f32) -> bool {
        phys_x >= self.image_rect.x
            && phys_x <= self.image_rect.x + self.image_rect.width
            && phys_y >= self.image_rect.y
            && phys_y <= self.image_rect.y + self.image_rect.height
    }
}

const TOOL_SPECS: [(AnnotateTool, &str); 8] = [
    (AnnotateTool::Arrow, "Arrow"),
    (AnnotateTool::Rect, "Rect"),
    (AnnotateTool::Pen, "Pen"),
    (AnnotateTool::Highlighter, "Highlight"),
    (AnnotateTool::Text, "Text"),
    (AnnotateTool::Blur, "Blur"),
    (AnnotateTool::Pixelate, "Pixelate"),
    (AnnotateTool::Crop, "Crop"),
];

const ACTION_SPECS: [(ToolbarAction, &str); 5] = [
    (ToolbarAction::Undo, "Undo"),
    (ToolbarAction::Redo, "Redo"),
    (ToolbarAction::Copy, "Copy"),
    (ToolbarAction::Save, "Save"),
    (ToolbarAction::SaveAs, "Save As"),
];

struct ToolbarMetrics {
    font_px: f32,
    pad_x: f32,
    gap: f32,
    group_gap: f32,
    swatch_size: f32,
    stroke_btn_w: f32,
    pill_h: f32,
    margin_x: f32,
}

fn layout_toolbar_with_metrics(
    phys_w: f32,
    toolbar_h: f32,
    m: &ToolbarMetrics,
    text: &mut TextEngine,
    theme: &ThemeConfig,
) -> (Vec<ToolbarButton>, f32, f32) {
    let mut buttons = Vec::with_capacity(
        TOOL_SPECS.len()
            + ANNOTATE_PALETTE.len()
            + ANNOTATE_STROKE_WIDTHS.len()
            + ACTION_SPECS.len(),
    );
    let mut x = m.margin_x;
    let y = (toolbar_h - m.pill_h) * 0.5;

    for (tool, label) in TOOL_SPECS {
        let shaped = text.shape_line(label, &theme.font, m.font_px, false, None);
        let w = (shaped.width + m.pad_x * 2.0).max(20.0);
        buttons.push(ToolbarButton {
            action: ToolbarAction::Tool(tool),
            rect: RectF { x, y, width: w, height: m.pill_h },
            label: Some(label),
        });
        x += w + m.gap;
    }

    x += m.group_gap;
    let sep1_x = x - m.group_gap * 0.5;
    let swatch_y = (toolbar_h - m.swatch_size) * 0.5;
    for i in 0..ANNOTATE_PALETTE.len() {
        buttons.push(ToolbarButton {
            action: ToolbarAction::Color(i),
            rect: RectF { x, y: swatch_y, width: m.swatch_size, height: m.swatch_size },
            label: None,
        });
        x += m.swatch_size + m.gap;
    }

    x += m.group_gap;
    let sep2_x = x - m.group_gap * 0.5;
    for i in 0..ANNOTATE_STROKE_WIDTHS.len() {
        buttons.push(ToolbarButton {
            action: ToolbarAction::Stroke(i),
            rect: RectF { x, y, width: m.stroke_btn_w, height: m.pill_h },
            label: None,
        });
        x += m.stroke_btn_w + m.gap;
    }

    let mut action_widths = [0.0_f32; ACTION_SPECS.len()];
    let mut actions_total = 0.0_f32;
    for (idx, (_, label)) in ACTION_SPECS.iter().enumerate() {
        let shaped = text.shape_line(label, &theme.font, m.font_px, false, None);
        let w = (shaped.width + m.pad_x * 2.0).max(24.0);
        action_widths[idx] = w;
        actions_total += w;
        if idx + 1 < ACTION_SPECS.len() {
            actions_total += m.gap;
        }
    }

    let left_end = x + m.group_gap;
    let right_start = (phys_w - m.margin_x - actions_total).max(left_end);
    let total_needed = right_start + actions_total + m.margin_x;

    let mut ax = right_start;
    for ((action, label), w) in ACTION_SPECS.iter().zip(action_widths) {
        buttons.push(ToolbarButton {
            action: *action,
            rect: RectF { x: ax, y, width: w, height: m.pill_h },
            label: Some(label),
        });
        ax += w + m.gap;
    }

    let _ = total_needed;
    (buttons, sep1_x, sep2_x)
}

fn build_toolbar_layout(
    phys_w: f32,
    toolbar_h: f32,
    scale: f32,
    text: &mut TextEngine,
    theme: &ThemeConfig,
) -> (Vec<ToolbarButton>, f32, f32, f32) {
    let normal = ToolbarMetrics {
        font_px: 12.0 * scale,
        pad_x: 8.0 * scale,
        gap: 4.0 * scale,
        group_gap: 10.0 * scale,
        swatch_size: 18.0 * scale,
        stroke_btn_w: 22.0 * scale,
        pill_h: 30.0 * scale,
        margin_x: 10.0 * scale,
    };
    let (btns, s1, s2) = layout_toolbar_with_metrics(phys_w, toolbar_h, &normal, text, theme);
    let max_x = btns
        .iter()
        .map(|b| b.rect.x + b.rect.width)
        .fold(0.0_f32, f32::max);
    if max_x <= phys_w - normal.margin_x + 0.5 {
        return (btns, s1, s2, normal.font_px);
    }

    let compact = ToolbarMetrics {
        font_px: 10.0 * scale,
        pad_x: 3.5 * scale,
        gap: 2.0 * scale,
        group_gap: 5.0 * scale,
        swatch_size: 12.0 * scale,
        stroke_btn_w: 14.0 * scale,
        pill_h: 26.0 * scale,
        margin_x: 6.0 * scale,
    };
    let (mut c_btns, mut cs1, mut cs2) =
        layout_toolbar_with_metrics(phys_w, toolbar_h, &compact, text, theme);
    let c_max_x = c_btns
        .iter()
        .map(|b| b.rect.x + b.rect.width)
        .fold(0.0_f32, f32::max);
    let avail = (phys_w - compact.margin_x * 2.0).max(1.0);
    let used = (c_max_x - compact.margin_x).max(1.0);
    if c_max_x > phys_w - compact.margin_x {
        let sx = avail / used;
        for b in &mut c_btns {
            b.rect.x = compact.margin_x + (b.rect.x - compact.margin_x) * sx;
            b.rect.width *= sx;
        }
        cs1 = compact.margin_x + (cs1 - compact.margin_x) * sx;
        cs2 = compact.margin_x + (cs2 - compact.margin_x) * sx;
    }
    (c_btns, cs1, cs2, compact.font_px)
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

fn draw_crop_overlay(
    renderer: &mut GlesRenderer,
    doc: &AnnotateDocument,
    xform: &CanvasTransform,
    theme: &ThemeConfig,
    scale: f32,
) {
    let crop_img = if let Some((a, b)) = doc.active_crop_drag {
        let x0 = a.0.min(b.0).clamp(0.0, doc.image_w as f32);
        let y0 = a.1.min(b.1).clamp(0.0, doc.image_h as f32);
        let x1 = a.0.max(b.0).clamp(0.0, doc.image_w as f32);
        let y1 = a.1.max(b.1).clamp(0.0, doc.image_h as f32);
        Some((x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)))
    } else {
        doc.crop
            .map(|c| (c.x as f32, c.y as f32, c.width as f32, c.height as f32))
    };

    let Some((cx, cy, cw, ch)) = crop_img else {
        return;
    };
    if cw <= 0.0 || ch <= 0.0 {
        return;
    }

    let ir = xform.image_rect;
    let sx = xform.origin.0 + cx * xform.zoom;
    let sy = xform.origin.1 + cy * xform.zoom;
    let sw = cw * xform.zoom;
    let sh = ch * xform.zoom;
    let scrim = Rgba::new(0, 0, 0, 136);
    let empty_style = |fill| RoundedRectStyle {
        fill,
        radius: 0.0,
        border_width: 0.0,
        border_color: Rgba::new(0, 0, 0, 0),
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: Rgba::new(0, 0, 0, 0),
    };

    // Top scrim
    if sy > ir.y {
        renderer.draw_rounded_rect(
            RectF { x: ir.x, y: ir.y, width: ir.width, height: sy - ir.y },
            empty_style(scrim),
        );
    }
    // Bottom scrim
    let crop_bottom = sy + sh;
    let ir_bottom = ir.y + ir.height;
    if ir_bottom > crop_bottom {
        renderer.draw_rounded_rect(
            RectF {
                x: ir.x,
                y: crop_bottom,
                width: ir.width,
                height: ir_bottom - crop_bottom,
            },
            empty_style(scrim),
        );
    }
    // Left scrim
    if sx > ir.x {
        renderer.draw_rounded_rect(
            RectF { x: ir.x, y: sy, width: sx - ir.x, height: sh },
            empty_style(scrim),
        );
    }
    // Right scrim
    let crop_right = sx + sw;
    let ir_right = ir.x + ir.width;
    if ir_right > crop_right {
        renderer.draw_rounded_rect(
            RectF {
                x: crop_right,
                y: sy,
                width: ir_right - crop_right,
                height: sh,
            },
            empty_style(scrim),
        );
    }

    renderer.draw_rounded_rect(
        RectF { x: sx, y: sy, width: sw, height: sh },
        RoundedRectStyle {
            fill: Rgba::new(0, 0, 0, 0),
            radius: 0.0,
            border_width: (1.5 * scale).max(1.0),
            border_color: theme.highlight,
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_toolbar(
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
    theme: &ThemeConfig,
    doc: &AnnotateDocument,
    hovered: Option<ToolbarAction>,
    buttons: &[ToolbarButton],
    sep1_x: f32,
    sep2_x: f32,
    font_px: f32,
    phys_w: f32,
    toolbar_h: f32,
    scale: f32,
) {
    renderer.draw_rounded_rect(
        RectF { x: 0.0, y: 0.0, width: phys_w, height: toolbar_h },
        RoundedRectStyle {
            fill: theme.surface,
            radius: 0.0,
            border_width: 0.0,
            border_color: Rgba::new(0, 0, 0, 0),
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        },
    );
    renderer.draw_rounded_rect(
        RectF {
            x: 0.0,
            y: toolbar_h - (1.0 * scale).max(1.0),
            width: phys_w,
            height: (1.0 * scale).max(1.0),
        },
        RoundedRectStyle {
            fill: theme.accent,
            radius: 0.0,
            border_width: 0.0,
            border_color: Rgba::new(0, 0, 0, 0),
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        },
    );

    let sep_h = 20.0 * scale;
    let sep_y = (toolbar_h - sep_h) * 0.5;
    for sx in [sep1_x, sep2_x] {
        renderer.draw_rounded_rect(
            RectF {
                x: sx,
                y: sep_y,
                width: (1.0 * scale).max(1.0),
                height: sep_h,
            },
            RoundedRectStyle {
                fill: fade_rgba(theme.accent, 0.7),
                radius: 0.0,
                border_width: 0.0,
                border_color: Rgba::new(0, 0, 0, 0),
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
    }

    for btn in buttons {
        let is_hovered = hovered == Some(btn.action);
        match btn.action {
            ToolbarAction::Tool(tool) => {
                let active = doc.tool == tool;
                let fill = if active {
                    theme.highlight
                } else if is_hovered {
                    theme.accent
                } else {
                    fade_rgba(theme.background, 0.45)
                };
                let text_col = if active { theme.background } else { theme.text };
                renderer.draw_rounded_rect(
                    btn.rect,
                    RoundedRectStyle {
                        fill,
                        radius: 6.0 * scale,
                        border_width: if active { 0.0 } else { (1.0 * scale).max(1.0) },
                        border_color: if active {
                            Rgba::new(0, 0, 0, 0)
                        } else {
                            fade_rgba(theme.accent, 0.55)
                        },
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );
                if let Some(label) = btn.label {
                    let shaped = text.shape_line(label, &theme.font, font_px, active, None);
                    renderer.sync_text_atlas(text);
                    let tx = btn.rect.x + (btn.rect.width - shaped.width) * 0.5;
                    let ty = btn.rect.y + (btn.rect.height - shaped.height) * 0.5;
                    renderer.draw_text(tx, ty, &shaped, text_col);
                }
            }
            ToolbarAction::Color(idx) => {
                let col = ANNOTATE_PALETTE[idx];
                let active = doc.color_idx == idx;
                let r = btn.rect.width * 0.5;
                renderer.draw_rounded_rect(
                    btn.rect,
                    RoundedRectStyle {
                        fill: col,
                        radius: r,
                        border_width: if active {
                            (2.0 * scale).max(1.5)
                        } else if is_hovered {
                            (1.5 * scale).max(1.0)
                        } else {
                            (1.0 * scale).max(1.0)
                        },
                        border_color: if active {
                            theme.highlight
                        } else if is_hovered {
                            theme.text
                        } else {
                            fade_rgba(theme.accent, 0.8)
                        },
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );
            }
            ToolbarAction::Stroke(idx) => {
                let active = doc.stroke_idx == idx;
                let fill = if active {
                    fade_rgba(theme.highlight, 0.28)
                } else if is_hovered {
                    theme.accent
                } else {
                    fade_rgba(theme.background, 0.45)
                };
                renderer.draw_rounded_rect(
                    btn.rect,
                    RoundedRectStyle {
                        fill,
                        radius: 6.0 * scale,
                        border_width: (1.0 * scale).max(1.0),
                        border_color: if active {
                            theme.highlight
                        } else {
                            fade_rgba(theme.accent, 0.55)
                        },
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );
                let dot_diam = ((ANNOTATE_STROKE_WIDTHS[idx] + 2.0) * scale)
                    .clamp(3.5 * scale, btn.rect.width * 0.65);
                let dot_rect = RectF {
                    x: btn.rect.x + (btn.rect.width - dot_diam) * 0.5,
                    y: btn.rect.y + (btn.rect.height - dot_diam) * 0.5,
                    width: dot_diam,
                    height: dot_diam,
                };
                renderer.draw_rounded_rect(
                    dot_rect,
                    RoundedRectStyle {
                        fill: if active { theme.highlight } else { theme.text },
                        radius: dot_diam * 0.5,
                        border_width: 0.0,
                        border_color: Rgba::new(0, 0, 0, 0),
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );
            }
            ToolbarAction::Undo
            | ToolbarAction::Redo
            | ToolbarAction::Copy
            | ToolbarAction::Save
            | ToolbarAction::SaveAs => {
                let enabled = match btn.action {
                    ToolbarAction::Undo => !doc.annotations.is_empty(),
                    ToolbarAction::Redo => !doc.redo_stack.is_empty(),
                    _ => true,
                };
                let is_primary = matches!(btn.action, ToolbarAction::Save);
                let fill = if !enabled {
                    fade_rgba(theme.background, 0.25)
                } else if is_primary {
                    if is_hovered {
                        theme.highlight
                    } else {
                        fade_rgba(theme.highlight, 0.85)
                    }
                } else if is_hovered {
                    theme.accent
                } else {
                    fade_rgba(theme.background, 0.55)
                };
                let text_col = if !enabled {
                    theme.muted
                } else if is_primary {
                    theme.background
                } else {
                    theme.text
                };
                renderer.draw_rounded_rect(
                    btn.rect,
                    RoundedRectStyle {
                        fill,
                        radius: 6.0 * scale,
                        border_width: if is_primary { 0.0 } else { (1.0 * scale).max(1.0) },
                        border_color: if is_primary {
                            Rgba::new(0, 0, 0, 0)
                        } else {
                            fade_rgba(theme.accent, 0.55)
                        },
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );
                if let Some(label) = btn.label {
                    let shaped = text.shape_line(label, &theme.font, font_px, is_primary, None);
                    renderer.sync_text_atlas(text);
                    let tx = btn.rect.x + (btn.rect.width - shaped.width) * 0.5;
                    let ty = btn.rect.y + (btn.rect.height - shaped.height) * 0.5;
                    renderer.draw_text(tx, ty, &shaped, text_col);
                }
            }
        }
    }
}

fn paint_status_banner(
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
    theme: &ThemeConfig,
    banner: &StatusBanner,
    phys_w: f32,
    phys_h: f32,
    scale: f32,
) {
    let font_px = 12.5 * scale;
    let shaped = text.shape_line(&banner.message, &theme.font, font_px, false, None);
    let pad_x = 14.0 * scale;
    let pad_y = 8.0 * scale;
    let pill_w = shaped.width + pad_x * 2.0;
    let pill_h = shaped.height + pad_y * 2.0;
    let pill_x = (phys_w - pill_w) * 0.5;
    let pill_y = phys_h - pill_h - 18.0 * scale;

    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        RoundedRectStyle {
            fill: fade_rgba(theme.surface, 0.96),
            radius: pill_h * 0.5,
            border_width: (1.0 * scale).max(1.0),
            border_color: if banner.is_error { theme.danger } else { theme.success },
            shadow_radius: 10.0 * scale,
            shadow_offset_y: 2.0 * scale,
            shadow_color: Rgba::new(0, 0, 0, 120),
        },
    );
    renderer.sync_text_atlas(text);
    renderer.draw_text(
        pill_x + pad_x,
        pill_y + pad_y,
        &shaped,
        if banner.is_error { theme.danger } else { theme.text },
    );
}

fn present_window(
    client: &mut WaylandClient,
    gpu: &mut GpuState,
    ids: &XdgToplevelIds,
    window: &mut WindowState,
    base_tex: &GlesTexture,
    doc: &AnnotateDocument,
    config: &ShellConfig,
) -> Result<(), String> {
    let logical_w = window.logical_w.max(1);
    let logical_h = window.logical_h.max(1);
    let (phys_w, phys_h) =
        physical_size(ids.viewport_id.is_some(), logical_w, logical_h, window.scale_120);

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
        return Ok(());
    };

    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
    let xform =
        CanvasTransform::compute(phys_w as f32, phys_h as f32, scale, doc.image_w, doc.image_h);
    let (buttons, sep1_x, sep2_x, font_px) =
        build_toolbar_layout(phys_w as f32, xform.toolbar_h, scale, &mut gpu.text, &config.theme);
    window.toolbar_buttons = buttons;

    let target = window.targets[slot_idx]
        .as_ref()
        .expect("render target initialized");
    gpu.renderer.begin_frame(target, config.theme.background);

    gpu.renderer.set_clip(Some(xform.canvas_clip));
    gpu.renderer.draw_rounded_rect(
        xform.image_rect,
        RoundedRectStyle {
            fill: Rgba::new(0, 0, 0, 0),
            radius: 0.0,
            border_width: (1.0 * scale).max(1.0),
            border_color: fade_rgba(config.theme.accent, 0.6),
            shadow_radius: 16.0 * scale,
            shadow_offset_y: 4.0 * scale,
            shadow_color: Rgba::new(0, 0, 0, 120),
        },
    );
    gpu.renderer
        .draw_texture(xform.image_rect, 0.0, base_tex, Rgba::rgb(255, 255, 255));
    render_annotations_to_renderer(
        &mut gpu.renderer,
        &mut gpu.text,
        &config.theme,
        base_tex,
        doc,
        xform.origin,
        xform.zoom,
        true,
        &mut window.scratch_verts,
    );
    draw_crop_overlay(&mut gpu.renderer, doc, &xform, &config.theme, scale);
    gpu.renderer.set_clip(None);

    paint_toolbar(
        &mut gpu.renderer,
        &mut gpu.text,
        &config.theme,
        doc,
        window.hovered_action,
        &window.toolbar_buttons,
        sep1_x,
        sep2_x,
        font_px,
        phys_w as f32,
        xform.toolbar_h,
        scale,
    );

    if let Some(ref banner) = window.status_banner {
        paint_status_banner(
            &mut gpu.renderer,
            &mut gpu.text,
            &config.theme,
            banner,
            phys_w as f32,
            phys_h as f32,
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

    window.dirty = false;
    window.layout_dirty = false;
    Ok(())
}

/// Render the cropped image + committed annotations into a single offscreen FBO and encode as PNG.
fn export_annotated_png(
    gpu: &mut GpuState,
    base_tex: &GlesTexture,
    theme: &ThemeConfig,
    doc: &mut AnnotateDocument,
) -> Result<Vec<u8>, String> {
    doc.commit_text();
    let crop: CropRect = doc.effective_crop();
    if crop.width == 0 || crop.height == 0 {
        return Err("cannot export empty crop region".to_string());
    }

    let offscreen = gpu
        .renderer
        .create_offscreen_target(crop.width, crop.height)
        .map_err(|e| format!("create offscreen export target: {e}"))?;

    let tex_w = base_tex.width().max(1) as f32;
    let tex_h = base_tex.height().max(1) as f32;
    let uv_rect = [
        crop.x as f32 / tex_w,
        crop.y as f32 / tex_h,
        crop.width as f32 / tex_w,
        crop.height as f32 / tex_h,
    ];
    let dst_rect = RectF {
        x: 0.0,
        y: 0.0,
        width: crop.width as f32,
        height: crop.height as f32,
    };

    gpu.renderer
        .begin_offscreen_frame(&offscreen, Rgba::new(0, 0, 0, 0));
    gpu.renderer
        .draw_texture_uv(dst_rect, 0.0, base_tex, uv_rect, Rgba::rgb(255, 255, 255));
    let mut scratch = Vec::with_capacity(1024);
    render_annotations_to_renderer(
        &mut gpu.renderer,
        &mut gpu.text,
        theme,
        base_tex,
        doc,
        (-(crop.x as f32), -(crop.y as f32)),
        1.0,
        false,
        &mut scratch,
    );
    gpu.renderer.end_frame();

    let rgba = gpu
        .renderer
        .read_offscreen_rgba(&offscreen)
        .map_err(|e| format!("read offscreen pixels: {e}"))?;
    screenshot::encode_rgba_to_png(&rgba, crop.width, crop.height)
}

fn atomic_overwrite_png(path: &Path, png: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".tema-annotate.{}.{seq}.tmp", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
        .map_err(|e| format!("failed to create temp file {}: {e}", tmp_path.display()))?;
    if let Err(err) = file.write_all(png).and_then(|()| file.flush()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp file {}: {err}", tmp_path.display()));
    }
    drop(file);

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to replace {}: {err}", path.display()));
    }
    Ok(())
}

fn write_new_timestamped_png(dir: &Path, png: &[u8]) -> Result<PathBuf, String> {
    let base_path = screenshot::build_screenshot_path(dir);
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid screenshot filename: {}", base_path.display()))?;
    let ext = base_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("png");

    for attempt in 0..1000_u32 {
        let candidate = if attempt == 0 {
            base_path.clone()
        } else {
            dir.join(format!("{stem}-{attempt}.{ext}"))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(png).map_err(|e| {
                    let _ = std::fs::remove_file(&candidate);
                    format!("failed to write {}: {e}", candidate.display())
                })?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed to create {}: {e}", candidate.display())),
        }
    }

    Err(format!("failed to allocate unique filename in {}", dir.display()))
}

fn save_dir_for_source(save_target: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = save_target {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        return Ok(dir.to_path_buf());
    }
    let dir = screenshot::default_screenshot_dir();
    screenshot::ensure_private_screenshot_dir(&dir)?;
    Ok(dir)
}

fn perform_copy(
    gpu: &mut GpuState,
    base_tex: &GlesTexture,
    theme: &ThemeConfig,
    doc: &mut AnnotateDocument,
    window: &mut WindowState,
) {
    let now = Instant::now();
    match export_annotated_png(gpu, base_tex, theme, doc) {
        Ok(png) => {
            screenshot::spawn_wl_copy_png(png);
            window.set_banner("Copied to clipboard", false, now);
        }
        Err(err) => {
            log::warn!("copy failed: {err}");
            window.set_banner(format!("Copy failed: {err}"), true, now);
        }
    }
}

fn perform_save(
    gpu: &mut GpuState,
    base_tex: &GlesTexture,
    theme: &ThemeConfig,
    doc: &mut AnnotateDocument,
    save_target: &mut Option<PathBuf>,
    window: &mut WindowState,
) {
    let now = Instant::now();
    let png = match export_annotated_png(gpu, base_tex, theme, doc) {
        Ok(png) => png,
        Err(err) => {
            log::warn!("save failed: {err}");
            window.set_banner(format!("Save failed: {err}"), true, now);
            return;
        }
    };

    let result = if let Some(ref target) = *save_target {
        atomic_overwrite_png(target, &png).map(|()| target.clone())
    } else {
        save_dir_for_source(None).and_then(|dir| write_new_timestamped_png(&dir, &png))
    };

    match result {
        Ok(path) => {
            if save_target.is_none() {
                *save_target = Some(path.clone());
            }
            log::info!("saved annotated screenshot to {}", path.display());
            window.set_banner("Saved", false, now);
        }
        Err(err) => {
            log::warn!("save failed: {err}");
            window.set_banner(format!("Save failed: {err}"), true, now);
        }
    }
}

enum SaveAsResult {
    Saved(PathBuf),
    SavedCopy(PathBuf),
    Cancelled,
    Failed(String),
}

struct SaveAsChannel {
    wake_r: OwnedFd,
    wake_w: OwnedFd,
    tx: mpsc::Sender<SaveAsResult>,
    rx: mpsc::Receiver<SaveAsResult>,
    pending: bool,
}

impl SaveAsChannel {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        let wake_r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wake_w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let (tx, rx) = mpsc::channel();
        Ok(Self { wake_r, wake_w, tx, rx, pending: false })
    }

    fn drain_wakeup(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n =
                unsafe { libc::read(self.wake_r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let os = <std::ffi::OsStr as OsStrExt>::from_bytes(&out);
    Some(PathBuf::from(os))
}

fn portal_save_file_dialog(dir: &Path, suggested_name: &str) -> Result<Option<PathBuf>, String> {
    let timeout = Duration::from_secs(5);
    let mut client = BlockingClient::connect_session(timeout)
        .map_err(|err| format!("session D-Bus unavailable: {err}"))?;
    let sender_slug = client
        .unique_name()
        .trim_start_matches(':')
        .replace('.', "_");
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let token = format!("tema_annotate_{}_{seq}", std::process::id());
    let expected_path = format!("/org/freedesktop/portal/desktop/request/{sender_slug}/{token}");

    let expected_rule = format!(
        "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='{expected_path}'"
    );
    client
        .add_match(&expected_rule, timeout)
        .map_err(|err| format!("subscribe Response: {err}"))?;

    let mut folder_bytes = dir.as_os_str().as_bytes().to_vec();
    folder_bytes.push(0);

    let options = Value::dict_sv(vec![
        ("handle_token".to_string(), Value::String(token)),
        ("current_name".to_string(), Value::String(suggested_name.to_string())),
        ("current_folder".to_string(), Value::Bytes(folder_bytes)),
    ]);

    let call = Message::method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.FileChooser",
        "SaveFile",
    )
    .arg("")
    .arg("Save Annotated Screenshot")
    .arg(options);
    let reply = client
        .call(call, &[], timeout)
        .map_err(|err| format!("FileChooser.SaveFile call failed: {err}"))?;
    let actual_path = match reply.msg.body() {
        [Value::ObjectPath(path)] => path.clone(),
        _ => return Err("FileChooser.SaveFile returned unexpected reply".to_string()),
    };
    if actual_path != expected_path {
        let actual_rule = format!(
            "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='{actual_path}'"
        );
        client
            .add_match(&actual_rule, timeout)
            .map_err(|err| format!("subscribe Response: {err}"))?;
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
        .map_err(|err| format!("portal Request.Response wait failed: {err}"))?
    else {
        return Err("portal Request.Response stream closed".to_string());
    };

    let [Value::Uint32(response), Value::Array { items: dict_entries, .. }] = sig.msg.body() else {
        return Err("decode portal Response: unexpected body".to_string());
    };
    if *response != 0 {
        return Ok(None);
    }

    let first_uri = dict_entries.iter().find_map(|entry| {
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
    let Some(first_uri) = first_uri else {
        return Ok(None);
    };
    decode_file_uri(first_uri)
        .map(Some)
        .ok_or_else(|| format!("unsupported file URI from portal: {first_uri}"))
}

#[allow(clippy::too_many_arguments)]
fn perform_save_as(
    gpu: &mut GpuState,
    base_tex: &GlesTexture,
    theme: &ThemeConfig,
    doc: &mut AnnotateDocument,
    save_target: Option<&Path>,
    save_as: &mut SaveAsChannel,
    window: &mut WindowState,
) {
    let now = Instant::now();
    if save_as.pending {
        return;
    }
    let png = match export_annotated_png(gpu, base_tex, theme, doc) {
        Ok(png) => png,
        Err(err) => {
            log::warn!("save-as failed: {err}");
            window.set_banner(format!("Save As failed: {err}"), true, now);
            return;
        }
    };

    let dir = match save_dir_for_source(save_target) {
        Ok(dir) => dir,
        Err(err) => {
            log::warn!("save-as failed: {err}");
            window.set_banner(format!("Save As failed: {err}"), true, now);
            return;
        }
    };

    let suggested_name = save_target
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(|stem| format!("{stem}-annotated.png"))
        .unwrap_or_else(|| {
            screenshot::build_screenshot_path(&dir)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("tema-annotated.png")
                .to_string()
        });

    let tx = save_as.tx.clone();
    let wake_fd = save_as.wake_w.as_raw_fd();
    save_as.pending = true;
    let _ = std::thread::Builder::new()
        .name("tema-annotate-save-as".into())
        .spawn(move || {
            let outcome = match portal_save_file_dialog(&dir, &suggested_name) {
                Ok(Some(path)) => match atomic_overwrite_png(&path, &png) {
                    Ok(()) => SaveAsResult::Saved(path),
                    Err(err) => SaveAsResult::Failed(err),
                },
                Ok(None) => SaveAsResult::Cancelled,
                Err(portal_err) => {
                    log::debug!(
                        "portal FileChooser unavailable ({portal_err}); falling back to copy"
                    );
                    match write_new_timestamped_png(&dir, &png) {
                        Ok(path) => SaveAsResult::SavedCopy(path),
                        Err(err) => SaveAsResult::Failed(err),
                    }
                }
            };
            let _ = tx.send(outcome);
            let byte = [1u8; 1];
            unsafe {
                let _ = libc::write(wake_fd, byte.as_ptr().cast(), 1);
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn handle_toolbar_action(
    action: ToolbarAction,
    gpu: &mut GpuState,
    base_tex: &GlesTexture,
    theme: &ThemeConfig,
    doc: &mut AnnotateDocument,
    save_target: &mut Option<PathBuf>,
    save_as: &mut SaveAsChannel,
    window: &mut WindowState,
) {
    match action {
        ToolbarAction::Tool(tool) => {
            doc.set_tool(tool);
            window.dirty = true;
        }
        ToolbarAction::Color(idx) => {
            if idx < ANNOTATE_PALETTE.len() {
                doc.color_idx = idx;
                window.dirty = true;
            }
        }
        ToolbarAction::Stroke(idx) => {
            if idx < ANNOTATE_STROKE_WIDTHS.len() {
                doc.stroke_idx = idx;
                window.dirty = true;
            }
        }
        ToolbarAction::Undo => {
            doc.commit_text();
            if doc.undo() {
                window.dirty = true;
            }
        }
        ToolbarAction::Redo => {
            doc.commit_text();
            if doc.redo() {
                window.dirty = true;
            }
        }
        ToolbarAction::Copy => perform_copy(gpu, base_tex, theme, doc, window),
        ToolbarAction::Save => perform_save(gpu, base_tex, theme, doc, save_target, window),
        ToolbarAction::SaveAs => {
            perform_save_as(gpu, base_tex, theme, doc, save_target.as_deref(), save_as, window);
        }
    }
}

/// Returns `true` when the application should exit.
#[allow(clippy::too_many_arguments)]
fn handle_key_event(
    keysym: u32,
    utf8: &str,
    modifiers: KeyModifiers,
    gpu: &mut GpuState,
    base_tex: &GlesTexture,
    theme: &ThemeConfig,
    doc: &mut AnnotateDocument,
    save_target: &mut Option<PathBuf>,
    save_as: &mut SaveAsChannel,
    window: &mut WindowState,
) -> bool {
    if modifiers.ctrl && !modifiers.alt && !modifiers.logo {
        if modifiers.shift && (keysym == keysyms::KEY_Z || keysym == keysyms::KEY_z) {
            doc.commit_text();
            if doc.redo() {
                window.dirty = true;
            }
            return false;
        }
        if !modifiers.shift && (keysym == keysyms::KEY_y || keysym == keysyms::KEY_Y) {
            doc.commit_text();
            if doc.redo() {
                window.dirty = true;
            }
            return false;
        }
        if !modifiers.shift && (keysym == keysyms::KEY_z || keysym == keysyms::KEY_Z) {
            doc.commit_text();
            if doc.undo() {
                window.dirty = true;
            }
            return false;
        }
        if !modifiers.shift && (keysym == keysyms::KEY_c || keysym == keysyms::KEY_C) {
            perform_copy(gpu, base_tex, theme, doc, window);
            return false;
        }
        if modifiers.shift && (keysym == keysyms::KEY_S || keysym == keysyms::KEY_s) {
            perform_save_as(gpu, base_tex, theme, doc, save_target.as_deref(), save_as, window);
            return false;
        }
        if !modifiers.shift && (keysym == keysyms::KEY_s || keysym == keysyms::KEY_S) {
            perform_save(gpu, base_tex, theme, doc, save_target, window);
            return false;
        }
    }

    if keysym == keysyms::KEY_Escape {
        if doc.cancel_active() {
            window.drawing_active = false;
            window.dirty = true;
            return false;
        }
        return true;
    }

    if doc.editing_text.is_some() {
        if keysym == keysyms::KEY_Return || keysym == keysyms::KEY_KP_Enter {
            doc.commit_text();
            window.dirty = true;
            return false;
        }
        if keysym == keysyms::KEY_BackSpace {
            doc.backspace_text();
            window.dirty = true;
            return false;
        }
        if !modifiers.ctrl && !modifiers.alt && !modifiers.logo && !utf8.is_empty() {
            let mut pushed = false;
            for ch in utf8.chars() {
                if !ch.is_control() {
                    doc.push_text_char(ch);
                    pushed = true;
                }
            }
            if pushed {
                window.dirty = true;
            }
        }
    }

    false
}

fn current_canvas_transform(
    ids: &XdgToplevelIds,
    window: &WindowState,
    doc: &AnnotateDocument,
) -> (f32, CanvasTransform) {
    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
    let (phys_w, phys_h) = physical_size(
        ids.viewport_id.is_some(),
        window.logical_w.max(1),
        window.logical_h.max(1),
        window.scale_120,
    );
    let xform =
        CanvasTransform::compute(phys_w as f32, phys_h as f32, scale, doc.image_w, doc.image_h);
    (scale, xform)
}

fn update_cursor_shape(
    client: &mut WaylandClient,
    serial: u32,
    window: &WindowState,
    doc: &AnnotateDocument,
    ids: &XdgToplevelIds,
) {
    let Some((x, y)) = window.pointer_pos else {
        return;
    };
    let (scale, xform) = current_canvas_transform(ids, window, doc);
    let phys_x = x as f32 * scale;
    let phys_y = y as f32 * scale;
    let shape = if window.hovered_action.is_some() {
        wp_cursor_shape_device_v1::SHAPE_POINTER
    } else if xform.image_contains_phys(phys_x, phys_y) {
        wp_cursor_shape_device_v1::SHAPE_CROSSHAIR
    } else {
        wp_cursor_shape_device_v1::SHAPE_DEFAULT
    };
    client.set_cursor_shape(serial, shape);
}

fn run_annotate(opts: CliOptions) -> Result<(), String> {
    install_signal_handlers()?;

    let source = opts
        .source
        .ok_or_else(|| "missing <image-path> or --memfd <fd>".to_string())?;
    let mut save_target = match &source {
        ImageSource::Path(p) => Some(p.clone()),
        ImageSource::Memfd(_) => None,
    };
    let rgba_img = load_image(&source)?;
    let img_w = rgba_img.width();
    let img_h = rgba_img.height();
    let rgba_bytes = rgba_img.into_raw();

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

    // Dispatch until initial dmabuf_feedback arrives if not already available, or init GPU directly.
    if client.dmabuf_feedback().is_none() {
        let deadline = Instant::now() + Duration::from_secs(2);
        while client.dmabuf_feedback().is_none() && Instant::now() < deadline {
            client.flush().map_err(|e| format!("Wayland flush: {e}"))?;
            let wl_fd = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
            let mut pollfds = [PollFd::new(wl_fd, PollFlags::POLLIN)];
            match poll(&mut pollfds, PollTimeout::from(50_u16)) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(e) => return Err(format!("poll during startup: {e}")),
            }
            let _ = client
                .dispatch_pending()
                .map_err(|e| format!("Wayland dispatch: {e}"))?;
        }
    }

    // Strict drop order: `gpu` before `base_tex` before `window` (and inside `window`,
    // `targets` before `swapchain`) so GL/EGL objects drop before the GBM device.
    let mut gpu = init_gpu(&client, &config.theme.font)?;
    gpu.renderer.set_text_rendering(config.theme.text_rendering);
    gpu.text.set_text_rendering(config.theme.text_rendering);

    let base_tex = gpu
        .renderer
        .upload_rgba_texture(img_w, img_h, &rgba_bytes)
        .map_err(|e| format!("upload screenshot texture: {e}"))?;
    drop(rgba_bytes);

    let mut doc = AnnotateDocument::new(img_w, img_h);
    let mut window = WindowState::new(img_w, img_h);
    let mut last_enter_serial: Option<u32> = None;
    let mut save_as = SaveAsChannel::new()?;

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
        let save_as_fd = unsafe { BorrowedFd::borrow_raw(save_as.wake_r.as_raw_fd()) };
        let shell_watcher_fd = shell_watcher
            .as_ref()
            .map(|w| unsafe { BorrowedFd::borrow_raw(w.as_raw_fd()) });
        let reaper_fd = tema_shell::reaper::global()
            .poll_fd()
            .map(|fd| unsafe { BorrowedFd::borrow_raw(fd) });

        let mut pollfds = Vec::with_capacity(4);
        pollfds.push(PollFd::new(wl_fd, wl_events));
        pollfds.push(PollFd::new(save_as_fd, PollFlags::POLLIN));
        if let Some(fd) = shell_watcher_fd {
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
        }
        let reaper_poll_idx = reaper_fd.map(|fd| {
            let idx = pollfds.len();
            pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            idx
        });

        let now = Instant::now();
        let timeout = match window.status_banner.as_ref() {
            Some(banner) => {
                let remaining_ms = banner.expires_at.saturating_duration_since(now).as_millis();
                PollTimeout::try_from(remaining_ms).unwrap_or(PollTimeout::MAX)
            }
            None => PollTimeout::NONE,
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

        save_as.drain_wakeup();
        while let Ok(res) = save_as.rx.try_recv() {
            save_as.pending = false;
            let res_now = Instant::now();
            match res {
                SaveAsResult::Saved(path) => {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                        .to_string();
                    log::info!("saved annotated screenshot to {}", path.display());
                    save_target = Some(path);
                    window.set_banner(format!("Saved {name}"), false, res_now);
                }
                SaveAsResult::SavedCopy(path) => {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("copy")
                        .to_string();
                    log::info!("saved copy to {}", path.display());
                    window.set_banner(format!("Saved {name}"), false, res_now);
                }
                SaveAsResult::Cancelled => {}
                SaveAsResult::Failed(err) => {
                    log::warn!("save-as failed: {err}");
                    window.set_banner(format!("Save As failed: {err}"), true, res_now);
                }
            }
        }

        let now = Instant::now();
        if let Some(ref banner) = window.status_banner {
            if now >= banner.expires_at {
                window.status_banner = None;
                window.dirty = true;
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
                                gpu.renderer.set_text_rendering(config.theme.text_rendering);
                                gpu.text.set_text_rendering(config.theme.text_rendering);
                                gpu.text.ensure_font_family(&config.theme.font);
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
                    window.swapchain.mark_released(buffer_id);
                }
                ShellEvent::XdgToplevelClosed { surface_id } if surface_id == ids.surface_id => {
                    break 'main_loop Ok(());
                }
                ShellEvent::Key { keysym, utf8, pressed: true, modifiers } => {
                    if handle_key_event(
                        keysym,
                        &utf8,
                        modifiers,
                        &mut gpu,
                        &base_tex,
                        &config.theme,
                        &mut doc,
                        &mut save_target,
                        &mut save_as,
                        &mut window,
                    ) {
                        break 'main_loop Ok(());
                    }
                }
                ShellEvent::PointerEnter { surface_id, serial, x, y }
                    if surface_id == ids.surface_id =>
                {
                    last_enter_serial = Some(serial);
                    window.pointer_pos = Some((x, y));
                    let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                    let phys_x = x as f32 * scale;
                    let phys_y = y as f32 * scale;
                    let hit = window.hit_test_toolbar(phys_x, phys_y);
                    if window.hovered_action != hit {
                        window.hovered_action = hit;
                        window.dirty = true;
                    }
                    update_cursor_shape(&mut client, serial, &window, &doc, &ids);
                }
                ShellEvent::PointerLeave { surface_id } if surface_id == ids.surface_id => {
                    last_enter_serial = None;
                    window.pointer_pos = None;
                    if window.hovered_action.take().is_some() {
                        window.dirty = true;
                    }
                }
                ShellEvent::PointerMotion { surface_id, x, y } if surface_id == ids.surface_id => {
                    window.pointer_pos = Some((x, y));
                    if window.drawing_active {
                        let (scale, xform) = current_canvas_transform(&ids, &window, &doc);
                        let phys_x = x as f32 * scale;
                        let phys_y = y as f32 * scale;
                        let (ix, iy) = xform.phys_to_image(phys_x, phys_y);
                        window.last_img_pos = Some((ix, iy));
                        doc.pointer_move(ix, iy);
                        window.dirty = true;
                    } else {
                        let scale = effective_scale(ids.viewport_id.is_some(), window.scale_120);
                        let phys_x = x as f32 * scale;
                        let phys_y = y as f32 * scale;
                        let hit = window.hit_test_toolbar(phys_x, phys_y);
                        if window.hovered_action != hit {
                            window.hovered_action = hit;
                            window.dirty = true;
                        }
                    }

                    if let Some(serial) = last_enter_serial {
                        update_cursor_shape(&mut client, serial, &window, &doc, &ids);
                    }
                }
                ShellEvent::PointerButton { surface_id, button, pressed }
                    if surface_id == ids.surface_id && button == wl_pointer::BTN_LEFT =>
                {
                    let Some((x, y)) = window.pointer_pos else {
                        if !pressed && window.drawing_active {
                            window.drawing_active = false;
                            if let Some((ix, iy)) = window.last_img_pos.take() {
                                doc.pointer_up(ix, iy);
                            }
                            window.dirty = true;
                        }
                        continue;
                    };
                    let (scale, xform) = current_canvas_transform(&ids, &window, &doc);
                    let phys_x = x as f32 * scale;
                    let phys_y = y as f32 * scale;

                    if pressed {
                        if let Some(action) = window.hit_test_toolbar(phys_x, phys_y) {
                            handle_toolbar_action(
                                action,
                                &mut gpu,
                                &base_tex,
                                &config.theme,
                                &mut doc,
                                &mut save_target,
                                &mut save_as,
                                &mut window,
                            );
                        } else if phys_y <= xform.toolbar_h {
                            if let Some(serial) = client.last_pointer_button_serial() {
                                client.start_xdg_move(ids.toplevel_id, serial);
                            }
                        } else if xform.image_contains_phys(phys_x, phys_y) {
                            let (ix, iy) = xform.phys_to_image(phys_x, phys_y);
                            window.last_img_pos = Some((ix, iy));
                            doc.pointer_down(ix, iy);
                            window.drawing_active = doc.tool != AnnotateTool::Text;
                            window.dirty = true;
                        }
                    } else if window.drawing_active {
                        window.drawing_active = false;
                        window.last_img_pos = None;
                        let (ix, iy) = xform.phys_to_image(phys_x, phys_y);
                        doc.pointer_up(ix, iy);
                        window.dirty = true;
                    }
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
                present_window(&mut client, &mut gpu, &ids, &mut window, &base_tex, &doc, &config)
            {
                break 'main_loop Err(err);
            }
        }
    };

    let _ = tema_shell::reaper::global().reap_ready();
    window.targets.clear();
    window.swapchain.clear(&mut client);
    client.destroy_xdg_toplevel(&ids);
    let _ = client.flush();
    drop(window);
    drop(base_tex);
    drop(gpu);
    loop_result
}

fn main() -> ExitCode {
    tema_shell::mem_hygiene::init_gui_process();
    init_logger();
    let opts = match parse_cli_args_from(env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("tema-annotate: {err}");
            return ExitCode::FAILURE;
        }
    };
    if opts.show_help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    match run_annotate(opts) {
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
    fn cli_parses_image_path_and_memfd_flag() {
        let path_opts = parse_cli_args_from([OsString::from("/tmp/shot.png")])
            .expect("image path args should parse");
        assert_eq!(path_opts.config_path, config::default_config_path());
        assert_eq!(path_opts.source, Some(ImageSource::Path(PathBuf::from("/tmp/shot.png"))));
        assert!(!path_opts.show_help);

        let memfd_opts = parse_cli_args_from([
            OsString::from("--memfd"),
            OsString::from("17"),
            OsString::from("--config"),
            OsString::from("/tmp/custom-tema.kdl"),
        ])
        .expect("memfd + config args should parse");
        assert_eq!(memfd_opts.config_path, PathBuf::from("/tmp/custom-tema.kdl"));
        assert_eq!(memfd_opts.source, Some(ImageSource::Memfd(17)));
        assert!(!memfd_opts.show_help);

        let help_opts = parse_cli_args_from([OsString::from("--help")]).expect("help flag");
        assert!(help_opts.show_help);
        assert_eq!(help_opts.source, None);

        assert!(parse_cli_args_from(Vec::<OsString>::new()).is_err());
        assert!(parse_cli_args_from([OsString::from("--memfd")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--memfd"), OsString::from("-1")]).is_err());
        assert!(parse_cli_args_from([
            OsString::from("/tmp/a.png"),
            OsString::from("--memfd"),
            OsString::from("5"),
        ])
        .is_err());
        assert!(
            parse_cli_args_from([OsString::from("--bogus"), OsString::from("/tmp/a.png")]).is_err()
        );
    }

    #[test]
    fn load_image_supports_path_and_memfd() {
        use std::{
            ffi::CStr,
            os::fd::IntoRawFd,
            time::{SystemTime, UNIX_EPOCH},
        };

        let rgba = [255_u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 128];
        let png = screenshot::encode_rgba_to_png(&rgba, 2, 2).expect("encode PNG");

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_path = std::env::temp_dir()
            .join(format!("tema-annotate-test-{}-{nanos}.png", std::process::id()));
        std::fs::write(&tmp_path, &png).expect("write temp PNG");
        let loaded_path = load_image(&ImageSource::Path(tmp_path.clone())).expect("load from path");
        assert_eq!(loaded_path.dimensions(), (2, 2));
        assert_eq!(loaded_path.into_raw(), rgba);
        let _ = std::fs::remove_file(&tmp_path);

        let name = CStr::from_bytes_with_nul(b"tema-annotate-test\0").unwrap();
        let owned_fd = nix::sys::memfd::memfd_create(name, nix::sys::memfd::MFdFlags::MFD_CLOEXEC)
            .expect("memfd_create");
        let mut memfd_file = File::from(owned_fd);
        memfd_file.write_all(&png).expect("write memfd");
        // Leave cursor at EOF to verify `load_image` seeks back to Start(0).
        let raw_fd = memfd_file.into_raw_fd();
        let loaded_memfd = load_image(&ImageSource::Memfd(raw_fd)).expect("load from memfd");
        assert_eq!(loaded_memfd.dimensions(), (2, 2));
        assert_eq!(loaded_memfd.into_raw(), rgba);
    }
}
