use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Position, Size, Style,
};

use crate::{
    config::{Rgba, ShellConfig, ThemeConfig},
    pinentry::{PinentryKind, PinentryReply, PinentryRequest},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    ui::{
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
        PasswordEvent, PasswordInput,
    },
};

pub const PINENTRY_LOGICAL_W: u32 = 420;
pub const PINENTRY_MIN_LOGICAL_H: u32 = 200;
pub const PINENTRY_MAX_LOGICAL_H: u32 = 460;

const XKB_KEY_TAB: u32 = 0xff09;
const XKB_KEY_RETURN: u32 = 0xff0d;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_KP_ENTER: u32 = 0xff8d;
const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;

const MAX_REVEALED_TAIL_CHARS: usize = 32;
const EYE_ICON_SHOW: &str = "\u{f06e}";
const EYE_ICON_HIDE: &str = "\u{f070}";

const HIT_CANCEL: HitId = HitId(1);
const HIT_NOT_OK: HitId = HitId(2);
const HIT_SUBMIT: HitId = HitId(3);
const HIT_TOGGLE_REVEAL: HitId = HitId(4);
const HIT_FOCUS_PRIMARY: HitId = HitId(5);
const HIT_FOCUS_REPEAT: HitId = HitId(6);

/// Interactive hit-test action returned by [`PinentryModalView::hit_test`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinentryModalAction {
    Cancel,
    NotOk,
    Submit,
    ToggleReveal,
    FocusPrimary,
    FocusRepeat,
}

/// Outcome of feeding a key event into [`PinentryModalState::handle_key`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinentryKeyOutcome {
    None,
    Redraw,
    Submit,
    Cancel,
}

/// Outcome of attempting submission via [`PinentryModalState::try_submit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PinentrySubmitOutcome {
    Reply(PinentryReply),
    MismatchRedraw,
}

/// Mutable input, focus, reveal, and error state for an active pinentry modal.
pub struct PinentryModalState {
    pub primary: PasswordInput,
    pub repeat: PasswordInput,
    pub focus_repeat: bool,
    pub reveal_pin: bool,
}

impl PinentryModalState {
    /// Initialize modal state from an incoming [`PinentryRequest`], seeding any initial error.
    pub fn from_request(request: &PinentryRequest) -> Self {
        let mut primary = PasswordInput::new();
        primary.set_error_message(request.error.clone());
        Self {
            primary,
            repeat: PasswordInput::new(),
            focus_repeat: false,
            reveal_pin: false,
        }
    }

    /// Process an XKB key event against the current pinentry request mode and focus.
    pub fn handle_key(
        &mut self,
        request: &PinentryRequest,
        keysym: u32,
        utf8: &str,
        pressed: bool,
    ) -> PinentryKeyOutcome {
        if !pressed {
            return PinentryKeyOutcome::None;
        }

        if keysym == XKB_KEY_ESCAPE {
            return PinentryKeyOutcome::Cancel;
        }

        match request.kind {
            PinentryKind::Confirm | PinentryKind::Message => match keysym {
                XKB_KEY_RETURN | XKB_KEY_KP_ENTER => PinentryKeyOutcome::Submit,
                _ => PinentryKeyOutcome::None,
            },
            PinentryKind::GetPin => match keysym {
                XKB_KEY_TAB | XKB_KEY_ISO_LEFT_TAB => {
                    if request.repeat_prompt.is_some() {
                        self.focus_repeat = !self.focus_repeat;
                        PinentryKeyOutcome::Redraw
                    } else {
                        PinentryKeyOutcome::None
                    }
                }
                XKB_KEY_RETURN | XKB_KEY_KP_ENTER => {
                    if request.repeat_prompt.is_some() && !self.focus_repeat {
                        self.focus_repeat = true;
                        PinentryKeyOutcome::Redraw
                    } else {
                        PinentryKeyOutcome::Submit
                    }
                }
                _ => {
                    let event = if self.focus_repeat && request.repeat_prompt.is_some() {
                        self.repeat.handle_key(keysym, utf8, pressed)
                    } else {
                        let ev = self.primary.handle_key(keysym, utf8, pressed);
                        if matches!(ev, PasswordEvent::Changed | PasswordEvent::Cleared) {
                            self.repeat.set_error_message(None);
                        }
                        ev
                    };
                    match event {
                        PasswordEvent::Changed | PasswordEvent::Cleared => {
                            PinentryKeyOutcome::Redraw
                        }
                        PasswordEvent::None | PasswordEvent::Submit => PinentryKeyOutcome::None,
                    }
                }
            },
        }
    }

    /// Validate and build the reply for a submit action, triggering shake on repeat mismatch.
    pub fn try_submit(&mut self, request: &PinentryRequest) -> PinentrySubmitOutcome {
        match request.kind {
            PinentryKind::Confirm | PinentryKind::Message => {
                PinentrySubmitOutcome::Reply(PinentryReply::Confirmed)
            }
            PinentryKind::GetPin => {
                if request.repeat_prompt.is_some() {
                    if self.primary.as_str() != self.repeat.as_str() {
                        self.repeat.trigger_error(request.repeat_error.clone());
                        self.focus_repeat = true;
                        return PinentrySubmitOutcome::MismatchRedraw;
                    }
                    let passphrase = self.primary.take_password();
                    self.repeat.clear();
                    PinentrySubmitOutcome::Reply(PinentryReply::Pin { passphrase, repeated: true })
                } else {
                    let passphrase = self.primary.take_password();
                    PinentrySubmitOutcome::Reply(PinentryReply::Pin { passphrase, repeated: false })
                }
            }
        }
    }

    /// Advance shake animations on both inputs by `dt_secs`, returning `true` if either moved.
    pub fn step_animations(&mut self, dt_secs: f32) -> bool {
        let primary_moved = self.primary.step_animation(dt_secs);
        let repeat_moved = self.repeat.step_animation(dt_secs);
        primary_moved || repeat_moved
    }

    /// Whether either input shake animation is still active.
    pub fn is_animating(&self) -> bool {
        self.primary.is_animating() || self.repeat.is_animating()
    }

    /// Currently visible error message, preferring repeat mismatch errors over initial errors.
    pub fn active_error_message(&self) -> Option<&str> {
        self.repeat
            .error_message()
            .or_else(|| self.primary.error_message())
    }
}

/// Centered Clear Navy GPG pinentry modal view laid out with `taffy`.
pub struct PinentryModalView {
    last_layout: LayoutOutput,
}

impl Default for PinentryModalView {
    fn default() -> Self {
        Self::new()
    }
}

impl PinentryModalView {
    /// Create an empty [`PinentryModalView`].
    pub fn new() -> Self {
        Self { last_layout: LayoutOutput::default() }
    }

    /// Estimate the modal's logical height clamped to `PINENTRY_MIN_LOGICAL_H..=PINENTRY_MAX_LOGICAL_H`.
    pub fn preferred_height(&self, request: &PinentryRequest, state: &PinentryModalState) -> u32 {
        let desc_lines = estimate_wrapped_lines(&request.description, 46);
        let mut h: u32 = 34 + 24 + 36 + 16; // root pad/border + header + buttons + spacer/gaps
        if desc_lines > 0 {
            h += desc_lines * 18 + 8;
        }
        if request.kind == PinentryKind::GetPin {
            h += 58 + 8; // primary prompt + pill + gap
            if request.repeat_prompt.is_some() {
                h += 58 + 8; // repeat prompt + pill + gap
            }
        }
        if let Some(err) = state.active_error_message() {
            let err_lines = estimate_wrapped_lines(err, 48).max(1);
            h += err_lines * 17 + 8;
        }
        h.clamp(PINENTRY_MIN_LOGICAL_H, PINENTRY_MAX_LOGICAL_H)
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        request: &PinentryRequest,
        state: &PinentryModalState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        let theme = &config.theme;
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let pad_x = 20.0 * s;
        let pad_y = 16.0 * s;
        let gap = 8.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let inner_w = (w - 2.0 * (pad_x + border_w)).max(80.0);

        let title = if request.title.is_empty() { "GPG Pinentry" } else { &request.title };
        let mut children = vec![build_header(theme, title, inner_w, s, border_w)];

        if !request.description.is_empty() {
            children.push(text_node(
                request.description.as_str(),
                theme,
                12.0 * s,
                false,
                theme.secondary_text,
                Some(inner_w),
            ));
        }

        if request.kind == PinentryKind::GetPin {
            let primary_focused = request.repeat_prompt.is_none() || !state.focus_repeat;
            children.push(build_input_section(
                theme,
                &request.prompt,
                &state.primary,
                "Enter passphrase",
                primary_focused,
                state.reveal_pin,
                true,
                HIT_FOCUS_PRIMARY,
                inner_w,
                s,
            ));

            if let Some(repeat_prompt) = &request.repeat_prompt {
                children.push(build_input_section(
                    theme,
                    repeat_prompt,
                    &state.repeat,
                    "Repeat passphrase",
                    state.focus_repeat,
                    state.reveal_pin,
                    false,
                    HIT_FOCUS_REPEAT,
                    inner_w,
                    s,
                ));
            }
        }

        if let Some(err) = state.active_error_message() {
            children.push(text_node(err, theme, 11.5 * s, false, theme.danger, Some(inner_w)));
        }

        children.push(UiNode {
            style: Style { flex_grow: 1.0, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
        children.push(build_buttons_row(theme, request, inner_w, s, border_w));

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::length(pad_y),
                    bottom: LengthPercentage::length(pad_y),
                },
                border: uniform_rect(border_w),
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
            content: UiContent::Container(children),
        };

        self.last_layout = compute_layout(&root, w, h, text);
    }

    /// Recompute layout and paint the pinentry modal via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        request: &PinentryRequest,
        state: &PinentryModalState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, request, state, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Hit-test interactive elements at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<PinentryModalAction> {
        match self.last_layout.hit_test(phys_x, phys_y) {
            Some(HIT_CANCEL) => Some(PinentryModalAction::Cancel),
            Some(HIT_NOT_OK) => Some(PinentryModalAction::NotOk),
            Some(HIT_SUBMIT) => Some(PinentryModalAction::Submit),
            Some(HIT_TOGGLE_REVEAL) => Some(PinentryModalAction::ToggleReveal),
            Some(HIT_FOCUS_PRIMARY) => Some(PinentryModalAction::FocusPrimary),
            Some(HIT_FOCUS_REPEAT) => Some(PinentryModalAction::FocusRepeat),
            _ => None,
        }
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }
}

fn estimate_wrapped_lines(text: &str, chars_per_line: usize) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let width = chars_per_line.max(1);
    text.lines()
        .map(|line| (line.chars().count().max(1).div_ceil(width)) as u32)
        .sum()
}

fn visible_tail(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        s.to_string()
    } else {
        let skip = total - max_chars;
        let tail: String = s.chars().skip(skip).collect();
        format!("…{tail}")
    }
}

fn uniform_rect(v: f32) -> taffy::Rect<LengthPercentage> {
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
    max_width: Option<f32>,
) -> UiNode {
    UiNode {
        style: Style {
            max_size: Size {
                width: max_width
                    .map(LengthPercentageAuto::length)
                    .unwrap_or_else(LengthPercentageAuto::auto),
                height: LengthPercentageAuto::auto(),
            },
            ..Default::default()
        },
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

fn build_header(theme: &ThemeConfig, title: &str, inner_w: f32, s: f32, border_w: f32) -> UiNode {
    let gpg_badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(9.0 * s),
                right: LengthPercentage::length(9.0 * s),
                top: LengthPercentage::length(3.0 * s),
                bottom: LengthPercentage::length(3.0 * s),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            999.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            "GPG",
            theme,
            11.0 * s,
            true,
            theme.highlight,
            None,
        )]),
    };

    let title_max_w = (inner_w - 56.0 * s).max(60.0);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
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
            text_node(title, theme, 14.0 * s, true, theme.text, Some(title_max_w)),
            gpg_badge,
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_input_section(
    theme: &ThemeConfig,
    label: &str,
    input: &PasswordInput,
    placeholder: &str,
    focused: bool,
    reveal_pin: bool,
    with_eye_toggle: bool,
    pill_hit_id: HitId,
    inner_w: f32,
    s: f32,
) -> UiNode {
    let pill_h = 38.0 * s;
    let pill_border_w = (1.5 * s).max(1.0);
    let shake_px = input.shake_offset_px(s);
    let border_color = if focused { theme.highlight } else { theme.accent };

    let (pill_text, pill_color) = if input.is_empty() {
        (placeholder.to_string(), theme.muted)
    } else if reveal_pin {
        (visible_tail(input.as_str(), MAX_REVEALED_TAIL_CHARS), theme.text)
    } else {
        (input.masked_dots(), theme.text)
    };

    let pad_h = 12.0 * s;
    let reserved_eye_w = if with_eye_toggle { 32.0 * s } else { 0.0 };
    let text_max_w = (inner_w - 2.0 * pad_h - reserved_eye_w).max(20.0);

    let mut pill_children =
        vec![text_node(pill_text, theme, 14.0 * s, false, pill_color, Some(text_max_w))];

    if with_eye_toggle {
        let eye_glyph = if reveal_pin { EYE_ICON_HIDE } else { EYE_ICON_SHOW };
        let eye_btn_size = 26.0 * s;
        pill_children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::CENTER,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(eye_btn_size),
                    height: Dimension::length(eye_btn_size),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(HIT_TOGGLE_REVEAL),
            content: UiContent::Container(vec![text_node(
                eye_glyph,
                theme,
                14.0 * s,
                false,
                theme.secondary_text,
                None,
            )]),
        });
    }

    let pill = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            position: Position::Relative,
            inset: taffy::Rect {
                left: LengthPercentageAuto::length(shake_px),
                right: LengthPercentageAuto::auto(),
                top: LengthPercentageAuto::auto(),
                bottom: LengthPercentageAuto::auto(),
            },
            size: Size {
                width: Dimension::length(inner_w),
                height: Dimension::length(pill_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_h),
                right: LengthPercentage::length(if with_eye_toggle { 8.0 * s } else { pad_h }),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            border: uniform_rect(pill_border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            pill_h * 0.5,
            pill_border_w,
            border_color,
        )),
        hit_id: Some(pill_hit_id),
        content: UiContent::Container(pill_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(label, theme, 11.0 * s, false, theme.muted, Some(inner_w)),
            pill,
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_action_button(
    label: &str,
    fill: Rgba,
    border_color: Rgba,
    text_color: Rgba,
    bold: bool,
    hit_id: HitId,
    theme: &ThemeConfig,
    border_w: f32,
    s: f32,
) -> UiNode {
    let btn_h = (36.0 * s).max(22.0);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            min_size: Size {
                width: LengthPercentageAuto::length(76.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            size: Size { width: Dimension::auto(), height: Dimension::length(btn_h) },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            10.0 * s,
            border_w,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            12.5 * s,
            bold,
            text_color,
            None,
        )]),
    }
}

fn build_buttons_row(
    theme: &ThemeConfig,
    request: &PinentryRequest,
    inner_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let ok_label = if request.ok_label.is_empty() { "OK" } else { &request.ok_label };
    let cancel_label =
        if request.cancel_label.is_empty() { "Cancel" } else { &request.cancel_label };

    let mut buttons = Vec::with_capacity(3);
    match request.kind {
        PinentryKind::Message => {
            buttons.push(build_action_button(
                ok_label,
                theme.highlight,
                theme.highlight,
                theme.background,
                true,
                HIT_SUBMIT,
                theme,
                border_w,
                s,
            ));
        }
        PinentryKind::Confirm if request.one_button => {
            buttons.push(build_action_button(
                ok_label,
                theme.highlight,
                theme.highlight,
                theme.background,
                true,
                HIT_SUBMIT,
                theme,
                border_w,
                s,
            ));
        }
        PinentryKind::Confirm => {
            buttons.push(build_action_button(
                cancel_label,
                theme.surface,
                theme.accent,
                theme.text,
                false,
                HIT_CANCEL,
                theme,
                border_w,
                s,
            ));
            if let Some(not_ok_label) = &request.not_ok_label {
                buttons.push(build_action_button(
                    not_ok_label,
                    theme.surface,
                    theme.accent,
                    theme.text,
                    false,
                    HIT_NOT_OK,
                    theme,
                    border_w,
                    s,
                ));
            }
            buttons.push(build_action_button(
                ok_label,
                theme.highlight,
                theme.highlight,
                theme.background,
                true,
                HIT_SUBMIT,
                theme,
                border_w,
                s,
            ));
        }
        PinentryKind::GetPin => {
            buttons.push(build_action_button(
                cancel_label,
                theme.surface,
                theme.accent,
                theme.text,
                false,
                HIT_CANCEL,
                theme,
                border_w,
                s,
            ));
            buttons.push(build_action_button(
                ok_label,
                theme.highlight,
                theme.highlight,
                theme.background,
                true,
                HIT_SUBMIT,
                theme,
                border_w,
                s,
            ));
        }
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::FLEX_END,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(buttons),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp};

    fn sample_getpin_request(repeat: bool) -> PinentryRequest {
        PinentryRequest {
            kind: PinentryKind::GetPin,
            title: "Unlock GPG Key".to_string(),
            description: "Please enter the passphrase to unlock the OpenPGP secret key."
                .to_string(),
            prompt: "Passphrase:".to_string(),
            error: None,
            ok_label: "OK".to_string(),
            cancel_label: "Cancel".to_string(),
            not_ok_label: None,
            repeat_prompt: repeat.then(|| "Repeat:".to_string()),
            repeat_error: "Passphrases do not match".to_string(),
            one_button: false,
        }
    }

    fn hit_rect(out: &LayoutOutput, id: HitId) -> crate::render::RectF {
        out.hit_rects
            .iter()
            .find(|hr| hr.id == id)
            .map(|hr| hr.rect)
            .expect("expected hit rect")
    }

    #[test]
    fn pinentry_modal_getpin_layouts_eye_toggle_repeat_field_and_hit_tests() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = PinentryModalView::new();

        // Single-field GetPin layout.
        let req_single = sample_getpin_request(false);
        let mut state_single = PinentryModalState::from_request(&req_single);
        let h_single = view.preferred_height(&req_single, &state_single);
        assert!((PINENTRY_MIN_LOGICAL_H..=PINENTRY_MAX_LOGICAL_H).contains(&h_single));

        view.layout(
            &config,
            &req_single,
            &state_single,
            PINENTRY_LOGICAL_W as f32,
            h_single as f32,
            1.0,
            &mut text,
        );
        let out = view.last_layout();
        assert_eq!(out.hit_rects.len(), 4);

        let primary_rect = hit_rect(out, HIT_FOCUS_PRIMARY);
        let eye_rect = hit_rect(out, HIT_TOGGLE_REVEAL);
        let cancel_rect = hit_rect(out, HIT_CANCEL);
        let submit_rect = hit_rect(out, HIT_SUBMIT);

        assert!(submit_rect.x > cancel_rect.x);
        assert!(submit_rect.y + submit_rect.height <= h_single as f32);
        assert_eq!(
            view.hit_test(eye_rect.x + eye_rect.width * 0.5, eye_rect.y + eye_rect.height * 0.5),
            Some(PinentryModalAction::ToggleReveal)
        );
        assert_eq!(
            view.hit_test(primary_rect.x + 8.0, primary_rect.y + primary_rect.height * 0.5),
            Some(PinentryModalAction::FocusPrimary)
        );
        assert_eq!(
            view.hit_test(
                cancel_rect.x + cancel_rect.width * 0.5,
                cancel_rect.y + cancel_rect.height * 0.5
            ),
            Some(PinentryModalAction::Cancel)
        );
        assert_eq!(
            view.hit_test(
                submit_rect.x + submit_rect.width * 0.5,
                submit_rect.y + submit_rect.height * 0.5
            ),
            Some(PinentryModalAction::Submit)
        );
        assert_eq!(view.hit_test(2.0, 2.0), None);

        // Reveal mode caps long passphrases with a leading ellipsis.
        for _ in 0..40 {
            let _ = state_single.handle_key(&req_single, 0x0061, "a", true);
        }
        state_single.reveal_pin = true;
        let tail = visible_tail(state_single.primary.as_str(), MAX_REVEALED_TAIL_CHARS);
        assert_eq!(tail.chars().count(), 33);
        assert!(tail.starts_with('…'));

        view.layout(
            &config,
            &req_single,
            &state_single,
            PINENTRY_LOGICAL_W as f32 * 2.0,
            h_single as f32 * 2.0,
            2.0,
            &mut text,
        );
        assert_eq!(view.last_layout().hit_rects.len(), 4);

        // Repeat-field GetPin layout adds FocusRepeat hit target and updates focused border.
        let req_repeat = sample_getpin_request(true);
        let mut state_repeat = PinentryModalState::from_request(&req_repeat);
        let h_repeat = view.preferred_height(&req_repeat, &state_repeat);
        assert!(h_repeat > h_single);
        assert!((PINENTRY_MIN_LOGICAL_H..=PINENTRY_MAX_LOGICAL_H).contains(&h_repeat));

        state_repeat.focus_repeat = true;
        view.layout(
            &config,
            &req_repeat,
            &state_repeat,
            PINENTRY_LOGICAL_W as f32,
            h_repeat as f32,
            1.0,
            &mut text,
        );
        let out_repeat = view.last_layout();
        assert_eq!(out_repeat.hit_rects.len(), 5);
        let repeat_rect = hit_rect(out_repeat, HIT_FOCUS_REPEAT);
        assert_eq!(
            view.hit_test(repeat_rect.x + 8.0, repeat_rect.y + repeat_rect.height * 0.5),
            Some(PinentryModalAction::FocusRepeat)
        );
        let highlighted_rects = out_repeat
            .draw_ops
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    DrawOp::RoundedRect { style, .. } if style.border_color == config.theme.highlight
                )
            })
            .count();
        assert!(highlighted_rects >= 2);
    }

    #[test]
    fn pinentry_modal_state_repeat_mismatch_triggers_shake_and_match_submits_repeated() {
        let mut req = sample_getpin_request(true);
        req.error = Some("Bad previous attempt".to_string());
        let mut state = PinentryModalState::from_request(&req);
        assert_eq!(state.active_error_message(), Some("Bad previous attempt"));

        // Typing into primary clears the initial error message.
        assert_eq!(state.handle_key(&req, 0x0073, "s", true), PinentryKeyOutcome::Redraw);
        assert_eq!(state.handle_key(&req, 0x0065, "e", true), PinentryKeyOutcome::Redraw);
        assert_eq!(state.handle_key(&req, 0x0063, "c", true), PinentryKeyOutcome::Redraw);
        assert_eq!(state.active_error_message(), None);

        // Key release is ignored.
        assert_eq!(state.handle_key(&req, 0x0063, "c", false), PinentryKeyOutcome::None);

        // Enter on primary moves focus to repeat instead of submitting.
        assert_eq!(state.handle_key(&req, XKB_KEY_RETURN, "\r", true), PinentryKeyOutcome::Redraw);
        assert!(state.focus_repeat);

        // Tab toggles focus back and forth.
        assert_eq!(state.handle_key(&req, XKB_KEY_TAB, "\t", true), PinentryKeyOutcome::Redraw);
        assert!(!state.focus_repeat);
        assert_eq!(
            state.handle_key(&req, XKB_KEY_ISO_LEFT_TAB, "", true),
            PinentryKeyOutcome::Redraw
        );
        assert!(state.focus_repeat);

        // Entering mismatched repeat and submitting triggers shake and preserves primary.
        assert_eq!(state.handle_key(&req, 0x0078, "x", true), PinentryKeyOutcome::Redraw);
        assert_eq!(
            state.handle_key(&req, XKB_KEY_KP_ENTER, "\r", true),
            PinentryKeyOutcome::Submit
        );
        assert_eq!(state.try_submit(&req), PinentrySubmitOutcome::MismatchRedraw);
        assert_eq!(state.active_error_message(), Some("Passphrases do not match"));
        assert_eq!(state.primary.as_str(), "sec");
        assert!(state.repeat.is_empty());
        assert!(state.focus_repeat);
        assert!(state.is_animating());

        for _ in 0..200 {
            if !state.is_animating() {
                break;
            }
            let _ = state.step_animations(0.016);
        }
        assert!(!state.is_animating());

        // Editing primary clears any lingering repeat mismatch error.
        state.focus_repeat = false;
        assert_eq!(state.handle_key(&req, 0x0072, "r", true), PinentryKeyOutcome::Redraw);
        assert_eq!(state.active_error_message(), None);

        // Matching repeat submits `Pin { repeated: true }` and clears both buffers.
        state.focus_repeat = true;
        for (sym, ch) in [(0x0073, "s"), (0x0065, "e"), (0x0063, "c"), (0x0072, "r")] {
            assert_eq!(state.handle_key(&req, sym, ch, true), PinentryKeyOutcome::Redraw);
        }
        assert_eq!(
            state.try_submit(&req),
            PinentrySubmitOutcome::Reply(PinentryReply::Pin {
                passphrase: "secr".to_string(),
                repeated: true,
            })
        );
        assert!(state.primary.is_empty());
        assert!(state.repeat.is_empty());

        // Single-field GetPin submits with `repeated: false` and supports Escape cancel.
        let req_single = sample_getpin_request(false);
        let mut state_single = PinentryModalState::from_request(&req_single);
        assert_eq!(
            state_single.handle_key(&req_single, XKB_KEY_TAB, "\t", true),
            PinentryKeyOutcome::None
        );
        assert_eq!(
            state_single.handle_key(&req_single, 0x0070, "p", true),
            PinentryKeyOutcome::Redraw
        );
        assert_eq!(
            state_single.handle_key(&req_single, XKB_KEY_RETURN, "\r", true),
            PinentryKeyOutcome::Submit
        );
        assert_eq!(
            state_single.try_submit(&req_single),
            PinentrySubmitOutcome::Reply(PinentryReply::Pin {
                passphrase: "p".to_string(),
                repeated: false,
            })
        );
        assert_eq!(
            state_single.handle_key(&req_single, XKB_KEY_ESCAPE, "\x1b", true),
            PinentryKeyOutcome::Cancel
        );
    }

    #[test]
    fn pinentry_modal_confirm_and_message_button_variants_and_keys() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = PinentryModalView::new();

        // Confirm with Cancel + NotOk + OK.
        let confirm_three = PinentryRequest {
            kind: PinentryKind::Confirm,
            title: "Trust Key?".to_string(),
            description: "Confirm action on key 0x1234.".to_string(),
            prompt: String::new(),
            error: None,
            ok_label: "Yes".to_string(),
            cancel_label: "Cancel".to_string(),
            not_ok_label: Some("No".to_string()),
            repeat_prompt: None,
            repeat_error: String::new(),
            one_button: false,
        };
        let mut state = PinentryModalState::from_request(&confirm_three);
        let h = view.preferred_height(&confirm_three, &state);
        view.layout(
            &config,
            &confirm_three,
            &state,
            PINENTRY_LOGICAL_W as f32,
            h as f32,
            1.0,
            &mut text,
        );
        let out = view.last_layout();
        assert_eq!(out.hit_rects.len(), 3);
        let cancel_rect = hit_rect(out, HIT_CANCEL);
        let not_ok_rect = hit_rect(out, HIT_NOT_OK);
        let submit_rect = hit_rect(out, HIT_SUBMIT);
        assert!(cancel_rect.x < not_ok_rect.x && not_ok_rect.x < submit_rect.x);
        assert_eq!(
            view.hit_test(
                not_ok_rect.x + not_ok_rect.width * 0.5,
                not_ok_rect.y + not_ok_rect.height * 0.5
            ),
            Some(PinentryModalAction::NotOk)
        );
        assert_eq!(
            state.handle_key(&confirm_three, XKB_KEY_RETURN, "\r", true),
            PinentryKeyOutcome::Submit
        );
        assert_eq!(
            state.handle_key(&confirm_three, XKB_KEY_ESCAPE, "\x1b", true),
            PinentryKeyOutcome::Cancel
        );
        assert_eq!(state.handle_key(&confirm_three, 0x0061, "a", true), PinentryKeyOutcome::None);
        assert_eq!(
            state.try_submit(&confirm_three),
            PinentrySubmitOutcome::Reply(PinentryReply::Confirmed)
        );

        // Confirm without NotOk -> Cancel + OK.
        let mut confirm_two = confirm_three.clone();
        confirm_two.not_ok_label = None;
        view.layout(
            &config,
            &confirm_two,
            &state,
            PINENTRY_LOGICAL_W as f32,
            h as f32,
            1.0,
            &mut text,
        );
        assert_eq!(view.last_layout().hit_rects.len(), 2);

        // Confirm with --one-button -> only OK.
        let mut confirm_one = confirm_three;
        confirm_one.one_button = true;
        view.layout(
            &config,
            &confirm_one,
            &state,
            PINENTRY_LOGICAL_W as f32,
            h as f32,
            1.0,
            &mut text,
        );
        assert_eq!(view.last_layout().hit_rects.len(), 1);
        assert_eq!(view.last_layout().hit_rects[0].id, HIT_SUBMIT);

        // Message -> only OK, Enter submits, Escape cancels.
        let message_req = PinentryRequest {
            kind: PinentryKind::Message,
            title: "Notice".to_string(),
            description: "Smartcard inserted.".to_string(),
            prompt: String::new(),
            error: None,
            ok_label: "Got it".to_string(),
            cancel_label: "Cancel".to_string(),
            not_ok_label: Some("Ignored".to_string()),
            repeat_prompt: None,
            repeat_error: String::new(),
            one_button: true,
        };
        let mut msg_state = PinentryModalState::from_request(&message_req);
        view.layout(
            &config,
            &message_req,
            &msg_state,
            PINENTRY_LOGICAL_W as f32,
            PINENTRY_MIN_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        assert_eq!(view.last_layout().hit_rects.len(), 1);
        assert_eq!(view.last_layout().hit_rects[0].id, HIT_SUBMIT);
        assert_eq!(
            msg_state.handle_key(&message_req, XKB_KEY_KP_ENTER, "\r", true),
            PinentryKeyOutcome::Submit
        );
        assert_eq!(
            msg_state.try_submit(&message_req),
            PinentrySubmitOutcome::Reply(PinentryReply::Confirmed)
        );
    }
}
