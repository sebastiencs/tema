use std::time::{Duration, Instant};

use crate::{
    config::{BarPosition, Rgba, ShellConfig},
    render::{GlesRenderer, GlesTexture, RectF, RoundedRectStyle, TextEngine},
    ui::{anim::CubicBezier, layout::fade_rgba},
};

pub const FEEDBACK_CARD_LOGICAL_W: f32 = 248.0;
pub const FEEDBACK_CARD_LOGICAL_H: f32 = 186.0;
pub const FEEDBACK_CARD_MARGIN: f32 = 14.0;
pub const FEEDBACK_FLASH_DURATION: Duration = Duration::from_millis(260);
pub const FEEDBACK_FLY_START: Duration = Duration::from_millis(40);
pub const FEEDBACK_FLY_END: Duration = Duration::from_millis(360);
pub const FEEDBACK_HOLD_UNTIL: Duration = Duration::from_millis(8360);
pub const FEEDBACK_TOTAL_DURATION: Duration = Duration::from_millis(8620);
pub const FEEDBACK_DISMISS_DURATION: Duration = Duration::from_millis(220);

pub const COUNTDOWN_LOGICAL_W: u32 = 96;
pub const COUNTDOWN_LOGICAL_H: u32 = 36;
pub const COUNTDOWN_TOP_MARGIN: i32 = 18;
pub const COUNTDOWN_HIDE_LEAD: Duration = Duration::from_millis(120);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeedbackPhase {
    FlashAndShrink,
    CardHold,
    CardDismissing,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotFeedbackAction {
    OpenFile,
    Edit,
}

#[derive(Clone, Debug)]
pub struct ScreenshotFeedbackView {
    /// Captured region in output-local physical pixels at `source_scale`, or `None` for full output.
    source_rect: Option<RectF>,
    source_scale: f32,
    started_at: Instant,
    dismissed_at: Option<Instant>,
    hovered: bool,
    hover_paused_at: Option<Instant>,
    hover_paused_total: Duration,
    edit_hovered: bool,
    edit_button_rect: Option<RectF>,
}

impl ScreenshotFeedbackView {
    pub fn new(source_rect: Option<RectF>, source_scale: f32, now: Instant) -> Self {
        Self {
            source_rect,
            source_scale,
            started_at: now,
            dismissed_at: None,
            hovered: false,
            hover_paused_at: None,
            hover_paused_total: Duration::ZERO,
            edit_hovered: false,
            edit_button_rect: None,
        }
    }

    fn effective_elapsed(&self, now: Instant) -> Duration {
        let raw_elapsed = now.saturating_duration_since(self.started_at);
        if raw_elapsed < FEEDBACK_FLY_END {
            return raw_elapsed;
        }
        let paused_current = self
            .hover_paused_at
            .map(|p| now.saturating_duration_since(p))
            .unwrap_or(Duration::ZERO);
        let total_paused = self.hover_paused_total.saturating_add(paused_current);
        let adjusted = raw_elapsed.saturating_sub(total_paused);
        if self.hovered && self.dismissed_at.is_none() {
            adjusted
                .max(FEEDBACK_FLY_END)
                .min(FEEDBACK_HOLD_UNTIL.saturating_sub(Duration::from_millis(1)))
        } else {
            adjusted.max(FEEDBACK_FLY_END)
        }
    }

    pub fn phase(&self, now: Instant) -> FeedbackPhase {
        if let Some(d) = self.dismissed_at {
            if now.saturating_duration_since(d) >= FEEDBACK_DISMISS_DURATION {
                return FeedbackPhase::Finished;
            }
            return FeedbackPhase::CardDismissing;
        }

        let elapsed = self.effective_elapsed(now);
        if elapsed < FEEDBACK_FLY_END {
            FeedbackPhase::FlashAndShrink
        } else if elapsed < FEEDBACK_HOLD_UNTIL {
            FeedbackPhase::CardHold
        } else if elapsed < FEEDBACK_TOTAL_DURATION {
            FeedbackPhase::CardDismissing
        } else {
            FeedbackPhase::Finished
        }
    }

    pub fn is_finished(&self, now: Instant) -> bool {
        self.phase(now) == FeedbackPhase::Finished
    }

    pub fn is_card_interactive(&self, now: Instant) -> bool {
        matches!(self.phase(now), FeedbackPhase::CardHold)
    }

    pub fn needs_animation_frame(&self, now: Instant) -> bool {
        matches!(self.phase(now), FeedbackPhase::FlashAndShrink | FeedbackPhase::CardDismissing)
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        match self.phase(now) {
            FeedbackPhase::FlashAndShrink => Some(self.started_at + FEEDBACK_FLY_END),
            FeedbackPhase::CardHold => {
                if self.hovered {
                    None
                } else {
                    Some(self.started_at + FEEDBACK_HOLD_UNTIL + self.hover_paused_total)
                }
            }
            FeedbackPhase::CardDismissing => Some(match self.dismissed_at {
                Some(d) => d + FEEDBACK_DISMISS_DURATION,
                None => self.started_at + FEEDBACK_TOTAL_DURATION + self.hover_paused_total,
            }),
            FeedbackPhase::Finished => Some(now),
        }
    }

    pub fn dismiss(&mut self, now: Instant) {
        if self.dismissed_at.is_none() && self.phase(now) != FeedbackPhase::Finished {
            self.dismissed_at = Some(now);
        }
    }

    pub fn set_hovered(&mut self, hovered: bool) -> bool {
        self.set_hovered_at(hovered, Instant::now())
    }

    pub fn set_hovered_at(&mut self, hovered: bool, now: Instant) -> bool {
        let mut changed = self.hovered != hovered;
        if hovered && !self.hovered {
            if self.dismissed_at.is_none() {
                self.hover_paused_at = Some(now.max(self.started_at + FEEDBACK_FLY_END));
            }
        } else if !hovered && self.hovered {
            if let Some(paused_at) = self.hover_paused_at.take() {
                self.hover_paused_total = self
                    .hover_paused_total
                    .saturating_add(now.saturating_duration_since(paused_at));
            }
        }
        self.hovered = hovered;
        if !hovered && self.edit_hovered {
            self.edit_hovered = false;
            changed = true;
        }
        changed
    }

    pub fn set_pointer_pos(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next = self
            .edit_button_rect
            .is_some_and(|r| rect_contains(r, phys_x, phys_y));
        let changed = self.edit_hovered != next;
        self.edit_hovered = next;
        changed
    }

    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> ScreenshotFeedbackAction {
        if self
            .edit_button_rect
            .is_some_and(|r| rect_contains(r, phys_x, phys_y))
        {
            ScreenshotFeedbackAction::Edit
        } else {
            ScreenshotFeedbackAction::OpenFile
        }
    }

    pub fn card_logical_rect(
        logical_w: u32,
        logical_h: u32,
        bar_position: BarPosition,
        bar_height: u32,
    ) -> (i32, i32, i32, i32) {
        let bottom_gap = match bar_position {
            BarPosition::Bottom => bar_height as f32 + FEEDBACK_CARD_MARGIN,
            BarPosition::Top => FEEDBACK_CARD_MARGIN,
        };
        let x = (logical_w as f32 - FEEDBACK_CARD_LOGICAL_W - FEEDBACK_CARD_MARGIN).max(0.0);
        let y = (logical_h as f32 - FEEDBACK_CARD_LOGICAL_H - bottom_gap).max(0.0);
        (
            x.round() as i32,
            y.round() as i32,
            FEEDBACK_CARD_LOGICAL_W.round() as i32,
            FEEDBACK_CARD_LOGICAL_H.round() as i32,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        bar_position: BarPosition,
        bar_height: u32,
        thumbnail: Option<&GlesTexture>,
        now: Instant,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        let phase = self.phase(now);
        if phase != FeedbackPhase::CardHold || phys_w <= 0.0 || phys_h <= 0.0 {
            self.edit_button_rect = None;
        }
        if phase == FeedbackPhase::Finished || phys_w <= 0.0 || phys_h <= 0.0 {
            return;
        }

        let s = scale.max(0.5);
        let logical_w = (phys_w / s).round().max(1.0) as u32;
        let logical_h = (phys_h / s).round().max(1.0) as u32;
        let (cx, cy, cw, ch) =
            Self::card_logical_rect(logical_w, logical_h, bar_position, bar_height);
        let card_rect = RectF {
            x: cx as f32 * s,
            y: cy as f32 * s,
            width: cw as f32 * s,
            height: ch as f32 * s,
        };

        let pad = 8.0 * s;
        let footer_h = 28.0 * s;
        let preview_h = (card_rect.height - pad * 2.0 - footer_h).max(1.0);
        let preview_w = (card_rect.width - pad * 2.0).max(1.0);
        let preview_slot = RectF {
            x: card_rect.x + pad,
            y: card_rect.y + pad,
            width: preview_w,
            height: preview_h,
        };

        let src_rect = match self.source_rect {
            Some(r) => {
                let ratio = s / self.source_scale.max(0.5);
                let x = (r.x * ratio).clamp(0.0, phys_w);
                let y = (r.y * ratio).clamp(0.0, phys_h);
                let width = (r.width * ratio).clamp(0.0, (phys_w - x).max(0.0));
                let height = (r.height * ratio).clamp(0.0, (phys_h - y).max(0.0));
                RectF { x, y, width, height }
            }
            None => RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
        };

        let theme = &config.theme;
        let elapsed = self.effective_elapsed(now);

        match phase {
            FeedbackPhase::FlashAndShrink => {
                if elapsed < FEEDBACK_FLASH_DURATION {
                    let t = (elapsed.as_secs_f32() / FEEDBACK_FLASH_DURATION.as_secs_f32())
                        .clamp(0.0, 1.0);
                    let intensity = if t < 0.18 {
                        t / 0.18
                    } else {
                        1.0 - CubicBezier::EASE_OUT_EXPO.sample((t - 0.18) / 0.82)
                    }
                    .clamp(0.0, 1.0);

                    let fill_alpha = (72.0 * intensity).round().clamp(0.0, 72.0) as u8;
                    let border_alpha = (220.0 * intensity).round().clamp(0.0, 220.0) as u8;
                    renderer.draw_rounded_rect(
                        src_rect,
                        RoundedRectStyle {
                            fill: Rgba::new(
                                theme.highlight.r,
                                theme.highlight.g,
                                theme.highlight.b,
                                fill_alpha,
                            ),
                            radius: 0.0,
                            border_width: (2.0 * s).max(1.0),
                            border_color: Rgba::new(
                                theme.highlight.r,
                                theme.highlight.g,
                                theme.highlight.b,
                                border_alpha,
                            ),
                            shadow_radius: 0.0,
                            shadow_offset_y: 0.0,
                            shadow_color: Rgba::new(0, 0, 0, 0),
                        },
                    );
                }

                if elapsed >= FEEDBACK_FLY_START {
                    let target_rect = match thumbnail {
                        Some(tex) => fit_aspect_rect(preview_slot, tex.width(), tex.height()),
                        None => preview_slot,
                    };
                    let fly_span = (FEEDBACK_FLY_END - FEEDBACK_FLY_START)
                        .as_secs_f32()
                        .max(0.001);
                    let raw_u =
                        ((elapsed - FEEDBACK_FLY_START).as_secs_f32() / fly_span).clamp(0.0, 1.0);
                    let u = CubicBezier::EASE_OUT_CUBIC.sample(raw_u);
                    let fly_rect = RectF {
                        x: lerp(src_rect.x, target_rect.x, u),
                        y: lerp(src_rect.y, target_rect.y, u),
                        width: lerp(src_rect.width, target_rect.width, u),
                        height: lerp(src_rect.height, target_rect.height, u),
                    };
                    let radius = 7.0 * s;

                    renderer.draw_rounded_rect(
                        fly_rect,
                        RoundedRectStyle {
                            fill: fade_rgba(theme.surface, 0.92),
                            radius,
                            border_width: 0.0,
                            border_color: Rgba::new(0, 0, 0, 0),
                            shadow_radius: 14.0 * s * u,
                            shadow_offset_y: 4.0 * s * u,
                            shadow_color: Rgba::new(0, 0, 0, (100.0 * u).round() as u8),
                        },
                    );
                    if let Some(tex) = thumbnail {
                        renderer.draw_texture(fly_rect, radius, tex, Rgba::new(255, 255, 255, 240));
                    }
                    renderer.draw_rounded_rect(
                        fly_rect,
                        RoundedRectStyle {
                            fill: Rgba::new(0, 0, 0, 0),
                            radius,
                            border_width: (1.5 * s).max(1.0),
                            border_color: fade_rgba(theme.highlight, 0.85),
                            shadow_radius: 0.0,
                            shadow_offset_y: 0.0,
                            shadow_color: Rgba::new(0, 0, 0, 0),
                        },
                    );
                }
            }
            FeedbackPhase::CardHold | FeedbackPhase::CardDismissing => {
                let (alpha, translate_x) = if phase == FeedbackPhase::CardHold {
                    (1.0_f32, 0.0_f32)
                } else {
                    let t = match self.dismissed_at {
                        Some(d) => {
                            now.saturating_duration_since(d).as_secs_f32()
                                / FEEDBACK_DISMISS_DURATION.as_secs_f32()
                        }
                        None => {
                            elapsed.saturating_sub(FEEDBACK_HOLD_UNTIL).as_secs_f32()
                                / (FEEDBACK_TOTAL_DURATION - FEEDBACK_HOLD_UNTIL).as_secs_f32()
                        }
                    }
                    .clamp(0.0, 1.0);
                    let alpha = (1.0 - CubicBezier::EASE_OUT_CUBIC.sample(t)).clamp(0.0, 1.0);
                    (alpha, 16.0 * s * (1.0 - alpha))
                };

                let card = RectF { x: card_rect.x + translate_x, ..card_rect };
                let slot = RectF { x: preview_slot.x + translate_x, ..preview_slot };
                let border_color =
                    fade_rgba(if self.hovered { theme.highlight } else { theme.accent }, alpha);

                renderer.draw_rounded_rect(
                    card,
                    RoundedRectStyle {
                        fill: fade_rgba(theme.background, 0.94 * alpha),
                        radius: 12.0 * s,
                        border_width: (1.0 * s).max(1.0),
                        border_color,
                        shadow_radius: 16.0 * s,
                        shadow_offset_y: 4.0 * s,
                        shadow_color: fade_rgba(Rgba::new(0, 0, 0, 110), alpha),
                    },
                );

                renderer.draw_rounded_rect(
                    slot,
                    RoundedRectStyle {
                        fill: fade_rgba(theme.surface, alpha),
                        radius: 7.0 * s,
                        border_width: (1.0 * s).max(1.0),
                        border_color: fade_rgba(theme.accent, 0.6 * alpha),
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );

                if let Some(tex) = thumbnail {
                    let fitted = fit_aspect_rect(slot, tex.width(), tex.height());
                    renderer.draw_texture(
                        fitted,
                        7.0 * s,
                        tex,
                        fade_rgba(Rgba::rgb(255, 255, 255), alpha),
                    );
                }

                let footer_top = slot.y + slot.height;
                let footer_cy = footer_top + (card.y + card.height - footer_top) * 0.5;
                let dot_d = 6.0 * s;
                let dot_x = slot.x + 2.0 * s;
                let btn_rect =
                    edit_button_rect_for(phys_w, phys_h, scale, bar_position, bar_height);
                if phase == FeedbackPhase::CardHold {
                    self.edit_button_rect = Some(btn_rect);
                }
                let edit_rect = RectF { x: btn_rect.x + translate_x, ..btn_rect };

                let (saved_shaped, edit_shaped) = {
                    let mut attempts = 0u8;
                    loop {
                        let gen_before = text.atlas().generation();
                        let saved =
                            text.shape_line("Saved · Copied", &theme.font, 11.5 * s, true, None);
                        let edit = text.shape_line("Edit", &theme.font, 10.5 * s, true, None);
                        attempts += 1;
                        if text.atlas().generation() == gen_before || attempts >= 4 {
                            break (saved, edit);
                        }
                    }
                };

                let edit_active = self.edit_hovered && phase == FeedbackPhase::CardHold;
                let edit_fill = if edit_active {
                    fade_rgba(theme.highlight, 0.28 * alpha)
                } else {
                    fade_rgba(theme.surface, 0.92 * alpha)
                };
                let edit_border = if edit_active {
                    fade_rgba(theme.highlight, alpha)
                } else {
                    fade_rgba(theme.accent, 0.75 * alpha)
                };
                let edit_text_color = if edit_active {
                    fade_rgba(theme.text, alpha)
                } else {
                    fade_rgba(theme.text, 0.92 * alpha)
                };

                renderer.sync_text_atlas(text);
                renderer.draw_rounded_rect(
                    RectF {
                        x: dot_x,
                        y: footer_cy - dot_d * 0.5,
                        width: dot_d,
                        height: dot_d,
                    },
                    RoundedRectStyle {
                        fill: fade_rgba(theme.success, alpha),
                        radius: dot_d * 0.5,
                        border_width: 0.0,
                        border_color: Rgba::new(0, 0, 0, 0),
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );
                renderer.draw_text(
                    dot_x + dot_d + 6.0 * s,
                    footer_cy - saved_shaped.height * 0.5,
                    &saved_shaped,
                    fade_rgba(theme.text, alpha),
                );
                renderer.draw_rounded_rect(
                    edit_rect,
                    RoundedRectStyle {
                        fill: edit_fill,
                        radius: edit_rect.height * 0.5,
                        border_width: (1.0 * s).max(1.0),
                        border_color: edit_border,
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    },
                );
                renderer.draw_text(
                    edit_rect.x + (edit_rect.width - edit_shaped.width) * 0.5,
                    edit_rect.y + (edit_rect.height - edit_shaped.height) * 0.5,
                    &edit_shaped,
                    edit_text_color,
                );
            }
            FeedbackPhase::Finished => {}
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ScreenshotCountdownView {
    capture_at: Instant,
}

impl ScreenshotCountdownView {
    pub fn new(capture_at: Instant) -> Self {
        Self { capture_at }
    }

    pub fn capture_at(&self) -> Instant {
        self.capture_at
    }

    /// Whole seconds remaining (`1`, `2`, ...), or `0` once inside the hide lead window.
    pub fn display_secs(&self, now: Instant) -> u64 {
        if self.should_hide(now) {
            return 0;
        }
        let rem_ms = self.capture_at.saturating_duration_since(now).as_millis();
        ((rem_ms + 999) / 1000) as u64
    }

    /// True once `capture_at - now <= COUNTDOWN_HIDE_LEAD` (overlay must be unmapped).
    pub fn should_hide(&self, now: Instant) -> bool {
        self.capture_at.saturating_duration_since(now) <= COUNTDOWN_HIDE_LEAD
    }

    /// Next instant the countdown display changes or must hide.
    pub fn next_wakeup(&self, now: Instant) -> Instant {
        let hide_at = self
            .capture_at
            .checked_sub(COUNTDOWN_HIDE_LEAD)
            .unwrap_or(self.capture_at);
        if now >= hide_at {
            return hide_at;
        }

        let secs = self.display_secs(now);
        if secs > 1 {
            self.capture_at
                .checked_sub(Duration::from_secs(secs - 1))
                .map_or(hide_at, |t| t.min(hide_at))
        } else {
            hide_at
        }
    }

    pub fn render(
        &self,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        now: Instant,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        let secs = self.display_secs(now);
        if secs == 0 || phys_w <= 0.0 || phys_h <= 0.0 {
            return;
        }

        let s = scale.max(0.5);
        let theme = &config.theme;
        let label = format!("{secs}s");
        let shaped = text.shape_line(&label, &theme.font, 13.0 * s, true, None);
        let dot_d = 7.0 * s;
        let gap = 8.0 * s;
        let content_w = dot_d + gap + shaped.width;
        let start_x = (phys_w - content_w) * 0.5;
        let dot_y = (phys_h - dot_d) * 0.5;
        let text_y = (phys_h - shaped.height) * 0.5;

        renderer.sync_text_atlas(text);
        renderer.draw_rounded_rect(
            RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
            RoundedRectStyle {
                fill: fade_rgba(theme.background, 0.92),
                radius: phys_h * 0.5,
                border_width: (1.0 * s).max(1.0),
                border_color: theme.highlight,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
        renderer.draw_rounded_rect(
            RectF { x: start_x, y: dot_y, width: dot_d, height: dot_d },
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
        renderer.draw_text(start_x + dot_d + gap, text_y, &shaped, theme.text);
    }
}

pub fn edit_button_rect_for(
    phys_w: f32,
    phys_h: f32,
    scale: f32,
    bar_position: BarPosition,
    bar_height: u32,
) -> RectF {
    let s = scale.max(0.5);
    let logical_w = (phys_w / s).round().max(1.0) as u32;
    let logical_h = (phys_h / s).round().max(1.0) as u32;
    let (cx, cy, cw, ch) =
        ScreenshotFeedbackView::card_logical_rect(logical_w, logical_h, bar_position, bar_height);
    let card_x = cx as f32 * s;
    let card_y = cy as f32 * s;
    let card_w = cw as f32 * s;
    let card_h = ch as f32 * s;
    let pad = 8.0 * s;
    let footer_h = 28.0 * s;
    let preview_h = (card_h - pad * 2.0 - footer_h).max(1.0);
    let footer_top = card_y + pad + preview_h;
    let footer_cy = footer_top + (card_y + card_h - footer_top) * 0.5;
    let btn_w = 46.0 * s;
    let btn_h = 20.0 * s;
    RectF {
        x: card_x + card_w - pad - btn_w,
        y: footer_cy - btn_h * 0.5,
        width: btn_w,
        height: btn_h,
    }
}

fn rect_contains(r: RectF, x: f32, y: f32) -> bool {
    x >= r.x && x <= r.x + r.width && y >= r.y && y <= r.y + r.height
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn fit_aspect_rect(container: RectF, tex_w: u32, tex_h: u32) -> RectF {
    if container.width <= 0.0 || container.height <= 0.0 || tex_w == 0 || tex_h == 0 {
        return container;
    }
    let tw = tex_w as f32;
    let th = tex_h as f32;
    let scale = (container.width / tw).min(container.height / th);
    let draw_w = tw * scale;
    let draw_h = th * scale;
    RectF {
        x: container.x + (container.width - draw_w) * 0.5,
        y: container.y + (container.height - draw_h) * 0.5,
        width: draw_w,
        height: draw_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_timeline_transitions_through_all_phases_and_early_dismiss() {
        let t0 = Instant::now();
        let view = ScreenshotFeedbackView::new(None, 1.0, t0);

        // FlashAndShrink: 0..360ms
        assert_eq!(view.phase(t0), FeedbackPhase::FlashAndShrink);
        assert!(!view.is_card_interactive(t0));
        assert!(view.needs_animation_frame(t0));
        assert!(!view.is_finished(t0));
        assert_eq!(view.next_deadline(t0), Some(t0 + FEEDBACK_FLY_END));

        let t_mid_fly = t0 + Duration::from_millis(200);
        assert_eq!(view.phase(t_mid_fly), FeedbackPhase::FlashAndShrink);
        assert!(view.needs_animation_frame(t_mid_fly));

        // CardHold: 360..3640ms
        let t_hold = t0 + FEEDBACK_FLY_END;
        assert_eq!(view.phase(t_hold), FeedbackPhase::CardHold);
        assert!(view.is_card_interactive(t_hold));
        assert!(!view.needs_animation_frame(t_hold));
        assert!(!view.is_finished(t_hold));
        assert_eq!(view.next_deadline(t_hold), Some(t0 + FEEDBACK_HOLD_UNTIL));

        // CardDismissing (natural): 3640..3900ms
        let t_dismiss = t0 + FEEDBACK_HOLD_UNTIL;
        assert_eq!(view.phase(t_dismiss), FeedbackPhase::CardDismissing);
        assert!(!view.is_card_interactive(t_dismiss));
        assert!(view.needs_animation_frame(t_dismiss));
        assert_eq!(view.next_deadline(t_dismiss), Some(t0 + FEEDBACK_TOTAL_DURATION));

        // Finished: >= 3900ms
        let t_done = t0 + FEEDBACK_TOTAL_DURATION;
        assert_eq!(view.phase(t_done), FeedbackPhase::Finished);
        assert!(!view.is_card_interactive(t_done));
        assert!(!view.needs_animation_frame(t_done));
        assert!(view.is_finished(t_done));
        assert_eq!(view.next_deadline(t_done), Some(t_done));

        // Early dismiss from CardHold
        let mut early = ScreenshotFeedbackView::new(
            Some(RectF { x: 10.0, y: 20.0, width: 300.0, height: 200.0 }),
            2.0,
            t0,
        );
        let t_click = t0 + Duration::from_millis(800);
        assert!(early.is_card_interactive(t_click));
        assert!(early.set_hovered(true));
        assert!(!early.set_hovered(true));

        early.dismiss(t_click);
        assert_eq!(early.phase(t_click), FeedbackPhase::CardDismissing);
        assert!(!early.is_card_interactive(t_click));
        assert!(early.needs_animation_frame(t_click));
        assert_eq!(early.next_deadline(t_click), Some(t_click + FEEDBACK_DISMISS_DURATION));

        // Second dismiss call should be a no-op
        let t_later = t_click + Duration::from_millis(50);
        early.dismiss(t_later);
        assert_eq!(early.next_deadline(t_later), Some(t_click + FEEDBACK_DISMISS_DURATION));

        let t_early_done = t_click + FEEDBACK_DISMISS_DURATION;
        assert_eq!(early.phase(t_early_done), FeedbackPhase::Finished);
        assert!(early.is_finished(t_early_done));
    }

    #[test]
    fn feedback_card_rect_respects_bottom_and_top_bar_position() {
        let bottom = ScreenshotFeedbackView::card_logical_rect(1920, 1080, BarPosition::Bottom, 38);
        let top = ScreenshotFeedbackView::card_logical_rect(1920, 1080, BarPosition::Top, 38);

        assert_eq!(
            bottom,
            (
                1920 - FEEDBACK_CARD_LOGICAL_W as i32 - FEEDBACK_CARD_MARGIN as i32,
                1080 - FEEDBACK_CARD_LOGICAL_H as i32 - 38 - FEEDBACK_CARD_MARGIN as i32,
                FEEDBACK_CARD_LOGICAL_W as i32,
                FEEDBACK_CARD_LOGICAL_H as i32,
            )
        );
        assert_eq!(
            top,
            (
                1920 - FEEDBACK_CARD_LOGICAL_W as i32 - FEEDBACK_CARD_MARGIN as i32,
                1080 - FEEDBACK_CARD_LOGICAL_H as i32 - FEEDBACK_CARD_MARGIN as i32,
                FEEDBACK_CARD_LOGICAL_W as i32,
                FEEDBACK_CARD_LOGICAL_H as i32,
            )
        );
        assert_eq!(top.1 - bottom.1, 38);
    }

    #[test]
    fn countdown_view_steps_seconds_and_hides_before_capture() {
        let t0 = Instant::now();
        let capture_at = t0 + Duration::from_secs(3);
        let view = ScreenshotCountdownView::new(capture_at);
        let hide_at = capture_at - COUNTDOWN_HIDE_LEAD;

        assert_eq!(view.capture_at(), capture_at);

        // 3.0s remaining -> 3s, wakeup at 2.0s remaining
        assert!(!view.should_hide(t0));
        assert_eq!(view.display_secs(t0), 3);
        assert_eq!(view.next_wakeup(t0), capture_at - Duration::from_secs(2));

        // 2.0s remaining -> 2s, wakeup at 1.0s remaining
        let t_2s = capture_at - Duration::from_secs(2);
        assert!(!view.should_hide(t_2s));
        assert_eq!(view.display_secs(t_2s), 2);
        assert_eq!(view.next_wakeup(t_2s), capture_at - Duration::from_secs(1));

        // 1.0s remaining -> 1s, wakeup at hide_at
        let t_1s = capture_at - Duration::from_secs(1);
        assert!(!view.should_hide(t_1s));
        assert_eq!(view.display_secs(t_1s), 1);
        assert_eq!(view.next_wakeup(t_1s), hide_at);

        // 150ms remaining -> still 1s, wakeup at hide_at
        let t_150ms = capture_at - Duration::from_millis(150);
        assert!(!view.should_hide(t_150ms));
        assert_eq!(view.display_secs(t_150ms), 1);
        assert_eq!(view.next_wakeup(t_150ms), hide_at);

        // 120ms remaining -> hide!
        let t_120ms = capture_at - Duration::from_millis(120);
        assert!(view.should_hide(t_120ms));
        assert_eq!(view.display_secs(t_120ms), 0);
        assert_eq!(view.next_wakeup(t_120ms), hide_at);

        // 0ms remaining (and past capture_at) -> hidden
        assert!(view.should_hide(capture_at));
        assert_eq!(view.display_secs(capture_at), 0);
        assert_eq!(view.next_wakeup(capture_at), hide_at);
    }

    #[test]
    fn feedback_hit_test_distinguishes_edit_button_and_open_file() {
        let t0 = Instant::now();
        let mut view = ScreenshotFeedbackView::new(None, 1.0, t0);
        let btn = edit_button_rect_for(1920.0, 1080.0, 1.0, BarPosition::Bottom, 38);

        // Before CardHold render caches the button rect, clicks default to OpenFile.
        assert_eq!(
            view.hit_test(btn.x + btn.width * 0.5, btn.y + btn.height * 0.5),
            ScreenshotFeedbackAction::OpenFile
        );
        assert!(!view.set_pointer_pos(btn.x + btn.width * 0.5, btn.y + btn.height * 0.5));

        // Simulate cached CardHold button rect.
        view.edit_button_rect = Some(btn);
        assert!(view.set_hovered(true));

        let inside_x = btn.x + btn.width * 0.5;
        let inside_y = btn.y + btn.height * 0.5;
        assert!(view.set_pointer_pos(inside_x, inside_y));
        assert!(!view.set_pointer_pos(inside_x, inside_y));
        assert!(view.edit_hovered);
        assert_eq!(view.hit_test(inside_x, inside_y), ScreenshotFeedbackAction::Edit);

        // Outside button (e.g. preview area of the card) -> OpenFile and unhover Edit button.
        let outside_x = btn.x - 24.0;
        let outside_y = btn.y - 40.0;
        assert!(view.set_pointer_pos(outside_x, outside_y));
        assert!(!view.edit_hovered);
        assert_eq!(view.hit_test(outside_x, outside_y), ScreenshotFeedbackAction::OpenFile);

        // Leaving the card clears both card hover and Edit button hover.
        assert!(view.set_pointer_pos(inside_x, inside_y));
        assert!(view.edit_hovered);
        assert!(view.set_hovered(false));
        assert!(!view.edit_hovered);
    }
}
