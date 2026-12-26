use std::time::Instant;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Position, Size, Style,
};

use crate::{
    config::{AnimationStyle, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::{
        fade_rgba,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
        lerp_rgba, ModalMotion, PasswordInput,
    },
};

pub const LUKS_LOGICAL_W: u32 = 380;
pub const LUKS_LOGICAL_H: u32 = 310;

const HIT_CANCEL: HitId = HitId(1);
const HIT_SUBMIT: HitId = HitId(2);
const HIT_TOGGLE_REVEAL: HitId = HitId(3);
const HIT_INPUT_BOX: HitId = HitId(u64::MAX - 11);

const LOCK_ICON: &str = "\u{f023}";
const EYE_ICON_SHOW: &str = "\u{f06e}";
const EYE_ICON_HIDE: &str = "\u{f070}";
const MAX_REVEALED_TAIL_CHARS: usize = 32;

/// Request metadata displayed by [`LuksModalView`] while prompting for a LUKS passphrase.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LuksUnlockRequest {
    pub object_path: String,
    pub drive_path: String,
    pub label: String,
    pub size_label: String,
    pub open_after: bool,
}

/// Interactive button action returned by [`LuksModalView::hit_test`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LuksModalAction {
    Cancel,
    Submit,
    ToggleReveal,
}

/// Centered Clear Navy LUKS passphrase unlock modal view laid out with `taffy`.
pub struct LuksModalView {
    last_layout: LayoutOutput,
    reveal_password: bool,
    motion: ModalMotion,
    caret_visible: bool,
    input_rect: Option<RectF>,
    eye_hovered: bool,
}

impl Default for LuksModalView {
    fn default() -> Self {
        Self::new()
    }
}

impl LuksModalView {
    /// Create an empty [`LuksModalView`].
    pub fn new() -> Self {
        Self {
            last_layout: LayoutOutput::default(),
            reveal_password: false,
            motion: ModalMotion::new(),
            caret_visible: true,
            input_rect: None,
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

    /// Trigger the wrong-passphrase horizontal shake at `now`.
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

    /// Toggle plaintext reveal for the passphrase field.
    pub fn toggle_reveal(&mut self) {
        self.reveal_password = !self.reveal_password;
    }

    /// Whether the passphrase field is currently revealed in plaintext.
    pub fn is_revealed(&self) -> bool {
        self.reveal_password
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

    /// Return `true` when `(phys_x, phys_y)` is over the passphrase input box (excluding the eye toggle).
    pub fn is_over_input(&self, phys_x: f32, phys_y: f32) -> bool {
        if self.motion.is_closing() {
            return false;
        }
        self.input_rect
            .is_some_and(|r| rect_contains(r, phys_x, phys_y))
            && self.hit_test(phys_x, phys_y) != Some(LuksModalAction::ToggleReveal)
    }

    /// Update hover state at `(phys_x, phys_y)`, returning `true` if visual hover state changed.
    pub fn set_hover(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next_eye = self.hit_test(phys_x, phys_y) == Some(LuksModalAction::ToggleReveal);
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

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        request: &LuksUnlockRequest,
        password: &PasswordInput,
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

        let emblem = build_hero_emblem(theme, s, border_w);
        let hero_head = build_hero_header(theme, request, inner_w, s);
        let password_field = build_password_field(
            theme,
            password,
            self.reveal_password,
            self.caret_visible,
            self.eye_hovered,
            inner_w,
            s,
        );

        let mut children = vec![emblem, hero_head, password_field];

        if let Some(err_msg) = password.error_message() {
            children.push(build_error_banner(theme, err_msg, inner_w, s, border_w));
        }

        children.push(UiNode {
            style: Style { flex_grow: 1.0, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
        children.push(build_buttons_row(theme, password, inner_w, s, border_w));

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
        self.input_rect = self
            .last_layout
            .hit_rects
            .iter()
            .position(|hr| hr.id == HIT_INPUT_BOX)
            .map(|idx| self.last_layout.hit_rects.remove(idx).rect);
    }

    /// Recompute layout and paint the LUKS unlock modal via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        request: &LuksUnlockRequest,
        password: &PasswordInput,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, request, password, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Hit-test `Cancel`, `Unlock`, and eye-toggle buttons at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<LuksModalAction> {
        if self.motion.is_closing() {
            return None;
        }
        match self.last_layout.hit_test(phys_x, phys_y) {
            Some(HIT_CANCEL) => Some(LuksModalAction::Cancel),
            Some(HIT_SUBMIT) => Some(LuksModalAction::Submit),
            Some(HIT_TOGGLE_REVEAL) => Some(LuksModalAction::ToggleReveal),
            _ => None,
        }
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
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

fn build_hero_emblem(theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
    let size = 48.0 * s;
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
        content: UiContent::Container(vec![icon_node(LOCK_ICON, theme, 20.0 * s, theme.highlight)]),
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
    request: &LuksUnlockRequest,
    inner_w: f32,
    s: f32,
) -> UiNode {
    let subtitle = format!("{} ({})", request.label, request.size_label);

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
        content: UiContent::Container(vec![
            text_node("Unlock Encrypted Drive", theme, 15.0 * s, true, theme.text, Some(inner_w)),
            text_node(subtitle, theme, 12.0 * s, false, theme.secondary_text, Some(inner_w)),
        ]),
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
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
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

fn build_password_field(
    theme: &ThemeConfig,
    password: &PasswordInput,
    reveal_password: bool,
    caret_visible: bool,
    eye_hovered: bool,
    inner_w: f32,
    s: f32,
) -> UiNode {
    let field_h = (40.0 * s).max(24.0);
    let field_border_w = (1.5 * s).max(1.0);
    let shake_px = password.shake_offset_px(s);

    let field_border_color =
        if password.error_message().is_some() { theme.danger } else { theme.highlight };
    let field_fill = lerp_rgba(theme.background, Rgba::rgb(0x08, 0x0b, 0x10), 0.35);

    let text_max_w = (inner_w - 52.0 * s).max(20.0);
    let text_row_children = if password.is_submitting() {
        vec![text_node(
            "Unlocking...",
            theme,
            13.5 * s,
            false,
            theme.secondary_text,
            Some(text_max_w),
        )]
    } else if !password.is_empty() {
        let txt = if reveal_password {
            visible_tail(password.as_str(), MAX_REVEALED_TAIL_CHARS)
        } else {
            password.masked_dots()
        };
        let mut caret = build_caret_bar(theme, caret_visible, s);
        caret.style.margin.left = LengthPercentageAuto::length(1.0 * s);
        vec![text_node(txt, theme, 13.5 * s, false, theme.text, Some(text_max_w)), caret]
    } else {
        let mut caret = build_caret_bar(theme, caret_visible, s);
        caret.style.margin.right = LengthPercentageAuto::length(2.0 * s);
        vec![
            caret,
            text_node("Enter passphrase", theme, 13.5 * s, false, theme.muted, Some(text_max_w)),
        ]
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

    let eye_glyph = if reveal_password { EYE_ICON_HIDE } else { EYE_ICON_SHOW };
    let eye_color = if eye_hovered { theme.text } else { theme.muted };
    let eye_btn = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(26.0 * s),
                height: Dimension::length(26.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_TOGGLE_REVEAL),
        content: UiContent::Container(vec![icon_node(eye_glyph, theme, 14.0 * s, eye_color)]),
    };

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
                left: LengthPercentage::length(13.0 * s),
                right: LengthPercentage::length(8.0 * s),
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
            field_border_color,
        )),
        hit_id: Some(HIT_INPUT_BOX),
        content: UiContent::Container(vec![text_row, eye_btn]),
    }
}

fn build_action_button(
    label: &str,
    fill: Rgba,
    border_color: Rgba,
    text_color: Rgba,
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
            true,
            text_color,
            None,
        )]),
    }
}

fn build_buttons_row(
    theme: &ThemeConfig,
    password: &PasswordInput,
    inner_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let can_submit = !password.is_submitting() && !password.is_empty();
    let (submit_fill, submit_border, submit_text) = if can_submit {
        (theme.highlight, theme.highlight, theme.background)
    } else {
        (fade_rgba(theme.highlight, 0.35), fade_rgba(theme.highlight, 0.35), theme.background)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(10.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_action_button(
                "Cancel",
                theme.surface,
                theme.accent,
                theme.secondary_text,
                HIT_CANCEL,
                theme,
                border_w,
                s,
            ),
            build_action_button(
                "Unlock",
                submit_fill,
                submit_border,
                submit_text,
                HIT_SUBMIT,
                theme,
                border_w,
                s,
            ),
        ]),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp};

    fn sample_request() -> LuksUnlockRequest {
        LuksUnlockRequest {
            object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
            drive_path: "/org/freedesktop/UDisks2/drives/SanDisk_Ultra".to_string(),
            label: "Backup Drive".to_string(),
            size_label: "64.0 GB".to_string(),
            open_after: true,
        }
    }

    #[test]
    fn luks_modal_view_layouts_and_hit_tests_cancel_submit_and_reveal() {
        let config = ShellConfig::default();
        let req = sample_request();
        let mut pw = PasswordInput::new();
        let mut text = TextEngine::new();
        let mut view = LuksModalView::new();

        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );

        let out = view.last_layout();
        assert_eq!(out.hit_rects.len(), 3);

        let cancel_rect = out
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_CANCEL)
            .map(|hr| hr.rect)
            .expect("cancel hit rect");
        let submit_rect = out
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_SUBMIT)
            .map(|hr| hr.rect)
            .expect("submit hit rect");
        let eye_rect = out
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_TOGGLE_REVEAL)
            .map(|hr| hr.rect)
            .expect("eye toggle hit rect");

        assert!(cancel_rect.width > 0.0 && cancel_rect.height > 0.0);
        assert!(submit_rect.width > 0.0 && submit_rect.height > 0.0);
        assert!(eye_rect.width > 0.0 && eye_rect.height > 0.0);
        assert!(submit_rect.x > cancel_rect.x);
        assert!(
            cancel_rect.y + cancel_rect.height <= LUKS_LOGICAL_H as f32,
            "buttons must fit inside modal height"
        );
        assert!(
            submit_rect.x + submit_rect.width <= LUKS_LOGICAL_W as f32,
            "buttons must fit inside modal width"
        );

        assert_eq!(
            view.hit_test(
                cancel_rect.x + cancel_rect.width * 0.5,
                cancel_rect.y + cancel_rect.height * 0.5,
            ),
            Some(LuksModalAction::Cancel)
        );
        assert_eq!(
            view.hit_test(
                submit_rect.x + submit_rect.width * 0.5,
                submit_rect.y + submit_rect.height * 0.5,
            ),
            Some(LuksModalAction::Submit)
        );
        assert_eq!(
            view.hit_test(eye_rect.x + eye_rect.width * 0.5, eye_rect.y + eye_rect.height * 0.5),
            Some(LuksModalAction::ToggleReveal)
        );
        assert_eq!(view.hit_test(2.0, 2.0), None);
        assert_eq!(view.hit_test(-10.0, -10.0), None);

        // Typing shows masked dots, reveal toggle switches mode, error triggers danger banner, submitting updates label.
        assert_ne!(pw.handle_key(0x0061, "a", true), crate::ui::PasswordEvent::None);
        assert_ne!(pw.handle_key(0x0062, "b", true), crate::ui::PasswordEvent::None);
        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let has_pill_box = view
            .last_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::RoundedRect { style, .. } if style.border_color == config.theme.highlight));
        assert!(has_pill_box);

        assert!(!view.is_revealed());
        view.toggle_reveal();
        assert!(view.is_revealed());
        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        assert_eq!(view.last_layout().hit_rects.len(), 3);

        pw.trigger_error("Incorrect passphrase");
        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let has_danger =
            view.last_layout().draw_ops.iter().any(
                |op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.danger),
            );
        assert!(has_danger);

        pw.set_submitting(true);
        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32 * 2.0,
            LUKS_LOGICAL_H as f32 * 2.0,
            2.0,
            &mut text,
        );
        assert_eq!(view.last_layout().hit_rects.len(), 3);

        // Hit-testing returns None while closing.
        let now = Instant::now();
        view.start_open(AnimationStyle::Smooth, now);
        view.start_close(AnimationStyle::Smooth, now);
        assert!(view.is_closing());
        assert_eq!(
            view.hit_test(
                cancel_rect.x + cancel_rect.width * 0.5,
                cancel_rect.y + cancel_rect.height * 0.5,
            ),
            None
        );
        assert_eq!(
            view.hit_test(
                submit_rect.x + submit_rect.width * 0.5,
                submit_rect.y + submit_rect.height * 0.5,
            ),
            None
        );
        assert_eq!(
            view.hit_test(eye_rect.x + eye_rect.width * 0.5, eye_rect.y + eye_rect.height * 0.5),
            None
        );
    }

    #[test]
    fn luks_modal_caret_blink_hover_and_is_over_input() {
        let config = ShellConfig::default();
        let req = sample_request();
        let mut pw = PasswordInput::new();
        let mut text = TextEngine::new();
        let mut view = LuksModalView::new();

        assert!(view.caret_visible());
        assert!(!view.set_caret_visible(true));
        assert!(view.set_caret_visible(false));
        assert!(!view.caret_visible());
        assert!(view.set_caret_visible(true));
        assert!(view.caret_visible());

        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );

        let input_rect = view.input_rect.expect("input rect extracted");
        let eye_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_TOGGLE_REVEAL)
            .map(|hr| hr.rect)
            .expect("eye rect");
        let cancel_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_CANCEL)
            .map(|hr| hr.rect)
            .expect("cancel rect");
        let submit_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_SUBMIT)
            .map(|hr| hr.rect)
            .expect("submit rect");

        assert!(view.is_over_input(input_rect.x + 16.0, input_rect.y + input_rect.height * 0.5));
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

        let has_caret_fill = |v: &LuksModalView, color: Rgba| {
            v.last_layout().draw_ops.iter().any(|op| {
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
        };
        assert!(has_caret_fill(&view, config.theme.highlight));
        assert!(view.set_caret_visible(false));
        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        assert!(has_caret_fill(&view, Rgba::new(0, 0, 0, 0)));
        assert!(!has_caret_fill(&view, config.theme.highlight));

        // Submitting removes the caret bar.
        assert!(view.set_caret_visible(true));
        pw.set_submitting(true);
        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        assert!(!has_caret_fill(&view, config.theme.highlight));

        // Eye hover transitions and colors the eye icon with theme.text.
        let count_text_color = |v: &LuksModalView, color: Rgba| {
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
        view.layout(
            &config,
            &req,
            &pw,
            LUKS_LOGICAL_W as f32,
            LUKS_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        assert_eq!(count_text_color(&view, config.theme.text), text_before_hover + 1);
        assert_eq!(count_text_color(&view, config.theme.muted), muted_before_hover - 1);
        assert!(view.clear_hover());
        assert!(!view.clear_hover());

        // Closing suppresses input hit-testing.
        let now = Instant::now();
        view.start_open(AnimationStyle::Smooth, now);
        view.start_close(AnimationStyle::Smooth, now);
        assert!(view.is_closing());
        assert!(!view.is_over_input(input_rect.x + 16.0, input_rect.y + input_rect.height * 0.5));
    }
}
