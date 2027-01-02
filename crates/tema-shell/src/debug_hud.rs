use std::fmt::Write as _;

use tema_ipc::{
    ActivePlaneInfo, OutputPresentationStats, PresentationMode, PresentationStatsSnapshot,
    SyncMode, UnderlayFlipKind,
};

use crate::{
    config::{Rgba, ThemeConfig},
    ipc::TemaIpcClient,
    overlay_host::{OverlaySurfaceConfig, OverlaySurfaceHost},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::fade_rgba,
    wayland::proto::{zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor},
};

const COMPACT_SIZE: (u32, u32) = (260, 64);
const FULL_SIZE: (u32, u32) = (300, 150);
const AMBER_BADGE: Rgba = Rgba::rgb(0xF5, 0xA6, 0x23);

/// Display mode for the click-through presentation debug HUD.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugHudMode {
    #[default]
    Off,
    Compact,
    Full,
}

impl DebugHudMode {
    /// Cycle through `Off -> Compact -> Full -> Off`.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Compact,
            Self::Compact => Self::Full,
            Self::Full => Self::Off,
        }
    }

    /// Logical `(width, height)` in pixels for this HUD mode.
    pub fn logical_size(self) -> (u32, u32) {
        match self {
            Self::Off => (0, 0),
            Self::Compact => COMPACT_SIZE,
            Self::Full => FULL_SIZE,
        }
    }
}

/// Build the `wlr-layer-shell` overlay configuration for `mode` at `initial_scale_120`.
pub fn debug_hud_surface_config(
    mode: DebugHudMode,
    initial_scale_120: u32,
) -> OverlaySurfaceConfig<'static> {
    let (width, height) = mode.logical_size();
    OverlaySurfaceConfig {
        output_id: None,
        layer: zwlr_layer_shell_v1::LAYER_OVERLAY,
        namespace: "tema-debug-hud",
        width,
        height,
        anchor: Anchor::TOP | Anchor::RIGHT,
        margins: Some((12, 12, 0, 0)),
        exclusive_zone: 0,
        kb_interactivity: zwlr_layer_surface_v1::KB_NONE,
        empty_input_region: true,
        initial_scale_120,
    }
}

/// Layer-surface host and mapping flags for the presentation debug HUD.
pub struct DebugHudSurface {
    pub host: OverlaySurfaceHost,
    pub mapped: bool,
    pub remap_pending: bool,
}

/// Runtime state for the presentation debug HUD, including its dedicated on-demand IPC client.
#[derive(Default)]
pub struct DebugHudState {
    pub mode: DebugHudMode,
    pub ipc: Option<TemaIpcClient>,
    pub surface: Option<DebugHudSurface>,
}

/// Select the focused output's presentation stats, falling back to the first reported output.
pub fn select_output_stats<'a>(
    snapshot: &'a PresentationStatsSnapshot,
    focused_output: Option<&str>,
) -> Option<&'a OutputPresentationStats> {
    focused_output
        .and_then(|name| snapshot.outputs.iter().find(|o| o.output == name))
        .or_else(|| snapshot.outputs.first())
}

/// Concise pill label describing the active presentation mode and underlay flip kind.
pub fn mode_badge_label(
    mode: PresentationMode,
    underlay_flip: Option<UnderlayFlipKind>,
) -> &'static str {
    match (mode, underlay_flip) {
        (PresentationMode::Idle, _) => "IDLE",
        (PresentationMode::Direct, _) => "DIRECT",
        (PresentationMode::Underlay, Some(UnderlayFlipKind::UnderlayOnly)) => "UNDERLAY · UL-ONLY",
        (PresentationMode::Underlay, Some(UnderlayFlipKind::OverlayOnly)) => "UNDERLAY · OV-ONLY",
        (PresentationMode::Underlay, Some(UnderlayFlipKind::Combined)) => "UNDERLAY · COMBINED",
        (PresentationMode::Underlay, None) => "UNDERLAY",
        (PresentationMode::Overlay, _) => "OVERLAY",
        (PresentationMode::Composited, _) => "COMPOSITED",
        (PresentationMode::CursorOnly, _) => "CURSOR",
    }
}

fn mode_badge_color(
    mode: PresentationMode,
    underlay_flip: Option<UnderlayFlipKind>,
    theme: &ThemeConfig,
) -> Rgba {
    match (mode, underlay_flip) {
        (PresentationMode::Direct, _)
        | (PresentationMode::Underlay, Some(UnderlayFlipKind::UnderlayOnly) | None)
        | (PresentationMode::CursorOnly, _) => theme.success,
        (
            PresentationMode::Underlay,
            Some(UnderlayFlipKind::OverlayOnly | UnderlayFlipKind::Combined),
        )
        | (PresentationMode::Overlay, _) => theme.highlight,
        (PresentationMode::Composited, _) => AMBER_BADGE,
        (PresentationMode::Idle, _) => theme.muted,
    }
}

fn sync_mode_label(sync_mode: SyncMode) -> &'static str {
    match sync_mode {
        SyncMode::Vsync => "VSync",
        SyncMode::Drr => "DRR",
        SyncMode::Vrr => "VRR",
        SyncMode::Async => "Async",
    }
}

/// Format the compact summary line: `{fps:.0} FPS ({zc}% ZC) · {hz:.0} Hz {sync}` + optional Watts.
pub fn format_summary_line(
    stats: &OutputPresentationStats,
    energy_rate_watts: Option<f64>,
) -> String {
    let mut line = format!(
        "{:.0} FPS ({}% ZC) · {:.0} Hz {}",
        stats.fps,
        stats.zero_copy_pct,
        stats.refresh_hz,
        sync_mode_label(stats.sync_mode),
    );
    if let Some(watts) = energy_rate_watts {
        let _ = write!(line, " · {watts:.1} W");
    }
    line
}

/// Format the per-stage timing breakdown row for `DebugHudMode::Full`.
pub fn format_timing_line(stats: &OutputPresentationStats) -> String {
    format!("build {:.2}ms  gpu {:.2}ms  kms {:.2}ms", stats.build_ms, stats.gpu_ms, stats.kms_ms)
}

fn plane_role_prefix(plane: &ActivePlaneInfo) -> &'static str {
    match plane.role.as_str() {
        "primary" => "P",
        "overlay" => "O",
        "cursor" => "C",
        _ => "?",
    }
}

/// Format active KMS planes, last damage percentage, and optional `DC` badge for `DebugHudMode::Full`.
pub fn format_planes_damage_line(stats: &OutputPresentationStats) -> String {
    let planes = if stats.active_planes.is_empty() {
        "no planes".to_string()
    } else {
        stats
            .active_planes
            .iter()
            .map(|p| format!("{}{} {}", plane_role_prefix(p), p.id, p.format))
            .collect::<Vec<_>>()
            .join(" + ")
    };
    let dc = if stats.fb_damage_clips { "  DC" } else { "" };
    format!("{planes}  dmg {:.1}%{dc}", stats.last_damage_pct)
}

fn flat_rounded_style(fill: Rgba, radius: f32) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius,
        border_width: 0.0,
        border_color: Rgba::new(0, 0, 0, 0),
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: Rgba::new(0, 0, 0, 0),
    }
}

fn truncate_to_width(
    raw: &str,
    font: &str,
    font_size_px: f32,
    bold: bool,
    max_width: f32,
    text: &mut TextEngine,
) -> String {
    if raw.is_empty() || max_width <= 0.0 {
        return String::new();
    }
    if text.shape_line(raw, font, font_size_px, bold, None).width <= max_width {
        return raw.to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut lo = 0_usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        if text
            .shape_line(&candidate, font, font_size_px, bold, None)
            .width
            <= max_width
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        let mut out: String = chars[..lo].iter().collect();
        out.push('…');
        out
    }
}

/// Render the presentation debug HUD into `(phys_w, phys_h)` at `scale`.
#[allow(clippy::too_many_arguments)]
pub fn render_debug_hud(
    mode: DebugHudMode,
    snapshot: Option<&PresentationStatsSnapshot>,
    focused_output: Option<&str>,
    energy_rate_watts: Option<f64>,
    theme: &ThemeConfig,
    scale: f32,
    phys_w: u32,
    phys_h: u32,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    if mode == DebugHudMode::Off || phys_w == 0 || phys_h == 0 {
        return;
    }

    let s = scale.max(0.5);
    let w = phys_w as f32;
    let h = phys_h as f32;
    let pad_x = 10.0 * s;
    let pad_y = 8.0 * s;
    let border_w = (1.0 * s).max(1.0);
    let radius = 10.0 * s;
    let inner_w = (w - pad_x * 2.0).max(20.0);

    let bg_style = RoundedRectStyle {
        fill: fade_rgba(theme.background, 0.90),
        radius,
        border_width: border_w,
        border_color: fade_rgba(theme.accent, 0.85),
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: Rgba::new(0, 0, 0, 0),
    };

    let stats = snapshot.and_then(|snap| select_output_stats(snap, focused_output));
    let Some(stats) = stats else {
        let msg = if snapshot.is_some() {
            "PRESENTATION · no active output"
        } else {
            "PRESENTATION · waiting for tema IPC..."
        };
        let shaped = {
            let mut attempts = 0u8;
            loop {
                let gen_before = text.atlas().generation();
                let display = truncate_to_width(msg, &theme.font, 10.5 * s, false, inner_w, text);
                let shaped = text.shape_line(&display, &theme.font, 10.5 * s, false, None);
                attempts += 1;
                if text.atlas().generation() == gen_before || attempts >= 4 {
                    break shaped;
                }
            }
        };
        renderer.sync_text_atlas(text);
        renderer.draw_rounded_rect(RectF { x: 0.0, y: 0.0, width: w, height: h }, bg_style);
        renderer.draw_text(pad_x, (h - shaped.height) * 0.5, &shaped, theme.muted);
        return;
    };

    let badge_label = mode_badge_label(stats.mode, stats.underlay_flip);
    let badge_color = mode_badge_color(stats.mode, stats.underlay_flip, theme);
    let fallback_tag =
        if !matches!(stats.mode, PresentationMode::Direct | PresentationMode::Underlay) {
            stats.fallback_reason.as_deref()
        } else {
            None
        };

    let summary_str = format_summary_line(stats, energy_rate_watts);
    let timing_str = (mode == DebugHudMode::Full).then(|| format_timing_line(stats));
    let planes_str = (mode == DebugHudMode::Full).then(|| format_planes_damage_line(stats));

    let badge_font_px = 10.5 * s;
    let summary_font_px = 9.5 * s;
    let detail_font_px = 10.0 * s;
    let pill_pad_x = 7.0 * s;
    let pill_pad_y = 3.0 * s;

    let (badge_shaped, fallback_shaped, summary_shaped, timing_shaped, planes_shaped) = {
        let mut attempts = 0u8;
        loop {
            let gen_before = text.atlas().generation();
            let badge_shaped = text.shape_line(badge_label, &theme.font, badge_font_px, true, None);
            let pill_w = badge_shaped.width + pill_pad_x * 2.0;

            let fallback_shaped = fallback_tag.and_then(|tag| {
                let avail = (inner_w - pill_w - 6.0 * s).max(0.0);
                if avail < 20.0 * s {
                    return None;
                }
                let display = truncate_to_width(tag, &theme.font, 9.5 * s, false, avail, text);
                Some(text.shape_line(&display, &theme.font, 9.5 * s, false, None))
            });

            let summary_display =
                truncate_to_width(&summary_str, &theme.font, summary_font_px, false, inner_w, text);
            let summary_shaped =
                text.shape_line(&summary_display, &theme.font, summary_font_px, false, None);

            let timing_shaped = timing_str.as_deref().map(|line| {
                let display =
                    truncate_to_width(line, &theme.font, detail_font_px, false, inner_w, text);
                text.shape_line(&display, &theme.font, detail_font_px, false, None)
            });
            let planes_shaped = planes_str.as_deref().map(|line| {
                let display =
                    truncate_to_width(line, &theme.font, detail_font_px, false, inner_w, text);
                text.shape_line(&display, &theme.font, detail_font_px, false, None)
            });

            attempts += 1;
            if text.atlas().generation() == gen_before || attempts >= 4 {
                break (
                    badge_shaped,
                    fallback_shaped,
                    summary_shaped,
                    timing_shaped,
                    planes_shaped,
                );
            }
        }
    };

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(RectF { x: 0.0, y: 0.0, width: w, height: h }, bg_style);

    // Line 1: mode pill + optional fallback reason tag.
    let pill_h = (badge_shaped.height + pill_pad_y * 2.0).max(18.0 * s);
    let pill_w = (badge_shaped.width + pill_pad_x * 2.0).min(inner_w);
    renderer.draw_rounded_rect(
        RectF { x: pad_x, y: pad_y, width: pill_w, height: pill_h },
        flat_rounded_style(fade_rgba(badge_color, 0.22), pill_h * 0.4),
    );
    renderer.draw_text(
        pad_x + pill_pad_x,
        pad_y + (pill_h - badge_shaped.height) * 0.5,
        &badge_shaped,
        badge_color,
    );
    if let Some(fb) = fallback_shaped.as_ref() {
        let fb_x = (w - pad_x - fb.width).max(pad_x + pill_w + 6.0 * s);
        renderer.draw_text(fb_x, pad_y + (pill_h - fb.height) * 0.5, fb, AMBER_BADGE);
    }

    // Line 2: FPS, Zero-Copy %, Hz, Sync, optional Watts.
    let line2_y = pad_y + pill_h + 7.0 * s;
    renderer.draw_text(pad_x, line2_y, &summary_shaped, theme.text);

    if mode == DebugHudMode::Full {
        let spark_y = line2_y + summary_shaped.height + 7.0 * s;
        let footer_h = 38.0 * s;
        let spark_h = (h - pad_y - footer_h - spark_y).max(20.0 * s);
        let spark_rect = RectF { x: pad_x, y: spark_y, width: inner_w, height: spark_h };

        renderer.draw_rounded_rect(
            spark_rect,
            flat_rounded_style(fade_rgba(theme.surface, 0.75), 4.0 * s),
        );
        let max_sample = stats.frametimes_ms.iter().copied().fold(33.3_f32, f32::max);
        let inset = 2.0 * s;
        let plot_rect = RectF {
            x: spark_rect.x + inset,
            y: spark_rect.y + inset,
            width: (spark_rect.width - inset * 2.0).max(1.0),
            height: (spark_rect.height - inset * 2.0).max(1.0),
        };
        renderer.draw_sparkline(
            plot_rect,
            &stats.frametimes_ms,
            max_sample,
            badge_color,
            fade_rgba(badge_color, 0.45),
            fade_rgba(badge_color, 0.05),
        );

        let timing_y = spark_y + spark_h + 6.0 * s;
        if let Some(shaped) = timing_shaped.as_ref() {
            renderer.draw_text(pad_x, timing_y, shaped, theme.secondary_text);
        }
        let planes_y = timing_y + 16.0 * s;
        if let Some(shaped) = planes_shaped.as_ref() {
            renderer.draw_text(pad_x, planes_y, shaped, theme.muted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_output_stats(name: &str) -> OutputPresentationStats {
        OutputPresentationStats {
            output: name.to_string(),
            mode: PresentationMode::Underlay,
            underlay_flip: Some(UnderlayFlipKind::UnderlayOnly),
            fallback_reason: None,
            fps: 60.0,
            zero_copy_pct: 98,
            refresh_hz: 120.0,
            sync_mode: SyncMode::Drr,
            build_ms: 0.21,
            gpu_ms: 0.0,
            kms_ms: 0.45,
            last_damage_pct: 1.4,
            fb_damage_clips: true,
            active_planes: vec![
                ActivePlaneInfo {
                    role: "primary".to_string(),
                    id: 35,
                    format: "AR24".to_string(),
                },
                ActivePlaneInfo {
                    role: "overlay".to_string(),
                    id: 41,
                    format: "AR24".to_string(),
                },
            ],
            frametimes_ms: vec![8.3, 8.4, 8.2],
            safety_margin_us: 0,
        }
    }

    #[test]
    fn debug_hud_mode_cycles_off_compact_full_and_sizes_match() {
        assert_eq!(DebugHudMode::default(), DebugHudMode::Off);
        assert_eq!(DebugHudMode::Off.next(), DebugHudMode::Compact);
        assert_eq!(DebugHudMode::Compact.next(), DebugHudMode::Full);
        assert_eq!(DebugHudMode::Full.next(), DebugHudMode::Off);

        assert_eq!(DebugHudMode::Off.logical_size(), (0, 0));
        assert_eq!(DebugHudMode::Compact.logical_size(), (260, 64));
        assert_eq!(DebugHudMode::Full.logical_size(), (300, 150));
    }

    #[test]
    fn debug_hud_surface_config_is_click_through_overlay() {
        let cfg = debug_hud_surface_config(DebugHudMode::Compact, 240);
        assert_eq!(cfg.output_id, None);
        assert_eq!(cfg.layer, zwlr_layer_shell_v1::LAYER_OVERLAY);
        assert_eq!(cfg.namespace, "tema-debug-hud");
        assert_eq!(cfg.width, 260);
        assert_eq!(cfg.height, 64);
        assert_eq!(cfg.anchor, Anchor::TOP | Anchor::RIGHT);
        assert_eq!(cfg.margins, Some((12, 12, 0, 0)));
        assert_eq!(cfg.exclusive_zone, 0);
        assert_eq!(cfg.kb_interactivity, zwlr_layer_surface_v1::KB_NONE);
        assert!(cfg.empty_input_region);
        assert_eq!(cfg.initial_scale_120, 240);
    }

    #[test]
    fn output_selection_prefers_focused_output_and_falls_back_to_first() {
        let snap = PresentationStatsSnapshot {
            outputs: vec![sample_output_stats("eDP-1"), sample_output_stats("DP-1")],
        };
        assert_eq!(
            select_output_stats(&snap, Some("DP-1")).map(|o| o.output.as_str()),
            Some("DP-1")
        );
        assert_eq!(
            select_output_stats(&snap, Some("HDMI-A-1")).map(|o| o.output.as_str()),
            Some("eDP-1")
        );
        assert_eq!(select_output_stats(&snap, None).map(|o| o.output.as_str()), Some("eDP-1"));
        assert!(select_output_stats(&PresentationStatsSnapshot::default(), Some("DP-1")).is_none());
    }

    #[test]
    fn format_helpers_match_compact_and_full_layouts() {
        let stats = sample_output_stats("eDP-1");
        assert_eq!(
            mode_badge_label(PresentationMode::Underlay, Some(UnderlayFlipKind::UnderlayOnly)),
            "UNDERLAY · UL-ONLY"
        );
        assert_eq!(mode_badge_label(PresentationMode::Composited, None), "COMPOSITED");
        assert_eq!(format_summary_line(&stats, None), "60 FPS (98% ZC) · 120 Hz DRR");
        assert_eq!(
            format_summary_line(&stats, Some(12.34)),
            "60 FPS (98% ZC) · 120 Hz DRR · 12.3 W"
        );
        assert_eq!(format_timing_line(&stats), "build 0.21ms  gpu 0.00ms  kms 0.45ms");
        assert_eq!(format_planes_damage_line(&stats), "P35 AR24 + O41 AR24  dmg 1.4%  DC");
    }
}
