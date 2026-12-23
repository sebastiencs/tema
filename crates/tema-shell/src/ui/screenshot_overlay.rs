use crate::{
    config::{Rgba, ShellConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
};

const SCRIM_COLOR: Rgba = Rgba::new(10, 14, 22, 115);
const MIN_SELECTION_PX: u32 = 4;

/// Interactive fullscreen region selection overlay for Zone screenshots.
#[derive(Clone, Debug, Default)]
pub struct ScreenshotOverlayView {
    anchor: Option<(f32, f32)>,
    current: Option<(f32, f32)>,
    dragging: bool,
}

impl ScreenshotOverlayView {
    /// Create an idle [`ScreenshotOverlayView`] with no active drag selection.
    pub fn new() -> Self {
        Self { anchor: None, current: None, dragging: false }
    }

    /// Begin a drag selection anchored at physical coordinates `(phys_x, phys_y)`.
    pub fn on_press(&mut self, phys_x: f32, phys_y: f32) {
        self.anchor = Some((phys_x, phys_y));
        self.current = Some((phys_x, phys_y));
        self.dragging = true;
    }

    /// Update the active drag selection to `(phys_x, phys_y)`, returning `true` when dragging.
    pub fn on_motion(&mut self, phys_x: f32, phys_y: f32) -> bool {
        if !self.dragging {
            return false;
        }
        self.current = Some((phys_x, phys_y));
        true
    }

    /// Finish the drag selection and return `(x, y, width, height)` in physical pixels
    /// if the selected box is at least `4×4 px`, or `None` otherwise.
    pub fn on_release(&mut self) -> Option<(u32, u32, u32, u32)> {
        if !self.dragging {
            return None;
        }
        let rect = self.selection_rect();
        self.dragging = false;
        self.anchor = None;
        self.current = None;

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
        let (ax, ay) = self.anchor?;
        let (cx, cy) = self.current?;
        let x = ax.min(cx);
        let y = ay.min(cy);
        let width = (ax - cx).abs();
        let height = (ay - cy).abs();
        Some(RectF { x, y, width, height })
    }

    /// Render the dimmed overlay scrim, ClearNavy hint/size pill, and active selection border.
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
        let theme = &config.theme;

        if let Some(raw_sel) = self.selection_rect().filter(|_| self.dragging) {
            let x0 = raw_sel.x.clamp(0.0, phys_w);
            let y0 = raw_sel.y.clamp(0.0, phys_h);
            let x1 = (raw_sel.x + raw_sel.width).clamp(x0, phys_w);
            let y1 = (raw_sel.y + raw_sel.height).clamp(y0, phys_h);
            let sel = RectF { x: x0, y: y0, width: x1 - x0, height: y1 - y0 };

            // 4 surrounding dim scrims so the selected region stays clear and undimmed.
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

            let logical_w = (sel.width / s).round().max(0.0) as u32;
            let logical_h = (sel.height / s).round().max(0.0) as u32;
            let label = format!("{logical_w} × {logical_h}");
            let shaped = text.shape_line(&label, &theme.font, 12.0 * s, true, None);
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
        } else {
            renderer.draw_rounded_rect(
                RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
                flat_style(SCRIM_COLOR),
            );

            let hint = "Drag to select region  ·  Esc to cancel";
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
    }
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
}
