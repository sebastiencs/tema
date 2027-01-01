use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    resource_health::{ResourceAlertSummary, ResourceHealthSnapshot, ResourceSeverity},
    telemetry::{
        format_bytes_mb_gb, format_rate_bps, format_uptime, ProcessEntry, ProcessSort,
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
    OpenSystemMonitor,
    OpenSystemMonitorSorted(ProcessSort),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SparklineKind {
    Cpu,
    Gpu,
    Net,
}

pub const BENTO_LOGICAL_W: u32 = 580;
pub const BENTO_LOGICAL_H: u32 = 450;
pub const BENTO_ALERT_EXTRA_H: u32 = 82;

const WARN_AMBER: Rgba = Rgba::rgb(0xF0, 0xB4, 0x4C);

pub fn bento_logical_height(has_alert: bool) -> u32 {
    if has_alert {
        BENTO_LOGICAL_H + BENTO_ALERT_EXTRA_H
    } else {
        BENTO_LOGICAL_H
    }
}

const HIT_SORT_CPU: HitId = HitId(1);
const HIT_SORT_RAM: HitId = HitId(2);
const HIT_PIN: HitId = HitId(3);
const HIT_OPEN_MONITOR: HitId = HitId(4);
const HIT_ALERT_OPEN_SORTED: HitId = HitId(5);
const HIT_SPARKLINE_CPU: HitId = HitId(u64::MAX - 1);
const HIT_SPARKLINE_GPU: HitId = HitId(u64::MAX - 2);
const HIT_SPARKLINE_NET: HitId = HitId(u64::MAX - 3);

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);
const MAX_CORE_BARS: usize = 32;
const MAX_PROCESS_ROWS: usize = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MonitorLayoutCacheKey(u64);

impl MonitorLayoutCacheKey {
    #[allow(clippy::too_many_arguments)]
    fn compute(
        config: &ShellConfig,
        snap: &TelemetrySnapshot,
        resource_health: &ResourceHealthSnapshot,
        sort: ProcessSort,
        pinned: bool,
        w: f32,
        h: f32,
        s: f32,
        atlas_generation: u64,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        atlas_generation.hash(&mut hasher);
        w.to_bits().hash(&mut hasher);
        h.to_bits().hash(&mut hasher);
        s.to_bits().hash(&mut hasher);
        pinned.hash(&mut hasher);
        resource_health.hash(&mut hasher);
        match sort {
            ProcessSort::Cpu => 0u8.hash(&mut hasher),
            ProcessSort::Memory => 1u8.hash(&mut hasher),
        }

        let theme = &config.theme;
        theme.font.hash(&mut hasher);
        for color in [
            theme.background,
            theme.surface,
            theme.accent,
            theme.text,
            theme.secondary_text,
            theme.muted,
            theme.highlight,
            theme.danger,
            theme.success,
        ] {
            [color.r, color.g, color.b, color.a].hash(&mut hasher);
        }

        snap.cpu_model.hash(&mut hasher);
        snap.cpu_pct.to_bits().hash(&mut hasher);
        snap.ram_pct.to_bits().hash(&mut hasher);
        snap.ram_used_gb.to_bits().hash(&mut hasher);
        snap.ram_total_gb.to_bits().hash(&mut hasher);
        snap.ram_cache_gb.to_bits().hash(&mut hasher);
        snap.temp_c.map(f32::to_bits).hash(&mut hasher);
        snap.net_rx_bps.hash(&mut hasher);
        snap.net_tx_bps.hash(&mut hasher);
        snap.net_iface.hash(&mut hasher);
        snap.cpu_freq_ghz.map(f32::to_bits).hash(&mut hasher);
        snap.zram_used_gb.to_bits().hash(&mut hasher);
        snap.zram_total_gb.to_bits().hash(&mut hasher);
        snap.disk_read_mb_s.to_bits().hash(&mut hasher);
        snap.disk_write_mb_s.to_bits().hash(&mut hasher);

        snap.per_core_pct.len().hash(&mut hasher);
        for &pct in &snap.per_core_pct {
            pct.to_bits().hash(&mut hasher);
        }

        for v in snap.load_avg {
            v.to_bits().hash(&mut hasher);
        }
        snap.uptime_secs.hash(&mut hasher);

        match &snap.gpu {
            None => 0u8.hash(&mut hasher),
            Some(gpu) => {
                1u8.hash(&mut hasher);
                gpu.name.hash(&mut hasher);
                gpu.busy_pct.map(f32::to_bits).hash(&mut hasher);
                gpu.temp_c.map(f32::to_bits).hash(&mut hasher);
                gpu.vram_used_mb.hash(&mut hasher);
                gpu.vram_total_mb.hash(&mut hasher);
            }
        }

        snap.mounts.len().hash(&mut hasher);
        for mount in &snap.mounts {
            mount.mount_point.hash(&mut hasher);
            mount.used_gb.to_bits().hash(&mut hasher);
            mount.total_gb.to_bits().hash(&mut hasher);
        }

        snap.top_processes.len().hash(&mut hasher);
        for proc in &snap.top_processes {
            proc.pid.hash(&mut hasher);
            proc.name.hash(&mut hasher);
            proc.cpu_pct.to_bits().hash(&mut hasher);
            proc.mem_pct.to_bits().hash(&mut hasher);
            proc.rss_bytes.hash(&mut hasher);
        }

        Self(hasher.finish())
    }
}

/// Bento Telemetry Dashboard view laid out with `taffy` and rendered with GLES3 sparklines.
pub struct BentoMonitorView {
    opened: bool,
    open_anim: MotionFloat,
    pinned: bool,
    resource_health: ResourceHealthSnapshot,
    last_alert_sort_target: Option<ProcessSort>,
    last_layout: LayoutOutput,
    sparkline_rects: Vec<(RectF, SparklineKind)>,
    cache_key: Option<MonitorLayoutCacheKey>,
    base_layout: LayoutOutput,
    #[cfg(test)]
    layout_recompute_count: usize,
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
            resource_health: ResourceHealthSnapshot::default(),
            last_alert_sort_target: None,
            last_layout: LayoutOutput::default(),
            sparkline_rects: Vec::new(),
            cache_key: None,
            base_layout: LayoutOutput::default(),
            #[cfg(test)]
            layout_recompute_count: 0,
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

    /// Update the live [`ResourceHealthSnapshot`] rendered by the Popup 2 alert card and hero readouts.
    pub fn set_resource_health(&mut self, health: ResourceHealthSnapshot) {
        self.resource_health = health;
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

    /// Build the 2 + 3 + 1 Bento Telemetry Dashboard layout for `(phys_w, phys_h)` at `scale`.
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
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let key = MonitorLayoutCacheKey::compute(
            config,
            snap,
            &self.resource_health,
            sort,
            self.pinned,
            w,
            h,
            s,
            text.atlas().generation(),
        );
        if self.cache_key != Some(key) {
            let theme = &config.theme;
            let pad = 12.0 * s;
            let gap = 8.0 * s;
            let border_w = (1.0 * s).max(1.0);

            let header = build_header(theme, snap, self.pinned, s, border_w);
            let alert_card = self
                .resource_health
                .active_alert
                .as_ref()
                .map(|alert| build_alert_card(theme, snap, alert, s, border_w));
            self.last_alert_sort_target = self
                .resource_health
                .active_alert
                .as_ref()
                .map(|a| a.sort_target);
            let hero_row = build_hero_row(theme, snap, &self.resource_health, s, border_w);
            let middle_row = build_middle_row(theme, snap, &self.resource_health, s, border_w);
            let processes_panel = build_processes_panel(theme, snap, sort, s, border_w);

            let mut root_children = Vec::with_capacity(5);
            root_children.push(header);
            if let Some(card) = alert_card {
                root_children.push(card);
            }
            root_children.push(hero_row);
            root_children.push(middle_row);
            root_children.push(processes_panel);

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
                content: UiContent::Container(root_children),
            };

            self.base_layout = compute_layout(&root, w, h, text);
            let post_key = MonitorLayoutCacheKey::compute(
                config,
                snap,
                &self.resource_health,
                sort,
                self.pinned,
                w,
                h,
                s,
                text.atlas().generation(),
            );
            self.cache_key = Some(post_key);
            #[cfg(test)]
            {
                self.layout_recompute_count += 1;
            }
        }

        self.last_layout = self.base_layout.clone();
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
            } else if hr.id == HIT_SPARKLINE_GPU {
                self.sparkline_rects.push((hr.rect, SparklineKind::Gpu));
                false
            } else if hr.id == HIT_SPARKLINE_NET {
                self.sparkline_rects.push((hr.rect, SparklineKind::Net));
                false
            } else {
                true
            }
        });
    }

    /// Recompute layout, paint UI nodes, and draw GPU sparklines for CPU, GPU, and Network histories.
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
        let grid_style = rounded_style(
            fade_rgba(with_alpha(config.theme.accent, 90), opacity),
            0.0,
            0.0,
            Rgba::new(0, 0, 0, 0),
        );
        let grid_h = (1.0 * scale.max(0.5)).clamp(1.0, 2.0);

        for &(rect, kind) in &self.sparkline_rects {
            match kind {
                SparklineKind::Cpu => {
                    draw_sparkline_gridlines(renderer, rect, grid_h, grid_style);
                    let base = config.theme.highlight;
                    renderer.draw_sparkline(
                        rect,
                        &snap.cpu_history,
                        100.0,
                        fade_rgba(base, opacity),
                        fade_rgba(with_alpha(base, 0x90), opacity),
                        fade_rgba(with_alpha(base, 0x10), opacity),
                    );
                }
                SparklineKind::Gpu => {
                    draw_sparkline_gridlines(renderer, rect, grid_h, grid_style);
                    let base = config.theme.success;
                    renderer.draw_sparkline(
                        rect,
                        &snap.gpu_history,
                        100.0,
                        fade_rgba(base, opacity),
                        fade_rgba(with_alpha(base, 0x90), opacity),
                        fade_rgba(with_alpha(base, 0x10), opacity),
                    );
                }
                SparklineKind::Net => {
                    let net_max = snap.net_history.iter().copied().fold(10.0_f32, f32::max);
                    let base = config.theme.success;
                    renderer.draw_sparkline(
                        rect,
                        &snap.net_history,
                        net_max,
                        fade_rgba(base, opacity),
                        fade_rgba(with_alpha(base, 0x90), opacity),
                        fade_rgba(with_alpha(base, 0x10), opacity),
                    );
                }
            }
        }
    }

    /// Hit-test interactive controls at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<MonitorAction> {
        match self.last_layout.hit_test(phys_x, phys_y) {
            Some(HIT_SORT_CPU) => Some(MonitorAction::SortCpu),
            Some(HIT_SORT_RAM) => Some(MonitorAction::SortRam),
            Some(HIT_PIN) => Some(MonitorAction::TogglePin),
            Some(HIT_OPEN_MONITOR) => Some(MonitorAction::OpenSystemMonitor),
            Some(HIT_ALERT_OPEN_SORTED) => {
                let sort = self
                    .last_alert_sort_target
                    .or_else(|| {
                        self.resource_health
                            .active_alert
                            .as_ref()
                            .map(|a| a.sort_target)
                    })
                    .unwrap_or(ProcessSort::Cpu);
                Some(MonitorAction::OpenSystemMonitorSorted(sort))
            }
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

fn draw_sparkline_gridlines(
    renderer: &mut GlesRenderer,
    rect: RectF,
    line_h: f32,
    style: RoundedRectStyle,
) {
    if rect.width <= 0.0 || rect.height <= line_h * 4.0 {
        return;
    }
    for frac in [1.0_f32 / 3.0, 2.0_f32 / 3.0] {
        let y = rect.y + rect.height * frac;
        renderer
            .draw_rounded_rect(RectF { x: rect.x, y, width: rect.width, height: line_h }, style);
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

fn space_between_row(children: Vec<UiNode>) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn sparkline_plot_box(theme: &ThemeConfig, sentinel_id: HitId, radius: f32) -> UiNode {
    UiNode {
        style: Style {
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            with_alpha(theme.background, 140),
            radius,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(sentinel_id),
        content: UiContent::Container(Vec::new()),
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

fn build_header_pill_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let fill = if active { with_alpha(theme.highlight, 45) } else { theme.surface };
    let border = if active { theme.highlight } else { theme.accent };
    let text_color = if active { theme.highlight } else { theme.secondary_text };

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
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, theme, 10.0 * s, active, text_color)]),
    }
}

fn build_pin_button(theme: &ThemeConfig, pinned: bool, s: f32, border_w: f32) -> UiNode {
    let label = if pinned { "Pinned" } else { "Pin" };
    build_header_pill_button(theme, label, pinned, HIT_PIN, s, border_w)
}

fn build_open_monitor_button(theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
    build_header_pill_button(theme, "Open", false, HIT_OPEN_MONITOR, s, border_w)
}

fn build_header(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    pinned: bool,
    s: f32,
    border_w: f32,
) -> UiNode {
    let dot = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(7.0 * s),
                height: Dimension::length(7.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.success,
            999.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let left_group = UiNode {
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
            dot,
            text_node("System Monitor", theme, 13.0 * s, true, theme.text),
            build_pin_button(theme, pinned, s, border_w),
            build_open_monitor_button(theme, s, border_w),
        ]),
    };

    let meta = format!(
        "load {:.2} {:.2} {:.2}  ·  up {}",
        snap.load_avg[0],
        snap.load_avg[1],
        snap.load_avg[2],
        format_uptime(snap.uptime_secs)
    );

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(26.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            left_group,
            text_node(meta, theme, 10.5 * s, false, theme.muted),
        ]),
    }
}

fn severity_text_color(severity: ResourceSeverity, normal: Rgba, danger: Rgba) -> Rgba {
    match severity {
        ResourceSeverity::Normal => normal,
        ResourceSeverity::Warning => WARN_AMBER,
        ResourceSeverity::Critical => danger,
    }
}

fn build_alert_card(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    alert: &ResourceAlertSummary,
    s: f32,
    border_w: f32,
) -> UiNode {
    let severity_color = match alert.severity {
        ResourceSeverity::Critical => theme.danger,
        ResourceSeverity::Warning | ResourceSeverity::Normal => WARN_AMBER,
    };
    let badge_label = match alert.severity {
        ResourceSeverity::Critical => "CRITICAL",
        ResourceSeverity::Warning | ResourceSeverity::Normal => "WARNING",
    };

    let badge_node = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(7.0 * s),
                right: LengthPercentage::length(7.0 * s),
                top: LengthPercentage::length(2.0 * s),
                bottom: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            with_alpha(severity_color, 38),
            999.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            badge_label,
            theme,
            9.5 * s,
            true,
            severity_color,
        )]),
    };

    let row1 = space_between_row(vec![
        text_node(format!("\u{f0026}  {}", alert.title), theme, 11.5 * s, true, severity_color),
        badge_node,
    ]);

    let row2 = text_node(&alert.detail, theme, 10.0 * s, false, theme.secondary_text);

    let top_label = match alert.sort_target {
        ProcessSort::Cpu => snap
            .top_processes
            .iter()
            .max_by(|a, b| a.cpu_pct.total_cmp(&b.cpu_pct))
            .map(|p| format!("Top: {} ({:.0}% CPU)", truncate_name(&p.name, 20), p.cpu_pct)),
        ProcessSort::Memory => snap
            .top_processes
            .iter()
            .max_by_key(|p| p.rss_bytes)
            .map(|p| {
                format!("Top: {} ({})", truncate_name(&p.name, 20), format_bytes_mb_gb(p.rss_bytes))
            }),
    }
    .unwrap_or_else(|| "—".to_string());

    let btn_label = match alert.sort_target {
        ProcessSort::Cpu => "Sort by CPU →",
        ProcessSort::Memory => "Sort by Memory →",
    };

    let sort_btn = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::length(2.5 * s),
                bottom: LengthPercentage::length(2.5 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            with_alpha(severity_color, 32),
            999.0 * s,
            border_w,
            severity_color,
        )),
        hit_id: Some(HIT_ALERT_OPEN_SORTED),
        content: UiContent::Container(vec![text_node(btn_label, theme, 9.5 * s, true, theme.text)]),
    };

    let row3 = space_between_row(vec![
        text_node(top_label, theme, 10.0 * s, false, theme.muted),
        sort_btn,
    ]);

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::SPACE_BETWEEN,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(74.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(6.0 * s),
                bottom: LengthPercentage::length(6.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            with_alpha(severity_color, 26),
            10.0 * s,
            border_w,
            with_alpha(severity_color, 170),
        )),
        hit_id: None,
        content: UiContent::Container(vec![row1, row2, row3]),
    }
}

fn build_hero_row(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    health: &ResourceHealthSnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(128.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_cpu_card(theme, snap, health, s, border_w),
            build_gpu_card(theme, snap, s, border_w),
        ]),
    }
}

fn build_cpu_card(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    health: &ResourceHealthSnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    let cpu_model = snap.cpu_model.trim();
    let title = if cpu_model.is_empty() || cpu_model == "CPU" {
        "CPU".to_string()
    } else {
        format!("CPU  ·  {}", truncate_name(&cpu_model.to_uppercase(), 20))
    };
    let threads_label = format!("{}t", snap.per_core_pct.len());
    let meta_row = space_between_row(vec![
        text_node(title, theme, 10.0 * s, false, theme.muted),
        text_node(threads_label, theme, 10.0 * s, false, theme.muted),
    ]);

    let cpu_color = severity_text_color(health.cpu, theme.text, theme.danger);
    let mut hero_items =
        vec![text_node(format!("{:.0}%", snap.cpu_pct), theme, 20.0 * s, true, cpu_color)];
    if let Some(freq) = snap.cpu_freq_ghz {
        hero_items.push(text_node(
            format!("{freq:.2} GHz"),
            theme,
            11.0 * s,
            false,
            theme.highlight,
        ));
    }
    if let Some(temp) = snap.temp_c {
        let temp_color = severity_text_color(health.thermal, theme.success, theme.danger);
        hero_items.push(text_node(format!("{temp:.0}°C"), theme, 11.0 * s, false, temp_color));
    }

    let hero_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::FLEX_END,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(hero_items),
    };

    let plot = sparkline_plot_box(theme, HIT_SPARKLINE_CPU, 6.0 * s);

    let strip_h = 3.5 * s;
    let core_bars = if snap.per_core_pct.is_empty() {
        vec![UiNode {
            style: Style {
                flex_grow: 1.0,
                size: Size { width: Dimension::auto(), height: Dimension::length(strip_h) },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                with_alpha(theme.background, 180),
                999.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        }]
    } else {
        snap.per_core_pct
            .iter()
            .take(MAX_CORE_BARS)
            .map(|&pct| {
                let clamped = pct.clamp(0.0, 100.0);
                let fill = if clamped > 0.0 {
                    vec![UiNode {
                        style: Style {
                            size: Size {
                                width: Dimension::percent((clamped / 100.0).max(0.08)),
                                height: Dimension::percent(1.0),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::RoundedRect(rounded_style(
                            load_color(theme, clamped),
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
                UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        size: Size { width: Dimension::auto(), height: Dimension::length(strip_h) },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        with_alpha(theme.background, 180),
                        999.0 * s,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    )),
                    hit_id: None,
                    content: UiContent::Container(fill),
                }
            })
            .collect()
    };

    let cores_strip = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(strip_h),
            },
            gap: Size {
                width: LengthPercentage::length(2.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(core_bars),
    };

    hero_card_shell(theme, s, border_w, vec![meta_row, hero_row, plot, cores_strip])
}

fn build_gpu_card(theme: &ThemeConfig, snap: &TelemetrySnapshot, s: f32, border_w: f32) -> UiNode {
    let title = match snap
        .gpu
        .as_ref()
        .map(|g| g.name.trim())
        .filter(|n| !n.is_empty())
    {
        Some(name) => format!("GPU  ·  {}", truncate_name(&name.to_uppercase(), 22)),
        None => "GPU".to_string(),
    };
    let meta_row = space_between_row(vec![text_node(title, theme, 10.0 * s, false, theme.muted)]);

    let busy = snap.gpu.as_ref().and_then(|g| g.busy_pct).unwrap_or(0.0);
    let mut hero_items = vec![text_node(format!("{busy:.0}%"), theme, 20.0 * s, true, theme.text)];
    if let Some(temp) = snap.gpu.as_ref().and_then(|g| g.temp_c) {
        hero_items.push(text_node(format!("{temp:.0}°C"), theme, 11.0 * s, false, theme.success));
    }

    let hero_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::FLEX_END,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(hero_items),
    };

    let plot = sparkline_plot_box(theme, HIT_SPARKLINE_GPU, 6.0 * s);

    let (vram_label, vram_ratio) = match snap
        .gpu
        .as_ref()
        .and_then(|g| g.vram_used_mb.zip(g.vram_total_mb))
    {
        Some((used, total)) => {
            let ratio = if total > 0 { (used as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
            (format!("{used}/{total} MB"), ratio)
        }
        None => ("--".to_string(), 0.0),
    };

    let vram_row = space_between_row(vec![
        text_node("VRAM", theme, 9.5 * s, false, theme.muted),
        text_node(vram_label, theme, 9.5 * s, false, theme.secondary_text),
    ]);

    let vram_bar_fill = if vram_ratio > 0.0 {
        vec![UiNode {
            style: Style {
                size: Size {
                    width: Dimension::percent(vram_ratio.max(0.02)),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.success,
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

    let vram_bar = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(3.5 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            with_alpha(theme.background, 180),
            999.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(vram_bar_fill),
    };

    let vram_strip = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.5 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![vram_row, vram_bar]),
    };

    hero_card_shell(theme, s, border_w, vec![meta_row, hero_row, plot, vram_strip])
}

fn hero_card_shell(theme: &ThemeConfig, s: f32, border_w: f32, children: Vec<UiNode>) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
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
        content: UiContent::Container(children),
    }
}

fn build_middle_row(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    health: &ResourceHealthSnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(86.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_memory_card(theme, snap, health, s, border_w),
            build_nvme_card(theme, snap, s, border_w),
            build_network_card(theme, snap, s, border_w),
        ]),
    }
}

fn middle_card_shell(
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    gap_y: f32,
    children: Vec<UiNode>,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::SPACE_BETWEEN,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(gap_y),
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

fn build_memory_card(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    health: &ResourceHealthSnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    let ram_color = severity_text_color(health.memory, theme.text, theme.danger);
    let top_row = space_between_row(vec![
        text_node("MEMORY", theme, 9.5 * s, false, theme.muted),
        text_node(format!("{:.0}%", snap.ram_pct), theme, 12.0 * s, true, ram_color),
    ]);

    let main_stat = text_node(
        format!("{:.1} / {:.1} GB", snap.ram_used_gb, snap.ram_total_gb),
        theme,
        12.0 * s,
        true,
        theme.text,
    );

    let (used_ratio, cache_ratio) = if snap.ram_total_gb > 0.0 {
        let used = (snap.ram_used_gb / snap.ram_total_gb).clamp(0.0, 1.0);
        let cache = (snap.ram_cache_gb / snap.ram_total_gb).clamp(0.0, (1.0 - used).max(0.0));
        (used, cache)
    } else {
        ((snap.ram_pct / 100.0).clamp(0.0, 1.0), 0.0)
    };

    let mut segments = Vec::new();
    if used_ratio > 0.0 {
        segments.push(UiNode {
            style: Style {
                size: Size {
                    width: Dimension::percent(used_ratio),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.highlight,
                999.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
    }
    if cache_ratio > 0.0 {
        segments.push(UiNode {
            style: Style {
                size: Size {
                    width: Dimension::percent(cache_ratio),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.accent,
                999.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
    }

    let seg_bar = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            with_alpha(theme.background, 180),
            999.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(segments),
    };

    let footer_row = space_between_row(vec![
        text_node(format!("cache {:.1}G", snap.ram_cache_gb), theme, 9.5 * s, false, theme.muted),
        text_node(
            format!("zram {:.1}/{:.0}G", snap.zram_used_gb, snap.zram_total_gb),
            theme,
            9.5 * s,
            false,
            theme.muted,
        ),
    ]);

    middle_card_shell(theme, s, border_w, 3.0 * s, vec![top_row, main_stat, seg_bar, footer_row])
}

fn build_nvme_card(theme: &ThemeConfig, snap: &TelemetrySnapshot, s: f32, border_w: f32) -> UiNode {
    let top_row = space_between_row(vec![
        text_node("NVME I/O", theme, 9.5 * s, false, theme.muted),
        text_node(
            format!("R {:.1}  W {:.1}", snap.disk_read_mb_s, snap.disk_write_mb_s),
            theme,
            10.0 * s,
            false,
            theme.highlight,
        ),
    ]);

    let root_mount = snap
        .mounts
        .iter()
        .find(|m| m.mount_point == "/")
        .or_else(|| snap.mounts.first());

    let (mount_label, pct_label, mount_ratio) = match root_mount {
        Some(m) => {
            let ratio =
                if m.total_gb > 0.0 { (m.used_gb / m.total_gb).clamp(0.0, 1.0) } else { 0.0 };
            (
                format!("{} ({:.1}/{:.0}G)", m.mount_point, m.used_gb, m.total_gb),
                format!("{:.0}%", ratio * 100.0),
                ratio,
            )
        }
        None => ("/ (--/--G)".to_string(), "--".to_string(), 0.0),
    };

    let mount_row = space_between_row(vec![
        text_node(mount_label, theme, 10.0 * s, false, theme.secondary_text),
        text_node(pct_label, theme, 10.0 * s, true, theme.text),
    ]);

    let bar_fill = if mount_ratio > 0.0 {
        vec![UiNode {
            style: Style {
                size: Size {
                    width: Dimension::percent(mount_ratio.max(0.02)),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.highlight,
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
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(4.0 * s),
            },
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

    let mount_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![mount_row, usage_bar]),
    };

    middle_card_shell(theme, s, border_w, 4.0 * s, vec![top_row, mount_group])
}

fn build_network_card(
    theme: &ThemeConfig,
    snap: &TelemetrySnapshot,
    s: f32,
    border_w: f32,
) -> UiNode {
    let iface = if snap.net_iface.trim().is_empty() {
        "—".to_string()
    } else {
        truncate_name(snap.net_iface.trim(), 12)
    };
    let top_row = space_between_row(vec![
        text_node("NETWORK", theme, 9.5 * s, false, theme.muted),
        text_node(iface, theme, 9.5 * s, false, theme.muted),
    ]);

    let rates_row = space_between_row(vec![
        text_node(
            format!("↓ {}", format_rate_bps(snap.net_rx_bps)),
            theme,
            9.5 * s,
            false,
            theme.highlight,
        ),
        text_node(
            format!("↑ {}", format_rate_bps(snap.net_tx_bps)),
            theme,
            9.5 * s,
            false,
            theme.success,
        ),
    ]);

    let plot = sparkline_plot_box(theme, HIT_SPARKLINE_NET, 5.0 * s);

    middle_card_shell(theme, s, border_w, 4.0 * s, vec![top_row, rates_row, plot])
}

fn build_sort_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let fill = if active { with_alpha(theme.highlight, 45) } else { theme.background };
    let border = if active { theme.highlight } else { theme.accent };
    let text_color = if active { theme.highlight } else { theme.muted };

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
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, theme, 9.5 * s, active, text_color)]),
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

    let header = space_between_row(vec![
        text_node("TOP PROCESSES", theme, 10.0 * s, false, theme.muted),
        sort_buttons,
    ]);

    let mut children = Vec::with_capacity(1 + MAX_PROCESS_ROWS);
    children.push(header);

    let visible: Vec<&ProcessEntry> = snap.top_processes.iter().take(MAX_PROCESS_ROWS).collect();
    if visible.is_empty() {
        children.push(text_node("No process samples yet", theme, 10.5 * s, false, theme.muted));
    } else {
        let max_cpu = visible.iter().map(|p| p.cpu_pct).fold(0.0_f32, f32::max);
        let max_rss = visible.iter().map(|p| p.rss_bytes).max().unwrap_or(0);
        let max_mem = visible.iter().map(|p| p.mem_pct).fold(0.0_f32, f32::max);

        for proc in visible {
            let name_node = UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::length(130.0 * s),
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
            let mut track_items = Vec::with_capacity(2);
            if ratio > 0.0 {
                track_items.push(UiNode {
                    style: Style {
                        flex_shrink: 1.0,
                        size: Size {
                            width: Dimension::percent(ratio),
                            height: Dimension::percent(1.0),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        with_alpha(theme.highlight, 110),
                        999.0 * s,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    )),
                    hit_id: None,
                    content: UiContent::Container(Vec::new()),
                });
            }
            track_items.push(UiNode {
                style: Style {
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(4.0 * s),
                        height: Dimension::length(4.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.highlight,
                    999.0 * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            });

            let usage_bar = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::auto(), height: Dimension::length(3.0 * s) },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.background,
                    999.0 * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(track_items),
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
                    text_node(
                        format!("{:4.1}%", proc.cpu_pct),
                        theme,
                        10.0 * s,
                        false,
                        theme.highlight,
                    ),
                    text_node(
                        format!("{:>7}", format_bytes_mb_gb(proc.rss_bytes)),
                        theme,
                        10.0 * s,
                        false,
                        theme.secondary_text,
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
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
            },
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
        content: UiContent::Container(children),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            telemetry::{GpuMetrics, MountMetrics, ProcessEntry, PsiMetrics},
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
            psi: PsiMetrics::default(),
            temp_crit_c: None,
            hw_thermal_throttling: false,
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
    fn bento_monitor_layouts_231_cards_extracts_sparklines_and_hit_tests_controls() {
        assert_eq!(BENTO_LOGICAL_W, 580);
        assert_eq!(BENTO_LOGICAL_H, 450);

        let config = ShellConfig::default();
        let snap = sample_snapshot();
        let mut text = TextEngine::new();
        let mut view = BentoMonitorView::new();

        let phys_w = BENTO_LOGICAL_W as f32;
        let phys_h = BENTO_LOGICAL_H as f32;
        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);

        // CPU, GPU, and Network sparkline rects must be extracted with positive geometry.
        assert_eq!(view.sparkline_rects().len(), 3);
        let (cpu_rect, cpu_kind) = view.sparkline_rects()[0];
        let (gpu_rect, gpu_kind) = view.sparkline_rects()[1];
        let (net_rect, net_kind) = view.sparkline_rects()[2];
        assert_eq!(cpu_kind, SparklineKind::Cpu);
        assert_eq!(gpu_kind, SparklineKind::Gpu);
        assert_eq!(net_kind, SparklineKind::Net);
        assert!(cpu_rect.width > 100.0 && cpu_rect.height > 20.0);
        assert!(gpu_rect.width > 100.0 && gpu_rect.height > 20.0);
        assert!(net_rect.width > 80.0 && net_rect.height > 15.0);
        assert!(gpu_rect.x > cpu_rect.x);
        assert!(net_rect.y > cpu_rect.y + cpu_rect.height);

        // Sentinel HitIds must be stripped from hit_rects and never returned by hit_test.
        let hit_rects = &view.last_layout().hit_rects;
        assert!(hit_rects.iter().all(|hr| {
            hr.id != HIT_SPARKLINE_CPU && hr.id != HIT_SPARKLINE_GPU && hr.id != HIT_SPARKLINE_NET
        }));
        for (rect, _) in view.sparkline_rects() {
            assert_eq!(view.hit_test(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5), None);
        }

        // Pin pill, Open pill, and CPU/RAM sort buttons remain hit-testable rects.
        assert_eq!(hit_rects.len(), 4);
        let pin_btn = hit_rects
            .iter()
            .find(|hr| hr.id == HIT_PIN)
            .expect("Pin rect");
        let open_btn = hit_rects
            .iter()
            .find(|hr| hr.id == HIT_OPEN_MONITOR)
            .expect("Open monitor rect");
        let cpu_btn = hit_rects
            .iter()
            .find(|hr| hr.id == HIT_SORT_CPU)
            .expect("CPU sort rect");
        let ram_btn = hit_rects
            .iter()
            .find(|hr| hr.id == HIT_SORT_RAM)
            .expect("RAM sort rect");
        assert!(pin_btn.rect.x < phys_w * 0.5);
        assert!(open_btn.rect.x > pin_btn.rect.x);
        assert_eq!(
            view.hit_test(
                pin_btn.rect.x + pin_btn.rect.width * 0.5,
                pin_btn.rect.y + pin_btn.rect.height * 0.5
            ),
            Some(MonitorAction::TogglePin)
        );
        assert_eq!(
            view.hit_test(
                open_btn.rect.x + open_btn.rect.width * 0.5,
                open_btn.rect.y + open_btn.rect.height * 0.5
            ),
            Some(MonitorAction::OpenSystemMonitor)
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
    fn bento_monitor_pin_button_5_process_rows_and_no_overflow() {
        let config = ShellConfig::default();
        let mut snap = sample_snapshot();
        snap.per_core_pct = vec![15.0; 16];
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
            name: "APPLE M4 GPU".to_string(),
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

        // At most 5 process rows are shown even when 6 are provided.
        let dot_count = view
            .last_layout()
            .draw_ops
            .iter()
            .filter(|op| match op {
                DrawOp::RoundedRect { rect, style } => {
                    (rect.width - 4.0).abs() < 0.5
                        && (rect.height - 4.0).abs() < 0.5
                        && style.fill == config.theme.highlight
                }
                _ => false,
            })
            .count();
        assert_eq!(dot_count, 5);

        // All RoundedRects (including 5 process rows and 16 per-core mini-bars) stay inside BENTO_LOGICAL_W x BENTO_LOGICAL_H.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0, "negative rect: {rect:?}");
                assert!(rect.x + rect.width <= phys_w + 0.5, "width overflow: {rect:?}");
                assert!(rect.y + rect.height <= phys_h + 0.5, "height overflow: {rect:?}");
            }
        }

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

    #[test]
    fn monitor_reuses_cached_base_layout_across_open_animation_frames() {
        let config = ShellConfig::default();
        let mut snap = sample_snapshot();
        let mut text = TextEngine::new();
        let mut view = BentoMonitorView::new();
        let phys_w = BENTO_LOGICAL_W as f32;
        let phys_h = BENTO_LOGICAL_H as f32;

        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        for dt_ms in [0u64, 45, 90, 180] {
            view.step_animations(t0 + Duration::from_millis(dt_ms));
            view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);
            assert_eq!(view.sparkline_rects().len(), 3);
        }
        assert_eq!(view.layout_recompute_count, 1);

        snap.cpu_pct = 75.0;
        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 2);

        view.layout(&config, &snap, ProcessSort::Memory, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 3);

        view.set_pinned(true);
        view.layout(&config, &snap, ProcessSort::Memory, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 4);
    }

    #[test]
    fn bento_header_open_monitor_button_emits_action() {
        let config = ShellConfig::default();
        let snap = sample_snapshot();
        let mut text = TextEngine::new();
        let mut view = BentoMonitorView::new();

        let phys_w = BENTO_LOGICAL_W as f32;
        let phys_h = BENTO_LOGICAL_H as f32;
        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);

        let open_btn = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_OPEN_MONITOR)
            .expect("Open monitor button rect");
        let pin_btn = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_PIN)
            .expect("Pin button rect");

        assert!(open_btn.rect.width > 0.0 && open_btn.rect.height > 0.0);
        assert!(open_btn.rect.x >= pin_btn.rect.x + pin_btn.rect.width);
        assert!(open_btn.rect.x + open_btn.rect.width <= phys_w);
        assert_eq!(
            view.hit_test(
                open_btn.rect.x + open_btn.rect.width * 0.5,
                open_btn.rect.y + open_btn.rect.height * 0.5,
            ),
            Some(MonitorAction::OpenSystemMonitor)
        );
    }

    #[test]
    fn bento_monitor_renders_popup2_alert_card_and_hit_tests_sort_button() {
        use crate::resource_health::{ResourceAlertKind, ResourceAlertSummary};

        assert_eq!(bento_logical_height(false), BENTO_LOGICAL_H);
        assert_eq!(bento_logical_height(true), BENTO_LOGICAL_H + BENTO_ALERT_EXTRA_H);

        let config = ShellConfig::default();
        let snap = sample_snapshot();
        let mut text = TextEngine::new();
        let mut view = BentoMonitorView::new();

        view.set_resource_health(ResourceHealthSnapshot {
            cpu: ResourceSeverity::Normal,
            memory: ResourceSeverity::Critical,
            thermal: ResourceSeverity::Warning,
            thermal_throttling: false,
            active_alert: Some(ResourceAlertSummary {
                kind: ResourceAlertKind::Memory,
                severity: ResourceSeverity::Critical,
                title: "Critical Memory Pressure (95%)".to_string(),
                detail: "RAM 15.2/16 GiB · Swap 42%".to_string(),
                trigger_summary: "RAM 95% · PSI 28%".to_string(),
                sort_target: ProcessSort::Memory,
            }),
        });

        let phys_w = BENTO_LOGICAL_W as f32;
        let phys_h = bento_logical_height(true) as f32;
        view.layout(&config, &snap, ProcessSort::Cpu, phys_w, phys_h, 1.0, &mut text);

        assert_eq!(view.sparkline_rects().len(), 3);
        let sort_btn = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_ALERT_OPEN_SORTED)
            .expect("Popup 2 sort button hit rect");
        assert!(sort_btn.rect.width > 0.0 && sort_btn.rect.height > 0.0);
        assert_eq!(
            view.hit_test(
                sort_btn.rect.x + sort_btn.rect.width * 0.5,
                sort_btn.rect.y + sort_btn.rect.height * 0.5,
            ),
            Some(MonitorAction::OpenSystemMonitorSorted(ProcessSort::Memory))
        );

        // No RoundedRect overflows the expanded Popup 2 bounds.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0, "negative rect: {rect:?}");
                assert!(rect.x + rect.width <= phys_w + 0.5, "width overflow: {rect:?}");
                assert!(rect.y + rect.height <= phys_h + 0.5, "height overflow: {rect:?}");
            }
        }
    }
}
