use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    rc::Rc,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, SwitcherAnimation, ThemeConfig},
    render::{cover_uv_rect, GlesRenderer, GlesTexture, RectF, RoundedRectStyle, TextEngine},
    ui::{
        anim::MotionFloat,
        layout::{
            compute_layout, fade_rgba, x11_badge_node, HitId, LayoutOutput, TextSpec, UiBackground,
            UiContent, UiNode,
        },
    },
};

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);
const GLIDE_DURATION: Duration = Duration::from_millis(160);
const HOVER_IN_DURATION: Duration = Duration::from_millis(140);
const HOVER_OUT_DURATION: Duration = Duration::from_millis(120);
const RING_DURATION: Duration = Duration::from_millis(160);
const MAX_PREVIEW_CARDS: usize = 5;
const THUMB_HEIGHT_LOGICAL: u32 = 200;
const MIN_THUMB_HEIGHT_LOGICAL: u32 = 90;
const MIN_THUMB_WIDTH_LOGICAL: u32 = 90;
const MAX_THUMB_WIDTH_LOGICAL: u32 = 400;
const DEFAULT_THUMB_WIDTH_LOGICAL: u32 = 250;
const MIN_CARD_ASPECT: f32 = 0.45;
const MAX_CARD_ASPECT: f32 = 3.0;
const OUTER_PAD_LOGICAL: u32 = 14;
const HEADER_HEIGHT_LOGICAL: u32 = 18;
const HEADER_GAP_LOGICAL: u32 = 8;
const CARD_GAP_LOGICAL: u32 = 14;
const CARD_PAD_LOGICAL: u32 = 0;
const CARD_META_HEIGHT_LOGICAL: u32 = 26;
const THUMB_SENTINEL_BASE: u64 = u64::MAX - 100;

/// Metadata for a single window card rendered inside [`WorkspacePreviewView`].
#[derive(Clone, Debug)]
pub struct PreviewCardData {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub foreign_toplevel_id: Option<String>,
    pub focused: bool,
    pub aspect_ratio: Option<f32>,
    pub xwayland: bool,
}

/// Interactive action produced when clicking inside [`WorkspacePreviewView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewAction {
    FocusWindow(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PreviewLayoutCacheKey(u64);

impl PreviewLayoutCacheKey {
    #[allow(clippy::too_many_arguments)]
    fn compute(
        config: &ShellConfig,
        workspace_index: u32,
        cards: &[PreviewCardData],
        card_width: u32,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        atlas_generation: u64,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        atlas_generation.hash(&mut hasher);
        workspace_index.hash(&mut hasher);
        card_width.hash(&mut hasher);
        phys_w.to_bits().hash(&mut hasher);
        phys_h.to_bits().hash(&mut hasher);
        scale.to_bits().hash(&mut hasher);
        match config.bar.position {
            BarPosition::Top => 0u8.hash(&mut hasher),
            BarPosition::Bottom => 1u8.hash(&mut hasher),
        }

        let theme = &config.theme;
        theme.font.hash(&mut hasher);
        for color in [
            theme.background,
            theme.surface,
            theme.accent,
            theme.text,
            theme.secondary_text,
            theme.muted,
            theme.highlight,
            theme.danger,
            theme.success,
        ] {
            [color.r, color.g, color.b, color.a].hash(&mut hasher);
        }

        cards.len().hash(&mut hasher);
        for card in cards {
            card.window_id.hash(&mut hasher);
            card.title.hash(&mut hasher);
            card.app_id.hash(&mut hasher);
            card.foreign_toplevel_id.hash(&mut hasher);
            card.focused.hash(&mut hasher);
            card.aspect_ratio.map(f32::to_bits).hash(&mut hasher);
            card.xwayland.hash(&mut hasher);
        }

        Self(hasher.finish())
    }
}

/// Animated workspace preview popup layout, thumbnail card painter, and hit-tester.
pub struct WorkspacePreviewView {
    opened: bool,
    anim_style: AnimationStyle,
    open_anim: MotionFloat,
    glide_x: MotionFloat,
    hovered_window_id: Option<u64>,
    hover_anims: HashMap<u64, MotionFloat>,
    ring_x: MotionFloat,
    ring_y: MotionFloat,
    ring_w: MotionFloat,
    ring_h: MotionFloat,
    ring_alpha: MotionFloat,
    ring_initialized: bool,
    last_animation: SwitcherAnimation,
    last_scale: f32,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, PreviewAction>,
    thumb_rects: Vec<(RectF, Option<String>)>,
    thumb_window_ids: Vec<u64>,
    cache_key: Option<PreviewLayoutCacheKey>,
    base_layout: LayoutOutput,
    base_thumb_rects: Vec<(RectF, Option<String>)>,
    base_thumb_window_ids: Vec<u64>,
    base_hit_actions: HashMap<HitId, PreviewAction>,
    #[cfg(test)]
    layout_recompute_count: usize,
}

impl Default for WorkspacePreviewView {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspacePreviewView {
    /// Create a new [`WorkspacePreviewView`] in its settled default state.
    pub fn new() -> Self {
        Self {
            opened: false,
            anim_style: AnimationStyle::Smooth,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            glide_x: MotionFloat::new(0.0, AnimationStyle::Smooth, GLIDE_DURATION, GLIDE_DURATION),
            hovered_window_id: None,
            hover_anims: HashMap::new(),
            ring_x: MotionFloat::new(0.0, AnimationStyle::Smooth, RING_DURATION, RING_DURATION),
            ring_y: MotionFloat::new(0.0, AnimationStyle::Smooth, RING_DURATION, RING_DURATION),
            ring_w: MotionFloat::new(0.0, AnimationStyle::Smooth, RING_DURATION, RING_DURATION),
            ring_h: MotionFloat::new(0.0, AnimationStyle::Smooth, RING_DURATION, RING_DURATION),
            ring_alpha: MotionFloat::new(
                0.0,
                AnimationStyle::Smooth,
                HOVER_IN_DURATION,
                HOVER_OUT_DURATION,
            ),
            ring_initialized: false,
            last_animation: SwitcherAnimation::Lift,
            last_scale: 1.0,
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            thumb_rects: Vec::new(),
            thumb_window_ids: Vec::new(),
            cache_key: None,
            base_layout: LayoutOutput::default(),
            base_thumb_rects: Vec::new(),
            base_thumb_window_ids: Vec::new(),
            base_hit_actions: HashMap::new(),
            #[cfg(test)]
            layout_recompute_count: 0,
        }
    }

    /// Update the active [`AnimationStyle`] for open/close, glide, and card hover animations.
    pub fn set_animation_style(&mut self, style: AnimationStyle) {
        self.anim_style = style;
        self.open_anim.set_style(style);
        self.glide_x.set_style(style);
        for anim in self.hover_anims.values_mut() {
            anim.set_style(style);
        }
        self.ring_x.set_style(style);
        self.ring_y.set_style(style);
        self.ring_w.set_style(style);
        self.ring_h.set_style(style);
        self.ring_alpha.set_style(style);
    }

    /// Update the hovered card from physical pointer coordinates `(phys_x, phys_y)`.
    /// Returns `true` if the hovered window changed.
    pub fn set_hovered(&mut self, phys_x: f32, phys_y: f32, now: Instant) -> bool {
        let next = match self.hit_test(phys_x, phys_y) {
            Some(PreviewAction::FocusWindow(wid)) => Some(wid),
            None => None,
        };
        if next == self.hovered_window_id {
            return false;
        }
        self.hovered_window_id = next;
        self.update_hover_targets(now);
        true
    }

    /// Clear any active card hover, smoothly animating hover effects back to rest.
    /// Returns `true` if a card was previously hovered.
    pub fn clear_hover(&mut self, now: Instant) -> bool {
        if self.hovered_window_id.is_none() {
            return false;
        }
        self.hovered_window_id = None;
        self.update_hover_targets(now);
        true
    }

    fn update_hover_targets(&mut self, now: Instant) {
        for (&wid, anim) in &mut self.hover_anims {
            let target = if self.hovered_window_id == Some(wid) { 1.0 } else { 0.0 };
            anim.set_style(self.anim_style);
            anim.set_target(target, now);
        }
        if let Some(wid) = self.hovered_window_id {
            let anim = self.hover_anims.entry(wid).or_insert_with(|| {
                MotionFloat::new(0.0, self.anim_style, HOVER_IN_DURATION, HOVER_OUT_DURATION)
            });
            anim.set_style(self.anim_style);
            anim.set_target(1.0, now);
        }

        if matches!(self.last_animation, SwitcherAnimation::Glide | SwitcherAnimation::Both) {
            if let Some(target_rect) = self.hovered_window_id.and_then(|wid| {
                self.thumb_window_ids
                    .iter()
                    .zip(self.thumb_rects.iter())
                    .find(|&(&id, _)| id == wid)
                    .map(|(_, (rect, _))| {
                        preview_animated_thumb_rect(
                            *rect,
                            1.0,
                            self.last_animation,
                            self.last_scale,
                        )
                    })
            }) {
                if !self.ring_initialized || self.ring_alpha.value() <= 0.01 {
                    self.ring_x.snap(target_rect.x);
                    self.ring_y.snap(target_rect.y);
                    self.ring_w.snap(target_rect.width);
                    self.ring_h.snap(target_rect.height);
                    self.ring_initialized = true;
                } else {
                    self.ring_x.set_target(target_rect.x, now);
                    self.ring_y.set_target(target_rect.y, now);
                    self.ring_w.set_target(target_rect.width, now);
                    self.ring_h.set_target(target_rect.height, now);
                }
                self.ring_alpha.set_target(1.0, now);
            } else {
                self.ring_alpha.set_target(0.0, now);
            }
        } else {
            self.ring_alpha.snap(0.0);
            self.ring_initialized = false;
        }
    }

    /// Start opening or closing the popup with `style`, smoothly reversing if already in flight.
    pub fn set_open(&mut self, open: bool, style: AnimationStyle, now: Instant) {
        self.set_animation_style(style);
        if open && !self.opened {
            self.opened = true;
            self.open_anim.snap(0.0);
            self.open_anim.set_target(1.0, now);
        } else if open {
            self.open_anim.set_target(1.0, now);
        } else {
            self.opened = true;
            self.open_anim.set_target(0.0, now);
        }
    }

    /// Start the open animation on first open (snapping horizontal position to `target_x`),
    /// or smoothly glide horizontally to `target_x` if already open (re-opening if mid-close).
    pub fn open_or_glide(&mut self, target_x: f32, now: Instant) {
        let target_x = if target_x.is_finite() { target_x } else { 0.0 };
        self.open_anim.set_style(self.anim_style);
        self.glide_x.set_style(self.anim_style);
        if !self.opened {
            self.opened = true;
            self.open_anim.snap(0.0);
            self.open_anim.set_target(1.0, now);
            self.glide_x.snap(target_x);
        } else {
            if self.open_anim.target() <= 0.0 {
                self.open_anim.set_target(1.0, now);
            }
            self.glide_x.set_target(target_x, now);
        }
    }

    /// Current animated horizontal logical offset for `zwlr_layer_surface_v1::set_margin`.
    pub fn glide_x(&self) -> f32 {
        self.glide_x.value()
    }

    /// Current normalized open animation progress in `[0.0, 1.0]`.
    pub fn open_progress(&self) -> f32 {
        self.open_anim.value().clamp(0.0, 1.0)
    }

    /// Whether the view was closed and its close animation has fully settled at `0.0`.
    pub fn is_fully_closed(&self) -> bool {
        self.opened
            && !self.open_anim.is_active()
            && self.open_anim.target() <= 0.0
            && self.open_anim.value() <= 0.001
    }

    /// Advance open, glide, and card hover animations to `now`, returning `true` if any value changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        let mut changed = self.open_anim.step(now);
        changed |= self.glide_x.step(now);
        for anim in self.hover_anims.values_mut() {
            changed |= anim.step(now);
        }
        changed |= self.ring_x.step(now);
        changed |= self.ring_y.step(now);
        changed |= self.ring_w.step(now);
        changed |= self.ring_h.step(now);
        changed |= self.ring_alpha.step(now);
        if self.hovered_window_id.is_none()
            && !self.ring_alpha.is_active()
            && self.ring_alpha.value() <= 0.001
        {
            self.ring_initialized = false;
        }
        changed
    }

    /// Whether any preview animation (open, glide, hover lift, or gliding ring) is currently active.
    pub fn has_active_animations(&self) -> bool {
        self.open_anim.is_active()
            || self.glide_x.is_active()
            || self.hover_anims.values().any(MotionFloat::is_active)
            || self.ring_x.is_active()
            || self.ring_y.is_active()
            || self.ring_w.is_active()
            || self.ring_h.is_active()
            || self.ring_alpha.is_active()
    }

    /// Compute logical popup `(width, height)` for up to 5 adaptive-width cards arranged side-by-side.
    pub fn preferred_size_for_cards(cards: &[PreviewCardData], card_width: u32) -> (u32, u32) {
        let visible = &cards[..cards.len().min(MAX_PREVIEW_CARDS)];
        let cards_w = if visible.is_empty() {
            card_thumb_width_logical(None, card_width) + CARD_PAD_LOGICAL * 2
        } else {
            let widths_sum: u32 = visible
                .iter()
                .map(|c| {
                    card_thumb_width_logical(c.aspect_ratio, card_width) + CARD_PAD_LOGICAL * 2
                })
                .sum();
            let gaps = (visible.len() as u32).saturating_sub(1) * CARD_GAP_LOGICAL;
            widths_sum + gaps
        };
        popup_size_for_cards_width(cards_w)
    }

    /// Compute logical popup `(width, height)` for `1..=5` uniform fallback cards arranged side-by-side.
    pub fn preferred_size(card_count: usize, card_width: u32) -> (u32, u32) {
        let visible_cards = card_count.clamp(1, MAX_PREVIEW_CARDS) as u32;
        let cw = card_thumb_width_logical(None, card_width) + CARD_PAD_LOGICAL * 2;
        let cards_w = visible_cards * cw + (visible_cards - 1) * CARD_GAP_LOGICAL;
        popup_size_for_cards_width(cards_w)
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale`, extracting thumbnail
    /// rectangles via sentinel [`HitId`]s and stripping them from `last_layout.hit_rects`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        workspace_index: u32,
        cards: &[PreviewCardData],
        card_width: u32,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let cache_key = PreviewLayoutCacheKey::compute(
            config,
            workspace_index,
            cards,
            card_width,
            phys_w,
            phys_h,
            scale,
            text.atlas().generation(),
        );

        self.last_animation = config.switcher.animation;
        self.last_scale = s;

        if self.cache_key != Some(cache_key) {
            self.base_hit_actions.clear();
            self.base_thumb_rects.clear();
            self.base_thumb_window_ids.clear();

            let border_w = (1.0 * s).max(1.0);
            let pad = (OUTER_PAD_LOGICAL as f32 * s - border_w).max(0.0);
            let gap = HEADER_GAP_LOGICAL as f32 * s;
            let theme = &config.theme;

            let header = build_header(theme, workspace_index, cards.len(), s);
            let visible_cards = &cards[..cards.len().min(MAX_PREVIEW_CARDS)];

            let body = if visible_cards.is_empty() {
                build_empty_state(theme, s)
            } else {
                let slot_h = THUMB_HEIGHT_LOGICAL as f32 * s;
                let mut card_nodes = Vec::with_capacity(visible_cards.len());
                for (idx, card) in visible_cards.iter().enumerate() {
                    let hit_id = HitId(idx as u64 + 1);
                    let sentinel_id = HitId(THUMB_SENTINEL_BASE - idx as u64);
                    self.base_hit_actions
                        .insert(hit_id, PreviewAction::FocusWindow(card.window_id));
                    let (tw_logical, th_logical) =
                        card_thumb_size_logical(card.aspect_ratio, card_width);
                    let cw_logical = tw_logical + CARD_PAD_LOGICAL * 2;
                    let card_w = cw_logical as f32 * s;
                    let thumb_h = th_logical as f32 * s;
                    card_nodes.push(build_card_node(
                        theme,
                        card,
                        cw_logical,
                        card_w,
                        slot_h,
                        thumb_h,
                        hit_id,
                        sentinel_id,
                        s,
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

            let root = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                    padding: uniform_padding(pad),
                    border: uniform_padding(border_w),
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
                content: UiContent::Container(vec![header, body]),
            };

            self.base_layout = compute_layout(&root, w, h, text);

            self.base_layout.hit_rects.retain(|hr| {
                if hr.id.0 <= THUMB_SENTINEL_BASE
                    && hr.id.0 > THUMB_SENTINEL_BASE - MAX_PREVIEW_CARDS as u64
                {
                    let idx = (THUMB_SENTINEL_BASE - hr.id.0) as usize;
                    let toplevel_id = visible_cards
                        .get(idx)
                        .and_then(|c| c.foreign_toplevel_id.clone());
                    let wid = visible_cards.get(idx).map(|c| c.window_id).unwrap_or(0);
                    self.base_thumb_rects.push((hr.rect, toplevel_id));
                    self.base_thumb_window_ids.push(wid);
                    false
                } else {
                    true
                }
            });

            let post_key = PreviewLayoutCacheKey::compute(
                config,
                workspace_index,
                cards,
                card_width,
                phys_w,
                phys_h,
                scale,
                text.atlas().generation(),
            );
            self.cache_key = Some(post_key);
            #[cfg(test)]
            {
                self.layout_recompute_count += 1;
            }
        }

        self.last_layout = self.base_layout.clone();
        self.thumb_rects = self.base_thumb_rects.clone();
        self.thumb_window_ids = self.base_thumb_window_ids.clone();
        self.hit_actions = self.base_hit_actions.clone();

        self.hover_anims
            .retain(|wid, _| self.thumb_window_ids.contains(wid));
        if let Some(wid) = self.hovered_window_id {
            if !self.thumb_window_ids.contains(&wid) {
                self.hovered_window_id = None;
                self.ring_alpha.snap(0.0);
                self.ring_initialized = false;
            }
        }

        let p = self.open_anim.value();
        if (p - 1.0).abs() > 1e-4 {
            let dir = match config.bar.position {
                BarPosition::Top => -1.0_f32,
                BarPosition::Bottom => 1.0_f32,
            };
            let offset_y = dir * 12.0 * s * (1.0 - p);
            let anim_scale = (0.95 + 0.05 * p).max(0.0);
            self.last_layout.apply_motion_transform(
                w,
                h,
                0.0,
                offset_y,
                anim_scale,
                p.clamp(0.0, 1.0),
            );
            let cx = w * 0.5;
            let cy = h * 0.5;
            for (rect, _) in &mut self.thumb_rects {
                rect.x = cx + (rect.x - cx) * anim_scale;
                rect.y = cy + (rect.y - cy) * anim_scale + offset_y;
                rect.width *= anim_scale;
                rect.height *= anim_scale;
            }
        }
    }

    /// Recompute layout, paint cards via `last_layout`, and paint matching `GlesTexture`
    /// thumbnails inside each `thumb_rect` with aspect-preserving fit.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        workspace_index: u32,
        cards: &[PreviewCardData],
        card_width: u32,
        textures: &HashMap<String, Rc<GlesTexture>>,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, workspace_index, cards, card_width, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);

        let raw_p = self.open_anim.value();
        let anim_scale = (0.95 + 0.05 * raw_p).max(0.0);
        let s = scale.max(0.5);
        let thumb_radius = 10.0 * s * anim_scale;
        let base_border_w = (1.5 * s).max(1.5) * anim_scale;
        let open_p = self.open_progress();
        let tint = fade_rgba(Rgba::rgb(0xFF, 0xFF, 0xFF), open_p);
        if tint.a == 0 {
            return;
        }
        let animation = config.switcher.animation;
        let mut draw_order: Vec<usize> = Vec::with_capacity(self.thumb_rects.len());
        for idx in 0..self.thumb_rects.len() {
            if self.thumb_window_ids.get(idx).copied() != self.hovered_window_id {
                draw_order.push(idx);
            }
        }
        for idx in 0..self.thumb_rects.len() {
            if self.thumb_window_ids.get(idx).copied() == self.hovered_window_id {
                draw_order.push(idx);
            }
        }

        for idx in draw_order {
            let (resting_rect, toplevel_id) = &self.thumb_rects[idx];
            let wid = self.thumb_window_ids.get(idx).copied().unwrap_or(0);
            let hover_t = self
                .hover_anims
                .get(&wid)
                .map(|m| m.value().clamp(0.0, 1.0))
                .unwrap_or(0.0);
            let draw_rect =
                preview_animated_thumb_rect(*resting_rect, hover_t, animation, s * anim_scale);
            let focused = cards.get(idx).is_some_and(|c| c.focused);
            let base_border_color =
                if focused { config.theme.highlight } else { config.theme.accent };
            let (thumb_border_w, thumb_border_color) = match animation {
                SwitcherAnimation::Lift => {
                    let bw = base_border_w + (0.75 * s * hover_t * anim_scale);
                    let bc = fade_rgba(
                        lerp_rgba(base_border_color, config.theme.highlight, hover_t),
                        open_p,
                    );
                    (bw, bc)
                }
                SwitcherAnimation::Glide | SwitcherAnimation::Both => {
                    (base_border_w, fade_rgba(base_border_color, open_p))
                }
            };
            let shadow_radius = (8.0 + 10.0 * hover_t) * s * anim_scale;
            let shadow_offset_y = (2.0 + 4.0 * hover_t) * s * anim_scale;
            let shadow_alpha = ((96.0 + 56.0 * hover_t).round() as u8).min(255);

            renderer.draw_rounded_rect(
                draw_rect,
                RoundedRectStyle {
                    fill: fade_rgba(config.theme.background, open_p),
                    radius: thumb_radius,
                    border_width: 0.0,
                    border_color: Rgba::new(0, 0, 0, 0),
                    shadow_radius,
                    shadow_offset_y,
                    shadow_color: fade_rgba(Rgba::new(0, 0, 0, shadow_alpha), open_p),
                },
            );
            if let Some(tex) = toplevel_id.as_deref().and_then(|id| textures.get(id)) {
                let uv = cover_uv_rect(draw_rect, tex.width(), tex.height());
                renderer.draw_texture_uv(draw_rect, thumb_radius, tex.as_ref(), uv, tint);
            }
            renderer.draw_rounded_rect(
                draw_rect,
                rounded_style(
                    Rgba::new(0, 0, 0, 0),
                    thumb_radius,
                    thumb_border_w,
                    thumb_border_color,
                ),
            );
        }

        let ring_a = self.ring_alpha.value().clamp(0.0, 1.0) * open_p;
        if matches!(animation, SwitcherAnimation::Glide | SwitcherAnimation::Both)
            && self.ring_initialized
            && ring_a > 0.01
            && !self.thumb_rects.is_empty()
        {
            let ring_rect = RectF {
                x: self.ring_x.value() - 1.5 * s,
                y: self.ring_y.value() - 1.5 * s,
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
                    thumb_radius + 4.5 * s,
                    (4.5 * s).max(3.5),
                    fade_rgba(config.theme.highlight, 0.22 * ring_a),
                ),
            );
            renderer.draw_rounded_rect(
                ring_rect,
                rounded_style(
                    Rgba::new(0, 0, 0, 0),
                    thumb_radius + 1.5 * s,
                    (2.25 * s).max(2.0),
                    fade_rgba(config.theme.highlight, ring_a),
                ),
            );
        }
    }

    /// Hit-test window cards at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<PreviewAction> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        self.hit_actions.get(&id).copied()
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Access the extracted thumbnail container rectangles and optional `foreign_toplevel_id`s.
    pub fn thumb_rects(&self) -> &[(RectF, Option<String>)] {
        &self.thumb_rects
    }
}

/// Compute the logical `(width, height)` for a window thumbnail with optional `aspect_ratio`
/// (`width / height`), falling back to a bounded width derived from `fallback_card_width`.
pub fn card_thumb_size_logical(aspect_ratio: Option<f32>, fallback_card_width: u32) -> (u32, u32) {
    match aspect_ratio {
        Some(r) if r.is_finite() && r > 0.1 => {
            let ar = r.clamp(MIN_CARD_ASPECT, MAX_CARD_ASPECT);
            let natural_w = (THUMB_HEIGHT_LOGICAL as f32) * ar;
            if natural_w > MAX_THUMB_WIDTH_LOGICAL as f32 {
                let w = MAX_THUMB_WIDTH_LOGICAL;
                let h = ((w as f32) / ar)
                    .round()
                    .clamp(MIN_THUMB_HEIGHT_LOGICAL as f32, THUMB_HEIGHT_LOGICAL as f32)
                    as u32;
                (w, h)
            } else {
                let w = natural_w
                    .round()
                    .clamp(MIN_THUMB_WIDTH_LOGICAL as f32, MAX_THUMB_WIDTH_LOGICAL as f32)
                    as u32;
                (w, THUMB_HEIGHT_LOGICAL)
            }
        }
        _ => {
            let w = fallback_card_width
                .saturating_sub(CARD_PAD_LOGICAL * 2)
                .clamp(MIN_THUMB_WIDTH_LOGICAL, MAX_THUMB_WIDTH_LOGICAL)
                .min(DEFAULT_THUMB_WIDTH_LOGICAL);
            (w, THUMB_HEIGHT_LOGICAL)
        }
    }
}

/// Compute the logical thumbnail width for a window with optional `aspect_ratio`
/// (`width / height`), falling back to a bounded width derived from `fallback_card_width`.
pub fn card_thumb_width_logical(aspect_ratio: Option<f32>, fallback_card_width: u32) -> u32 {
    card_thumb_size_logical(aspect_ratio, fallback_card_width).0
}

fn preview_animated_thumb_rect(
    resting: RectF,
    t: f32,
    animation: SwitcherAnimation,
    s: f32,
) -> RectF {
    let (lift, scale_extra) = match animation {
        SwitcherAnimation::Lift => (6.0 * s * t, 0.04 * t),
        SwitcherAnimation::Glide => (0.0, 0.0),
        SwitcherAnimation::Both => (5.0 * s * t, 0.03 * t),
    };
    if lift.abs() < 1e-4 && scale_extra.abs() < 1e-4 {
        return resting;
    }
    let scale = 1.0 + scale_extra;
    let cx = resting.x + resting.width * 0.5;
    let cy = resting.y + resting.height * 0.5;
    let new_w = resting.width * scale;
    let new_h = resting.height * scale;
    RectF {
        x: cx - new_w * 0.5,
        y: cy - new_h * 0.5 - lift,
        width: new_w,
        height: new_h,
    }
}

fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let lerp = |u: u8, v: u8| -> u8 { ((u as f32) + ((v as f32) - (u as f32)) * t).round() as u8 };
    Rgba::new(lerp(a.r, b.r), lerp(a.g, b.g), lerp(a.b, b.b), lerp(a.a, b.a))
}

fn popup_size_for_cards_width(cards_w: u32) -> (u32, u32) {
    let card_h = CARD_PAD_LOGICAL * 2 + THUMB_HEIGHT_LOGICAL + CARD_META_HEIGHT_LOGICAL;
    let popup_w = OUTER_PAD_LOGICAL * 2 + cards_w;
    let popup_h = OUTER_PAD_LOGICAL * 2 + HEADER_HEIGHT_LOGICAL + HEADER_GAP_LOGICAL + card_h;
    (popup_w, popup_h)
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
    max_width: Option<f32>,
) -> UiNode {
    UiNode {
        style: Style {
            max_size: Size {
                width: max_width
                    .map(LengthPercentageAuto::length)
                    .unwrap_or(LengthPercentageAuto::auto()),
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

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed: String = head.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{trimmed}…")
    } else {
        head
    }
}

fn build_header(theme: &ThemeConfig, workspace_index: u32, total_windows: usize, s: f32) -> UiNode {
    let title = format!("Workspace {workspace_index}");
    let count_label = if total_windows > MAX_PREVIEW_CARDS {
        format!("{total_windows} windows (showing {MAX_PREVIEW_CARDS})")
    } else if total_windows == 1 {
        "1 window".to_string()
    } else {
        format!("{total_windows} windows")
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(HEADER_HEIGHT_LOGICAL as f32 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 12.0 * s, true, theme.text, None),
            text_node(count_label, theme, 10.5 * s, false, theme.secondary_text, None),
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
            "No windows on this workspace",
            theme,
            11.0 * s,
            false,
            theme.muted,
            None,
        )]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_card_node(
    theme: &ThemeConfig,
    card: &PreviewCardData,
    cw_logical: u32,
    card_w: f32,
    slot_h: f32,
    thumb_h: f32,
    hit_id: HitId,
    sentinel_id: HitId,
    s: f32,
) -> UiNode {
    let dot_size = 6.0 * s;
    let dot_gap = 6.0 * s;
    let badge_reserve = if card.xwayland { 38.0 * s + dot_gap } else { 0.0 };
    let title_max_w = (card_w - dot_size - dot_gap - badge_reserve).max(1.0);
    let char_reserve_px = if card.xwayland { 54 } else { 12 };
    let max_chars = ((cw_logical.saturating_sub(char_reserve_px) as f32) / 7.5)
        .floor()
        .max(8.0) as usize;

    let title_raw = if card.title.is_empty() {
        if card.app_id.is_empty() {
            "Untitled".to_string()
        } else {
            card.app_id.clone()
        }
    } else {
        card.title.clone()
    };

    let title_text = truncate_chars(&title_raw, max_chars);
    let thumb_border_w = (1.5 * s).max(1.5);
    let (dot_color, title_color) = if card.focused {
        (theme.highlight, theme.text)
    } else {
        (theme.muted, theme.secondary_text)
    };

    let thumb_box = UiNode {
        style: Style {
            display: Display::Flex,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(thumb_h),
            },
            border: uniform_padding(thumb_border_w),
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(sentinel_id),
        content: UiContent::Container(Vec::new()),
    };

    let thumb_slot = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(slot_h),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![thumb_box]),
    };

    let status_dot = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(dot_size),
                height: Dimension::length(dot_size),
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
    };

    let mut footer_children = vec![status_dot];
    if card.xwayland {
        footer_children.push(x11_badge_node(theme, s));
    }
    footer_children.push(text_node(
        title_text,
        theme,
        11.5 * s,
        card.focused,
        title_color,
        Some(title_max_w),
    ));

    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(20.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(dot_gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(footer_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 1.0,
            size: Size { width: Dimension::length(card_w), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![thumb_slot, footer_row]),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp};

    fn sample_cards() -> Vec<PreviewCardData> {
        vec![
            PreviewCardData {
                window_id: 101,
                title: "Alacritty — fish ~/travaux/tema".to_string(),
                app_id: "Alacritty".to_string(),
                foreign_toplevel_id: Some("tl-1".to_string()),
                focused: true,
                aspect_ratio: None,
                xwayland: false,
            },
            PreviewCardData {
                window_id: 102,
                title: "Firefox — Wayland ext-image-copy-capture-v1 specification".to_string(),
                app_id: "firefox".to_string(),
                foreign_toplevel_id: Some("tl-2".to_string()),
                focused: false,
                aspect_ratio: None,
                xwayland: false,
            },
            PreviewCardData {
                window_id: 103,
                title: "Files".to_string(),
                app_id: "org.gnome.Nautilus".to_string(),
                foreign_toplevel_id: None,
                focused: false,
                aspect_ratio: None,
                xwayland: false,
            },
        ]
    }

    #[test]
    fn preview_view_layouts_cards_extracts_thumb_rects_and_hit_tests_focus_window() {
        let config = ShellConfig::default();
        let cards = sample_cards();
        let card_width = 248_u32;
        let (log_w, log_h) = WorkspacePreviewView::preferred_size(cards.len(), card_width);
        let phys_w = log_w as f32;
        let phys_h = log_h as f32;

        // preferred_size clamps 0 -> 1 and caps at 5, growing monotonically for 1..=5.
        assert_eq!(
            WorkspacePreviewView::preferred_size(0, card_width),
            WorkspacePreviewView::preferred_size(1, card_width)
        );
        assert_eq!(
            WorkspacePreviewView::preferred_size_for_cards(&[], card_width),
            WorkspacePreviewView::preferred_size(0, card_width)
        );
        assert_eq!(
            WorkspacePreviewView::preferred_size_for_cards(&cards, card_width),
            (log_w, log_h)
        );
        assert_eq!(
            WorkspacePreviewView::preferred_size(8, card_width),
            WorkspacePreviewView::preferred_size(5, card_width)
        );
        let (w1, h1) = WorkspacePreviewView::preferred_size(1, card_width);
        let (w5, h5) = WorkspacePreviewView::preferred_size(5, card_width);
        assert!(w1 < log_w && log_w < w5);
        assert_eq!(h1, log_h);
        assert_eq!(h5, log_h);

        let mut text = TextEngine::new();
        let mut view = WorkspacePreviewView::new();
        view.layout(&config, 2, &cards, card_width, phys_w, phys_h, 1.0, &mut text);

        // Sentinel thumb_rects must be extracted in order with matching toplevel IDs.
        assert_eq!(view.thumb_rects().len(), 3);
        assert_eq!(view.thumb_rects()[0].1.as_deref(), Some("tl-1"));
        assert_eq!(view.thumb_rects()[1].1.as_deref(), Some("tl-2"));
        assert_eq!(view.thumb_rects()[2].1, None);

        let r0 = view.thumb_rects()[0].0;
        let r1 = view.thumb_rects()[1].0;
        let r2 = view.thumb_rects()[2].0;
        assert!(r0.width > 100.0 && r0.height > 70.0);
        assert!(r0.x < r1.x && r1.x < r2.x);

        // Sentinel HitIds must be stripped from last_layout.hit_rects; only 3 card rects remain.
        let hit_rects = &view.last_layout().hit_rects;
        assert_eq!(hit_rects.len(), 3);
        assert!(hit_rects
            .iter()
            .all(|hr| hr.id.0 < THUMB_SENTINEL_BASE - 10));

        // Clicking inside each thumbnail or card hits the corresponding window's FocusWindow action.
        assert_eq!(
            view.hit_test(r0.x + r0.width * 0.5, r0.y + r0.height * 0.5),
            Some(PreviewAction::FocusWindow(101))
        );
        assert_eq!(
            view.hit_test(r1.x + r1.width * 0.5, r1.y + r1.height * 0.5),
            Some(PreviewAction::FocusWindow(102))
        );
        assert_eq!(
            view.hit_test(r2.x + r2.width * 0.5, r2.y + r2.height * 0.5),
            Some(PreviewAction::FocusWindow(103))
        );

        // Clicking outside cards (outer padding gutter / off-surface) returns None.
        assert_eq!(view.hit_test(2.0, 2.0), None);
        assert_eq!(view.hit_test(phys_w + 10.0, phys_h * 0.5), None);

        // Borderless cards have no outer card surface box and no static thumbnail boxes in
        // `last_layout` (thumbnails, shadows, and borders are painted dynamically in
        // `build_and_render` so hover lift/scale never leaves a static box behind).
        let rounded: Vec<_> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { rect, style } => Some((*rect, *style)),
                _ => None,
            })
            .collect();
        assert!(!rounded
            .iter()
            .any(|(_, style)| style.fill == config.theme.surface));
        assert!(!rounded
            .iter()
            .any(|(_, style)| (style.radius - 10.0).abs() < 1e-3));
        assert!(rounded.iter().any(|(rect, style)| {
            style.fill == config.theme.highlight
                && (rect.width - 6.0).abs() < 1e-3
                && (rect.height - 6.0).abs() < 1e-3
                && (style.radius - 3.0).abs() < 1e-3
        }));
        assert!(rounded.iter().any(|(rect, style)| {
            style.fill == config.theme.muted
                && (rect.width - 6.0).abs() < 1e-3
                && (rect.height - 6.0).abs() < 1e-3
                && (style.radius - 3.0).abs() < 1e-3
        }));
        for (rect, _) in rounded {
            assert!(rect.x >= 0.0 && rect.y >= 0.0);
            assert!(rect.x + rect.width <= phys_w + 0.5);
            assert!(rect.y + rect.height <= phys_h + 0.5);
        }

        // Single-line footer per card (2 header texts + 3 card titles = 5 text ops).
        let text_ops_count = view
            .last_layout()
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::Text { .. }))
            .count();
        assert_eq!(text_ops_count, 5);
    }

    #[test]
    fn preview_view_open_and_glide_animations_settle() {
        let config = ShellConfig::default();
        let cards = sample_cards();
        let (log_w, log_h) = WorkspacePreviewView::preferred_size(cards.len(), 248);
        let mut text = TextEngine::new();
        let mut view = WorkspacePreviewView::new();

        assert!(!view.has_active_animations());
        assert_eq!(view.open_progress(), 1.0);
        assert_eq!(view.glide_x(), 0.0);

        let t0 = Instant::now();
        view.open_or_glide(120.0, t0);
        assert!(view.has_active_animations());
        assert_eq!(view.open_progress(), 0.0);
        assert_eq!(view.glide_x(), 120.0);

        // Mid-open: EASE_OUT_EXPO progresses beyond 0.5 by half duration, keeping geometry in bounds.
        assert!(view.step_animations(t0 + Duration::from_millis(90)));
        assert!(view.has_active_animations());
        assert!(view.open_progress() > 0.5 && view.open_progress() < 1.0);

        view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, style } = op {
                assert!(rect.x >= 0.0 && rect.y >= -12.5);
                assert!(rect.x + rect.width <= log_w as f32 + 0.5);
                assert!(rect.y + rect.height <= log_h as f32 + 12.5);
                assert!(style.fill.a < 255);
            }
        }

        // Settle open animation at 180 ms.
        assert!(view.step_animations(t0 + Duration::from_millis(180)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.step_animations(t0 + Duration::from_millis(200)));

        // Subsequent open_or_glide smoothly glides horizontally over 160 ms without restarting open.
        let t1 = t0 + Duration::from_millis(250);
        view.open_or_glide(360.0, t1);
        assert!(view.has_active_animations());
        assert_eq!(view.open_progress(), 1.0);
        assert_eq!(view.glide_x(), 120.0);

        assert!(view.step_animations(t1 + Duration::from_millis(80)));
        assert!(view.has_active_animations());
        assert!(view.glide_x() > 120.0 && view.glide_x() < 360.0);

        assert!(view.step_animations(t1 + Duration::from_millis(160)));
        assert_eq!(view.glide_x(), 360.0);
        assert!(!view.has_active_animations());
        assert!(!view.step_animations(t1 + Duration::from_millis(200)));

        // Close animation settles over 130 ms and marks the view as fully closed.
        let t2 = t1 + Duration::from_millis(250);
        view.set_open(false, AnimationStyle::Smooth, t2);
        assert!(!view.is_fully_closed());
        assert!(view.has_active_animations());

        assert!(view.step_animations(t2 + Duration::from_millis(130)));
        assert_eq!(view.open_progress(), 0.0);
        assert!(!view.has_active_animations());
        assert!(view.is_fully_closed());
    }

    #[test]
    fn preview_view_spring_overshoot_and_mid_close_reversal() {
        let mut config = ShellConfig::default();
        config.bar.position = BarPosition::Top;
        let cards = sample_cards();
        let (log_w, log_h) = WorkspacePreviewView::preferred_size(cards.len(), 248);
        let mut text = TextEngine::new();
        let mut view = WorkspacePreviewView::new();
        view.set_animation_style(AnimationStyle::Spring);

        let t0 = Instant::now();
        view.open_or_glide(100.0, t0);
        assert!(!view.is_fully_closed());
        assert_eq!(view.open_progress(), 0.0);

        // Advance frame-by-frame in Spring mode until we observe an overshoot above 1.0.
        let mut now = t0;
        let mut saw_overshoot = false;
        for _ in 0..30 {
            now += Duration::from_millis(16);
            view.step_animations(now);
            if view.open_anim.value() > 1.001 {
                saw_overshoot = true;
                // open_progress clamps to 1.0 while layout still transforms via (p - 1.0).abs() > 1e-4.
                assert_eq!(view.open_progress(), 1.0);
                view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);
                if let Some(DrawOp::RoundedRect { rect, .. }) = view.last_layout().draw_ops.first()
                {
                    assert!(rect.width > log_w as f32);
                } else {
                    panic!("expected root RoundedRect");
                }
                // thumb_rects must be scaled by the same overshoot transform around center.
                assert!(!view.thumb_rects().is_empty());
                break;
            }
        }
        assert!(saw_overshoot, "expected spring open animation to overshoot 1.0");

        // Start closing, then call open_or_glide mid-close to verify reversal back to 1.0.
        let t_close = now + Duration::from_millis(16);
        view.set_open(false, AnimationStyle::Spring, t_close);
        view.step_animations(t_close + Duration::from_millis(16));
        view.step_animations(t_close + Duration::from_millis(32));
        assert!(view.open_anim.target() <= 0.0);
        assert!(!view.is_fully_closed());

        let t_rev = t_close + Duration::from_millis(48);
        view.open_or_glide(240.0, t_rev);
        assert_eq!(view.open_anim.target(), 1.0);
        assert!(!view.is_fully_closed());

        // Let spring settle, then verify close reaches is_fully_closed().
        let mut t = t_rev;
        for _ in 0..80 {
            t += Duration::from_millis(16);
            view.step_animations(t);
            if !view.has_active_animations() {
                break;
            }
        }
        assert_eq!(view.open_progress(), 1.0);
        assert!((view.glide_x() - 240.0).abs() < 0.01);

        view.set_open(false, AnimationStyle::Spring, t);
        for _ in 0..80 {
            t += Duration::from_millis(16);
            view.step_animations(t);
            if !view.has_active_animations() {
                break;
            }
        }
        assert!(view.is_fully_closed());
    }

    #[test]
    fn preview_view_sizes_portrait_and_landscape_cards_by_aspect_ratio_without_letterboxing() {
        assert_eq!(card_thumb_width_logical(None, 248), 248);
        assert_eq!(card_thumb_width_logical(None, 300), DEFAULT_THUMB_WIDTH_LOGICAL);
        assert_eq!(card_thumb_width_logical(None, 140), 140);
        assert_eq!(card_thumb_width_logical(None, 80), MIN_THUMB_WIDTH_LOGICAL);
        assert_eq!(card_thumb_width_logical(Some(f32::NAN), 248), 248);
        assert_eq!(card_thumb_width_logical(Some(0.0), 248), 248);
        assert_eq!(card_thumb_width_logical(Some(9.0 / 16.0), 248), 113);
        assert_eq!(card_thumb_width_logical(Some(0.3), 248), MIN_THUMB_WIDTH_LOGICAL);
        assert_eq!(card_thumb_width_logical(Some(3.0 / 4.0), 248), 150);
        assert_eq!(card_thumb_width_logical(Some(4.0 / 3.0), 248), 267);
        assert_eq!(card_thumb_width_logical(Some(16.0 / 10.0), 248), 320);
        assert_eq!(card_thumb_width_logical(Some(16.0 / 9.0), 248), 356);
        assert_eq!(card_thumb_width_logical(Some(21.0 / 9.0), 248), MAX_THUMB_WIDTH_LOGICAL);

        let cards = vec![
            PreviewCardData {
                window_id: 1,
                title: "Portrait".to_string(),
                app_id: "reader".to_string(),
                foreign_toplevel_id: Some("tl-p".to_string()),
                focused: false,
                aspect_ratio: Some(3.0 / 4.0),
                xwayland: false,
            },
            PreviewCardData {
                window_id: 2,
                title: "".to_string(),
                app_id: "term".to_string(),
                foreign_toplevel_id: Some("tl-d".to_string()),
                focused: true,
                aspect_ratio: None,
                xwayland: false,
            },
            PreviewCardData {
                window_id: 3,
                title: "Landscape".to_string(),
                app_id: "browser".to_string(),
                foreign_toplevel_id: Some("tl-l".to_string()),
                focused: false,
                aspect_ratio: Some(16.0 / 10.0),
                xwayland: false,
            },
        ];

        let (log_w, log_h) = WorkspacePreviewView::preferred_size_for_cards(&cards, 248);
        let expected_w = OUTER_PAD_LOGICAL * 2 + 150 + 248 + 320 + CARD_GAP_LOGICAL * 2;
        assert_eq!(log_w, expected_w);

        let mut text = TextEngine::new();
        let mut view = WorkspacePreviewView::new();
        let config = ShellConfig::default();
        view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);

        assert_eq!(view.thumb_rects().len(), 3);
        let r_portrait = view.thumb_rects()[0].0;
        let r_default = view.thumb_rects()[1].0;
        let r_landscape = view.thumb_rects()[2].0;

        assert!(r_portrait.width < r_default.width && r_default.width < r_landscape.width);
        assert!((r_portrait.height - THUMB_HEIGHT_LOGICAL as f32).abs() < 0.5);
        assert!((r_portrait.height - r_landscape.height).abs() < 0.5);

        assert_eq!(cover_uv_rect(r_portrait, 900, 1200), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(cover_uv_rect(r_landscape, 1920, 1200), [0.0, 0.0, 1.0, 1.0]);
    }

    fn assert_rect_eq(a: RectF, b: RectF) {
        assert_eq!(a.x.to_bits(), b.x.to_bits());
        assert_eq!(a.y.to_bits(), b.y.to_bits());
        assert_eq!(a.width.to_bits(), b.width.to_bits());
        assert_eq!(a.height.to_bits(), b.height.to_bits());
    }

    fn assert_layouts_identical(a: &LayoutOutput, b: &LayoutOutput) {
        assert_eq!(a.draw_ops.len(), b.draw_ops.len());
        for (op_a, op_b) in a.draw_ops.iter().zip(b.draw_ops.iter()) {
            match (op_a, op_b) {
                (
                    DrawOp::RoundedRect { rect: ra, style: sa },
                    DrawOp::RoundedRect { rect: rb, style: sb },
                ) => {
                    assert_rect_eq(*ra, *rb);
                    assert_eq!(sa.fill, sb.fill);
                    assert_eq!(sa.radius.to_bits(), sb.radius.to_bits());
                    assert_eq!(sa.border_width.to_bits(), sb.border_width.to_bits());
                    assert_eq!(sa.border_color, sb.border_color);
                    assert_eq!(sa.shadow_radius.to_bits(), sb.shadow_radius.to_bits());
                    assert_eq!(sa.shadow_offset_y.to_bits(), sb.shadow_offset_y.to_bits());
                    assert_eq!(sa.shadow_color, sb.shadow_color);
                }
                (
                    DrawOp::Text { x: xa, y: ya, shaped: sa, color: ca },
                    DrawOp::Text { x: xb, y: yb, shaped: sb, color: cb },
                ) => {
                    assert_eq!(xa.to_bits(), xb.to_bits());
                    assert_eq!(ya.to_bits(), yb.to_bits());
                    assert_eq!(ca, cb);
                    assert_eq!(sa.width.to_bits(), sb.width.to_bits());
                    assert_eq!(sa.height.to_bits(), sb.height.to_bits());
                    assert_eq!(sa.quads.len(), sb.quads.len());
                    for (qa, qb) in sa.quads.iter().zip(sb.quads.iter()) {
                        assert_eq!(qa.x.to_bits(), qb.x.to_bits());
                        assert_eq!(qa.y.to_bits(), qb.y.to_bits());
                        assert_eq!(qa.width.to_bits(), qb.width.to_bits());
                        assert_eq!(qa.height.to_bits(), qb.height.to_bits());
                    }
                }
                _ => panic!("mismatched DrawOp variants: {op_a:?} vs {op_b:?}"),
            }
        }

        assert_eq!(a.hit_rects.len(), b.hit_rects.len());
        for (ha, hb) in a.hit_rects.iter().zip(b.hit_rects.iter()) {
            assert_eq!(ha.id, hb.id);
            assert_rect_eq(ha.rect, hb.rect);
        }
    }

    #[test]
    fn preview_view_reuses_cached_base_layout_across_animation_frames() {
        let config = ShellConfig::default();
        let mut cards = sample_cards();
        let card_width = 248_u32;
        let (log_w, log_h) = WorkspacePreviewView::preferred_size_for_cards(&cards, card_width);
        let scale = 1.5_f32;
        let phys_w = log_w as f32 * scale;
        let phys_h = log_h as f32 * scale;

        let mut text_cached = TextEngine::new();
        let mut cached_view = WorkspacePreviewView::new();
        let t0 = Instant::now();
        cached_view.open_or_glide(120.0, t0);

        for elapsed_ms in [0_u64, 16, 48, 96, 144, 180] {
            let now = t0 + Duration::from_millis(elapsed_ms);
            cached_view.step_animations(now);
            cached_view.layout(
                &config,
                2,
                &cards,
                card_width,
                phys_w,
                phys_h,
                scale,
                &mut text_cached,
            );
            assert_eq!(
                cached_view.layout_recompute_count, 1,
                "expected base layout cache hit at {elapsed_ms}ms"
            );

            let mut text_uncached = TextEngine::new();
            let mut uncached_view = WorkspacePreviewView::new();
            uncached_view.open_or_glide(120.0, t0);
            uncached_view.step_animations(now);
            uncached_view.layout(
                &config,
                2,
                &cards,
                card_width,
                phys_w,
                phys_h,
                scale,
                &mut text_uncached,
            );

            assert_layouts_identical(cached_view.last_layout(), uncached_view.last_layout());
            assert_eq!(cached_view.thumb_rects().len(), uncached_view.thumb_rects().len());
            for ((ra, ida), (rb, idb)) in cached_view
                .thumb_rects()
                .iter()
                .zip(uncached_view.thumb_rects().iter())
            {
                assert_rect_eq(*ra, *rb);
                assert_eq!(ida, idb);
                let cx = ra.x + ra.width * 0.5;
                let cy = ra.y + ra.height * 0.5;
                assert_eq!(cached_view.hit_test(cx, cy), uncached_view.hit_test(cx, cy));
            }
        }

        // Changing card metadata invalidates the cached base layout.
        cards[0].title = "Alacritty — updated".to_string();
        cached_view.layout(&config, 2, &cards, card_width, phys_w, phys_h, scale, &mut text_cached);
        assert_eq!(cached_view.layout_recompute_count, 2);
    }

    #[test]
    fn preview_view_renders_x11_badge_only_for_xwayland_cards() {
        let config = ShellConfig::default();
        let card_width = 248_u32;
        let wayland_card = PreviewCardData {
            window_id: 1,
            title: "Very long Xwayland application window title that should truncate cleanly"
                .into(),
            app_id: "app".to_string(),
            foreign_toplevel_id: Some("tl-1".to_string()),
            focused: false,
            aspect_ratio: None,
            xwayland: false,
        };
        let mut xwayland_card = wayland_card.clone();
        xwayland_card.xwayland = true;

        let cards_wl = [wayland_card];
        let cards_xw = [xwayland_card];
        let (log_w, log_h) = WorkspacePreviewView::preferred_size_for_cards(&cards_wl, card_width);
        let phys_w = log_w as f32;
        let phys_h = log_h as f32;

        let mut text = TextEngine::new();
        let mut view = WorkspacePreviewView::new();
        view.layout(&config, 1, &cards_wl, card_width, phys_w, phys_h, 1.0, &mut text);
        let badge_fill = fade_rgba(config.theme.accent, 0.35);
        assert!(!view.last_layout().draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. } if style.fill == badge_fill
        )));
        let wl_ops_count = view.last_layout().draw_ops.len();

        // Toggling xwayland invalidates the cache and adds the X11 badge RoundedRect + Text.
        view.layout(&config, 1, &cards_xw, card_width, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 2);
        assert_eq!(view.last_layout().draw_ops.len(), wl_ops_count + 2);

        let badge_rect = view
            .last_layout()
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style }
                    if style.fill == badge_fill
                        && style.border_color == config.theme.accent
                        && (style.radius - 4.0).abs() < 1e-3 =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("X11 badge RoundedRect");

        let expected_x11 = text.shape_line("X11", &config.theme.font, 9.5, true, None);
        assert!(view.last_layout().draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::Text { shaped, color, .. }
                if *color == config.theme.secondary_text
                    && (shaped.width - expected_x11.width).abs() < 1e-3
        )));

        // Truncated card title ends strictly before the X11 badge, and badge fits within the card.
        let title_op = view
            .last_layout()
            .draw_ops
            .iter()
            .rev()
            .find_map(|op| match op {
                DrawOp::Text { x, shaped, color, .. } if *color == config.theme.secondary_text => {
                    Some((*x, shaped.width))
                }
                _ => None,
            });
        assert!(title_op.is_some());
        let card_right = OUTER_PAD_LOGICAL as f32 + card_width as f32;
        assert!(
            badge_rect.x + badge_rect.width <= card_right + 0.5,
            "badge overflows card: {badge_rect:?} vs card_right {card_right}"
        );
        // Find the footer title text specifically (to the right of the X11 badge).
        let title_text = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { x, shaped, color, .. }
                    if *color == config.theme.secondary_text
                        && (shaped.width - expected_x11.width).abs() > 1e-3 =>
                {
                    Some((*x, shaped.width))
                }
                _ => None,
            })
            .last()
            .expect("card title Text");
        assert!(
            badge_rect.x + badge_rect.width <= title_text.0 + 0.5,
            "X11 badge overlaps title: badge={badge_rect:?}, title=({}, w={})",
            title_text.0,
            title_text.1
        );
    }

    #[test]
    fn preview_hybrid_sizing_shrinks_wide_and_tall_cards_and_clamps_extreme_slivers() {
        assert_eq!(card_thumb_size_logical(Some(2.8), 248), (400, 143));
        assert_eq!(card_thumb_size_logical(Some(0.45), 248), (90, 200));
        assert_eq!(card_thumb_size_logical(Some(0.2), 248), (90, 200));
        assert_eq!(card_thumb_size_logical(Some(5.0), 248), (400, 133));

        let cards = vec![
            PreviewCardData {
                window_id: 1,
                title: "Wide".to_string(),
                app_id: "term".to_string(),
                foreign_toplevel_id: Some("tl-wide".to_string()),
                focused: true,
                aspect_ratio: Some(2.8),
                xwayland: false,
            },
            PreviewCardData {
                window_id: 2,
                title: "Tall".to_string(),
                app_id: "term".to_string(),
                foreign_toplevel_id: Some("tl-tall".to_string()),
                focused: false,
                aspect_ratio: Some(0.45),
                xwayland: false,
            },
        ];

        let (log_w, log_h) = WorkspacePreviewView::preferred_size_for_cards(&cards, 248);
        assert_eq!(log_w, OUTER_PAD_LOGICAL * 2 + 400 + 90 + CARD_GAP_LOGICAL);

        let mut text = TextEngine::new();
        let mut view = WorkspacePreviewView::new();
        let config = ShellConfig::default();
        view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);

        assert_eq!(view.thumb_rects().len(), 2);
        let r_wide = view.thumb_rects()[0].0;
        let r_tall = view.thumb_rects()[1].0;
        assert!((r_wide.width - 400.0).abs() < 0.5);
        assert!((r_wide.height - 143.0).abs() < 0.5);
        assert!((r_tall.width - 90.0).abs() < 0.5);
        assert!((r_tall.height - 200.0).abs() < 0.5);

        // Wide thumbnail is vertically centered inside the 200 px slot so footers stay aligned.
        let expected_y_offset = (200.0 - 143.0) * 0.5;
        assert!((r_wide.y - (r_tall.y + expected_y_offset)).abs() <= 0.5);
        assert_eq!(cover_uv_rect(r_wide, 400, 143), [0.0, 0.0, 1.0, 1.0]);
        let uv_28 = cover_uv_rect(r_wide, 2800, 1000);
        assert!(uv_28[0] < 0.002 && uv_28[2] > 0.996);
        assert_eq!(cover_uv_rect(r_tall, 450, 1000), [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn preview_hover_animations_follow_switcher_animation_modes_and_settle() {
        let cards = sample_cards();
        let (log_w, log_h) = WorkspacePreviewView::preferred_size_for_cards(&cards, 248);
        let mut text = TextEngine::new();
        let mut config = ShellConfig::default();

        for mode in [SwitcherAnimation::Lift, SwitcherAnimation::Glide, SwitcherAnimation::Both] {
            config.switcher.animation = mode;
            let mut view = WorkspacePreviewView::new();
            view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);

            let r0 = view.thumb_rects()[0].0;
            let r1 = view.thumb_rects()[1].0;
            let t0 = Instant::now();

            assert!(view.set_hovered(r0.x + r0.width * 0.5, r0.y + r0.height * 0.5, t0));
            assert!(view.has_active_animations());
            // Re-hovering the same card is a no-op.
            assert!(!view.set_hovered(r0.x + r0.width * 0.5, r0.y + r0.height * 0.5, t0));

            // Advance midway and then settle.
            assert!(view.step_animations(t0 + Duration::from_millis(60)));
            view.step_animations(t0 + Duration::from_millis(400));
            assert!(!view.has_active_animations());

            let anim_r0 = preview_animated_thumb_rect(r0, 1.0, mode, 1.0);
            match mode {
                SwitcherAnimation::Lift => {
                    assert!(anim_r0.y < r0.y - 5.0);
                    assert!(anim_r0.width > r0.width);
                }
                SwitcherAnimation::Glide => {
                    assert_rect_eq(anim_r0, r0);
                    assert!(view.ring_initialized);
                    assert!((view.ring_x.value() - r0.x).abs() < 0.5);
                }
                SwitcherAnimation::Both => {
                    assert!(anim_r0.y < r0.y - 4.0);
                    assert!(view.ring_initialized);
                }
            }

            // Move hover to card 1: triggers animation (glide ring + lift transfer).
            let t1 = t0 + Duration::from_millis(500);
            assert!(view.set_hovered(r1.x + r1.width * 0.5, r1.y + r1.height * 0.5, t1));
            assert!(view.has_active_animations());
            view.step_animations(t1 + Duration::from_millis(400));
            assert!(!view.has_active_animations());

            // Clear hover: fades back to rest and resets ring_initialized.
            let t2 = t1 + Duration::from_millis(500);
            assert!(view.clear_hover(t2));
            assert!(view.has_active_animations());
            view.step_animations(t2 + Duration::from_millis(400));
            assert!(!view.has_active_animations());
            assert!(!view.ring_initialized);
        }
    }

    #[test]
    fn preview_layout_cache_invalidates_on_atlas_generation_change() {
        let cards = sample_cards();
        let (log_w, log_h) = WorkspacePreviewView::preferred_size_for_cards(&cards, 248);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut view = WorkspacePreviewView::new();

        view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 1);

        view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 1);

        text.atlas_mut().reset_for_test();

        view.layout(&config, 1, &cards, 248, log_w as f32, log_h as f32, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 2);
    }
}
