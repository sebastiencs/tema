use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    emoji::{
        apply_skin_tone, search_emojis, EmojiCategory, EmojiDataset, EmojiEntry, EmojiFilter,
        EmojiFrecencyStore, SkinTone,
    },
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::{
        layout::{
            compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
            UiNode,
        },
        text_input::{TextInput, TextInputEvent},
    },
    wayland::xkb::KeyModifiers,
};

pub const EMOJI_LOGICAL_W: u32 = 460;
pub const EMOJI_LOGICAL_H: u32 = 520;
pub const EMOJI_GRID_COLS: usize = 8;

const MAX_EMOJI_RESULTS: usize = 2048;
const PAGE_ROWS: usize = 3;

const XKB_KEY_TAB: u32 = 0xff09;
const XKB_KEY_RETURN: u32 = 0xff0d;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_LEFT: u32 = 0xff51;
const XKB_KEY_UP: u32 = 0xff52;
const XKB_KEY_RIGHT: u32 = 0xff53;
const XKB_KEY_DOWN: u32 = 0xff54;
const XKB_KEY_PAGE_UP: u32 = 0xff55;
const XKB_KEY_PAGE_DOWN: u32 = 0xff56;
const XKB_KEY_KP_ENTER: u32 = 0xff8d;
const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;

const HIT_BODY_SLOT: HitId = HitId(u64::MAX - 2);
const HIT_SEARCH_BOX: HitId = HitId(u64::MAX - 5);
const HIT_CLEAR_SEARCH: HitId = HitId(u64::MAX - 6);
const BODY_UNBOUNDED_HEIGHT_LOGICAL: f32 = 16384.0;

const GLYPH_SEARCH: &str = "\u{f0349}";
const GLYPH_RECENT: &str = "🕒";
const EMOJI_COLOR_FONT: &str = "Noto Color Emoji";
const COPIED_FEEDBACK_DURATION: Duration = Duration::from_millis(1400);

/// Interactive action emitted by [`EmojiView`] via keyboard or pointer hit-testing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmojiUiAction {
    /// Pick an emoji (dataset index). If `keep_open` is true (Shift+Enter / Shift-click), copy without closing.
    Pick {
        index: usize,
        keep_open: bool,
    },
    SelectFilter(EmojiFilter),
    SelectSkinTone(SkinTone),
    Close,
}

/// Outcome of feeding a key press into [`EmojiView::handle_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmojiKeyOutcome {
    Action(EmojiUiAction),
    Redraw,
    None,
}

/// Interactive Emoji & Symbol Picker popup backed by `taffy`, [`TextInput`], and [`EmojiDataset`].
pub struct EmojiView {
    search: TextInput,
    filter: EmojiFilter,
    skin_tone: SkinTone,
    results: Vec<usize>,
    selected_idx: usize,
    scroll_y: f32,
    max_scroll: f32,
    last_scale: f32,
    hit_map: HashMap<HitId, EmojiUiAction>,
    layout: LayoutOutput,
    body_layout: LayoutOutput,
    body_rect: Option<RectF>,
    cell_hit_ids: Vec<(usize, HitId)>,
    hovered_action: Option<EmojiUiAction>,
    pending_scroll_to_selected: bool,
    scrollbar_drag_grab_y: Option<f32>,
    scrollbar_hovered: bool,
    search_box_rect: Option<RectF>,
    clear_search_rect: Option<RectF>,
    search_hovered: bool,
    clear_search_hovered: bool,
    caret_visible: bool,
    copied_feedback: Option<(usize, Instant)>,
}

impl Default for EmojiView {
    fn default() -> Self {
        Self::new()
    }
}

impl EmojiView {
    /// Create a fresh [`EmojiView`] with empty search, `EmojiFilter::All`, and default skin tone.
    pub fn new() -> Self {
        Self {
            search: TextInput::default(),
            filter: EmojiFilter::All,
            skin_tone: SkinTone::Default,
            results: Vec::with_capacity(256),
            selected_idx: 0,
            scroll_y: 0.0,
            max_scroll: 0.0,
            last_scale: 1.0,
            hit_map: HashMap::new(),
            layout: LayoutOutput::default(),
            body_layout: LayoutOutput::default(),
            body_rect: None,
            cell_hit_ids: Vec::new(),
            hovered_action: None,
            pending_scroll_to_selected: false,
            scrollbar_drag_grab_y: None,
            scrollbar_hovered: false,
            search_box_rect: None,
            clear_search_rect: None,
            search_hovered: false,
            clear_search_hovered: false,
            caret_visible: true,
            copied_feedback: None,
        }
    }

    /// Clear transient search, filter, scroll, and layout state.
    pub fn reset(&mut self) {
        self.search.clear();
        self.filter = EmojiFilter::All;
        self.results.clear();
        self.selected_idx = 0;
        self.scroll_y = 0.0;
        self.max_scroll = 0.0;
        self.hit_map.clear();
        self.layout = LayoutOutput::default();
        self.body_layout = LayoutOutput::default();
        self.body_rect = None;
        self.cell_hit_ids.clear();
        self.hovered_action = None;
        self.pending_scroll_to_selected = false;
        self.scrollbar_drag_grab_y = None;
        self.scrollbar_hovered = false;
        self.search_box_rect = None;
        self.clear_search_rect = None;
        self.search_hovered = false;
        self.clear_search_hovered = false;
        self.caret_visible = true;
        self.copied_feedback = None;
    }

    /// Record that dataset entry `index` was copied at `now` for inline `"Copied ✓"` feedback.
    pub fn mark_copied(&mut self, index: usize, now: Instant) {
        self.copied_feedback = Some((index, now + COPIED_FEEDBACK_DURATION));
    }

    /// Deadline when the active `"Copied ✓"` feedback should clear, if any.
    pub fn copied_feedback_deadline(&self) -> Option<Instant> {
        self.copied_feedback.map(|(_, until)| until)
    }

    /// Clear expired `"Copied ✓"` feedback at `now`, returning `true` if a redraw is needed.
    pub fn clear_expired_copied_feedback(&mut self, now: Instant) -> bool {
        if let Some((_, until)) = self.copied_feedback {
            if now >= until {
                self.copied_feedback = None;
                return true;
            }
        }
        false
    }

    pub fn skin_tone(&self) -> SkinTone {
        self.skin_tone
    }

    pub fn set_skin_tone(&mut self, tone: SkinTone) {
        self.skin_tone = tone;
    }

    pub fn filter(&self) -> EmojiFilter {
        self.filter
    }

    pub fn set_filter(&mut self, filter: EmojiFilter) {
        self.filter = filter;
        self.selected_idx = 0;
        self.scroll_y = 0.0;
        self.pending_scroll_to_selected = false;
    }

    pub fn search_query(&self) -> &str {
        self.search.text()
    }

    pub fn selected_idx(&self) -> usize {
        self.selected_idx
    }

    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    pub fn results(&self) -> &[usize] {
        &self.results
    }

    pub fn last_layout(&self) -> &LayoutOutput {
        &self.layout
    }

    pub fn body_layout(&self) -> &LayoutOutput {
        &self.body_layout
    }

    /// Re-run [`search_emojis`] into the reusable `results` buffer and clamp `selected_idx`.
    pub fn refresh_results(
        &mut self,
        dataset: &EmojiDataset,
        frecency: &EmojiFrecencyStore,
        now_unix_secs: u64,
    ) {
        search_emojis(
            dataset,
            frecency,
            now_unix_secs,
            self.filter,
            self.search.text(),
            MAX_EMOJI_RESULTS,
            &mut self.results,
        );
        self.clamp_selected_idx();
    }

    fn clamp_selected_idx(&mut self) {
        if self.results.is_empty() {
            self.selected_idx = 0;
        } else {
            self.selected_idx = self.selected_idx.min(self.results.len() - 1);
        }
    }

    /// Process a key press with 2D grid navigation, `Tab` filter cycling, and `Shift+Enter` multi-pick.
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        modifiers: KeyModifiers,
        dataset: &EmojiDataset,
        frecency: &EmojiFrecencyStore,
        now_unix_secs: u64,
    ) -> EmojiKeyOutcome {
        self.clamp_selected_idx();

        match keysym {
            XKB_KEY_ESCAPE => EmojiKeyOutcome::Action(EmojiUiAction::Close),
            XKB_KEY_RETURN | XKB_KEY_KP_ENTER => {
                if let Some(&index) = self.results.get(self.selected_idx) {
                    EmojiKeyOutcome::Action(EmojiUiAction::Pick {
                        index,
                        keep_open: modifiers.shift,
                    })
                } else {
                    EmojiKeyOutcome::None
                }
            }
            XKB_KEY_LEFT => self.move_selection_by(-1),
            XKB_KEY_RIGHT => self.move_selection_by(1),
            XKB_KEY_UP => self.move_selection_by(-(EMOJI_GRID_COLS as isize)),
            XKB_KEY_DOWN => self.move_selection_by(EMOJI_GRID_COLS as isize),
            XKB_KEY_PAGE_UP => self.move_selection_by(-((PAGE_ROWS * EMOJI_GRID_COLS) as isize)),
            XKB_KEY_PAGE_DOWN => self.move_selection_by((PAGE_ROWS * EMOJI_GRID_COLS) as isize),
            XKB_KEY_TAB | XKB_KEY_ISO_LEFT_TAB => {
                let backward = keysym == XKB_KEY_ISO_LEFT_TAB || modifiers.shift;
                self.filter = cycle_filter(self.filter, backward);
                self.refresh_results(dataset, frecency, now_unix_secs);
                self.selected_idx = 0;
                self.scroll_y = 0.0;
                self.pending_scroll_to_selected = false;
                EmojiKeyOutcome::Redraw
            }
            _ => match self.search.handle_key(keysym, utf8, modifiers) {
                TextInputEvent::Changed => {
                    self.refresh_results(dataset, frecency, now_unix_secs);
                    self.selected_idx = 0;
                    self.scroll_y = 0.0;
                    self.pending_scroll_to_selected = false;
                    EmojiKeyOutcome::Redraw
                }
                TextInputEvent::CursorMoved => EmojiKeyOutcome::Redraw,
                TextInputEvent::None => EmojiKeyOutcome::None,
            },
        }
    }

    fn move_selection_by(&mut self, delta: isize) -> EmojiKeyOutcome {
        if self.results.is_empty() {
            return EmojiKeyOutcome::None;
        }
        let max_idx = self.results.len() - 1;
        let next = if delta < 0 {
            self.selected_idx.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected_idx
                .saturating_add(delta as usize)
                .min(max_idx)
        };
        if next == self.selected_idx {
            EmojiKeyOutcome::None
        } else {
            self.selected_idx = next;
            self.pending_scroll_to_selected = true;
            EmojiKeyOutcome::Redraw
        }
    }

    /// Scroll the emoji grid by `delta_px` physical pixels, returning `true` if offset changed.
    pub fn scroll_by(&mut self, delta_px: f32) -> bool {
        if !delta_px.is_finite() || self.max_scroll <= 0.0 {
            return false;
        }
        let next = (self.scroll_y + delta_px).clamp(0.0, self.max_scroll);
        if (next - self.scroll_y).abs() <= 0.01 {
            return false;
        }
        self.scroll_y = next;
        true
    }

    /// Set whether the search input caret bar is currently visible (for blink timer ticks).
    pub fn set_caret_visible(&mut self, visible: bool) -> bool {
        if self.caret_visible == visible {
            return false;
        }
        self.caret_visible = visible;
        true
    }

    /// Return `true` if the search input caret bar is currently visible.
    pub fn caret_visible(&self) -> bool {
        self.caret_visible
    }

    /// Clear the active search query, refresh results, and reset scroll/selection state.
    pub fn clear_search(
        &mut self,
        dataset: &EmojiDataset,
        frecency: &EmojiFrecencyStore,
        now_unix_secs: u64,
    ) -> bool {
        if self.search.is_empty() {
            return false;
        }
        self.search.clear();
        self.refresh_results(dataset, frecency, now_unix_secs);
        self.selected_idx = 0;
        self.scroll_y = 0.0;
        self.pending_scroll_to_selected = false;
        self.caret_visible = true;
        self.clear_search_rect = None;
        self.clear_search_hovered = false;
        true
    }

    fn scrollbar_geometry(&self) -> Option<(RectF, RectF, f32, f32)> {
        if self.max_scroll <= 0.0 {
            return None;
        }
        let clip = self.body_rect?;
        let s = self.last_scale.max(0.5);
        let pad = 4.0 * s;
        let track_h = (clip.height - 2.0 * pad).max(12.0 * s);
        let total_h = (clip.height + self.max_scroll).max(1.0);
        let visible_frac = (clip.height / total_h).clamp(0.0, 1.0);
        let thumb_h = (track_h * visible_frac).clamp((20.0 * s).min(track_h), track_h);
        let frac = (self.scroll_y / self.max_scroll).clamp(0.0, 1.0);
        let thumb_y = clip.y + pad + (track_h - thumb_h) * frac;
        let active = self.scrollbar_drag_grab_y.is_some() || self.scrollbar_hovered;
        let thumb_w = if active { 6.0 * s } else { 3.5 * s };
        let thumb_x = clip.x + clip.width - thumb_w - 3.0 * s;
        let hit_w = 12.0 * s;
        let hit_rect = RectF {
            x: clip.x + clip.width - hit_w,
            y: clip.y,
            width: hit_w,
            height: clip.height,
        };
        let thumb_rect = RectF { x: thumb_x, y: thumb_y, width: thumb_w, height: thumb_h };
        Some((hit_rect, thumb_rect, pad, track_h))
    }

    /// Return `true` if physical `(phys_x, phys_y)` falls within the right-edge scrollbar hit strip.
    pub fn is_over_scrollbar(&self, phys_x: f32, phys_y: f32) -> bool {
        self.scrollbar_geometry()
            .is_some_and(|(hit_rect, _, _, _)| rect_contains(hit_rect, phys_x, phys_y))
    }

    /// Return `true` if physical `(phys_x, phys_y)` is over the search input box (excluding the clear button).
    pub fn is_over_search_box(&self, phys_x: f32, phys_y: f32) -> bool {
        self.search_box_rect
            .is_some_and(|r| rect_contains(r, phys_x, phys_y))
            && !self.is_over_clear_search(phys_x, phys_y)
    }

    /// Return `true` if physical `(phys_x, phys_y)` is over the `×` clear-search button.
    pub fn is_over_clear_search(&self, phys_x: f32, phys_y: f32) -> bool {
        self.clear_search_rect
            .is_some_and(|r| rect_contains(r, phys_x, phys_y))
    }

    /// Begin dragging the scrollbar if `(phys_x, phys_y)` hits its right-edge track strip.
    pub fn begin_scrollbar_drag(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let Some((hit_rect, thumb_rect, _, _)) = self.scrollbar_geometry() else {
            return false;
        };
        if !rect_contains(hit_rect, phys_x, phys_y) {
            return false;
        }
        if phys_y >= thumb_rect.y && phys_y <= thumb_rect.y + thumb_rect.height {
            self.scrollbar_drag_grab_y = Some(phys_y - thumb_rect.y);
        } else {
            self.scrollbar_drag_grab_y = Some(thumb_rect.height * 0.5);
            self.drag_scrollbar_to(phys_y);
        }
        true
    }

    /// Update scroll position while dragging the scrollbar thumb.
    pub fn drag_scrollbar_to(&mut self, phys_y: f32) -> bool {
        let Some(grab_y) = self.scrollbar_drag_grab_y else {
            return false;
        };
        let Some((_, thumb_rect, pad, track_h)) = self.scrollbar_geometry() else {
            return false;
        };
        let Some(clip) = self.body_rect else {
            return false;
        };
        let travel = (track_h - thumb_rect.height).max(1.0);
        let track_top = clip.y + pad;
        let frac = ((phys_y - grab_y - track_top) / travel).clamp(0.0, 1.0);
        let prev = self.scroll_y;
        let next = frac * self.max_scroll;
        self.scroll_y = next;
        (next - prev).abs() >= 1e-3
    }

    /// Finish an active scrollbar drag, returning `true` if a drag was active.
    pub fn end_scrollbar_drag(&mut self) -> bool {
        self.scrollbar_drag_grab_y.take().is_some()
    }

    /// Return `true` while the user is actively dragging the scrollbar thumb.
    pub fn is_dragging_scrollbar(&self) -> bool {
        self.scrollbar_drag_grab_y.is_some()
    }

    /// Update pointer hover target at physical `(x, y)`, returning `true` if hovered control changed.
    pub fn set_hover(&mut self, x: f32, y: f32) -> bool {
        let next_action = self.hit_test(x, y, false);
        let next_scrollbar = self.is_over_scrollbar(x, y);
        let next_clear_search = self.is_over_clear_search(x, y);
        let next_search = self.is_over_search_box(x, y);
        let changed = self.hovered_action != next_action
            || self.scrollbar_hovered != next_scrollbar
            || self.clear_search_hovered != next_clear_search
            || self.search_hovered != next_search;
        self.hovered_action = next_action;
        self.scrollbar_hovered = next_scrollbar;
        self.clear_search_hovered = next_clear_search;
        self.search_hovered = next_search;
        changed
    }

    /// Clear pointer hover state, returning `true` if a target was previously hovered.
    pub fn clear_hover(&mut self) -> bool {
        let action_was = self.hovered_action.take().is_some();
        let scrollbar_was = std::mem::replace(&mut self.scrollbar_hovered, false);
        let search_was = std::mem::replace(&mut self.search_hovered, false);
        let clear_was = std::mem::replace(&mut self.clear_search_hovered, false);
        action_was || scrollbar_was || search_was || clear_was
    }

    /// Hit-test interactive targets at physical `(x, y)`.
    pub fn hit_test(&self, x: f32, y: f32, shift_held: bool) -> Option<EmojiUiAction> {
        if self.is_over_scrollbar(x, y) {
            return None;
        }
        let id = self
            .body_rect
            .filter(|clip| rect_contains(*clip, x, y))
            .and_then(|_| self.body_layout.hit_test(x, y))
            .or_else(|| self.layout.hit_test(x, y))?;
        let action = self.hit_map.get(&id).cloned()?;
        Some(match action {
            EmojiUiAction::Pick { index, .. } => {
                EmojiUiAction::Pick { index, keep_open: shift_held }
            }
            other => other,
        })
    }

    /// Compute outer and scrollable grid `taffy` layouts for `(phys_w, phys_h)` at `scale`.
    pub fn layout(
        &mut self,
        text: &mut TextEngine,
        dataset: &EmojiDataset,
        theme: &ThemeConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) {
        self.hit_map.clear();
        self.body_layout = LayoutOutput::default();
        self.body_rect = None;
        self.search_box_rect = None;
        self.clear_search_rect = None;
        self.cell_hit_ids.clear();
        self.max_scroll = 0.0;
        self.clamp_selected_idx();

        let s = scale.max(0.5);
        self.last_scale = s;
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let border_w = (1.0 * s).max(1.0);
        let inner_w = (w - 2.0 * border_w).max(80.0);
        let mut next_hit_id = 1_u64;

        let header = build_header(
            theme,
            &self.search,
            self.skin_tone,
            &self.hovered_action,
            self.search_hovered,
            self.clear_search_hovered,
            self.caret_visible,
            inner_w,
            s,
            border_w,
            &mut next_hit_id,
            &mut self.hit_map,
            text,
        );
        let category_bar = build_category_bar(
            theme,
            self.filter,
            &self.hovered_action,
            s,
            border_w,
            &mut next_hit_id,
            &mut self.hit_map,
        );
        let top_divider = build_divider(theme, s);
        let body_slot = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(HIT_BODY_SLOT),
            content: UiContent::Container(Vec::new()),
        };
        let bottom_divider = build_divider(theme, s);

        let preview_entry = self.preview_entry(dataset);
        let copied_active = self.copied_feedback.is_some();
        let footer =
            build_footer(theme, preview_entry, self.skin_tone, copied_active, inner_w, s, text);

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                border: uniform_rect(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                14.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                header,
                category_bar,
                top_divider,
                body_slot,
                bottom_divider,
                footer,
            ]),
        };

        let gen_before = text.atlas().generation();
        self.layout = compute_layout(&root, w, h, text);
        self.search_box_rect = self
            .layout
            .hit_rects
            .iter()
            .position(|hr| hr.id == HIT_SEARCH_BOX)
            .map(|idx| self.layout.hit_rects.remove(idx).rect);
        self.clear_search_rect = self
            .layout
            .hit_rects
            .iter()
            .position(|hr| hr.id == HIT_CLEAR_SEARCH)
            .map(|idx| self.layout.hit_rects.remove(idx).rect);
        let extracted_body_rect = self
            .layout
            .hit_rects
            .iter()
            .position(|hr| hr.id == HIT_BODY_SLOT)
            .map(|idx| self.layout.hit_rects.remove(idx).rect);

        if let Some(rect) = extracted_body_rect {
            let pad_x = 14.0 * s;
            let pad_y = 8.0 * s;
            let scrollbar_reserve = 8.0 * s;
            let pad_right = pad_x + scrollbar_reserve;
            let cell_h = 44.0 * s;
            let row_gap = 4.0 * s;
            let row_pitch = cell_h + row_gap;

            let total_rows = self.results.len().div_ceil(EMOJI_GRID_COLS);
            let content_bottom = if self.results.is_empty() {
                rect.height
            } else {
                2.0 * pad_y
                    + (total_rows as f32) * cell_h
                    + (total_rows.saturating_sub(1) as f32) * row_gap
            };
            self.max_scroll = (content_bottom - rect.height).max(0.0);

            if self.pending_scroll_to_selected {
                self.pending_scroll_to_selected = false;
                if !self.results.is_empty() {
                    let sel_row = self.selected_idx / EMOJI_GRID_COLS;
                    let row_top = pad_y + (sel_row as f32) * row_pitch;
                    let row_bottom = row_top + cell_h;
                    let top_edge = (row_top - pad_y).max(0.0);
                    let bottom_edge = row_bottom + pad_y;
                    if top_edge < self.scroll_y {
                        self.scroll_y = top_edge;
                    } else if bottom_edge > self.scroll_y + rect.height {
                        self.scroll_y = (bottom_edge - rect.height).max(0.0);
                    }
                }
            }

            self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);

            let (first_row, last_row) = if self.results.is_empty() {
                (0, 0)
            } else {
                let first = (((self.scroll_y - pad_y).max(0.0) / row_pitch).floor() as usize)
                    .saturating_sub(1)
                    .min(total_rows);
                let last = ((((self.scroll_y + rect.height - pad_y).max(0.0)) / row_pitch).ceil()
                    as usize
                    + 1)
                .min(total_rows);
                (first, last.max(first))
            };

            let body = if self.results.is_empty() {
                build_empty_state(theme, self.filter, !self.search.is_empty(), rect.height, s)
            } else {
                build_emoji_grid(
                    theme,
                    dataset,
                    &self.results,
                    first_row,
                    last_row,
                    self.selected_idx,
                    self.copied_feedback.map(|(idx, _)| idx),
                    self.skin_tone,
                    &self.hovered_action,
                    pad_x,
                    pad_y,
                    pad_right,
                    s,
                    border_w,
                    &mut next_hit_id,
                    &mut self.hit_map,
                    &mut self.cell_hit_ids,
                )
            };

            let mut body_out =
                compute_layout(&body, rect.width.max(1.0), BODY_UNBOUNDED_HEIGHT_LOGICAL * s, text);

            // If rasterizing visible emojis caused the glyph atlas to reset mid-frame,
            // re-shape chrome and visible body once against the fresh atlas so no quad
            // references stale UVs.
            if text.atlas().generation() != gen_before {
                self.layout = compute_layout(&root, w, h, text);
                self.search_box_rect = self
                    .layout
                    .hit_rects
                    .iter()
                    .position(|hr| hr.id == HIT_SEARCH_BOX)
                    .map(|idx| self.layout.hit_rects.remove(idx).rect);
                self.clear_search_rect = self
                    .layout
                    .hit_rects
                    .iter()
                    .position(|hr| hr.id == HIT_CLEAR_SEARCH)
                    .map(|idx| self.layout.hit_rects.remove(idx).rect);
                if let Some(idx) = self
                    .layout
                    .hit_rects
                    .iter()
                    .position(|hr| hr.id == HIT_BODY_SLOT)
                {
                    self.layout.hit_rects.remove(idx);
                }
                body_out = compute_layout(
                    &body,
                    rect.width.max(1.0),
                    BODY_UNBOUNDED_HEIGHT_LOGICAL * s,
                    text,
                );
            }

            let dy = rect.y - self.scroll_y + (first_row as f32) * row_pitch;
            body_out.apply_motion_transform(0.0, 0.0, rect.x, dy, 1.0, 1.0);

            self.body_layout = body_out;
            self.body_rect = Some(rect);
        }

        if self.max_scroll <= 0.0 {
            self.scrollbar_drag_grab_y = None;
            self.scrollbar_hovered = false;
        }
    }

    fn preview_entry(&self, dataset: &EmojiDataset) -> Option<EmojiEntry> {
        let idx = match &self.hovered_action {
            Some(EmojiUiAction::Pick { index, .. }) => Some(*index),
            _ => self.results.get(self.selected_idx).copied(),
        }?;
        dataset.get(idx)
    }

    /// Recompute layout and paint the popup, clipping the grid and drawing the scrollbar thumb.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        dataset: &EmojiDataset,
        theme: &ThemeConfig,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        self.layout(text, dataset, theme, phys_w as f32, phys_h as f32, scale);
        self.layout.paint(renderer, text);

        let Some(clip) = self.body_rect else {
            return;
        };

        renderer.set_clip(Some(clip));
        self.body_layout.paint(renderer, text);

        if let Some((_, thumb_rect, _, _)) = self.scrollbar_geometry() {
            let thumb_color = if self.scrollbar_drag_grab_y.is_some() {
                theme.highlight
            } else if self.scrollbar_hovered {
                fade_rgba(theme.highlight, 0.9)
            } else {
                fade_rgba(theme.highlight, 0.65)
            };
            renderer.draw_rounded_rect(
                thumb_rect,
                rounded_style(thumb_color, thumb_rect.width * 0.5, 0.0, Rgba::new(0, 0, 0, 0)),
            );
        }

        renderer.set_clip(None);
    }
}

fn filter_list() -> [EmojiFilter; 12] {
    [
        EmojiFilter::All,
        EmojiFilter::Recent,
        EmojiFilter::Category(EmojiCategory::Smileys),
        EmojiFilter::Category(EmojiCategory::People),
        EmojiFilter::Category(EmojiCategory::Animals),
        EmojiFilter::Category(EmojiCategory::Food),
        EmojiFilter::Category(EmojiCategory::Travel),
        EmojiFilter::Category(EmojiCategory::Activities),
        EmojiFilter::Category(EmojiCategory::Objects),
        EmojiFilter::Category(EmojiCategory::Symbols),
        EmojiFilter::Category(EmojiCategory::Flags),
        EmojiFilter::Category(EmojiCategory::NerdSymbols),
    ]
}

fn cycle_filter(current: EmojiFilter, backward: bool) -> EmojiFilter {
    let filters = filter_list();
    let idx = filters.iter().position(|&f| f == current).unwrap_or(0);
    let next = if backward {
        (idx + filters.len() - 1) % filters.len()
    } else {
        (idx + 1) % filters.len()
    };
    filters[next]
}

fn skin_tone_swatch_color(tone: SkinTone) -> Rgba {
    match tone {
        SkinTone::Default => Rgba::new(255, 212, 59, 255),
        SkinTone::Light => Rgba::new(250, 220, 188, 255),
        SkinTone::MediumLight => Rgba::new(224, 187, 149, 255),
        SkinTone::Medium => Rgba::new(191, 143, 104, 255),
        SkinTone::MediumDark => Rgba::new(155, 100, 61, 255),
        SkinTone::Dark => Rgba::new(89, 69, 57, 255),
    }
}

fn recessed_input_fill(bg: Rgba) -> Rgba {
    Rgba::new(
        (f32::from(bg.r) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.g) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.b) * 0.72).round().clamp(0.0, 255.0) as u8,
        245,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_header(
    theme: &ThemeConfig,
    search: &TextInput,
    active_tone: SkinTone,
    hovered_action: &Option<EmojiUiAction>,
    search_hovered: bool,
    clear_search_hovered: bool,
    caret_visible: bool,
    inner_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, EmojiUiAction>,
    text: &mut TextEngine,
) -> UiNode {
    let outer_pad_x = 14.0 * s;
    let swatch_dim = 26.0 * s;
    let swatch_gap = 3.0 * s;
    let swatches_w = swatch_dim * (SkinTone::ALL.len() as f32)
        + swatch_gap * (SkinTone::ALL.len().saturating_sub(1) as f32);
    let header_gap = 8.0 * s;
    let box_pad_x = 9.0 * s;
    let icon_gap_x = 6.0 * s;
    let icon_size = 14.0 * s;
    let input_border_w = (1.5 * s).max(1.5);
    let caret_w = (1.5 * s).max(1.5);
    let clear_btn_dim = 18.0 * s;
    let clear_reserve = if search.is_empty() { 0.0 } else { clear_btn_dim + icon_gap_x };
    let icon_w = text
        .shape_line(GLYPH_SEARCH, &theme.font, icon_size, false, None)
        .width;
    let search_box_w = (inner_w - 2.0 * outer_pad_x - swatches_w - header_gap).max(80.0 * s);
    let avail_text_w = (search_box_w
        - 2.0 * box_pad_x
        - 2.0 * input_border_w
        - icon_w
        - icon_gap_x
        - caret_w
        - 2.0 * s
        - clear_reserve)
        .max(40.0 * s);

    let input_font_size = 12.5 * s;
    let caret_bar = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(caret_w),
                height: Dimension::length(14.5 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            if caret_visible { theme.highlight } else { Rgba::new(0, 0, 0, 0) },
            0.75 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let mut text_children = Vec::with_capacity(3);
    if search.is_empty() {
        let placeholder = truncate_single_line_to_width(
            "Search emoji & symbols...",
            &theme.font,
            input_font_size,
            false,
            avail_text_w,
            text,
        );
        let mut placeholder_node =
            text_node(placeholder, theme, input_font_size, false, theme.muted);
        placeholder_node.style.margin = taffy::Rect {
            left: LengthPercentageAuto::length(2.0 * s),
            right: LengthPercentageAuto::ZERO,
            top: LengthPercentageAuto::ZERO,
            bottom: LengthPercentageAuto::ZERO,
        };
        text_children.push(caret_bar);
        text_children.push(placeholder_node);
    } else {
        let (before, after) = search.split_at_cursor();
        let (vis_before, vis_after) =
            fit_input_with_cursor(before, after, &theme.font, input_font_size, avail_text_w, text);
        if !vis_before.is_empty() {
            text_children.push(text_node(vis_before, theme, input_font_size, false, theme.text));
        }
        text_children.push(caret_bar);
        if !vis_after.is_empty() {
            text_children.push(text_node(vis_after, theme, input_font_size, false, theme.text));
        }
    }

    let search_border = if search_hovered || !search.is_empty() {
        theme.highlight
    } else {
        fade_rgba(theme.highlight, 0.8)
    };

    let mut input_children = vec![
        icon_node(GLYPH_SEARCH, theme, icon_size, theme.highlight),
        UiNode {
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
            content: UiContent::Container(text_children),
        },
    ];
    if !search.is_empty() {
        let (clear_fill, clear_fg) = if clear_search_hovered {
            (fade_rgba(theme.accent, 0.75), theme.text)
        } else {
            (fade_rgba(theme.surface, 0.7), theme.secondary_text)
        };
        input_children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::CENTER,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(clear_btn_dim),
                    height: Dimension::length(clear_btn_dim),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                clear_fill,
                9.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: Some(HIT_CLEAR_SEARCH),
            content: UiContent::Container(vec![text_node("×", theme, 12.0 * s, false, clear_fg)]),
        });
    }

    let input_box = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(34.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(box_pad_x),
                right: LengthPercentage::length(box_pad_x),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_rect(input_border_w),
            gap: Size {
                width: LengthPercentage::length(icon_gap_x),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            recessed_input_fill(theme.background),
            8.0 * s,
            input_border_w,
            search_border,
        )),
        hit_id: Some(HIT_SEARCH_BOX),
        content: UiContent::Container(input_children),
    };

    let swatch_nodes: Vec<UiNode> = SkinTone::ALL
        .iter()
        .map(|&tone| {
            let action = EmojiUiAction::SelectSkinTone(tone);
            let is_active = tone == active_tone;
            let is_hovered = !is_active && hovered_action.as_ref() == Some(&action);
            let hit_id = alloc_hit(next_hit_id, hit_map, action);
            let (fill, border_color) = if is_active {
                (theme.accent, theme.highlight)
            } else if is_hovered {
                (fade_rgba(theme.surface, 0.95), fade_rgba(theme.highlight, 0.6))
            } else {
                (fade_rgba(theme.surface, 0.6), fade_rgba(theme.accent, 0.35))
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
                        width: Dimension::length(swatch_dim),
                        height: Dimension::length(swatch_dim),
                    },
                    border: uniform_rect(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    7.0 * s,
                    border_w,
                    border_color,
                )),
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![UiNode {
                    style: Style {
                        box_sizing: BoxSizing::BorderBox,
                        flex_shrink: 0.0,
                        size: Size {
                            width: Dimension::length(12.0 * s),
                            height: Dimension::length(12.0 * s),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        skin_tone_swatch_color(tone),
                        6.0 * s,
                        1.0 * s,
                        fade_rgba(theme.text, 0.25),
                    )),
                    hit_id: None,
                    content: UiContent::Container(Vec::new()),
                }]),
            }
        })
        .collect();

    let swatches_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(swatch_gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(swatch_nodes),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(52.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(outer_pad_x),
                right: LengthPercentage::length(outer_pad_x),
                top: LengthPercentage::length(10.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(header_gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![input_box, swatches_group]),
    }
}

fn build_category_bar(
    theme: &ThemeConfig,
    active_filter: EmojiFilter,
    hovered_action: &Option<EmojiUiAction>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, EmojiUiAction>,
) -> UiNode {
    let pills: Vec<UiNode> = filter_list()
        .into_iter()
        .map(|filter| {
            let action = EmojiUiAction::SelectFilter(filter);
            let is_active = filter == active_filter;
            let is_hovered = !is_active && hovered_action.as_ref() == Some(&action);
            let hit_id = alloc_hit(next_hit_id, hit_map, action);
            let (fill, border_color, fg) = if is_active {
                (theme.accent, theme.highlight, theme.text)
            } else if is_hovered {
                (fade_rgba(theme.surface, 0.95), fade_rgba(theme.highlight, 0.55), theme.text)
            } else {
                (
                    fade_rgba(theme.surface, 0.55),
                    fade_rgba(theme.accent, 0.35),
                    theme.secondary_text,
                )
            };

            let (flex_grow, content) = match filter {
                EmojiFilter::All => (1.2, text_node("All", theme, 11.0 * s, true, fg)),
                EmojiFilter::Recent => {
                    (1.0, emoji_icon_node(GLYPH_RECENT, false, theme, 13.5 * s, fg))
                }
                EmojiFilter::Category(cat) => (
                    1.0,
                    emoji_icon_node(
                        cat.icon(),
                        cat == EmojiCategory::NerdSymbols,
                        theme,
                        13.5 * s,
                        fg,
                    ),
                ),
            };

            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::CENTER,
                    align_items: AlignItems::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    flex_grow,
                    flex_shrink: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size {
                        width: Dimension::auto(),
                        height: Dimension::length(28.0 * s),
                    },
                    border: uniform_rect(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    7.0 * s,
                    border_w,
                    border_color,
                )),
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![content]),
            }
        })
        .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(36.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::length(8.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(3.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(pills),
    }
}

fn build_empty_state(
    theme: &ThemeConfig,
    filter: EmojiFilter,
    has_query: bool,
    body_h: f32,
    s: f32,
) -> UiNode {
    let (title, subtitle) = if has_query {
        ("No matching emoji or symbols", "Try a different keyword, shortcode, or category")
    } else if filter == EmojiFilter::Recent {
        ("No recent emoji yet", "Select an emoji to add it to Recent")
    } else {
        ("No entries in this category", "Choose another category or clear search")
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(body_h.max(80.0 * s)),
            },
            padding: uniform_rect(20.0 * s),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            icon_node(GLYPH_SEARCH, theme, 22.0 * s, theme.muted),
            text_node(title, theme, 13.5 * s, true, theme.secondary_text),
            text_node(subtitle, theme, 11.5 * s, false, theme.muted),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_emoji_grid(
    theme: &ThemeConfig,
    dataset: &EmojiDataset,
    results: &[usize],
    first_row: usize,
    last_row: usize,
    selected_idx: usize,
    copied_dataset_idx: Option<usize>,
    skin_tone: SkinTone,
    hovered_action: &Option<EmojiUiAction>,
    pad_left: f32,
    pad_y: f32,
    pad_right: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, EmojiUiAction>,
    cell_hit_ids: &mut Vec<(usize, HitId)>,
) -> UiNode {
    let cell_w = 48.0 * s;
    let cell_h = 44.0 * s;
    let cell_gap = 5.0 * s;
    let row_gap = 4.0 * s;

    let mut rows = Vec::with_capacity(last_row.saturating_sub(first_row));
    for chunk_idx in first_row..last_row {
        let start = chunk_idx * EMOJI_GRID_COLS;
        let end = (start + EMOJI_GRID_COLS).min(results.len());
        let chunk = &results[start..end];
        let mut cells = Vec::with_capacity(chunk.len());
        for (col_idx, &dataset_idx) in chunk.iter().enumerate() {
            let result_pos = start + col_idx;
            let Some(entry) = dataset.get(dataset_idx) else {
                continue;
            };
            let glyph = apply_skin_tone(entry, skin_tone);
            let cell_hit_id = alloc_hit(
                next_hit_id,
                hit_map,
                EmojiUiAction::Pick { index: dataset_idx, keep_open: false },
            );
            cell_hit_ids.push((dataset_idx, cell_hit_id));

            let is_copied = copied_dataset_idx == Some(dataset_idx);
            let is_selected = result_pos == selected_idx;
            let is_hovered = !is_selected
                && matches!(
                    hovered_action,
                    Some(EmojiUiAction::Pick { index, .. }) if *index == dataset_idx
                );

            let (fill, border_color) = if is_copied {
                (fade_rgba(theme.success, 0.25), theme.success)
            } else if is_selected {
                (theme.accent, theme.highlight)
            } else if is_hovered {
                (fade_rgba(theme.surface, 0.95), fade_rgba(theme.accent, 0.7))
            } else {
                (fade_rgba(theme.surface, 0.35), Rgba::new(0, 0, 0, 0))
            };

            cells.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::CENTER,
                    align_items: AlignItems::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(cell_w),
                        height: Dimension::length(cell_h),
                    },
                    border: uniform_rect(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    8.0 * s,
                    border_w,
                    border_color,
                )),
                hit_id: Some(cell_hit_id),
                content: UiContent::Container(vec![emoji_icon_node(
                    glyph.as_ref(),
                    entry.category == EmojiCategory::NerdSymbols,
                    theme,
                    24.0 * s,
                    theme.text,
                )]),
            });
        }

        rows.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::length(cell_gap),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(cells),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_left),
                right: LengthPercentage::length(pad_right),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(row_gap),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(rows),
    }
}

fn build_footer(
    theme: &ThemeConfig,
    preview: Option<EmojiEntry>,
    skin_tone: SkinTone,
    copied_active: bool,
    inner_w: f32,
    s: f32,
    text: &mut TextEngine,
) -> UiNode {
    let pad_x = 14.0 * s;
    let avail_w = (inner_w - 2.0 * pad_x).max(80.0 * s);

    let preview_row = if let Some(entry) = preview {
        let glyph = apply_skin_tone(entry, skin_tone);
        let glyph_size = 16.0 * s;
        let is_nerd = entry.category == EmojiCategory::NerdSymbols;
        let glyph_font = if is_nerd { theme.font.as_str() } else { EMOJI_COLOR_FONT };
        let glyph_w = text
            .shape_line(glyph.as_ref(), glyph_font, glyph_size, false, None)
            .width;
        let shortcode = entry
            .shortcodes
            .split_whitespace()
            .next()
            .map(|sc| format!(":{sc}:"))
            .unwrap_or_default();

        let text_avail = (avail_w - glyph_w - 16.0 * s).max(40.0 * s);
        let shortcode_w = if shortcode.is_empty() {
            0.0
        } else {
            text.shape_line(&shortcode, &theme.font, 11.0 * s, false, None)
                .width
                + 8.0 * s
        };
        let name_avail = (text_avail - shortcode_w).max(40.0 * s);
        let fitted_name = truncate_single_line_to_width(
            entry.name,
            &theme.font,
            12.0 * s,
            true,
            name_avail,
            text,
        );

        let mut items = vec![
            emoji_icon_node(glyph.as_ref(), is_nerd, theme, glyph_size, theme.text),
            text_node(fitted_name, theme, 12.0 * s, true, theme.text),
        ];
        if !shortcode.is_empty() {
            items.push(text_node(shortcode, theme, 11.0 * s, false, theme.muted));
        }

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(20.0 * s),
                },
                gap: Size {
                    width: LengthPercentage::length(7.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(items),
        }
    } else {
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(20.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No emoji selected",
                theme,
                11.5 * s,
                false,
                theme.muted,
            )]),
        }
    };

    let hints_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(16.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            if copied_active {
                text_node("Copied ✓", theme, 11.0 * s, true, theme.success)
            } else {
                text_node("Click/Enter copy", theme, 10.5 * s, false, theme.secondary_text)
            },
            text_node("Tab category · Esc close", theme, 10.5 * s, false, theme.muted),
        ]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(48.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::length(6.0 * s),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            13.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(vec![preview_row, hints_row]),
    }
}

fn build_divider(theme: &ThemeConfig, s: f32) -> UiNode {
    UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length((1.0 * s).max(1.0)),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.accent, 0.55),
            0.0,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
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

fn emoji_icon_node(
    glyph: &str,
    is_nerd_symbol: bool,
    theme: &ThemeConfig,
    size_px: f32,
    color: Rgba,
) -> UiNode {
    let font_family =
        if is_nerd_symbol { theme.font.clone() } else { EMOJI_COLOR_FONT.to_string() };
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.to_string(),
            font_family,
            font_size_px: size_px,
            bold: false,
            color,
        }),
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

fn alloc_hit(
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, EmojiUiAction>,
    action: EmojiUiAction,
) -> HitId {
    let id = HitId(*next_hit_id);
    *next_hit_id += 1;
    hit_map.insert(id, action);
    id
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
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

fn fit_input_with_cursor(
    before: &str,
    after: &str,
    font: &str,
    font_size_px: f32,
    max_width: f32,
    text: &mut TextEngine,
) -> (String, String) {
    let before_w = if before.is_empty() {
        0.0
    } else {
        text.shape_line(before, font, font_size_px, false, None)
            .width
    };
    let after_w = if after.is_empty() {
        0.0
    } else {
        text.shape_line(after, font, font_size_px, false, None)
            .width
    };
    if max_width <= 0.0 || before_w + after_w <= max_width {
        return (before.to_string(), after.to_string());
    }

    let before_chars: Vec<char> = before.chars().collect();
    let after_chars: Vec<char> = after.chars().collect();

    let mut before_start = 0_usize;
    if before_w > max_width {
        let mut lo = 0_usize;
        let mut hi = before_chars.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let tail: String = before_chars[mid..].iter().collect();
            let candidate = if mid > 0 { format!("…{tail}") } else { tail };
            if text
                .shape_line(&candidate, font, font_size_px, false, None)
                .width
                <= max_width
            {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        before_start = lo;
    }

    let visible_before: String = before_chars[before_start..].iter().collect();
    let prefix = if before_start > 0 { format!("…{visible_before}") } else { visible_before };
    let prefix_w = if prefix.is_empty() {
        0.0
    } else {
        text.shape_line(&prefix, font, font_size_px, false, None)
            .width
    };
    let remaining_w = (max_width - prefix_w).max(0.0);

    let mut lo = 0_usize;
    let mut hi = after_chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let tail: String = after_chars[..mid].iter().collect();
        let candidate = if mid < after_chars.len() { format!("{tail}…") } else { tail };
        if text
            .shape_line(&candidate, font, font_size_px, false, None)
            .width
            <= remaining_w
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let visible_after: String = after_chars[..lo].iter().collect();
    let suffix = if lo < after_chars.len() { format!("{visible_after}…") } else { visible_after };

    (prefix, suffix)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{render::MAX_ATLAS_SIZE, ui::layout::DrawOp},
    };

    const NO_MODS: KeyModifiers =
        KeyModifiers { ctrl: false, alt: false, shift: false, logo: false };
    const SHIFT: KeyModifiers = KeyModifiers { ctrl: false, alt: false, shift: true, logo: false };

    fn rect_center(rect: RectF) -> (f32, f32) {
        (rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)
    }

    #[test]
    fn emoji_view_keyboard_2d_navigation_and_shift_enter_multipick() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let mut view = EmojiView::new();
        view.refresh_results(ds, &frecency, 1_000);
        assert!(view.results().len() > 3 * EMOJI_GRID_COLS + 5);
        assert_eq!(view.selected_idx(), 0);
        assert_eq!(view.filter(), EmojiFilter::All);

        // At index 0, Left and Up do nothing.
        assert_eq!(
            view.handle_key(XKB_KEY_LEFT, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::None
        );
        assert_eq!(
            view.handle_key(XKB_KEY_UP, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::None
        );

        // 2D Right -> Down -> PageDown -> PageUp -> Up -> Left.
        assert_eq!(
            view.handle_key(XKB_KEY_RIGHT, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 1);

        assert_eq!(
            view.handle_key(XKB_KEY_DOWN, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 1 + EMOJI_GRID_COLS);

        assert_eq!(
            view.handle_key(XKB_KEY_PAGE_DOWN, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 1 + 4 * EMOJI_GRID_COLS);

        assert_eq!(
            view.handle_key(XKB_KEY_PAGE_UP, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 1 + EMOJI_GRID_COLS);

        assert_eq!(
            view.handle_key(XKB_KEY_UP, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 1);

        assert_eq!(
            view.handle_key(XKB_KEY_LEFT, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 0);

        // Return copies and closes (`keep_open: false`), Shift+Enter / Shift+KP_Enter keeps open (`keep_open: true`).
        let first_dataset_idx = view.results()[0];
        assert_eq!(
            view.handle_key(XKB_KEY_RETURN, "\r", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Action(EmojiUiAction::Pick {
                index: first_dataset_idx,
                keep_open: false,
            })
        );
        assert_eq!(
            view.handle_key(XKB_KEY_RETURN, "\r", SHIFT, ds, &frecency, 1_000),
            EmojiKeyOutcome::Action(EmojiUiAction::Pick {
                index: first_dataset_idx,
                keep_open: true,
            })
        );
        assert_eq!(
            view.handle_key(XKB_KEY_KP_ENTER, "\r", SHIFT, ds, &frecency, 1_000),
            EmojiKeyOutcome::Action(EmojiUiAction::Pick {
                index: first_dataset_idx,
                keep_open: true,
            })
        );

        // Tab cycles filter forward, ISO_Left_Tab and Shift+Tab cycle backward, resetting selection & scroll.
        assert_eq!(
            view.handle_key(XKB_KEY_RIGHT, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 1);
        assert_eq!(
            view.handle_key(XKB_KEY_TAB, "\t", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.filter(), EmojiFilter::Recent);
        assert_eq!(view.selected_idx(), 0);
        assert_eq!(view.scroll_y(), 0.0);

        assert_eq!(
            view.handle_key(XKB_KEY_TAB, "\t", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.filter(), EmojiFilter::Category(EmojiCategory::Smileys));

        assert_eq!(
            view.handle_key(XKB_KEY_ISO_LEFT_TAB, "", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.filter(), EmojiFilter::Recent);

        assert_eq!(
            view.handle_key(XKB_KEY_TAB, "\t", SHIFT, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.filter(), EmojiFilter::All);

        assert_eq!(
            view.handle_key(XKB_KEY_TAB, "\t", SHIFT, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.filter(), EmojiFilter::Category(EmojiCategory::NerdSymbols));

        // Typing into search updates results, resets selection, and handles empty-results Enter safely.
        assert_eq!(
            view.handle_key(XKB_KEY_TAB, "\t", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Redraw
        );
        assert_eq!(view.filter(), EmojiFilter::All);

        for (sym, ch) in [
            (0x0072, "r"),
            (0x006f, "o"),
            (0x0063, "c"),
            (0x006b, "k"),
            (0x0065, "e"),
            (0x0074, "t"),
        ] {
            assert_eq!(
                view.handle_key(sym, ch, NO_MODS, ds, &frecency, 1_000),
                EmojiKeyOutcome::Redraw
            );
        }
        assert_eq!(view.search_query(), "rocket");
        assert_eq!(view.selected_idx(), 0);
        let top_idx = view.results()[0];
        assert_eq!(ds.get(top_idx).unwrap().glyph, "🚀");

        // Down clamps to the last element when near the end.
        let last_pos = view.results().len() - 1;
        assert_eq!(
            view.handle_key(XKB_KEY_PAGE_DOWN, "", NO_MODS, ds, &frecency, 1_000),
            if last_pos > 0 { EmojiKeyOutcome::Redraw } else { EmojiKeyOutcome::None }
        );
        assert_eq!(view.selected_idx(), last_pos);

        // Gibberish query yields empty results; Return does nothing; Escape closes.
        for (sym, ch) in [(0x007a, "z"), (0x007a, "z"), (0x007a, "z"), (0x0071, "q")] {
            assert_eq!(
                view.handle_key(sym, ch, NO_MODS, ds, &frecency, 1_000),
                EmojiKeyOutcome::Redraw
            );
        }
        assert!(view.results().is_empty());
        assert_eq!(
            view.handle_key(XKB_KEY_RETURN, "\r", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::None
        );
        assert_eq!(
            view.handle_key(XKB_KEY_ESCAPE, "\x1b", NO_MODS, ds, &frecency, 1_000),
            EmojiKeyOutcome::Action(EmojiUiAction::Close)
        );
    }

    #[test]
    fn emoji_view_layout_hit_tests_grid_categories_and_skin_tones() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = EmojiView::new();
        view.refresh_results(ds, &frecency, 1_000);

        view.layout(&mut text, ds, &theme, EMOJI_LOGICAL_W as f32, EMOJI_LOGICAL_H as f32, 1.0);

        // Verify all outer draw ops stay inside the popup bounds.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(
                    rect.x >= -0.5
                        && rect.y >= -0.5
                        && rect.x + rect.width <= EMOJI_LOGICAL_W as f32 + 0.5
                        && rect.y + rect.height <= EMOJI_LOGICAL_H as f32 + 0.5,
                    "outer draw op out of bounds: {rect:?}"
                );
            }
        }

        // Verify 8-column grid geometry: first 8 cells share row 0 y, cell 8 starts row 1 below row 0.
        assert!(view.cell_hit_ids.len() > EMOJI_GRID_COLS);
        let row0_rects: Vec<RectF> = view.cell_hit_ids[..EMOJI_GRID_COLS]
            .iter()
            .map(|&(_, hid)| {
                view.body_layout()
                    .hit_rects
                    .iter()
                    .find(|hr| hr.id == hid)
                    .unwrap()
                    .rect
            })
            .collect();
        for pair in row0_rects.windows(2) {
            assert!((pair[0].y - pair[1].y).abs() < 0.5);
            assert!(pair[1].x > pair[0].x);
            assert!(pair[1].x + pair[1].width <= EMOJI_LOGICAL_W as f32);
        }
        let row1_cell0_rect = view
            .body_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == view.cell_hit_ids[EMOJI_GRID_COLS].1)
            .unwrap()
            .rect;
        assert!(row1_cell0_rect.y > row0_rects[0].y + row0_rects[0].height - 0.5);
        assert!((row1_cell0_rect.x - row0_rects[0].x).abs() < 0.5);

        // Hit-test grid cells with and without Shift (multi-pick).
        let target_dataset_idx = view.cell_hit_ids[3].0;
        let (cx, cy) = rect_center(row0_rects[3]);
        assert_eq!(
            view.hit_test(cx, cy, false),
            Some(EmojiUiAction::Pick { index: target_dataset_idx, keep_open: false })
        );
        assert_eq!(
            view.hit_test(cx, cy, true),
            Some(EmojiUiAction::Pick { index: target_dataset_idx, keep_open: true })
        );

        // Hover tracking on a grid cell and clearing hover.
        assert!(view.set_hover(cx, cy));
        assert!(!view.set_hover(cx, cy));
        assert!(view.clear_hover());
        assert!(!view.clear_hover());

        // Hit-test category filter pills (All, Recent, Smileys, NerdSymbols).
        for expected_filter in [
            EmojiFilter::All,
            EmojiFilter::Recent,
            EmojiFilter::Category(EmojiCategory::Smileys),
            EmojiFilter::Category(EmojiCategory::NerdSymbols),
        ] {
            let expected_action = EmojiUiAction::SelectFilter(expected_filter);
            let rect = view
                .last_layout()
                .hit_rects
                .iter()
                .find(|hr| view.hit_map.get(&hr.id) == Some(&expected_action))
                .map(|hr| hr.rect)
                .unwrap_or_else(|| panic!("missing category pill for {expected_filter:?}"));
            assert!(
                rect.x >= 0.0 && rect.x + rect.width <= EMOJI_LOGICAL_W as f32,
                "category pill out of bounds: {rect:?}"
            );
            let (fx, fy) = rect_center(rect);
            assert_eq!(view.hit_test(fx, fy, false), Some(expected_action));
        }

        // Hit-test skin-tone swatch buttons.
        for &tone in SkinTone::ALL {
            let expected_action = EmojiUiAction::SelectSkinTone(tone);
            let rect = view
                .last_layout()
                .hit_rects
                .iter()
                .find(|hr| view.hit_map.get(&hr.id) == Some(&expected_action))
                .map(|hr| hr.rect)
                .unwrap_or_else(|| panic!("missing skin-tone swatch for {tone:?}"));
            assert!(
                rect.x >= 0.0 && rect.x + rect.width <= EMOJI_LOGICAL_W as f32,
                "skin-tone swatch out of bounds: {rect:?}"
            );
            let (tx, ty) = rect_center(rect);
            assert_eq!(view.hit_test(tx, ty, false), Some(expected_action));
        }

        // Skin tone getter/setter & scrolling + reset behavior.
        view.set_skin_tone(SkinTone::MediumDark);
        assert_eq!(view.skin_tone(), SkinTone::MediumDark);

        assert!(view.scroll_by(120.0));
        assert!(view.scroll_y() > 0.0);
        assert!(view.scroll_by(-10_000.0));
        assert_eq!(view.scroll_y(), 0.0);

        view.set_filter(EmojiFilter::Category(EmojiCategory::People));
        assert_eq!(view.filter(), EmojiFilter::Category(EmojiCategory::People));
        view.refresh_results(ds, &frecency, 1_000);
        assert!(!view.results().is_empty());

        view.reset();
        assert_eq!(view.search_query(), "");
        assert_eq!(view.filter(), EmojiFilter::All);
        assert_eq!(view.selected_idx(), 0);
        assert_eq!(view.scroll_y(), 0.0);
    }

    #[test]
    fn skin_tone_swatches_render_as_colored_circles() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = EmojiView::new();
        view.refresh_results(ds, &frecency, 1_000);

        view.layout(&mut text, ds, &theme, EMOJI_LOGICAL_W as f32, EMOJI_LOGICAL_H as f32, 1.0);

        for &tone in SkinTone::ALL {
            let expected_fill = skin_tone_swatch_color(tone);
            let found = view.last_layout().draw_ops.iter().any(|op| {
                matches!(
                    op,
                    DrawOp::RoundedRect { rect, style }
                        if (rect.width - 12.0).abs() < 0.01
                            && (rect.height - 12.0).abs() < 0.01
                            && (style.radius - 6.0).abs() < 0.01
                            && (style.border_width - 1.0).abs() < 0.01
                            && style.fill == expected_fill
                            && style.border_color == fade_rgba(theme.text, 0.25)
                )
            });
            assert!(found, "missing circular swatch draw op for {tone:?}");
        }
    }

    #[test]
    fn scrollbar_drag_and_track_jump_work() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = EmojiView::new();
        view.refresh_results(ds, &frecency, 1_000);
        view.layout(&mut text, ds, &theme, EMOJI_LOGICAL_W as f32, EMOJI_LOGICAL_H as f32, 1.0);

        let (hit_rect, thumb_rect, _, _) = view
            .scrollbar_geometry()
            .expect("all emojis list should scroll");
        let strip_cx = hit_rect.x + hit_rect.width * 0.5;
        let strip_cy = hit_rect.y + hit_rect.height * 0.5;
        assert!(view.is_over_scrollbar(strip_cx, strip_cy));
        assert!(!view.is_over_scrollbar(hit_rect.x - 5.0, strip_cy));
        assert_eq!(view.hit_test(strip_cx, strip_cy, false), None);

        assert!(view.set_hover(strip_cx, strip_cy));
        assert!(view.scrollbar_hovered);

        let (tx, ty) = rect_center(thumb_rect);
        assert!(view.begin_scrollbar_drag(tx, ty));
        assert!(view.is_dragging_scrollbar());
        assert!(view.drag_scrollbar_to(hit_rect.y + hit_rect.height));
        assert!(view.scroll_y() > 0.0);
        assert!((view.scroll_y() - view.max_scroll).abs() < 1.0);
        assert!(view.end_scrollbar_drag());
        assert!(!view.is_dragging_scrollbar());

        // Re-layout at scrolled-to-bottom position, then click track near top to jump back.
        view.layout(&mut text, ds, &theme, EMOJI_LOGICAL_W as f32, EMOJI_LOGICAL_H as f32, 1.0);
        let (hit_rect_bottom, _, _, _) = view.scrollbar_geometry().unwrap();
        assert!(view.begin_scrollbar_drag(
            hit_rect_bottom.x + hit_rect_bottom.width * 0.5,
            hit_rect_bottom.y + 2.0,
        ));
        assert!(view.scroll_y() < 20.0);
        assert!(view.end_scrollbar_drag());
    }

    #[test]
    fn search_box_hover_clear_button_and_caret_visibility_work() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = EmojiView::new();
        view.refresh_results(ds, &frecency, 1_000);
        let initial_count = view.results().len();
        view.layout(&mut text, ds, &theme, EMOJI_LOGICAL_W as f32, EMOJI_LOGICAL_H as f32, 1.0);

        let sb = view.search_box_rect.expect("search box rect");
        assert!(view.clear_search_rect.is_none());
        let (sx, sy) = rect_center(sb);
        assert!(view.is_over_search_box(sx, sy));
        assert!(!view.is_over_clear_search(sx, sy));
        assert!(view.set_hover(sx, sy));
        assert!(view.search_hovered);
        assert!(!view.clear_search_hovered);
        assert!(!view.clear_search(ds, &frecency, 1_000));

        for (sym, ch) in [
            (0x0072, "r"),
            (0x006f, "o"),
            (0x0063, "c"),
            (0x006b, "k"),
            (0x0065, "e"),
            (0x0074, "t"),
        ] {
            view.handle_key(sym, ch, NO_MODS, ds, &frecency, 1_000);
        }
        assert!(view.results().len() < initial_count);

        view.layout(&mut text, ds, &theme, EMOJI_LOGICAL_W as f32, EMOJI_LOGICAL_H as f32, 1.0);
        let cb = view.clear_search_rect.expect("clear search button rect");
        let (cx, cy) = rect_center(cb);
        assert!(view.is_over_clear_search(cx, cy));
        assert!(!view.is_over_search_box(cx, cy));
        assert!(view.is_over_search_box(sb.x + 28.0, sb.y + sb.height * 0.5));
        assert!(view.set_hover(cx, cy));
        assert!(view.clear_search_hovered);
        assert!(!view.search_hovered);

        assert!(view.clear_search(ds, &frecency, 1_000));
        assert_eq!(view.search_query(), "");
        assert_eq!(view.results().len(), initial_count);
        assert!(view.clear_search_rect.is_none());
        assert!(!view.clear_search_hovered);
        assert!(view.caret_visible());

        assert!(view.caret_visible());
        assert!(!view.set_caret_visible(true));
        assert!(view.set_caret_visible(false));
        assert!(!view.caret_visible());
        assert!(!view.set_caret_visible(false));
        assert!(view.set_caret_visible(true));
        assert!(view.caret_visible());
    }

    #[test]
    fn virtualized_emoji_grid_avoids_atlas_overflow() {
        let ds = EmojiDataset::global();
        let frecency = EmojiFrecencyStore::default();
        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = EmojiView::new();
        view.refresh_results(ds, &frecency, 1_000);
        assert!(view.results().len() > 500);

        let gen_before = text.atlas().generation();
        view.layout(
            &mut text,
            ds,
            &theme,
            (EMOJI_LOGICAL_W * 2) as f32,
            (EMOJI_LOGICAL_H * 2) as f32,
            2.0,
        );
        assert!(
            text.atlas().generation() <= gen_before + 1,
            "virtualized emoji grid should at most grow atlas once on initial 512x512 layout (gen_before={gen_before}, got {})",
            text.atlas().generation()
        );
        let (aw, ah) = text.atlas().dimensions();
        assert!(aw <= MAX_ATLAS_SIZE && ah <= MAX_ATLAS_SIZE);
        assert!(
            view.body_layout().hit_rects.len() <= 96,
            "expected only visible + overscan rows in body_layout, got {}",
            view.body_layout().hit_rects.len()
        );

        let gen_after_first = text.atlas().generation();
        view.layout(
            &mut text,
            ds,
            &theme,
            (EMOJI_LOGICAL_W * 2) as f32,
            (EMOJI_LOGICAL_H * 2) as f32,
            2.0,
        );
        assert_eq!(
            text.atlas().generation(),
            gen_after_first,
            "repeated identical emoji grid layout must not overflow/reset the glyph atlas"
        );

        let dims_before_scroll = text.atlas().dimensions();
        view.scroll_by(120.0);
        view.layout(
            &mut text,
            ds,
            &theme,
            (EMOJI_LOGICAL_W * 2) as f32,
            (EMOJI_LOGICAL_H * 2) as f32,
            2.0,
        );
        assert!(
            text.atlas().generation() <= gen_before + 1,
            "scrolling emoji grid must not overflow/reset the glyph atlas"
        );
        if dims_before_scroll == (MAX_ATLAS_SIZE, MAX_ATLAS_SIZE) {
            assert_eq!(
                text.atlas().generation(),
                gen_after_first,
                "scrolled emoji grid must not overflow/reset a maxed glyph atlas"
            );
        }
    }
}
