use crate::{
    config::{Rgba, ShellConfig},
    render::{RectF, RoundedRectStyle, TextEngine},
    ui::{
        fade_rgba,
        layout::{DrawOp, LayoutOutput},
    },
};

pub const ANR_BADGE_LOGICAL_W: u32 = 136;
pub const ANR_BADGE_LOGICAL_H: u32 = 28;
pub const ANR_BADGE_INSET_X: i32 = 12;
pub const ANR_BADGE_INSET_Y: i32 = 12;

const BADGE_LABEL: &str = "Not responding";
const PILL_FILL: Rgba = Rgba::new(18, 26, 32, 230);
const PILL_BORDER: Rgba = Rgba::new(230, 169, 92, 128);
const AMBER_ACCENT: Rgba = Rgba::new(230, 169, 92, 255);
const AMBER_TEXT: Rgba = Rgba::new(246, 200, 132, 255);

/// Click-through frosted corner pill indicating an unresponsive window.
pub struct AnrBadgeView {
    last_layout: LayoutOutput,
}

impl Default for AnrBadgeView {
    fn default() -> Self {
        Self::new()
    }
}

impl AnrBadgeView {
    /// Create an empty [`AnrBadgeView`].
    pub fn new() -> Self {
        Self { last_layout: LayoutOutput::default() }
    }

    /// Compute the pill background, animated amber spinner, and `"Not responding"` label
    /// within `(width, height)` physical pixels at `scale`.
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        width: f32,
        height: f32,
        scale: f32,
        elapsed_secs: f32,
        text: &mut TextEngine,
    ) {
        if width <= 0.0 || height <= 0.0 {
            self.last_layout = LayoutOutput::default();
            return;
        }

        let s = scale.max(0.5);
        let w = width.max(1.0);
        let h = height.max(1.0);
        let border_w = (1.0 * s).max(1.0);

        let spinner_d = (10.0 * s).min((h - 2.0 * border_w).max(2.0));
        let gap = 6.0 * s;
        let max_text_w = (w - 2.0 * border_w - spinner_d - gap - 8.0 * s).max(1.0);
        let mut font_size = 10.5 * s;
        let mut shaped = text.shape_line(BADGE_LABEL, &config.theme.font, font_size, true, None);
        if shaped.width > max_text_w && shaped.width > 0.0 {
            font_size = (font_size * (max_text_w / shaped.width)).max(6.0 * s);
            shaped = text.shape_line(BADGE_LABEL, &config.theme.font, font_size, true, None);
        }

        let content_w = spinner_d + gap + shaped.width;
        let start_x = ((w - content_w) * 0.5).max(border_w);
        let spinner_cx = start_x + spinner_d * 0.5;
        let spinner_cy = h * 0.5;
        let text_x = start_x + spinner_d + gap;
        let text_y = ((h - shaped.height) * 0.5).max(0.0);

        let t = if elapsed_secs.is_finite() { elapsed_secs.max(0.0) } else { 0.0 };
        let pulse = 0.5 + 0.5 * (t * std::f32::consts::TAU * 0.9).sin();
        let theta = t * std::f32::consts::TAU * 1.15;

        let orbit_r = spinner_d * 0.30;
        let dot_d = (3.2 * s).min(spinner_d * 0.38).max(2.0);
        let trail_d = (2.2 * s).min(spinner_d * 0.28).max(1.5);
        let core_d = (2.4 * s).min(spinner_d * 0.30).max(1.5);

        let ox = spinner_cx + theta.cos() * orbit_r;
        let oy = spinner_cy + theta.sin() * orbit_r;
        let tx = spinner_cx + (theta - 0.9).cos() * orbit_r;
        let ty = spinner_cy + (theta - 0.9).sin() * orbit_r;

        let no_shadow = Rgba::new(0, 0, 0, 0);
        let draw_ops = vec![
            DrawOp::RoundedRect {
                rect: RectF { x: 0.0, y: 0.0, width: w, height: h },
                style: RoundedRectStyle {
                    fill: PILL_FILL,
                    radius: h * 0.5,
                    border_width: border_w,
                    border_color: PILL_BORDER,
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: no_shadow,
                },
            },
            DrawOp::RoundedRect {
                rect: RectF {
                    x: spinner_cx - spinner_d * 0.5,
                    y: spinner_cy - spinner_d * 0.5,
                    width: spinner_d,
                    height: spinner_d,
                },
                style: RoundedRectStyle {
                    fill: fade_rgba(AMBER_ACCENT, 0.10 + 0.10 * pulse),
                    radius: spinner_d * 0.5,
                    border_width: (1.0 * s).max(1.0),
                    border_color: fade_rgba(AMBER_ACCENT, 0.35 + 0.30 * pulse),
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: no_shadow,
                },
            },
            DrawOp::RoundedRect {
                rect: RectF {
                    x: spinner_cx - core_d * 0.5,
                    y: spinner_cy - core_d * 0.5,
                    width: core_d,
                    height: core_d,
                },
                style: RoundedRectStyle {
                    fill: fade_rgba(AMBER_TEXT, 0.45 + 0.45 * pulse),
                    radius: core_d * 0.5,
                    border_width: 0.0,
                    border_color: no_shadow,
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: no_shadow,
                },
            },
            DrawOp::RoundedRect {
                rect: RectF {
                    x: tx - trail_d * 0.5,
                    y: ty - trail_d * 0.5,
                    width: trail_d,
                    height: trail_d,
                },
                style: RoundedRectStyle {
                    fill: fade_rgba(AMBER_ACCENT, 0.55),
                    radius: trail_d * 0.5,
                    border_width: 0.0,
                    border_color: no_shadow,
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: no_shadow,
                },
            },
            DrawOp::RoundedRect {
                rect: RectF {
                    x: ox - dot_d * 0.5,
                    y: oy - dot_d * 0.5,
                    width: dot_d,
                    height: dot_d,
                },
                style: RoundedRectStyle {
                    fill: AMBER_TEXT,
                    radius: dot_d * 0.5,
                    border_width: 0.0,
                    border_color: no_shadow,
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: no_shadow,
                },
            },
            DrawOp::Text { x: text_x, y: text_y, shaped, color: AMBER_TEXT },
        ];

        self.last_layout = LayoutOutput { draw_ops, hit_rects: Vec::new() };
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }
}

/// Compute `(output_name, left_margin, top_margin)` for the top-right corner badge
/// of the first visible unresponsive window on an active workspace (returning `None`
/// if no unresponsive window has a visible rect on an active workspace).
/// Note: `tema_ipc::Window.rect` is ALREADY output-local (`src/ipc/snapshot.rs:209`),
/// `tema_ipc::Window.workspace` is `Option<String>` matching `tema_ipc::Workspace.id`,
/// and `tema_ipc::Window.output` is `Option<String>`.
pub fn badge_placement_for_anr(
    anr_windows: &[tema_ipc::AnrWindow],
    windows: &[tema_ipc::Window],
    workspaces: &[tema_ipc::Workspace],
) -> Option<(Option<String>, i32, i32)> {
    for anr_win in anr_windows {
        let Some(win) = windows.iter().find(|w| w.id == anr_win.window_id) else {
            continue;
        };
        let Some(ws_id) = win.workspace.as_deref() else {
            continue;
        };
        let Some(ws) = workspaces.iter().find(|ws| ws.active && ws.id == ws_id) else {
            continue;
        };
        let Some(r) = win.rect else {
            continue;
        };

        let right = r.x.saturating_add(r.width.min(i32::MAX as u32) as i32);
        let left = right
            .saturating_sub(ANR_BADGE_LOGICAL_W as i32)
            .saturating_sub(ANR_BADGE_INSET_X)
            .max(0);
        let top = r.y.saturating_add(ANR_BADGE_INSET_Y).max(0);
        let out_name = win.output.clone().or_else(|| ws.outputs.first().cloned());
        return Some((out_name, left, top));
    }
    None
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        tema_ipc::{AnrWindow, Window, WindowRect, Workspace},
    };

    fn sample_anr(window_id: u64) -> AnrWindow {
        AnrWindow {
            window_id,
            app_id: "org.example.Hung".to_string(),
            title: "Hung App".to_string(),
            pid: Some(4242),
            xwayland: false,
            snoozed: false,
        }
    }

    fn sample_window(
        id: u64,
        workspace: Option<&str>,
        output: Option<&str>,
        rect: Option<WindowRect>,
    ) -> Window {
        Window {
            id,
            title: "Hung App".to_string(),
            app_id: "org.example.Hung".to_string(),
            workspace: workspace.map(str::to_string),
            output: output.map(str::to_string),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: None,
            foreign_toplevel_id: None,
            rect,
            xwayland: false,
        }
    }

    fn sample_workspace(id: &str, active: bool, output: &str) -> Workspace {
        Workspace {
            id: id.to_string(),
            name: id.to_string(),
            index: 1,
            coordinates: vec![1],
            outputs: vec![output.to_string()],
            active,
            focused: active,
            windows: 1,
            monocle: false,
            monocle_index: 0,
            monocle_count: 0,
        }
    }

    #[test]
    fn anr_badge_layout_fits_within_logical_bounds() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = AnrBadgeView::new();

        for (scale, elapsed) in [(1.0_f32, 0.0_f32), (1.5, 0.35), (2.0, 1.25)] {
            let w = ANR_BADGE_LOGICAL_W as f32 * scale;
            let h = ANR_BADGE_LOGICAL_H as f32 * scale;
            view.layout(&config, w, h, scale, elapsed, &mut text);
            let out = view.last_layout();
            assert!(out.hit_rects.is_empty());
            assert!(out.draw_ops.len() >= 3);

            let mut saw_text = false;
            for op in &out.draw_ops {
                match op {
                    DrawOp::RoundedRect { rect, .. } => {
                        assert!(rect.x >= -0.5);
                        assert!(rect.y >= -0.5);
                        assert!(rect.x + rect.width <= w + 0.5);
                        assert!(rect.y + rect.height <= h + 0.5);
                    }
                    DrawOp::Text { x, y, shaped, .. } => {
                        saw_text = true;
                        assert!(*x >= 0.0 && *y >= 0.0);
                        assert!(*x + shaped.width <= w + 0.5);
                        assert!(*y + shaped.height <= h + 0.5);
                    }
                    DrawOp::Gradient { .. } | DrawOp::SvgIcon { .. } => {}
                }
            }
            assert!(saw_text);
        }
    }

    #[test]
    fn badge_placement_uses_output_local_rect_and_skips_inactive_workspace() {
        let workspaces = vec![
            sample_workspace("ws-inactive", false, "DP-1"),
            sample_workspace("ws-active", true, "DP-2"),
        ];
        let windows = vec![
            sample_window(
                10,
                Some("ws-inactive"),
                Some("DP-1"),
                Some(WindowRect { x: 20, y: 40, width: 800, height: 600 }),
            ),
            sample_window(
                20,
                Some("ws-active"),
                Some("DP-2"),
                Some(WindowRect { x: 100, y: 48, width: 900, height: 700 }),
            ),
        ];

        // First ANR window is on an inactive workspace, so it is skipped and the second
        // visible ANR window on an active workspace is selected.
        let anr = vec![sample_anr(10), sample_anr(20)];
        let placement = badge_placement_for_anr(&anr, &windows, &workspaces);
        assert_eq!(
            placement,
            Some((
                Some("DP-2".to_string()),
                100 + 900 - ANR_BADGE_LOGICAL_W as i32 - ANR_BADGE_INSET_X,
                48 + ANR_BADGE_INSET_Y,
            ))
        );

        // Inactive workspace only -> None.
        assert_eq!(badge_placement_for_anr(&[sample_anr(10)], &windows, &workspaces), None);

        // Active workspace window without a rect -> None.
        let no_rect_windows = vec![sample_window(30, Some("ws-active"), None, None)];
        assert_eq!(badge_placement_for_anr(&[sample_anr(30)], &no_rect_windows, &workspaces), None);

        // Fallback output from active workspace when win.output is None, and left clamped >= 0.
        let narrow_windows = vec![sample_window(
            31,
            Some("ws-active"),
            None,
            Some(WindowRect { x: 0, y: 0, width: 80, height: 60 }),
        )];
        assert_eq!(
            badge_placement_for_anr(&[sample_anr(31)], &narrow_windows, &workspaces),
            Some((Some("DP-2".to_string()), 0, ANR_BADGE_INSET_Y))
        );
    }
}
