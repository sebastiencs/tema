use {
    std::time::Instant,
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection,
        JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
    },
    tema_ipc::AnrWindow,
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

pub const ANR_LOGICAL_W: u32 = 380;
pub const ANR_LOGICAL_H: u32 = 240;

const HIT_WAIT: HitId = HitId(1);
const HIT_FORCE_QUIT: HitId = HitId(2);

const WARNING_ICON: &str = "\u{f071}";
const MAX_SUBTITLE_CHARS: usize = 52;
const WAYLAND_PROCESS_NOTICE: &str = "Force quitting will close all windows of this process.";

/// Interactive button action returned by [`AnrModalView::hit_test`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnrModalAction {
    Wait,
    ForceQuit,
}

/// Centered Hero Sheet modal for unresponsive applications, laid out with `taffy`.
pub struct AnrModalView {
    last_layout: LayoutOutput,
    motion: ModalMotion,
}

impl Default for AnrModalView {
    fn default() -> Self {
        Self::new()
    }
}

impl AnrModalView {
    /// Create an empty [`AnrModalView`].
    pub fn new() -> Self {
        Self {
            last_layout: LayoutOutput::default(),
            motion: ModalMotion::new(),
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

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale`.
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        window: &AnrWindow,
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

        let emblem = build_hero_emblem(theme, s, border_w);
        let hero_head = build_hero_header(theme, window, inner_w, s);
        let spacer = UiNode {
            style: Style { flex_grow: 1.0, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        };
        let buttons = build_buttons_row(theme, inner_w, s, border_w);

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
            content: UiContent::Container(vec![emblem, hero_head, spacer, buttons]),
        };

        self.last_layout = compute_layout(&root, w, h, text);
        self.motion.apply_to_layout(&mut self.last_layout, w, h, s);
    }

    /// Recompute layout and paint the ANR modal via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        window: &AnrWindow,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, window, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Hit-test `Wait` and `Force Quit` buttons at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<AnrModalAction> {
        if self.motion.is_closing() {
            return None;
        }
        match self.last_layout.hit_test(phys_x, phys_y) {
            Some(HIT_WAIT) => Some(AnrModalAction::Wait),
            Some(HIT_FORCE_QUIT) => Some(AnrModalAction::ForceQuit),
            _ => None,
        }
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }
}

fn format_subtitle(window: &AnrWindow) -> String {
    let app = window.app_id.trim();
    let title = window.title.trim();
    let raw = if !app.is_empty() && !title.is_empty() && !app.eq_ignore_ascii_case(title) {
        format!("{app} — {title}")
    } else if !title.is_empty() {
        title.to_string()
    } else if !app.is_empty() {
        app.to_string()
    } else {
        "This window is not responding.".to_string()
    };
    truncate_chars(&raw, MAX_SUBTITLE_CHARS)
}

fn wayland_process_notice(window: &AnrWindow) -> Option<&'static str> {
    (!window.xwayland).then_some(WAYLAND_PROCESS_NOTICE)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let keep = max_chars.saturating_sub(1);
        let head: String = s.chars().take(keep).collect();
        format!("{head}…")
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

fn build_hero_emblem(theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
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
            fade_rgba(theme.danger, 0.14),
            size * 0.5,
            border_w,
            fade_rgba(theme.danger, 0.35),
        )),
        hit_id: None,
        content: UiContent::Container(vec![icon_node(WARNING_ICON, theme, 19.0 * s, theme.danger)]),
    }
}

fn build_hero_header(theme: &ThemeConfig, window: &AnrWindow, inner_w: f32, s: f32) -> UiNode {
    let mut nodes = vec![
        text_node("Application Not Responding", theme, 15.0 * s, true, theme.text, Some(inner_w)),
        text_node(
            format_subtitle(window),
            theme,
            12.0 * s,
            false,
            theme.secondary_text,
            Some(inner_w),
        ),
    ];
    if let Some(notice) = wayland_process_notice(window) {
        nodes.push(text_node(notice, theme, 10.5 * s, false, theme.muted, Some(inner_w)));
    }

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

fn build_buttons_row(theme: &ThemeConfig, inner_w: f32, s: f32, border_w: f32) -> UiNode {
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
                "Wait",
                theme.surface,
                theme.accent,
                theme.text,
                HIT_WAIT,
                theme,
                border_w,
                s,
            ),
            build_action_button(
                "Force Quit",
                theme.danger,
                theme.danger,
                theme.background,
                HIT_FORCE_QUIT,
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

    fn sample_window(xwayland: bool) -> AnrWindow {
        AnrWindow {
            window_id: 42,
            app_id: "firefox".to_string(),
            title: "Mozilla Firefox — Heavy Page".to_string(),
            pid: Some(1234),
            xwayland,
            snoozed: false,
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
    fn anr_modal_fits_within_logical_bounds_and_hit_tests_buttons() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = AnrModalView::new();
        let win = AnrWindow {
            window_id: 99,
            app_id: "org.example.VeryLongApplicationIdentifier".to_string(),
            title: "An Extremely Long Window Title That Wraps Across Lines".to_string(),
            pid: Some(5555),
            xwayland: false,
            snoozed: false,
        };

        view.layout(&config, &win, ANR_LOGICAL_W as f32, ANR_LOGICAL_H as f32, 1.0, &mut text);

        let out = view.last_layout();
        assert_eq!(out.hit_rects.len(), 2);

        for op in &out.draw_ops {
            match op {
                DrawOp::RoundedRect { rect, .. } => {
                    assert!(rect.x >= -0.5 && rect.y >= -0.5);
                    assert!(rect.x + rect.width <= ANR_LOGICAL_W as f32 + 0.5);
                    assert!(rect.y + rect.height <= ANR_LOGICAL_H as f32 + 0.5);
                }
                DrawOp::Text { x, y, shaped, .. } => {
                    assert!(*x >= 0.0 && *y >= 0.0);
                    assert!(*x + shaped.width <= ANR_LOGICAL_W as f32 + 0.5);
                    assert!(*y + shaped.height <= ANR_LOGICAL_H as f32 + 0.5);
                }
                DrawOp::Gradient { .. } | DrawOp::SvgIcon { .. } => {}
            }
        }

        let wait_rect = hit_rect(out, HIT_WAIT);
        let quit_rect = hit_rect(out, HIT_FORCE_QUIT);
        assert!(wait_rect.width > 0.0 && wait_rect.height > 0.0);
        assert!(quit_rect.width > 0.0 && quit_rect.height > 0.0);
        assert!(quit_rect.x > wait_rect.x);
        assert!(wait_rect.y + wait_rect.height <= ANR_LOGICAL_H as f32);
        assert!(quit_rect.y + quit_rect.height <= ANR_LOGICAL_H as f32);

        assert_eq!(
            view.hit_test(
                wait_rect.x + wait_rect.width * 0.5,
                wait_rect.y + wait_rect.height * 0.5,
            ),
            Some(AnrModalAction::Wait)
        );
        assert_eq!(
            view.hit_test(
                quit_rect.x + quit_rect.width * 0.5,
                quit_rect.y + quit_rect.height * 0.5,
            ),
            Some(AnrModalAction::ForceQuit)
        );
        assert_eq!(view.hit_test(2.0, 2.0), None);
        assert_eq!(view.hit_test(-5.0, -5.0), None);

        // HiDPI 2x layout preserves both interactive targets within scaled bounds.
        view.layout(
            &config,
            &win,
            ANR_LOGICAL_W as f32 * 2.0,
            ANR_LOGICAL_H as f32 * 2.0,
            2.0,
            &mut text,
        );
        let out_2x = view.last_layout();
        assert_eq!(out_2x.hit_rects.len(), 2);
        let quit_rect_2x = hit_rect(out_2x, HIT_FORCE_QUIT);
        assert!(quit_rect_2x.y + quit_rect_2x.height <= ANR_LOGICAL_H as f32 * 2.0);
        assert_eq!(
            view.hit_test(
                quit_rect_2x.x + quit_rect_2x.width * 0.5,
                quit_rect_2x.y + quit_rect_2x.height * 0.5,
            ),
            Some(AnrModalAction::ForceQuit)
        );
    }

    #[test]
    fn anr_modal_wayland_vs_xwayland_notice_renders_properly() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = AnrModalView::new();

        let wayland_win = sample_window(false);
        assert_eq!(wayland_process_notice(&wayland_win), Some(WAYLAND_PROCESS_NOTICE));
        view.layout(
            &config,
            &wayland_win,
            ANR_LOGICAL_W as f32,
            ANR_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let wayland_text_ops: Vec<_> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { shaped, color, .. } => Some((shaped.quads.len(), *color)),
                _ => None,
            })
            .collect();
        let wayland_muted_count = wayland_text_ops
            .iter()
            .filter(|(quads, color)| *quads > 0 && *color == config.theme.muted)
            .count();
        assert_eq!(wayland_muted_count, 1, "Wayland window should render muted process notice");

        let xwayland_win = sample_window(true);
        assert_eq!(wayland_process_notice(&xwayland_win), None);
        view.layout(
            &config,
            &xwayland_win,
            ANR_LOGICAL_W as f32,
            ANR_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let xwayland_text_ops: Vec<_> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { shaped, color, .. } => Some((shaped.quads.len(), *color)),
                _ => None,
            })
            .collect();
        let xwayland_muted_count = xwayland_text_ops
            .iter()
            .filter(|(_, color)| *color == config.theme.muted)
            .count();
        assert_eq!(
            xwayland_muted_count, 0,
            "XWayland window should omit Wayland multi-window process notice"
        );
        assert_eq!(wayland_text_ops.len(), xwayland_text_ops.len() + 1);
    }
}
