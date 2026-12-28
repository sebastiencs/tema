use std::time::Instant;

use {
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection,
        JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
    },
    xkbcommon::xkb::keysyms,
};

use crate::{
    config::{AnimationStyle, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    ui::{
        fade_rgba,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
        lerp_rgba, ModalMotion,
    },
};

pub const PORTAL_CONSENT_LOGICAL_W: u32 = 420;
pub const PORTAL_CONSENT_LOGICAL_H: u32 = 280;

const HIT_REMEMBER: HitId = HitId(1);
const HIT_DENY: HitId = HitId(2);
const HIT_ALLOW: HitId = HitId(3);

const DEFAULT_SHIELD_ICON: &str = "\u{f132}";
const CHECK_ICON: &str = "\u{f00c}";

/// Payload describing a portal permission consent prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalConsentRequest {
    pub app_id: String,
    pub title: String,
    pub body: String,
    /// Optional nerd-font glyph for the hero emblem (defaults to `"\u{f132}"` when `None`).
    pub icon_glyph: Option<String>,
    /// Show the "Remember this decision" toggle when true (e.g. `persist_mode > 0`).
    pub allow_persist: bool,
    pub confirm_label: String,
    pub deny_label: String,
}

/// Interactive action produced by pointer hit-testing or keyboard navigation in
/// [`PortalConsentModalView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortalConsentAction {
    ToggleRemember,
    Allow,
    Deny,
}

/// Reusable Centered Hero Sheet for portal permission consent prompts, laid out with `taffy`.
pub struct PortalConsentModalView {
    last_layout: LayoutOutput,
    motion: ModalMotion,
    remember: bool,
    focused_allow: bool,
}

impl Default for PortalConsentModalView {
    fn default() -> Self {
        Self::new()
    }
}

impl PortalConsentModalView {
    /// Create a new [`PortalConsentModalView`] with `remember = false` and `focused_allow = true`.
    pub fn new() -> Self {
        Self {
            last_layout: LayoutOutput::default(),
            motion: ModalMotion::new(),
            remember: false,
            focused_allow: true,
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

    /// Whether the `"Remember this decision"` checkbox is currently checked.
    pub fn remember(&self) -> bool {
        self.remember
    }

    /// Set whether `"Remember this decision"` is checked.
    pub fn set_remember(&mut self, v: bool) {
        self.remember = v;
    }

    /// Toggle the `"Remember this decision"` checkbox state.
    pub fn toggle_remember(&mut self) {
        self.remember = !self.remember;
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
        req: &PortalConsentRequest,
        hovered_hit: Option<HitId>,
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
        let pad_top = 18.0 * s;
        let pad_bottom = 18.0 * s;
        let gap = 9.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let inner_w = (w - 2.0 * (pad_x + border_w)).max(80.0);

        let glyph = req.icon_glyph.as_deref().unwrap_or(DEFAULT_SHIELD_ICON);
        let emblem = build_hero_emblem(theme, glyph, s, border_w);
        let hero_head = build_hero_header(theme, req, inner_w, s, border_w);

        let mut children = vec![
            emblem,
            hero_head,
            UiNode {
                style: Style { flex_grow: 1.0, ..Default::default() },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            },
        ];

        if req.allow_persist {
            children.push(build_remember_row(
                theme,
                self.remember,
                hovered_hit == Some(HIT_REMEMBER),
                inner_w,
                s,
                border_w,
            ));
        }

        children.push(build_buttons_row(
            theme,
            req,
            hovered_hit,
            self.focused_allow,
            inner_w,
            s,
            border_w,
        ));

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

    /// Recompute layout and paint the permission consent modal via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
        req: &PortalConsentRequest,
        hovered_hit: Option<HitId>,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) {
        self.layout(config, req, hovered_hit, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Hit-test interactive targets at physical coordinates `(px, py)`.
    pub fn hit_test(&self, px: f32, py: f32) -> Option<(HitId, PortalConsentAction)> {
        if self.motion.is_closing() {
            return None;
        }
        let id = self.last_layout.hit_test(px, py)?;
        let action = match id {
            HIT_REMEMBER => PortalConsentAction::ToggleRemember,
            HIT_DENY => PortalConsentAction::Deny,
            HIT_ALLOW => PortalConsentAction::Allow,
            _ => return None,
        };
        Some((id, action))
    }

    /// Handle a key press (`xkbcommon::xkb::keysyms::KEY_*`).
    ///
    /// Returns [`PortalConsentAction::ToggleRemember`] without mutating `self.remember` so
    /// callers apply `toggle_remember()` uniformly across keyboard and pointer events.
    pub fn handle_key(&mut self, keysym: u32, allow_persist: bool) -> Option<PortalConsentAction> {
        match keysym {
            keysyms::KEY_Escape => Some(PortalConsentAction::Deny),
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => Some(if self.focused_allow {
                PortalConsentAction::Allow
            } else {
                PortalConsentAction::Deny
            }),
            keysyms::KEY_space => allow_persist.then_some(PortalConsentAction::ToggleRemember),
            keysyms::KEY_Left | keysyms::KEY_Right | keysyms::KEY_Tab => {
                self.focused_allow = !self.focused_allow;
                None
            }
            _ => None,
        }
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

fn build_hero_emblem(theme: &ThemeConfig, glyph: &str, s: f32, border_w: f32) -> UiNode {
    let size = 44.0 * s;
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
        content: UiContent::Container(vec![icon_node(glyph, theme, 19.0 * s, theme.highlight)]),
    }
}

fn build_hero_header(
    theme: &ThemeConfig,
    req: &PortalConsentRequest,
    inner_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let app_label = if req.app_id.is_empty() { "An application" } else { &req.app_id };
    let app_badge = UiNode {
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
            app_label,
            theme,
            10.5 * s,
            true,
            theme.highlight,
            Some((inner_w - 22.0 * s).max(40.0)),
        )]),
    };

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
            text_node(req.title.as_str(), theme, 15.0 * s, true, theme.text, Some(inner_w)),
            app_badge,
            text_node(
                req.body.as_str(),
                theme,
                12.0 * s,
                false,
                theme.secondary_text,
                Some(inner_w),
            ),
        ]),
    }
}

fn build_remember_row(
    theme: &ThemeConfig,
    checked: bool,
    hovered: bool,
    inner_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let box_size = 16.0 * s;
    let (box_fill, box_border) = if checked {
        (theme.highlight, theme.highlight)
    } else {
        (
            lerp_rgba(theme.background, theme.surface, 0.5),
            if hovered { theme.highlight } else { theme.accent },
        )
    };
    let checkbox_children = if checked {
        vec![icon_node(CHECK_ICON, theme, 10.5 * s, theme.background)]
    } else {
        Vec::new()
    };

    let checkbox = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(box_size),
                height: Dimension::length(box_size),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            box_fill,
            4.0 * s,
            border_w,
            box_border,
        )),
        hit_id: None,
        content: UiContent::Container(checkbox_children),
    };

    let row_bg = if hovered {
        UiBackground::RoundedRect(rounded_style(
            lerp_rgba(theme.surface, theme.accent, 0.35),
            8.0 * s,
            border_w,
            fade_rgba(theme.highlight, 0.45),
        ))
    } else {
        UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.surface, 0.45),
            8.0 * s,
            border_w,
            Rgba::new(0, 0, 0, 0),
        ))
    };

    let label_color = if checked || hovered { theme.text } else { theme.secondary_text };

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
                top: LengthPercentage::length(6.0 * s),
                bottom: LengthPercentage::length(6.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: row_bg,
        hit_id: Some(HIT_REMEMBER),
        content: UiContent::Container(vec![
            checkbox,
            text_node(
                "Remember this decision",
                theme,
                11.5 * s,
                false,
                label_color,
                Some((inner_w - 40.0 * s).max(40.0)),
            ),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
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
    req: &PortalConsentRequest,
    hovered_hit: Option<HitId>,
    focused_allow: bool,
    inner_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let deny_hovered = hovered_hit == Some(HIT_DENY);
    let allow_hovered = hovered_hit == Some(HIT_ALLOW);

    let deny_fill =
        if deny_hovered { lerp_rgba(theme.surface, theme.accent, 0.45) } else { theme.surface };
    let deny_border = if !focused_allow {
        theme.highlight
    } else if deny_hovered {
        fade_rgba(theme.highlight, 0.65)
    } else {
        theme.accent
    };
    let deny_text = if !focused_allow || deny_hovered { theme.text } else { theme.secondary_text };

    let allow_fill = if allow_hovered {
        lerp_rgba(theme.highlight, theme.text, 0.15)
    } else if focused_allow {
        theme.highlight
    } else {
        fade_rgba(theme.highlight, 0.78)
    };
    let allow_border = if focused_allow {
        lerp_rgba(theme.highlight, theme.text, 0.35)
    } else if allow_hovered {
        lerp_rgba(theme.highlight, theme.text, 0.2)
    } else {
        theme.highlight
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
                &req.deny_label,
                deny_fill,
                deny_border,
                deny_text,
                HIT_DENY,
                theme,
                border_w,
                s,
            ),
            build_action_button(
                &req.confirm_label,
                allow_fill,
                allow_border,
                theme.background,
                HIT_ALLOW,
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

    fn sample_request(allow_persist: bool) -> PortalConsentRequest {
        PortalConsentRequest {
            app_id: "org.example.RemoteTool".to_string(),
            title: "Allow Remote Control?".to_string(),
            body: "This application wants to control your pointer and keyboard.".to_string(),
            icon_glyph: None,
            allow_persist,
            confirm_label: "Allow".to_string(),
            deny_label: "Deny".to_string(),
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
    fn consent_modal_layout_hit_tests_buttons_and_optional_remember_toggle() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = PortalConsentModalView::new();

        // With allow_persist == true: HIT_REMEMBER, HIT_DENY, and HIT_ALLOW are all present.
        let req_persist = sample_request(true);
        view.layout(
            &config,
            &req_persist,
            None,
            PORTAL_CONSENT_LOGICAL_W as f32,
            PORTAL_CONSENT_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let out = view.last_layout();
        assert_eq!(out.hit_rects.len(), 3);

        for op in &out.draw_ops {
            match op {
                DrawOp::RoundedRect { rect, .. } => {
                    assert!(rect.x >= -0.5 && rect.y >= -0.5);
                    assert!(rect.x + rect.width <= PORTAL_CONSENT_LOGICAL_W as f32 + 0.5);
                    assert!(rect.y + rect.height <= PORTAL_CONSENT_LOGICAL_H as f32 + 0.5);
                }
                DrawOp::Text { x, y, shaped, .. } => {
                    assert!(*x >= 0.0 && *y >= 0.0);
                    assert!(*x + shaped.width <= PORTAL_CONSENT_LOGICAL_W as f32 + 0.5);
                    assert!(*y + shaped.height <= PORTAL_CONSENT_LOGICAL_H as f32 + 0.5);
                }
                DrawOp::Gradient { .. } | DrawOp::SvgIcon { .. } => {}
            }
        }

        let remember_rect = hit_rect(out, HIT_REMEMBER);
        let deny_rect = hit_rect(out, HIT_DENY);
        let allow_rect = hit_rect(out, HIT_ALLOW);

        assert!(remember_rect.width > 0.0 && remember_rect.height > 0.0);
        assert!(deny_rect.width > 0.0 && deny_rect.height > 0.0);
        assert!(allow_rect.width > 0.0 && allow_rect.height > 0.0);
        assert!(allow_rect.x > deny_rect.x);
        assert!(deny_rect.y > remember_rect.y);
        assert!(allow_rect.y + allow_rect.height <= PORTAL_CONSENT_LOGICAL_H as f32);

        assert_eq!(
            view.hit_test(
                remember_rect.x + remember_rect.width * 0.5,
                remember_rect.y + remember_rect.height * 0.5,
            ),
            Some((HIT_REMEMBER, PortalConsentAction::ToggleRemember))
        );
        assert_eq!(
            view.hit_test(
                deny_rect.x + deny_rect.width * 0.5,
                deny_rect.y + deny_rect.height * 0.5,
            ),
            Some((HIT_DENY, PortalConsentAction::Deny))
        );
        assert_eq!(
            view.hit_test(
                allow_rect.x + allow_rect.width * 0.5,
                allow_rect.y + allow_rect.height * 0.5,
            ),
            Some((HIT_ALLOW, PortalConsentAction::Allow))
        );
        assert_eq!(view.hit_test(2.0, 2.0), None);
        assert_eq!(view.hit_test(-5.0, -5.0), None);

        // With allow_persist == false: HIT_REMEMBER is absent; only HIT_DENY and HIT_ALLOW exist.
        let req_no_persist = sample_request(false);
        view.layout(
            &config,
            &req_no_persist,
            Some(HIT_ALLOW),
            PORTAL_CONSENT_LOGICAL_W as f32,
            PORTAL_CONSENT_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let out_no_persist = view.last_layout();
        assert_eq!(out_no_persist.hit_rects.len(), 2);
        assert!(out_no_persist
            .hit_rects
            .iter()
            .all(|hr| hr.id != HIT_REMEMBER));
        assert!(out_no_persist.hit_rects.iter().any(|hr| hr.id == HIT_DENY));
        assert!(out_no_persist.hit_rects.iter().any(|hr| hr.id == HIT_ALLOW));

        // Closing modal suppresses hit-testing.
        view.start_close(AnimationStyle::Smooth, Instant::now());
        assert_eq!(
            view.hit_test(
                allow_rect.x + allow_rect.width * 0.5,
                allow_rect.y + allow_rect.height * 0.5,
            ),
            None
        );
    }

    #[test]
    fn consent_modal_keyboard_navigation_and_toggle() {
        let mut view = PortalConsentModalView::new();
        assert!(!view.remember());

        // Escape always denies.
        assert_eq!(view.handle_key(keysyms::KEY_Escape, true), Some(PortalConsentAction::Deny));
        assert_eq!(view.handle_key(keysyms::KEY_Escape, false), Some(PortalConsentAction::Deny));

        // Default focus is Allow -> Return confirms Allow.
        assert_eq!(view.handle_key(keysyms::KEY_Return, true), Some(PortalConsentAction::Allow));
        assert_eq!(view.handle_key(keysyms::KEY_KP_Enter, true), Some(PortalConsentAction::Allow));

        // Tab flips focus to Deny -> Return returns Deny; Left/Right flips back to Allow.
        assert_eq!(view.handle_key(keysyms::KEY_Tab, true), None);
        assert_eq!(view.handle_key(keysyms::KEY_Return, true), Some(PortalConsentAction::Deny));
        assert_eq!(view.handle_key(keysyms::KEY_Left, true), None);
        assert_eq!(view.handle_key(keysyms::KEY_Return, true), Some(PortalConsentAction::Allow));
        assert_eq!(view.handle_key(keysyms::KEY_Right, true), None);
        assert_eq!(view.handle_key(keysyms::KEY_Return, true), Some(PortalConsentAction::Deny));

        // Space returns ToggleRemember only when allow_persist == true, without mutating remember.
        assert_eq!(view.handle_key(keysyms::KEY_space, false), None);
        assert!(!view.remember());

        assert_eq!(
            view.handle_key(keysyms::KEY_space, true),
            Some(PortalConsentAction::ToggleRemember)
        );
        assert!(!view.remember(), "handle_key must not mutate remember directly");

        view.toggle_remember();
        assert!(view.remember());
        view.set_remember(false);
        assert!(!view.remember());
    }
}
