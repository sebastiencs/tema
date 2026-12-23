use crate::{
    config::{Rgba, ShellConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
};

const SCRIM_COLOR: Rgba = Rgba::new(10, 14, 22, 115);
const MIN_SELECTION_PX: u32 = 4;

/// A candidate window displayed in interactive Window screenshot picking mode.
#[derive(Clone, Debug)]
pub struct WindowPickTarget {
    pub window_id: u64,
    pub title: String,
    pub foreign_toplevel_id: Option<String>,
    pub rect: RectF,
    pub floating: bool,
}

#[derive(Clone, Debug)]
enum OverlayMode {
    Zone { anchor: Option<(f32, f32)>, current: Option<(f32, f32)>, dragging: bool },
    WindowPick { targets: Vec<WindowPickTarget>, hovered: Option<usize> },
}

/// Interactive fullscreen overlay for Zone region crop or Window click-to-select screenshots.
#[derive(Clone, Debug)]
pub struct ScreenshotOverlayView {
    mode: OverlayMode,
}

impl Default for ScreenshotOverlayView {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenshotOverlayView {
    /// Create an idle [`ScreenshotOverlayView`] in Zone drag-selection mode.
    pub fn new() -> Self {
        Self {
            mode: OverlayMode::Zone { anchor: None, current: None, dragging: false },
        }
    }

    /// Create a [`ScreenshotOverlayView`] in interactive Window click-to-select mode.
    pub fn new_window_pick(targets: Vec<WindowPickTarget>) -> Self {
        Self { mode: OverlayMode::WindowPick { targets, hovered: None } }
    }

    /// Whether this overlay is in interactive Window click-to-select mode.
    pub fn is_window_pick(&self) -> bool {
        matches!(self.mode, OverlayMode::WindowPick { .. })
    }

    /// Currently hovered window target in WindowPick mode, if any.
    pub fn hovered_window_target(&self) -> Option<&WindowPickTarget> {
        match &self.mode {
            OverlayMode::WindowPick { targets, hovered } => {
                hovered.and_then(|idx| targets.get(idx))
            }
            OverlayMode::Zone { .. } => None,
        }
    }

    /// Rescale WindowPick target rectangles when the overlay fractional scale changes.
    pub fn rescale_targets(&mut self, factor: f32) {
        if let OverlayMode::WindowPick { targets, .. } = &mut self.mode {
            for target in targets {
                target.rect.x *= factor;
                target.rect.y *= factor;
                target.rect.width *= factor;
                target.rect.height *= factor;
            }
        }
    }

    /// Begin a drag selection anchored at physical coordinates `(phys_x, phys_y)`.
    pub fn on_press(&mut self, phys_x: f32, phys_y: f32) {
        if let OverlayMode::Zone { anchor, current, dragging } = &mut self.mode {
            *anchor = Some((phys_x, phys_y));
            *current = Some((phys_x, phys_y));
            *dragging = true;
        }
    }

    /// Update the active drag selection or hovered window target at `(phys_x, phys_y)`.
    pub fn on_motion(&mut self, phys_x: f32, phys_y: f32) -> bool {
        match &mut self.mode {
            OverlayMode::Zone { current, dragging, .. } => {
                if !*dragging {
                    return false;
                }
                *current = Some((phys_x, phys_y));
                true
            }
            OverlayMode::WindowPick { targets, hovered } => {
                let next = targets
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, target)| {
                        target.floating && rect_contains(target.rect, phys_x, phys_y)
                    })
                    .or_else(|| {
                        targets.iter().enumerate().rev().find(|(_, target)| {
                            !target.floating && rect_contains(target.rect, phys_x, phys_y)
                        })
                    })
                    .map(|(idx, _)| idx);
                let changed = *hovered != next;
                *hovered = next;
                changed
            }
        }
    }

    /// Finish the drag selection and return `(x, y, width, height)` in physical pixels
    /// if the selected box is at least `4×4 px`, or `None` otherwise.
    pub fn on_release(&mut self) -> Option<(u32, u32, u32, u32)> {
        let rect = self.selection_rect();
        let OverlayMode::Zone { anchor, current, dragging } = &mut self.mode else {
            return None;
        };
        if !*dragging {
            return None;
        }
        *dragging = false;
        *anchor = None;
        *current = None;

        let rect = rect?;
        let x0 = rect.x.max(0.0);
        let y0 = rect.y.max(0.0);
        let x1 = (rect.x + rect.width).max(x0);
        let y1 = (rect.y + rect.height).max(y0);
        let x = x0.round() as u32;
        let y = y0.round() as u32;
        let width = (x1 - x0).round() as u32;
        let height = (y1 - y0).round() as u32;
        if width >= MIN_SELECTION_PX && height >= MIN_SELECTION_PX {
            Some((x, y, width, height))
        } else {
            None
        }
    }

    /// Return the normalized selection rectangle in physical pixels, if a drag is active.
    pub fn selection_rect(&self) -> Option<RectF> {
        let OverlayMode::Zone { anchor, current, .. } = &self.mode else {
            return None;
        };
        let (ax, ay) = (*anchor)?;
        let (cx, cy) = (*current)?;
        let x = ax.min(cx);
        let y = ay.min(cy);
        let width = (ax - cx).abs();
        let height = (ay - cy).abs();
        Some(RectF { x, y, width, height })
    }

    /// Render the dimmed overlay scrim, ClearNavy hint/size pill, and active highlight border.
    pub fn render(
        &self,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        if phys_w <= 0.0 || phys_h <= 0.0 {
            return;
        }
        let s = scale.max(0.5);

        match &self.mode {
            OverlayMode::Zone { dragging, .. } => {
                if let Some(raw_sel) = self.selection_rect().filter(|_| *dragging) {
                    let sel = clamp_rect(raw_sel, phys_w, phys_h);
                    let logical_w = (sel.width / s).round().max(0.0) as u32;
                    let logical_h = (sel.height / s).round().max(0.0) as u32;
                    let label = format!("{logical_w} × {logical_h}");
                    render_cutout_highlight(config, phys_w, phys_h, s, sel, &label, renderer, text);
                } else {
                    render_idle_hint(
                        config,
                        phys_w,
                        phys_h,
                        s,
                        "Drag to select region  ·  Esc to cancel",
                        renderer,
                        text,
                    );
                }
            }
            OverlayMode::WindowPick { targets, hovered } => {
                if let Some(target) = hovered.and_then(|idx| targets.get(idx)) {
                    let sel = clamp_rect(target.rect, phys_w, phys_h);
                    let logical_w = (target.rect.width / s).round().max(0.0) as u32;
                    let logical_h = (target.rect.height / s).round().max(0.0) as u32;
                    let label = if target.title.is_empty() {
                        format!("{logical_w} × {logical_h}")
                    } else {
                        format!("{}  ·  {logical_w} × {logical_h}", target.title)
                    };
                    render_cutout_highlight(config, phys_w, phys_h, s, sel, &label, renderer, text);
                } else {
                    render_idle_hint(
                        config,
                        phys_w,
                        phys_h,
                        s,
                        "Click a window to capture  ·  Esc to cancel",
                        renderer,
                        text,
                    );
                }
            }
        }
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn clamp_rect(raw: RectF, phys_w: f32, phys_h: f32) -> RectF {
    let x0 = raw.x.clamp(0.0, phys_w);
    let y0 = raw.y.clamp(0.0, phys_h);
    let x1 = (raw.x + raw.width).clamp(x0, phys_w);
    let y1 = (raw.y + raw.height).clamp(y0, phys_h);
    RectF { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
}

#[allow(clippy::too_many_arguments)]
fn render_cutout_highlight(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    sel: RectF,
    label: &str,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;

    // 4 surrounding dim scrims so the selected region/window stays 100% clear and undimmed.
    let scrims = [
        RectF { x: 0.0, y: 0.0, width: phys_w, height: sel.y },
        RectF {
            x: 0.0,
            y: sel.y + sel.height,
            width: phys_w,
            height: (phys_h - (sel.y + sel.height)).max(0.0),
        },
        RectF { x: 0.0, y: sel.y, width: sel.x, height: sel.height },
        RectF {
            x: sel.x + sel.width,
            y: sel.y,
            width: (phys_w - (sel.x + sel.width)).max(0.0),
            height: sel.height,
        },
    ];
    for rect in scrims {
        renderer.draw_rounded_rect(rect, flat_style(SCRIM_COLOR));
    }

    let border_w = (2.0 * s).max(2.0);
    if sel.width > 0.0 || sel.height > 0.0 {
        renderer.draw_rounded_rect(
            RectF {
                x: sel.x - border_w,
                y: sel.y - border_w,
                width: sel.width + 2.0 * border_w,
                height: sel.height + 2.0 * border_w,
            },
            RoundedRectStyle {
                fill: Rgba::new(0, 0, 0, 0),
                radius: 0.0,
                border_width: border_w,
                border_color: theme.highlight,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
    }

    let shaped = text.shape_line(label, &theme.font, 12.0 * s, true, None);
    let pad_x = 10.0 * s;
    let pad_y = 5.0 * s;
    let pill_w = shaped.width + 2.0 * pad_x;
    let pill_h = shaped.height + 2.0 * pad_y;
    let gap = 8.0 * s;
    let margin = 4.0 * s;

    let pill_x = sel.x.clamp(margin, (phys_w - pill_w - margin).max(margin));
    let pill_y = if sel.y >= pill_h + gap + margin {
        sel.y - pill_h - gap
    } else if sel.y + sel.height + pill_h + gap + margin <= phys_h {
        sel.y + sel.height + gap
    } else {
        (sel.y + gap).clamp(margin, (phys_h - pill_h - margin).max(margin))
    };

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        pill_style(theme.background, theme.accent, 6.0 * s, s),
    );
    renderer.draw_text(pill_x + pad_x, pill_y + pad_y, &shaped, theme.text);
}

fn render_idle_hint(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    hint: &str,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;
    renderer.draw_rounded_rect(
        RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
        flat_style(SCRIM_COLOR),
    );

    let shaped = text.shape_line(hint, &theme.font, 13.0 * s, false, None);
    let pad_x = 18.0 * s;
    let pad_y = 10.0 * s;
    let pill_w = shaped.width + 2.0 * pad_x;
    let pill_h = shaped.height + 2.0 * pad_y;
    let pill_x = (phys_w - pill_w) * 0.5;
    let pill_y = (phys_h - pill_h) * 0.5;

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        pill_style(theme.background, theme.accent, 10.0 * s, s),
    );
    renderer.draw_text(pill_x + pad_x, pill_y + pad_y, &shaped, theme.text);
}

fn flat_style(fill: Rgba) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius: 0.0,
        border_width: 0.0,
        border_color: Rgba::new(0, 0, 0, 0),
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: Rgba::new(0, 0, 0, 0),
    }
}

fn pill_style(fill: Rgba, border_color: Rgba, radius: f32, scale: f32) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius,
        border_width: (1.0 * scale).max(1.0),
        border_color,
        shadow_radius: 12.0 * scale,
        shadow_offset_y: 4.0 * scale,
        shadow_color: Rgba::new(0, 0, 0, 90),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_overlay_tracks_drag_selection_in_any_direction() {
        let mut view = ScreenshotOverlayView::new();
        assert!(!view.is_window_pick());
        assert!(view.hovered_window_target().is_none());
        assert!(view.selection_rect().is_none());
        assert!(!view.on_motion(50.0, 50.0));
        assert_eq!(view.on_release(), None);

        // Drag bottom-right to top-left.
        view.on_press(320.0, 240.0);
        assert!(view.on_motion(120.0, 90.0));
        let rect = view.selection_rect().expect("selection rect during drag");
        assert_eq!(rect.x, 120.0);
        assert_eq!(rect.y, 90.0);
        assert_eq!(rect.width, 200.0);
        assert_eq!(rect.height, 150.0);

        assert_eq!(view.on_release(), Some((120, 90, 200, 150)));
        assert!(view.selection_rect().is_none());

        // Drag top-right to bottom-left.
        view.on_press(400.0, 100.0);
        assert!(view.on_motion(250.0, 220.0));
        let rect = view
            .selection_rect()
            .expect("selection rect during second drag");
        assert_eq!(rect.x, 250.0);
        assert_eq!(rect.y, 100.0);
        assert_eq!(rect.width, 150.0);
        assert_eq!(rect.height, 120.0);
        assert_eq!(view.on_release(), Some((250, 100, 150, 120)));

        // Too-small (< 4x4) click returns None and resets drag state.
        view.on_press(100.0, 100.0);
        assert!(view.on_motion(103.0, 102.0));
        assert_eq!(view.on_release(), None);
        assert!(view.selection_rect().is_none());
    }

    #[test]
    fn window_pick_prefers_floating_over_tiled_and_topmost_wins() {
        let targets = vec![
            WindowPickTarget {
                window_id: 1,
                title: "Tiled Left".to_string(),
                foreign_toplevel_id: Some("tl-1".to_string()),
                rect: RectF { x: 0.0, y: 0.0, width: 640.0, height: 720.0 },
                floating: false,
            },
            WindowPickTarget {
                window_id: 2,
                title: "Floating Lower".to_string(),
                foreign_toplevel_id: Some("tl-2".to_string()),
                rect: RectF { x: 200.0, y: 150.0, width: 300.0, height: 240.0 },
                floating: true,
            },
            WindowPickTarget {
                window_id: 3,
                title: "Floating Top".to_string(),
                foreign_toplevel_id: Some("tl-3".to_string()),
                rect: RectF { x: 280.0, y: 200.0, width: 260.0, height: 200.0 },
                floating: true,
            },
            WindowPickTarget {
                window_id: 4,
                title: "Tiled Right".to_string(),
                foreign_toplevel_id: Some("tl-4".to_string()),
                rect: RectF { x: 640.0, y: 0.0, width: 640.0, height: 720.0 },
                floating: false,
            },
        ];

        let mut view = ScreenshotOverlayView::new_window_pick(targets);
        assert!(view.is_window_pick());
        assert!(view.hovered_window_target().is_none());

        // Inside Tiled Left only.
        assert!(view.on_motion(50.0, 50.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(1));
        // Same target -> no change.
        assert!(!view.on_motion(60.0, 60.0));

        // Inside overlap of Floating Lower, Floating Top, and Tiled Left -> topmost floating wins.
        assert!(view.on_motion(320.0, 240.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(3));

        // Inside Floating Lower only (over Tiled Left) -> Floating Lower wins over tiled even
        // though Tiled Right comes later in the list.
        assert!(view.on_motion(220.0, 180.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(2));

        // Inside Tiled Right.
        assert!(view.on_motion(800.0, 100.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(4));

        // Outside all windows.
        assert!(view.on_motion(2000.0, 2000.0));
        assert!(view.hovered_window_target().is_none());
        assert!(!view.on_motion(2001.0, 2001.0));
    }
}
