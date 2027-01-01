use crate::{
    config::{Rgba, ShellConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
};

pub const CONFIG_ERROR_BANNER_MAX_LINES: usize = 3;

#[derive(Clone, Debug, Default)]
pub struct ConfigErrorBannerView {
    hovered: bool,
}

impl ConfigErrorBannerView {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_hovered(&mut self, hovered: bool) -> bool {
        let changed = self.hovered != hovered;
        self.hovered = hovered;
        changed
    }

    /// Preferred logical height for `error_count` errors (0 if empty).
    pub fn preferred_height(error_count: usize) -> u32 {
        if error_count == 0 {
            return 0;
        }
        let visible_lines = error_count.min(CONFIG_ERROR_BANNER_MAX_LINES) as u32;
        let extra = if error_count > CONFIG_ERROR_BANNER_MAX_LINES { 16 } else { 0 };
        16 + 20 + visible_lines * 18 + extra
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        config: &ShellConfig,
        errors: &[String],
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        if errors.is_empty() || phys_w <= 0.0 || phys_h <= 0.0 {
            return;
        }

        let s = scale.max(0.5);
        let theme = &config.theme;
        let pad_x = 16.0 * s;
        let pad_y = 8.0 * s;
        let header_h = 20.0 * s;
        let line_h = 18.0 * s;
        let border_h = (2.0 * s).max(1.0);

        let bg = if self.hovered { Rgba::new(68, 22, 30, 248) } else { Rgba::new(56, 16, 22, 242) };

        let dot_d = 8.0 * s;
        let dot_gap = 8.0 * s;
        let title_str = format!("Config error ({})", errors.len());
        let dismiss_str = "Click to dismiss";

        let line_max_w = (phys_w - pad_x * 2.0).max(40.0);
        let visible_count = errors.len().min(CONFIG_ERROR_BANNER_MAX_LINES);
        let (dismiss_shaped, title_shaped, line_shapes, extra_shaped) = {
            let mut attempts = 0u8;
            loop {
                let gen_before = text.atlas().generation();
                let dismiss_shaped =
                    text.shape_line(dismiss_str, &theme.font, 11.5 * s, false, None);
                let title_max_w =
                    (phys_w - pad_x * 2.0 - dot_d - dot_gap - dismiss_shaped.width - 12.0 * s)
                        .max(40.0);
                let title_display = truncate_single_line_to_width(
                    &title_str,
                    &theme.font,
                    13.0 * s,
                    true,
                    title_max_w,
                    text,
                );
                let title_shaped =
                    text.shape_line(&title_display, &theme.font, 13.0 * s, true, None);

                let mut line_shapes = Vec::with_capacity(visible_count);
                for err in &errors[..visible_count] {
                    let prefixed = format!("• {err}");
                    let display = truncate_single_line_to_width(
                        &prefixed,
                        &theme.font,
                        12.0 * s,
                        false,
                        line_max_w,
                        text,
                    );
                    line_shapes.push(text.shape_line(&display, &theme.font, 12.0 * s, false, None));
                }

                let extra_shaped = if errors.len() > CONFIG_ERROR_BANNER_MAX_LINES {
                    let remaining = errors.len() - CONFIG_ERROR_BANNER_MAX_LINES;
                    let more_str = format!("+{remaining} more — check tema logs");
                    let display = truncate_single_line_to_width(
                        &more_str,
                        &theme.font,
                        11.5 * s,
                        false,
                        line_max_w,
                        text,
                    );
                    Some(text.shape_line(&display, &theme.font, 11.5 * s, false, None))
                } else {
                    None
                };

                attempts += 1;
                if text.atlas().generation() == gen_before || attempts >= 4 {
                    break (dismiss_shaped, title_shaped, line_shapes, extra_shaped);
                }
            }
        };

        renderer.sync_text_atlas(text);

        renderer.draw_rounded_rect(
            RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
            RoundedRectStyle {
                fill: bg,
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
                y: (phys_h - border_h).max(0.0),
                width: phys_w,
                height: border_h,
            },
            RoundedRectStyle {
                fill: theme.danger,
                radius: 0.0,
                border_width: 0.0,
                border_color: Rgba::new(0, 0, 0, 0),
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );

        let header_cy = pad_y + header_h * 0.5;
        renderer.draw_rounded_rect(
            RectF {
                x: pad_x,
                y: header_cy - dot_d * 0.5,
                width: dot_d,
                height: dot_d,
            },
            RoundedRectStyle {
                fill: theme.danger,
                radius: dot_d * 0.5,
                border_width: 0.0,
                border_color: Rgba::new(0, 0, 0, 0),
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
        renderer.draw_text(
            pad_x + dot_d + dot_gap,
            header_cy - title_shaped.height * 0.5,
            &title_shaped,
            theme.danger,
        );
        renderer.draw_text(
            (phys_w - pad_x - dismiss_shaped.width).max(pad_x),
            header_cy - dismiss_shaped.height * 0.5,
            &dismiss_shaped,
            theme.muted,
        );

        for (idx, shaped) in line_shapes.iter().enumerate() {
            let row_cy = pad_y + header_h + (idx as f32 + 0.5) * line_h;
            renderer.draw_text(pad_x, row_cy - shaped.height * 0.5, shaped, theme.text);
        }

        if let Some(shaped) = extra_shaped.as_ref() {
            let extra_cy = pad_y + header_h + (visible_count as f32) * line_h + 8.0 * s;
            renderer.draw_text(pad_x, extra_cy - shaped.height * 0.5, shaped, theme.muted);
        }
    }
}

fn truncate_single_line_to_width(
    raw: &str,
    font: &str,
    font_size_px: f32,
    bold: bool,
    max_width: f32,
    text: &mut TextEngine,
) -> String {
    let single_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() || max_width <= 0.0 {
        return single_line;
    }
    if text
        .shape_line(&single_line, font, font_size_px, bold, None)
        .width
        <= max_width
    {
        return single_line;
    }

    let chars: Vec<char> = single_line.chars().collect();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_height_scales_with_error_count_and_caps_at_max_lines() {
        assert_eq!(ConfigErrorBannerView::preferred_height(0), 0);
        assert_eq!(ConfigErrorBannerView::preferred_height(1), 54);
        assert_eq!(ConfigErrorBannerView::preferred_height(2), 72);
        assert_eq!(ConfigErrorBannerView::preferred_height(3), 90);
        assert_eq!(ConfigErrorBannerView::preferred_height(7), 106);

        let mut view = ConfigErrorBannerView::new();
        assert!(view.set_hovered(true));
        assert!(!view.set_hovered(true));
        assert!(view.set_hovered(false));
    }
}
