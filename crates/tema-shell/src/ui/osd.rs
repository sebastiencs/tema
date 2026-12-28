use std::time::{Duration, Instant};

use {
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection,
        JustifyContent, LengthPercentage, Size, Style,
    },
    tema_ipc::KeyboardStateInfo,
};

use crate::{
    audio::AudioState,
    config::{Rgba, ThemeConfig},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    system::BrightnessState,
    ui::{
        anim::{AnimFloat, CubicBezier},
        layout::{
            compute_layout, fade_rgba, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode,
        },
    },
};

/// Logical width of the OSD pill surface in pixels.
pub const OSD_LOGICAL_W: u32 = 248;
/// Logical height of the OSD pill surface in pixels.
pub const OSD_LOGICAL_H: u32 = 56;

const OSD_FADE_IN_DURATION: Duration = Duration::from_millis(120);
const OSD_FADE_OUT_DURATION: Duration = Duration::from_millis(180);
const OSD_PROGRESS_DURATION: Duration = Duration::from_millis(90);

const GLYPH_VOLUME_HIGH: &str = "\u{f057e}";
const GLYPH_VOLUME_MUTED: &str = "\u{f0581}";
const GLYPH_MIC: &str = "\u{f036c}";
const GLYPH_MIC_MUTED: &str = "\u{f036d}";
const GLYPH_BRIGHTNESS: &str = "\u{f00e0}";
const GLYPH_KEYBOARD: &str = "\u{f030c}";
const GLYPH_LOCK: &str = "\u{f023}";
const GLYPH_INFO: &str = "\u{f05a}";

/// Active payload displayed by [`OsdController`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OsdPayload {
    Volume { percent: u8, muted: bool },
    MicMute { muted: bool },
    Brightness { percent: u8 },
    ExternalBrightness { label: String, percent: u8 },
    KeyboardLayout { name: String },
    CapsLock { active: bool },
    NumLock { active: bool },
    Custom { label: String, progress: Option<u8> },
}

impl OsdPayload {
    fn same_kind(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::ExternalBrightness { label: a, .. },
                Self::ExternalBrightness { label: b, .. },
            ) => a == b,
            _ => matches!(
                (self, other),
                (Self::Volume { .. }, Self::Volume { .. })
                    | (Self::MicMute { .. }, Self::MicMute { .. })
                    | (Self::Brightness { .. }, Self::Brightness { .. })
                    | (Self::KeyboardLayout { .. }, Self::KeyboardLayout { .. })
                    | (Self::CapsLock { .. }, Self::CapsLock { .. })
                    | (Self::NumLock { .. }, Self::NumLock { .. })
                    | (Self::Custom { .. }, Self::Custom { .. })
            ),
        }
    }

    fn progress_ratio(&self) -> Option<f32> {
        match self {
            Self::Volume { percent, .. } => Some((f32::from(*percent) / 100.0).clamp(0.0, 1.0)),
            Self::Brightness { percent } | Self::ExternalBrightness { percent, .. } => {
                Some((f32::from(*percent) / 100.0).clamp(0.0, 1.0))
            }
            Self::Custom { progress: Some(p), .. } => Some((f32::from(*p) / 100.0).clamp(0.0, 1.0)),
            Self::MicMute { .. }
            | Self::KeyboardLayout { .. }
            | Self::CapsLock { .. }
            | Self::NumLock { .. }
            | Self::Custom { progress: None, .. } => None,
        }
    }
}

/// Result of advancing [`OsdController`] animations and visibility timers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OsdTickOutcome {
    Hidden,
    Visible { animating: bool },
    JustHidden,
}

/// State machine and themed renderer for native on-screen displays (OSDs).
pub struct OsdController {
    payload: Option<OsdPayload>,
    visible_until: Option<Instant>,
    fade_out_until: Option<Instant>,
    fading_out: bool,
    opacity: AnimFloat,
    progress: AnimFloat,
    prev_volume: Option<(u32, u8, bool)>,
    prev_mic_muted: Option<(u32, bool)>,
    prev_brightness: Option<u8>,
    prev_kbd: Option<KeyboardStateInfo>,
}

impl Default for OsdController {
    fn default() -> Self {
        Self::new()
    }
}

impl OsdController {
    /// Construct an initially hidden [`OsdController`].
    pub fn new() -> Self {
        Self {
            payload: None,
            visible_until: None,
            fade_out_until: None,
            fading_out: false,
            opacity: AnimFloat::new(0.0, OSD_FADE_IN_DURATION, CubicBezier::EASE_OUT_CUBIC),
            progress: AnimFloat::new(0.0, OSD_PROGRESS_DURATION, CubicBezier::EASE_OUT_CUBIC),
            prev_volume: None,
            prev_mic_muted: None,
            prev_brightness: None,
            prev_kbd: None,
        }
    }

    /// Return whether an OSD payload is currently active (visible or fading out).
    pub fn is_visible(&self) -> bool {
        self.payload.is_some()
    }

    /// Return the active payload, if any.
    pub fn payload(&self) -> Option<&OsdPayload> {
        self.payload.as_ref()
    }

    /// Show `payload`, coalescing onto any active OSD and resetting the auto-hide deadline.
    pub fn show(&mut self, payload: OsdPayload, now: Instant, timeout_ms: u32) {
        let timeout = Duration::from_millis(u64::from(timeout_ms.max(1)));
        self.visible_until = Some(now + timeout);
        self.fade_out_until = None;

        if self.payload.is_none() {
            self.opacity = AnimFloat::new(0.0, OSD_FADE_IN_DURATION, CubicBezier::EASE_OUT_CUBIC);
            self.opacity.set_target(1.0, now);
        } else if self.fading_out {
            let cur_alpha = {
                self.opacity.step(now);
                self.opacity.value()
            };
            self.opacity =
                AnimFloat::new(cur_alpha, OSD_FADE_IN_DURATION, CubicBezier::EASE_OUT_CUBIC);
            self.opacity.set_target(1.0, now);
        }
        self.fading_out = false;

        let next_progress = payload.progress_ratio();
        let same_kind = self
            .payload
            .as_ref()
            .is_some_and(|prev| prev.same_kind(&payload));
        match (same_kind, next_progress) {
            (true, Some(target)) => self.progress.set_target(target, now),
            (_, Some(target)) => self.progress.snap(target),
            (_, None) => self.progress.snap(0.0),
        }

        self.payload = Some(payload);
    }

    /// Compare `audio` against the last observed snapshot, suppressing initial startup state
    /// and showing a Volume or MicMute OSD on subsequent changes.
    pub fn sync_audio(&mut self, audio: &AudioState, now: Instant, timeout_ms: u32) -> bool {
        if !audio.available || !audio.initial_sync_done {
            self.prev_volume = None;
            self.prev_mic_muted = None;
            return false;
        }

        let cur_vol = audio
            .default_sink()
            .filter(|s| !s.props_pending)
            .map(|s| (s.id, s.volume_pct, s.muted));
        let cur_mic = audio
            .default_source()
            .filter(|s| !s.props_pending)
            .map(|s| (s.id, s.muted));

        let mut next_payload = None;

        if let Some(cur) = cur_mic {
            match self.prev_mic_muted {
                None => self.prev_mic_muted = Some(cur),
                Some((prev_id, _)) if prev_id != cur.0 => {
                    self.prev_mic_muted = Some(cur);
                }
                Some((_, prev_muted)) if prev_muted != cur.1 => {
                    self.prev_mic_muted = Some(cur);
                    next_payload = Some(OsdPayload::MicMute { muted: cur.1 });
                }
                Some(_) => {}
            }
        }

        if let Some(cur) = cur_vol {
            match self.prev_volume {
                None => self.prev_volume = Some(cur),
                Some((prev_id, _, _)) if prev_id != cur.0 => {
                    self.prev_volume = Some(cur);
                }
                Some((_, prev_pct, prev_muted)) if (prev_pct, prev_muted) != (cur.1, cur.2) => {
                    self.prev_volume = Some(cur);
                    next_payload = Some(OsdPayload::Volume { percent: cur.1, muted: cur.2 });
                }
                Some(_) => {}
            }
        }

        if let Some(payload) = next_payload {
            self.show(payload, now, timeout_ms);
            true
        } else {
            false
        }
    }

    /// Compare `brightness` against the last observed snapshot, suppressing initial startup
    /// state and showing a Brightness OSD on subsequent percentage changes.
    pub fn sync_brightness(
        &mut self,
        brightness: &BrightnessState,
        now: Instant,
        timeout_ms: u32,
    ) -> bool {
        if brightness.device.is_none() || brightness.max == 0 {
            self.prev_brightness = None;
            return false;
        }

        let pct = brightness.percent();
        match self.prev_brightness {
            None => {
                self.prev_brightness = Some(pct);
                false
            }
            Some(prev) if prev != pct => {
                self.prev_brightness = Some(pct);
                self.show(OsdPayload::Brightness { percent: pct }, now, timeout_ms);
                true
            }
            Some(_) => false,
        }
    }

    /// Compare `kbd` against the last observed snapshot, suppressing initial startup state (and
    /// resetting on `None` across IPC reconnects) and showing layout or lock OSDs on changes.
    pub fn sync_keyboard(
        &mut self,
        kbd: Option<&KeyboardStateInfo>,
        now: Instant,
        timeout_ms: u32,
    ) -> bool {
        let Some(info) = kbd else {
            self.prev_kbd = None;
            return false;
        };

        let Some(prev) = self.prev_kbd.as_ref() else {
            self.prev_kbd = Some(info.clone());
            return false;
        };

        let layout_changed =
            info.layout_index != prev.layout_index || info.layout_name != prev.layout_name;
        let caps_changed = info.caps_lock != prev.caps_lock;
        let num_changed = info.num_lock != prev.num_lock;

        if !layout_changed && !caps_changed && !num_changed {
            return false;
        }

        let payload = if layout_changed {
            OsdPayload::KeyboardLayout { name: info.layout_name.clone() }
        } else if caps_changed {
            OsdPayload::CapsLock { active: info.caps_lock }
        } else {
            OsdPayload::NumLock { active: info.num_lock }
        };

        self.prev_kbd = Some(info.clone());
        self.show(payload, now, timeout_ms);
        true
    }

    /// Immediately clear active OSD presentation (e.g. when the session locks), preserving
    /// startup-suppression snapshots.
    pub fn hide_immediately(&mut self) {
        self.payload = None;
        self.visible_until = None;
        self.fade_out_until = None;
        self.fading_out = false;
        self.opacity.snap(0.0);
        self.progress.snap(0.0);
    }

    /// Advance fade and progress animations and transition into/out of fade-out at deadlines.
    pub fn tick(&mut self, now: Instant) -> OsdTickOutcome {
        if self.payload.is_none() {
            return OsdTickOutcome::Hidden;
        }

        if !self.fading_out && self.visible_until.is_some_and(|deadline| now >= deadline) {
            self.fading_out = true;
            self.fade_out_until = Some(now + OSD_FADE_OUT_DURATION);
            self.opacity.step(now);
            let cur_alpha = self.opacity.value();
            self.opacity =
                AnimFloat::new(cur_alpha, OSD_FADE_OUT_DURATION, CubicBezier::EASE_OUT_CUBIC);
            self.opacity.set_target(0.0, now);
        }

        self.opacity.step(now);
        self.progress.step(now);

        if self.fading_out && !self.opacity.is_active() {
            self.payload = None;
            self.visible_until = None;
            self.fade_out_until = None;
            self.fading_out = false;
            self.opacity.snap(0.0);
            return OsdTickOutcome::JustHidden;
        }

        let animating = self.opacity.is_active() || self.progress.is_active();
        OsdTickOutcome::Visible { animating }
    }

    /// Next instant the OSD timer needs a wakeup (auto-hide deadline or fade-out completion).
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.payload.is_none() {
            return None;
        }
        if self.fading_out {
            self.fade_out_until
        } else {
            self.visible_until
        }
    }

    /// Build the [`LayoutOutput`] for the active payload inside `(phys_w, phys_h)` at `scale`.
    pub(crate) fn build_layout(
        &self,
        text: &mut TextEngine,
        theme: &ThemeConfig,
        scale: f32,
        phys_w: f32,
        phys_h: f32,
    ) -> LayoutOutput {
        let Some(payload) = self.payload.as_ref() else {
            return LayoutOutput::default();
        };
        if phys_w <= 0.0 || phys_h <= 0.0 {
            return LayoutOutput::default();
        }

        let s = scale.max(0.5);
        let spec = OsdVisualSpec::from_payload(payload, theme);

        let border_w = (1.0 * s).max(1.0);
        let pad_x = (12.0 * s).min(phys_w * 0.12);
        let pad_y = (8.0 * s).min(phys_h * 0.2);
        let icon_box = (32.0 * s).min((phys_h - 2.0 * (border_w + pad_y)).max(8.0));
        let gap = 10.0 * s;
        let right_w = (phys_w - 2.0 * (border_w + pad_x) - icon_box - gap).max(1.0);

        let title_font_px = 11.5 * s;
        let value_font_px = 11.0 * s;

        let value_display = spec.value_text.as_deref().map(|raw| {
            let max_w = if matches!(payload, OsdPayload::KeyboardLayout { .. }) {
                (right_w * 0.65).max(16.0)
            } else {
                (right_w * 0.45).max(16.0)
            };
            truncate_single_line_to_width(
                raw,
                &theme.font,
                value_font_px,
                spec.value_bold,
                max_w,
                text,
            )
        });

        let value_w = value_display
            .as_deref()
            .map(|v| {
                text.shape_line(v, &theme.font, value_font_px, spec.value_bold, None)
                    .width
            })
            .unwrap_or(0.0);
        let title_max_w = (right_w - if value_w > 0.0 { value_w + 8.0 * s } else { 0.0 }).max(1.0);
        let title_display = truncate_single_line_to_width(
            &spec.title,
            &theme.font,
            title_font_px,
            true,
            title_max_w,
            text,
        );

        let mut header_children = vec![UiNode {
            style: Style { flex_shrink: 1.0, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: title_display,
                font_family: theme.font.clone(),
                font_size_px: title_font_px,
                bold: true,
                color: theme.text,
            }),
        }];

        if let Some(val_text) = value_display {
            header_children.push(UiNode {
                style: Style { flex_shrink: 0.0, ..Default::default() },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Text(TextSpec {
                    text: val_text,
                    font_family: theme.font.clone(),
                    font_size_px: value_font_px,
                    bold: spec.value_bold,
                    color: spec.value_color,
                }),
            });
        }

        let header_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(header_children),
        };

        let mut right_children = vec![header_row];
        if let Some(bar_fill) = spec.bar_color {
            let track_h = (6.0 * s).max(2.0);
            let fill_frac = self.progress.value().clamp(0.0, 1.0);
            let mut track_children = Vec::new();
            if fill_frac > 0.001 {
                track_children.push(UiNode {
                    style: Style {
                        size: Size {
                            width: Dimension::percent(fill_frac),
                            height: Dimension::percent(1.0),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(flat_rect_style(bar_fill, track_h * 0.5)),
                    hit_id: None,
                    content: UiContent::Container(Vec::new()),
                });
            }
            right_children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(track_h),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(flat_rect_style(
                    theme.surface,
                    track_h * 0.5,
                )),
                hit_id: None,
                content: UiContent::Container(track_children),
            });
        }

        let right_col = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                justify_content: JustifyContent::CENTER,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(5.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(right_children),
        };

        let icon_badge = UiNode {
            style: Style {
                display: Display::Flex,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(icon_box),
                    height: Dimension::length(icon_box),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(flat_rect_style(spec.icon_bg, icon_box * 0.34)),
            hit_id: None,
            content: UiContent::Container(vec![UiNode {
                style: Style::default(),
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Icon(TextSpec {
                    text: spec.icon_glyph.to_string(),
                    font_family: theme.font.clone(),
                    font_size_px: 15.0 * s,
                    bold: false,
                    color: spec.icon_color,
                }),
            }]),
        };

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::length(phys_w),
                    height: Dimension::length(phys_h),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::length(pad_y),
                    bottom: LengthPercentage::length(pad_y),
                },
                border: taffy::Rect {
                    left: LengthPercentage::length(border_w),
                    right: LengthPercentage::length(border_w),
                    top: LengthPercentage::length(border_w),
                    bottom: LengthPercentage::length(border_w),
                },
                gap: Size {
                    width: LengthPercentage::length(gap),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: fade_rgba(theme.background, 0.94),
                radius: (16.0 * s).min(phys_h * 0.5),
                border_width: border_w,
                border_color: spec.border_color,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id: None,
            content: UiContent::Container(vec![icon_badge, right_col]),
        };

        let mut output = compute_layout(&root, phys_w, phys_h, text);
        let alpha = self.opacity.value().clamp(0.0, 1.0);
        output.apply_motion_transform(phys_w, phys_h, 0.0, 0.0, 1.0, alpha);
        output
    }

    /// Paint the active OSD pill inside `(phys_w, phys_h)` physical pixels at `scale`.
    pub fn paint(
        &self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        theme: &ThemeConfig,
        scale: f32,
        phys_w: u32,
        phys_h: u32,
    ) {
        if !self.is_visible() || phys_w == 0 || phys_h == 0 {
            return;
        }
        let layout = self.build_layout(text, theme, scale, phys_w as f32, phys_h as f32);
        layout.paint(renderer, text);
    }
}

struct OsdVisualSpec {
    icon_glyph: &'static str,
    icon_color: Rgba,
    icon_bg: Rgba,
    border_color: Rgba,
    title: String,
    value_text: Option<String>,
    value_color: Rgba,
    value_bold: bool,
    bar_color: Option<Rgba>,
}

impl OsdVisualSpec {
    fn from_payload(payload: &OsdPayload, theme: &ThemeConfig) -> Self {
        match payload {
            OsdPayload::Volume { percent, muted } => {
                if *muted {
                    Self {
                        icon_glyph: GLYPH_VOLUME_MUTED,
                        icon_color: theme.danger,
                        icon_bg: fade_rgba(theme.danger, 0.16),
                        border_color: fade_rgba(theme.danger, 0.72),
                        title: "Volume".to_string(),
                        value_text: Some("Muted".to_string()),
                        value_color: theme.danger,
                        value_bold: true,
                        bar_color: Some(fade_rgba(theme.danger, 0.70)),
                    }
                } else {
                    let glyph = if *percent == 0 { GLYPH_VOLUME_MUTED } else { GLYPH_VOLUME_HIGH };
                    let bar = if *percent > 100 { theme.danger } else { theme.highlight };
                    Self {
                        icon_glyph: glyph,
                        icon_color: theme.highlight,
                        icon_bg: fade_rgba(theme.highlight, 0.16),
                        border_color: theme.accent,
                        title: "Volume".to_string(),
                        value_text: Some(format!("{percent}%")),
                        value_color: theme.secondary_text,
                        value_bold: false,
                        bar_color: Some(bar),
                    }
                }
            }
            OsdPayload::MicMute { muted } => {
                if *muted {
                    Self {
                        icon_glyph: GLYPH_MIC_MUTED,
                        icon_color: theme.danger,
                        icon_bg: fade_rgba(theme.danger, 0.16),
                        border_color: fade_rgba(theme.danger, 0.72),
                        title: "Microphone".to_string(),
                        value_text: Some("Muted".to_string()),
                        value_color: theme.danger,
                        value_bold: true,
                        bar_color: None,
                    }
                } else {
                    Self {
                        icon_glyph: GLYPH_MIC,
                        icon_color: theme.success,
                        icon_bg: fade_rgba(theme.success, 0.16),
                        border_color: theme.accent,
                        title: "Microphone".to_string(),
                        value_text: Some("Active".to_string()),
                        value_color: theme.success,
                        value_bold: true,
                        bar_color: None,
                    }
                }
            }
            OsdPayload::Brightness { percent } => {
                let pct = (*percent).min(100);
                Self {
                    icon_glyph: GLYPH_BRIGHTNESS,
                    icon_color: theme.highlight,
                    icon_bg: fade_rgba(theme.highlight, 0.16),
                    border_color: theme.accent,
                    title: "Brightness".to_string(),
                    value_text: Some(format!("{pct}%")),
                    value_color: theme.secondary_text,
                    value_bold: false,
                    bar_color: Some(theme.highlight),
                }
            }
            OsdPayload::ExternalBrightness { label, percent } => {
                let trimmed = label.trim();
                let title =
                    if trimmed.is_empty() { "Brightness".to_string() } else { trimmed.to_string() };
                let pct = (*percent).min(100);
                Self {
                    icon_glyph: GLYPH_BRIGHTNESS,
                    icon_color: theme.highlight,
                    icon_bg: fade_rgba(theme.highlight, 0.16),
                    border_color: theme.accent,
                    title,
                    value_text: Some(format!("{pct}%")),
                    value_color: theme.secondary_text,
                    value_bold: false,
                    bar_color: Some(theme.highlight),
                }
            }
            OsdPayload::KeyboardLayout { name } => {
                let trimmed = name.trim();
                let layout_name =
                    if trimmed.is_empty() { "Default".to_string() } else { trimmed.to_string() };
                Self {
                    icon_glyph: GLYPH_KEYBOARD,
                    icon_color: theme.highlight,
                    icon_bg: fade_rgba(theme.highlight, 0.16),
                    border_color: theme.accent,
                    title: "Layout".to_string(),
                    value_text: Some(layout_name),
                    value_color: theme.text,
                    value_bold: true,
                    bar_color: None,
                }
            }
            OsdPayload::CapsLock { active } => {
                let accent = if *active { theme.highlight } else { theme.muted };
                Self {
                    icon_glyph: GLYPH_LOCK,
                    icon_color: accent,
                    icon_bg: fade_rgba(accent, 0.16),
                    border_color: theme.accent,
                    title: "Caps Lock".to_string(),
                    value_text: Some(if *active { "ON" } else { "OFF" }.to_string()),
                    value_color: accent,
                    value_bold: true,
                    bar_color: None,
                }
            }
            OsdPayload::NumLock { active } => {
                let accent = if *active { theme.highlight } else { theme.muted };
                Self {
                    icon_glyph: GLYPH_KEYBOARD,
                    icon_color: accent,
                    icon_bg: fade_rgba(accent, 0.16),
                    border_color: theme.accent,
                    title: "Num Lock".to_string(),
                    value_text: Some(if *active { "ON" } else { "OFF" }.to_string()),
                    value_color: accent,
                    value_bold: true,
                    bar_color: None,
                }
            }
            OsdPayload::Custom { label, progress } => {
                let trimmed = label.trim();
                let title =
                    if trimmed.is_empty() { "OSD".to_string() } else { trimmed.to_string() };
                Self {
                    icon_glyph: GLYPH_INFO,
                    icon_color: theme.highlight,
                    icon_bg: fade_rgba(theme.highlight, 0.16),
                    border_color: theme.accent,
                    title,
                    value_text: progress.map(|p| format!("{}%", p.min(100))),
                    value_color: theme.secondary_text,
                    value_bold: false,
                    bar_color: progress.map(|_| theme.highlight),
                }
            }
        }
    }
}

fn flat_rect_style(fill: Rgba, radius: f32) -> RoundedRectStyle {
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
    use {
        super::*,
        crate::{audio::AudioDevice, ui::layout::DrawOp},
    };

    fn make_audio(sink_pct: u8, sink_muted: bool, source_muted: bool) -> AudioState {
        AudioState {
            available: true,
            initial_sync_done: true,
            default_sink_name: Some("sink0".into()),
            default_source_name: Some("src0".into()),
            sinks: vec![AudioDevice {
                id: 1,
                name: "sink0".into(),
                description: "Speakers".into(),
                is_sink: true,
                volume_pct: sink_pct,
                muted: sink_muted,
                channels: 2,
                ..Default::default()
            }],
            sources: vec![AudioDevice {
                id: 2,
                name: "src0".into(),
                description: "Mic".into(),
                is_sink: false,
                volume_pct: 100,
                muted: source_muted,
                channels: 1,
                ..Default::default()
            }],
            streams: Vec::new(),
        }
    }

    #[test]
    fn osd_suppresses_initial_snapshots_and_triggers_on_subsequent_change() {
        let mut osd = OsdController::new();
        let t0 = Instant::now();

        // Unavailable / pre-initial-sync audio is ignored.
        let mut pre_sync = make_audio(40, false, false);
        pre_sync.initial_sync_done = false;
        assert!(!osd.sync_audio(&pre_sync, t0, 1500));
        assert!(!osd.is_visible());

        // First synced audio snapshot is suppressed.
        let audio0 = make_audio(40, false, false);
        assert!(!osd.sync_audio(&audio0, t0, 1500));
        assert!(!osd.is_visible());

        // Unchanged audio does not trigger.
        assert!(!osd.sync_audio(&audio0, t0 + Duration::from_millis(10), 1500));
        assert!(!osd.is_visible());

        // Subsequent sink volume change triggers Volume OSD.
        let audio1 = make_audio(55, false, false);
        assert!(osd.sync_audio(&audio1, t0 + Duration::from_millis(20), 1500));
        assert!(osd.is_visible());
        assert_eq!(osd.payload(), Some(&OsdPayload::Volume { percent: 55, muted: false }));

        // Subsequent source mute change triggers MicMute OSD.
        let audio2 = make_audio(55, false, true);
        assert!(osd.sync_audio(&audio2, t0 + Duration::from_millis(30), 1500));
        assert_eq!(osd.payload(), Some(&OsdPayload::MicMute { muted: true }));

        // Pending-props placeholder volume on a newly added sink does not trigger OSD,
        // and switching default sink to a different node id silently re-baselines.
        let mut osd_hotplug = OsdController::new();
        let mut pending = make_audio(100, false, false);
        pending.sinks[0].props_pending = true;
        assert!(!osd_hotplug.sync_audio(&pending, t0, 1500));
        assert!(!osd_hotplug.is_visible());

        // Real Props arrive for the same sink (100% -> 45%): establishes baseline silently.
        let loaded = make_audio(45, false, false);
        assert!(!osd_hotplug.sync_audio(&loaded, t0 + Duration::from_millis(5), 1500));
        assert!(!osd_hotplug.is_visible());

        // Default sink switches to a different device (id=99, volume=80%): re-baselines silently.
        let mut switched = make_audio(80, false, false);
        switched.sinks[0].id = 99;
        switched.sinks[0].name = "sink99".into();
        switched.default_sink_name = Some("sink99".into());
        assert!(!osd_hotplug.sync_audio(&switched, t0 + Duration::from_millis(10), 1500));
        assert!(!osd_hotplug.is_visible());

        // Actual volume change on the new default sink triggers Volume OSD.
        let mut changed = switched;
        changed.sinks[0].volume_pct = 70;
        assert!(osd_hotplug.sync_audio(&changed, t0 + Duration::from_millis(15), 1500));
        assert_eq!(osd_hotplug.payload(), Some(&OsdPayload::Volume { percent: 70, muted: false }));

        // Brightness: initial snapshot suppressed, subsequent change triggers.
        let bright0 = BrightnessState {
            device: Some("intel_backlight".into()),
            current: 500,
            max: 1000,
        };
        assert!(!osd.sync_brightness(&bright0, t0, 1500));
        let bright1 = BrightnessState {
            device: Some("intel_backlight".into()),
            current: 750,
            max: 1000,
        };
        assert!(osd.sync_brightness(&bright1, t0 + Duration::from_millis(40), 1500));
        assert_eq!(osd.payload(), Some(&OsdPayload::Brightness { percent: 75 }));

        // Keyboard: initial snapshot suppressed.
        let kbd0 = KeyboardStateInfo {
            seat: "seat0".into(),
            layout_index: 0,
            layout_name: "English (US)".into(),
            caps_lock: false,
            num_lock: false,
        };
        assert!(!osd.sync_keyboard(Some(&kbd0), t0, 1500));

        // Layout switch triggers KeyboardLayout.
        let kbd1 = KeyboardStateInfo {
            layout_index: 1,
            layout_name: "French".into(),
            ..kbd0.clone()
        };
        assert!(osd.sync_keyboard(Some(&kbd1), t0 + Duration::from_millis(50), 1500));
        assert_eq!(osd.payload(), Some(&OsdPayload::KeyboardLayout { name: "French".into() }));

        // Caps Lock toggle triggers CapsLock.
        let kbd2 = KeyboardStateInfo { caps_lock: true, ..kbd1.clone() };
        assert!(osd.sync_keyboard(Some(&kbd2), t0 + Duration::from_millis(60), 1500));
        assert_eq!(osd.payload(), Some(&OsdPayload::CapsLock { active: true }));

        // Num Lock toggle triggers NumLock.
        let kbd3 = KeyboardStateInfo { num_lock: true, ..kbd2.clone() };
        assert!(osd.sync_keyboard(Some(&kbd3), t0 + Duration::from_millis(70), 1500));
        assert_eq!(osd.payload(), Some(&OsdPayload::NumLock { active: true }));

        // IPC reconnect (`None`) resets suppression so next snapshot does not trigger.
        assert!(!osd.sync_keyboard(None, t0 + Duration::from_millis(80), 1500));
        let kbd_reconnect = KeyboardStateInfo {
            layout_index: 0,
            layout_name: "English (US)".into(),
            caps_lock: false,
            num_lock: false,
            seat: "seat0".into(),
        };
        assert!(!osd.sync_keyboard(Some(&kbd_reconnect), t0 + Duration::from_millis(90), 1500));
    }

    #[test]
    fn osd_coalesces_rapid_updates_and_expires_after_timeout() {
        let mut osd = OsdController::new();
        let t0 = Instant::now();

        osd.show(OsdPayload::Volume { percent: 20, muted: false }, t0, 1500);
        assert!(osd.is_visible());
        assert_eq!(osd.next_deadline(), Some(t0 + Duration::from_millis(1500)));

        // Rapid update 200ms later extends deadline to t0 + 1700ms.
        let t1 = t0 + Duration::from_millis(200);
        osd.show(OsdPayload::Volume { percent: 45, muted: false }, t1, 1500);
        assert_eq!(osd.payload(), Some(&OsdPayload::Volume { percent: 45, muted: false }));
        assert_eq!(osd.next_deadline(), Some(t1 + Duration::from_millis(1500)));

        // Original t0 + 1500ms has not expired yet.
        let t_old_deadline = t0 + Duration::from_millis(1500);
        assert!(matches!(osd.tick(t_old_deadline), OsdTickOutcome::Visible { .. }));
        assert!(osd.is_visible());

        // At coalesced deadline, fade-out begins.
        let t_fade_start = t1 + Duration::from_millis(1500);
        assert_eq!(osd.tick(t_fade_start), OsdTickOutcome::Visible { animating: true });
        assert!(osd.is_visible());
        assert_eq!(osd.next_deadline(), Some(t_fade_start + OSD_FADE_OUT_DURATION));

        // After fade-out completes, OSD transitions to JustHidden then Hidden.
        let t_done = t_fade_start + OSD_FADE_OUT_DURATION;
        assert_eq!(osd.tick(t_done), OsdTickOutcome::JustHidden);
        assert!(!osd.is_visible());
        assert_eq!(osd.next_deadline(), None);
        assert_eq!(osd.tick(t_done + Duration::from_millis(10)), OsdTickOutcome::Hidden);
    }

    #[test]
    fn osd_hide_immediately_clears_state_for_session_lock() {
        let mut osd = OsdController::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::default();
        let t0 = Instant::now();

        osd.show(OsdPayload::Brightness { percent: 80 }, t0, 1500);
        assert!(osd.is_visible());
        assert!(osd.next_deadline().is_some());

        osd.hide_immediately();
        assert!(!osd.is_visible());
        assert_eq!(osd.payload(), None);
        assert_eq!(osd.next_deadline(), None);
        assert_eq!(osd.tick(t0 + Duration::from_millis(10)), OsdTickOutcome::Hidden);

        let layout =
            osd.build_layout(&mut text, &theme, 1.0, OSD_LOGICAL_W as f32, OSD_LOGICAL_H as f32);
        assert!(layout.draw_ops.is_empty());
    }

    #[test]
    fn osd_builds_layout_within_bounds_for_all_payload_variants() {
        let mut text = TextEngine::new();
        let theme = ThemeConfig::default();
        let t0 = Instant::now();
        let t_settled =
            t0 + OSD_FADE_IN_DURATION + OSD_PROGRESS_DURATION + Duration::from_millis(50);

        let payloads = [
            OsdPayload::Volume { percent: 0, muted: false },
            OsdPayload::Volume { percent: 65, muted: false },
            OsdPayload::Volume { percent: 135, muted: false },
            OsdPayload::Volume { percent: 50, muted: true },
            OsdPayload::MicMute { muted: true },
            OsdPayload::MicMute { muted: false },
            OsdPayload::Brightness { percent: 75 },
            OsdPayload::ExternalBrightness { label: "Dell U2723QE".into(), percent: 45 },
            OsdPayload::KeyboardLayout {
                name: "Very Long Keyboard Layout Name That Must Truncate Cleanly".into(),
            },
            OsdPayload::CapsLock { active: true },
            OsdPayload::CapsLock { active: false },
            OsdPayload::NumLock { active: true },
            OsdPayload::NumLock { active: false },
            OsdPayload::Custom {
                label: "Extremely Long Custom Notification Label For Testing".into(),
                progress: Some(60),
            },
            OsdPayload::Custom { label: "Do Not Disturb".into(), progress: None },
        ];

        for scale in [1.0_f32, 1.5_f32] {
            let phys_w = (OSD_LOGICAL_W as f32 * scale).round();
            let phys_h = (OSD_LOGICAL_H as f32 * scale).round();
            let eps = 0.5_f32;

            for payload in &payloads {
                let mut osd = OsdController::new();
                osd.show(payload.clone(), t0, 1500);
                let _ = osd.tick(t_settled);

                let out = osd.build_layout(&mut text, &theme, scale, phys_w, phys_h);
                assert!(!out.draw_ops.is_empty(), "expected draw ops for {payload:?}");
                assert!(out.hit_rects.is_empty(), "OSD must remain non-interactive");

                for op in &out.draw_ops {
                    match op {
                        DrawOp::RoundedRect { rect, .. }
                        | DrawOp::Gradient { rect, .. }
                        | DrawOp::SvgIcon { rect, .. } => {
                            assert!(
                                rect.x >= -eps
                                    && rect.y >= -eps
                                    && rect.x + rect.width <= phys_w + eps
                                    && rect.y + rect.height <= phys_h + eps,
                                "rect {rect:?} out of bounds {phys_w}x{phys_h} for {payload:?} at scale {scale}"
                            );
                        }
                        DrawOp::Text { x, y, shaped, .. } => {
                            assert!(
                                *x >= -eps
                                    && *y >= -eps
                                    && *x + shaped.width <= phys_w + eps
                                    && *y + shaped.height <= phys_h + eps,
                                "text ({x}, {y}, {}x{}) out of bounds {phys_w}x{phys_h} for {payload:?} at scale {scale}",
                                shaped.width,
                                shaped.height,
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn external_brightness_osd_formats_label_and_progress() {
        let mut text = TextEngine::new();
        let theme = ThemeConfig::default();

        let dell = OsdPayload::ExternalBrightness { label: "Dell U2723QE".into(), percent: 60 };
        let spec = OsdVisualSpec::from_payload(&dell, &theme);
        assert_eq!(spec.title, "Dell U2723QE");
        assert_eq!(spec.value_text.as_deref(), Some("60%"));
        assert_eq!(spec.icon_glyph, GLYPH_BRIGHTNESS);
        assert!(spec.bar_color.is_some());
        assert_eq!(dell.progress_ratio(), Some(0.6));

        let empty_label = OsdPayload::ExternalBrightness { label: "   ".into(), percent: 140 };
        let empty_spec = OsdVisualSpec::from_payload(&empty_label, &theme);
        assert_eq!(empty_spec.title, "Brightness");
        assert_eq!(empty_spec.value_text.as_deref(), Some("100%"));
        assert_eq!(empty_label.progress_ratio(), Some(1.0));

        let dell_next =
            OsdPayload::ExternalBrightness { label: "Dell U2723QE".into(), percent: 80 };
        let lg = OsdPayload::ExternalBrightness { label: "LG 27GN950".into(), percent: 40 };
        let internal = OsdPayload::Brightness { percent: 50 };
        assert!(dell.same_kind(&dell_next));
        assert!(!dell.same_kind(&lg));
        assert!(!dell.same_kind(&internal));

        let mut osd = OsdController::new();
        let t0 = Instant::now();
        osd.show(dell, t0, 1500);
        assert!(!osd.progress.is_active());
        assert!((osd.progress.value() - 0.6).abs() < 1e-4);

        // Updating the same monitor animates progress.
        osd.show(dell_next, t0 + Duration::from_millis(10), 1500);
        assert!(osd.progress.is_active());

        // Switching to a different monitor snaps progress immediately.
        osd.show(lg, t0 + Duration::from_millis(20), 1500);
        assert!(!osd.progress.is_active());
        assert!((osd.progress.value() - 0.4).abs() < 1e-4);

        let out =
            osd.build_layout(&mut text, &theme, 1.0, OSD_LOGICAL_W as f32, OSD_LOGICAL_H as f32);
        assert!(!out.draw_ops.is_empty());
    }
}
