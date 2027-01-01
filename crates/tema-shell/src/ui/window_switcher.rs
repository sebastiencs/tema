use std::{
    collections::HashMap,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{
        AnimationStyle, Rgba, ShellConfig, SwitcherAnimation, SwitcherConfig, SwitcherStyle,
        ThemeConfig,
    },
    render::{cover_uv_rect, GlesRenderer, GlesTexture, RectF, RoundedRectStyle, TextEngine},
    ui::{
        anim::{lerp_rgba, MotionFloat},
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
const STRIP_MIN_THUMB_HEIGHT_LOGICAL: u32 = 172;
const STRIP_MAX_THUMB_HEIGHT_LOGICAL: u32 = 320;
const MIN_SWITCHER_ASPECT: f32 = 0.45;
const MAX_SWITCHER_ASPECT: f32 = 3.0;
const STRIP_MIN_CARD_HEIGHT_LOGICAL: u32 = 90;

const OUTER_PAD_LOGICAL: u32 = 18;
const STRIP_CARD_GAP_LOGICAL: u32 = 18;
const STRIP_PILL_HEIGHT_LOGICAL: u32 = 44;
const STRIP_ROW_PILL_GAP_LOGICAL: u32 = 22;
const STRIP_VIEWPORT_MARGIN_X_LOGICAL: f32 = 48.0;
const RECEDED_CARD_SCALE: f32 = 0.72;
const RECEDED_CARD_ALPHA: f32 = 0.48;
const STRIP_DIVIDER_W_LOGICAL: u32 = 2;
const HEADER_HEIGHT_LOGICAL: u32 = 26;
const SECTION_GAP_LOGICAL: u32 = 12;
const ICON_SLOT_LOGICAL: f32 = 20.0;

const OPEN_DURATION: Duration = Duration::from_millis(120);
const FOCUS_IN_DURATION: Duration = Duration::from_millis(190);
const FOCUS_OUT_DURATION: Duration = Duration::from_millis(170);
const RING_GLIDE_DURATION: Duration = Duration::from_millis(185);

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
    pub other_workspace: bool,
    pub receded: bool,
}

/// Interactive action emitted when clicking inside [`WindowSwitcherView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowSwitcherAction {
    FocusWindow(u64),
}

fn strip_thumb_height_logical(card_width: u32) -> u32 {
    let base = card_width.clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
    ((base as f32) * 1.22)
        .round()
        .clamp(STRIP_MIN_THUMB_HEIGHT_LOGICAL as f32, STRIP_MAX_THUMB_HEIGHT_LOGICAL as f32)
        as u32
}

fn strip_card_thumb_size(card: &SwitcherCardData, max_thumb_h: u32, fallback_w: u32) -> (u32, u32) {
    let min_w = ((max_thumb_h as f32 * MIN_SWITCHER_ASPECT).round() as u32).max(96);
    let max_w = ((max_thumb_h as f32 * 1.78).round() as u32).max(min_w);
    let (w, h) = match card.aspect_ratio {
        Some(r) if r.is_finite() && r > 0.1 => {
            let ar = r.clamp(MIN_SWITCHER_ASPECT, MAX_SWITCHER_ASPECT);
            let natural_w = (max_thumb_h as f32) * ar;
            if natural_w > max_w as f32 {
                let h = ((max_w as f32) / ar)
                    .round()
                    .clamp(STRIP_MIN_CARD_HEIGHT_LOGICAL as f32, max_thumb_h as f32)
                    as u32;
                (max_w, h)
            } else {
                let w = natural_w.round().clamp(min_w as f32, max_w as f32) as u32;
                (w, max_thumb_h)
            }
        }
        _ => {
            let w = ((fallback_w as f32 * 1.35).round() as u32).clamp(min_w, max_w);
            (w, max_thumb_h)
        }
    };
    if card.receded {
        (
            ((w as f32 * RECEDED_CARD_SCALE).round() as u32).max(64),
            ((h as f32 * RECEDED_CARD_SCALE).round() as u32).max(56),
        )
    } else {
        (w, h)
    }
}

fn count_workspace_dividers(slice: &[SwitcherCardData]) -> usize {
    slice
        .windows(2)
        .filter(|pair| pair[0].other_workspace != pair[1].other_workspace)
        .count()
}

fn strip_card_thumb_width(card: &SwitcherCardData, thumb_h: u32, fallback_w: u32) -> u32 {
    strip_card_thumb_size(card, thumb_h, fallback_w).0
}

fn strip_animated_card_rect(resting: RectF, t: f32, animation: SwitcherAnimation, s: f32) -> RectF {
    let t = t.clamp(0.0, 1.0);
    let (lift_px, scale_delta) = match animation {
        SwitcherAnimation::Lift => (9.0 * s * t, 0.05 * t),
        SwitcherAnimation::Glide => (0.0, 0.0),
        SwitcherAnimation::Both => (7.0 * s * t, 0.04 * t),
    };
    let factor = 1.0 + scale_delta;
    let new_w = resting.width * factor;
    let new_h = resting.height * factor;
    RectF {
        x: resting.x - (new_w - resting.width) * 0.5,
        y: resting.y - (new_h - resting.height) * 0.5 - lift_px,
        width: new_w,
        height: new_h,
    }
}

/// Compute the logical `(width, height)` for the `strip` window switcher overlay.
pub fn switcher_strip_logical_size(card_count: usize, card_width: u32) -> (u32, u32) {
    let visible = card_count.clamp(1, SWITCHER_MAX_VISIBLE_STRIP_CARDS) as u32;
    let card_w = card_width.clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
    let thumb_h = strip_thumb_height_logical(card_w);
    let min_w = ((thumb_h as f32 * MIN_SWITCHER_ASPECT).round() as u32).max(96);
    let max_w = ((thumb_h as f32 * 1.78).round() as u32).max(min_w);
    let slot_w = ((card_w as f32 * 1.35).round() as u32).clamp(min_w, max_w);
    let total_w = OUTER_PAD_LOGICAL * 2
        + visible * slot_w
        + visible.saturating_sub(1) * STRIP_CARD_GAP_LOGICAL;
    let total_h =
        OUTER_PAD_LOGICAL * 2 + thumb_h + STRIP_ROW_PILL_GAP_LOGICAL + STRIP_PILL_HEIGHT_LOGICAL;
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
    let total_h =
        OUTER_PAD_LOGICAL * 2 + thumb_h + STRIP_ROW_PILL_GAP_LOGICAL + STRIP_PILL_HEIGHT_LOGICAL;

    let slice = cards.get(visible_range).unwrap_or(&[]);
    if slice.is_empty() {
        return switcher_strip_logical_size(1, card_w);
    }

    let cards_w: u32 = slice
        .iter()
        .map(|c| strip_card_thumb_width(c, thumb_h, card_w))
        .sum();
    let gaps_w = (slice.len() as u32).saturating_sub(1) * STRIP_CARD_GAP_LOGICAL;
    let dividers_w =
        count_workspace_dividers(slice) as u32 * (STRIP_DIVIDER_W_LOGICAL + STRIP_CARD_GAP_LOGICAL);
    let total_w = (OUTER_PAD_LOGICAL * 2 + cards_w + gaps_w + dividers_w).max(360);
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

#[derive(Clone, Debug, PartialEq)]
struct SwitcherLayoutCacheKey {
    theme: ThemeConfig,
    style: SwitcherStyle,
    card_width: u32,
    cards: Vec<SwitcherCardData>,
    selected_index: usize,
    scroll_offset: usize,
    hovered_window_id: Option<u64>,
    phys_w: u32,
    phys_h: u32,
    scale_bits: u32,
    atlas_generation: u64,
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
    cache_key: Option<SwitcherLayoutCacheKey>,
    base_layout: LayoutOutput,
    base_hit_actions: HashMap<HitId, WindowSwitcherAction>,
    base_thumb_rects: Vec<(Option<String>, RectF)>,
    base_thumb_card_indices: Vec<usize>,
    base_thumb_dimmed: Vec<bool>,
    base_icon_rects: Vec<(Option<String>, RectF)>,
    base_icon_card_indices: Vec<usize>,
    #[cfg(test)]
    layout_recompute_count: usize,
    scroll_offset: usize,
    hovered_window_id: Option<u64>,
    anim_style: AnimationStyle,
    open_anim: MotionFloat,
    focus_anims: HashMap<u64, MotionFloat>,
    focus_initialized: bool,
    ring_x: MotionFloat,
    ring_y: MotionFloat,
    ring_w: MotionFloat,
    ring_h: MotionFloat,
    ring_initialized: bool,
    last_strip_scale: f32,
}

impl Default for WindowSwitcherView {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowSwitcherView {
    /// Create a new [`WindowSwitcherView`] in its default state.
    pub fn new() -> Self {
        let anim_style = AnimationStyle::Smooth;
        Self {
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            thumb_rects: Vec::new(),
            thumb_card_indices: Vec::new(),
            thumb_dimmed: Vec::new(),
            icon_rects: Vec::new(),
            icon_card_indices: Vec::new(),
            cache_key: None,
            base_layout: LayoutOutput::default(),
            base_hit_actions: HashMap::new(),
            base_thumb_rects: Vec::new(),
            base_thumb_card_indices: Vec::new(),
            base_thumb_dimmed: Vec::new(),
            base_icon_rects: Vec::new(),
            base_icon_card_indices: Vec::new(),
            #[cfg(test)]
            layout_recompute_count: 0,
            scroll_offset: 0,
            hovered_window_id: None,
            anim_style,
            open_anim: MotionFloat::new(1.0, anim_style, OPEN_DURATION, OPEN_DURATION),
            focus_anims: HashMap::new(),
            focus_initialized: false,
            ring_x: MotionFloat::new(0.0, anim_style, RING_GLIDE_DURATION, RING_GLIDE_DURATION),
            ring_y: MotionFloat::new(0.0, anim_style, RING_GLIDE_DURATION, RING_GLIDE_DURATION),
            ring_w: MotionFloat::new(0.0, anim_style, RING_GLIDE_DURATION, RING_GLIDE_DURATION),
            ring_h: MotionFloat::new(0.0, anim_style, RING_GLIDE_DURATION, RING_GLIDE_DURATION),
            ring_initialized: false,
            last_strip_scale: 1.0,
        }
    }

    /// Start the brief open fade-in animation (`0.0 -> 1.0`) for fullscreen `Strip` mode.
    pub fn start_open(&mut self, style: AnimationStyle, now: Instant) {
        self.anim_style = style;
        self.open_anim.set_style(style);
        self.open_anim.snap(0.0);
        self.open_anim.set_target(1.0, now);
        self.focus_initialized = false;
        self.ring_initialized = false;
        self.focus_anims.clear();
    }

    /// Synchronize per-card focus and gliding-ring animation targets against the most
    /// recently computed layout and active `config`.
    pub fn sync_animations(
        &mut self,
        config: &ShellConfig,
        cards: &[SwitcherCardData],
        selected_index: usize,
        now: Instant,
    ) {
        self.anim_style = config.animations.style;
        self.open_anim.set_style(self.anim_style);
        for anim in self.focus_anims.values_mut() {
            anim.set_style(self.anim_style);
        }
        self.ring_x.set_style(self.anim_style);
        self.ring_y.set_style(self.anim_style);
        self.ring_w.set_style(self.anim_style);
        self.ring_h.set_style(self.anim_style);

        if config.switcher.style != SwitcherStyle::Strip || cards.is_empty() {
            return;
        }

        self.focus_anims.retain(|window_id, _| {
            self.thumb_card_indices
                .iter()
                .filter_map(|&idx| cards.get(idx))
                .any(|c| c.window_id == *window_id)
        });

        let sel_idx = selected_index.min(cards.len() - 1);
        let sel_window_id = cards.get(sel_idx).map(|c| c.window_id);

        for &card_idx in &self.thumb_card_indices {
            let Some(card) = cards.get(card_idx) else {
                continue;
            };
            let target = if Some(card.window_id) == sel_window_id { 1.0 } else { 0.0 };
            if !self.focus_initialized {
                self.focus_anims.insert(
                    card.window_id,
                    MotionFloat::new(
                        target,
                        self.anim_style,
                        FOCUS_IN_DURATION,
                        FOCUS_OUT_DURATION,
                    ),
                );
            } else {
                let anim = self.focus_anims.entry(card.window_id).or_insert_with(|| {
                    MotionFloat::new(0.0, self.anim_style, FOCUS_IN_DURATION, FOCUS_OUT_DURATION)
                });
                anim.set_target(target, now);
            }
        }
        self.focus_initialized = true;

        if let Some(resting_rect) = self
            .thumb_card_indices
            .iter()
            .zip(self.thumb_rects.iter())
            .find(|&(&card_idx, _)| card_idx == sel_idx)
            .map(|(_, (_, rect))| *rect)
        {
            let target = strip_animated_card_rect(
                resting_rect,
                1.0,
                config.switcher.animation,
                self.last_strip_scale,
            );
            if matches!(
                config.switcher.animation,
                SwitcherAnimation::Glide | SwitcherAnimation::Both
            ) {
                if !self.ring_initialized {
                    self.ring_x.snap(target.x);
                    self.ring_y.snap(target.y);
                    self.ring_w.snap(target.width);
                    self.ring_h.snap(target.height);
                    self.ring_initialized = true;
                } else {
                    self.ring_x.set_target(target.x, now);
                    self.ring_y.set_target(target.y, now);
                    self.ring_w.set_target(target.width, now);
                    self.ring_h.set_target(target.height, now);
                }
            } else {
                self.ring_x.snap(target.x);
                self.ring_y.snap(target.y);
                self.ring_w.snap(target.width);
                self.ring_h.snap(target.height);
                self.ring_initialized = false;
            }
        }
    }

    /// Advance all active switcher animations to `now`, returning `true` if any value changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        let mut changed = self.open_anim.step(now);
        for anim in self.focus_anims.values_mut() {
            changed |= anim.step(now);
        }
        changed |= self.ring_x.step(now);
        changed |= self.ring_y.step(now);
        changed |= self.ring_w.step(now);
        changed |= self.ring_h.step(now);
        changed
    }

    /// Whether any switcher animation (`open_anim`, card focus, or gliding ring) is in flight.
    pub fn has_active_animations(&self) -> bool {
        self.open_anim.is_active()
            || self.focus_anims.values().any(MotionFloat::is_active)
            || self.ring_x.is_active()
            || self.ring_y.is_active()
            || self.ring_w.is_active()
            || self.ring_h.is_active()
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
        let s = scale.max(0.5);
        let w = (phys_w as f32).max(1.0);
        let h = (phys_h as f32).max(1.0);

        if config.switcher.style == SwitcherStyle::Strip {
            self.last_strip_scale = s;
        }

        let next_scroll_offset = if cards.is_empty() {
            0
        } else {
            match config.switcher.style {
                SwitcherStyle::Strip => {
                    compute_visible_range(
                        cards.len(),
                        selected_index,
                        self.scroll_offset,
                        SWITCHER_MAX_VISIBLE_STRIP_CARDS,
                    )
                    .start
                }
                SwitcherStyle::Dock => {
                    compute_visible_range(
                        cards.len(),
                        selected_index,
                        self.scroll_offset,
                        SWITCHER_MAX_VISIBLE_DOCK_ICONS,
                    )
                    .start
                }
                SwitcherStyle::Carousel => 0,
            }
        };
        self.scroll_offset = next_scroll_offset;

        let mut key = SwitcherLayoutCacheKey {
            theme: config.theme.clone(),
            style: config.switcher.style,
            card_width: config.switcher.card_width,
            cards: cards.to_vec(),
            selected_index,
            scroll_offset: next_scroll_offset,
            hovered_window_id: self.hovered_window_id,
            phys_w,
            phys_h,
            scale_bits: s.to_bits(),
            atlas_generation: text.atlas().generation(),
        };

        if self.cache_key.as_ref() != Some(&key) {
            self.base_hit_actions.clear();
            self.base_thumb_rects.clear();
            self.base_thumb_card_indices.clear();
            self.base_thumb_dimmed.clear();
            self.base_icon_rects.clear();
            self.base_icon_card_indices.clear();

            let theme = &config.theme;
            let outer_border_w = (1.0 * s).max(1.0);
            let outer_pad = (OUTER_PAD_LOGICAL as f32 * s - outer_border_w).max(0.0);
            let inner_w = (w - (outer_pad + outer_border_w) * 2.0).max(40.0 * s);

            let mut thumb_sentinel_cards: Vec<(HitId, usize, bool)> = Vec::new();
            let mut icon_sentinel_cards: Vec<(HitId, usize)> = Vec::new();

            let root = match config.switcher.style {
                SwitcherStyle::Strip => {
                    let children = if cards.is_empty() {
                        vec![build_empty_state(theme, s)]
                    } else {
                        let range = compute_visible_range(
                            cards.len(),
                            selected_index,
                            self.scroll_offset,
                            SWITCHER_MAX_VISIBLE_STRIP_CARDS,
                        );
                        let visible_cards = &cards[range.clone()];

                        let fallback_w = config
                            .switcher
                            .card_width
                            .clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
                        let thumb_h_logical = strip_thumb_height_logical(fallback_w);
                        let natural_sizes: Vec<(u32, u32)> = visible_cards
                            .iter()
                            .map(|card| strip_card_thumb_size(card, thumb_h_logical, fallback_w))
                            .collect();

                        let max_row_w_phys =
                            (w - STRIP_VIEWPORT_MARGIN_X_LOGICAL * 2.0 * s).max(200.0 * s);
                        let divider_count = count_workspace_dividers(visible_cards);
                        let natural_row_w_phys: f32 = natural_sizes
                            .iter()
                            .map(|&(cw, _)| cw as f32 * s)
                            .sum::<f32>()
                            + visible_cards.len().saturating_sub(1) as f32
                                * STRIP_CARD_GAP_LOGICAL as f32
                                * s
                            + divider_count as f32
                                * (STRIP_DIVIDER_W_LOGICAL as f32 * s
                                    + STRIP_CARD_GAP_LOGICAL as f32 * s);
                        let fit_scale =
                            if natural_row_w_phys > max_row_w_phys && natural_row_w_phys > 0.0 {
                                max_row_w_phys / natural_row_w_phys
                            } else {
                                1.0
                            };
                        let thumb_h_phys = thumb_h_logical as f32 * s * fit_scale;
                        let row_gap_phys = STRIP_CARD_GAP_LOGICAL as f32 * s * fit_scale;

                        let sel = selected_index.min(cards.len() - 1);
                        let mut card_nodes =
                            Vec::with_capacity(visible_cards.len() + divider_count);
                        for (slot_idx, (card, &(card_w_logical, card_h_logical))) in
                            visible_cards.iter().zip(natural_sizes.iter()).enumerate()
                        {
                            if slot_idx > 0
                                && visible_cards[slot_idx - 1].other_workspace
                                    != card.other_workspace
                            {
                                card_nodes.push(UiNode {
                                    style: Style {
                                        display: Display::Flex,
                                        flex_shrink: 0.0,
                                        size: Size {
                                            width: Dimension::length(
                                                (1.5 * s * fit_scale).max(1.0),
                                            ),
                                            height: Dimension::length(
                                                (thumb_h_phys * 0.62).max(16.0),
                                            ),
                                        },
                                        ..Default::default()
                                    },
                                    background: UiBackground::RoundedRect(rounded_style(
                                        fade_rgba(theme.muted, 0.45),
                                        1.0 * s,
                                        0.0,
                                        Rgba::new(0, 0, 0, 0),
                                    )),
                                    hit_id: None,
                                    content: UiContent::Container(Vec::new()),
                                });
                            }
                            let card_idx = range.start + slot_idx;
                            let card_w_phys = card_w_logical as f32 * s * fit_scale;
                            let card_h_phys = card_h_logical as f32 * s * fit_scale;
                            let hit_id = HitId(slot_idx as u64 + 1);
                            let thumb_sentinel_id = HitId(THUMB_SENTINEL_BASE - slot_idx as u64);
                            let is_selected = card_idx == sel;
                            let is_hovered =
                                !is_selected && self.hovered_window_id == Some(card.window_id);
                            let dimmed = !is_selected && !is_hovered;
                            thumb_sentinel_cards.push((thumb_sentinel_id, card_idx, dimmed));
                            self.base_hit_actions
                                .insert(hit_id, WindowSwitcherAction::FocusWindow(card.window_id));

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
                            card_nodes.push(UiNode {
                                style: Style {
                                    display: Display::Flex,
                                    flex_shrink: 0.0,
                                    size: Size {
                                        width: Dimension::length(card_w_phys),
                                        height: Dimension::length(card_h_phys),
                                    },
                                    ..Default::default()
                                },
                                background: UiBackground::None,
                                hit_id: Some(hit_id),
                                content: UiContent::Container(vec![thumb_slot]),
                            });
                        }

                        let strip_row = UiNode {
                            style: Style {
                                display: Display::Flex,
                                flex_direction: FlexDirection::Row,
                                justify_content: JustifyContent::CENTER,
                                align_items: AlignItems::CENTER,
                                flex_grow: 0.0,
                                flex_shrink: 0.0,
                                min_size: Size {
                                    width: LengthPercentageAuto::auto(),
                                    height: LengthPercentageAuto::length(thumb_h_phys),
                                },
                                gap: Size {
                                    width: LengthPercentage::length(row_gap_phys),
                                    height: LengthPercentage::ZERO,
                                },
                                ..Default::default()
                            },
                            background: UiBackground::None,
                            hit_id: None,
                            content: UiContent::Container(card_nodes),
                        };

                        icon_sentinel_cards.push((HEADER_ICON_SENTINEL, sel));
                        let has_other_workspaces = cards.iter().any(|c| c.other_workspace);
                        let include_other_workspaces = !cards.iter().any(|c| c.receded);
                        let spotlight_pill = build_strip_spotlight_pill(
                            theme,
                            &cards[sel],
                            sel,
                            cards.len(),
                            HEADER_ICON_SENTINEL,
                            w,
                            s,
                            1.0,
                            text,
                            has_other_workspaces,
                            include_other_workspaces,
                        );
                        vec![strip_row, spotlight_pill]
                    };

                    UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Column,
                            justify_content: JustifyContent::CENTER,
                            align_items: AlignItems::CENTER,
                            box_sizing: BoxSizing::BorderBox,
                            size: Size {
                                width: Dimension::length(w),
                                height: Dimension::length(h),
                            },
                            gap: Size {
                                width: LengthPercentage::ZERO,
                                height: LengthPercentage::length(
                                    STRIP_ROW_PILL_GAP_LOGICAL as f32 * s,
                                ),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(children),
                    }
                }
                SwitcherStyle::Dock => {
                    let range = compute_visible_range(
                        cards.len(),
                        selected_index,
                        self.scroll_offset,
                        SWITCHER_MAX_VISIBLE_DOCK_ICONS,
                    );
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
                            self.base_hit_actions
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
                                    width: LengthPercentage::length(
                                        DOCK_TILE_GAP_LOGICAL as f32 * s,
                                    ),
                                    height: LengthPercentage::ZERO,
                                },
                                ..Default::default()
                            },
                            background: UiBackground::None,
                            hit_id: None,
                            content: UiContent::Container(tile_nodes),
                        }
                    };

                    let meta_bar =
                        build_dock_meta_bar(theme, cards, selected_index, inner_w, s, text);
                    build_panel_root(
                        theme,
                        w,
                        h,
                        outer_pad,
                        outer_border_w,
                        18.0 * s,
                        s,
                        vec![dock_row, meta_bar],
                    )
                }
                SwitcherStyle::Carousel => {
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
                            self.base_hit_actions
                                .insert(hit_id, WindowSwitcherAction::FocusWindow(card.window_id));
                            let is_hovered =
                                !is_hero && self.hovered_window_id == Some(card.window_id);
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
                    build_panel_root(
                        theme,
                        w,
                        h,
                        outer_pad,
                        outer_border_w,
                        16.0 * s,
                        s,
                        vec![header, stage, footer],
                    )
                }
            };

            self.base_layout = compute_layout(&root, w, h, text);

            // Extract sentinel rects and remove them from hit_rects so they never shadow card clicks.
            self.base_layout.hit_rects.retain(|hr| {
                if let Some((_, card_idx, dimmed)) =
                    thumb_sentinel_cards.iter().find(|(id, _, _)| *id == hr.id)
                {
                    let ft_id = cards
                        .get(*card_idx)
                        .and_then(|c| c.foreign_toplevel_id.clone());
                    self.base_thumb_rects.push((ft_id, hr.rect));
                    self.base_thumb_card_indices.push(*card_idx);
                    self.base_thumb_dimmed.push(*dimmed);
                    false
                } else if let Some((_, card_idx)) =
                    icon_sentinel_cards.iter().find(|(id, _)| *id == hr.id)
                {
                    let icon_key = cards.get(*card_idx).and_then(|c| c.icon_key.clone());
                    self.base_icon_rects.push((icon_key, hr.rect));
                    self.base_icon_card_indices.push(*card_idx);
                    false
                } else {
                    !((hr.id.0 <= THUMB_SENTINEL_BASE
                        && hr.id.0 > THUMB_SENTINEL_BASE - SWITCHER_MAX_VISIBLE_DOCK_ICONS as u64)
                        || (hr.id.0 <= ICON_SENTINEL_BASE
                            && hr.id.0
                                > ICON_SENTINEL_BASE - SWITCHER_MAX_VISIBLE_DOCK_ICONS as u64)
                        || hr.id == HEADER_ICON_SENTINEL)
                }
            });

            key.atlas_generation = text.atlas().generation();
            self.cache_key = Some(key);
            #[cfg(test)]
            {
                self.layout_recompute_count += 1;
            }
        }

        self.last_layout = self.base_layout.clone();
        self.hit_actions = self.base_hit_actions.clone();
        self.thumb_rects = self.base_thumb_rects.clone();
        self.thumb_card_indices = self.base_thumb_card_indices.clone();
        self.thumb_dimmed = self.base_thumb_dimmed.clone();
        self.icon_rects = self.base_icon_rects.clone();
        self.icon_card_indices = self.base_icon_card_indices.clone();

        if config.switcher.style == SwitcherStyle::Strip {
            let open_t = self.open_anim.value().clamp(0.0, 1.0);
            if (open_t - 1.0).abs() > 1e-4 {
                self.last_layout
                    .apply_motion_transform(w, h, 0.0, 0.0, 1.0, open_t);
            }
        }
    }

    /// Recompute layout, sync animations at `now`, paint the switcher UI, and blit live
    /// window thumbnails and app icons.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
        cards: &[SwitcherCardData],
        selected_index: usize,
        thumbnails: &HashMap<String, Rc<GlesTexture>>,
        icons: &mut LauncherIconCache,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
        now: Instant,
    ) {
        self.layout(text, config, cards, selected_index, phys_w, phys_h, scale);
        self.sync_animations(config, cards, selected_index, now);

        let s = scale.max(0.5);
        let white = Rgba::rgb(0xFF, 0xFF, 0xFF);
        let gen_before_monograms = text.atlas().generation();
        let mut pending_monograms: Vec<(f32, f32, String, f32, crate::render::ShapedText, Rgba)> =
            Vec::new();

        if config.switcher.style == SwitcherStyle::Strip {
            let open_t = self.open_anim.value().clamp(0.0, 1.0);
            let sel = if cards.is_empty() { 0 } else { selected_index.min(cards.len() - 1) };

            renderer.draw_rounded_rect(
                RectF { x: 0.0, y: 0.0, width: phys_w as f32, height: phys_h as f32 },
                rounded_style(
                    fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.54 * open_t),
                    0.0,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                ),
            );
            self.last_layout.paint(renderer, text);

            let mut draw_order: Vec<usize> = Vec::with_capacity(self.thumb_rects.len());
            for idx in 0..self.thumb_rects.len() {
                if self.thumb_card_indices.get(idx).copied() != Some(sel) {
                    draw_order.push(idx);
                }
            }
            for idx in 0..self.thumb_rects.len() {
                if self.thumb_card_indices.get(idx).copied() == Some(sel) {
                    draw_order.push(idx);
                }
            }

            let card_radius = 13.0 * s;
            let has_other_workspaces = cards.iter().any(|c| c.other_workspace);
            for idx in draw_order {
                let (ft_id, resting_rect) = &self.thumb_rects[idx];
                let Some(&card_idx) = self.thumb_card_indices.get(idx) else {
                    continue;
                };
                let Some(card) = cards.get(card_idx) else {
                    continue;
                };
                let is_selected = card_idx == sel;
                let is_hovered = !is_selected && self.hovered_window_id == Some(card.window_id);
                let t = self
                    .focus_anims
                    .get(&card.window_id)
                    .map(|m| m.value().clamp(0.0, 1.0))
                    .unwrap_or(if is_selected { 1.0 } else { 0.0 });

                let mut draw_rect =
                    strip_animated_card_rect(*resting_rect, t, config.switcher.animation, s);
                draw_rect.y += (1.0 - open_t) * 6.0 * s;
                let card_open_t = if card.receded { open_t * RECEDED_CARD_ALPHA } else { open_t };

                let (border_width, border_color) = match config.switcher.animation {
                    SwitcherAnimation::Lift => {
                        let bw = if t > 0.02 || is_hovered {
                            (2.0 * s).max(2.0)
                        } else {
                            (1.0 * s).max(1.0)
                        };
                        let bc = if is_hovered && t <= 0.02 {
                            fade_rgba(config.theme.accent, 0.75 * card_open_t)
                        } else {
                            fade_rgba(
                                lerp_rgba(
                                    Rgba::new(0xFF, 0xFF, 0xFF, 0x22),
                                    config.theme.highlight,
                                    t,
                                ),
                                card_open_t,
                            )
                        };
                        (bw, bc)
                    }
                    SwitcherAnimation::Glide | SwitcherAnimation::Both => {
                        let bw = (1.0 * s).max(1.0);
                        let bc = fade_rgba(
                            if is_hovered {
                                fade_rgba(config.theme.accent, 0.75)
                            } else {
                                Rgba::new(0xFF, 0xFF, 0xFF, 0x22)
                            },
                            card_open_t,
                        );
                        (bw, bc)
                    }
                };

                renderer.draw_rounded_rect(
                    draw_rect,
                    RoundedRectStyle {
                        fill: fade_rgba(Rgba::rgb(0x0D, 0x11, 0x1A), card_open_t),
                        radius: card_radius,
                        border_width,
                        border_color,
                        shadow_radius: (14.0 + 14.0 * t) * s,
                        shadow_offset_y: (6.0 + 6.0 * t) * s,
                        shadow_color: fade_rgba(
                            Rgba::new(0, 0, 0, ((0x78 as f32) + (0x40 as f32) * t).round() as u8),
                            card_open_t,
                        ),
                    },
                );

                let inner = inset_rect(draw_rect, border_width);
                let alpha =
                    (if is_hovered && t < 0.5 { 0.88 } else { 0.70 + 0.30 * t }) * card_open_t;
                let tint =
                    Rgba::new(0xFF, 0xFF, 0xFF, (alpha * 255.0).round().clamp(0.0, 255.0) as u8);
                if let Some(tex) = ft_id.as_deref().and_then(|id| thumbnails.get(id)) {
                    let uv = cover_uv_rect(inner, tex.width(), tex.height());
                    renderer.draw_texture_uv(
                        inner,
                        (card_radius - border_width).max(0.0),
                        tex.as_ref(),
                        uv,
                        tint,
                    );
                } else if let Some(tex) = card
                    .icon_key
                    .as_deref()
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
                } else {
                    let letter = fallback_monogram(card);
                    let font_size = (inner.height * 0.34).clamp(14.0, 36.0 * s);
                    let shaped =
                        text.shape_line(&letter, &config.theme.font, font_size, true, None);
                    let gx = inner.x + (inner.width - shaped.width) * 0.5;
                    let gy = inner.y + (inner.height - shaped.height) * 0.5;
                    let monogram_alpha =
                        (if t < 0.5 { 0.6 + 0.4 * (t * 2.0) } else { 1.0 }) * card_open_t;
                    pending_monograms.push((
                        gx,
                        gy,
                        letter,
                        font_size,
                        shaped,
                        fade_rgba(config.theme.secondary_text, monogram_alpha),
                    ));
                }

                // Floating WS / X11 corner badges over top-right of strip thumbnail.
                let badge_pad_x = 6.0 * s;
                let badge_pad_y = 2.0 * s;
                let badge_gap = 4.0 * s;
                let mut right_cursor = draw_rect.x + draw_rect.width - 7.0 * s;
                let top_y = draw_rect.y + 7.0 * s;
                if let Some(ws) = card.workspace_index {
                    let label = format!("WS {ws}");
                    let shaped = text.shape_line(&label, &config.theme.font, 9.5 * s, true, None);
                    let pill_w = shaped.width + badge_pad_x * 2.0;
                    let pill_h = shaped.height + badge_pad_y * 2.0;
                    let pill_x = right_cursor - pill_w;
                    let (fill, fg, border_c) = if is_selected {
                        (
                            fade_rgba(config.theme.highlight, card_open_t),
                            fade_rgba(config.theme.background, card_open_t),
                            Rgba::new(0, 0, 0, 0),
                        )
                    } else if !card.other_workspace && has_other_workspaces {
                        (
                            fade_rgba(config.theme.highlight, 0.22 * card_open_t),
                            fade_rgba(config.theme.highlight, card_open_t),
                            fade_rgba(config.theme.highlight, 0.55 * card_open_t),
                        )
                    } else {
                        (
                            fade_rgba(Rgba::new(0x0C, 0x10, 0x18, 0xCC), card_open_t),
                            fade_rgba(config.theme.secondary_text, card_open_t),
                            fade_rgba(Rgba::new(0xFF, 0xFF, 0xFF, 0x22), card_open_t),
                        )
                    };
                    renderer.draw_rounded_rect(
                        RectF { x: pill_x, y: top_y, width: pill_w, height: pill_h },
                        rounded_style(fill, 5.0 * s, (1.0 * s).max(1.0), border_c),
                    );
                    pending_monograms.push((
                        pill_x + badge_pad_x,
                        top_y + badge_pad_y,
                        label,
                        9.5 * s,
                        shaped,
                        fg,
                    ));
                    right_cursor = pill_x - badge_gap;
                }
                if card.xwayland {
                    let shaped = text.shape_line("X11", &config.theme.font, 9.5 * s, true, None);
                    let pill_w = shaped.width + badge_pad_x * 2.0;
                    let pill_h = shaped.height + badge_pad_y * 2.0;
                    let pill_x = right_cursor - pill_w;
                    renderer.draw_rounded_rect(
                        RectF { x: pill_x, y: top_y, width: pill_w, height: pill_h },
                        rounded_style(
                            fade_rgba(Rgba::new(0x0C, 0x10, 0x18, 0xCC), card_open_t),
                            5.0 * s,
                            (1.0 * s).max(1.0),
                            fade_rgba(Rgba::new(0xFF, 0xFF, 0xFF, 0x22), card_open_t),
                        ),
                    );
                    pending_monograms.push((
                        pill_x + badge_pad_x,
                        top_y + badge_pad_y,
                        "X11".to_string(),
                        9.5 * s,
                        shaped,
                        fade_rgba(config.theme.secondary_text, card_open_t),
                    ));
                }
            }

            if matches!(
                config.switcher.animation,
                SwitcherAnimation::Glide | SwitcherAnimation::Both
            ) && self.ring_initialized
                && !self.thumb_rects.is_empty()
            {
                let ring_rect = RectF {
                    x: self.ring_x.value() - 1.5 * s,
                    y: self.ring_y.value() - 1.5 * s + (1.0 - open_t) * 6.0 * s,
                    width: self.ring_w.value() + 3.0 * s,
                    height: self.ring_h.value() + 3.0 * s,
                };
                let halo_rect = RectF {
                    x: ring_rect.x - 3.0 * s,
                    y: ring_rect.y - 3.0 * s,
                    width: ring_rect.width + 6.0 * s,
                    height: ring_rect.height + 6.0 * s,
                };
                renderer.draw_rounded_rect(
                    halo_rect,
                    rounded_style(
                        Rgba::new(0, 0, 0, 0),
                        17.5 * s,
                        (5.0 * s).max(4.0),
                        fade_rgba(config.theme.highlight, 0.22 * open_t),
                    ),
                );
                renderer.draw_rounded_rect(
                    ring_rect,
                    rounded_style(
                        Rgba::new(0, 0, 0, 0),
                        14.5 * s,
                        (2.5 * s).max(2.0),
                        fade_rgba(config.theme.highlight, open_t),
                    ),
                );
            }
        } else {
            self.last_layout.paint(renderer, text);

            let thumb_border_w = (1.0 * s).max(1.0);
            let thumb_radius = 9.0 * s;
            let dim_tint = Rgba::new(0xFF, 0xFF, 0xFF, 0x99);

            for (idx, (ft_id, rect)) in self.thumb_rects.iter().enumerate() {
                let dimmed = self.thumb_dimmed.get(idx).copied().unwrap_or(false);
                let tint = if dimmed { dim_tint } else { white };
                let inner = inset_rect(*rect, thumb_border_w);
                let card = self
                    .thumb_card_indices
                    .get(idx)
                    .and_then(|&card_idx| cards.get(card_idx));
                if let Some(tex) = ft_id.as_deref().and_then(|id| thumbnails.get(id)) {
                    let uv = cover_uv_rect(inner, tex.width(), tex.height());
                    renderer.draw_texture_uv(
                        inner,
                        (thumb_radius - thumb_border_w).max(0.0),
                        tex.as_ref(),
                        uv,
                        tint,
                    );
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
                    let shaped =
                        text.shape_line(&letter, &config.theme.font, font_size, true, None);
                    let gx = inner.x + (inner.width - shaped.width) * 0.5;
                    let gy = inner.y + (inner.height - shaped.height) * 0.5;
                    let color = if dimmed {
                        fade_rgba(config.theme.secondary_text, 0.6)
                    } else {
                        config.theme.secondary_text
                    };
                    pending_monograms.push((gx, gy, letter, font_size, shaped, color));
                }
            }
        }

        let icon_open_t = if config.switcher.style == SwitcherStyle::Strip {
            self.open_anim.value().clamp(0.0, 1.0)
        } else {
            1.0
        };
        let icon_tint = fade_rgba(white, icon_open_t);
        for (idx, (icon_key, rect)) in self.icon_rects.iter().enumerate() {
            let icon_radius = (rect.height * 0.16).clamp(4.0 * s, 10.0 * s);
            if let Some(tex) = icon_key
                .as_deref()
                .and_then(|key| icons.get_or_load(renderer, key))
            {
                renderer.draw_texture(*rect, icon_radius, tex, icon_tint);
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
                pending_monograms.push((
                    gx,
                    gy,
                    letter,
                    font_size,
                    shaped,
                    fade_rgba(config.theme.secondary_text, icon_open_t),
                ));
            }
        }

        if !pending_monograms.is_empty() {
            if text.atlas().generation() != gen_before_monograms {
                for _attempt in 0..4 {
                    let gen_before = text.atlas().generation();
                    for (_, _, label, font_size, shaped, _) in &mut pending_monograms {
                        *shaped =
                            text.shape_line(label, &config.theme.font, *font_size, true, None);
                    }
                    if text.atlas().generation() == gen_before {
                        break;
                    }
                }
            }
            renderer.sync_text_atlas(text);
            for (gx, gy, _, _, shaped, color) in &pending_monograms {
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
fn build_panel_root(
    theme: &ThemeConfig,
    w: f32,
    h: f32,
    outer_pad: f32,
    outer_border_w: f32,
    container_radius: f32,
    s: f32,
    children: Vec<UiNode>,
) -> UiNode {
    UiNode {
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
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        }),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_strip_spotlight_pill(
    theme: &ThemeConfig,
    card: &SwitcherCardData,
    selected_index: usize,
    total_cards: usize,
    icon_sentinel_id: HitId,
    viewport_w: f32,
    s: f32,
    open_t: f32,
    text: &mut TextEngine,
    has_other_workspaces: bool,
    include_other_workspaces: bool,
) -> UiNode {
    let border_w = (1.0 * s).max(1.0);
    let pad_x = 16.0 * s;
    let gap = 10.0 * s;
    let icon_size = 22.0 * s;
    let max_pill_w = (viewport_w * 0.72)
        .clamp(280.0 * s, 760.0 * s)
        .min((viewport_w - 24.0 * s).max(80.0 * s));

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
            fade_rgba(theme.accent, 0.28 * open_t),
            5.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(icon_sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    let counter_label = format!("{} / {}", selected_index + 1, total_cards);
    let counter_w = text
        .shape_line(&counter_label, &theme.font, 11.5 * s, false, None)
        .width;
    let mut reserved_w = pad_x * 2.0 + border_w * 2.0 + icon_size + gap + counter_w + gap;

    let ws_node = card.workspace_index.map(|ws| {
        let ws_label = format!("WS {ws}");
        let ws_text_w = text
            .shape_line(&ws_label, &theme.font, 9.5 * s, true, None)
            .width;
        reserved_w += ws_text_w + (5.0 * s + border_w) * 2.0 + gap;
        ws_pill_node_faded(&ws_label, theme, s, border_w, open_t)
    });

    let scope_node = has_other_workspaces.then(|| {
        let scope_label = if include_other_workspaces { "All WS" } else { "Space/↑↓: All WS" };
        let scope_w = text
            .shape_line(scope_label, &theme.font, 10.5 * s, false, None)
            .width;
        reserved_w += scope_w + gap;
        let mut node = text_node(
            scope_label.to_string(),
            theme,
            10.5 * s,
            false,
            fade_rgba(theme.muted, open_t),
        );
        node.style.flex_shrink = 0.0;
        node
    });

    let title_max_w = (max_pill_w - reserved_w).max(40.0 * s);
    let title_text = truncate_single_line_to_width(
        card_display_title(card),
        &theme.font,
        13.5 * s,
        true,
        title_max_w,
        text,
    );
    let mut title_node =
        text_node(title_text, theme, 13.5 * s, true, fade_rgba(theme.text, open_t));
    title_node.style.flex_shrink = 1.0;

    let mut counter_node =
        text_node(counter_label, theme, 11.5 * s, false, fade_rgba(theme.secondary_text, open_t));
    counter_node.style.flex_shrink = 0.0;

    let mut children = Vec::with_capacity(5);
    children.push(icon_slot);
    children.push(title_node);
    if let Some(ws_pill) = ws_node {
        children.push(ws_pill);
    }
    children.push(counter_node);
    if let Some(scope_node) = scope_node {
        children.push(scope_node);
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(STRIP_PILL_HEIGHT_LOGICAL as f32 * s),
            },
            max_size: Size {
                width: LengthPercentageAuto::length(max_pill_w),
                height: LengthPercentageAuto::auto(),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: fade_rgba(theme.surface, 0.94 * open_t),
            radius: 22.0 * s,
            border_width: border_w,
            border_color: fade_rgba(theme.accent, 0.55 * open_t),
            shadow_radius: 18.0 * s,
            shadow_offset_y: 8.0 * s,
            shadow_color: fade_rgba(Rgba::new(0, 0, 0, 0x80), open_t),
        }),
        hit_id: None,
        content: UiContent::Container(children),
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
    ws_pill_node_faded(label, theme, s, border_w, 1.0)
}

fn ws_pill_node_faded(
    label: &str,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    opacity: f32,
) -> UiNode {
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
            fade_rgba(theme.accent, 0.35 * opacity),
            4.0 * s,
            border_w,
            fade_rgba(theme.accent, opacity),
        )),
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.to_string(),
            font_family: theme.font.clone(),
            font_size_px: 9.5 * s,
            bold: true,
            color: fade_rgba(theme.secondary_text, opacity),
        }),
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
                other_workspace: false,
                receded: false,
            })
            .collect()
    }

    #[test]
    fn strip_logical_size_scales_and_clamps_to_five_visible_cards() {
        let (w1, h1) = switcher_strip_logical_size(1, 200);
        let (w3, h3) = switcher_strip_logical_size(3, 200);
        let (w5, h5) = switcher_strip_logical_size(5, 200);
        let (w9, h9) = switcher_strip_logical_size(9, 200);

        assert_eq!(w1, 306);
        assert_eq!(w3, 882);
        assert_eq!(w5, 1458);
        assert_eq!(w9, w5);
        assert_eq!(h1, 346);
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
        let (w, h) = (1920_u32, 1080_u32);
        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();

        view.layout(&mut text, &config, &cards, 0, w, h, 1.0);

        // Exactly 3 card hit rects remain; all sentinel HitIds were retained out.
        assert_eq!(view.last_layout().hit_rects.len(), 3);
        assert_eq!(view.thumb_rects().len(), 3);
        // Option C: single Bottom Spotlight Pill icon only (no per-card icon rects).
        assert_eq!(view.icon_rects().len(), 1);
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

            // Clicking the card center and thumbnail center both focus this window.
            assert_eq!(
                view.hit_test(hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
            let thumb_r = view.thumb_rects()[idx].1;
            assert_eq!(
                view.hit_test(thumb_r.x + thumb_r.width * 0.5, thumb_r.y + thumb_r.height * 0.5),
                Some(WindowSwitcherAction::FocusWindow(card.window_id))
            );
        }

        // Bottom Spotlight Pill sits below the preview row and clicking its icon does not hit a card.
        let spotlight_icon = view.icon_rects()[0].1;
        let thumb_bottom = view.thumb_rects()[0].1.y + view.thumb_rects()[0].1.height;
        assert!(spotlight_icon.y > thumb_bottom);
        assert_eq!(
            view.hit_test(
                spotlight_icon.x + spotlight_icon.width * 0.5,
                spotlight_icon.y + spotlight_icon.height * 0.5,
            ),
            None
        );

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

        // Bottom Spotlight Pill emits 3 text ops: selected title + WS pill + counter.
        let texts: Vec<&str> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { .. } => Some("text"),
                _ => None,
            })
            .collect();
        assert_eq!(texts.len(), 3);

        // Empty card list omits strip row and spotlight pill, leaving only "No open windows".
        view.layout(&mut text, &config, &[], 0, w, h, 1.0);
        assert!(view.last_layout().hit_rects.is_empty());
        assert!(view.thumb_rects().is_empty());
        assert!(view.icon_rects().is_empty());
        let empty_texts = view
            .last_layout()
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::Text { .. }))
            .count();
        assert_eq!(empty_texts, 1);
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
        assert!(matches!(
            view.last_layout().draw_ops.first(),
            Some(DrawOp::RoundedRect { style, .. }) if style.shadow_radius == 0.0
        ));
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
        assert!(matches!(
            view.last_layout().draw_ops.first(),
            Some(DrawOp::RoundedRect { style, .. }) if style.shadow_radius == 0.0
        ));
    }

    #[test]
    fn strip_animation_lift_activates_and_settles() {
        let mut config = ShellConfig::default();
        config.switcher.style = SwitcherStyle::Strip;
        config.switcher.animation = SwitcherAnimation::Lift;
        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();
        let t0 = Instant::now();

        let cards_0 = sample_cards(3, 0);
        view.layout(&mut text, &config, &cards_0, 0, 1920, 1080, 1.0);
        view.sync_animations(&config, &cards_0, 0, t0);
        assert!(!view.has_active_animations());

        let cards_1 = sample_cards(3, 1);
        view.layout(&mut text, &config, &cards_1, 1, 1920, 1080, 1.0);
        view.sync_animations(&config, &cards_1, 1, t0);
        assert!(view.has_active_animations());

        assert!(view.step_animations(t0 + Duration::from_millis(50)));
        let t_card1 = view.focus_anims.get(&cards_1[1].window_id).unwrap().value();
        assert!(t_card1 > 0.0 && t_card1 < 1.0);
        let resting_1 = view.thumb_rects()[1].1;
        let lifted_1 = strip_animated_card_rect(resting_1, t_card1, SwitcherAnimation::Lift, 1.0);
        assert!(lifted_1.y < resting_1.y);
        assert!(lifted_1.width > resting_1.width);
        assert!(lifted_1.height > resting_1.height);

        view.step_animations(t0 + Duration::from_millis(500));
        assert!(!view.has_active_animations());
        assert_eq!(view.focus_anims.get(&cards_1[0].window_id).unwrap().value(), 0.0);
        assert_eq!(view.focus_anims.get(&cards_1[1].window_id).unwrap().value(), 1.0);
    }

    #[test]
    fn strip_animation_glide_and_both_morph_ring_rect() {
        let mut text = TextEngine::new();
        let t0 = Instant::now();

        for animation in [SwitcherAnimation::Glide, SwitcherAnimation::Both] {
            let mut config = ShellConfig::default();
            config.switcher.style = SwitcherStyle::Strip;
            config.switcher.animation = animation;
            let mut view = WindowSwitcherView::new();

            let mut cards_0 = sample_cards(3, 0);
            cards_0[0].aspect_ratio = Some(0.8);
            cards_0[1].aspect_ratio = Some(1.6);
            cards_0[2].aspect_ratio = Some(1.0);

            view.layout(&mut text, &config, &cards_0, 0, 1920, 1080, 1.0);
            view.sync_animations(&config, &cards_0, 0, t0);
            assert!(!view.has_active_animations());

            let card0_resting = view.thumb_rects()[0].1;
            let card1_resting = view.thumb_rects()[1].1;
            assert!(card1_resting.width > card0_resting.width);

            let mut cards_1 = cards_0.clone();
            cards_1[0].selected = false;
            cards_1[1].selected = true;
            view.layout(&mut text, &config, &cards_1, 1, 1920, 1080, 1.0);
            view.sync_animations(&config, &cards_1, 1, t0);
            assert!(view.has_active_animations());

            assert!(view.step_animations(t0 + Duration::from_millis(50)));
            let target_0 = strip_animated_card_rect(card0_resting, 1.0, animation, 1.0);
            let target_1 = strip_animated_card_rect(card1_resting, 1.0, animation, 1.0);
            assert!(view.ring_x.value() > target_0.x && view.ring_x.value() < target_1.x);
            assert!(view.ring_w.value() > target_0.width && view.ring_w.value() < target_1.width);

            view.step_animations(t0 + Duration::from_millis(500));
            assert!(!view.has_active_animations());
            assert!((view.ring_x.value() - target_1.x).abs() < 0.01);
            assert!((view.ring_y.value() - target_1.y).abs() < 0.01);
            assert!((view.ring_w.value() - target_1.width).abs() < 0.01);
            assert!((view.ring_h.value() - target_1.height).abs() < 0.01);
        }
    }

    #[test]
    fn strip_row_scales_down_to_fit_narrow_viewport() {
        let config = ShellConfig::default();
        let mut cards = sample_cards(5, 0);
        for card in &mut cards {
            card.aspect_ratio = Some(1.78);
        }
        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();

        view.layout(&mut text, &config, &cards, 0, 800, 600, 1.0);
        assert_eq!(view.thumb_rects().len(), 5);
        for (_, rect) in view.thumb_rects() {
            assert!(rect.x >= 0.0, "rect.x={} < 0", rect.x);
            assert!(rect.x + rect.width <= 800.0 + 0.5, "right={} > 800", rect.x + rect.width);
            assert!(rect.y >= 0.0 && rect.y + rect.height <= 600.0);
        }
    }

    #[test]
    fn strip_hybrid_sizing_shrinks_wide_card_height_and_narrow_card_width() {
        let config = ShellConfig::default();
        let fallback_w = config
            .switcher
            .card_width
            .clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
        let thumb_h = strip_thumb_height_logical(fallback_w);
        let max_w = ((thumb_h as f32 * 1.78).round() as u32).max(96);
        let min_w = ((thumb_h as f32 * MIN_SWITCHER_ASPECT).round() as u32).max(96);

        let mut cards = sample_cards(4, 0);
        cards[0].aspect_ratio = Some(3.0);
        cards[1].aspect_ratio = Some(0.45);
        cards[2].aspect_ratio = Some(0.15);
        cards[3].aspect_ratio = Some(6.0);

        assert_eq!(
            strip_card_thumb_size(&cards[0], thumb_h, fallback_w),
            (max_w, ((max_w as f32) / 3.0).round() as u32)
        );
        assert_eq!(strip_card_thumb_size(&cards[1], thumb_h, fallback_w), (min_w, thumb_h));
        assert_eq!(strip_card_thumb_size(&cards[2], thumb_h, fallback_w), (min_w, thumb_h));
        assert_eq!(
            strip_card_thumb_size(&cards[3], thumb_h, fallback_w),
            (max_w, ((max_w as f32) / 3.0).round() as u32)
        );

        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();
        view.layout(&mut text, &config, &cards[..2], 0, 1920, 1080, 1.0);

        assert_eq!(view.thumb_rects().len(), 2);
        let r_wide = view.thumb_rects()[0].1;
        let r_narrow = view.thumb_rects()[1].1;

        assert!((r_wide.width - max_w as f32).abs() < 0.5);
        assert!(r_wide.height < r_narrow.height);
        assert!((r_narrow.width - min_w as f32).abs() < 0.5);
        assert!((r_narrow.height - thumb_h as f32).abs() < 0.5);

        // Wide card is vertically centered in the strip row relative to the full-height narrow card.
        let expected_y = r_narrow.y + (r_narrow.height - r_wide.height) * 0.5;
        assert!((r_wide.y - expected_y).abs() <= 0.5);
    }

    #[test]
    fn window_switcher_reuses_cached_base_layout_across_animation_frames() {
        let mut config = ShellConfig::default();
        config.switcher.style = SwitcherStyle::Strip;
        let cards = sample_cards(3, 0);
        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();
        let t0 = Instant::now();

        view.start_open(AnimationStyle::Smooth, t0);
        view.layout(&mut text, &config, &cards, 0, 1920, 1080, 1.0);

        view.step_animations(t0 + Duration::from_millis(40));
        view.layout(&mut text, &config, &cards, 0, 1920, 1080, 1.0);
        let ops_40ms = view.last_layout().draw_ops.clone();

        view.step_animations(t0 + Duration::from_millis(80));
        view.layout(&mut text, &config, &cards, 0, 1920, 1080, 1.0);

        view.step_animations(t0 + Duration::from_millis(160));
        view.layout(&mut text, &config, &cards, 0, 1920, 1080, 1.0);
        let ops_160ms = view.last_layout().draw_ops.clone();

        assert_eq!(view.layout_recompute_count, 1);
        assert!(!ops_40ms.is_empty());
        assert_eq!(ops_40ms.len(), ops_160ms.len());

        let mut saw_smaller_alpha = false;
        for (op_mid, op_settled) in ops_40ms.iter().zip(ops_160ms.iter()) {
            match (op_mid, op_settled) {
                (
                    DrawOp::RoundedRect { rect: r1, style: s1 },
                    DrawOp::RoundedRect { rect: r2, style: s2 },
                ) => {
                    assert_eq!(
                        (r1.x, r1.y, r1.width, r1.height),
                        (r2.x, r2.y, r2.width, r2.height)
                    );
                    assert!(s1.fill.a <= s2.fill.a);
                    if s2.fill.a > 0 {
                        assert!(s1.fill.a < s2.fill.a);
                        saw_smaller_alpha = true;
                    }
                }
                (
                    DrawOp::Text { x: x1, y: y1, shaped: sh1, color: c1 },
                    DrawOp::Text { x: x2, y: y2, shaped: sh2, color: c2 },
                ) => {
                    assert_eq!(x1, x2);
                    assert_eq!(y1, y2);
                    assert_eq!(sh1.width, sh2.width);
                    assert_eq!(sh1.height, sh2.height);
                    assert!(c1.a <= c2.a);
                    if c2.a > 0 {
                        assert!(c1.a < c2.a);
                        saw_smaller_alpha = true;
                    }
                }
                (
                    DrawOp::Gradient { rect: r1, radius: rad1, .. },
                    DrawOp::Gradient { rect: r2, radius: rad2, .. },
                ) => {
                    assert_eq!(
                        (r1.x, r1.y, r1.width, r1.height),
                        (r2.x, r2.y, r2.width, r2.height)
                    );
                    assert_eq!(rad1, rad2);
                }
                _ => panic!("mismatched draw op variants between cached animation frames"),
            }
        }
        assert!(saw_smaller_alpha);

        view.layout(&mut text, &config, &cards, 1, 1920, 1080, 1.0);
        assert_eq!(view.layout_recompute_count, 2);

        view.layout(&mut text, &config, &cards, 1, 1920, 1080, 1.5);
        assert_eq!(view.layout_recompute_count, 3);
    }

    #[test]
    fn receded_cards_render_smaller_than_current_workspace_and_add_dividers() {
        let config = ShellConfig::default();
        let fallback_w = config
            .switcher
            .card_width
            .clamp(MIN_CARD_WIDTH_LOGICAL, MAX_CARD_WIDTH_LOGICAL);
        let thumb_h = strip_thumb_height_logical(fallback_w);

        let mut cards = sample_cards(4, 1);
        cards[0].other_workspace = true;
        cards[0].receded = true;
        cards[1].other_workspace = false;
        cards[1].receded = false;
        cards[2].other_workspace = false;
        cards[2].receded = false;
        cards[3].other_workspace = true;
        cards[3].receded = true;

        let (receded_w, receded_h) = strip_card_thumb_size(&cards[0], thumb_h, fallback_w);
        let (normal_w, normal_h) = strip_card_thumb_size(&cards[1], thumb_h, fallback_w);
        assert!(receded_w < normal_w);
        assert!(receded_h < normal_h);
        assert_eq!(receded_w, ((normal_w as f32 * RECEDED_CARD_SCALE).round() as u32).max(64));
        assert_eq!(receded_h, ((normal_h as f32 * RECEDED_CARD_SCALE).round() as u32).max(56));

        assert_eq!(count_workspace_dividers(&cards), 2);
        assert_eq!(count_workspace_dividers(&cards[1..]), 1);
        assert_eq!(count_workspace_dividers(&cards[1..3]), 0);

        let (receded_strip_w, _) = switcher_strip_logical_size_for_cards(
            &cards,
            0..cards.len(),
            config.switcher.card_width,
        );

        let mut promoted = cards.clone();
        for c in &mut promoted {
            c.receded = false;
        }
        let (promoted_strip_w, _) = switcher_strip_logical_size_for_cards(
            &promoted,
            0..promoted.len(),
            config.switcher.card_width,
        );
        assert!(promoted_strip_w > receded_strip_w);

        let mut text = TextEngine::new();
        let mut view = WindowSwitcherView::new();
        view.layout(&mut text, &config, &cards, 1, 1920, 1080, 1.0);
        assert_eq!(view.thumb_rects().len(), 4);
        assert!(view.thumb_rects()[0].1.width < view.thumb_rects()[1].1.width);
        assert!(view.thumb_rects()[0].1.height < view.thumb_rects()[1].1.height);
        assert!(view.thumb_rects()[3].1.width < view.thumb_rects()[2].1.width);
    }
}
