use crate::{
    config::{Rgba, ShellConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
};

const IDLE_HINT: &str = "Click a pixel to pick color · Esc to cancel";

/// Interactive fullscreen eyedropper overlay for `org.freedesktop.impl.portal.Screenshot.PickColor`.
#[derive(Clone, Debug)]
pub struct ColorPickerOverlayView {
    cursor_pos: Option<(f32, f32)>,
    hovered_rgb: Option<(u8, u8, u8)>,
}

impl Default for ColorPickerOverlayView {
    fn default() -> Self {
        Self::new()
    }
}

impl ColorPickerOverlayView {
    /// Create an idle [`ColorPickerOverlayView`] before the first pointer entry.
    pub fn new() -> Self {
        Self { cursor_pos: None, hovered_rgb: None }
    }

    /// Update cursor position in physical pixels and the directly sampled `(r, g, b)` color.
    /// Returns `true` if redraw is needed.
    pub fn on_motion(&mut self, phys_x: f32, phys_y: f32, rgb: (u8, u8, u8)) -> bool {
        let next_pos = Some((phys_x, phys_y));
        let next_rgb = Some(rgb);
        if self.cursor_pos == next_pos && self.hovered_rgb == next_rgb {
            return false;
        }
        self.cursor_pos = next_pos;
        self.hovered_rgb = next_rgb;
        true
    }

    /// Currently hovered pixel color `(r, g, b)` in sRGB, if the pointer has entered.
    pub fn hovered_rgb(&self) -> Option<(u8, u8, u8)> {
        self.hovered_rgb
    }

    /// Current pointer position in physical pixels, if the pointer has entered.
    pub fn cursor_pos(&self) -> Option<(f32, f32)> {
        self.cursor_pos
    }

    /// Compute the top-left `(x, y)` of the floating color pill near `(cx, cy)`,
    /// flipping left/up when near the right or bottom edge of `(width, height)`.
    pub fn pill_position(
        cx: f32,
        cy: f32,
        pill_w: f32,
        pill_h: f32,
        width: f32,
        height: f32,
        scale: f32,
    ) -> (f32, f32) {
        let s = scale.max(0.5);
        let offset = 18.0 * s;
        let margin = 8.0 * s;

        let x = cx + offset;
        let x = if x + pill_w + margin > width {
            (cx - pill_w - offset).max(margin)
        } else {
            x.max(margin)
        };

        let y = cy + offset;
        let y = if y + pill_h + margin > height {
            (cy - pill_h - offset).max(margin)
        } else {
            y.max(margin)
        };

        (x, y)
    }

    /// Render the subtle crosshair and floating color preview pill into the active frame
    /// (argument order matches `ScreenshotOverlayView::render`). When `cursor_pos` is `None`
    /// (before first pointer entry), renders a subtle centered
    /// `"Click a pixel to pick color · Esc to cancel"` hint pill.
    pub fn render(
        &self,
        config: &ShellConfig,
        width: f32,
        height: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        let s = scale.max(0.5);
        let theme = &config.theme;

        let (Some((cx, cy)), Some(rgb)) = (self.cursor_pos, self.hovered_rgb) else {
            render_idle_hint(config, width, height, s, renderer, text);
            return;
        };

        render_crosshair(cx, cy, s, renderer);

        let hex = format_hex_rgb(rgb);
        let shaped = text.shape_line(&hex, &theme.font, 13.0 * s, true, None);
        let pad_x = 10.0 * s;
        let pad_y = 7.0 * s;
        let gap = 8.0 * s;
        let swatch_size = 16.0 * s;
        let content_h = swatch_size.max(shaped.height);
        let pill_w = pad_x + swatch_size + gap + shaped.width + pad_x;
        let pill_h = pad_y + content_h + pad_y;
        let (pill_x, pill_y) = Self::pill_position(cx, cy, pill_w, pill_h, width, height, s);

        renderer.sync_text_atlas(text);
        renderer.draw_rounded_rect(
            RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
            pill_style(theme.surface, theme.accent, 8.0 * s, s),
        );

        let swatch_x = pill_x + pad_x;
        let swatch_y = pill_y + (pill_h - swatch_size) * 0.5;
        renderer.draw_rounded_rect(
            RectF {
                x: swatch_x,
                y: swatch_y,
                width: swatch_size,
                height: swatch_size,
            },
            RoundedRectStyle {
                fill: Rgba::rgb(rgb.0, rgb.1, rgb.2),
                radius: 4.0 * s,
                border_width: (1.0 * s).max(1.0),
                border_color: theme.accent,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );

        let text_x = swatch_x + swatch_size + gap;
        let text_y = pill_y + (pill_h - shaped.height) * 0.5;
        renderer.draw_text(text_x, text_y, &shaped, theme.text);
    }
}

/// Format an `(r, g, b)` sRGB color tuple as uppercase `#RRGGBB`.
pub fn format_hex_rgb(rgb: (u8, u8, u8)) -> String {
    let (r, g, b) = rgb;
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn render_crosshair(cx: f32, cy: f32, s: f32, renderer: &mut GlesRenderer) {
    let dark = Rgba::new(0, 0, 0, 200);
    let light = Rgba::new(255, 255, 255, 235);

    // Outer dark ring.
    let outer_r = 11.0 * s;
    renderer.draw_rounded_rect(
        RectF {
            x: cx - outer_r,
            y: cy - outer_r,
            width: outer_r * 2.0,
            height: outer_r * 2.0,
        },
        ring_style(outer_r, (2.0 * s).max(1.5), dark),
    );

    // Inner light ring.
    let inner_r = 9.0 * s;
    renderer.draw_rounded_rect(
        RectF {
            x: cx - inner_r,
            y: cy - inner_r,
            width: inner_r * 2.0,
            height: inner_r * 2.0,
        },
        ring_style(inner_r, (1.5 * s).max(1.0), light),
    );

    // 4 short ticks framing the crosshair outside the outer ring.
    let tick_gap = 12.5 * s;
    let tick_len = 6.0 * s;
    let tick_thick = (3.5 * s).max(3.0);
    let tick_border = (1.0 * s).max(1.0);
    let tick_style = RoundedRectStyle {
        fill: light,
        radius: 0.5 * s,
        border_width: tick_border,
        border_color: dark,
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: Rgba::new(0, 0, 0, 0),
    };

    let ticks = [
        // Top
        RectF {
            x: cx - tick_thick * 0.5,
            y: cy - tick_gap - tick_len,
            width: tick_thick,
            height: tick_len,
        },
        // Bottom
        RectF {
            x: cx - tick_thick * 0.5,
            y: cy + tick_gap,
            width: tick_thick,
            height: tick_len,
        },
        // Left
        RectF {
            x: cx - tick_gap - tick_len,
            y: cy - tick_thick * 0.5,
            width: tick_len,
            height: tick_thick,
        },
        // Right
        RectF {
            x: cx + tick_gap,
            y: cy - tick_thick * 0.5,
            width: tick_len,
            height: tick_thick,
        },
    ];
    for rect in ticks {
        renderer.draw_rounded_rect(rect, tick_style);
    }
}

fn render_idle_hint(
    config: &ShellConfig,
    width: f32,
    height: f32,
    s: f32,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;
    let shaped = text.shape_line(IDLE_HINT, &theme.font, 13.0 * s, false, None);
    let pad_x = 18.0 * s;
    let pad_y = 10.0 * s;
    let pill_w = shaped.width + 2.0 * pad_x;
    let pill_h = shaped.height + 2.0 * pad_y;
    let pill_x = (width - pill_w) * 0.5;
    let pill_y = (height - pill_h) * 0.5;

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        pill_style(theme.surface, theme.accent, 10.0 * s, s),
    );
    renderer.draw_text(pill_x + pad_x, pill_y + pad_y, &shaped, theme.text);
}

fn ring_style(radius: f32, border_width: f32, border_color: Rgba) -> RoundedRectStyle {
    RoundedRectStyle {
        fill: Rgba::new(0, 0, 0, 0),
        radius,
        border_width,
        border_color,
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
    fn format_hex_rgb_formats_uppercase_hex() {
        assert_eq!(format_hex_rgb((0, 0, 0)), "#000000");
        assert_eq!(format_hex_rgb((255, 255, 255)), "#FFFFFF");
        assert_eq!(format_hex_rgb((10, 171, 205)), "#0AABCD");
        assert_eq!(format_hex_rgb((107, 164, 255)), "#6BA4FF");
    }

    #[test]
    fn pill_position_flips_away_from_right_and_bottom_edges() {
        let pill_w = 120.0;
        let pill_h = 32.0;
        let width = 1920.0;
        let height = 1080.0;

        // Interior: places pill at (+18, +18) from cursor.
        assert_eq!(
            ColorPickerOverlayView::pill_position(100.0, 200.0, pill_w, pill_h, width, height, 1.0),
            (118.0, 218.0)
        );

        // Near right edge: flips left of cursor.
        assert_eq!(
            ColorPickerOverlayView::pill_position(
                1850.0, 200.0, pill_w, pill_h, width, height, 1.0
            ),
            (1850.0 - pill_w - 18.0, 218.0)
        );

        // Near bottom edge: flips above cursor.
        assert_eq!(
            ColorPickerOverlayView::pill_position(
                100.0, 1050.0, pill_w, pill_h, width, height, 1.0
            ),
            (118.0, 1050.0 - pill_h - 18.0)
        );

        // Near bottom-right corner at 2x scale: flips both left and up.
        assert_eq!(
            ColorPickerOverlayView::pill_position(
                1860.0, 1050.0, pill_w, pill_h, width, height, 2.0
            ),
            (1860.0 - pill_w - 36.0, 1050.0 - pill_h - 36.0)
        );

        // Flip clamped to margin if viewport is narrower than pill + offset.
        assert_eq!(
            ColorPickerOverlayView::pill_position(40.0, 30.0, 120.0, 32.0, 100.0, 50.0, 1.0),
            (8.0, 8.0)
        );
    }

    #[test]
    fn color_picker_on_motion_tracks_cursor_and_rgb() {
        let mut view = ColorPickerOverlayView::default();
        assert_eq!(view.cursor_pos(), None);
        assert_eq!(view.hovered_rgb(), None);

        // First motion updates both cursor and color and requests redraw.
        assert!(view.on_motion(42.5, 99.0, (12, 34, 56)));
        assert_eq!(view.cursor_pos(), Some((42.5, 99.0)));
        assert_eq!(view.hovered_rgb(), Some((12, 34, 56)));

        // Identical position and color does not require redraw.
        assert!(!view.on_motion(42.5, 99.0, (12, 34, 56)));

        // Same position with a different sampled color requests redraw.
        assert!(view.on_motion(42.5, 99.0, (12, 34, 57)));
        assert_eq!(view.hovered_rgb(), Some((12, 34, 57)));

        // Different position with the same color requests redraw.
        assert!(view.on_motion(43.0, 99.0, (12, 34, 57)));
        assert_eq!(view.cursor_pos(), Some((43.0, 99.0)));
    }
}
