use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    tray::MenuItem,
    ui::{
        anim::MotionFloat,
        layout::{
            compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
            UiNode,
        },
    },
};

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);

/// Transparent outer padding (logical px) reserved around the menu card for its drop shadow.
pub const TRAY_MENU_SHADOW_PAD_LOGICAL: u32 = 14;

const MENU_PAD_LOGICAL: u32 = 6;
const HEADER_HEIGHT_LOGICAL: u32 = 30;
const ROW_HEIGHT_LOGICAL: u32 = 30;
const ROW_GAP_LOGICAL: u32 = 2;
const SEP_HEIGHT_LOGICAL: u32 = 11;
const ROW_PAD_X_LOGICAL: u32 = 9;
const LEADING_SLOT_LOGICAL: u32 = 16;
const LEADING_GAP_LOGICAL: u32 = 9;
const CHEVRON_SLOT_LOGICAL: u32 = 14;
const INDENT_LOGICAL: u32 = 16;
const MIN_MENU_WIDTH_LOGICAL: u32 = 196;
const MAX_MENU_WIDTH_LOGICAL: u32 = 360;
const ICON_SENTINEL_BASE: u64 = u64::MAX - 10_000;
const HEADER_ICON_SENTINEL: HitId = HitId(ICON_SENTINEL_BASE);
const BODY_SENTINEL: HitId = HitId(ICON_SENTINEL_BASE - 9_999);

/// Rendering mode for [`TrayMenuView`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TrayMenuMode {
    /// Legacy inline-indented submenu flattening (default during M2–M3).
    #[default]
    Flat,
    /// Single-level menu showing trailing `▸` chevrons on submenu rows (used with cascading flyouts).
    SingleLevel,
}

/// Optional compact app header rendered at the top of the root tray menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrayMenuHeader {
    pub title: String,
    pub has_icon: bool,
}

/// Source descriptor for a 16px icon slot extracted during [`TrayMenuView::layout`].
#[derive(Clone, Debug, PartialEq)]
pub enum TrayMenuIconSource {
    Header,
    IconName(String),
    IconData(Arc<[u8]>),
}

/// Physical pixel rectangle and source for a menu icon to blit after painting `taffy` layout.
#[derive(Clone, Debug)]
pub struct TrayMenuIconSlot {
    pub rect: RectF,
    pub source: TrayMenuIconSource,
}

/// Interactive action produced when clicking or hovering an enabled item in [`TrayMenuView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayMenuAction {
    ClickItem(i32),
    OpenSubmenu(i32),
}

impl TrayMenuAction {
    /// Return the underlying DBusMenu item ID for either action variant.
    pub fn item_id(self) -> i32 {
        match self {
            Self::ClickItem(id) | Self::OpenSubmenu(id) => id,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct TrayMenuLayoutCacheKey {
    theme: ThemeConfig,
    items: Vec<MenuItem>,
    mode: TrayMenuMode,
    header: Option<TrayMenuHeader>,
    hovered: Option<i32>,
    active_submenu: Option<i32>,
    max_height_logical: Option<u32>,
    scroll_y_bits: u32,
    phys_w_bits: u32,
    phys_h_bits: u32,
    scale_bits: u32,
    atlas_generation: u64,
}

/// Themed right-click `com.canonical.dbusmenu` popup view backed by `taffy`.
#[derive(Debug)]
pub struct TrayMenuView {
    opened: bool,
    open_anim: MotionFloat,
    mode: TrayMenuMode,
    header: Option<TrayMenuHeader>,
    hovered: Option<i32>,
    active_submenu: Option<i32>,
    max_height_logical: Option<u32>,
    scroll_y: f32,
    max_scroll: f32,
    pending_scroll_to_selected: Option<i32>,
    last_scale: f32,
    last_layout: LayoutOutput,
    body_rect_phys: Option<RectF>,
    body_layout: LayoutOutput,
    body_hit_actions: HashMap<HitId, TrayMenuAction>,
    icon_slots: Vec<TrayMenuIconSlot>,
    scrollbar_rect_phys: Option<RectF>,
    cache_key: Option<TrayMenuLayoutCacheKey>,
    base_layout: LayoutOutput,
    base_card_rect_phys: RectF,
    base_body_rect_phys: Option<RectF>,
    base_body_layout: LayoutOutput,
    base_body_hit_actions: HashMap<HitId, TrayMenuAction>,
    base_row_rects_phys: HashMap<i32, RectF>,
    base_header_icon_slot: Option<TrayMenuIconSlot>,
    base_body_icon_slots: Vec<TrayMenuIconSlot>,
    base_scrollbar_rect_phys: Option<RectF>,
    #[cfg(test)]
    layout_recompute_count: usize,
}

impl Default for TrayMenuView {
    fn default() -> Self {
        Self::new()
    }
}

struct FlattenedRow<'a> {
    item: &'a MenuItem,
    depth: usize,
}

impl TrayMenuView {
    /// Create a new unhovered [`TrayMenuView`].
    pub fn new() -> Self {
        Self {
            opened: false,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            mode: TrayMenuMode::Flat,
            header: None,
            hovered: None,
            active_submenu: None,
            max_height_logical: None,
            scroll_y: 0.0,
            max_scroll: 0.0,
            pending_scroll_to_selected: None,
            last_scale: 1.0,
            last_layout: LayoutOutput::default(),
            body_rect_phys: None,
            body_layout: LayoutOutput::default(),
            body_hit_actions: HashMap::new(),
            icon_slots: Vec::new(),
            scrollbar_rect_phys: None,
            cache_key: None,
            base_layout: LayoutOutput::default(),
            base_card_rect_phys: RectF { x: 0.0, y: 0.0, width: 0.0, height: 0.0 },
            base_body_rect_phys: None,
            base_body_layout: LayoutOutput::default(),
            base_body_hit_actions: HashMap::new(),
            base_row_rects_phys: HashMap::new(),
            base_header_icon_slot: None,
            base_body_icon_slots: Vec::new(),
            base_scrollbar_rect_phys: None,
            #[cfg(test)]
            layout_recompute_count: 0,
        }
    }

    /// Start opening or closing the popup with `style`, smoothly reversing if already in flight.
    pub fn set_open(&mut self, open: bool, style: AnimationStyle, now: Instant) {
        self.open_anim.set_style(style);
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

    /// Advance open/close animation to `now`, returning `true` if the value changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        self.open_anim.step(now)
    }

    /// Whether the open/close animation is currently active.
    pub fn has_active_animations(&self) -> bool {
        self.open_anim.is_active()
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

    /// Set the menu rendering mode, returning `true` if it changed.
    pub fn set_mode(&mut self, mode: TrayMenuMode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        true
    }

    /// Return the current menu rendering mode.
    pub fn mode(&self) -> TrayMenuMode {
        self.mode
    }

    /// Set the optional compact app header, returning `true` if it changed.
    pub fn set_header(&mut self, header: Option<TrayMenuHeader>) -> bool {
        if self.header == header {
            return false;
        }
        self.header = header;
        true
    }

    /// Return the currently hovered DBusMenu item ID, if any.
    pub fn hovered(&self) -> Option<i32> {
        self.hovered
    }

    /// Update the hovered DBusMenu item ID, returning `true` if the hovered item changed.
    pub fn set_hovered(&mut self, id: Option<i32>) -> bool {
        if self.hovered == id {
            return false;
        }
        self.hovered = id;
        true
    }

    /// Highlight the parent submenu item whose flyout is currently open, returning `true` on change.
    pub fn set_active_submenu(&mut self, id: Option<i32>) -> bool {
        if self.active_submenu == id {
            return false;
        }
        self.active_submenu = id;
        true
    }

    /// Return extracted physical icon slot rectangles and sources for the latest frame.
    pub fn icon_slots(&self) -> &[TrayMenuIconSlot] {
        &self.icon_slots
    }

    /// Set optional maximum logical card height (excluding shadow padding). Clamps `scroll_y`.
    pub fn set_max_height(&mut self, max_height_logical: Option<u32>) -> bool {
        if self.max_height_logical == max_height_logical {
            return false;
        }
        self.max_height_logical = max_height_logical;
        if max_height_logical.is_none() {
            self.max_scroll = 0.0;
        }
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);
        true
    }

    /// Scroll vertically by `delta_logical` (positive = scroll down), clamped to `0..=max_scroll`.
    pub fn scroll_by(&mut self, delta_logical: f32) -> bool {
        if !delta_logical.is_finite() || self.max_scroll <= 0.0 {
            return false;
        }
        let next = (self.scroll_y + delta_logical).clamp(0.0, self.max_scroll);
        if (next - self.scroll_y).abs() <= 0.01 {
            return false;
        }
        self.scroll_y = next;
        true
    }

    /// Whether the current menu content overflows its viewport and can scroll.
    pub fn is_scrollable(&self) -> bool {
        self.max_scroll > 0.0
    }

    /// Move keyboard/hover selection by `delta` (+1 down, -1 up), skipping separators and
    /// disabled items, wrapping at ends, and queuing auto-scroll into view on next `layout`.
    /// When nothing is currently selected (or the selected ID is no longer present),
    /// `delta > 0` selects the first enabled item, `delta < 0` selects the last enabled item,
    /// and `delta == 0` is a no-op.
    pub fn move_selection(&mut self, items: &[MenuItem], delta: isize) -> Option<i32> {
        let rows = collect_normalized_rows(items, self.mode);
        let selectable: Vec<i32> = rows
            .into_iter()
            .filter(|r| !r.item.is_separator && r.item.enabled)
            .map(|r| r.item.id)
            .collect();

        if delta == 0 {
            return self.hovered.filter(|id| selectable.contains(id));
        }
        if selectable.is_empty() {
            self.hovered = None;
            self.pending_scroll_to_selected = None;
            return None;
        }

        let len = selectable.len() as isize;
        let next_idx = match self
            .hovered
            .and_then(|id| selectable.iter().position(|&x| x == id))
        {
            Some(cur_idx) => (cur_idx as isize + delta).rem_euclid(len) as usize,
            None if delta > 0 => 0,
            None => selectable.len() - 1,
        };
        let next_id = selectable[next_idx];
        self.hovered = Some(next_id);
        self.pending_scroll_to_selected = Some(next_id);
        Some(next_id)
    }

    /// Currently highlighted item ID (from hover or keyboard navigation).
    pub fn focused_item_id(&self) -> Option<i32> {
        self.hovered
    }

    /// Visual card bounds in logical pixels (inside the surface, excluding shadow padding).
    /// Used by `tema-shell` for `set_input_region`.
    pub fn card_rect_logical(&self) -> RectF {
        let s = self.last_scale.max(0.5);
        RectF {
            x: self.base_card_rect_phys.x / s,
            y: self.base_card_rect_phys.y / s,
            width: self.base_card_rect_phys.width / s,
            height: self.base_card_rect_phys.height / s,
        }
    }

    /// Logical rect of item `id` relative to the visual card's top-left corner (accounting for
    /// `scroll_y`), or `None` if `id` is not laid out or currently scrolled out of view.
    /// Used by `tema-shell` to anchor cascading flyout submenus.
    pub fn row_rect_logical(&self, id: i32) -> Option<RectF> {
        let s = self.last_scale.max(0.5);
        let r = *self.base_row_rects_phys.get(&id)?;
        let clip = self.base_body_rect_phys?;
        if r.y + r.height <= clip.y || r.y >= clip.y + clip.height {
            return None;
        }
        let card = self.base_card_rect_phys;
        Some(RectF {
            x: (r.x - card.x) / s,
            y: (r.y - card.y) / s,
            width: r.width / s,
            height: r.height / s,
        })
    }

    /// Access the most recently computed scrollable body [`LayoutOutput`].
    pub fn body_layout(&self) -> &LayoutOutput {
        &self.body_layout
    }

    /// Physical pixel rectangle of the scrollable body viewport for the latest frame.
    pub fn body_rect_phys(&self) -> Option<RectF> {
        self.body_rect_phys
    }

    /// Compute logical popup `(width, height)` (including outer shadow padding) for `items`.
    pub fn preferred_size(items: &[MenuItem]) -> (u32, u32) {
        Self::preferred_size_with_options(items, TrayMenuMode::Flat, None, None)
    }

    /// Compute logical popup `(width, height)` (including outer shadow padding) with mode,
    /// optional header, and optional max card height clamping.
    pub fn preferred_size_with_options(
        items: &[MenuItem],
        mode: TrayMenuMode,
        header: Option<&TrayMenuHeader>,
        max_height_logical: Option<u32>,
    ) -> (u32, u32) {
        let rows = collect_normalized_rows(items, mode);
        let has_leading_slot = rows_have_leading_slot(&rows);
        let leading_w =
            if has_leading_slot { LEADING_SLOT_LOGICAL + LEADING_GAP_LOGICAL } else { 0 };

        let mut max_card_w = MIN_MENU_WIDTH_LOGICAL;
        if let Some(h) = header {
            let header_leading =
                if h.has_icon { LEADING_SLOT_LOGICAL + LEADING_GAP_LOGICAL } else { 0 };
            let title_w = (h.title.chars().count() as f32 * 7.8).ceil() as u32;
            let header_w =
                MENU_PAD_LOGICAL * 2 + ROW_PAD_X_LOGICAL * 2 + header_leading + title_w + 12;
            max_card_w = max_card_w.max(header_w);
        }

        let mut rows_h = 0u32;
        for row in &rows {
            if row.item.is_separator {
                rows_h += SEP_HEIGHT_LOGICAL;
            } else {
                rows_h += ROW_HEIGHT_LOGICAL;
                let text_w = (row.item.label.chars().count() as f32 * 7.8).ceil() as u32;
                let trailing_w = if mode == TrayMenuMode::SingleLevel && row.item.is_submenu() {
                    CHEVRON_SLOT_LOGICAL + 8
                } else if let Some(sc) = row.item.shortcut.as_deref() {
                    sc.chars().count() as u32 * 7 + 16
                } else {
                    0
                };
                let indent = (row.depth as u32) * INDENT_LOGICAL;
                let row_w = MENU_PAD_LOGICAL * 2
                    + ROW_PAD_X_LOGICAL * 2
                    + indent
                    + leading_w
                    + text_w
                    + trailing_w
                    + 12;
                max_card_w = max_card_w.max(row_w);
            }
        }

        if rows.is_empty() {
            rows_h = ROW_HEIGHT_LOGICAL;
        } else {
            rows_h += (rows.len().saturating_sub(1) as u32) * ROW_GAP_LOGICAL;
        }

        let card_w = max_card_w.clamp(MIN_MENU_WIDTH_LOGICAL, MAX_MENU_WIDTH_LOGICAL);
        let header_h = if header.is_some() {
            HEADER_HEIGHT_LOGICAL + SEP_HEIGHT_LOGICAL + ROW_GAP_LOGICAL * 2
        } else {
            0
        };
        let raw_card_h = MENU_PAD_LOGICAL * 2 + 2 + header_h + rows_h;
        let card_h = match max_height_logical {
            Some(max_h) => raw_card_h.min(max_h.max(MENU_PAD_LOGICAL * 2 + ROW_HEIGHT_LOGICAL + 2)),
            None => raw_card_h,
        };

        (card_w + 2 * TRAY_MENU_SHADOW_PAD_LOGICAL, card_h + 2 * TRAY_MENU_SHADOW_PAD_LOGICAL)
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale`.
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        items: &[MenuItem],
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        let s = scale.max(0.5);
        self.last_scale = s;
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let mut key = TrayMenuLayoutCacheKey {
            theme: config.theme.clone(),
            items: items.to_vec(),
            mode: self.mode,
            header: self.header.clone(),
            hovered: self.hovered,
            active_submenu: self.active_submenu,
            max_height_logical: self.max_height_logical,
            scroll_y_bits: self.scroll_y.to_bits(),
            phys_w_bits: w.to_bits(),
            phys_h_bits: h.to_bits(),
            scale_bits: s.to_bits(),
            atlas_generation: text.atlas().generation(),
        };

        if self.cache_key.as_ref() != Some(&key) || self.pending_scroll_to_selected.is_some() {
            let initial_pending_scroll = self.pending_scroll_to_selected;
            let initial_scroll_y = self.scroll_y;
            for _attempt in 0..4 {
                self.pending_scroll_to_selected = initial_pending_scroll;
                self.scroll_y = initial_scroll_y;
                let gen_before = text.atlas().generation();
                self.base_body_hit_actions.clear();
                self.base_row_rects_phys.clear();
                self.base_header_icon_slot = None;
                self.base_body_icon_slots.clear();
                self.base_body_rect_phys = None;
                self.base_body_layout = LayoutOutput::default();
                self.base_scrollbar_rect_phys = None;
                self.max_scroll = 0.0;

                let shadow_pad = TRAY_MENU_SHADOW_PAD_LOGICAL as f32 * s;
                let pad = MENU_PAD_LOGICAL as f32 * s;
                let gap = ROW_GAP_LOGICAL as f32 * s;
                let border_w = (1.0 * s).max(1.0);
                let theme = &config.theme;

                let rows = collect_normalized_rows(items, self.mode);
                let has_leading_slot = rows_have_leading_slot(&rows);
                let content_w = (w - 2.0 * shadow_pad - 2.0 * (pad + border_w)).max(1.0);

                let avail_card_h = (h - 2.0 * shadow_pad).max(1.0);
                let card_h = match self.max_height_logical {
                    Some(max_h) => {
                        let min_cap = (MENU_PAD_LOGICAL * 2 + ROW_HEIGHT_LOGICAL + 2) as f32 * s;
                        avail_card_h.min((max_h as f32 * s).max(min_cap))
                    }
                    None => avail_card_h,
                };

                let mut header_icon_present = false;
                let mut outer_children = Vec::with_capacity(3);
                if let Some(header) = self.header.as_ref() {
                    header_icon_present = header.has_icon;
                    outer_children.push(build_header_row(theme, header, content_w, s));
                    outer_children.push(build_separator_row(theme, s, border_w));
                }
                outer_children.push(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Column,
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: Some(BODY_SENTINEL),
                    content: UiContent::Container(Vec::new()),
                });

                let card = UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Column,
                        box_sizing: BoxSizing::BorderBox,
                        size: Size {
                            width: Dimension::percent(1.0),
                            height: Dimension::length(card_h),
                        },
                        padding: uniform_padding(pad),
                        border: uniform_padding(border_w),
                        gap: Size {
                            width: LengthPercentage::ZERO,
                            height: LengthPercentage::length(gap),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(RoundedRectStyle {
                        fill: theme.background,
                        radius: 12.0 * s,
                        border_width: border_w,
                        border_color: fade_rgba(theme.muted, 0.24),
                        shadow_radius: 18.0 * s,
                        shadow_offset_y: 6.0 * s,
                        shadow_color: Rgba::new(0, 0, 0, 140),
                    }),
                    hit_id: None,
                    content: UiContent::Container(outer_children),
                };

                let root = UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Column,
                        box_sizing: BoxSizing::BorderBox,
                        size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                        padding: uniform_padding(shadow_pad),
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(vec![card]),
                };

                let mut layout_out = compute_layout(&root, w, h, text);
                self.base_card_rect_phys = layout_out
                    .draw_ops
                    .iter()
                    .find_map(|op| match op {
                        crate::ui::layout::DrawOp::RoundedRect { rect, .. } => Some(*rect),
                        _ => None,
                    })
                    .unwrap_or(RectF { x: 0.0, y: 0.0, width: 0.0, height: 0.0 });

                layout_out.hit_rects.retain(|hr| {
                    if hr.id == HEADER_ICON_SENTINEL {
                        if header_icon_present {
                            self.base_header_icon_slot = Some(TrayMenuIconSlot {
                                rect: hr.rect,
                                source: TrayMenuIconSource::Header,
                            });
                        }
                        false
                    } else if hr.id == BODY_SENTINEL {
                        self.base_body_rect_phys = Some(hr.rect);
                        false
                    } else {
                        true
                    }
                });
                self.base_layout = layout_out;

                if let Some(body_rect) = self.base_body_rect_phys {
                    let mut pending_icon_sentinels: Vec<(HitId, TrayMenuIconSource)> = Vec::new();
                    let mut body_children = Vec::with_capacity(rows.len().max(1));
                    let mut row_hit_ids: Vec<(i32, HitId)> = Vec::new();
                    let mut full_content_h = 0.0_f32;

                    if rows.is_empty() {
                        body_children.push(build_empty_row(theme, s));
                        full_content_h = ROW_HEIGHT_LOGICAL as f32 * s;
                    } else {
                        let mut next_hit_id = 1u64;
                        let mut sentinel_idx = 0u64;
                        let row_count = rows.len();
                        for row in rows {
                            if row.item.is_separator {
                                body_children.push(build_separator_row(theme, s, border_w));
                                full_content_h += SEP_HEIGHT_LOGICAL as f32 * s;
                                continue;
                            }

                            let show_chevron =
                                self.mode == TrayMenuMode::SingleLevel && row.item.is_submenu();
                            let hit_id = if row.item.enabled {
                                let id = HitId(next_hit_id);
                                next_hit_id += 1;
                                let action = if show_chevron {
                                    TrayMenuAction::OpenSubmenu(row.item.id)
                                } else {
                                    TrayMenuAction::ClickItem(row.item.id)
                                };
                                self.base_body_hit_actions.insert(id, action);
                                row_hit_ids.push((row.item.id, id));
                                Some(id)
                            } else {
                                None
                            };

                            let is_highlighted = row.item.enabled
                                && (self.hovered == Some(row.item.id)
                                    || self.active_submenu == Some(row.item.id));
                            let chevron_active =
                                row.item.enabled && self.active_submenu == Some(row.item.id);
                            body_children.push(build_item_row(
                                theme,
                                row.item,
                                row.depth,
                                hit_id,
                                is_highlighted,
                                show_chevron,
                                chevron_active,
                                has_leading_slot,
                                content_w,
                                s,
                                &mut sentinel_idx,
                                &mut pending_icon_sentinels,
                            ));
                            full_content_h += ROW_HEIGHT_LOGICAL as f32 * s;
                        }
                        full_content_h += row_count.saturating_sub(1) as f32 * gap;
                    }

                    let body_node = UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Column,
                            box_sizing: BoxSizing::BorderBox,
                            size: Size {
                                width: Dimension::length(body_rect.width.max(1.0)),
                                height: Dimension::length(full_content_h.max(1.0)),
                            },
                            gap: Size {
                                width: LengthPercentage::ZERO,
                                height: LengthPercentage::length(gap),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(body_children),
                    };

                    let mut body_out = compute_layout(
                        &body_node,
                        body_rect.width.max(1.0),
                        full_content_h.max(1.0),
                        text,
                    );

                    self.max_scroll = ((full_content_h - body_rect.height) / s).max(0.0);
                    self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);

                    if let Some(target_id) = self.pending_scroll_to_selected.take() {
                        if self.max_scroll > 0.0 {
                            if let Some(&(_, hit_id)) =
                                row_hit_ids.iter().find(|&&(id, _)| id == target_id)
                            {
                                if let Some(hr) =
                                    body_out.hit_rects.iter().find(|hr| hr.id == hit_id)
                                {
                                    let row_top = hr.rect.y / s;
                                    let row_bottom = (hr.rect.y + hr.rect.height) / s;
                                    let view_h = body_rect.height / s;
                                    if row_top < self.scroll_y {
                                        self.scroll_y = row_top;
                                    } else if row_bottom > self.scroll_y + view_h {
                                        self.scroll_y = row_bottom - view_h;
                                    }
                                    self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);
                                }
                            }
                        }
                    }
                    key.scroll_y_bits = self.scroll_y.to_bits();

                    body_out.apply_motion_transform(
                        0.0,
                        0.0,
                        body_rect.x,
                        body_rect.y - self.scroll_y * s,
                        1.0,
                        1.0,
                    );

                    let sentinel_map: HashMap<HitId, TrayMenuIconSource> =
                        pending_icon_sentinels.into_iter().collect();
                    body_out.hit_rects.retain(|hr| {
                        if let Some(source) = sentinel_map.get(&hr.id) {
                            self.base_body_icon_slots
                                .push(TrayMenuIconSlot { rect: hr.rect, source: source.clone() });
                            false
                        } else {
                            true
                        }
                    });

                    for hr in &body_out.hit_rects {
                        if let Some(action) = self.base_body_hit_actions.get(&hr.id) {
                            self.base_row_rects_phys.insert(action.item_id(), hr.rect);
                        }
                    }

                    self.base_body_layout = body_out;

                    if self.max_scroll > 0.0 && full_content_h > 0.0 {
                        let sb_pad = 3.0 * s;
                        let track_h = (body_rect.height - 2.0 * sb_pad).max(8.0 * s);
                        let visible_frac = (body_rect.height / full_content_h).clamp(0.0, 1.0);
                        let thumb_h =
                            (track_h * visible_frac).clamp((18.0 * s).min(track_h), track_h);
                        let scroll_frac = (self.scroll_y / self.max_scroll).clamp(0.0, 1.0);
                        let thumb_y = body_rect.y + sb_pad + (track_h - thumb_h) * scroll_frac;
                        let thumb_w = 3.0 * s;
                        let thumb_x = body_rect.x + body_rect.width - thumb_w - 1.5 * s;
                        self.base_scrollbar_rect_phys =
                            Some(RectF { x: thumb_x, y: thumb_y, width: thumb_w, height: thumb_h });
                    }
                } else {
                    self.pending_scroll_to_selected = None;
                    key.scroll_y_bits = self.scroll_y.to_bits();
                }

                if text.atlas().generation() == gen_before {
                    break;
                }
            }

            key.atlas_generation = text.atlas().generation();
            self.cache_key = Some(key);
            #[cfg(test)]
            {
                self.layout_recompute_count += 1;
            }
        }

        self.last_layout = self.base_layout.clone();
        self.body_rect_phys = self.base_body_rect_phys;
        self.body_layout = self.base_body_layout.clone();
        self.body_hit_actions = self.base_body_hit_actions.clone();
        self.scrollbar_rect_phys = self.base_scrollbar_rect_phys;

        let mut header_slot = self.base_header_icon_slot.clone();
        let mut body_slots = self.base_body_icon_slots.clone();

        let p = self.open_anim.value();
        if (p - 1.0).abs() > 1e-4 {
            let dir = match config.bar.position {
                BarPosition::Top => -1.0_f32,
                BarPosition::Bottom => 1.0_f32,
            };
            let offset_y = dir * 12.0 * s * (1.0 - p);
            let anim_scale = (0.95 + 0.05 * p).max(0.0);
            let opacity = p.clamp(0.0, 1.0);
            let cx = w * 0.5;
            let cy = h * 0.5;
            let transform_rect = |r: &mut RectF| {
                r.x = cx + (r.x - cx) * anim_scale;
                r.y = cy + (r.y - cy) * anim_scale + offset_y;
                r.width *= anim_scale;
                r.height *= anim_scale;
            };

            self.last_layout
                .apply_motion_transform(w, h, 0.0, offset_y, anim_scale, opacity);
            self.body_layout
                .apply_motion_transform(w, h, 0.0, offset_y, anim_scale, opacity);
            if let Some(rect) = &mut self.body_rect_phys {
                transform_rect(rect);
            }
            if let Some(sb) = &mut self.scrollbar_rect_phys {
                transform_rect(sb);
            }
            if let Some(slot) = &mut header_slot {
                transform_rect(&mut slot.rect);
            }
            for slot in &mut body_slots {
                transform_rect(&mut slot.rect);
            }
        }

        self.icon_slots.clear();
        if let Some(slot) = header_slot {
            self.icon_slots.push(slot);
        }
        if let Some(clip) = self.body_rect_phys {
            for slot in body_slots {
                if slot.rect.y + slot.rect.height > clip.y && slot.rect.y < clip.y + clip.height {
                    self.icon_slots.push(slot);
                }
            }
        }
    }

    /// Recompute layout and paint all menu nodes to `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        items: &[MenuItem],
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, items, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
        if let Some(clip) = self.body_rect_phys {
            renderer.set_clip(Some(clip));
            self.body_layout.paint(renderer, text);
            if let Some(sb) = self.scrollbar_rect_phys {
                renderer.draw_rounded_rect(
                    sb,
                    rounded_style(
                        fade_rgba(config.theme.muted, 0.35 * self.open_progress()),
                        1.5 * scale.max(0.5),
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    ),
                );
            }
            renderer.set_clip(None);
        }
    }

    /// Hit-test enabled menu items at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<TrayMenuAction> {
        let clip = self.body_rect_phys?;
        let inside = phys_x >= clip.x
            && phys_x < clip.x + clip.width
            && phys_y >= clip.y
            && phys_y < clip.y + clip.height;
        if !inside {
            return None;
        }
        let id = self.body_layout.hit_test(phys_x, phys_y)?;
        self.body_hit_actions.get(&id).copied()
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }
}

fn flatten_visible_items<'a>(items: &'a [MenuItem], depth: usize, out: &mut Vec<FlattenedRow<'a>>) {
    for item in items {
        if !item.visible {
            continue;
        }
        out.push(FlattenedRow { item, depth });
        if !item.is_separator && !item.children.is_empty() {
            flatten_visible_items(&item.children, depth + 1, out);
        }
    }
}

fn collect_normalized_rows<'a>(items: &'a [MenuItem], mode: TrayMenuMode) -> Vec<FlattenedRow<'a>> {
    let mut raw = Vec::new();
    match mode {
        TrayMenuMode::Flat => flatten_visible_items(items, 0, &mut raw),
        TrayMenuMode::SingleLevel => {
            for item in items {
                if item.visible {
                    raw.push(FlattenedRow { item, depth: 0 });
                }
            }
        }
    }

    let mut normalized: Vec<FlattenedRow<'a>> = Vec::with_capacity(raw.len());
    for row in raw {
        if row.item.is_separator {
            if normalized.is_empty() || normalized.last().is_some_and(|prev| prev.item.is_separator)
            {
                continue;
            }
        }
        normalized.push(row);
    }
    while normalized.last().is_some_and(|last| last.item.is_separator) {
        normalized.pop();
    }
    normalized
}

fn rows_have_leading_slot(rows: &[FlattenedRow<'_>]) -> bool {
    rows.iter().any(|r| {
        !r.item.is_separator
            && (r.item.toggle_type.is_some()
                || r.item.icon_name.is_some()
                || r.item.icon_data.is_some())
    })
}

fn is_danger_label(label: &str) -> bool {
    matches!(label.trim().to_ascii_lowercase().as_str(), "quit" | "exit")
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
    label: String,
    theme: &ThemeConfig,
    size_px: f32,
    bold: bool,
    color: Rgba,
    max_width: Option<f32>,
) -> UiNode {
    UiNode {
        style: Style {
            flex_shrink: 0.0,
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
            text: label,
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

fn icon_glyph_node(
    glyph: &str,
    theme: &ThemeConfig,
    size_px: f32,
    bold: bool,
    color: Rgba,
) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.to_string(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

fn build_empty_row(theme: &ThemeConfig, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(ROW_HEIGHT_LOGICAL as f32 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            "No menu items".to_string(),
            theme,
            11.5 * s,
            false,
            theme.muted,
            None,
        )]),
    }
}

fn build_header_row(
    theme: &ThemeConfig,
    header: &TrayMenuHeader,
    content_w: f32,
    s: f32,
) -> UiNode {
    let pad_x = ROW_PAD_X_LOGICAL as f32 * s;
    let slot_px = LEADING_SLOT_LOGICAL as f32 * s;
    let gap_px = LEADING_GAP_LOGICAL as f32 * s;
    let leading_w = if header.has_icon { slot_px + gap_px } else { 0.0 };
    let text_max_w = (content_w - 2.0 * pad_x - leading_w).max(20.0);

    let mut row_children = Vec::with_capacity(2);
    if header.has_icon {
        row_children.push(UiNode {
            style: Style {
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(slot_px),
                    height: Dimension::length(slot_px),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(HEADER_ICON_SENTINEL),
            content: UiContent::Container(Vec::new()),
        });
    }
    row_children.push(text_node(
        header.title.clone(),
        theme,
        12.0 * s,
        true,
        theme.text,
        Some(text_max_w),
    ));

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(HEADER_HEIGHT_LOGICAL as f32 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(gap_px),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(row_children),
    }
}

fn build_separator_row(theme: &ThemeConfig, s: f32, line_h: f32) -> UiNode {
    let line = UiNode {
        style: Style {
            size: Size { width: Dimension::auto(), height: Dimension::length(line_h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.muted, 0.22),
            0.0,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::STRETCH,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(SEP_HEIGHT_LOGICAL as f32 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(6.0 * s),
                right: LengthPercentage::length(6.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![line]),
    }
}

fn build_leading_slot(
    theme: &ThemeConfig,
    item: &MenuItem,
    s: f32,
    sentinel_idx: &mut u64,
    pending_icon_sentinels: &mut Vec<(HitId, TrayMenuIconSource)>,
) -> UiNode {
    let slot_px = LEADING_SLOT_LOGICAL as f32 * s;
    let box_px = 14.0 * s;
    let stroke_w = 1.5 * s;
    let muted_border = fade_rgba(theme.muted, 0.55);

    match item.toggle_type.as_deref() {
        Some("checkmark") => {
            let checked = item.toggle_state == 1;
            let box_style = if checked {
                rounded_style(theme.accent, 4.0 * s, 0.0, Rgba::new(0, 0, 0, 0))
            } else {
                rounded_style(Rgba::new(0, 0, 0, 0), 4.0 * s, stroke_w, muted_border)
            };
            let box_children = if checked {
                vec![icon_glyph_node("✓", theme, 10.0 * s, true, theme.background)]
            } else {
                Vec::new()
            };
            let inner = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::CENTER,
                    align_items: AlignItems::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::length(box_px),
                        height: Dimension::length(box_px),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(box_style),
                hit_id: None,
                content: UiContent::Container(box_children),
            };
            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::CENTER,
                    align_items: AlignItems::CENTER,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(slot_px),
                        height: Dimension::length(slot_px),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![inner]),
            }
        }
        Some("radio") => {
            let selected = item.toggle_state == 1;
            let border_color = if selected { theme.accent } else { muted_border };
            let outer_children = if selected {
                let dot_px = 6.0 * s;
                vec![UiNode {
                    style: Style {
                        size: Size {
                            width: Dimension::length(dot_px),
                            height: Dimension::length(dot_px),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        theme.accent,
                        3.0 * s,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                    )),
                    hit_id: None,
                    content: UiContent::Container(Vec::new()),
                }]
            } else {
                Vec::new()
            };
            let outer = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::CENTER,
                    align_items: AlignItems::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::length(box_px),
                        height: Dimension::length(box_px),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    Rgba::new(0, 0, 0, 0),
                    7.0 * s,
                    stroke_w,
                    border_color,
                )),
                hit_id: None,
                content: UiContent::Container(outer_children),
            };
            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::CENTER,
                    align_items: AlignItems::CENTER,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(slot_px),
                        height: Dimension::length(slot_px),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![outer]),
            }
        }
        _ if item.icon_data.is_some() || item.icon_name.is_some() => {
            let sentinel = HitId(ICON_SENTINEL_BASE - 1 - *sentinel_idx);
            *sentinel_idx += 1;
            let source = if let Some(data) = item.icon_data.as_ref() {
                TrayMenuIconSource::IconData(Arc::clone(data))
            } else {
                TrayMenuIconSource::IconName(item.icon_name.clone().unwrap_or_default())
            };
            pending_icon_sentinels.push((sentinel, source));
            UiNode {
                style: Style {
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(slot_px),
                        height: Dimension::length(slot_px),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: Some(sentinel),
                content: UiContent::Container(Vec::new()),
            }
        }
        _ => UiNode {
            style: Style {
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(slot_px),
                    height: Dimension::length(slot_px),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn build_item_row(
    theme: &ThemeConfig,
    item: &MenuItem,
    depth: usize,
    hit_id: Option<HitId>,
    is_highlighted: bool,
    show_chevron: bool,
    chevron_active: bool,
    has_leading_slot: bool,
    content_w: f32,
    s: f32,
    sentinel_idx: &mut u64,
    pending_icon_sentinels: &mut Vec<(HitId, TrayMenuIconSource)>,
) -> UiNode {
    let pad_left = (ROW_PAD_X_LOGICAL as f32 + depth as f32 * INDENT_LOGICAL as f32) * s;
    let pad_right = ROW_PAD_X_LOGICAL as f32 * s;
    let gap_px = LEADING_GAP_LOGICAL as f32 * s;
    let leading_w = if has_leading_slot { LEADING_SLOT_LOGICAL as f32 * s + gap_px } else { 0.0 };
    let trailing_w = if show_chevron {
        CHEVRON_SLOT_LOGICAL as f32 * s + gap_px
    } else if let Some(sc) = item.shortcut.as_deref() {
        (sc.chars().count() as f32 * 7.0 + 16.0) * s
    } else {
        0.0
    };
    let text_max_w = (content_w - pad_left - pad_right - leading_w - trailing_w).max(20.0);

    let danger = is_danger_label(&item.label);
    let fg = if !item.enabled {
        theme.muted
    } else if is_highlighted && danger {
        Rgba::new(255, 165, 170, 255)
    } else {
        theme.text
    };

    let background = if is_highlighted {
        let fill =
            if danger { Rgba::new(240, 113, 120, 42) } else { fade_rgba(theme.accent, 0.16) };
        UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, 0.0, Rgba::new(0, 0, 0, 0)))
    } else {
        UiBackground::None
    };

    let mut row_children = Vec::with_capacity(3);
    if has_leading_slot {
        row_children.push(build_leading_slot(theme, item, s, sentinel_idx, pending_icon_sentinels));
    }

    row_children.push(UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            item.label.clone(),
            theme,
            12.0 * s,
            false,
            fg,
            Some(text_max_w),
        )]),
    });

    if show_chevron {
        let chevron_color = if chevron_active { theme.accent } else { theme.muted };
        row_children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::FLEX_END,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(CHEVRON_SLOT_LOGICAL as f32 * s),
                    height: Dimension::length(LEADING_SLOT_LOGICAL as f32 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![icon_glyph_node(
                "▸",
                theme,
                12.0 * s,
                false,
                chevron_color,
            )]),
        });
    } else if let Some(sc) = item.shortcut.as_ref() {
        row_children.push(text_node(sc.clone(), theme, 11.0 * s, false, theme.muted, None));
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(ROW_HEIGHT_LOGICAL as f32 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_left),
                right: LengthPercentage::length(pad_right),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::length(4.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(gap_px),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background,
        hit_id,
        content: UiContent::Container(row_children),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp};

    fn make_item(id: i32, label: &str) -> MenuItem {
        MenuItem {
            id,
            label: label.to_string(),
            enabled: true,
            visible: true,
            is_separator: false,
            toggle_type: None,
            toggle_state: -1,
            icon_name: None,
            icon_data: None,
            shortcut: None,
            children_display: None,
            children: Vec::new(),
        }
    }

    fn make_separator(id: i32) -> MenuItem {
        MenuItem {
            id,
            label: String::new(),
            enabled: true,
            visible: true,
            is_separator: true,
            toggle_type: None,
            toggle_state: -1,
            icon_name: None,
            icon_data: None,
            shortcut: None,
            children_display: None,
            children: Vec::new(),
        }
    }

    fn sample_menu() -> Vec<MenuItem> {
        vec![
            MenuItem {
                id: 1,
                label: "Enable Wi-Fi".to_string(),
                enabled: true,
                visible: true,
                is_separator: false,
                toggle_type: Some("checkmark".to_string()),
                toggle_state: 1,
                icon_name: None,
                icon_data: None,
                shortcut: None,
                children_display: None,
                children: vec![MenuItem {
                    id: 2,
                    label: "HomeNet".to_string(),
                    enabled: true,
                    visible: true,
                    is_separator: false,
                    toggle_type: Some("radio".to_string()),
                    toggle_state: 1,
                    icon_name: None,
                    icon_data: None,
                    shortcut: None,
                    children_display: None,
                    children: vec![],
                }],
            },
            make_separator(3),
            MenuItem {
                id: 4,
                label: "Hidden Entry".to_string(),
                enabled: true,
                visible: false,
                is_separator: false,
                toggle_type: None,
                toggle_state: -1,
                icon_name: None,
                icon_data: None,
                shortcut: None,
                children_display: None,
                children: vec![make_item(5, "Hidden Child")],
            },
            MenuItem {
                id: 6,
                label: "Unavailable".to_string(),
                enabled: false,
                visible: true,
                is_separator: false,
                toggle_type: None,
                toggle_state: -1,
                icon_name: None,
                icon_data: None,
                shortcut: None,
                children_display: None,
                children: vec![],
            },
            make_item(7, "Quit"),
        ]
    }

    #[test]
    fn tray_menu_view_layouts_items_skips_hidden_and_hit_tests_enabled_only() {
        let config = ShellConfig::default();
        let items = sample_menu();
        let (w, h) = TrayMenuView::preferred_size(&items);
        assert!(
            w >= MIN_MENU_WIDTH_LOGICAL + 2 * TRAY_MENU_SHADOW_PAD_LOGICAL
                && w <= MAX_MENU_WIDTH_LOGICAL + 2 * TRAY_MENU_SHADOW_PAD_LOGICAL
        );

        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();
        assert!(view.set_hovered(Some(7)));
        assert!(!view.set_hovered(Some(7)));
        assert_eq!(view.hovered(), Some(7));

        view.layout(&config, &items, w as f32, h as f32, 1.0, &mut text);

        // Hidden item + hidden child are skipped; disabled item has no HitId -> 3 clickable items (1, 2, 7).
        assert_eq!(view.body_layout().hit_rects.len(), 3);

        let texts: Vec<(f32, f32, Rgba)> = view
            .body_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { x, y, color, .. } => Some((*x, *y, *color)),
                _ => None,
            })
            .collect();

        // 5 total DrawOp::Text ops: "✓" in checkmark box + 4 item labels.
        assert_eq!(texts.len(), 5);
        let label_texts: Vec<(f32, f32, Rgba)> = texts
            .iter()
            .copied()
            .filter(|(_, _, c)| *c != config.theme.background)
            .collect();
        assert_eq!(label_texts.len(), 4);

        // Submenu child is indented relative to top-level items.
        assert!(label_texts[1].0 > label_texts[0].0);

        // Disabled item uses muted foreground color; hovered "Quit" uses danger text tint.
        assert_eq!(label_texts[2].2, config.theme.muted);
        assert_eq!(label_texts[3].2, Rgba::new(255, 165, 170, 255));

        let rounded: Vec<_> = view
            .body_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { rect, style } => Some((*rect, *style)),
                _ => None,
            })
            .collect();

        // Subtle separator line uses fade_rgba(theme.muted, 0.22).
        let sep_color = fade_rgba(config.theme.muted, 0.22);
        assert!(rounded.iter().any(|(_, s)| s.fill == sep_color));

        // Hovered "Quit" emits soft borderless danger hover fill.
        assert!(rounded
            .iter()
            .any(|(_, s)| s.fill == Rgba::new(240, 113, 120, 42) && s.border_width == 0.0));

        // Checkmark box and radio dot emit real RoundedRect ops using theme.accent.
        assert!(rounded
            .iter()
            .any(|(r, s)| r.width == 14.0 && r.height == 14.0 && s.fill == config.theme.accent));
        assert!(rounded
            .iter()
            .any(|(r, s)| r.width == 6.0 && r.height == 6.0 && s.fill == config.theme.accent));

        // Hit-testing enabled items returns ClickItem(id); disabled item and shadow pad return None.
        let mid_x = w as f32 * 0.5;
        assert_eq!(
            view.hit_test(mid_x, label_texts[0].1 + 4.0),
            Some(TrayMenuAction::ClickItem(1))
        );
        assert_eq!(
            view.hit_test(mid_x, label_texts[1].1 + 4.0),
            Some(TrayMenuAction::ClickItem(2))
        );
        assert_eq!(view.hit_test(mid_x, label_texts[2].1 + 4.0), None);
        assert_eq!(
            view.hit_test(mid_x, label_texts[3].1 + 4.0),
            Some(TrayMenuAction::ClickItem(7))
        );
        assert_eq!(view.hit_test(2.0, 2.0), None);

        // Hovering a normal item emits soft borderless accent hover fill.
        assert!(view.set_hovered(Some(1)));
        view.layout(&config, &items, w as f32, h as f32, 1.0, &mut text);
        let accent_hover = fade_rgba(config.theme.accent, 0.16);
        assert!(view.body_layout().draw_ops.iter().any(|op| {
            matches!(op, DrawOp::RoundedRect { style, .. } if style.fill == accent_hover && style.border_width == 0.0)
        }));
    }

    #[test]
    fn tray_menu_view_open_and_close_animations_in_smooth_and_spring_modes() {
        let mut config = ShellConfig::default();
        let items = sample_menu();
        let (w, h) = TrayMenuView::preferred_size(&items);
        let phys_w = w as f32;
        let phys_h = h as f32;
        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();

        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());

        // Top bar slides downward from negative offset_y; Bottom bar slides upward from positive offset_y.
        config.bar.position = BarPosition::Top;
        view.layout(&config, &items, phys_w, phys_h, 1.0, &mut text);
        let top_root = match view.last_layout().draw_ops.first() {
            Some(DrawOp::RoundedRect { rect, style }) => {
                assert_eq!(style.fill.a, 0);
                *rect
            }
            _ => panic!("expected card RoundedRect"),
        };
        assert!(top_root.y < TRAY_MENU_SHADOW_PAD_LOGICAL as f32);

        config.bar.position = BarPosition::Bottom;
        view.layout(&config, &items, phys_w, phys_h, 1.0, &mut text);
        let bottom_root = match view.last_layout().draw_ops.first() {
            Some(DrawOp::RoundedRect { rect, .. }) => *rect,
            _ => panic!("expected card RoundedRect"),
        };
        assert!(bottom_root.y > top_root.y);

        assert!(view.step_animations(t0 + Duration::from_millis(180)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());

        let t1 = t0 + Duration::from_millis(220);
        view.set_open(false, AnimationStyle::Smooth, t1);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());

        assert!(view.step_animations(t1 + Duration::from_millis(130)));
        assert_eq!(view.open_progress(), 0.0);
        assert!(!view.has_active_animations());
        assert!(view.is_fully_closed());

        // Spring mode: overshoot (> 1.0) still transforms geometry while open_progress clamps to 1.0.
        let t2 = t1 + Duration::from_millis(200);
        view.set_open(false, AnimationStyle::Spring, t2);
        view.set_open(true, AnimationStyle::Spring, t2);
        let mut now = t2;
        let mut saw_overshoot = false;
        for _ in 0..30 {
            now += Duration::from_millis(16);
            view.step_animations(now);
            if view.open_anim.value() > 1.001 {
                saw_overshoot = true;
                assert_eq!(view.open_progress(), 1.0);
                view.layout(&config, &items, phys_w, phys_h, 1.0, &mut text);
                if let Some(DrawOp::RoundedRect { rect, .. }) = view.last_layout().draw_ops.first()
                {
                    assert!(rect.width > phys_w - 2.0 * TRAY_MENU_SHADOW_PAD_LOGICAL as f32);
                }
                break;
            }
        }
        assert!(saw_overshoot, "expected spring open animation to overshoot 1.0");
    }

    #[test]
    fn tray_menu_reuses_cached_base_layout_across_open_animation_frames() {
        let config = ShellConfig::default();
        let items = sample_menu();
        let (w, h) = TrayMenuView::preferred_size(&items);
        let phys_w = w as f32;
        let phys_h = h as f32;
        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();

        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        for dt_ms in [0u64, 45, 90, 180] {
            view.step_animations(t0 + Duration::from_millis(dt_ms));
            view.layout(&config, &items, phys_w, phys_h, 1.0, &mut text);
        }
        assert_eq!(view.layout_recompute_count, 1);

        assert!(view.set_hovered(Some(7)));
        view.layout(&config, &items, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 2);
    }

    #[test]
    fn tray_menu_deduplicates_and_trims_separators() {
        let mut hidden_between = make_item(3, "Hidden");
        hidden_between.visible = false;

        let mut submenu = make_item(5, "Submenu");
        submenu.children = vec![make_item(6, "Child Item")];

        let items = vec![
            make_separator(1),
            make_item(2, "First"),
            make_separator(10),
            hidden_between,
            make_separator(11),
            submenu,
            make_separator(12),
            make_separator(13),
        ];

        let flat = collect_normalized_rows(&items, TrayMenuMode::Flat);
        let flat_ids: Vec<i32> = flat.iter().map(|r| r.item.id).collect();
        assert_eq!(flat_ids, vec![2, 10, 5, 6]);

        let single = collect_normalized_rows(&items, TrayMenuMode::SingleLevel);
        let single_ids: Vec<i32> = single.iter().map(|r| r.item.id).collect();
        assert_eq!(single_ids, vec![2, 10, 5]);

        let config = ShellConfig::default();
        let (w, h) = TrayMenuView::preferred_size_with_options(
            &items,
            TrayMenuMode::SingleLevel,
            None,
            None,
        );
        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();
        assert!(view.set_mode(TrayMenuMode::SingleLevel));
        assert_eq!(view.mode(), TrayMenuMode::SingleLevel);
        view.layout(&config, &items, w as f32, h as f32, 1.0, &mut text);

        let sep_color = fade_rgba(config.theme.muted, 0.22);
        let sep_ops = view
            .body_layout()
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::RoundedRect { style, .. } if style.fill == sep_color))
            .count();
        assert_eq!(sep_ops, 1);
    }

    #[test]
    fn tray_menu_single_level_emits_open_submenu_and_extracts_icon_slots_without_shadowing_hits() {
        let mut item_with_both_icons = make_item(1, "Status");
        item_with_both_icons.icon_name = Some("fallback-icon".to_string());
        item_with_both_icons.icon_data = Some(Arc::from([1u8, 2, 3, 4]));

        let mut item_with_name_and_shortcut = make_item(2, "Preferences");
        item_with_name_and_shortcut.icon_name = Some("preferences-system".to_string());
        item_with_name_and_shortcut.shortcut = Some("Ctrl+P".to_string());

        let mut submenu_item = make_item(3, "More Options");
        submenu_item.children_display = Some("submenu".to_string());

        let plain_item = make_item(4, "About");

        let items =
            vec![item_with_both_icons, item_with_name_and_shortcut, submenu_item, plain_item];

        let header = TrayMenuHeader { title: "My App".to_string(), has_icon: true };
        let config = ShellConfig::default();
        let (w, h) = TrayMenuView::preferred_size_with_options(
            &items,
            TrayMenuMode::SingleLevel,
            Some(&header),
            None,
        );

        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();
        assert!(view.set_mode(TrayMenuMode::SingleLevel));
        assert!(view.set_header(Some(header)));
        assert!(view.set_active_submenu(Some(3)));
        view.layout(&config, &items, w as f32, h as f32, 1.0, &mut text);

        // Sentinels were stripped from both outer and body hit_rects: only the 4 item rows remain in body.
        assert!(view.last_layout().hit_rects.is_empty());
        assert_eq!(view.body_layout().hit_rects.len(), 4);
        assert!(view
            .body_layout()
            .hit_rects
            .iter()
            .all(|hr| hr.id.0 < ICON_SENTINEL_BASE - 10));

        // Icon slots extracted in order: Header, IconData (preferred over IconName), IconName.
        let slots = view.icon_slots();
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0].source, TrayMenuIconSource::Header);
        assert_eq!(slots[1].source, TrayMenuIconSource::IconData(Arc::from([1u8, 2, 3, 4])));
        assert_eq!(slots[2].source, TrayMenuIconSource::IconName("preferences-system".to_string()));

        // Hit-testing directly over the item icon rects hits the underlying item rows (not shadowed).
        let slot1_center = (
            slots[1].rect.x + slots[1].rect.width * 0.5,
            slots[1].rect.y + slots[1].rect.height * 0.5,
        );
        let slot2_center = (
            slots[2].rect.x + slots[2].rect.width * 0.5,
            slots[2].rect.y + slots[2].rect.height * 0.5,
        );
        assert_eq!(
            view.hit_test(slot1_center.0, slot1_center.1),
            Some(TrayMenuAction::ClickItem(1))
        );
        assert_eq!(
            view.hit_test(slot2_center.0, slot2_center.1),
            Some(TrayMenuAction::ClickItem(2))
        );

        // Submenu row emits OpenSubmenu(3) on hit_test and highlights active chevron with theme.accent.
        let submenu_rect = view.body_layout().hit_rects[2].rect;
        assert_eq!(
            view.hit_test(
                submenu_rect.x + submenu_rect.width * 0.5,
                submenu_rect.y + submenu_rect.height * 0.5
            ),
            Some(TrayMenuAction::OpenSubmenu(3))
        );
        assert!(view
            .body_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.accent)));

        // Item label X coordinates align across icon row (1) and plain spacer row (4).
        let text_xs: Vec<f32> = view
            .body_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { x, color, .. } if *color == config.theme.text => Some(*x),
                _ => None,
            })
            .collect();
        // text_xs = [Status, Preferences, More Options, About]
        assert_eq!(text_xs.len(), 4);
        assert!((text_xs[0] - text_xs[3]).abs() < 0.01);

        assert_eq!(TrayMenuAction::ClickItem(7).item_id(), 7);
        assert_eq!(TrayMenuAction::OpenSubmenu(42).item_id(), 42);
    }

    #[test]
    fn tray_menu_scroll_clamps_height_and_clips_hit_tests() {
        let items: Vec<MenuItem> = (1..=30)
            .map(|id| {
                let mut item = make_item(id, &format!("Item {id}"));
                if id == 1 || id == 30 {
                    item.icon_name = Some("emblem-default".to_string());
                }
                item
            })
            .collect();

        let config = ShellConfig::default();
        let (w, h) =
            TrayMenuView::preferred_size_with_options(&items, TrayMenuMode::Flat, None, Some(220));
        assert_eq!(h, 220 + 2 * TRAY_MENU_SHADOW_PAD_LOGICAL);

        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();
        assert!(view.set_max_height(Some(220)));
        assert!(!view.set_max_height(Some(220)));
        view.layout(&config, &items, w as f32, h as f32, 1.0, &mut text);

        assert!(view.is_scrollable());
        assert!(view.scrollbar_rect_phys.is_some());
        assert!(!view.scroll_by(f32::NAN));
        assert!(!view.scroll_by(-10.0));
        // Only the first item's icon is inside the initial viewport; item 30's icon is clipped out.
        assert_eq!(view.icon_slots().len(), 1);

        let first_rect = view.body_layout().hit_rects[0].rect;
        let last_rect = view.body_layout().hit_rects[29].rect;
        assert_eq!(
            view.hit_test(first_rect.x + first_rect.width * 0.5, first_rect.y + 4.0),
            Some(TrayMenuAction::ClickItem(1))
        );
        // Out-of-viewport item 30 and outside-body shadow pad must not hit-test.
        assert_eq!(view.hit_test(last_rect.x + last_rect.width * 0.5, last_rect.y + 4.0), None);
        assert_eq!(view.hit_test(w as f32 * 0.5, 2.0), None);

        // Scroll to the bottom and re-layout.
        assert!(view.scroll_by(10_000.0));
        assert!(!view.scroll_by(10.0));
        view.layout(&config, &items, w as f32, h as f32, 1.0, &mut text);

        let first_after = view.body_layout().hit_rects[0].rect;
        let last_after = view.body_layout().hit_rects[29].rect;
        assert_eq!(
            view.hit_test(first_after.x + first_after.width * 0.5, first_after.y + 4.0),
            None
        );
        assert_eq!(
            view.hit_test(last_after.x + last_after.width * 0.5, last_after.y + 4.0),
            Some(TrayMenuAction::ClickItem(30))
        );
        // Now item 30's icon is in view and item 1's icon is clipped out.
        assert_eq!(view.icon_slots().len(), 1);

        // Clearing max_height resets scroll state on layout.
        assert!(view.set_max_height(None));
        let (full_w, full_h) = TrayMenuView::preferred_size(&items);
        view.layout(&config, &items, full_w as f32, full_h as f32, 1.0, &mut text);
        assert!(!view.is_scrollable());
        assert_eq!(view.icon_slots().len(), 2);
    }

    #[test]
    fn tray_menu_move_selection_skips_disabled_and_separators_and_wraps() {
        let mut disabled = make_item(2, "Disabled");
        disabled.enabled = false;
        let mut hidden = make_item(4, "Hidden");
        hidden.visible = false;
        let mut disabled_tail = make_item(6, "Disabled Tail");
        disabled_tail.enabled = false;

        let items = vec![
            make_separator(10),
            make_item(1, "First"),
            disabled,
            make_separator(11),
            make_item(3, "Middle"),
            hidden,
            make_item(5, "Last"),
            disabled_tail,
            make_separator(12),
        ];

        let mut view = TrayMenuView::new();
        assert_eq!(view.move_selection(&items, 0), None);
        assert_eq!(view.focused_item_id(), None);

        // From None: delta < 0 selects last enabled, delta > 0 selects first enabled.
        assert_eq!(view.move_selection(&items, -1), Some(5));
        assert_eq!(view.focused_item_id(), Some(5));
        assert_eq!(view.move_selection(&items, 0), Some(5));

        let mut fresh = TrayMenuView::new();
        assert_eq!(fresh.move_selection(&items, 1), Some(1));
        assert_eq!(fresh.focused_item_id(), Some(1));
        assert_eq!(fresh.move_selection(&items, 1), Some(3));
        assert_eq!(fresh.move_selection(&items, 1), Some(5));
        // Wrap forward from last enabled -> first enabled.
        assert_eq!(fresh.move_selection(&items, 1), Some(1));
        // Wrap backward from first enabled -> last enabled.
        assert_eq!(fresh.move_selection(&items, -1), Some(5));
        assert_eq!(fresh.move_selection(&items, -1), Some(3));

        // Auto-scroll into view when overflowing.
        let long_items: Vec<MenuItem> = (1..=20)
            .map(|id| make_item(id, &format!("Row {id}")))
            .collect();
        let config = ShellConfig::default();
        let (w, h) = TrayMenuView::preferred_size_with_options(
            &long_items,
            TrayMenuMode::Flat,
            None,
            Some(180),
        );
        let mut text = TextEngine::new();
        let mut scroll_view = TrayMenuView::new();
        scroll_view.set_max_height(Some(180));
        scroll_view.layout(&config, &long_items, w as f32, h as f32, 1.0, &mut text);
        assert!(scroll_view.row_rect_logical(20).is_none());

        assert_eq!(scroll_view.move_selection(&long_items, -1), Some(20));
        scroll_view.layout(&config, &long_items, w as f32, h as f32, 1.0, &mut text);
        assert!(scroll_view.scroll_y > 0.0);
        assert!(scroll_view.row_rect_logical(20).is_some());
        assert!(scroll_view.row_rect_logical(1).is_none());

        assert_eq!(scroll_view.move_selection(&long_items, 1), Some(1));
        scroll_view.layout(&config, &long_items, w as f32, h as f32, 1.0, &mut text);
        assert_eq!(scroll_view.scroll_y, 0.0);
        assert!(scroll_view.row_rect_logical(1).is_some());
    }

    #[test]
    fn tray_menu_reports_card_rect_and_row_rect_logical() {
        let items: Vec<MenuItem> = (1..=15)
            .map(|id| make_item(id, &format!("Entry {id}")))
            .collect();
        let config = ShellConfig::default();
        let (w, h) =
            TrayMenuView::preferred_size_with_options(&items, TrayMenuMode::Flat, None, Some(200));
        let scale = 2.0_f32;
        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();
        view.set_max_height(Some(200));

        // Even mid-animation (p == 0.0), card_rect_logical and row_rect_logical report resting bounds.
        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        view.layout(&config, &items, w as f32 * scale, h as f32 * scale, scale, &mut text);

        let card = view.card_rect_logical();
        assert!((card.x - TRAY_MENU_SHADOW_PAD_LOGICAL as f32).abs() < 0.01);
        assert!((card.y - TRAY_MENU_SHADOW_PAD_LOGICAL as f32).abs() < 0.01);
        assert!((card.width - (w - 2 * TRAY_MENU_SHADOW_PAD_LOGICAL) as f32).abs() < 0.01);
        assert!((card.height - 200.0).abs() < 0.01);

        let row1 = view.row_rect_logical(1).expect("row 1 visible");
        let row2 = view.row_rect_logical(2).expect("row 2 visible");
        assert!((row1.x - (MENU_PAD_LOGICAL as f32 + 1.0)).abs() < 0.01);
        assert!((row1.y - (MENU_PAD_LOGICAL as f32 + 1.0)).abs() < 0.01);
        assert!(
            (row2.y - (row1.y + ROW_HEIGHT_LOGICAL as f32 + ROW_GAP_LOGICAL as f32)).abs() < 0.01
        );
        assert!(view.row_rect_logical(15).is_none());

        assert!(view.scroll_by(40.0));
        view.layout(&config, &items, w as f32 * scale, h as f32 * scale, scale, &mut text);
        let row2_scrolled = view
            .row_rect_logical(2)
            .expect("row 2 still visible after 40px scroll");
        assert!((row2_scrolled.y - (row2.y - 40.0)).abs() < 0.01);
        assert!(view.row_rect_logical(1).is_none());
    }
}
