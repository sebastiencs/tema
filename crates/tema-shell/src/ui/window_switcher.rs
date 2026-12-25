use std::{collections::HashMap, ops::Range};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    config::{Rgba, ShellConfig, SwitcherConfig, SwitcherStyle, ThemeConfig},
    render::{GlesRenderer, GlesTexture, RectF, RoundedRectStyle, TextEngine},
    ui::{
        launcher::LauncherIconCache,
        layout::{
            compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
            UiNode,
        },
    },
};

/// Maximum number of cards simultaneously visible in the `strip` switcher layout.
pub const SWITCHER_MAX_VISIBLE_STRIP_CARDS: usize = 5;

/// Maximum number of app icons simultaneously visible in the `dock` switcher layout.
pub const SWITCHER_MAX_VISIBLE_DOCK_ICONS: usize = 8;

const MIN_CARD_WIDTH_LOGICAL: u32 = 140;
const MAX_CARD_WIDTH_LOGICAL: u32 = 360;
const MIN_THUMB_HEIGHT_LOGICAL: u32 = 124;
const MAX_THUMB_HEIGHT_LOGICAL: u32 = 240;

const OUTER_PAD_LOGICAL: u32 = 18;
const CARD_GAP_LOGICAL: u32 = 14;
const HEADER_HEIGHT_LOGICAL: u32 = 26;
const SECTION_GAP_LOGICAL: u32 = 12;
const FOOTER_HEIGHT_LOGICAL: u32 = 22;
const CARD_META_HEIGHT_LOGICAL: u32 = 34;
const CARD_PAD_LOGICAL: u32 = 6;
const META_GAP_LOGICAL: f32 = 8.0;
const ICON_SLOT_LOGICAL: f32 = 20.0;

const DOCK_TILE_W_LOGICAL: u32 = 76;
const DOCK_TILE_H_LOGICAL: u32 = 92;
const DOCK_TILE_GAP_LOGICAL: u32 = 10;
const DOCK_META_BAR_H_LOGICAL: u32 = 32;
const DOCK_MIN_WIDTH_LOGICAL: u32 = 320;
const DOCK_ICON_SIZE_LOGICAL: f32 = 64.0;
const DOCK_WS_ROW_H_LOGICAL: f32 = 16.0;

const CAROUSEL_TOTAL_W_LOGICAL: u32 = 880;
const CAROUSEL_TOTAL_H_LOGICAL: u32 = 356;
const CAROUSEL_HEADER_H_LOGICAL: u32 = 24;
const CAROUSEL_HERO_W_LOGICAL: u32 = 416;
const CAROUSEL_HERO_H_LOGICAL: u32 = 234;
const CAROUSEL_NEIGHBOR_W_LOGICAL: u32 = 200;
const CAROUSEL_NEIGHBOR_H_LOGICAL: u32 = 112;
const CAROUSEL_STAGE_GAP_LOGICAL: u32 = 16;
const CAROUSEL_FOOTER_H_LOGICAL: u32 = 46;
const CAROUSEL_MAX_DOTS: usize = 12;
const CAROUSEL_HINT_TEXT: &str = "Tab Next · Esc Cancel · Release Alt";

const THUMB_SENTINEL_BASE: u64 = u64::MAX - 100;
const ICON_SENTINEL_BASE: u64 = u64::MAX - 200;
const HEADER_ICON_SENTINEL: HitId = HitId(ICON_SENTINEL_BASE - 10);
const FOOTER_HINT_TEXT: &str =
    "Tab Next  ·  Shift+Tab Prev  ·  Esc Cancel  ·  Release Alt to focus";

/// Metadata for a single window card rendered inside [`WindowSwitcherView`].
#[derive(Clone, Debug, PartialEq)]
pub struct SwitcherCardData {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace_index: Option<u32>,
    pub foreign_toplevel_id: Option<String>,
    pub icon_key: Option<String>,
    pub aspect_ratio: Option<f32>,
    pub selected: bool,
    pub xwayland: bool,
}

/// Interactive action emitted when clicking inside [`WindowSwitcherView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowSwitcherAction {
    FocusWindow(u64),
}

fn strip_thumb_height_logical(card_width: u32) -> u32 {
    let base = card_width.clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
    ((base as f32) * 0.88)
        .round()
        .clamp(MIN_THUMB_HEIGHT_LOGICAL as f32, MAX_THUMB_HEIGHT_LOGICAL as f32) as u32
}

fn strip_card_thumb_width(card: &SwitcherCardData, thumb_h: u32, fallback_w: u32) -> u32 {
    let min_w = ((thumb_h as f32 * 0.72).round() as u32).max(128);
    let max_w = ((thumb_h as f32 * 1.78).round() as u32).max(min_w);
    match card.aspect_ratio {
        Some(ar) if ar.is_finite() && ar > 0.0 => {
            ((thumb_h as f32 * ar).round() as u32).clamp(min_w, max_w)
        }
        _ => fallback_w.clamp(min_w, max_w),
    }
}

/// Compute the logical `(width, height)` for the `strip` window switcher overlay.
pub fn switcher_strip_logical_size(card_count: usize, card_width: u32) -> (u32, u32) {
    let visible = card_count.clamp(1, SWITCHER_MAX_VISIBLE_STRIP_CARDS) as u32;
    let card_w = card_width.clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
    let thumb_h = strip_thumb_height_logical(card_w);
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

/// Compute the adaptive logical `(width, height)` for the `strip` layout given concrete cards.
pub fn switcher_strip_logical_size_for_cards(
    cards: &[SwitcherCardData],
    visible_range: Range<usize>,
    card_width: u32,
) -> (u32, u32) {
    let card_w = card_width.clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
    let thumb_h = strip_thumb_height_logical(card_w);
    let total_h = OUTER_PAD_LOGICAL * 2
        + HEADER_HEIGHT_LOGICAL
        + SECTION_GAP_LOGICAL
        + (thumb_h + CARD_META_HEIGHT_LOGICAL + CARD_PAD_LOGICAL * 2)
        + SECTION_GAP_LOGICAL
        + FOOTER_HEIGHT_LOGICAL;

    let slice = cards.get(visible_range).unwrap_or(&[]);
    if slice.is_empty() {
        return switcher_strip_logical_size(1, card_w);
    }

    let cards_w: u32 = slice
        .iter()
        .map(|c| strip_card_thumb_width(c, thumb_h, card_w) + CARD_PAD_LOGICAL * 2)
        .sum();
    let gaps_w = (slice.len() as u32).saturating_sub(1) * CARD_GAP_LOGICAL;
    let total_w = (OUTER_PAD_LOGICAL * 2 + cards_w + gaps_w).max(360);
    (total_w, total_h)
}

/// Computes the logical `(width, height)` for the active [`SwitcherConfig`].
pub fn switcher_logical_size(card_count: usize, switcher: &SwitcherConfig) -> (u32, u32) {
    match switcher.style {
        SwitcherStyle::Strip => switcher_strip_logical_size(card_count, switcher.card_width),
        SwitcherStyle::Dock => {
            let visible = card_count.clamp(1, SWITCHER_MAX_VISIBLE_DOCK_ICONS) as u32;
            let total_w = (OUTER_PAD_LOGICAL * 2
                + visible * DOCK_TILE_W_LOGICAL
                + visible.saturating_sub(1) * DOCK_TILE_GAP_LOGICAL)
                .max(DOCK_MIN_WIDTH_LOGICAL);
            let total_h = OUTER_PAD_LOGICAL * 2
                + DOCK_TILE_H_LOGICAL
                + SECTION_GAP_LOGICAL
                + DOCK_META_BAR_H_LOGICAL;
            (total_w, total_h)
        }
        SwitcherStyle::Carousel => (CAROUSEL_TOTAL_W_LOGICAL, CAROUSEL_TOTAL_H_LOGICAL),
    }
}

/// Computes the adaptive logical `(width, height)` for the active [`SwitcherConfig`] and cards.
pub fn switcher_logical_size_for_cards(
    cards: &[SwitcherCardData],
    visible_range: Range<usize>,
    switcher: &SwitcherConfig,
) -> (u32, u32) {
    match switcher.style {
        SwitcherStyle::Strip => {
            switcher_strip_logical_size_for_cards(cards, visible_range, switcher.card_width)
        }
        SwitcherStyle::Dock | SwitcherStyle::Carousel => {
            switcher_logical_size(cards.len(), switcher)
        }
    }
}

/// GPU-rendered Alt+Tab window switcher view (`strip`, `dock`, and `carousel` layouts).
pub struct WindowSwitcherView {
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, WindowSwitcherAction>,
    thumb_rects: Vec<(Option<String>, RectF)>,
    thumb_card_indices: Vec<usize>,
    thumb_dimmed: Vec<bool>,
    icon_rects: Vec<(Option<String>, RectF)>,
    icon_card_indices: Vec<usize>,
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
            thumb_card_indices: Vec::new(),
            thumb_dimmed: Vec::new(),
            icon_rects: Vec::new(),
            icon_card_indices: Vec::new(),
            scroll_offset: 0,
            hovered_window_id: None,
        }
    }

    /// Compute the sliding visible card range of up to [`SWITCHER_MAX_VISIBLE_STRIP_CARDS`]
    /// cards containing `selected_index`.
    pub fn visible_range(&self, card_count: usize, selected_index: usize) -> Range<usize> {
        compute_visible_range(
            card_count,
            selected_index,
            self.scroll_offset,
            SWITCHER_MAX_VISIBLE_STRIP_CARDS,
        )
    }

    /// Returns the card indices that require live `ext-image-copy-capture-v1` thumbnails
    /// for the given `style` (empty for `Dock`, visible slice for `Strip`, at most 3
    /// `[prev, selected, next]` deduplicated for `Carousel`).
    pub fn capture_indices(
        &self,
        style: SwitcherStyle,
        card_count: usize,
        selected_index: usize,
    ) -> Vec<usize> {
        if card_count == 0 {
            return Vec::new();
        }
        let sel = selected_index.min(card_count - 1);
        match style {
            SwitcherStyle::Dock => Vec::new(),
            SwitcherStyle::Strip => self.visible_range(card_count, sel).collect(),
            SwitcherStyle::Carousel => match card_count {
                1 => vec![0],
                2 => vec![sel, (sel + 1) % 2],
                _ => vec![(sel + card_count - 1) % card_count, sel, (sel + 1) % card_count],
            },
        }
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
        self.thumb_card_indices.clear();
        self.thumb_dimmed.clear();
        self.icon_rects.clear();
        self.icon_card_indices.clear();

        let s = scale.max(0.5);
        let w = (phys_w as f32).max(1.0);
        let h = (phys_h as f32).max(1.0);
        let theme = &config.theme;
        let outer_border_w = (1.0 * s).max(1.0);
        let outer_pad = (OUTER_PAD_LOGICAL as f32 * s - outer_border_w).max(0.0);
        let inner_w = (w - (outer_pad + outer_border_w) * 2.0).max(40.0 * s);

        let mut thumb_sentinel_cards: Vec<(HitId, usize, bool)> = Vec::new();
        let mut icon_sentinel_cards: Vec<(HitId, usize)> = Vec::new();

        let (container_radius, children) = match config.switcher.style {
            SwitcherStyle::Strip => {
                let range = compute_visible_range(
                    cards.len(),
                    selected_index,
                    self.scroll_offset,
                    SWITCHER_MAX_VISIBLE_STRIP_CARDS,
                );
                self.scroll_offset = range.start;
                let visible_cards = &cards[range.clone()];

                let fallback_w = config
                    .switcher
                    .card_width
                    .clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
                let thumb_h_logical = strip_thumb_height_logical(fallback_w);

                let header = if cards.is_empty() {
                    build_header(theme, 0, 0, s)
                } else {
                    let sel = selected_index.min(cards.len() - 1);
                    icon_sentinel_cards.push((HEADER_ICON_SENTINEL, sel));
                    build_carousel_header(
                        theme,
                        &cards[sel],
                        sel,
                        cards.len(),
                        HEADER_ICON_SENTINEL,
                        inner_w,
                        s,
                        text,
                    )
                };
                let strip_row = if visible_cards.is_empty() {
                    build_empty_state(theme, s)
                } else {
                    let mut card_nodes = Vec::with_capacity(visible_cards.len());
                    for (slot_idx, card) in visible_cards.iter().enumerate() {
                        let card_idx = range.start + slot_idx;
                        let card_w_logical =
                            strip_card_thumb_width(card, thumb_h_logical, fallback_w);
                        let hit_id = HitId(slot_idx as u64 + 1);
                        let thumb_sentinel_id = HitId(THUMB_SENTINEL_BASE - slot_idx as u64);
                        let icon_sentinel_id = HitId(ICON_SENTINEL_BASE - slot_idx as u64);
                        let is_hovered =
                            !card.selected && self.hovered_window_id == Some(card.window_id);
                        let dimmed = !card.selected && !is_hovered;
                        thumb_sentinel_cards.push((thumb_sentinel_id, card_idx, dimmed));
                        icon_sentinel_cards.push((icon_sentinel_id, card_idx));
                        self.hit_actions
                            .insert(hit_id, WindowSwitcherAction::FocusWindow(card.window_id));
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
                            justify_content: JustifyContent::CENTER,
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
                (18.0 * s, vec![header, strip_row, footer])
            }
            SwitcherStyle::Dock => {
                let range = compute_visible_range(
                    cards.len(),
                    selected_index,
                    self.scroll_offset,
                    SWITCHER_MAX_VISIBLE_DOCK_ICONS,
                );
                self.scroll_offset = range.start;
                let visible_cards = &cards[range.clone()];

                let dock_row = if visible_cards.is_empty() {
                    UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            justify_content: JustifyContent::CENTER,
                            align_items: AlignItems::CENTER,
                            flex_shrink: 0.0,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::length(DOCK_TILE_H_LOGICAL as f32 * s),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(vec![build_empty_state(theme, s)]),
                    }
                } else {
                    let mut tile_nodes = Vec::with_capacity(visible_cards.len());
                    for (slot_idx, card) in visible_cards.iter().enumerate() {
                        let card_idx = range.start + slot_idx;
                        let hit_id = HitId(slot_idx as u64 + 1);
                        let icon_sentinel_id = HitId(ICON_SENTINEL_BASE - slot_idx as u64);
                        icon_sentinel_cards.push((icon_sentinel_id, card_idx));
                        self.hit_actions
                            .insert(hit_id, WindowSwitcherAction::FocusWindow(card.window_id));
                        let is_hovered =
                            !card.selected && self.hovered_window_id == Some(card.window_id);
                        tile_nodes.push(build_dock_tile(
                            theme,
                            card,
                            hit_id,
                            icon_sentinel_id,
                            is_hovered,
                            s,
                        ));
                    }
                    UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            justify_content: JustifyContent::CENTER,
                            align_items: AlignItems::CENTER,
                            flex_shrink: 0.0,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::length(DOCK_TILE_H_LOGICAL as f32 * s),
                            },
                            gap: Size {
                                width: LengthPercentage::length(DOCK_TILE_GAP_LOGICAL as f32 * s),
                                height: LengthPercentage::ZERO,
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(tile_nodes),
                    }
                };

                let meta_bar = build_dock_meta_bar(theme, cards, selected_index, inner_w, s, text);
                (18.0 * s, vec![dock_row, meta_bar])
            }
            SwitcherStyle::Carousel => {
                self.scroll_offset = 0;
                let header = if cards.is_empty() {
                    build_header(theme, 0, 0, s)
                } else {
                    let sel = selected_index.min(cards.len() - 1);
                    let icon_sentinel_id = HitId(ICON_SENTINEL_BASE);
                    icon_sentinel_cards.push((icon_sentinel_id, sel));
                    build_carousel_header(
                        theme,
                        &cards[sel],
                        sel,
                        cards.len(),
                        icon_sentinel_id,
                        inner_w,
                        s,
                        text,
                    )
                };

                let stage = if cards.is_empty() {
                    UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            justify_content: JustifyContent::CENTER,
                            align_items: AlignItems::CENTER,
                            flex_shrink: 0.0,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::length(CAROUSEL_HERO_H_LOGICAL as f32 * s),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(vec![build_empty_state(theme, s)]),
                    }
                } else {
                    let card_count = cards.len();
                    let sel = selected_index.min(card_count - 1);
                    let mut stage_slots: Vec<(usize, bool)> = Vec::with_capacity(3);
                    if card_count >= 2 {
                        stage_slots.push(((sel + card_count - 1) % card_count, false));
                    }
                    stage_slots.push((sel, true));
                    if card_count >= 3 {
                        stage_slots.push(((sel + 1) % card_count, false));
                    }

                    let mut stage_nodes = Vec::with_capacity(stage_slots.len());
                    for (slot_idx, (card_idx, is_hero)) in stage_slots.into_iter().enumerate() {
                        let card = &cards[card_idx];
                        let hit_id = HitId(slot_idx as u64 + 1);
                        let thumb_sentinel_id = HitId(THUMB_SENTINEL_BASE - slot_idx as u64);
                        let dimmed = !is_hero;
                        thumb_sentinel_cards.push((thumb_sentinel_id, card_idx, dimmed));
                        self.hit_actions
                            .insert(hit_id, WindowSwitcherAction::FocusWindow(card.window_id));
                        let is_hovered = !is_hero && self.hovered_window_id == Some(card.window_id);
                        stage_nodes.push(build_carousel_card(
                            theme,
                            is_hero,
                            is_hovered,
                            hit_id,
                            thumb_sentinel_id,
                            s,
                        ));
                    }

                    UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            justify_content: JustifyContent::CENTER,
                            align_items: AlignItems::CENTER,
                            flex_shrink: 0.0,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::length(CAROUSEL_HERO_H_LOGICAL as f32 * s),
                            },
                            gap: Size {
                                width: LengthPercentage::length(
                                    CAROUSEL_STAGE_GAP_LOGICAL as f32 * s,
                                ),
                                height: LengthPercentage::ZERO,
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(stage_nodes),
                    }
                };

                let footer =
                    build_carousel_footer(theme, cards.len(), selected_index, inner_w, s, text);
                (16.0 * s, vec![header, stage, footer])
            }
        };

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
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: fade_rgba(theme.background, 0.96),
                radius: container_radius,
                border_width: outer_border_w,
                border_color: fade_rgba(theme.accent, 0.9),
                shadow_radius: 24.0 * s,
                shadow_offset_y: 8.0 * s,
                shadow_color: Rgba::new(0, 0, 0, 0xB0),
            }),
            hit_id: None,
            content: UiContent::Container(children),
        };

        self.last_layout = compute_layout(&root, w, h, text);

        // Extract sentinel rects and remove them from hit_rects so they never shadow card clicks.
        self.last_layout.hit_rects.retain(|hr| {
            if let Some((_, card_idx, dimmed)) =
                thumb_sentinel_cards.iter().find(|(id, _, _)| *id == hr.id)
            {
                let ft_id = cards
                    .get(*card_idx)
                    .and_then(|c| c.foreign_toplevel_id.clone());
                self.thumb_rects.push((ft_id, hr.rect));
                self.thumb_card_indices.push(*card_idx);
                self.thumb_dimmed.push(*dimmed);
                false
            } else if let Some((_, card_idx)) =
                icon_sentinel_cards.iter().find(|(id, _)| *id == hr.id)
            {
                let icon_key = cards.get(*card_idx).and_then(|c| c.icon_key.clone());
                self.icon_rects.push((icon_key, hr.rect));
                self.icon_card_indices.push(*card_idx);
                false
            } else {
                !((hr.id.0 <= THUMB_SENTINEL_BASE
                    && hr.id.0 > THUMB_SENTINEL_BASE - SWITCHER_MAX_VISIBLE_DOCK_ICONS as u64)
                    || (hr.id.0 <= ICON_SENTINEL_BASE
                        && hr.id.0 > ICON_SENTINEL_BASE - SWITCHER_MAX_VISIBLE_DOCK_ICONS as u64)
                    || hr.id == HEADER_ICON_SENTINEL)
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

        let s = scale.max(0.5);
        let is_strip = config.switcher.style == SwitcherStyle::Strip;
        let thumb_border_w = if is_strip { 0.0 } else { (1.0 * s).max(1.0) };
        let thumb_radius = 9.0 * s;
        let white = Rgba::rgb(0xFF, 0xFF, 0xFF);
        let dim_tint = if is_strip {
            Rgba::new(0xFF, 0xFF, 0xFF, 0xC8)
        } else {
            Rgba::new(0xFF, 0xFF, 0xFF, 0x99)
        };
        let mut pending_monograms = Vec::new();

        for (idx, (ft_id, rect)) in self.thumb_rects.iter().enumerate() {
            let dimmed = self.thumb_dimmed.get(idx).copied().unwrap_or(false);
            let tint = if dimmed { dim_tint } else { white };
            let inner =
                if thumb_border_w > 0.0 { inset_rect(*rect, thumb_border_w) } else { *rect };
            let card = self
                .thumb_card_indices
                .get(idx)
                .and_then(|&card_idx| cards.get(card_idx));
            if let Some(tex) = ft_id.as_deref().and_then(|id| thumbnails.get(id)) {
                let fitted = fit_aspect_rect(inner, tex.width(), tex.height());
                renderer.draw_texture(fitted, (thumb_radius - thumb_border_w).max(0.0), tex, tint);
            } else if let Some(tex) = card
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
                renderer.draw_texture(icon_rect, 6.0 * s, tex, tint);
            } else if let Some(card) = card {
                let letter = fallback_monogram(card);
                let font_size = (inner.height * 0.34).clamp(14.0, 36.0 * s);
                let shaped = text.shape_line(&letter, &config.theme.font, font_size, true, None);
                let gx = inner.x + (inner.width - shaped.width) * 0.5;
                let gy = inner.y + (inner.height - shaped.height) * 0.5;
                let color = if dimmed {
                    fade_rgba(config.theme.secondary_text, 0.6)
                } else {
                    config.theme.secondary_text
                };
                pending_monograms.push((gx, gy, shaped, color));
            }

            // Floating WS / X11 corner badges over top-right of strip thumbnail.
            if is_strip {
                if let Some(card) = card {
                    let badge_pad_x = 6.0 * s;
                    let badge_pad_y = 2.0 * s;
                    let badge_gap = 4.0 * s;
                    let mut right_cursor = rect.x + rect.width - 7.0 * s;
                    let top_y = rect.y + 7.0 * s;
                    if let Some(ws) = card.workspace_index {
                        let label = format!("WS {ws}");
                        let shaped =
                            text.shape_line(&label, &config.theme.font, 9.5 * s, true, None);
                        let pill_w = shaped.width + badge_pad_x * 2.0;
                        let pill_h = shaped.height + badge_pad_y * 2.0;
                        let pill_x = right_cursor - pill_w;
                        let (fill, fg, border_c) = if card.selected {
                            (config.theme.highlight, config.theme.background, Rgba::new(0, 0, 0, 0))
                        } else {
                            (
                                Rgba::new(0x0C, 0x10, 0x18, 0xCC),
                                config.theme.secondary_text,
                                Rgba::new(0xFF, 0xFF, 0xFF, 0x22),
                            )
                        };
                        renderer.draw_rounded_rect(
                            RectF { x: pill_x, y: top_y, width: pill_w, height: pill_h },
                            rounded_style(fill, 5.0 * s, (1.0 * s).max(1.0), border_c),
                        );
                        pending_monograms.push((
                            pill_x + badge_pad_x,
                            top_y + badge_pad_y,
                            shaped,
                            fg,
                        ));
                        right_cursor = pill_x - badge_gap;
                    }
                    if card.xwayland {
                        let shaped =
                            text.shape_line("X11", &config.theme.font, 9.5 * s, true, None);
                        let pill_w = shaped.width + badge_pad_x * 2.0;
                        let pill_h = shaped.height + badge_pad_y * 2.0;
                        let pill_x = right_cursor - pill_w;
                        renderer.draw_rounded_rect(
                            RectF { x: pill_x, y: top_y, width: pill_w, height: pill_h },
                            rounded_style(
                                Rgba::new(0x0C, 0x10, 0x18, 0xCC),
                                5.0 * s,
                                (1.0 * s).max(1.0),
                                Rgba::new(0xFF, 0xFF, 0xFF, 0x22),
                            ),
                        );
                        pending_monograms.push((
                            pill_x + badge_pad_x,
                            top_y + badge_pad_y,
                            shaped,
                            config.theme.secondary_text,
                        ));
                    }
                }
            }
        }

        for (idx, (icon_key, rect)) in self.icon_rects.iter().enumerate() {
            let icon_radius = (rect.height * 0.16).clamp(4.0 * s, 10.0 * s);
            if let Some(tex) = icon_key
                .as_deref()
                .and_then(|key| icons.get_or_load(renderer, key))
            {
                renderer.draw_texture(*rect, icon_radius, tex, white);
            } else if let Some(card) = self
                .icon_card_indices
                .get(idx)
                .and_then(|&card_idx| cards.get(card_idx))
            {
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
    max_visible: usize,
) -> Range<usize> {
    if card_count == 0 || max_visible == 0 {
        return 0..0;
    }
    let visible_len = card_count.min(max_visible);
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
    let card_border_w = (2.0 * s).max(2.0);
    let card_pad = (CARD_PAD_LOGICAL as f32 * s - card_border_w).max(0.0);
    let card_outer_w = (card_w_logical + CARD_PAD_LOGICAL * 2) as f32 * s;
    let card_outer_h =
        (thumb_h_logical + CARD_META_HEIGHT_LOGICAL + CARD_PAD_LOGICAL * 2) as f32 * s;
    let inner_card_w = card_w_logical as f32 * s;
    let thumb_h = thumb_h_logical as f32 * s;
    let meta_h =
        (CARD_META_HEIGHT_LOGICAL as f32 * s - META_GAP_LOGICAL * s).max(ICON_SLOT_LOGICAL * s);
    let gap = META_GAP_LOGICAL * s;

    let (card_fill, card_border_color, title_color) = if card.selected {
        (theme.surface, theme.highlight, theme.text)
    } else if is_hovered {
        (fade_rgba(theme.surface, 0.88), fade_rgba(theme.accent, 0.75), theme.text)
    } else {
        (fade_rgba(theme.surface, 0.58), Rgba::new(0, 0, 0, 0), theme.secondary_text)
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
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            Rgba::rgb(0x0D, 0x11, 0x1A),
            9.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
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
            fade_rgba(theme.accent, 0.22),
            5.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(icon_sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    let reserved_w = icon_size + gap + 4.0 * s;
    let raw_title = card_display_title(card);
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

    let meta_children = vec![icon_slot, title_node];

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

fn build_dock_tile(
    theme: &ThemeConfig,
    card: &SwitcherCardData,
    hit_id: HitId,
    icon_sentinel_id: HitId,
    is_hovered: bool,
    s: f32,
) -> UiNode {
    let border_w = (1.5 * s).max(1.5);
    let pad_x = (6.0 * s - border_w).max(0.0);
    let pad_y = (4.0 * s - border_w).max(0.0);
    let thin_border = (1.0 * s).max(1.0);

    let (tile_fill, tile_border_color) = if card.selected {
        (theme.surface, theme.highlight)
    } else if is_hovered {
        (fade_rgba(theme.surface, 0.72), theme.accent)
    } else {
        (fade_rgba(theme.surface, 0.32), fade_rgba(theme.accent, 0.35))
    };

    let icon_size = DOCK_ICON_SIZE_LOGICAL * s;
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
            fade_rgba(theme.accent, 0.22),
            10.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(icon_sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    let ws_children = if let Some(ws) = card.workspace_index {
        vec![ws_pill_node(&format!("WS {ws}"), theme, s, thin_border)]
    } else {
        Vec::new()
    };
    let ws_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(DOCK_WS_ROW_H_LOGICAL * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(ws_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(DOCK_TILE_W_LOGICAL as f32 * s),
                height: Dimension::length(DOCK_TILE_H_LOGICAL as f32 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            tile_fill,
            12.0 * s,
            border_w,
            tile_border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![icon_slot, ws_row]),
    }
}

fn build_dock_meta_bar(
    theme: &ThemeConfig,
    cards: &[SwitcherCardData],
    selected_index: usize,
    inner_w: f32,
    s: f32,
    text: &mut TextEngine,
) -> UiNode {
    let gap = 8.0 * s;
    let thin_border = (1.0 * s).max(1.0);

    let children = if cards.is_empty() {
        vec![text_node("0 / 0", theme, 11.0 * s, false, theme.secondary_text)]
    } else {
        let sel = selected_index.min(cards.len() - 1);
        let card = &cards[sel];
        let counter_label = format!("{} / {}", sel + 1, cards.len());
        let counter_w = text
            .shape_line(&counter_label, &theme.font, 11.0 * s, false, None)
            .width;

        let mut reserved_w = counter_w + gap;
        let ws_node = card.workspace_index.map(|ws| {
            let ws_label = format!("WS {ws}");
            let ws_text_w = text
                .shape_line(&ws_label, &theme.font, 9.5 * s, true, None)
                .width;
            reserved_w += ws_text_w + (5.0 * s + thin_border) * 2.0 + gap;
            ws_pill_node(&ws_label, theme, s, thin_border)
        });

        let title_max_w = (inner_w - reserved_w).max(40.0 * s);
        let title_text = truncate_single_line_to_width(
            card_display_title(card),
            &theme.font,
            12.5 * s,
            true,
            title_max_w,
            text,
        );

        let mut row = Vec::with_capacity(3);
        row.push(text_node(title_text, theme, 12.5 * s, true, theme.text));
        if let Some(ws_pill) = ws_node {
            row.push(ws_pill);
        }
        row.push(text_node(counter_label, theme, 11.0 * s, false, theme.secondary_text));
        row
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(DOCK_META_BAR_H_LOGICAL as f32 * s),
            },
            gap: Size {
                width: LengthPercentage::length(gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_carousel_header(
    theme: &ThemeConfig,
    card: &SwitcherCardData,
    selected_index: usize,
    total_cards: usize,
    icon_sentinel_id: HitId,
    inner_w: f32,
    s: f32,
    text: &mut TextEngine,
) -> UiNode {
    let gap = 8.0 * s;
    let icon_size = ICON_SLOT_LOGICAL * s;
    let thin_border = (1.0 * s).max(1.0);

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

    let counter_label = format!("{} / {}", selected_index + 1, total_cards);
    let counter_w = text
        .shape_line(&counter_label, &theme.font, 11.0 * s, false, None)
        .width;
    let mut reserved_w = icon_size + gap + counter_w + gap;

    let ws_node = card.workspace_index.map(|ws| {
        let ws_label = format!("WS {ws}");
        let ws_text_w = text
            .shape_line(&ws_label, &theme.font, 9.5 * s, true, None)
            .width;
        reserved_w += ws_text_w + (5.0 * s + thin_border) * 2.0 + gap;
        ws_pill_node(&ws_label, theme, s, thin_border)
    });

    let title_max_w = (inner_w - reserved_w).max(60.0 * s);
    let title_text = truncate_single_line_to_width(
        card_display_title(card),
        &theme.font,
        12.5 * s,
        true,
        title_max_w,
        text,
    );
    let mut title_node = text_node(title_text, theme, 12.5 * s, true, theme.text);
    title_node.style.flex_grow = 1.0;
    title_node.style.flex_shrink = 1.0;

    let mut children = Vec::with_capacity(4);
    children.push(icon_slot);
    children.push(title_node);
    if let Some(ws_pill) = ws_node {
        children.push(ws_pill);
    }
    children.push(text_node(counter_label, theme, 11.0 * s, false, theme.secondary_text));

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(CAROUSEL_HEADER_H_LOGICAL as f32 * s),
            },
            gap: Size {
                width: LengthPercentage::length(gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn build_carousel_card(
    theme: &ThemeConfig,
    is_hero: bool,
    is_hovered: bool,
    hit_id: HitId,
    thumb_sentinel_id: HitId,
    s: f32,
) -> UiNode {
    let (w_logical, h_logical, border_w, radius, fill, border_color) = if is_hero {
        (
            CAROUSEL_HERO_W_LOGICAL,
            CAROUSEL_HERO_H_LOGICAL,
            (2.0 * s).max(2.0),
            12.0 * s,
            theme.surface,
            theme.highlight,
        )
    } else if is_hovered {
        (
            CAROUSEL_NEIGHBOR_W_LOGICAL,
            CAROUSEL_NEIGHBOR_H_LOGICAL,
            (1.0 * s).max(1.0),
            10.0 * s,
            fade_rgba(theme.surface, 0.72),
            theme.accent,
        )
    } else {
        (
            CAROUSEL_NEIGHBOR_W_LOGICAL,
            CAROUSEL_NEIGHBOR_H_LOGICAL,
            (1.0 * s).max(1.0),
            10.0 * s,
            fade_rgba(theme.surface, 0.36),
            fade_rgba(theme.muted, 0.55),
        )
    };

    let thumb_slot = UiNode {
        style: Style {
            display: Display::Flex,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::percent(1.0),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(thumb_sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(w_logical as f32 * s),
                height: Dimension::length(h_logical as f32 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, radius, border_w, border_color)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![thumb_slot]),
    }
}

fn build_carousel_footer(
    theme: &ThemeConfig,
    total_cards: usize,
    selected_index: usize,
    inner_w: f32,
    s: f32,
    text: &mut TextEngine,
) -> UiNode {
    let mut dot_nodes = Vec::new();
    if total_cards > 0 {
        let sel = selected_index.min(total_cards - 1);
        let dot_range = compute_visible_range(
            total_cards,
            sel,
            sel.saturating_sub(CAROUSEL_MAX_DOTS / 2),
            CAROUSEL_MAX_DOTS,
        );
        for idx in dot_range {
            let active = idx == sel;
            let (dot_w, dot_color) =
                if active { (16.0 * s, theme.highlight) } else { (6.0 * s, theme.muted) };
            dot_nodes.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(dot_w),
                        height: Dimension::length(6.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    dot_color,
                    3.0 * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            });
        }
    }

    let dots_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(10.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(dot_nodes),
    };

    let hint = truncate_single_line_to_width(
        CAROUSEL_HINT_TEXT,
        &theme.font,
        10.5 * s,
        false,
        (inner_w - 8.0 * s).max(40.0 * s),
        text,
    );

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(CAROUSEL_FOOTER_H_LOGICAL as f32 * s),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            dots_row,
            text_node(hint, theme, 10.5 * s, false, theme.muted),
        ]),
    }
}

fn card_display_title(card: &SwitcherCardData) -> &str {
    if !card.title.trim().is_empty() {
        card.title.as_str()
    } else if !card.app_id.trim().is_empty() {
        card.app_id.as_str()
    } else {
        "Untitled"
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
                aspect_ratio: None,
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
        assert_eq!(w3, 700);
        assert_eq!(w5, 1152);
        assert_eq!(w9, w5);
        assert_eq!(h1, 330);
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
        // 1 spotlight header icon + 3 card icons.
        assert_eq!(view.icon_rects().len(), 4);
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
            let icon_r = view.icon_rects()[idx + 1].1;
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
        // 3 header (spotlight title + WS pill + counter) + 3 card titles + 1 footer = 7 text ops
        // (floating WS/X11 corner badges are painted over thumbnails in `paint`).
        assert_eq!(texts.len(), 7);
    }

    #[test]
    fn capture_indices_respects_per_layout_budgets() {
        let mut view = WindowSwitcherView::new();
        let mut config = ShellConfig::default();
        let mut text = TextEngine::new();

        // Dock never starts capture sessions.
        assert!(view.capture_indices(SwitcherStyle::Dock, 0, 0).is_empty());
        assert!(view.capture_indices(SwitcherStyle::Dock, 7, 3).is_empty());

        // Carousel returns at most 3 unique indices [prev, selected, next].
        assert!(view
            .capture_indices(SwitcherStyle::Carousel, 0, 0)
            .is_empty());
        assert_eq!(view.capture_indices(SwitcherStyle::Carousel, 1, 0), vec![0]);
        assert_eq!(view.capture_indices(SwitcherStyle::Carousel, 2, 0), vec![0, 1]);
        assert_eq!(view.capture_indices(SwitcherStyle::Carousel, 2, 1), vec![1, 0]);
        assert_eq!(view.capture_indices(SwitcherStyle::Carousel, 3, 0), vec![2, 0, 1]);
        assert_eq!(view.capture_indices(SwitcherStyle::Carousel, 7, 0), vec![6, 0, 1]);
        assert_eq!(view.capture_indices(SwitcherStyle::Carousel, 7, 3), vec![2, 3, 4]);
        assert_eq!(view.capture_indices(SwitcherStyle::Carousel, 7, 6), vec![5, 6, 0]);

        // Strip matches visible_range.
        assert!(view.capture_indices(SwitcherStyle::Strip, 0, 0).is_empty());
        assert_eq!(view.capture_indices(SwitcherStyle::Strip, 9, 6), vec![2, 3, 4, 5, 6]);
        let cards_7 = sample_cards(9, 7);
        config.switcher.style = SwitcherStyle::Strip;
        let (w, h) = switcher_logical_size(cards_7.len(), &config.switcher);
        view.layout(&mut text, &config, &cards_7, 7, w, h, 1.0);
        assert_eq!(
            view.capture_indices(SwitcherStyle::Strip, 9, 7),
            view.visible_range(9, 7).collect::<Vec<_>>()
        );
    }

    #[test]
    fn dock_layout_produces_focus_hits_and_no_thumb_rects() {
        let mut config = ShellConfig::default();
        config.switcher.style = SwitcherStyle::Dock;
        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();

        // 4 cards fit without scrolling.
        let cards_4 = sample_cards(4, 1);
        let (w4, h4) = switcher_logical_size(cards_4.len(), &config.switcher);
        assert_eq!((w4, h4), (370, 172));
        assert_eq!(switcher_logical_size(0, &config.switcher), (320, 172));
        view.layout(&mut text, &config, &cards_4, 1, w4, h4, 1.0);

        assert_eq!(view.last_layout().hit_rects.len(), 4);
        assert_eq!(view.icon_rects().len(), 4);
        assert!(view.thumb_rects().is_empty());
        // Icon slots are 64x64 and all text ops sit strictly below the icon row (non-overlapping WS tags).
        let icon_bottom = view.icon_rects()[0].1.y + view.icon_rects()[0].1.height;
        assert!((view.icon_rects()[0].1.width - 64.0).abs() < 0.5);
        assert!((view.icon_rects()[0].1.height - 64.0).abs() < 0.5);
        assert!(view.last_layout().draw_ops.iter().all(|op| match op {
            DrawOp::Text { y, .. } => *y >= icon_bottom,
            _ => true,
        }));
        for (idx, card) in cards_4.iter().enumerate() {
            let hr = &view.last_layout().hit_rects[idx];
            assert!(hr.rect.x >= 0.0 && hr.rect.y >= 0.0);
            assert!(hr.rect.x + hr.rect.width <= w4 as f32 + 0.5);
            assert!(hr.rect.y + hr.rect.height <= h4 as f32 + 0.5);
            assert_eq!(
                view.hit_test(hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
            let icon_r = view.icon_rects()[idx].1;
            assert_eq!(
                view.hit_test(icon_r.x + icon_r.width * 0.5, icon_r.y + icon_r.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
        }

        // 10 cards with selected_index = 9 slides to the last 8 tiles (indices 2..10).
        let cards_10 = sample_cards(10, 9);
        let (w10, h10) = switcher_logical_size(cards_10.len(), &config.switcher);
        view.layout(&mut text, &config, &cards_10, 9, w10, h10, 1.0);

        assert_eq!(view.last_layout().hit_rects.len(), SWITCHER_MAX_VISIBLE_DOCK_ICONS);
        assert_eq!(view.icon_rects().len(), SWITCHER_MAX_VISIBLE_DOCK_ICONS);
        assert!(view.thumb_rects().is_empty());
        for (slot_idx, card) in cards_10[2..10].iter().enumerate() {
            let hr = &view.last_layout().hit_rects[slot_idx];
            assert!(hr.rect.x >= 0.0 && hr.rect.y >= 0.0);
            assert!(hr.rect.x + hr.rect.width <= w10 as f32 + 0.5);
            assert!(hr.rect.y + hr.rect.height <= h10 as f32 + 0.5);
            assert_eq!(
                view.hit_test(hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
            let icon_r = view.icon_rects()[slot_idx].1;
            assert_eq!(
                view.hit_test(icon_r.x + icon_r.width * 0.5, icon_r.y + icon_r.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
        }
    }

    #[test]
    fn carousel_layout_produces_hero_and_neighbor_hits() {
        let mut config = ShellConfig::default();
        config.switcher.style = SwitcherStyle::Carousel;
        let cards = sample_cards(4, 1);
        let (w, h) = switcher_logical_size(cards.len(), &config.switcher);
        assert_eq!((w, h), (880, 356));

        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();
        view.layout(&mut text, &config, &cards, 1, w, h, 1.0);

        // Prev (0), Hero (1), Next (2).
        assert_eq!(view.last_layout().hit_rects.len(), 3);
        assert_eq!(view.thumb_rects().len(), 3);
        assert_eq!(view.icon_rects().len(), 1);
        assert_eq!(view.thumb_card_indices, vec![0, 1, 2]);
        assert_eq!(view.thumb_dimmed, vec![true, false, true]);
        assert_eq!(view.icon_card_indices, vec![1]);

        let expected_indices = [0_usize, 1, 2];
        for (slot_idx, &card_idx) in expected_indices.iter().enumerate() {
            let hr = &view.last_layout().hit_rects[slot_idx];
            assert!(hr.rect.x >= 0.0 && hr.rect.y >= 0.0);
            assert!(hr.rect.x + hr.rect.width <= w as f32 + 0.5);
            assert!(hr.rect.y + hr.rect.height <= h as f32 + 0.5);

            let thumb_r = view.thumb_rects()[slot_idx].1;
            assert_eq!(
                view.hit_test(thumb_r.x + thumb_r.width * 0.5, thumb_r.y + thumb_r.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(cards[card_idx].window_id))
            );
        }

        // Hero thumbnail is larger than both neighbors.
        let prev_r = view.thumb_rects()[0].1;
        let hero_r = view.thumb_rects()[1].1;
        let next_r = view.thumb_rects()[2].1;
        assert!(hero_r.width > prev_r.width && hero_r.height > prev_r.height);
        assert!(hero_r.width > next_r.width && hero_r.height > next_r.height);

        // 1-card carousel renders only the hero; 2-card carousel renders prev + hero.
        let cards_1 = sample_cards(1, 0);
        view.layout(&mut text, &config, &cards_1, 0, w, h, 1.0);
        assert_eq!(view.last_layout().hit_rects.len(), 1);
        assert_eq!(view.thumb_rects().len(), 1);
        assert_eq!(view.thumb_dimmed, vec![false]);

        let cards_2 = sample_cards(2, 1);
        view.layout(&mut text, &config, &cards_2, 1, w, h, 1.0);
        assert_eq!(view.last_layout().hit_rects.len(), 2);
        assert_eq!(view.thumb_rects().len(), 2);
        assert_eq!(view.thumb_card_indices, vec![0, 1]);
        assert_eq!(view.thumb_dimmed, vec![true, false]);
    }
}
