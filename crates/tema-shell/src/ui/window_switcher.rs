use std::{collections::HashMap, ops::Range};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    config::{Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, GlesTexture, RectF, RoundedRectStyle, TextEngine},
    ui::{
        launcher::LauncherIconCache,
        layout::{
            compute_layout, fade_rgba, x11_badge_node, HitId, LayoutOutput, TextSpec, UiBackground,
            UiContent, UiNode,
        },
    },
};

/// Maximum number of cards simultaneously visible in the `strip` switcher layout.
pub const SWITCHER_MAX_VISIBLE_STRIP_CARDS: usize = 5;

const MIN_CARD_WIDTH_LOGICAL: u32 = 140;
const MAX_CARD_WIDTH_LOGICAL: u32 = 360;
const MIN_THUMB_HEIGHT_LOGICAL: u32 = 88;
const MAX_THUMB_HEIGHT_LOGICAL: u32 = 200;

const OUTER_PAD_LOGICAL: u32 = 16;
const CARD_GAP_LOGICAL: u32 = 12;
const HEADER_HEIGHT_LOGICAL: u32 = 22;
const SECTION_GAP_LOGICAL: u32 = 10;
const FOOTER_HEIGHT_LOGICAL: u32 = 24;
const CARD_META_HEIGHT_LOGICAL: u32 = 34;
const CARD_PAD_LOGICAL: u32 = 8;
const META_GAP_LOGICAL: f32 = 6.0;
const ICON_SLOT_LOGICAL: f32 = 18.0;

const THUMB_SENTINEL_BASE: u64 = u64::MAX - 100;
const ICON_SENTINEL_BASE: u64 = u64::MAX - 200;
const FOOTER_HINT_TEXT: &str =
    "Tab Next  ·  Shift+Tab Prev  ·  Esc Cancel  ·  Release Alt to focus";

/// Metadata for a single window card rendered inside [`WindowSwitcherView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitcherCardData {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace_index: Option<u32>,
    pub foreign_toplevel_id: Option<String>,
    pub icon_key: Option<String>,
    pub selected: bool,
    pub xwayland: bool,
}

/// Interactive action emitted when clicking inside [`WindowSwitcherView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowSwitcherAction {
    FocusWindow(u64),
}

/// Compute the logical `(width, height)` for the `strip` window switcher overlay.
pub fn switcher_strip_logical_size(card_count: usize, card_width: u32) -> (u32, u32) {
    let visible = card_count.clamp(1, SWITCHER_MAX_VISIBLE_STRIP_CARDS) as u32;
    let card_w = card_width.clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
    let thumb_h = (card_w * 9 / 16).clamp(MIN_THUMB_HEIGHT_LOGICAL, MAX_THUMB_HEIGHT_LOGICAL);
    let total_w = OUTER_PAD_LOGICAL * 2
        + visible * (card_w + CARD_PAD_LOGICAL * 2)
        + visible.saturating_sub(1) * CARD_GAP_LOGICAL;
    let total_h = OUTER_PAD_LOGICAL * 2
        + HEADER_HEIGHT_LOGICAL
        + SECTION_GAP_LOGICAL
        + (thumb_h + CARD_META_HEIGHT_LOGICAL + CARD_PAD_LOGICAL * 2)
        + SECTION_GAP_LOGICAL
        + FOOTER_HEIGHT_LOGICAL;
    (total_w, total_h)
}

/// GPU-rendered Alt+Tab window switcher view (`strip` thumbnail filmstrip layout).
pub struct WindowSwitcherView {
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, WindowSwitcherAction>,
    thumb_rects: Vec<(Option<String>, RectF)>,
    icon_rects: Vec<(Option<String>, RectF)>,
    scroll_offset: usize,
    hovered_window_id: Option<u64>,
}

impl Default for WindowSwitcherView {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowSwitcherView {
    /// Create a new [`WindowSwitcherView`] in its default state.
    pub fn new() -> Self {
        Self {
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            thumb_rects: Vec::new(),
            icon_rects: Vec::new(),
            scroll_offset: 0,
            hovered_window_id: None,
        }
    }

    /// Compute the sliding visible card range of up to [`SWITCHER_MAX_VISIBLE_STRIP_CARDS`]
    /// cards containing `selected_index`.
    pub fn visible_range(&self, card_count: usize, selected_index: usize) -> Range<usize> {
        compute_visible_range(card_count, selected_index, self.scroll_offset)
    }

    /// Update hovered card state from physical pointer coordinates, returning `true` if changed.
    pub fn set_hovered(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next = match self.hit_test(phys_x, phys_y) {
            Some(WindowSwitcherAction::FocusWindow(id)) => Some(id),
            None => None,
        };
        if self.hovered_window_id == next {
            return false;
        }
        self.hovered_window_id = next;
        true
    }

    /// Clear any active card hover on pointer leave, returning `true` if hover changed.
    pub fn clear_hover(&mut self) -> bool {
        self.hovered_window_id.take().is_some()
    }

    /// Hit-test switcher cards at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<WindowSwitcherAction> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        self.hit_actions.get(&id).copied()
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Access the extracted thumbnail slot rectangles and optional `foreign_toplevel_id`s.
    pub fn thumb_rects(&self) -> &[(Option<String>, RectF)] {
        &self.thumb_rects
    }

    /// Access the extracted app-icon slot rectangles and optional icon keys.
    pub fn icon_rects(&self) -> &[(Option<String>, RectF)] {
        &self.icon_rects
    }

    /// Build and compute the `taffy` layout for `(phys_w, phys_h)` at `scale`, extracting
    /// thumbnail and app-icon sentinel rectangles out of `last_layout.hit_rects`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        text: &mut TextEngine,
        config: &ShellConfig,
        cards: &[SwitcherCardData],
        selected_index: usize,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        self.hit_actions.clear();
        self.thumb_rects.clear();
        self.icon_rects.clear();

        let range = compute_visible_range(cards.len(), selected_index, self.scroll_offset);
        self.scroll_offset = range.start;
        let visible_cards = &cards[range];

        let s = scale.max(0.5);
        let w = (phys_w as f32).max(1.0);
        let h = (phys_h as f32).max(1.0);
        let theme = &config.theme;
        let outer_border_w = (1.0 * s).max(1.0);
        let outer_pad = (OUTER_PAD_LOGICAL as f32 * s - outer_border_w).max(0.0);
        let inner_w = (w - (outer_pad + outer_border_w) * 2.0).max(40.0 * s);

        let card_w_logical = config
            .switcher
            .card_width
            .clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
        let thumb_h_logical =
            (card_w_logical * 9 / 16).clamp(MIN_THUMB_HEIGHT_LOGICAL, MAX_THUMB_HEIGHT_LOGICAL);

        let header = build_header(theme, cards.len(), selected_index, s);

        let strip_row = if visible_cards.is_empty() {
            build_empty_state(theme, s)
        } else {
            let mut card_nodes = Vec::with_capacity(visible_cards.len());
            for (idx, card) in visible_cards.iter().enumerate() {
                let hit_id = HitId(idx as u64 + 1);
                let thumb_sentinel_id = HitId(THUMB_SENTINEL_BASE - idx as u64);
                let icon_sentinel_id = HitId(ICON_SENTINEL_BASE - idx as u64);
                self.hit_actions
                    .insert(hit_id, WindowSwitcherAction::FocusWindow(card.window_id));
                let is_hovered = !card.selected && self.hovered_window_id == Some(card.window_id);
                card_nodes.push(build_strip_card(
                    theme,
                    card,
                    card_w_logical,
                    thumb_h_logical,
                    hit_id,
                    thumb_sentinel_id,
                    icon_sentinel_id,
                    is_hovered,
                    s,
                    text,
                ));
            }
            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::STRETCH,
                    flex_grow: 1.0,
                    gap: Size {
                        width: LengthPercentage::length(CARD_GAP_LOGICAL as f32 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(card_nodes),
            }
        };

        let footer = build_footer(theme, inner_w, s, text);

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                padding: uniform_padding(outer_pad),
                border: uniform_padding(outer_border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(SECTION_GAP_LOGICAL as f32 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                14.0 * s,
                outer_border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(vec![header, strip_row, footer]),
        };

        self.last_layout = compute_layout(&root, w, h, text);

        // Extract sentinel rects and remove them from hit_rects so they never shadow card clicks.
        self.last_layout.hit_rects.retain(|hr| {
            if hr.id.0 <= THUMB_SENTINEL_BASE
                && hr.id.0 > THUMB_SENTINEL_BASE - SWITCHER_MAX_VISIBLE_STRIP_CARDS as u64
            {
                let idx = (THUMB_SENTINEL_BASE - hr.id.0) as usize;
                let ft_id = visible_cards
                    .get(idx)
                    .and_then(|c| c.foreign_toplevel_id.clone());
                self.thumb_rects.push((ft_id, hr.rect));
                false
            } else if hr.id.0 <= ICON_SENTINEL_BASE
                && hr.id.0 > ICON_SENTINEL_BASE - SWITCHER_MAX_VISIBLE_STRIP_CARDS as u64
            {
                let idx = (ICON_SENTINEL_BASE - hr.id.0) as usize;
                let icon_key = visible_cards.get(idx).and_then(|c| c.icon_key.clone());
                self.icon_rects.push((icon_key, hr.rect));
                false
            } else {
                true
            }
        });
    }

    /// Recompute layout, paint the switcher UI, and blit live window thumbnails and app icons.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
        cards: &[SwitcherCardData],
        selected_index: usize,
        thumbnails: &HashMap<String, GlesTexture>,
        icons: &mut LauncherIconCache,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        self.layout(text, config, cards, selected_index, phys_w, phys_h, scale);
        self.last_layout.paint(renderer, text);

        let range = compute_visible_range(cards.len(), selected_index, self.scroll_offset);
        let visible_cards = &cards[range];
        let s = scale.max(0.5);
        let thumb_border_w = (1.0 * s).max(1.0);
        let thumb_radius = 8.0 * s;
        let icon_radius = 4.0 * s;
        let white = Rgba::rgb(0xFF, 0xFF, 0xFF);
        let mut pending_monograms = Vec::new();

        for (idx, (ft_id, rect)) in self.thumb_rects.iter().enumerate() {
            let inner = inset_rect(*rect, thumb_border_w);
            if let Some(tex) = ft_id.as_deref().and_then(|id| thumbnails.get(id)) {
                let fitted = fit_aspect_rect(inner, tex.width(), tex.height());
                renderer.draw_texture(fitted, (thumb_radius - thumb_border_w).max(0.0), tex, white);
                continue;
            }

            let card = visible_cards.get(idx);
            if let Some(tex) = card
                .and_then(|c| c.icon_key.as_deref())
                .and_then(|key| icons.get_or_load(renderer, key))
            {
                let icon_dim = (inner.width.min(inner.height) * 0.45).clamp(24.0 * s, 48.0 * s);
                let icon_rect = RectF {
                    x: inner.x + (inner.width - icon_dim) * 0.5,
                    y: inner.y + (inner.height - icon_dim) * 0.5,
                    width: icon_dim,
                    height: icon_dim,
                };
                renderer.draw_texture(icon_rect, 6.0 * s, tex, white);
                continue;
            }

            if let Some(card) = card {
                let letter = fallback_monogram(card);
                let font_size = (inner.height * 0.34).clamp(14.0, 36.0 * s);
                let shaped = text.shape_line(&letter, &config.theme.font, font_size, true, None);
                let gx = inner.x + (inner.width - shaped.width) * 0.5;
                let gy = inner.y + (inner.height - shaped.height) * 0.5;
                pending_monograms.push((gx, gy, shaped, config.theme.secondary_text));
            }
        }

        for (idx, (icon_key, rect)) in self.icon_rects.iter().enumerate() {
            if let Some(tex) = icon_key
                .as_deref()
                .and_then(|key| icons.get_or_load(renderer, key))
            {
                renderer.draw_texture(*rect, icon_radius, tex, white);
            } else if let Some(card) = visible_cards.get(idx) {
                let letter = fallback_monogram(card);
                let font_size = (rect.height * 0.55).max(8.0);
                let shaped = text.shape_line(&letter, &config.theme.font, font_size, true, None);
                let gx = rect.x + (rect.width - shaped.width) * 0.5;
                let gy = rect.y + (rect.height - shaped.height) * 0.5;
                pending_monograms.push((gx, gy, shaped, config.theme.secondary_text));
            }
        }

        if !pending_monograms.is_empty() {
            renderer.sync_text_atlas(text);
            for (gx, gy, shaped, color) in &pending_monograms {
                renderer.draw_text(*gx, *gy, shaped, *color);
            }
        }
    }
}

fn compute_visible_range(
    card_count: usize,
    selected_index: usize,
    scroll_offset: usize,
) -> Range<usize> {
    if card_count == 0 {
        return 0..0;
    }
    let visible_len = card_count.min(SWITCHER_MAX_VISIBLE_STRIP_CARDS);
    let sel = selected_index.min(card_count - 1);
    let max_start = card_count - visible_len;
    let mut start = scroll_offset.min(max_start);
    if sel < start {
        start = sel;
    } else if sel >= start + visible_len {
        start = sel + 1 - visible_len;
    }
    start..(start + visible_len)
}

fn build_header(theme: &ThemeConfig, total_cards: usize, selected_index: usize, s: f32) -> UiNode {
    let counter = if total_cards == 0 {
        "0 / 0".to_string()
    } else {
        format!("{} / {}", selected_index.min(total_cards - 1) + 1, total_cards)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(HEADER_HEIGHT_LOGICAL as f32 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("WINDOW SWITCHER", theme, 10.5 * s, true, theme.muted),
            text_node(counter, theme, 11.0 * s, false, theme.secondary_text),
        ]),
    }
}

fn build_empty_state(theme: &ThemeConfig, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            "No open windows",
            theme,
            12.0 * s,
            false,
            theme.muted,
        )]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_strip_card(
    theme: &ThemeConfig,
    card: &SwitcherCardData,
    card_w_logical: u32,
    thumb_h_logical: u32,
    hit_id: HitId,
    thumb_sentinel_id: HitId,
    icon_sentinel_id: HitId,
    is_hovered: bool,
    s: f32,
    text: &mut TextEngine,
) -> UiNode {
    let card_border_w = (1.5 * s).max(1.5);
    let card_pad = (CARD_PAD_LOGICAL as f32 * s - card_border_w).max(0.0);
    let card_outer_w = (card_w_logical + CARD_PAD_LOGICAL * 2) as f32 * s;
    let card_outer_h =
        (thumb_h_logical + CARD_META_HEIGHT_LOGICAL + CARD_PAD_LOGICAL * 2) as f32 * s;
    let inner_card_w = card_w_logical as f32 * s;
    let thumb_h = thumb_h_logical as f32 * s;
    let meta_h =
        (CARD_META_HEIGHT_LOGICAL as f32 * s - META_GAP_LOGICAL * s).max(ICON_SLOT_LOGICAL * s);
    let gap = META_GAP_LOGICAL * s;
    let thin_border = (1.0 * s).max(1.0);

    let (card_fill, card_border_color, title_color) = if card.selected {
        (theme.surface, theme.highlight, theme.text)
    } else if is_hovered {
        (fade_rgba(theme.surface, 0.72), theme.accent, theme.text)
    } else {
        (fade_rgba(theme.surface, 0.32), fade_rgba(theme.accent, 0.35), theme.secondary_text)
    };

    let thumb_box = UiNode {
        style: Style {
            display: Display::Flex,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(thumb_h),
            },
            border: uniform_padding(thin_border),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.accent, 0.18),
            8.0 * s,
            thin_border,
            fade_rgba(theme.accent, 0.42),
        )),
        hit_id: Some(thumb_sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    let icon_size = ICON_SLOT_LOGICAL * s;
    let icon_slot = UiNode {
        style: Style {
            display: Display::Flex,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(icon_size),
                height: Dimension::length(icon_size),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.accent, 0.28),
            4.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(icon_sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    let mut trailing_nodes = Vec::new();
    let mut reserved_w = icon_size + gap;

    if let Some(ws) = card.workspace_index {
        let ws_label = format!("WS {ws}");
        let ws_text_w = text
            .shape_line(&ws_label, &theme.font, 9.5 * s, true, None)
            .width;
        let ws_pill_w = ws_text_w + (5.0 * s + thin_border) * 2.0;
        reserved_w += ws_pill_w + gap;
        trailing_nodes.push(ws_pill_node(&ws_label, theme, s, thin_border));
    }

    if card.xwayland {
        let x11_text_w = text
            .shape_line("X11", &theme.font, 9.5 * s, true, None)
            .width;
        let x11_pill_w = x11_text_w + (4.0 * s + thin_border) * 2.0;
        reserved_w += x11_pill_w + gap;
        trailing_nodes.push(x11_badge_node(theme, s));
    }

    let raw_title = if !card.title.trim().is_empty() {
        card.title.as_str()
    } else if !card.app_id.trim().is_empty() {
        card.app_id.as_str()
    } else {
        "Untitled"
    };
    let title_max_w = (inner_card_w - reserved_w).max(20.0 * s);
    let title_text = truncate_single_line_to_width(
        raw_title,
        &theme.font,
        11.5 * s,
        card.selected,
        title_max_w,
        text,
    );

    let mut title_node = text_node(title_text, theme, 11.5 * s, card.selected, title_color);
    title_node.style.flex_grow = 1.0;
    title_node.style.flex_shrink = 1.0;

    let mut meta_children = Vec::with_capacity(2 + trailing_nodes.len());
    meta_children.push(icon_slot);
    meta_children.push(title_node);
    meta_children.extend(trailing_nodes);

    let meta_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(meta_h),
            },
            gap: Size {
                width: LengthPercentage::length(gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(meta_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 1.0,
            size: Size {
                width: Dimension::length(card_outer_w),
                height: Dimension::length(card_outer_h),
            },
            padding: uniform_padding(card_pad),
            border: uniform_padding(card_border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(gap),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            card_fill,
            10.0 * s,
            card_border_w,
            card_border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![thumb_box, meta_row]),
    }
}

fn ws_pill_node(label: &str, theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
    let pad_x = 5.0 * s;
    let pad_y = 1.0 * s;
    UiNode {
        style: Style {
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.accent, 0.35),
            4.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.to_string(),
            font_family: theme.font.clone(),
            font_size_px: 9.5 * s,
            bold: true,
            color: theme.secondary_text,
        }),
    }
}

fn build_footer(theme: &ThemeConfig, inner_w: f32, s: f32, text: &mut TextEngine) -> UiNode {
    let hint = truncate_single_line_to_width(
        FOOTER_HINT_TEXT,
        &theme.font,
        10.5 * s,
        false,
        (inner_w - 8.0 * s).max(40.0 * s),
        text,
    );

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(FOOTER_HEIGHT_LOGICAL as f32 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(hint, theme, 10.5 * s, false, theme.muted)]),
    }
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

fn fallback_monogram(card: &SwitcherCardData) -> String {
    let source =
        if !card.app_id.trim().is_empty() { card.app_id.as_str() } else { card.title.as_str() };
    source
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".to_string())
}

fn inset_rect(rect: RectF, inset: f32) -> RectF {
    if rect.width <= inset * 2.0 || rect.height <= inset * 2.0 {
        return rect;
    }
    RectF {
        x: rect.x + inset,
        y: rect.y + inset,
        width: rect.width - inset * 2.0,
        height: rect.height - inset * 2.0,
    }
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
    use {super::*, crate::ui::layout::DrawOp};

    fn sample_cards(count: usize, selected_idx: usize) -> Vec<SwitcherCardData> {
        (0..count)
            .map(|i| SwitcherCardData {
                window_id: 100 + i as u64,
                title: format!("Window {i} — Very Long Application Title For Testing Truncation"),
                app_id: format!("app-{i}"),
                workspace_index: Some((i as u32) + 1),
                foreign_toplevel_id: Some(format!("ft-{i}")),
                icon_key: Some(format!("icon-{i}")),
                selected: i == selected_idx,
                xwayland: i % 2 == 1,
            })
            .collect()
    }

    #[test]
    fn strip_logical_size_scales_and_clamps_to_five_visible_cards() {
        let (w1, h1) = switcher_strip_logical_size(1, 200);
        let (w3, h3) = switcher_strip_logical_size(3, 200);
        let (w5, h5) = switcher_strip_logical_size(5, 200);
        let (w9, h9) = switcher_strip_logical_size(9, 200);

        assert_eq!(w1, 248);
        assert_eq!(w3, 704);
        assert_eq!(w5, 1160);
        assert_eq!(w9, w5);
        assert_eq!(h1, 260);
        assert_eq!(h3, h1);
        assert_eq!(h5, h1);
        assert_eq!(h9, h1);

        // 0 cards clamps to 1 visible card; card_width clamps to [140, 360].
        assert_eq!(switcher_strip_logical_size(0, 200), (w1, h1));
        assert_eq!(switcher_strip_logical_size(2, 80), switcher_strip_logical_size(2, 140));
        assert_eq!(switcher_strip_logical_size(2, 500), switcher_strip_logical_size(2, 360));
    }

    #[test]
    fn visible_range_scrolls_to_keep_selected_in_view() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();

        // Empty list.
        assert_eq!(view.visible_range(0, 0), 0..0);

        // Pre-layout query with selection past 5 cards slides immediately.
        assert_eq!(view.visible_range(9, 6), 2..7);

        // Layout across advancing selections and wrap back to 0.
        let cards_0 = sample_cards(9, 0);
        let (w, h) = switcher_strip_logical_size(cards_0.len(), config.switcher.card_width);
        view.layout(&mut text, &config, &cards_0, 0, w, h, 1.0);
        assert_eq!(view.visible_range(9, 0), 0..5);
        assert_eq!(view.visible_range(9, 4), 0..5);

        let cards_5 = sample_cards(9, 5);
        view.layout(&mut text, &config, &cards_5, 5, w, h, 1.0);
        assert_eq!(view.visible_range(9, 5), 1..6);

        let cards_7 = sample_cards(9, 7);
        view.layout(&mut text, &config, &cards_7, 7, w, h, 1.0);
        assert_eq!(view.visible_range(9, 7), 3..8);

        // Wrapping back to 0 slides window back to 0..5.
        view.layout(&mut text, &config, &cards_0, 0, w, h, 1.0);
        assert_eq!(view.visible_range(9, 0), 0..5);
    }

    #[test]
    fn strip_layout_produces_focus_window_hits_within_bounds() {
        let config = ShellConfig::default();
        let cards = sample_cards(3, 0);
        let (w, h) = switcher_strip_logical_size(cards.len(), config.switcher.card_width);
        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();

        view.layout(&mut text, &config, &cards, 0, w, h, 1.0);

        // Exactly 3 card hit rects remain; all sentinel HitIds were retained out.
        assert_eq!(view.last_layout().hit_rects.len(), 3);
        assert_eq!(view.thumb_rects().len(), 3);
        assert_eq!(view.icon_rects().len(), 3);
        assert!(view
            .last_layout()
            .hit_rects
            .iter()
            .all(|hr| hr.id.0 >= 1 && hr.id.0 <= 3));

        for (idx, card) in cards.iter().enumerate() {
            let hr = &view.last_layout().hit_rects[idx];
            assert!(hr.rect.x >= 0.0 && hr.rect.y >= 0.0);
            assert!(hr.rect.x + hr.rect.width <= w as f32 + 0.5);
            assert!(hr.rect.y + hr.rect.height <= h as f32 + 0.5);

            // Clicking the card center, thumbnail center, and icon center all focus this window.
            assert_eq!(
                view.hit_test(hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
            let thumb_r = view.thumb_rects()[idx].1;
            assert_eq!(
                view.hit_test(thumb_r.x + thumb_r.width * 0.5, thumb_r.y + thumb_r.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
            let icon_r = view.icon_rects()[idx].1;
            assert_eq!(
                view.hit_test(icon_r.x + icon_r.width * 0.5, icon_r.y + icon_r.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
        }

        // Hover tracking updates in physical pixels and clears cleanly.
        let card1_rect = view.last_layout().hit_rects[1].rect;
        assert!(view.set_hovered(
            card1_rect.x + card1_rect.width * 0.5,
            card1_rect.y + card1_rect.height * 0.5,
        ));
        assert!(!view.set_hovered(
            card1_rect.x + card1_rect.width * 0.5,
            card1_rect.y + card1_rect.height * 0.5,
        ));
        assert!(view.clear_hover());
        assert!(!view.clear_hover());

        // Outside the card strip returns None.
        assert_eq!(view.hit_test(2.0, 2.0), None);
        assert_eq!(view.hit_test(w as f32 + 10.0, h as f32 * 0.5), None);

        // Verify WS pills and X11 badge are emitted inside bounds.
        let texts: Vec<&str> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { .. } => Some("text"),
                _ => None,
            })
            .collect();
        // 2 header + 3 titles + 3 WS pills + 1 X11 badge + 1 footer = 10 text ops.
        assert_eq!(texts.len(), 10);
    }
}
