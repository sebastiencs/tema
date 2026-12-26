use std::time::Instant;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Position, Size, Style,
};

use crate::{
    config::{AnimationStyle, Rgba, ShellConfig, ThemeConfig},
    pinentry::{PinentryKind, PinentryReply, PinentryRequest},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    ui::{
        fade_rgba,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
        lerp_rgba, ModalMotion, PasswordEvent, PasswordInput,
    },
};

pub const PINENTRY_LOGICAL_W: u32 = 380;
pub const PINENTRY_MIN_LOGICAL_H: u32 = 250;
pub const PINENTRY_MAX_LOGICAL_H: u32 = 460;

const XKB_KEY_TAB: u32 = 0xff09;
const XKB_KEY_RETURN: u32 = 0xff0d;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_KP_ENTER: u32 = 0xff8d;
const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;

const MAX_REVEALED_TAIL_CHARS: usize = 32;
const KEY_ICON: &str = "\u{f084}";
const CONFIRM_ICON: &str = "\u{f059}";
const INFO_ICON: &str = "\u{f05a}";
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
    motion: ModalMotion,
    caret_visible: bool,
    eye_hovered: bool,
}

impl Default for PinentryModalView {
    fn default() -> Self {
        Self::new()
    }
}

impl PinentryModalView {
    /// Create an empty [`PinentryModalView`].
    pub fn new() -> Self {
        Self {
            last_layout: LayoutOutput::default(),
            motion: ModalMotion::new(),
            caret_visible: true,
            eye_hovered: false,
        }
    }

    /// Start the open animation from `0.0 -> 1.0` with `style` at `now`.
    pub fn start_open(&mut self, style: AnimationStyle, now: Instant) {
        self.motion.start_open(style, now);
    }

    /// Start the close animation toward `0.0` with `style` at `now`.
    pub fn start_close(&mut self, style: AnimationStyle, now: Instant) {
        self.motion.start_close(style, now);
    }

    /// Trigger the outside-click nudge pulse at `now`.
    pub fn trigger_nudge(&mut self, now: Instant) {
        self.motion.trigger_nudge(now);
    }

    /// Trigger the wrong-passphrase/mismatch horizontal shake at `now`.
    pub fn trigger_shake(&mut self, now: Instant) {
        self.motion.trigger_shake(now);
    }

    /// Advance modal animations to `now`, returning `true` while still animating.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.motion.tick(now)
    }

    /// Whether any modal motion animation is currently active.
    pub fn is_animating(&self) -> bool {
        self.motion.is_animating()
    }

    /// Whether the modal is currently playing its close animation.
    pub fn is_closing(&self) -> bool {
        self.motion.is_closing()
    }

    /// Whether the close animation has finished and the surface can be destroyed.
    pub fn close_complete(&self) -> bool {
        self.motion.close_complete()
    }

    /// Normalized `[0.0, 1.0]` open progress for syncing the dimmed backdrop.
    pub fn open_progress(&self) -> f32 {
        self.motion.open_progress()
    }

    /// Set whether the blinking input caret bar is visible, returning `true` if changed.
    pub fn set_caret_visible(&mut self, visible: bool) -> bool {
        if self.caret_visible == visible {
            return false;
        }
        self.caret_visible = visible;
        true
    }

    /// Return whether the input caret bar is currently visible.
    pub fn caret_visible(&self) -> bool {
        self.caret_visible
    }

    /// Return `true` when `(phys_x, phys_y)` is over a passphrase input box (excluding the eye toggle).
    pub fn is_over_input(&self, phys_x: f32, phys_y: f32) -> bool {
        if self.motion.is_closing() {
            return false;
        }
        matches!(
            self.hit_test(phys_x, phys_y),
            Some(PinentryModalAction::FocusPrimary | PinentryModalAction::FocusRepeat)
        )
    }

    /// Update hover state at `(phys_x, phys_y)`, returning `true` if visual hover state changed.
    pub fn set_hover(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next_eye = self.hit_test(phys_x, phys_y) == Some(PinentryModalAction::ToggleReveal);
        if self.eye_hovered == next_eye {
            return false;
        }
        self.eye_hovered = next_eye;
        true
    }

    /// Clear hover state, returning `true` if any hover highlight was active.
    pub fn clear_hover(&mut self) -> bool {
        if !self.eye_hovered {
            return false;
        }
        self.eye_hovered = false;
        true
    }

    /// Estimate the modal's logical height clamped to `PINENTRY_MIN_LOGICAL_H..=PINENTRY_MAX_LOGICAL_H`.
    pub fn preferred_height(&self, request: &PinentryRequest, state: &PinentryModalState) -> u32 {
        let desc_lines = estimate_wrapped_lines(&request.description, 40);
        // root pad (42) + emblem (48) + title+chip (48) + buttons (36) + gaps (44)
        let mut h: u32 = 218;
        if desc_lines > 0 {
            h += desc_lines * 17 + 6;
        }
        if request.kind == PinentryKind::GetPin {
            h += 40 + 12; // primary field + gap
            if request.repeat_prompt.is_some() {
                h += 40 + 10; // repeat field + gap
            }
        }
        if let Some(err) = state.active_error_message() {
            let err_lines = estimate_wrapped_lines(err, 40).max(1);
            h += err_lines * 16 + 24;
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
        let pad_x = 22.0 * s;
        let pad_top = 22.0 * s;
        let pad_bottom = 20.0 * s;
        let gap = 12.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let inner_w = (w - 2.0 * (pad_x + border_w)).max(80.0);

        let title = if request.title.is_empty() { "GPG Pinentry" } else { &request.title };
        let emblem = build_hero_emblem(theme, request.kind, s, border_w);
        let hero_head = build_hero_header(theme, title, &request.description, inner_w, s, border_w);
        let mut children = vec![emblem, hero_head];

        if request.kind == PinentryKind::GetPin {
            let primary_focused = request.repeat_prompt.is_none() || !state.focus_repeat;
            let primary_placeholder = field_placeholder(&request.prompt, "Enter passphrase");
            let primary_error =
                state.primary.error_message().is_some() && state.repeat.error_message().is_none();
            children.push(build_input_field(
                theme,
                &state.primary,
                primary_placeholder,
                primary_focused,
                primary_error,
                state.reveal_pin,
                true,
                self.caret_visible,
                self.eye_hovered,
                HIT_FOCUS_PRIMARY,
                inner_w,
                s,
            ));

            if let Some(repeat_prompt) = &request.repeat_prompt {
                let repeat_placeholder = field_placeholder(repeat_prompt, "Repeat passphrase");
                let repeat_error = state.repeat.error_message().is_some();
                children.push(build_input_field(
                    theme,
                    &state.repeat,
                    repeat_placeholder,
                    state.focus_repeat,
                    repeat_error,
                    state.reveal_pin,
                    false,
                    self.caret_visible,
                    self.eye_hovered,
                    HIT_FOCUS_REPEAT,
                    inner_w,
                    s,
                ));
            }
        }

        if let Some(err) = state.active_error_message() {
            children.push(build_error_banner(theme, err, inner_w, s, border_w));
        }

        children.push(UiNode {
            style: Style { flex_grow: 1.0, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
        children.push(build_buttons_row(theme, request, inner_w, s, border_w));

        let card_border = lerp_rgba(theme.accent, theme.highlight, 0.25);
        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::length(pad_top),
                    bottom: LengthPercentage::length(pad_bottom),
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
                16.0 * s,
                border_w,
                card_border,
            )),
            hit_id: None,
            content: UiContent::Container(children),
        };

        self.last_layout = compute_layout(&root, w, h, text);
        self.motion.apply_to_layout(&mut self.last_layout, w, h, s);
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
        if self.motion.is_closing() {
            return None;
        }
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

fn field_placeholder<'a>(prompt: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = prompt.trim().trim_end_matches(':').trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("passphrase")
        || trimmed.eq_ignore_ascii_case("repeat")
    {
        fallback
    } else {
        trimmed
    }
}

fn build_hero_emblem(theme: &ThemeConfig, kind: PinentryKind, s: f32, border_w: f32) -> UiNode {
    let size = 48.0 * s;
    let icon = match kind {
        PinentryKind::GetPin => KEY_ICON,
        PinentryKind::Confirm => CONFIRM_ICON,
        PinentryKind::Message => INFO_ICON,
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(size),
                height: Dimension::length(size),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.highlight, 0.14),
            size * 0.5,
            border_w,
            fade_rgba(theme.highlight, 0.35),
        )),
        hit_id: None,
        content: UiContent::Container(vec![icon_node(icon, theme, 20.0 * s, theme.highlight)]),
    }
}

fn icon_node(glyph: &str, theme: &ThemeConfig, size_px: f32, color: Rgba) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.to_string(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold: false,
            color,
        }),
    }
}

fn build_hero_header(
    theme: &ThemeConfig,
    title: &str,
    description: &str,
    inner_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let gpg_chip = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(2.5 * s),
                bottom: LengthPercentage::length(2.5 * s),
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
            10.5 * s,
            true,
            theme.highlight,
            None,
        )]),
    };

    let mut nodes = vec![text_node(title, theme, 15.0 * s, true, theme.text, Some(inner_w))];
    if !description.is_empty() {
        nodes.push(text_node(
            description,
            theme,
            12.0 * s,
            false,
            theme.secondary_text,
            Some(inner_w),
        ));
    }
    nodes.push(gpg_chip);

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(5.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(nodes),
    }
}

fn build_error_banner(
    theme: &ThemeConfig,
    err_msg: &str,
    inner_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(7.0 * s),
                bottom: LengthPercentage::length(7.0 * s),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.danger, 0.13),
            8.0 * s,
            border_w,
            fade_rgba(theme.danger, 0.45),
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            format!("⚠ {err_msg}"),
            theme,
            11.5 * s,
            false,
            theme.danger,
            Some((inner_w - 22.0 * s).max(40.0)),
        )]),
    }
}

fn build_caret_bar(theme: &ThemeConfig, caret_visible: bool, s: f32) -> UiNode {
    let caret_color = if caret_visible { theme.highlight } else { Rgba::new(0, 0, 0, 0) };
    UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(1.5 * s),
                height: Dimension::length(15.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            caret_color,
            0.75 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_input_field(
    theme: &ThemeConfig,
    input: &PasswordInput,
    placeholder: &str,
    focused: bool,
    has_error: bool,
    reveal_pin: bool,
    with_eye_toggle: bool,
    caret_visible: bool,
    eye_hovered: bool,
    pill_hit_id: HitId,
    inner_w: f32,
    s: f32,
) -> UiNode {
    let field_h = 40.0 * s;
    let field_border_w = (1.5 * s).max(1.0);
    let shake_px = input.shake_offset_px(s);
    let border_color = if has_error {
        theme.danger
    } else if focused {
        theme.highlight
    } else {
        theme.accent
    };
    let field_fill = lerp_rgba(theme.background, Rgba::rgb(0x08, 0x0b, 0x10), 0.35);

    let (field_text, field_color) = if input.is_empty() {
        (placeholder.to_string(), theme.muted)
    } else if reveal_pin {
        (visible_tail(input.as_str(), MAX_REVEALED_TAIL_CHARS), theme.text)
    } else {
        (input.masked_dots(), theme.text)
    };

    let pad_l = 13.0 * s;
    let pad_r = if with_eye_toggle { 8.0 * s } else { 13.0 * s };
    let reserved_eye_w = if with_eye_toggle { 32.0 * s } else { 0.0 };
    let text_max_w = (inner_w - pad_l - pad_r - reserved_eye_w).max(20.0);

    let text_row_children = if focused {
        let mut caret = build_caret_bar(theme, caret_visible, s);
        if input.is_empty() {
            caret.style.margin.right = LengthPercentageAuto::length(2.0 * s);
            vec![
                caret,
                text_node(field_text, theme, 13.5 * s, false, field_color, Some(text_max_w)),
            ]
        } else {
            caret.style.margin.left = LengthPercentageAuto::length(1.0 * s);
            vec![
                text_node(field_text, theme, 13.5 * s, false, field_color, Some(text_max_w)),
                caret,
            ]
        }
    } else {
        vec![text_node(field_text, theme, 13.5 * s, false, field_color, Some(text_max_w))]
    };

    let text_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(text_row_children),
    };

    let mut children = vec![text_row];

    if with_eye_toggle {
        let eye_glyph = if reveal_pin { EYE_ICON_HIDE } else { EYE_ICON_SHOW };
        let eye_btn_size = 26.0 * s;
        let eye_color = if eye_hovered { theme.text } else { theme.muted };
        children.push(UiNode {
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
            content: UiContent::Container(vec![icon_node(eye_glyph, theme, 14.0 * s, eye_color)]),
        });
    }

    UiNode {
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
                height: Dimension::length(field_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_l),
                right: LengthPercentage::length(pad_r),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            border: uniform_rect(field_border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            field_fill,
            10.0 * s,
            field_border_w,
            border_color,
        )),
        hit_id: Some(pill_hit_id),
        content: UiContent::Container(children),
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
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::length(btn_h) },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 9.0 * s, border_w, border_color)),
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

    #[test]
    fn pinentry_modal_caret_blink_hover_and_is_over_input() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = PinentryModalView::new();

        assert!(view.caret_visible());
        assert!(!view.set_caret_visible(true));
        assert!(view.set_caret_visible(false));
        assert!(!view.caret_visible());
        assert!(view.set_caret_visible(true));
        assert!(view.caret_visible());

        let req = sample_getpin_request(true);
        let mut state = PinentryModalState::from_request(&req);
        let h = view.preferred_height(&req, &state);
        view.layout(&config, &req, &state, PINENTRY_LOGICAL_W as f32, h as f32, 1.0, &mut text);

        let out = view.last_layout();
        let primary_rect = hit_rect(out, HIT_FOCUS_PRIMARY);
        let repeat_rect = hit_rect(out, HIT_FOCUS_REPEAT);
        let eye_rect = hit_rect(out, HIT_TOGGLE_REVEAL);
        let cancel_rect = hit_rect(out, HIT_CANCEL);
        let submit_rect = hit_rect(out, HIT_SUBMIT);

        assert!(
            view.is_over_input(primary_rect.x + 16.0, primary_rect.y + primary_rect.height * 0.5)
        );
        assert!(view.is_over_input(repeat_rect.x + 16.0, repeat_rect.y + repeat_rect.height * 0.5));
        assert!(!view
            .is_over_input(eye_rect.x + eye_rect.width * 0.5, eye_rect.y + eye_rect.height * 0.5,));
        assert!(!view.is_over_input(
            cancel_rect.x + cancel_rect.width * 0.5,
            cancel_rect.y + cancel_rect.height * 0.5,
        ));
        assert!(!view.is_over_input(
            submit_rect.x + submit_rect.width * 0.5,
            submit_rect.y + submit_rect.height * 0.5,
        ));

        // Only the focused field renders a caret bar.
        let count_caret_bars = |v: &PinentryModalView, color: Rgba| -> usize {
            v.last_layout()
                .draw_ops
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        DrawOp::RoundedRect { rect, style }
                            if rect.width > 0.0
                                && rect.width <= 3.0
                                && (rect.height - 15.0).abs() < 0.5
                                && (style.radius - 0.75).abs() < 0.01
                                && style.border_width == 0.0
                                && style.fill == color
                    )
                })
                .count()
        };
        assert_eq!(count_caret_bars(&view, config.theme.highlight), 1);

        // Moving focus to repeat still renders exactly one caret bar (inside repeat).
        state.focus_repeat = true;
        view.layout(&config, &req, &state, PINENTRY_LOGICAL_W as f32, h as f32, 1.0, &mut text);
        assert_eq!(count_caret_bars(&view, config.theme.highlight), 1);

        // Caret becomes transparent when caret_visible is false.
        assert!(view.set_caret_visible(false));
        view.layout(&config, &req, &state, PINENTRY_LOGICAL_W as f32, h as f32, 1.0, &mut text);
        assert_eq!(count_caret_bars(&view, config.theme.highlight), 0);
        assert_eq!(count_caret_bars(&view, Rgba::new(0, 0, 0, 0)), 1);

        // Eye hover transitions and colors the eye icon with theme.text.
        let count_text_color = |v: &PinentryModalView, color: Rgba| {
            v.last_layout()
                .draw_ops
                .iter()
                .filter(|op| matches!(op, DrawOp::Text { color: c, .. } if *c == color))
                .count()
        };
        let text_before_hover = count_text_color(&view, config.theme.text);
        let muted_before_hover = count_text_color(&view, config.theme.muted);
        assert!(!view.clear_hover());
        assert!(
            view.set_hover(eye_rect.x + eye_rect.width * 0.5, eye_rect.y + eye_rect.height * 0.5,)
        );
        assert!(
            !view.set_hover(eye_rect.x + eye_rect.width * 0.5, eye_rect.y + eye_rect.height * 0.5,)
        );
        view.layout(&config, &req, &state, PINENTRY_LOGICAL_W as f32, h as f32, 1.0, &mut text);
        assert_eq!(count_text_color(&view, config.theme.text), text_before_hover + 1);
        assert_eq!(count_text_color(&view, config.theme.muted), muted_before_hover - 1);
        assert!(view.clear_hover());
        assert!(!view.clear_hover());

        // Closing suppresses input hit-testing.
        let now = Instant::now();
        view.start_open(AnimationStyle::Smooth, now);
        view.start_close(AnimationStyle::Smooth, now);
        assert!(view.is_closing());
        assert!(
            !view.is_over_input(primary_rect.x + 16.0, primary_rect.y + primary_rect.height * 0.5)
        );
    }
}
