use std::time::{Duration, Instant};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    telemetry::{
        format_bytes_mb_gb, format_rate_bps, format_uptime, GpuMetrics, ProcessEntry, ProcessSort,
        TelemetrySnapshot,
    },
    ui::{
        anim::MotionFloat,
        layout::{
            compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
            UiNode,
        },
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MonitorAction {
    SortCpu,
    SortRam,
    TogglePin,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SparklineKind {
    Cpu,
    Ram,
}

pub const BENTO_LOGICAL_W: u32 = 540;
pub const BENTO_LOGICAL_H: u32 = 440;

const HIT_SORT_CPU: HitId = HitId(1);
const HIT_SORT_RAM: HitId = HitId(2);
const HIT_PIN: HitId = HitId(3);
const HIT_SPARKLINE_CPU: HitId = HitId(u64::MAX - 1);
const HIT_SPARKLINE_RAM: HitId = HitId(u64::MAX - 2);

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);
const MAX_CORE_BARS: usize = 32;
const MAX_PROCESS_ROWS: usize = 6;

/// Bento Telemetry Dashboard view laid out with `taffy` and rendered with GLES3 sparklines.
pub struct BentoMonitorView {
    opened: bool,
    open_anim: MotionFloat,
    pinned: bool,
    last_layout: LayoutOutput,
    sparkline_rects: Vec<(RectF, SparklineKind)>,
}

impl Default for BentoMonitorView {
    fn default() -> Self {
        Self::new()
    }
}

impl BentoMonitorView {
    /// Create an empty [`BentoMonitorView`].
    pub fn new() -> Self {
        Self {
            opened: false,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            pinned: false,
            last_layout: LayoutOutput::default(),
            sparkline_rects: Vec::new(),
        }
    }

    /// Set whether the System Monitor is pinned open.
    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    /// Whether the System Monitor is currently pinned open.
    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Begin or reverse the open/close transition using `style` at `now`.
    pub fn set_open(&mut self, open: bool, style: AnimationStyle, now: Instant) {
        self.open_anim.set_style(style);
        if open && !self.opened {
            self.opened = true;
            self.open_anim.snap(0.0);
            self.open_anim.set_target(1.0, now);
        } else if open {
            self.open_anim.set_target(1.0, now);
        } else {
            self.opened = true;
            self.open_anim.set_target(0.0, now);
        }
    }

    /// Advance active open/close animations to `now`, returning `true` if progress changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        self.open_anim.step(now)
    }

    /// Whether an open/close animation is currently running.
    pub fn has_active_animations(&self) -> bool {
        self.open_anim.is_active()
    }

    /// Current clamped open animation progress in `[0.0, 1.0]`.
    pub fn open_progress(&self) -> f32 {
        self.open_anim.value().clamp(0.0, 1.0)
    }

    /// Whether a close transition has settled completely at `0.0`.
    pub fn is_fully_closed(&self) -> bool {
        self.opened
            && !self.open_anim.is_active()
            && self.open_anim.target() <= 0.0
            && self.open_anim.value() <= 0.001
    }

    /// Build the Bento Telemetry Dashboard layout for `(phys_w, phys_h)` at `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        snap: &TelemetrySnapshot,
        sort: ProcessSort,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        let theme = &config.theme;
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let pad = 14.0 * s;
        let gap = 8.0 * s;
        let border_w = (1.0 * s).max(1.0);

        let header = build_header(theme, snap, self.pinned, s, border_w);
        let kpi_row = build_kpi_row(theme, snap, s, border_w);
        let sparklines_row = build_sparklines_row(theme, snap, s, border_w);
        let cores_strip = build_cores_strip(theme, snap, s, border_w);
        let summary_row = build_summary_row(theme, snap, s, border_w);
        let processes_panel = build_processes_panel(theme, snap, sort, s, border_w);

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                padding: uniform_padding(pad),
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(gap),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                14.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                header,
                kpi_row,
                sparklines_row,
                cores_strip,
                summary_row,
                processes_panel,
            ]),
        };

        self.last_layout = compute_layout(&root, w, h, text);
        let p = self.open_anim.value();
        if (p - 1.0).abs() > 1e-4 {
            let dir = match config.bar.position {
                BarPosition::Top => -1.0_f32,
                BarPosition::Bottom => 1.0_f32,
            };
            let offset_y = dir * 12.0 * s * (1.0 - p);
            let scale_factor = 0.95 + 0.05 * p;
            self.last_layout.apply_motion_transform(
                w,
                h,
                0.0,
                offset_y,
                scale_factor,
                p.clamp(0.0, 1.0),
            );
        }
        self.sparkline_rects.clear();
        self.last_layout.hit_rects.retain(|hr| {
            if hr.id == HIT_SPARKLINE_CPU {
                self.sparkline_rects.push((hr.rect, SparklineKind::Cpu));
                false
            } else if hr.id == HIT_SPARKLINE_RAM {
                self.sparkline_rects.push((hr.rect, SparklineKind::Ram));
                false
            } else {
                true
            }
        });
    }

    /// Recompute layout, paint UI nodes, and draw GPU sparklines for CPU and RAM histories.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        snap: &TelemetrySnapshot,
        sort: ProcessSort,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, snap, sort, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);

        let opacity = self.open_progress();
        for &(rect, kind) in &self.sparkline_rects {
            let (samples, base) = match kind {
                SparklineKind::Cpu => (&snap.cpu_history, config.theme.highlight),
                SparklineKind::Ram => (&snap.ram_history, config.theme.success),
            };
            renderer.draw_sparkline(
                rect,
                samples,
                100.0,
                fade_rgba(base, opacity),
                fade_rgba(with_alpha(base, 0x90), opacity),
                fade_rgba(with_alpha(base, 0x10), opacity),
            );
        }
    }

    /// Hit-test interactive controls at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<MonitorAction> {
        match self.last_layout.hit_test(phys_x, phys_y) {
            Some(HIT_SORT_CPU) => Some(MonitorAction::SortCpu),
            Some(HIT_SORT_RAM) => Some(MonitorAction::SortRam),
            Some(HIT_PIN) => Some(MonitorAction::TogglePin),
            _ => None,
        }
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Access the extracted sparkline rectangles in physical pixels.
    pub fn sparkline_rects(&self) -> &[(RectF, SparklineKind)] {
        &self.sparkline_rects
    }
}

fn with_alpha(color: Rgba, alpha: u8) -> Rgba {
    Rgba::new(color.r, color.g, color.b, alpha)
}

fn uniform_padding(v: f32) -> taffy::Rect<LengthPercentage> {
    taffy::Rect {
        left: LengthPercentage::length(v),
        right: LengthPercentage::length(v),
        top: LengthPercentage::length(v),
        bottom: LengthPercentage::length(v),
    }
}

fn rounded_style(
    fill: Rgba,
    radius: f32,
    border_width: f32,
    border_color: Rgba,
) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius,
        border_width,
        border_color,
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: Rgba::new(0, 0, 0, 0),
    }
}

fn text_node(
    label: impl Into<String>,
    theme: &ThemeConfig,
    size_px: f32,
    bold: bool,
    color: Rgba,
) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.into(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

fn load_color(theme: &ThemeConfig, pct: f32) -> Rgba {
    if pct >= 85.0 {
        theme.danger
    } else if pct >= 50.0 {
        theme.highlight
    } else {
        theme.success
    }
}

fn build_pin_button(theme: &ThemeConfig, pinned: bool, s: f32, border_w: f32) -> UiNode {
    let label = if pinned { "Pinned" } else { "Pin" };
    let fill = if pinned { with_alpha(theme.highlight, 45) } else { theme.surface };
    let border = if pinned { theme.highlight } else { theme.accent };
    let text_color = if pinned { theme.highlight } else { theme.secondary_text };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::length(2.0 * s),
                bottom: LengthPercentage::length(2.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 999.0 * s, border_w, border)),
        hit_id: Some(HIT_PIN),
        content: UiContent::Container(vec![text_node(label, theme, 10.0 * s, pinned, text_color)]),
    }
}

fn build_header(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    pinned: bool,
    s: f32,
    border_w: f32,
) -> UiNode {
    let meta = format!(
        "load {:.2} {:.2}  ·  up {}",
        snap.load_avg[0],
        snap.load_avg[1],
        format_uptime(snap.uptime_secs)
    );
    let right_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(meta, theme, 10.5 * s, false, theme.secondary_text),
            build_pin_button(theme, pinned, s, border_w),
        ]),
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("System Monitor", theme, 14.0 * s, true, theme.text),
            right_group,
        ]),
    }
}

fn build_kpi_card(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<String>,
    value: String,
    value_color: Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    let top_row = match subtitle {
        Some(sub) => UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                gap: Size {
                    width: LengthPercentage::length(4.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(title, theme, 10.0 * s, false, theme.muted),
                text_node(sub, theme, 9.0 * s, false, theme.secondary_text),
            ]),
        },
        None => text_node(title, theme, 10.0 * s, false, theme.muted),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(7.0 * s),
                bottom: LengthPercentage::length(7.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            10.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            top_row,
            text_node(value, theme, 15.0 * s, true, value_color),
        ]),
    }
}

fn build_kpi_row(theme: &ThemeConfig, snap: &TelemetrySnapshot, s: f32, border_w: f32) -> UiNode {
    let temp_str = snap
        .temp_c
        .map(|t| format!("{t:.0}°C"))
        .unwrap_or_else(|| "—".to_string());
    let temp_color = snap
        .temp_c
        .map(|t| {
            if t >= 85.0 {
                theme.danger
            } else if t >= 70.0 {
                theme.highlight
            } else {
                theme.text
            }
        })
        .unwrap_or(theme.muted);
    let net_str = format_rate_bps(snap.net_rx_bps.saturating_add(snap.net_tx_bps));
    let cpu_model = snap.cpu_model.trim();
    let cpu_sub =
        (!cpu_model.is_empty() && cpu_model != "CPU").then(|| truncate_name(cpu_model, 12));

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_kpi_card(
                theme,
                "CPU",
                cpu_sub,
                format!("{:.0}%", snap.cpu_pct),
                load_color(theme, snap.cpu_pct),
                s,
                border_w,
            ),
            build_kpi_card(
                theme,
                "RAM",
                None,
                format!("{:.0}%", snap.ram_pct),
                theme.text,
                s,
                border_w,
            ),
            build_kpi_card(theme, "TEMP", None, temp_str, temp_color, s, border_w),
            build_kpi_card(theme, "NET", None, net_str, theme.text, s, border_w),
        ]),
    }
}

fn build_sparkline_card(
    theme: &ThemeConfig,
    title: &str,
    stat_label: String,
    stat_color: Rgba,
    sentinel_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 10.5 * s, false, theme.secondary_text),
            text_node(stat_label, theme, 10.5 * s, true, stat_color),
        ]),
    };

    let plot_area = UiNode {
        style: Style {
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(48.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            with_alpha(theme.background, 160),
            6.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            padding: uniform_padding(8.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(5.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            10.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![header, plot_area]),
    }
}

fn build_sparklines_row(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_sparkline_card(
                theme,
                "CPU History",
                format!("{:.1}%", snap.cpu_pct),
                theme.highlight,
                HIT_SPARKLINE_CPU,
                s,
                border_w,
            ),
            build_sparkline_card(
                theme,
                "RAM History",
                format!("{:.1}/{:.0} GB", snap.ram_used_gb, snap.ram_total_gb),
                theme.success,
                HIT_SPARKLINE_RAM,
                s,
                border_w,
            ),
        ]),
    }
}

fn build_cores_strip(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    let total_cores = snap.per_core_pct.len();
    let count_label = if total_cores > MAX_CORE_BARS {
        format!("{MAX_CORE_BARS}/{total_cores} threads")
    } else {
        format!("{total_cores} threads")
    };

    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Per-Core Load", theme, 10.5 * s, false, theme.secondary_text),
            text_node(count_label, theme, 10.0 * s, false, theme.muted),
        ]),
    };

    let bar_track_h = 16.0 * s;
    let strip_content = if snap.per_core_pct.is_empty() {
        vec![text_node("Sampling threads…", theme, 10.0 * s, false, theme.muted)]
    } else {
        snap.per_core_pct
            .iter()
            .take(MAX_CORE_BARS)
            .map(|&pct| {
                let clamped = pct.clamp(0.0, 100.0);
                let fill_h = (bar_track_h * (clamped / 100.0)).max(2.0 * s);
                let fill_bar = UiNode {
                    style: Style {
                        size: Size {
                            width: Dimension::percent(1.0),
                            height: Dimension::length(fill_h),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        load_color(theme, clamped),
                        2.0 * s,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    )),
                    hit_id: None,
                    content: UiContent::Container(Vec::new()),
                };

                UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Column,
                        justify_content: JustifyContent::FLEX_END,
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        size: Size {
                            width: Dimension::auto(),
                            height: Dimension::length(bar_track_h),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        with_alpha(theme.background, 180),
                        2.0 * s,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    )),
                    hit_id: None,
                    content: UiContent::Container(vec![fill_bar]),
                }
            })
            .collect()
    };

    let strip = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::FLEX_END,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(bar_track_h),
            },
            gap: Size {
                width: LengthPercentage::length(2.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(strip_content),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(6.0 * s),
                bottom: LengthPercentage::length(7.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            10.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![header, strip]),
    }
}

fn format_gpu_summary(gpu: &GpuMetrics) -> String {
    let mut parts = vec![format!("GPU {}", gpu.name)];
    if let Some(busy) = gpu.busy_pct {
        parts.push(format!("{busy:.0}%"));
    }
    if let (Some(used_mb), Some(total_mb)) = (gpu.vram_used_mb, gpu.vram_total_mb) {
        parts.push(format!("{:.1}/{:.1}G", used_mb as f32 / 1024.0, total_mb as f32 / 1024.0));
    }
    if let Some(temp) = gpu.temp_c {
        parts.push(format!("{temp:.0}°C"));
    }
    parts.join(" · ")
}

fn build_summary_row(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    let gpu_text = snap
        .gpu
        .as_ref()
        .map(format_gpu_summary)
        .unwrap_or_else(|| "GPU —".to_string());

    let mounts_text = if snap.mounts.is_empty() {
        "Disk —".to_string()
    } else {
        snap.mounts
            .iter()
            .map(|m| format!("{} {:.0}/{:.0}G", m.mount_point, m.used_gb, m.total_gb))
            .collect::<Vec<_>>()
            .join("  ·  ")
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(6.0 * s),
                bottom: LengthPercentage::length(6.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            10.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(gpu_text, theme, 10.5 * s, false, theme.secondary_text),
            text_node(mounts_text, theme, 10.5 * s, false, theme.secondary_text),
        ]),
    }
}

fn build_sort_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let fill = if active { theme.accent } else { theme.background };
    let border = if active { theme.highlight } else { theme.accent };
    let text_color = if active { theme.text } else { theme.muted };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::length(2.0 * s),
                bottom: LengthPercentage::length(2.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, theme, 10.0 * s, active, text_color)]),
    }
}

fn truncate_name(name: &str, max_chars: usize) -> String {
    let mut chars = name.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn process_bar_ratio(
    proc: &ProcessEntry,
    sort: ProcessSort,
    max_cpu: f32,
    max_rss: u64,
    max_mem: f32,
) -> f32 {
    match sort {
        ProcessSort::Cpu => {
            if max_cpu > 0.0 && proc.cpu_pct.is_finite() {
                (proc.cpu_pct / max_cpu).clamp(0.0, 1.0)
            } else {
                0.0
            }
        }
        ProcessSort::Memory => {
            if max_rss > 0 {
                (proc.rss_bytes as f32 / max_rss as f32).clamp(0.0, 1.0)
            } else if max_mem > 0.0 && proc.mem_pct.is_finite() {
                (proc.mem_pct / max_mem).clamp(0.0, 1.0)
            } else {
                0.0
            }
        }
    }
}

fn build_processes_panel(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    sort: ProcessSort,
    s: f32,
    border_w: f32,
) -> UiNode {
    let sort_buttons = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_sort_button(theme, "CPU", sort == ProcessSort::Cpu, HIT_SORT_CPU, s, border_w),
            build_sort_button(theme, "RAM", sort == ProcessSort::Memory, HIT_SORT_RAM, s, border_w),
        ]),
    };

    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Top Processes", theme, 11.0 * s, true, theme.text),
            sort_buttons,
        ]),
    };

    let mut children = Vec::with_capacity(1 + MAX_PROCESS_ROWS);
    children.push(header);

    let visible: Vec<&ProcessEntry> = snap.top_processes.iter().take(MAX_PROCESS_ROWS).collect();
    if visible.is_empty() {
        children.push(text_node("No process samples yet", theme, 10.5 * s, false, theme.muted));
    } else {
        let max_cpu = visible.iter().map(|p| p.cpu_pct).fold(0.0_f32, f32::max);
        let max_rss = visible.iter().map(|p| p.rss_bytes).max().unwrap_or(0);
        let max_mem = visible.iter().map(|p| p.mem_pct).fold(0.0_f32, f32::max);
        let bar_color = if sort == ProcessSort::Cpu { theme.highlight } else { theme.success };
        let cpu_color =
            if sort == ProcessSort::Cpu { theme.highlight } else { theme.secondary_text };
        let ram_color =
            if sort == ProcessSort::Memory { theme.success } else { theme.secondary_text };

        for proc in visible {
            let name_node = UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::length(138.0 * s),
                        height: Dimension::auto(),
                    },
                    flex_shrink: 0.0,
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Text(TextSpec {
                    text: truncate_name(&proc.name, 18),
                    font_family: theme.font.clone(),
                    font_size_px: 10.5 * s,
                    bold: false,
                    color: theme.text,
                }),
            };

            let ratio = process_bar_ratio(proc, sort, max_cpu, max_rss, max_mem);
            let bar_fill = if ratio > 0.0 {
                vec![UiNode {
                    style: Style {
                        size: Size {
                            width: Dimension::percent(ratio.max(0.03)),
                            height: Dimension::percent(1.0),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        bar_color,
                        999.0 * s,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    )),
                    hit_id: None,
                    content: UiContent::Container(Vec::new()),
                }]
            } else {
                Vec::new()
            };

            let usage_bar = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::auto(), height: Dimension::length(6.0 * s) },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    with_alpha(theme.background, 180),
                    999.0 * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(bar_fill),
            };

            let metrics = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::FLEX_END,
                    flex_shrink: 0.0,
                    gap: Size {
                        width: LengthPercentage::length(10.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    text_node(format!("{:4.1}%", proc.cpu_pct), theme, 10.0 * s, false, cpu_color),
                    text_node(
                        format!("{:>6}", format_bytes_mb_gb(proc.rss_bytes)),
                        theme,
                        10.0 * s,
                        false,
                        ram_color,
                    ),
                ]),
            };

            let row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    gap: Size {
                        width: LengthPercentage::length(10.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![name_node, usage_bar, metrics]),
            };
            children.push(row);
        }
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            10.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            telemetry::{MountMetrics, ProcessEntry},
            ui::layout::DrawOp,
        },
    };

    fn sample_snapshot() -> TelemetrySnapshot {
        TelemetrySnapshot {
            cpu_model: "AMD Ryzen 9".to_string(),
            cpu_pct: 42.5,
            ram_pct: 61.0,
            ram_used_gb: 9.8,
            ram_total_gb: 16.0,
            ram_cache_gb: 2.4,
            swap_pct: 5.0,
            temp_c: Some(58.0),
            net_rx_bps: 1024 * 120,
            net_tx_bps: 1024 * 30,
            net_iface: "wlan0".to_string(),
            cpu_history: vec![10.0, 20.0, 35.0, 42.5],
            ram_history: vec![55.0, 58.0, 60.0, 61.0],
            net_history: vec![10.0, 45.0, 120.0, 150.0],
            cpu_freq_ghz: Some(3.85),
            zram_used_gb: 0.4,
            zram_total_gb: 8.0,
            disk_read_mb_s: 12.5,
            disk_write_mb_s: 3.2,
            per_core_pct: vec![20.0, 55.0, 90.0, 12.0],
            load_avg: [0.42, 0.38, 0.31],
            uptime_secs: 6 * 3600 + 14 * 60,
            gpu: Some(GpuMetrics {
                name: "amdgpu".to_string(),
                busy_pct: Some(25.0),
                temp_c: Some(49.0),
                vram_used_mb: Some(1024),
                vram_total_mb: Some(8192),
            }),
            gpu_history: vec![15.0, 20.0, 30.0, 25.0],
            mounts: vec![MountMetrics {
                mount_point: "/".to_string(),
                used_gb: 42.0,
                total_gb: 256.0,
            }],
            top_processes: vec![
                ProcessEntry {
                    pid: 1001,
                    name: "firefox".to_string(),
                    cpu_pct: 18.4,
                    mem_pct: 12.1,
                    rss_bytes: 512 * 1024 * 1024,
                },
                ProcessEntry {
                    pid: 2048,
                    name: "rustc".to_string(),
                    cpu_pct: 12.0,
                    mem_pct: 8.5,
                    rss_bytes: 256 * 1024 * 1024,
                },
            ],
        }
    }

    #[test]
    fn bento_monitor_layouts_kpi_cards_extracts_sparklines_and_hit_tests_sort_buttons() {
        let config = ShellConfig::default();
        let snap = sample_snapshot();
        let mut text = TextEngine::new();
        let mut view = BentoMonitorView::new();

        let phys_w = BENTO_LOGICAL_W as f32;
        let phys_h = BENTO_LOGICAL_H as f32;
        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);

        // Both sparkline rects must be extracted with positive geometry and within bounds.
        assert_eq!(view.sparkline_rects().len(), 2);
        let (cpu_rect, cpu_kind) = view.sparkline_rects()[0];
        let (ram_rect, ram_kind) = view.sparkline_rects()[1];
        assert_eq!(cpu_kind, SparklineKind::Cpu);
        assert_eq!(ram_kind, SparklineKind::Ram);
        assert!(cpu_rect.width > 50.0 && cpu_rect.height > 20.0);
        assert!(ram_rect.width > 50.0 && ram_rect.height > 20.0);
        assert!(ram_rect.x > cpu_rect.x);

        // Sentinel HitIds must be stripped from hit_rects and never returned by hit_test.
        let hit_rects = &view.last_layout().hit_rects;
        assert!(hit_rects
            .iter()
            .all(|hr| hr.id != HIT_SPARKLINE_CPU && hr.id != HIT_SPARKLINE_RAM));
        assert_eq!(
            view.hit_test(cpu_rect.x + cpu_rect.width * 0.5, cpu_rect.y + cpu_rect.height * 0.5),
            None
        );
        assert_eq!(
            view.hit_test(ram_rect.x + ram_rect.width * 0.5, ram_rect.y + ram_rect.height * 0.5),
            None
        );

        // CPU, RAM sort buttons and Pin pill remain as hit-testable rects.
        assert_eq!(hit_rects.len(), 3);
        let pin_btn = hit_rects
            .iter()
            .find(|hr| hr.id == HIT_PIN)
            .expect("Pin rect");
        let cpu_btn = hit_rects
            .iter()
            .find(|hr| hr.id == HIT_SORT_CPU)
            .expect("CPU sort rect");
        let ram_btn = hit_rects
            .iter()
            .find(|hr| hr.id == HIT_SORT_RAM)
            .expect("RAM sort rect");
        assert_eq!(
            view.hit_test(
                pin_btn.rect.x + pin_btn.rect.width * 0.5,
                pin_btn.rect.y + pin_btn.rect.height * 0.5
            ),
            Some(MonitorAction::TogglePin)
        );
        assert_eq!(
            view.hit_test(
                cpu_btn.rect.x + cpu_btn.rect.width * 0.5,
                cpu_btn.rect.y + cpu_btn.rect.height * 0.5
            ),
            Some(MonitorAction::SortCpu)
        );
        assert_eq!(
            view.hit_test(
                ram_btn.rect.x + ram_btn.rect.width * 0.5,
                ram_btn.rect.y + ram_btn.rect.height * 0.5
            ),
            Some(MonitorAction::SortRam)
        );

        // Ensure all DrawOps stay within the surface bounds.
        assert!(view
            .last_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::RoundedRect { .. })));
        assert!(view
            .last_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { .. })));
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0);
                assert!(rect.x + rect.width <= phys_w + 0.5);
                assert!(rect.y + rect.height <= phys_h + 0.5);
            }
        }
    }

    #[test]
    fn bento_monitor_pin_button_cpu_gpu_labels_and_process_bars() {
        let config = ShellConfig::default();
        let mut snap = sample_snapshot();
        snap.top_processes = (0..6)
            .map(|i| ProcessEntry {
                pid: 1000 + i,
                name: format!("worker-proc-{i}"),
                cpu_pct: 40.0 - i as f32 * 5.0,
                mem_pct: 12.0 - i as f32 * 1.5,
                rss_bytes: (1024 - i as u64 * 128) * 1024 * 1024,
            })
            .collect();
        snap.gpu = Some(GpuMetrics {
            name: "Apple M4 GPU".to_string(),
            busy_pct: None,
            temp_c: None,
            vram_used_mb: None,
            vram_total_mb: None,
        });

        let mut text = TextEngine::new();
        let mut view = BentoMonitorView::new();
        assert!(!view.is_pinned());

        let phys_w = BENTO_LOGICAL_W as f32;
        let phys_h = BENTO_LOGICAL_H as f32;
        view.layout(&config, &snap, ProcessSort::Memory, phys_w, phys_h, 1.0, &mut text);

        // Pin pill starts unpinned with accent border.
        let pin_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_PIN)
            .expect("pin rect")
            .rect;
        let unpinned_style = view
            .last_layout()
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style }
                    if (rect.x - pin_rect.x).abs() < 0.5 && (rect.y - pin_rect.y).abs() < 0.5 =>
                {
                    Some(*style)
                }
                _ => None,
            })
            .expect("pin rect draw op");
        assert_eq!(unpinned_style.border_color, config.theme.accent);

        // Setting pinned highlights the Pin pill border and text.
        view.set_pinned(true);
        assert!(view.is_pinned());
        view.layout(&config, &snap, ProcessSort::Memory, phys_w, phys_h, 1.0, &mut text);
        let pin_rect_after = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_PIN)
            .expect("pin rect after")
            .rect;
        let pinned_style = view
            .last_layout()
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style }
                    if (rect.x - pin_rect_after.x).abs() < 0.5
                        && (rect.y - pin_rect_after.y).abs() < 0.5 =>
                {
                    Some(*style)
                }
                _ => None,
            })
            .expect("pinned draw op");
        assert_eq!(pinned_style.border_color, config.theme.highlight);
        assert_eq!(
            view.hit_test(
                pin_rect_after.x + pin_rect_after.width * 0.5,
                pin_rect_after.y + pin_rect_after.height * 0.5
            ),
            Some(MonitorAction::TogglePin)
        );

        // All 6 process rows + headers stay inside BENTO_LOGICAL_H.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0, "negative rect: {rect:?}");
                assert!(rect.x + rect.width <= phys_w + 0.5, "width overflow: {rect:?}");
                assert!(rect.y + rect.height <= phys_h + 0.5, "height overflow: {rect:?}");
            }
        }

        // GPU summary preserves gpu.name when busy_pct is None.
        assert_eq!(format_gpu_summary(snap.gpu.as_ref().unwrap()), "GPU Apple M4 GPU");

        // Process bar ratio normalizes to max visible CPU/RAM.
        assert!(
            (process_bar_ratio(&snap.top_processes[0], ProcessSort::Cpu, 40.0, 1024, 12.0) - 1.0)
                .abs()
                < 1e-4
        );
        assert!(
            (process_bar_ratio(&snap.top_processes[2], ProcessSort::Cpu, 40.0, 1024, 12.0) - 0.75)
                .abs()
                < 1e-4
        );
        let max_rss = snap.top_processes[0].rss_bytes;
        assert!(
            (process_bar_ratio(&snap.top_processes[0], ProcessSort::Memory, 40.0, max_rss, 12.0)
                - 1.0)
                .abs()
                < 1e-4
        );
        assert!(
            (process_bar_ratio(&snap.top_processes[4], ProcessSort::Memory, 40.0, max_rss, 12.0)
                - 0.5)
                .abs()
                < 1e-4
        );
    }

    #[test]
    fn bento_monitor_motion_float_open_close_transforms_sparklines_and_settles() {
        let mut config = ShellConfig::default();
        let snap = sample_snapshot();
        let mut text = TextEngine::new();
        let mut view = BentoMonitorView::new();
        let phys_w = BENTO_LOGICAL_W as f32;
        let phys_h = BENTO_LOGICAL_H as f32;

        // Default constructed view starts settled at full opacity so standalone layout works.
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);
        let settled_cpu_spark = view.sparkline_rects()[0].0;

        // Open animation in Smooth mode starts at 0.0 and transforms sparkline_rects + opacity.
        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());

        config.bar.position = BarPosition::Bottom;
        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);
        let bottom_start_spark = view.sparkline_rects()[0].0;
        assert!(bottom_start_spark.width < settled_cpu_spark.width);
        assert!(bottom_start_spark.y > settled_cpu_spark.y);
        match &view.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => assert_eq!(style.fill.a, 0),
            other => panic!("expected root RoundedRect, got {other:?}"),
        }

        // Top bar slides from negative Y instead of positive Y.
        config.bar.position = BarPosition::Top;
        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);
        let top_start_spark = view.sparkline_rects()[0].0;
        assert!(top_start_spark.y < bottom_start_spark.y);

        // Settle open transition after 180ms.
        assert!(view.step_animations(t0 + Duration::from_millis(90)));
        assert!(view.open_progress() > 0.0 && view.open_progress() < 1.0);
        assert!(view.step_animations(t0 + Duration::from_millis(180)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        // Close transition settles after 130ms and marks is_fully_closed().
        let t1 = t0 + Duration::from_millis(250);
        view.set_open(false, AnimationStyle::Smooth, t1);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());
        assert!(view.step_animations(t1 + Duration::from_millis(65)));
        assert!(view.open_progress() > 0.0 && view.open_progress() < 1.0);

        // Mid-close reversal back to open.
        view.set_open(true, AnimationStyle::Smooth, t1 + Duration::from_millis(65));
        assert!(view.has_active_animations());
        assert!(view.step_animations(t1 + Duration::from_millis(245)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.is_fully_closed());

        // Full close in Spring mode also converges to is_fully_closed().
        let mut now = t1 + Duration::from_millis(300);
        view.set_open(false, AnimationStyle::Spring, now);
        assert!(view.has_active_animations());
        for _ in 0..180 {
            now += Duration::from_millis(16);
            view.step_animations(now);
            if !view.has_active_animations() {
                break;
            }
        }
        assert!(view.is_fully_closed());
        assert_eq!(view.open_progress(), 0.0);
    }
}
