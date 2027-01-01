use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    audio::{AudioDevice, AudioState},
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::{
        anim::MotionFloat,
        control_center::SLIDER_SETTLE_HOLD,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
    },
};

pub const AUDIO_POPUP_LOGICAL_W: u32 = 332;
pub const AUDIO_POPUP_LOGICAL_H: u32 = 340;
pub const AUDIO_POPUP_MIN_LOGICAL_H: u32 = AUDIO_POPUP_LOGICAL_H;
pub const AUDIO_POPUP_MAX_LOGICAL_H: u32 = AUDIO_POPUP_LOGICAL_H;

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);
const MAX_VOLUME_PCT: u8 = 150;

const HIT_BODY_SLOT: HitId = HitId(u64::MAX - 1);
const BODY_UNBOUNDED_HEIGHT_LOGICAL: f32 = 4096.0;

const GLYPH_SPEAKER: &str = "\u{f057e}";
const GLYPH_SPEAKER_MUTED: &str = "\u{f0581}";
const GLYPH_MIC: &str = "\u{f036c}";
const GLYPH_MIC_MUTED: &str = "\u{f036d}";
const GLYPH_SETTINGS: &str = "\u{f0493}";

/// Active tab inside [`AudioPopupView`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AudioPopupTab {
    #[default]
    Output,
    Input,
    Apps,
}

/// Interactive slider inside [`AudioPopupView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPopupSlider {
    Output,
    Input,
    Stream(u32),
}

/// Interactive action emitted when clicking inside [`AudioPopupView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioPopupAction {
    SelectTab(AudioPopupTab),
    ToggleDefaultSinkMute,
    ToggleDefaultSourceMute,
    SetSinkVolume(u8),
    SetSourceVolume(u8),
    SelectSink(String),
    SelectSource(String),
    SetStreamVolume { node_id: u32, volume_pct: u8 },
    ToggleStreamMute(u32),
    OpenSoundSettings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SliderOverride {
    slider: AudioPopupSlider,
    pct: u8,
    /// `None` while actively dragging; `Some(deadline)` during optimistic settle hold.
    expires_at: Option<Instant>,
}

/// Tabbed audio mixer popup view (`Output | Input | Apps`) laid out with `taffy`
/// and painted via [`GlesRenderer`].
pub struct AudioPopupView {
    opened: bool,
    open_anim: MotionFloat,
    active_tab: AudioPopupTab,
    last_layout: LayoutOutput,
    body_layout: LayoutOutput,
    body_rect: Option<RectF>,
    scroll_offset: f32,
    max_scroll: f32,
    last_scale: f32,
    hit_actions: HashMap<HitId, AudioPopupAction>,
    slider_hits: HashMap<HitId, AudioPopupSlider>,
    slider_tracks: Vec<(AudioPopupSlider, RectF)>,
    slider_override: Option<SliderOverride>,
}

impl Default for AudioPopupView {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPopupView {
    /// Create a closed [`AudioPopupView`] defaulting to the `Output` tab.
    pub fn new() -> Self {
        Self {
            opened: false,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            active_tab: AudioPopupTab::default(),
            last_layout: LayoutOutput::default(),
            body_layout: LayoutOutput::default(),
            body_rect: None,
            scroll_offset: 0.0,
            max_scroll: 0.0,
            last_scale: 1.0,
            hit_actions: HashMap::new(),
            slider_hits: HashMap::new(),
            slider_tracks: Vec::new(),
            slider_override: None,
        }
    }

    /// Currently selected mixer tab.
    pub fn active_tab(&self) -> AudioPopupTab {
        self.active_tab
    }

    /// Switch the active mixer tab, resetting inner body scroll to the top.
    pub fn set_active_tab(&mut self, tab: AudioPopupTab) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.scroll_offset = 0.0;
        }
    }

    /// Fixed logical height across all tabs so the popup never jumps on tab switch.
    pub fn preferred_logical_height(&self, _audio: &AudioState) -> u32 {
        AUDIO_POPUP_LOGICAL_H
    }

    /// Scroll the inner tab body by `delta_px` physical pixels, returning `true` if offset changed.
    pub fn scroll_by(&mut self, delta_px: f32) -> bool {
        if !delta_px.is_finite() || self.max_scroll <= 0.0 {
            return false;
        }
        let next = (self.scroll_offset + delta_px).clamp(0.0, self.max_scroll);
        if (next - self.scroll_offset).abs() <= 0.01 {
            return false;
        }
        self.scroll_offset = next;
        true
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

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Hit-test interactive controls at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<AudioPopupAction> {
        let id = self
            .body_rect
            .filter(|clip| rect_contains(*clip, phys_x, phys_y))
            .and_then(|_| self.body_layout.hit_test(phys_x, phys_y))
            .or_else(|| self.last_layout.hit_test(phys_x, phys_y))?;
        if let Some(&slider) = self.slider_hits.get(&id) {
            let rect = self.track_rect_for(slider)?;
            let pct = slider_pct_for_x(rect, phys_x)?;
            return Some(match slider {
                AudioPopupSlider::Output => AudioPopupAction::SetSinkVolume(pct),
                AudioPopupSlider::Input => AudioPopupAction::SetSourceVolume(pct),
                AudioPopupSlider::Stream(node_id) => {
                    AudioPopupAction::SetStreamVolume { node_id, volume_pct: pct }
                }
            });
        }
        self.hit_actions.get(&id).cloned()
    }

    /// Identify which slider track contains physical coordinates `(phys_x, phys_y)`, if any.
    pub fn slider_at(&self, phys_x: f32, phys_y: f32) -> Option<AudioPopupSlider> {
        let id = self
            .body_rect
            .filter(|clip| rect_contains(*clip, phys_x, phys_y))
            .and_then(|_| self.body_layout.hit_test(phys_x, phys_y))
            .or_else(|| self.last_layout.hit_test(phys_x, phys_y))?;
        self.slider_hits.get(&id).copied()
    }

    /// Begin dragging `slider` at initial clamped percentage `pct`.
    pub fn begin_slider_drag(&mut self, slider: AudioPopupSlider, pct: u8) {
        self.slider_override =
            Some(SliderOverride { slider, pct: pct.min(MAX_VOLUME_PCT), expires_at: None });
    }

    /// Update the active slider drag from pointer physical X coordinate.
    /// Clamps to `0..=150` against the slider's laid-out track rect (ignoring Y drift)
    /// and returns `Some((slider, pct))` only when the percentage changed.
    pub fn update_slider_drag(&mut self, phys_x: f32) -> Option<(AudioPopupSlider, u8)> {
        let ov = self
            .slider_override
            .as_ref()
            .filter(|o| o.expires_at.is_none())?;
        let track_rect = self.track_rect_for(ov.slider)?;
        let next_pct = slider_pct_for_x(track_rect, phys_x)?;
        if next_pct == ov.pct {
            return None;
        }
        let slider = ov.slider;
        if let Some(ov_mut) = self.slider_override.as_mut() {
            ov_mut.pct = next_pct;
        }
        Some((slider, next_pct))
    }

    /// End any active slider drag, transitioning into a `SLIDER_SETTLE_HOLD` hold until
    /// `now + SLIDER_SETTLE_HOLD`. Returns the final `(slider, pct)` if a drag was active.
    pub fn end_slider_drag(&mut self, now: Instant) -> Option<(AudioPopupSlider, u8)> {
        let ov = self
            .slider_override
            .as_mut()
            .filter(|o| o.expires_at.is_none())?;
        ov.expires_at = Some(now + SLIDER_SETTLE_HOLD);
        Some((ov.slider, ov.pct))
    }

    /// Hold an optimistic value for `slider` until `now + SLIDER_SETTLE_HOLD`.
    pub fn set_slider_optimistic(&mut self, slider: AudioPopupSlider, pct: u8, now: Instant) {
        self.slider_override = Some(SliderOverride {
            slider,
            pct: pct.min(MAX_VOLUME_PCT),
            expires_at: Some(now + SLIDER_SETTLE_HOLD),
        });
    }

    /// Displayed slider percentage (`ov.pct` if active override matches `slider`, else `actual.min(MAX_VOLUME_PCT)`).
    pub fn displayed_slider_pct(&self, slider: AudioPopupSlider, actual: u8) -> u8 {
        match self.slider_override {
            Some(ov) if ov.slider == slider => ov.pct,
            _ => actual.min(MAX_VOLUME_PCT),
        }
    }

    /// Currently dragged slider, if any (`expires_at.is_none()`).
    pub fn dragging_slider(&self) -> Option<AudioPopupSlider> {
        self.slider_override
            .filter(|o| o.expires_at.is_none())
            .map(|o| o.slider)
    }

    /// Reconcile any active slider override against `audio` and `now`, returning `true` if cleared.
    pub fn reconcile_slider_overrides(&mut self, audio: &AudioState, now: Instant) -> bool {
        let Some(ov) = self.slider_override else {
            return false;
        };
        let actual_opt = match ov.slider {
            AudioPopupSlider::Output => audio.default_sink().map(|d| d.volume_pct),
            AudioPopupSlider::Input => audio.default_source().map(|d| d.volume_pct),
            AudioPopupSlider::Stream(id) => audio
                .streams
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.volume_pct),
        };
        let Some(actual) = actual_opt else {
            self.slider_override = None;
            return true;
        };
        if let Some(exp) = ov.expires_at {
            if actual.min(MAX_VOLUME_PCT) == ov.pct || now >= exp {
                self.slider_override = None;
                return true;
            }
        }
        false
    }

    /// Deadline of any active post-release/scroll settle hold, if any.
    pub fn slider_override_deadline(&self) -> Option<Instant> {
        self.slider_override.and_then(|o| o.expires_at)
    }

    /// Build the audio mixer popup layout for `(phys_w, phys_h)` at `scale` and apply open/close motion.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        audio: &AudioState,
        bar_pos: BarPosition,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        for _attempt in 0..4 {
            let gen_before = text.atlas().generation();
            self.hit_actions.clear();
            self.slider_hits.clear();
            self.slider_tracks.clear();
            self.body_layout = LayoutOutput::default();
            self.body_rect = None;
            self.max_scroll = 0.0;

            let theme = &config.theme;
            let s = scale.max(0.5);
            self.last_scale = s;
            let w = phys_w.max(1.0);
            let h = phys_h.max(1.0);
            let pad = 12.0 * s;
            let gap = 9.0 * s;
            let border_w = (1.0 * s).max(1.0);
            let mut next_hit_id = 1_u64;

            let header = build_header(
                theme,
                self.active_tab,
                audio,
                &mut next_hit_id,
                &mut self.hit_actions,
                s,
                border_w,
            );
            let tabs = build_tab_bar(
                theme,
                self.active_tab,
                audio.streams.len(),
                &mut next_hit_id,
                &mut self.hit_actions,
                s,
                border_w,
            );
            let body_slot = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: Some(HIT_BODY_SLOT),
                content: UiContent::Container(Vec::new()),
            };
            let footer = build_footer(theme, &mut next_hit_id, &mut self.hit_actions, s, border_w);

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
                    16.0 * s,
                    border_w,
                    theme.accent,
                )),
                hit_id: None,
                content: UiContent::Container(vec![header, tabs, body_slot, footer]),
            };

            self.last_layout = compute_layout(&root, w, h, text);
            let extracted_body_rect = self
                .last_layout
                .hit_rects
                .iter()
                .position(|hr| hr.id == HIT_BODY_SLOT)
                .map(|idx| self.last_layout.hit_rects.remove(idx).rect);

            if let Some(mut rect) = extracted_body_rect {
                let body = match self.active_tab {
                    AudioPopupTab::Output => {
                        let default_sink = audio.default_sink();
                        let pct = default_sink
                            .map(|d| {
                                self.displayed_slider_pct(AudioPopupSlider::Output, d.volume_pct)
                            })
                            .unwrap_or(0);
                        build_device_tab_body(
                            theme,
                            "Output",
                            AudioPopupSlider::Output,
                            default_sink,
                            pct,
                            &audio.sinks,
                            GLYPH_SPEAKER,
                            GLYPH_SPEAKER_MUTED,
                            "No output devices",
                            AudioPopupAction::SelectSink,
                            &mut next_hit_id,
                            &mut self.hit_actions,
                            &mut self.slider_hits,
                            s,
                            border_w,
                        )
                    }
                    AudioPopupTab::Input => {
                        let default_source = audio.default_source();
                        let pct = default_source
                            .map(|d| {
                                self.displayed_slider_pct(AudioPopupSlider::Input, d.volume_pct)
                            })
                            .unwrap_or(0);
                        build_device_tab_body(
                            theme,
                            "Input",
                            AudioPopupSlider::Input,
                            default_source,
                            pct,
                            &audio.sources,
                            GLYPH_MIC,
                            GLYPH_MIC_MUTED,
                            "No input devices",
                            AudioPopupAction::SelectSource,
                            &mut next_hit_id,
                            &mut self.hit_actions,
                            &mut self.slider_hits,
                            s,
                            border_w,
                        )
                    }
                    AudioPopupTab::Apps => {
                        let slider_override = self.slider_override;
                        build_apps_tab_body(
                            theme,
                            audio,
                            rect.height,
                            |id, actual| match slider_override {
                                Some(ov) if ov.slider == AudioPopupSlider::Stream(id) => ov.pct,
                                _ => actual.min(MAX_VOLUME_PCT),
                            },
                            &mut next_hit_id,
                            &mut self.hit_actions,
                            &mut self.slider_hits,
                            s,
                            border_w,
                        )
                    }
                };
                let mut body_out = compute_layout(
                    &body,
                    rect.width.max(1.0),
                    BODY_UNBOUNDED_HEIGHT_LOGICAL * s,
                    text,
                );
                let content_h = layout_content_bottom(&body_out);
                self.max_scroll = (content_h - rect.height).max(0.0);
                self.scroll_offset = self.scroll_offset.clamp(0.0, self.max_scroll);
                body_out.apply_motion_transform(
                    0.0,
                    0.0,
                    rect.x,
                    rect.y - self.scroll_offset,
                    1.0,
                    1.0,
                );
                self.body_layout = body_out;

                let p = self.open_anim.value();
                if (p - 1.0).abs() > 1e-4 {
                    let dir = match bar_pos {
                        BarPosition::Top => -1.0_f32,
                        BarPosition::Bottom => 1.0_f32,
                    };
                    let offset_y = dir * 12.0 * s * (1.0 - p);
                    let scale_factor = 0.95 + 0.05 * p;
                    let opacity = p.clamp(0.0, 1.0);
                    self.last_layout.apply_motion_transform(
                        w,
                        h,
                        0.0,
                        offset_y,
                        scale_factor,
                        opacity,
                    );
                    self.body_layout.apply_motion_transform(
                        w,
                        h,
                        0.0,
                        offset_y,
                        scale_factor,
                        opacity,
                    );
                    let cx = w * 0.5;
                    let cy = h * 0.5;
                    rect.x = cx + (rect.x - cx) * scale_factor;
                    rect.y = cy + (rect.y - cy) * scale_factor + offset_y;
                    rect.width *= scale_factor;
                    rect.height *= scale_factor;
                }
                self.body_rect = Some(rect);
            } else {
                let p = self.open_anim.value();
                if (p - 1.0).abs() > 1e-4 {
                    let dir = match bar_pos {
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
            }
            if text.atlas().generation() == gen_before {
                break;
            }
        }

        for hr in self
            .last_layout
            .hit_rects
            .iter()
            .chain(self.body_layout.hit_rects.iter())
        {
            if let Some(&slider) = self.slider_hits.get(&hr.id) {
                self.slider_tracks.push((slider, hr.rect));
            }
        }
    }

    /// Recompute layout and paint [`AudioPopupView`] via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        config: &ShellConfig,
        audio: &AudioState,
        bar_pos: BarPosition,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, audio, bar_pos, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
        if let Some(clip) = self.body_rect {
            renderer.set_clip(Some(clip));
            self.body_layout.paint(renderer, text);
            if self.max_scroll > 0.0 {
                let s = self.last_scale.max(0.5);
                let pad = 3.0 * s;
                let track_h = (clip.height - 2.0 * pad).max(12.0 * s);
                let total_h = (clip.height + self.max_scroll).max(1.0);
                let visible_frac = (clip.height / total_h).clamp(0.0, 1.0);
                let thumb_h = (track_h * visible_frac).clamp((18.0 * s).min(track_h), track_h);
                let frac = (self.scroll_offset / self.max_scroll).clamp(0.0, 1.0);
                let thumb_y = clip.y + pad + (track_h - thumb_h) * frac;
                let thumb_w = 3.5 * s;
                let thumb_x = clip.x + clip.width - thumb_w - 1.5 * s;
                let alpha = (95.0 * self.open_anim.value().clamp(0.0, 1.0)).round() as u8;
                renderer.draw_rounded_rect(
                    RectF { x: thumb_x, y: thumb_y, width: thumb_w, height: thumb_h },
                    rounded_style(
                        with_alpha(config.theme.secondary_text, alpha),
                        thumb_w * 0.5,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    ),
                );
            }
            renderer.set_clip(None);
        }
    }

    fn track_rect_for(&self, slider: AudioPopupSlider) -> Option<RectF> {
        self.slider_tracks
            .iter()
            .find_map(|(s, rect)| (*s == slider).then_some(*rect))
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn layout_content_bottom(layout: &LayoutOutput) -> f32 {
    use crate::ui::layout::DrawOp;
    let mut bottom = 0.0_f32;
    for op in &layout.draw_ops {
        let op_bottom = match op {
            DrawOp::RoundedRect { rect, .. }
            | DrawOp::Gradient { rect, .. }
            | DrawOp::SvgIcon { rect, .. } => rect.y + rect.height,
            DrawOp::Text { y, shaped, .. } => y + shaped.height,
        };
        if op_bottom > bottom {
            bottom = op_bottom;
        }
    }
    for hr in &layout.hit_rects {
        let hr_bottom = hr.rect.y + hr.rect.height;
        if hr_bottom > bottom {
            bottom = hr_bottom;
        }
    }
    bottom
}

fn slider_pct_for_x(rect: RectF, phys_x: f32) -> Option<u8> {
    if rect.width <= 0.0 || !phys_x.is_finite() {
        return None;
    }
    let ratio = ((phys_x - rect.x) / rect.width).clamp(0.0, 1.0);
    Some(
        (ratio * MAX_VOLUME_PCT as f32)
            .round()
            .clamp(0.0, MAX_VOLUME_PCT as f32) as u8,
    )
}

fn alloc_hit_id(
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, AudioPopupAction>,
    action: AudioPopupAction,
) -> HitId {
    let id = HitId(*next_hit_id);
    *next_hit_id += 1;
    hit_actions.insert(id, action);
    id
}

fn alloc_slider_hit(
    next_hit_id: &mut u64,
    slider_hits: &mut HashMap<HitId, AudioPopupSlider>,
    slider: AudioPopupSlider,
) -> HitId {
    let id = HitId(*next_hit_id);
    *next_hit_id += 1;
    slider_hits.insert(id, slider);
    id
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

fn icon_node(glyph: impl Into<String>, theme: &ThemeConfig, size_px: f32, color: Rgba) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.into(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold: false,
            color,
        }),
    }
}

fn sanitize_and_truncate(raw: &str, max_chars: usize) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = clean.trim();
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn build_mute_pill(
    theme: &ThemeConfig,
    muted: bool,
    hit_id: HitId,
    height: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color) = if muted {
        (with_alpha(theme.danger, 40), theme.danger, theme.danger)
    } else {
        (theme.surface, theme.accent, theme.secondary_text)
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::auto(), height: Dimension::length(height) },
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(
            if muted { "Muted" } else { "Mute" },
            theme,
            9.0 * s,
            muted,
            text_color,
        )]),
    }
}

fn build_header(
    theme: &ThemeConfig,
    active_tab: AudioPopupTab,
    audio: &AudioState,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, AudioPopupAction>,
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
            theme.highlight,
            999.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let left = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(7.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            dot,
            text_node("Audio", theme, 13.0 * s, true, theme.text),
        ]),
    };

    let mut children = vec![left];
    let mute_target = match active_tab {
        AudioPopupTab::Output => audio
            .default_sink()
            .map(|d| (d.muted, AudioPopupAction::ToggleDefaultSinkMute)),
        AudioPopupTab::Input => audio
            .default_source()
            .map(|d| (d.muted, AudioPopupAction::ToggleDefaultSourceMute)),
        AudioPopupTab::Apps => None,
    };
    if let Some((muted, action)) = mute_target {
        let hit_id = alloc_hit_id(next_hit_id, hit_actions, action);
        children.push(build_mute_pill(theme, muted, hit_id, 20.0 * s, s, border_w));
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(22.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(2.0 * s),
                right: LengthPercentage::length(2.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn build_tab_bar(
    theme: &ThemeConfig,
    active_tab: AudioPopupTab,
    stream_count: usize,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, AudioPopupAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let tabs = [
        (AudioPopupTab::Output, "Output"),
        (AudioPopupTab::Input, "Input"),
        (AudioPopupTab::Apps, "Apps"),
    ];

    let tab_nodes = tabs
        .into_iter()
        .map(|(tab, label)| {
            let active = tab == active_tab;
            let hit_id = alloc_hit_id(next_hit_id, hit_actions, AudioPopupAction::SelectTab(tab));
            let text_color = if active { theme.background } else { theme.secondary_text };
            let bg = if active {
                UiBackground::RoundedRect(rounded_style(
                    theme.highlight,
                    7.0 * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                ))
            } else {
                UiBackground::None
            };

            let mut label_children = vec![text_node(label, theme, 10.5 * s, active, text_color)];
            if tab == AudioPopupTab::Apps && stream_count > 0 {
                let (badge_fill, badge_text) = if active {
                    (with_alpha(theme.background, 45), theme.background)
                } else {
                    (with_alpha(theme.highlight, 45), theme.highlight)
                };
                label_children.push(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        justify_content: JustifyContent::CENTER,
                        flex_shrink: 0.0,
                        size: Size {
                            width: Dimension::auto(),
                            height: Dimension::length(15.0 * s),
                        },
                        padding: taffy::Rect {
                            left: LengthPercentage::length(5.0 * s),
                            right: LengthPercentage::length(5.0 * s),
                            top: LengthPercentage::ZERO,
                            bottom: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        badge_fill,
                        999.0 * s,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    )),
                    hit_id: None,
                    content: UiContent::Container(vec![text_node(
                        stream_count.to_string(),
                        theme,
                        8.5 * s,
                        true,
                        badge_text,
                    )]),
                });
            }

            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
                    gap: Size {
                        width: LengthPercentage::length(4.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: bg,
                hit_id: Some(hit_id),
                content: UiContent::Container(label_children),
            }
        })
        .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(28.0 * s),
            },
            padding: uniform_padding(2.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(3.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            9.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(tab_nodes),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_pill_slider(
    theme: &ThemeConfig,
    hit_id: Option<HitId>,
    pct: u8,
    fill_color: Rgba,
    icon: &str,
    track_h: f32,
    thumb_d: f32,
    icon_px: f32,
    icon_inside_threshold: u8,
    s: f32,
    border_w: f32,
) -> UiNode {
    let clamped_pct = pct.min(MAX_VOLUME_PCT);
    let clamped = (clamped_pct as f32) / (MAX_VOLUME_PCT as f32);
    let enabled = hit_id.is_some();
    let icon_inside_fill = enabled && clamped_pct >= icon_inside_threshold;
    let radius = track_h * 0.5;
    let min_fill_w = thumb_d + 6.0 * s;

    let thumb_color = if enabled { theme.text } else { theme.muted };
    let thumb_node = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(thumb_d),
                height: Dimension::length(thumb_d),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            thumb_color,
            999.0 * s,
            border_w,
            with_alpha(theme.background, 90),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let fill_bg = if !enabled || clamped_pct == 0 {
        UiBackground::None
    } else {
        UiBackground::RoundedRect(rounded_style(fill_color, radius, 0.0, Rgba::new(0, 0, 0, 0)))
    };

    let mut fill_children = Vec::with_capacity(2);
    if icon_inside_fill {
        fill_children.push(icon_node(icon, theme, icon_px, theme.background));
    }
    fill_children.push(thumb_node);

    let fill_node = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: if icon_inside_fill {
                JustifyContent::SPACE_BETWEEN
            } else {
                JustifyContent::FLEX_END
            },
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(clamped),
                height: Dimension::percent(1.0),
            },
            min_size: Size {
                width: LengthPercentageAuto::length(min_fill_w),
                height: LengthPercentageAuto::auto(),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(if icon_inside_fill { 8.0 * s } else { 2.0 * s }),
                right: LengthPercentage::length(3.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: fill_bg,
        hit_id: None,
        content: UiContent::Container(fill_children),
    };

    let mut children = vec![fill_node];
    if !icon_inside_fill {
        let icon_color = if enabled { theme.text } else { theme.muted };
        children.push(UiNode {
            style: Style {
                margin: taffy::Rect {
                    left: LengthPercentageAuto::length(6.0 * s),
                    right: LengthPercentageAuto::ZERO,
                    top: LengthPercentageAuto::ZERO,
                    bottom: LengthPercentageAuto::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Icon(TextSpec {
                text: icon.to_string(),
                font_family: theme.font.clone(),
                font_size_px: icon_px,
                bold: false,
                color: icon_color,
            }),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(track_h),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            radius,
            border_w,
            theme.accent,
        )),
        hit_id,
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_device_tab_body(
    theme: &ThemeConfig,
    fallback_title: &str,
    slider_kind: AudioPopupSlider,
    default_device: Option<&AudioDevice>,
    displayed_pct: u8,
    devices: &[AudioDevice],
    glyph_normal: &str,
    glyph_muted: &str,
    empty_label: &str,
    make_select_action: fn(String) -> AudioPopupAction,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, AudioPopupAction>,
    slider_hits: &mut HashMap<HitId, AudioPopupSlider>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let muted = default_device.is_some_and(|d| d.muted);
    let title = match default_device {
        Some(dev) => {
            let raw = if dev.description.is_empty() {
                dev.name.as_str()
            } else {
                dev.description.as_str()
            };
            let cleaned = sanitize_and_truncate(raw, 28);
            if cleaned.is_empty() {
                fallback_title.to_string()
            } else {
                cleaned
            }
        }
        None => fallback_title.to_string(),
    };

    let (title_color, pct_color) = match default_device {
        None => (theme.muted, theme.muted),
        Some(_) if muted => (theme.text, theme.danger),
        Some(_) => (theme.text, theme.secondary_text),
    };

    let title_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(16.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 10.5 * s, true, title_color),
            text_node(format!("{displayed_pct}%"), theme, 10.0 * s, false, pct_color),
        ]),
    };

    let (slider_hit, slider_pct, slider_fill, slider_icon) = match default_device {
        Some(_) => (
            Some(alloc_slider_hit(next_hit_id, slider_hits, slider_kind)),
            displayed_pct,
            if muted { theme.muted } else { theme.highlight },
            if muted { glyph_muted } else { glyph_normal },
        ),
        None => (None, 0, theme.muted, glyph_muted),
    };
    let slider_node = build_pill_slider(
        theme,
        slider_hit,
        slider_pct,
        slider_fill,
        slider_icon,
        24.0 * s,
        16.0 * s,
        11.5 * s,
        16,
        s,
        border_w,
    );

    let slider_card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(10.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            12.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![title_row, slider_node]),
    };

    let mut list_rows = Vec::with_capacity(devices.len().max(1));
    if devices.is_empty() {
        list_rows.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(28.0 * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(8.0 * s),
                    right: LengthPercentage::length(8.0 * s),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                empty_label,
                theme,
                10.0 * s,
                false,
                theme.muted,
            )]),
        });
    } else {
        let active_name = default_device.map(|d| d.name.as_str());
        for dev in devices.iter() {
            let is_active = active_name == Some(dev.name.as_str());
            let hit_id =
                alloc_hit_id(next_hit_id, hit_actions, make_select_action(dev.name.clone()));
            let raw = if dev.description.is_empty() {
                dev.name.as_str()
            } else {
                dev.description.as_str()
            };
            let prefix = if is_active { "● " } else { "○ " };
            let label = format!("{prefix}{}", sanitize_and_truncate(raw, 34));
            let (fill, border, text_color) = if is_active {
                (with_alpha(theme.highlight, 35), theme.highlight, theme.text)
            } else {
                (theme.surface, theme.accent, theme.secondary_text)
            };

            list_rows.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_shrink: 0.0,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(28.0 * s),
                    },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(9.0 * s),
                        right: LengthPercentage::length(9.0 * s),
                        top: LengthPercentage::ZERO,
                        bottom: LengthPercentage::ZERO,
                    },
                    border: uniform_padding(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    7.0 * s,
                    border_w,
                    border,
                )),
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![text_node(
                    label,
                    theme,
                    10.0 * s,
                    is_active,
                    text_color,
                )]),
            });
        }
    }

    let list_col = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(list_rows),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![slider_card, list_col]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_apps_tab_body(
    theme: &ThemeConfig,
    audio: &AudioState,
    slot_height: f32,
    displayed_pct_for: impl Fn(u32, u8) -> u8,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, AudioPopupAction>,
    slider_hits: &mut HashMap<HitId, AudioPopupSlider>,
    s: f32,
    border_w: f32,
) -> UiNode {
    if audio.streams.is_empty() {
        return UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(slot_height.max(48.0 * s)),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No active audio streams",
                theme,
                10.5 * s,
                false,
                theme.muted,
            )]),
        };
    }

    let cards = audio
        .streams
        .iter()
        .map(|stream| {
            let pct = displayed_pct_for(stream.id, stream.volume_pct);
            let raw = if stream.description.is_empty() {
                stream.name.as_str()
            } else {
                stream.description.as_str()
            };
            let title = {
                let cleaned = sanitize_and_truncate(raw, 24);
                if cleaned.is_empty() {
                    format!("Stream {}", stream.id)
                } else {
                    cleaned
                }
            };

            let mute_hit = alloc_hit_id(
                next_hit_id,
                hit_actions,
                AudioPopupAction::ToggleStreamMute(stream.id),
            );
            let mute_pill = build_mute_pill(theme, stream.muted, mute_hit, 18.0 * s, s, border_w);
            let pct_color = if stream.muted { theme.danger } else { theme.secondary_text };

            let top_right = UiNode {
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
                    text_node(format!("{pct}%"), theme, 9.5 * s, false, pct_color),
                    mute_pill,
                ]),
            };

            let top_row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::SPACE_BETWEEN,
                    align_items: AlignItems::CENTER,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(18.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    text_node(title, theme, 10.5 * s, true, theme.text),
                    top_right,
                ]),
            };

            let slider_hit =
                alloc_slider_hit(next_hit_id, slider_hits, AudioPopupSlider::Stream(stream.id));
            let slider_fill = if stream.muted { theme.muted } else { theme.highlight };
            let slider_icon = if stream.muted { GLYPH_SPEAKER_MUTED } else { GLYPH_SPEAKER };
            let slider_node = build_pill_slider(
                theme,
                Some(slider_hit),
                pct,
                slider_fill,
                slider_icon,
                18.0 * s,
                12.0 * s,
                10.0 * s,
                18,
                s,
                border_w,
            );

            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    flex_shrink: 0.0,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(56.0 * s),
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
                content: UiContent::Container(vec![top_row, slider_node]),
            }
        })
        .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(cards),
    }
}

fn build_footer(
    theme: &ThemeConfig,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, AudioPopupAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let settings_hit = alloc_hit_id(next_hit_id, hit_actions, AudioPopupAction::OpenSoundSettings);
    let settings_pill = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(22.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(5.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            7.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(settings_hit),
        content: UiContent::Container(vec![
            icon_node(GLYPH_SETTINGS, theme, 11.0 * s, theme.text),
            text_node("Settings", theme, 9.5 * s, true, theme.text),
        ]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            margin: taffy::Rect {
                left: LengthPercentageAuto::ZERO,
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::auto(),
                bottom: LengthPercentageAuto::ZERO,
            },
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(24.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Esc or click outside", theme, 9.5 * s, false, theme.muted),
            settings_pill,
        ]),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp};

    fn sample_device(
        id: u32,
        name: &str,
        desc: &str,
        is_sink: bool,
        vol: u8,
        muted: bool,
    ) -> AudioDevice {
        AudioDevice {
            id,
            name: name.into(),
            description: desc.into(),
            is_sink,
            volume_pct: vol,
            muted,
            channels: 2,
            ..Default::default()
        }
    }

    fn sample_audio() -> AudioState {
        AudioState {
            available: true,
            default_sink_name: Some("alsa_output.hdmi".into()),
            default_source_name: Some("alsa_input.mic".into()),
            sinks: vec![
                sample_device(10, "alsa_output.hdmi", "HDMI Audio", true, 65, false),
                sample_device(11, "alsa_output.bt", "Bluetooth Headphones", true, 40, true),
            ],
            sources: vec![
                sample_device(20, "alsa_input.mic", "Built-in Microphone", false, 80, false),
                sample_device(21, "alsa_input.usb", "USB Condenser Mic", false, 50, true),
            ],
            streams: vec![
                sample_device(30, "firefox", "Firefox", true, 75, false),
                sample_device(31, "spotify", "Spotify", true, 55, true),
            ],
            ..Default::default()
        }
    }

    fn center_of(rect: RectF) -> (f32, f32) {
        (rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)
    }

    fn hit_center_for(view: &AudioPopupView, target: &AudioPopupAction) -> (f32, f32) {
        for hr in view
            .last_layout()
            .hit_rects
            .iter()
            .chain(view.body_layout.hit_rects.iter())
        {
            if view.hit_actions.get(&hr.id) == Some(target) {
                return center_of(hr.rect);
            }
        }
        panic!("missing hit rect for {target:?}");
    }

    fn slider_rect_for(view: &AudioPopupView, target: AudioPopupSlider) -> RectF {
        view.track_rect_for(target)
            .unwrap_or_else(|| panic!("missing slider track for {target:?}"))
    }

    fn assert_all_ops_in_bounds(view: &AudioPopupView, phys_w: f32, phys_h: f32) {
        for op in &view.last_layout().draw_ops {
            match op {
                DrawOp::RoundedRect { rect, .. } => {
                    assert!(rect.x >= -0.5 && rect.y >= -0.5, "negative rect: {rect:?}");
                    assert!(
                        rect.x + rect.width <= phys_w + 0.5,
                        "rect width overflow ({phys_w}): {rect:?}"
                    );
                    assert!(
                        rect.y + rect.height <= phys_h + 0.5,
                        "rect height overflow ({phys_h}): {rect:?}"
                    );
                }
                DrawOp::Text { x, y, shaped, .. } => {
                    assert!(*x >= -0.5 && *y >= -0.5, "negative text pos: ({x}, {y})");
                    assert!(
                        *x + shaped.width <= phys_w + 0.5,
                        "text width overflow ({phys_w}): x={x} w={}",
                        shaped.width
                    );
                    assert!(
                        *y + shaped.height <= phys_h + 0.5,
                        "text height overflow ({phys_h}): y={y} h={}",
                        shaped.height
                    );
                }
                DrawOp::Gradient { rect, .. } | DrawOp::SvgIcon { rect, .. } => {
                    assert!(rect.x >= -0.5 && rect.y >= -0.5, "negative gradient: {rect:?}");
                    assert!(rect.x + rect.width <= phys_w + 0.5);
                    assert!(rect.y + rect.height <= phys_h + 0.5);
                }
            }
        }
    }

    #[test]
    fn tabs_switch_and_hit_test_devices_and_streams() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut text = TextEngine::new();
        let mut view = AudioPopupView::new();
        assert_eq!(view.active_tab(), AudioPopupTab::Output);

        let w = AUDIO_POPUP_LOGICAL_W as f32;
        let h_out = view.preferred_logical_height(&audio) as f32;
        view.layout(&config, &audio, BarPosition::Bottom, w, h_out, 1.0, &mut text);

        // Output tab hits: Mute pill, Output slider, Sink rows, Settings pill, and Tab buttons.
        let (mute_x, mute_y) = hit_center_for(&view, &AudioPopupAction::ToggleDefaultSinkMute);
        assert_eq!(view.hit_test(mute_x, mute_y), Some(AudioPopupAction::ToggleDefaultSinkMute));

        let out_rect = slider_rect_for(&view, AudioPopupSlider::Output);
        assert_eq!(
            view.slider_at(out_rect.x + out_rect.width * 0.5, out_rect.y + out_rect.height * 0.5),
            Some(AudioPopupSlider::Output)
        );
        assert_eq!(
            view.hit_test(out_rect.x + out_rect.width * 0.5, out_rect.y + out_rect.height * 0.5),
            Some(AudioPopupAction::SetSinkVolume(75))
        );

        let (bt_x, bt_y) =
            hit_center_for(&view, &AudioPopupAction::SelectSink("alsa_output.bt".into()));
        assert_eq!(
            view.hit_test(bt_x, bt_y),
            Some(AudioPopupAction::SelectSink("alsa_output.bt".into()))
        );

        let (settings_x, settings_y) = hit_center_for(&view, &AudioPopupAction::OpenSoundSettings);
        assert_eq!(
            view.hit_test(settings_x, settings_y),
            Some(AudioPopupAction::OpenSoundSettings)
        );

        // Switch to Input via tab hit test.
        let (in_tab_x, in_tab_y) =
            hit_center_for(&view, &AudioPopupAction::SelectTab(AudioPopupTab::Input));
        assert_eq!(
            view.hit_test(in_tab_x, in_tab_y),
            Some(AudioPopupAction::SelectTab(AudioPopupTab::Input))
        );
        view.set_active_tab(AudioPopupTab::Input);
        assert_eq!(view.active_tab(), AudioPopupTab::Input);

        let h_in = view.preferred_logical_height(&audio) as f32;
        view.layout(&config, &audio, BarPosition::Bottom, w, h_in, 1.0, &mut text);
        let (src_mute_x, src_mute_y) =
            hit_center_for(&view, &AudioPopupAction::ToggleDefaultSourceMute);
        assert_eq!(
            view.hit_test(src_mute_x, src_mute_y),
            Some(AudioPopupAction::ToggleDefaultSourceMute)
        );
        let in_rect = slider_rect_for(&view, AudioPopupSlider::Input);
        assert_eq!(
            view.slider_at(in_rect.x + in_rect.width * 0.25, in_rect.y + in_rect.height * 0.5),
            Some(AudioPopupSlider::Input)
        );
        assert_eq!(
            view.hit_test(in_rect.x + in_rect.width * 0.25, in_rect.y + in_rect.height * 0.5),
            Some(AudioPopupAction::SetSourceVolume(38))
        );
        let (usb_x, usb_y) =
            hit_center_for(&view, &AudioPopupAction::SelectSource("alsa_input.usb".into()));
        assert_eq!(
            view.hit_test(usb_x, usb_y),
            Some(AudioPopupAction::SelectSource("alsa_input.usb".into()))
        );

        // Switch to Apps tab via tab hit test.
        let (apps_tab_x, apps_tab_y) =
            hit_center_for(&view, &AudioPopupAction::SelectTab(AudioPopupTab::Apps));
        assert_eq!(
            view.hit_test(apps_tab_x, apps_tab_y),
            Some(AudioPopupAction::SelectTab(AudioPopupTab::Apps))
        );
        view.set_active_tab(AudioPopupTab::Apps);
        let h_apps = view.preferred_logical_height(&audio) as f32;
        view.layout(&config, &audio, BarPosition::Bottom, w, h_apps, 1.0, &mut text);

        // Apps tab has no header mute pill, has per-stream mute and sliders.
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            AudioPopupAction::ToggleDefaultSinkMute | AudioPopupAction::ToggleDefaultSourceMute
        )));
        let (stream_mute_x, stream_mute_y) =
            hit_center_for(&view, &AudioPopupAction::ToggleStreamMute(31));
        assert_eq!(
            view.hit_test(stream_mute_x, stream_mute_y),
            Some(AudioPopupAction::ToggleStreamMute(31))
        );
        let s30_rect = slider_rect_for(&view, AudioPopupSlider::Stream(30));
        assert_eq!(
            view.slider_at(s30_rect.x + s30_rect.width * 0.8, s30_rect.y + s30_rect.height * 0.5),
            Some(AudioPopupSlider::Stream(30))
        );
        assert_eq!(
            view.hit_test(s30_rect.x + s30_rect.width * 0.8, s30_rect.y + s30_rect.height * 0.5),
            Some(AudioPopupAction::SetStreamVolume { node_id: 30, volume_pct: 120 })
        );

        // Empty Output/Input states disable slider hit_id and omit header mute pill.
        let empty = AudioState::default();
        view.set_active_tab(AudioPopupTab::Output);
        let h_empty = view.preferred_logical_height(&empty) as f32;
        view.layout(&config, &empty, BarPosition::Top, w, h_empty, 1.0, &mut text);
        assert!(view.slider_tracks.is_empty());
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            AudioPopupAction::ToggleDefaultSinkMute | AudioPopupAction::SelectSink(_)
        )));
    }

    #[test]
    fn slider_drag_and_optimistic_settle_hold_reconcile() {
        let config = ShellConfig::default();
        let mut audio = sample_audio();
        let mut text = TextEngine::new();
        let mut view = AudioPopupView::new();

        let w = AUDIO_POPUP_LOGICAL_W as f32;
        let h = view.preferred_logical_height(&audio) as f32;
        view.layout(&config, &audio, BarPosition::Bottom, w, h, 1.0, &mut text);

        let track = slider_rect_for(&view, AudioPopupSlider::Output);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 65), 65);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 135), 135);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 180), 150);

        // Begin drag at 65%, update with clamping, deduplication, and Y-drift tolerance.
        view.begin_slider_drag(AudioPopupSlider::Output, 65);
        assert_eq!(view.dragging_slider(), Some(AudioPopupSlider::Output));
        assert_eq!(view.slider_override_deadline(), None);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 65), 65);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Input, 80), 80);

        assert_eq!(view.update_slider_drag(track.x + track.width * (65.0 / 150.0)), None);
        assert_eq!(view.update_slider_drag(track.x - 40.0), Some((AudioPopupSlider::Output, 0)));
        assert_eq!(
            view.update_slider_drag(track.x + track.width + 40.0),
            Some((AudioPopupSlider::Output, 150))
        );
        assert_eq!(
            view.update_slider_drag(track.x + track.width * (42.0 / 150.0)),
            Some((AudioPopupSlider::Output, 42))
        );
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 65), 42);

        // Active drag is kept across reconcile while target still exists.
        let t0 = Instant::now();
        assert!(!view.reconcile_slider_overrides(&audio, t0));
        assert_eq!(view.dragging_slider(), Some(AudioPopupSlider::Output));

        // Ending drag enters SLIDER_SETTLE_HOLD.
        assert_eq!(view.end_slider_drag(t0), Some((AudioPopupSlider::Output, 42)));
        assert_eq!(view.dragging_slider(), None);
        assert_eq!(view.slider_override_deadline(), Some(t0 + SLIDER_SETTLE_HOLD));
        assert!(!view.reconcile_slider_overrides(&audio, t0 + Duration::from_millis(40)));
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 65), 42);

        // Early PipeWire confirmation clears override immediately.
        audio.sinks[0].volume_pct = 42;
        assert!(view.reconcile_slider_overrides(&audio, t0 + Duration::from_millis(50)));
        assert_eq!(view.slider_override_deadline(), None);

        // Deadline expiration clears override even when PipeWire never confirmed.
        view.set_slider_optimistic(AudioPopupSlider::Input, 35, t0);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Input, 80), 35);
        assert!(!view.reconcile_slider_overrides(&audio, t0 + Duration::from_millis(100)));
        assert!(view.reconcile_slider_overrides(&audio, t0 + SLIDER_SETTLE_HOLD));
        assert_eq!(view.slider_override_deadline(), None);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Input, 80), 80);

        // Vanishing stream clears even an active drag.
        view.begin_slider_drag(AudioPopupSlider::Stream(30), 90);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Stream(30), 75), 90);
        audio.streams.retain(|s| s.id != 30);
        assert!(view.reconcile_slider_overrides(&audio, t0));
        assert_eq!(view.dragging_slider(), None);
    }

    #[test]
    fn preferred_height_adapts_and_all_ops_stay_in_bounds() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = AudioPopupView::new();

        let empty = AudioState::default();
        view.set_active_tab(AudioPopupTab::Output);
        let h_empty_out = view.preferred_logical_height(&empty);
        assert_eq!(h_empty_out, AUDIO_POPUP_LOGICAL_H);

        view.set_active_tab(AudioPopupTab::Apps);
        let h_empty_apps = view.preferred_logical_height(&empty);
        assert_eq!(h_empty_apps, AUDIO_POPUP_LOGICAL_H);

        let mut many = sample_audio();
        many.sinks = (0..8)
            .map(|i| {
                sample_device(
                    100 + i,
                    &format!("sink.{i}"),
                    &format!("Sink Device Number {i} With Long Description"),
                    true,
                    140,
                    false,
                )
            })
            .collect();
        many.sources = (0..7)
            .map(|i| {
                sample_device(
                    200 + i,
                    &format!("src.{i}"),
                    &format!("Input Device Number {i}"),
                    false,
                    120,
                    false,
                )
            })
            .collect();
        many.streams = (0..6)
            .map(|i| {
                sample_device(300 + i, &format!("app.{i}"), &format!("App {i}"), true, 125, false)
            })
            .collect();

        // All tabs share a single fixed height regardless of item count; overflowing lists scroll.
        view.set_active_tab(AudioPopupTab::Output);
        assert_eq!(view.preferred_logical_height(&many), AUDIO_POPUP_LOGICAL_H);

        view.set_active_tab(AudioPopupTab::Input);
        assert_eq!(view.preferred_logical_height(&many), AUDIO_POPUP_LOGICAL_H);

        view.set_active_tab(AudioPopupTab::Apps);
        assert_eq!(view.preferred_logical_height(&many), AUDIO_POPUP_LOGICAL_H);

        // Verify overflowing lists scroll inside the fixed body and clip scrolled-out hits.
        view.set_active_tab(AudioPopupTab::Output);
        let w = AUDIO_POPUP_LOGICAL_W as f32;
        let h = AUDIO_POPUP_LOGICAL_H as f32;
        view.layout(&config, &many, BarPosition::Bottom, w, h, 1.0, &mut text);
        assert!(view.max_scroll > 0.0, "expected 8 sinks to overflow fixed body");
        assert!(view.scroll_by(120.0));
        view.layout(&config, &many, BarPosition::Bottom, w, h, 1.0, &mut text);
        let (last_x, last_y) =
            hit_center_for(&view, &AudioPopupAction::SelectSink("sink.7".into()));
        assert_eq!(
            view.hit_test(last_x, last_y),
            Some(AudioPopupAction::SelectSink("sink.7".into()))
        );
        view.set_active_tab(AudioPopupTab::Input);
        assert_eq!(view.scroll_offset, 0.0);

        // Verify all tabs fit cleanly inside bounds at 1.0x and 2.0x scale (including >100% PipeWire vol).
        for tab in [AudioPopupTab::Output, AudioPopupTab::Input, AudioPopupTab::Apps] {
            view.set_active_tab(tab);
            for state in [&empty, &many] {
                let h = view.preferred_logical_height(state) as f32;
                let w = AUDIO_POPUP_LOGICAL_W as f32;
                view.layout(&config, state, BarPosition::Bottom, w, h, 1.0, &mut text);
                assert_all_ops_in_bounds(&view, w, h);

                view.layout(&config, state, BarPosition::Top, w * 2.0, h * 2.0, 2.0, &mut text);
                assert_all_ops_in_bounds(&view, w * 2.0, h * 2.0);
            }
        }

        // Open / close MotionFloat lifecycle and post-motion track rect tracking.
        let t0 = Instant::now();
        view.set_active_tab(AudioPopupTab::Output);
        let w = AUDIO_POPUP_LOGICAL_W as f32;
        let h = view.preferred_logical_height(&many) as f32;
        view.layout(&config, &many, BarPosition::Bottom, w, h, 1.0, &mut text);
        let settled_track = slider_rect_for(&view, AudioPopupSlider::Output);

        view.set_open(true, AnimationStyle::Smooth, t0);
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());

        view.layout(&config, &many, BarPosition::Bottom, w, h, 1.0, &mut text);
        let bottom_track = slider_rect_for(&view, AudioPopupSlider::Output);
        assert!(bottom_track.y > settled_track.y);

        view.layout(&config, &many, BarPosition::Top, w, h, 1.0, &mut text);
        let top_track = slider_rect_for(&view, AudioPopupSlider::Output);
        assert!(top_track.y < bottom_track.y);

        assert!(view.step_animations(t0 + Duration::from_millis(180)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());

        let t1 = t0 + Duration::from_millis(250);
        view.set_open(false, AnimationStyle::Smooth, t1);
        assert!(view.step_animations(t1 + Duration::from_millis(130)));
        assert!(view.is_fully_closed());
        assert_eq!(view.open_progress(), 0.0);
    }

    #[test]
    fn audio_popup_preserves_overdrive_volume_up_to_150() {
        let config = ShellConfig::default();
        let mut audio = sample_audio();
        audio.sinks[0].volume_pct = 150;
        audio.streams[0].volume_pct = 135;
        let mut text = TextEngine::new();
        let mut view = AudioPopupView::new();

        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 135), 135);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 150), 150);
        assert_eq!(view.displayed_slider_pct(AudioPopupSlider::Output, 200), 150);

        let w = AUDIO_POPUP_LOGICAL_W as f32;
        let h = view.preferred_logical_height(&audio) as f32;
        view.layout(&config, &audio, BarPosition::Bottom, w, h, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, w, h);

        let track = slider_rect_for(&view, AudioPopupSlider::Output);
        assert_eq!(slider_pct_for_x(track, track.x), Some(0));
        assert_eq!(slider_pct_for_x(track, track.x + track.width), Some(150));
        assert_eq!(slider_pct_for_x(track, track.x + track.width * (135.0 / 150.0)), Some(135));

        let pill = build_pill_slider(
            &config.theme,
            Some(HitId(1)),
            200,
            config.theme.highlight,
            GLYPH_SPEAKER,
            24.0,
            16.0,
            11.5,
            16,
            1.0,
            1.0,
        );
        let fill_w = match &pill.content {
            UiContent::Container(children) => children[0].style.size.width,
            _ => panic!("expected slider container"),
        };
        assert_eq!(fill_w, Dimension::percent(1.0));

        let t0 = Instant::now();
        view.set_slider_optimistic(AudioPopupSlider::Stream(30), 135, t0);
        assert!(view.reconcile_slider_overrides(&audio, t0 + Duration::from_millis(10)));
        assert_eq!(view.slider_override_deadline(), None);
    }
}
