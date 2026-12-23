use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Position, Size, Style,
};

use crate::{
    config::{Rgba, ShellConfig, ThemeConfig},
    polkit::PolkitRequest,
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    ui::{
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
        PasswordInput,
    },
};

pub const POLKIT_LOGICAL_W: u32 = 420;
pub const POLKIT_LOGICAL_H: u32 = 260;

const HIT_CANCEL: HitId = HitId(1);
const HIT_SUBMIT: HitId = HitId(2);

/// Interactive button action returned by [`PolkitModalView::hit_test`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolkitModalAction {
    Cancel,
    Submit,
}

/// Centered Clear Navy Polkit authentication modal view laid out with `taffy`.
pub struct PolkitModalView {
    last_layout: LayoutOutput,
}

impl Default for PolkitModalView {
    fn default() -> Self {
        Self::new()
    }
}

impl PolkitModalView {
    /// Create an empty [`PolkitModalView`].
    pub fn new() -> Self {
        Self { last_layout: LayoutOutput::default() }
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        request: &PolkitRequest,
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
        let pad_x = 20.0 * s;
        let pad_y = 16.0 * s;
        let gap = 8.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let inner_w = (w - 2.0 * (pad_x + border_w)).max(80.0);

        let header = build_header(theme, &request.username, s, border_w);
        let details = build_details(theme, request, inner_w, s);
        let password_pill = build_password_pill(theme, password, inner_w, s);

        let mut children = vec![header, details, password_pill];

        if let Some(err_msg) = password.error_message() {
            children.push(UiNode {
                style: Style {
                    max_size: Size {
                        width: LengthPercentageAuto::length(inner_w),
                        height: LengthPercentageAuto::auto(),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Text(TextSpec {
                    text: err_msg.to_string(),
                    font_family: theme.font.clone(),
                    font_size_px: 11.5 * s,
                    bold: false,
                    color: theme.danger,
                }),
            });
        }

        children.push(UiNode {
            style: Style { flex_grow: 1.0, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
        children.push(build_buttons_row(theme, password, inner_w, s, border_w));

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

    /// Recompute layout and paint the Polkit authentication modal via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        request: &PolkitRequest,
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

    /// Hit-test `Cancel` and `Authenticate` buttons at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<PolkitModalAction> {
        match self.last_layout.hit_test(phys_x, phys_y) {
            Some(HIT_CANCEL) => Some(PolkitModalAction::Cancel),
            Some(HIT_SUBMIT) => Some(PolkitModalAction::Submit),
            _ => None,
        }
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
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

fn build_header(theme: &ThemeConfig, username: &str, s: f32, border_w: f32) -> UiNode {
    let user_badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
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
            username,
            theme,
            11.0 * s,
            true,
            theme.highlight,
            None,
        )]),
    };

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
            text_node("Authentication Required", theme, 13.5 * s, true, theme.text, None),
            user_badge,
        ]),
    }
}

fn build_details(theme: &ThemeConfig, request: &PolkitRequest, inner_w: f32, s: f32) -> UiNode {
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
            text_node(
                request.message.as_str(),
                theme,
                12.5 * s,
                false,
                theme.secondary_text,
                Some(inner_w),
            ),
            text_node(
                request.action_id.as_str(),
                theme,
                10.5 * s,
                false,
                theme.muted,
                Some(inner_w),
            ),
        ]),
    }
}

fn build_password_pill(
    theme: &ThemeConfig,
    password: &PasswordInput,
    inner_w: f32,
    s: f32,
) -> UiNode {
    let pill_h = (40.0 * s).max(24.0);
    let pill_border_w = (1.5 * s).max(1.0);
    let shake_px = password.shake_offset_px(s);

    let (pill_text, pill_color) = if password.is_submitting() {
        ("Authenticating...".to_string(), theme.secondary_text)
    } else if !password.is_empty() {
        (password.masked_dots(), theme.text)
    } else {
        ("Enter password".to_string(), theme.muted)
    };

    let pill_border_color = if password.error_message().is_some() {
        theme.danger
    } else if !password.is_empty() || password.is_submitting() {
        theme.highlight
    } else {
        theme.accent
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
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
                left: LengthPercentage::length(16.0 * s),
                right: LengthPercentage::length(16.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_rect(pill_border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            pill_h * 0.5,
            pill_border_w,
            pill_border_color,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            pill_text,
            theme,
            14.5 * s,
            false,
            pill_color,
            Some((inner_w - 32.0 * s).max(20.0)),
        )]),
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
        (theme.surface, theme.accent, theme.muted)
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
                "Authenticate",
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

    fn sample_request() -> PolkitRequest {
        PolkitRequest {
            cookie: "cookie-1".to_string(),
            action_id: "org.freedesktop.systemd1.manage-units".to_string(),
            message: "Authentication is required to restart NetworkManager.service.".to_string(),
            username: "sebastien".to_string(),
        }
    }

    #[test]
    fn polkit_modal_view_layouts_and_hit_tests_cancel_and_submit() {
        let config = ShellConfig::default();
        let req = sample_request();
        let mut pw = PasswordInput::new();
        let mut text = TextEngine::new();
        let mut view = PolkitModalView::new();

        // Empty state renders placeholder and both Cancel / Authenticate hit targets.
        view.layout(
            &config,
            &req,
            &pw,
            POLKIT_LOGICAL_W as f32,
            POLKIT_LOGICAL_H as f32,
            1.0,
            &mut text,
        );

        let out = view.last_layout();
        assert_eq!(out.hit_rects.len(), 2);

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

        assert!(cancel_rect.width > 0.0 && cancel_rect.height > 0.0);
        assert!(submit_rect.width > 0.0 && submit_rect.height > 0.0);
        assert!(submit_rect.x > cancel_rect.x);
        assert!(
            cancel_rect.y + cancel_rect.height <= POLKIT_LOGICAL_H as f32,
            "buttons must fit inside modal height"
        );

        assert_eq!(
            view.hit_test(
                cancel_rect.x + cancel_rect.width * 0.5,
                cancel_rect.y + cancel_rect.height * 0.5,
            ),
            Some(PolkitModalAction::Cancel)
        );
        assert_eq!(
            view.hit_test(
                submit_rect.x + submit_rect.width * 0.5,
                submit_rect.y + submit_rect.height * 0.5,
            ),
            Some(PolkitModalAction::Submit)
        );
        assert_eq!(view.hit_test(2.0, 2.0), None);
        assert_eq!(view.hit_test(-10.0, -10.0), None);

        // Typing shows masked dots, error triggers shake + danger message, submitting shows status.
        assert_ne!(pw.handle_key(0x0061, "a", true), crate::ui::PasswordEvent::None);
        assert_ne!(pw.handle_key(0x0062, "b", true), crate::ui::PasswordEvent::None);
        view.layout(
            &config,
            &req,
            &pw,
            POLKIT_LOGICAL_W as f32,
            POLKIT_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let has_pill_box = view
            .last_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::RoundedRect { style, .. } if style.border_color == config.theme.highlight));
        assert!(has_pill_box);

        pw.trigger_error("Authentication failed");
        view.layout(
            &config,
            &req,
            &pw,
            POLKIT_LOGICAL_W as f32,
            POLKIT_LOGICAL_H as f32,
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
            POLKIT_LOGICAL_W as f32 * 2.0,
            POLKIT_LOGICAL_H as f32 * 2.0,
            2.0,
            &mut text,
        );
        assert_eq!(view.last_layout().hit_rects.len(), 2);
    }
}
