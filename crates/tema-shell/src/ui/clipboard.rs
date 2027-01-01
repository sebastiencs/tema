use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    clipboard::{ClipboardEntry, ClipboardHistory, ClipboardPayload},
    config::{Rgba, ThemeConfig},
    render::{GlesRenderer, GlesTexture, RectF, RoundedRectStyle, TextEngine},
    ui::{
        layout::{
            compute_layout, fade_rgba, DrawOp, HitId, LayoutOutput, TextSpec, UiBackground,
            UiContent, UiNode,
        },
        text_input::{TextInput, TextInputEvent},
    },
    wayland::xkb::KeyModifiers,
};

pub const CLIPBOARD_LOGICAL_W: u32 = 460;
pub const CLIPBOARD_LOGICAL_H: u32 = 520;

const XKB_KEY_RETURN: u32 = 0xff0d;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_UP: u32 = 0xff52;
const XKB_KEY_DOWN: u32 = 0xff54;
const XKB_KEY_KP_ENTER: u32 = 0xff8d;
const XKB_KEY_DELETE: u32 = 0xffff;

const HIT_BODY_SLOT: HitId = HitId(u64::MAX - 1);
const HIT_SEARCH_BOX: HitId = HitId(u64::MAX - 3);
const HIT_CLEAR_SEARCH: HitId = HitId(u64::MAX - 4);
const BODY_UNBOUNDED_HEIGHT_LOGICAL: f32 = 8192.0;

const GLYPH_CLIPBOARD: &str = "\u{f018f}";
const GLYPH_SEARCH: &str = "\u{f0349}";
const GLYPH_CLEAR: &str = "\u{f00e0}";
const GLYPH_PIN: &str = "\u{f0403}";
const GLYPH_DELETE: &str = "\u{f01b4}";
const GLYPH_IMAGE: &str = "\u{f0219}";
const COPIED_FEEDBACK_DURATION: Duration = Duration::from_millis(1400);

/// Interactive action emitted by [`ClipboardView`] via keyboard or pointer hit-testing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClipboardUiAction {
    /// Copy the entry back to the compositor selection and close the popup.
    Select(u64),
    TogglePin(u64),
    Delete(u64),
    ClearUnpinned,
    Close,
}

/// Outcome of feeding a key press into [`ClipboardView::handle_key`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClipboardKeyOutcome {
    Action(ClipboardUiAction),
    Redraw,
    None,
}

/// Interactive, keyboard-driven Clipboard History popup backed by `taffy` and [`TextInput`].
pub struct ClipboardView {
    search: TextInput,
    selected_idx: usize,
    scroll_y: f32,
    max_scroll: f32,
    last_scale: f32,
    thumb_textures: HashMap<u64, GlesTexture>,
    hit_map: HashMap<HitId, ClipboardUiAction>,
    layout: LayoutOutput,
    body_layout: LayoutOutput,
    body_rect: Option<RectF>,
    thumb_slots: Vec<(HitId, u64)>,
    thumb_rects: HashMap<u64, RectF>,
    row_hit_ids: Vec<(u64, HitId)>,
    hovered_action: Option<ClipboardUiAction>,
    pending_scroll_to_selected: bool,
    scrollbar_drag_grab_y: Option<f32>,
    scrollbar_hovered: bool,
    search_box_rect: Option<RectF>,
    clear_search_rect: Option<RectF>,
    search_hovered: bool,
    clear_search_hovered: bool,
    caret_visible: bool,
    copied_feedback: Option<(u64, Instant)>,
}

impl Default for ClipboardView {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardView {
    /// Create a fresh [`ClipboardView`] with empty search and zero scroll.
    pub fn new() -> Self {
        Self {
            search: TextInput::default(),
            selected_idx: 0,
            scroll_y: 0.0,
            max_scroll: 0.0,
            last_scale: 1.0,
            thumb_textures: HashMap::new(),
            hit_map: HashMap::new(),
            layout: LayoutOutput::default(),
            body_layout: LayoutOutput::default(),
            body_rect: None,
            thumb_slots: Vec::new(),
            thumb_rects: HashMap::new(),
            row_hit_ids: Vec::new(),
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

    /// Clear transient UI state and evict all cached GPU thumbnail textures.
    pub fn reset(&mut self) {
        self.thumb_textures.clear();
        self.search.clear();
        self.selected_idx = 0;
        self.scroll_y = 0.0;
        self.max_scroll = 0.0;
        self.hit_map.clear();
        self.layout = LayoutOutput::default();
        self.body_layout = LayoutOutput::default();
        self.body_rect = None;
        self.thumb_slots.clear();
        self.thumb_rects.clear();
        self.row_hit_ids.clear();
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

    /// Record that clipboard entry `entry_id` was copied at `now` for inline `"Copied ✓"` feedback.
    pub fn mark_copied(&mut self, entry_id: u64, now: Instant) {
        self.copied_feedback = Some((entry_id, now + COPIED_FEEDBACK_DURATION));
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

    /// Current live search query string.
    pub fn search_query(&self) -> &str {
        self.search.text()
    }

    /// Currently highlighted index inside the filtered entry list.
    pub fn selected_idx(&self) -> usize {
        self.selected_idx
    }

    /// Current vertical scroll offset in physical pixels.
    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    /// Most recently computed outer [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.layout
    }

    /// Most recently computed scrollable body [`LayoutOutput`].
    pub fn body_layout(&self) -> &LayoutOutput {
        &self.body_layout
    }

    /// Set the blinking search caret visibility, returning `true` if visibility changed.
    pub fn set_caret_visible(&mut self, visible: bool) -> bool {
        if self.caret_visible == visible {
            return false;
        }
        self.caret_visible = visible;
        true
    }

    /// Return whether the blinking search caret is currently visible.
    pub fn caret_visible(&self) -> bool {
        self.caret_visible
    }

    /// Clear the live search query and reset selection/scroll, returning `true` if non-empty.
    pub fn clear_search(&mut self) -> bool {
        if self.search.is_empty() {
            return false;
        }
        self.search.clear();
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
        let s = if self.last_scale.is_finite() { self.last_scale.max(0.5) } else { 1.0 };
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

    /// Return `true` when physical `(phys_x, phys_y)` lies inside the interactive scrollbar strip.
    pub fn is_over_scrollbar(&self, phys_x: f32, phys_y: f32) -> bool {
        self.scrollbar_geometry()
            .is_some_and(|(hit_rect, _, _, _)| rect_contains(hit_rect, phys_x, phys_y))
    }

    /// Return `true` when physical `(phys_x, phys_y)` lies inside the search input box (excluding clear button).
    pub fn is_over_search_box(&self, phys_x: f32, phys_y: f32) -> bool {
        self.search_box_rect
            .is_some_and(|r| rect_contains(r, phys_x, phys_y))
            && !self.is_over_clear_search(phys_x, phys_y)
    }

    /// Return `true` when physical `(phys_x, phys_y)` lies inside the search clear button.
    pub fn is_over_clear_search(&self, phys_x: f32, phys_y: f32) -> bool {
        self.clear_search_rect
            .is_some_and(|r| rect_contains(r, phys_x, phys_y))
    }

    /// Begin dragging the scrollbar if `(phys_x, phys_y)` hits its track strip.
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
        let track_top = clip.y + pad;
        let travel = (track_h - thumb_rect.height).max(1.0);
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

    /// Process a key press against the currently visible `entry_ids` order.
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        modifiers: KeyModifiers,
        entry_ids: &[u64],
    ) -> ClipboardKeyOutcome {
        if entry_ids.is_empty() {
            self.selected_idx = 0;
        } else {
            self.selected_idx = self.selected_idx.min(entry_ids.len() - 1);
        }

        match keysym {
            XKB_KEY_ESCAPE => ClipboardKeyOutcome::Action(ClipboardUiAction::Close),
            XKB_KEY_RETURN | XKB_KEY_KP_ENTER => {
                if let Some(&id) = entry_ids.get(self.selected_idx) {
                    ClipboardKeyOutcome::Action(ClipboardUiAction::Select(id))
                } else {
                    ClipboardKeyOutcome::None
                }
            }
            XKB_KEY_UP => {
                if entry_ids.is_empty() || self.selected_idx == 0 {
                    ClipboardKeyOutcome::None
                } else {
                    self.selected_idx -= 1;
                    self.pending_scroll_to_selected = true;
                    ClipboardKeyOutcome::Redraw
                }
            }
            XKB_KEY_DOWN => {
                if entry_ids.is_empty() || self.selected_idx + 1 >= entry_ids.len() {
                    ClipboardKeyOutcome::None
                } else {
                    self.selected_idx += 1;
                    self.pending_scroll_to_selected = true;
                    ClipboardKeyOutcome::Redraw
                }
            }
            XKB_KEY_DELETE
                if self.search.is_empty()
                    && !modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.logo =>
            {
                if let Some(&id) = entry_ids.get(self.selected_idx) {
                    ClipboardKeyOutcome::Action(ClipboardUiAction::Delete(id))
                } else {
                    ClipboardKeyOutcome::None
                }
            }
            _ => match self.search.handle_key(keysym, utf8, modifiers) {
                TextInputEvent::Changed => {
                    self.selected_idx = 0;
                    self.scroll_y = 0.0;
                    self.pending_scroll_to_selected = false;
                    ClipboardKeyOutcome::Redraw
                }
                TextInputEvent::CursorMoved => ClipboardKeyOutcome::Redraw,
                TextInputEvent::None => ClipboardKeyOutcome::None,
            },
        }
    }

    /// Scroll the entry list by `delta_px` physical pixels, returning `true` if offset changed.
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

    /// Update pointer hover target at physical `(x, y)`, returning `true` if hovered control changed.
    pub fn set_hover(&mut self, x: f32, y: f32) -> bool {
        let next_action = self.hit_test(x, y);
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
        let had_action = self.hovered_action.take().is_some();
        let had_scrollbar = std::mem::take(&mut self.scrollbar_hovered);
        let had_clear = std::mem::take(&mut self.clear_search_hovered);
        let had_search = std::mem::take(&mut self.search_hovered);
        had_action || had_scrollbar || had_clear || had_search
    }

    /// Hit-test interactive targets at physical `(x, y)`.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<ClipboardUiAction> {
        if self.is_over_scrollbar(x, y) {
            return None;
        }
        let id = self
            .body_rect
            .filter(|clip| rect_contains(*clip, x, y))
            .and_then(|_| self.body_layout.hit_test(x, y))
            .or_else(|| self.layout.hit_test(x, y))?;
        self.hit_map.get(&id).cloned()
    }

    /// Compute outer and scrollable body `taffy` layouts for `(phys_w, phys_h)` at `scale`.
    pub fn layout(
        &mut self,
        text: &mut TextEngine,
        history: &ClipboardHistory,
        theme: &ThemeConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) {
        let initial_pending_scroll = self.pending_scroll_to_selected;
        let initial_scroll_y = self.scroll_y;
        for _attempt in 0..4 {
            self.pending_scroll_to_selected = initial_pending_scroll;
            self.scroll_y = initial_scroll_y;
            let gen_before = text.atlas().generation();
            self.hit_map.clear();
            self.thumb_slots.clear();
            self.thumb_rects.clear();
            self.row_hit_ids.clear();
            self.body_layout = LayoutOutput::default();
            self.body_rect = None;
            self.search_box_rect = None;
            self.clear_search_rect = None;
            self.max_scroll = 0.0;

            let s = scale.max(0.5);
            self.last_scale = s;
            let w = phys_w.max(1.0);
            let h = phys_h.max(1.0);
            let border_w = (1.0 * s).max(1.0);
            let inner_w = (w - 2.0 * border_w).max(80.0);
            let mut next_hit_id = 1_u64;

            let filtered = history.filter(self.search.text());
            if filtered.is_empty() {
                self.selected_idx = 0;
            } else {
                self.selected_idx = self.selected_idx.min(filtered.len() - 1);
            }
            let has_unpinned = history.entries().iter().any(|entry| !entry.pinned);

            let header = build_header(
                theme,
                filtered.len(),
                history.len(),
                has_unpinned,
                &self.hovered_action,
                &mut next_hit_id,
                &mut self.hit_map,
                s,
                border_w,
            );
            let search_bar = build_search_bar(
                theme,
                &self.search,
                self.search_hovered,
                self.clear_search_hovered,
                self.caret_visible,
                inner_w,
                s,
                text,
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
            let footer = build_footer(theme, self.copied_feedback.is_some(), s);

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
                    search_bar,
                    top_divider,
                    body_slot,
                    bottom_divider,
                    footer,
                ]),
            };

            self.layout = compute_layout(&root, w, h, text);
            if let Some(idx) = self
                .layout
                .hit_rects
                .iter()
                .position(|hr| hr.id == HIT_SEARCH_BOX)
            {
                self.search_box_rect = Some(self.layout.hit_rects.remove(idx).rect);
            }
            if let Some(idx) = self
                .layout
                .hit_rects
                .iter()
                .position(|hr| hr.id == HIT_CLEAR_SEARCH)
            {
                self.clear_search_rect = Some(self.layout.hit_rects.remove(idx).rect);
            }
            let extracted_body_rect = self
                .layout
                .hit_rects
                .iter()
                .position(|hr| hr.id == HIT_BODY_SLOT)
                .map(|idx| self.layout.hit_rects.remove(idx).rect);

            if let Some(rect) = extracted_body_rect {
                let pad_x = 12.0 * s;
                let pad_y = 10.0 * s;
                let scrollbar_reserve = 8.0 * s;
                let body_w = (rect.width - pad_x - (pad_x + scrollbar_reserve)).max(80.0 * s);

                let body = if filtered.is_empty() {
                    build_empty_state(theme, !self.search.is_empty(), rect.height, s)
                } else {
                    build_entries_list(
                        theme,
                        &filtered,
                        self.selected_idx,
                        self.copied_feedback.map(|(id, _)| id),
                        &self.hovered_action,
                        body_w,
                        pad_x,
                        pad_y,
                        pad_x + scrollbar_reserve,
                        s,
                        border_w,
                        &mut next_hit_id,
                        &mut self.hit_map,
                        &mut self.thumb_slots,
                        &mut self.row_hit_ids,
                        text,
                    )
                };

                let mut body_out = compute_layout(
                    &body,
                    rect.width.max(1.0),
                    BODY_UNBOUNDED_HEIGHT_LOGICAL * s,
                    text,
                );

                // Remove thumbnail slot HitIds from `hit_rects` after recording their rects so
                // clicking an image thumbnail always hits its parent row (`Select(id)`).
                for &(slot_hit_id, entry_id) in &self.thumb_slots {
                    if let Some(pos) = body_out
                        .hit_rects
                        .iter()
                        .position(|hr| hr.id == slot_hit_id)
                    {
                        let slot_rect = body_out.hit_rects.remove(pos).rect;
                        self.thumb_rects.insert(entry_id, slot_rect);
                    }
                }

                let content_bottom = if filtered.is_empty() {
                    rect.height
                } else {
                    layout_content_bottom(&body_out) + pad_y
                };
                self.max_scroll = (content_bottom - rect.height).max(0.0);

                if self.pending_scroll_to_selected {
                    self.pending_scroll_to_selected = false;
                    if let Some(&(_, row_hit_id)) = self.row_hit_ids.get(self.selected_idx) {
                        if let Some(row_rect) = body_out
                            .hit_rects
                            .iter()
                            .find(|hr| hr.id == row_hit_id)
                            .map(|hr| hr.rect)
                        {
                            let top_edge = (row_rect.y - pad_y).max(0.0);
                            let bottom_edge = row_rect.y + row_rect.height + pad_y;
                            if top_edge < self.scroll_y {
                                self.scroll_y = top_edge;
                            } else if bottom_edge > self.scroll_y + rect.height {
                                self.scroll_y = (bottom_edge - rect.height).max(0.0);
                            }
                        }
                    }
                }

                self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);

                let dy = rect.y - self.scroll_y;
                body_out.apply_motion_transform(0.0, 0.0, rect.x, dy, 1.0, 1.0);
                for thumb_rect in self.thumb_rects.values_mut() {
                    thumb_rect.x += rect.x;
                    thumb_rect.y += dy;
                }

                self.body_layout = body_out;
                self.body_rect = Some(rect);
            }
            if text.atlas().generation() == gen_before {
                break;
            }
        }

        if self.max_scroll <= 0.0 {
            self.scrollbar_drag_grab_y = None;
            self.scrollbar_hovered = false;
        }
    }

    /// Recompute layout, upload any newly visible image thumbnails lazily, and paint the popup.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        history: &ClipboardHistory,
        theme: &ThemeConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) {
        self.thumb_textures
            .retain(|id, _| history.get(*id).is_some());

        self.layout(text, history, theme, phys_w, phys_h, scale);
        self.layout.paint(renderer, text);

        let Some(clip) = self.body_rect else {
            return;
        };

        renderer.set_clip(Some(clip));
        self.body_layout.paint(renderer, text);

        let s = self.last_scale.max(0.5);
        for (&entry_id, &slot_rect) in &self.thumb_rects {
            if slot_rect.y + slot_rect.height <= clip.y || slot_rect.y >= clip.y + clip.height {
                continue;
            }
            let Some(entry) = history.get(entry_id) else {
                continue;
            };
            let ClipboardPayload::Image { thumbnail: Some(thumb), .. } = &entry.payload else {
                continue;
            };

            if !self.thumb_textures.contains_key(&entry_id) {
                if let Ok(tex) =
                    renderer.upload_rgba_texture(thumb.width, thumb.height, &thumb.rgba)
                {
                    self.thumb_textures.insert(entry_id, tex);
                }
            }

            if let Some(tex) = self.thumb_textures.get(&entry_id) {
                let fitted = fit_aspect_rect(slot_rect, tex.width(), tex.height());
                renderer.draw_texture(fitted, 5.0 * s, tex, Rgba::rgb(0xFF, 0xFF, 0xFF));
            }
        }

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

#[allow(clippy::too_many_arguments)]
fn build_header(
    theme: &ThemeConfig,
    shown_count: usize,
    total_count: usize,
    has_unpinned: bool,
    hovered_action: &Option<ClipboardUiAction>,
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, ClipboardUiAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let count_label = if shown_count == total_count {
        format!("{total_count}")
    } else {
        format!("{shown_count}/{total_count}")
    };

    let title_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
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
            icon_node(GLYPH_CLIPBOARD, theme, 14.5 * s, theme.highlight),
            text_node("Clipboard History", theme, 13.5 * s, true, theme.text),
            pill_badge_node(
                &count_label,
                fade_rgba(theme.accent, 0.45),
                fade_rgba(theme.accent, 0.75),
                theme.secondary_text,
                theme,
                10.5 * s,
                s,
                border_w,
            ),
        ]),
    };

    let clear_hit_id = alloc_hit(next_hit_id, hit_map, ClipboardUiAction::ClearUnpinned);
    let clear_hovered = matches!(hovered_action, Some(ClipboardUiAction::ClearUnpinned));
    let (clear_fill, clear_border, clear_fg) = if !has_unpinned {
        (fade_rgba(theme.surface, 0.5), fade_rgba(theme.accent, 0.3), theme.muted)
    } else if clear_hovered {
        (fade_rgba(theme.danger, 0.2), fade_rgba(theme.danger, 0.65), theme.text)
    } else {
        (fade_rgba(theme.surface, 0.9), fade_rgba(theme.accent, 0.55), theme.secondary_text)
    };

    let clear_button = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(9.0 * s),
                right: LengthPercentage::length(9.0 * s),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::length(4.0 * s),
            },
            border: uniform_rect(border_w),
            gap: Size {
                width: LengthPercentage::length(5.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            clear_fill,
            7.0 * s,
            border_w,
            clear_border,
        )),
        hit_id: Some(clear_hit_id),
        content: UiContent::Container(vec![
            icon_node(GLYPH_CLEAR, theme, 11.5 * s, clear_fg),
            text_node("Clear", theme, 11.5 * s, true, clear_fg),
        ]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(42.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![title_group, clear_button]),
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
fn build_search_bar(
    theme: &ThemeConfig,
    search: &TextInput,
    search_hovered: bool,
    clear_search_hovered: bool,
    caret_visible: bool,
    inner_w: f32,
    s: f32,
    text: &mut TextEngine,
) -> UiNode {
    let outer_pad_x = 14.0 * s;
    let box_pad_x = 10.0 * s;
    let gap_x = 8.0 * s;
    let icon_size = 14.5 * s;
    let input_border_w = (1.5 * s).max(1.5);
    let caret_w = (1.5 * s).max(1.5);
    let clear_btn_dim = 18.0 * s;
    let icon_w = text
        .shape_line(GLYPH_SEARCH, &theme.font, icon_size, false, None)
        .width;
    let clear_reserve = if search.is_empty() { 0.0 } else { clear_btn_dim + gap_x };
    let avail_text_w = (inner_w
        - 2.0 * outer_pad_x
        - 2.0 * box_pad_x
        - 2.0 * input_border_w
        - icon_w
        - gap_x
        - clear_reserve
        - caret_w
        - 2.0 * s)
        .max(60.0 * s);

    let input_font_size = 13.0 * s;
    let caret_color = if caret_visible { theme.highlight } else { Rgba::new(0, 0, 0, 0) };
    let caret_bar = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(caret_w),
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
    };

    let text_children = if search.is_empty() {
        let placeholder = truncate_single_line_to_width(
            "Search clipboard history…",
            &theme.font,
            input_font_size,
            false,
            avail_text_w,
            text,
        );
        let mut placeholder_node =
            text_node(placeholder, theme, input_font_size, false, theme.muted);
        placeholder_node.style.margin.left = LengthPercentageAuto::length(2.0 * s);
        vec![caret_bar, placeholder_node]
    } else {
        let (before, after) = search.split_at_cursor();
        let (visible_before, visible_after) =
            fit_input_with_cursor(before, after, &theme.font, input_font_size, avail_text_w, text);
        let mut children = Vec::with_capacity(3);
        if !visible_before.is_empty() {
            children.push(text_node(visible_before, theme, input_font_size, false, theme.text));
        }
        children.push(caret_bar);
        if !visible_after.is_empty() {
            children.push(text_node(visible_after, theme, input_font_size, false, theme.text));
        }
        children
    };

    let border_color = if search_hovered || !search.is_empty() {
        theme.highlight
    } else {
        fade_rgba(theme.highlight, 0.8)
    };

    let mut box_children = vec![
        icon_node(GLYPH_SEARCH, theme, icon_size, theme.highlight),
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                flex_grow: 1.0,
                flex_shrink: 1.0,
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::ZERO,
                },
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
        box_children.push(UiNode {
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
            size: Size {
                width: Dimension::percent(1.0),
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
                width: LengthPercentage::length(gap_x),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            recessed_input_fill(theme.background),
            8.0 * s,
            input_border_w,
            border_color,
        )),
        hit_id: Some(HIT_SEARCH_BOX),
        content: UiContent::Container(box_children),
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
                height: Dimension::length(46.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(outer_pad_x),
                right: LengthPercentage::length(outer_pad_x),
                top: LengthPercentage::length(2.0 * s),
                bottom: LengthPercentage::length(10.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![input_box]),
    }
}

fn build_empty_state(theme: &ThemeConfig, has_query: bool, body_h: f32, s: f32) -> UiNode {
    let title = if has_query { "No matching entries" } else { "Clipboard history is empty" };
    let subtitle = if has_query {
        "Try a different search term or clear the filter"
    } else {
        "Copy text or images to see them here"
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
            icon_node(GLYPH_CLIPBOARD, theme, 24.0 * s, theme.muted),
            text_node(title, theme, 13.5 * s, true, theme.secondary_text),
            text_node(subtitle, theme, 11.5 * s, false, theme.muted),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_entries_list(
    theme: &ThemeConfig,
    entries: &[&ClipboardEntry],
    selected_idx: usize,
    copied_entry_id: Option<u64>,
    hovered_action: &Option<ClipboardUiAction>,
    row_w: f32,
    pad_left: f32,
    pad_y: f32,
    pad_right: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, ClipboardUiAction>,
    thumb_slots: &mut Vec<(HitId, u64)>,
    row_hit_ids: &mut Vec<(u64, HitId)>,
    text: &mut TextEngine,
) -> UiNode {
    let mut rows = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let row_hit_id = alloc_hit(next_hit_id, hit_map, ClipboardUiAction::Select(entry.id));
        row_hit_ids.push((entry.id, row_hit_id));

        let is_copied = copied_entry_id == Some(entry.id);
        let is_selected = idx == selected_idx;
        let is_hovered = !is_selected
            && matches!(hovered_action, Some(ClipboardUiAction::Select(id)) if *id == entry.id);

        rows.push(build_entry_row(
            theme,
            entry,
            row_hit_id,
            is_selected,
            is_hovered,
            is_copied,
            hovered_action,
            row_w,
            s,
            border_w,
            next_hit_id,
            hit_map,
            thumb_slots,
            text,
        ));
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
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(rows),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_entry_row(
    theme: &ThemeConfig,
    entry: &ClipboardEntry,
    row_hit_id: HitId,
    is_selected: bool,
    is_hovered: bool,
    is_copied: bool,
    hovered_action: &Option<ClipboardUiAction>,
    row_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, ClipboardUiAction>,
    thumb_slots: &mut Vec<(HitId, u64)>,
    text: &mut TextEngine,
) -> UiNode {
    let row_pad_x = 10.0 * s;
    let row_pad_y = 8.0 * s;
    let row_gap = 10.0 * s;
    let btn_dim = 26.0 * s;
    let btn_gap = 4.0 * s;
    let actions_w = btn_dim * 2.0 + btn_gap;

    let (row_fill, row_border_color) = if is_copied {
        (fade_rgba(theme.success, 0.18), theme.success)
    } else if is_selected {
        (theme.accent, fade_rgba(theme.highlight, 0.75))
    } else if is_hovered {
        (fade_rgba(theme.surface, 0.95), fade_rgba(theme.accent, 0.65))
    } else if entry.pinned {
        (fade_rgba(theme.surface, 0.75), fade_rgba(theme.highlight, 0.38))
    } else {
        (fade_rgba(theme.surface, 0.6), fade_rgba(theme.accent, 0.35))
    };

    let content_avail_w =
        (row_w - 2.0 * row_pad_x - 2.0 * border_w - row_gap - actions_w).max(60.0 * s);

    let main_content = match &entry.payload {
        ClipboardPayload::Text { text: full_text, preview } => {
            let line_source =
                if full_text.trim().is_empty() { preview.as_str() } else { full_text.as_ref() };
            let pin_prefix_w = if entry.pinned { 18.0 * s } else { 0.0 };
            let text_w = (content_avail_w - pin_prefix_w).max(40.0 * s);
            let lines = wrap_two_lines_to_width(
                line_source,
                &theme.font,
                12.5 * s,
                is_selected,
                text_w,
                text,
            );
            let text_nodes: Vec<UiNode> = if lines.is_empty() {
                vec![text_node("(whitespace)", theme, 12.5 * s, is_selected, theme.muted)]
            } else {
                lines
                    .into_iter()
                    .map(|line| text_node(line, theme, 12.5 * s, is_selected, theme.text))
                    .collect()
            };

            let lines_col = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    justify_content: JustifyContent::CENTER,
                    flex_grow: 1.0,
                    flex_shrink: 1.0,
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(2.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(text_nodes),
            };

            let mut children = Vec::new();
            if entry.pinned {
                children.push(icon_node(GLYPH_PIN, theme, 12.0 * s, theme.highlight));
            }
            children.push(lines_col);

            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_grow: 1.0,
                    flex_shrink: 1.0,
                    gap: Size {
                        width: LengthPercentage::length(6.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(children),
            }
        }
        ClipboardPayload::Image { mime, backing, width, height, thumbnail } => {
            let thumb_dim = 46.0 * s;
            let thumb_hit_id = HitId(*next_hit_id);
            *next_hit_id += 1;
            thumb_slots.push((thumb_hit_id, entry.id));

            let thumb_content = if thumbnail.is_some() {
                Vec::new()
            } else {
                vec![icon_node(GLYPH_IMAGE, theme, 18.0 * s, theme.muted)]
            };

            let thumb_slot = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    justify_content: JustifyContent::CENTER,
                    align_items: AlignItems::CENTER,
                    flex_shrink: 0.0,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::length(thumb_dim),
                        height: Dimension::length(thumb_dim),
                    },
                    border: uniform_rect(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.background,
                    7.0 * s,
                    border_w,
                    fade_rgba(theme.accent, 0.55),
                )),
                hit_id: Some(thumb_hit_id),
                content: UiContent::Container(thumb_content),
            };

            let meta_w = (content_avail_w - thumb_dim - row_gap).max(40.0 * s);
            let dim_label = truncate_single_line_to_width(
                &format!("{width}×{height}  •  {}", format_byte_size(backing.len())),
                &theme.font,
                12.5 * s,
                true,
                meta_w,
                text,
            );
            let mime_badge = short_mime_badge(mime);
            let mut badge_row = vec![pill_badge_node(
                &mime_badge,
                fade_rgba(theme.highlight, 0.18),
                fade_rgba(theme.highlight, 0.5),
                theme.highlight,
                theme,
                10.0 * s,
                s,
                border_w,
            )];
            if entry.pinned {
                badge_row.push(pill_badge_node(
                    &format!("{GLYPH_PIN} Pinned"),
                    fade_rgba(theme.accent, 0.55),
                    fade_rgba(theme.highlight, 0.45),
                    theme.text,
                    theme,
                    10.0 * s,
                    s,
                    border_w,
                ));
            }

            let meta_col = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    justify_content: JustifyContent::CENTER,
                    flex_grow: 1.0,
                    flex_shrink: 1.0,
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(4.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    text_node(dim_label, theme, 12.5 * s, true, theme.text),
                    UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            align_items: AlignItems::CENTER,
                            gap: Size {
                                width: LengthPercentage::length(6.0 * s),
                                height: LengthPercentage::ZERO,
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(badge_row),
                    },
                ]),
            };

            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_grow: 1.0,
                    flex_shrink: 1.0,
                    gap: Size {
                        width: LengthPercentage::length(row_gap),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![thumb_slot, meta_col]),
            }
        }
    };

    let pin_action = ClipboardUiAction::TogglePin(entry.id);
    let pin_hovered = hovered_action.as_ref() == Some(&pin_action);
    let pin_hit_id = alloc_hit(next_hit_id, hit_map, pin_action);
    let (pin_fill, pin_border, pin_fg) = if entry.pinned {
        (fade_rgba(theme.highlight, 0.22), fade_rgba(theme.highlight, 0.65), theme.highlight)
    } else if pin_hovered {
        (fade_rgba(theme.accent, 0.7), fade_rgba(theme.highlight, 0.5), theme.text)
    } else {
        (fade_rgba(theme.background, 0.55), fade_rgba(theme.accent, 0.4), theme.muted)
    };
    let pin_btn = build_icon_button(
        theme, GLYPH_PIN, btn_dim, pin_fill, pin_border, pin_fg, pin_hit_id, s, border_w,
    );

    let delete_action = ClipboardUiAction::Delete(entry.id);
    let delete_hovered = hovered_action.as_ref() == Some(&delete_action);
    let delete_hit_id = alloc_hit(next_hit_id, hit_map, delete_action);
    let (del_fill, del_border, del_fg) = if delete_hovered {
        (fade_rgba(theme.danger, 0.22), fade_rgba(theme.danger, 0.65), theme.danger)
    } else {
        (fade_rgba(theme.background, 0.55), fade_rgba(theme.accent, 0.4), theme.muted)
    };
    let delete_btn = build_icon_button(
        theme,
        GLYPH_DELETE,
        btn_dim,
        del_fill,
        del_border,
        del_fg,
        delete_hit_id,
        s,
        border_w,
    );

    let actions_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(btn_gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![pin_btn, delete_btn]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            min_size: Size {
                width: LengthPercentageAuto::auto(),
                height: LengthPercentageAuto::length(46.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(row_pad_x),
                right: LengthPercentage::length(row_pad_x),
                top: LengthPercentage::length(row_pad_y),
                bottom: LengthPercentage::length(row_pad_y),
            },
            border: uniform_rect(border_w),
            gap: Size {
                width: LengthPercentage::length(row_gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            row_fill,
            9.0 * s,
            border_w,
            row_border_color,
        )),
        hit_id: Some(row_hit_id),
        content: UiContent::Container(vec![main_content, actions_group]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_icon_button(
    theme: &ThemeConfig,
    glyph: &str,
    dim: f32,
    fill: Rgba,
    border_color: Rgba,
    fg: Rgba,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(dim),
                height: Dimension::length(dim),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border_color)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![icon_node(glyph, theme, 12.5 * s, fg)]),
    }
}

fn build_footer(theme: &ThemeConfig, copied_active: bool, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(32.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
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
        content: UiContent::Container(vec![
            if copied_active {
                text_node("Copied ✓", theme, 11.5 * s, true, theme.success)
            } else {
                text_node(
                    "Click/↵ Copy   ↑↓ Navigate   Del Delete",
                    theme,
                    11.0 * s,
                    false,
                    theme.secondary_text,
                )
            },
            text_node("Esc Close", theme, 11.0 * s, false, theme.muted),
        ]),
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

#[allow(clippy::too_many_arguments)]
fn pill_badge_node(
    label: &str,
    fill: Rgba,
    border_color: Rgba,
    text_color: Rgba,
    theme: &ThemeConfig,
    font_size_px: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(7.0 * s),
                right: LengthPercentage::length(7.0 * s),
                top: LengthPercentage::length(2.0 * s),
                bottom: LengthPercentage::length(2.0 * s),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            999.0 * s,
            border_w,
            border_color,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            font_size_px,
            true,
            text_color,
        )]),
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
    hit_map: &mut HashMap<HitId, ClipboardUiAction>,
    action: ClipboardUiAction,
) -> HitId {
    let id = HitId(*next_hit_id);
    *next_hit_id += 1;
    hit_map.insert(id, action);
    id
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn fit_aspect_rect(slot: RectF, src_w: u32, src_h: u32) -> RectF {
    if src_w == 0 || src_h == 0 || slot.width <= 0.0 || slot.height <= 0.0 {
        return slot;
    }
    let scale = (slot.width / src_w as f32).min(slot.height / src_h as f32);
    let w = (src_w as f32 * scale).max(1.0);
    let h = (src_h as f32 * scale).max(1.0);
    RectF {
        x: slot.x + (slot.width - w) * 0.5,
        y: slot.y + (slot.height - h) * 0.5,
        width: w,
        height: h,
    }
}

fn layout_content_bottom(layout: &LayoutOutput) -> f32 {
    let mut bottom = 0.0_f32;
    for op in &layout.draw_ops {
        let op_bottom = match op {
            DrawOp::RoundedRect { rect, .. }
            | DrawOp::Gradient { rect, .. }
            | DrawOp::SvgIcon { rect, .. } => rect.y + rect.height,
            DrawOp::Text { y, shaped, .. } => y + shaped.height,
        };
        if op_bottom > bottom {
            bottom = op_bottom;
        }
    }
    for hr in &layout.hit_rects {
        let hr_bottom = hr.rect.y + hr.rect.height;
        if hr_bottom > bottom {
            bottom = hr_bottom;
        }
    }
    bottom
}

fn short_mime_badge(mime: &str) -> String {
    let sub = mime.split('/').nth(1).unwrap_or(mime);
    let clean = sub.split(';').next().unwrap_or(sub).trim();
    if clean.is_empty() {
        "IMG".to_string()
    } else {
        clean.to_uppercase()
    }
}

fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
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

fn wrap_two_lines_to_width(
    raw: &str,
    font: &str,
    font_size_px: f32,
    bold: bool,
    max_width: f32,
    text: &mut TextEngine,
) -> Vec<String> {
    let logical_lines: Vec<String> = raw
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    if logical_lines.is_empty() {
        return Vec::new();
    }
    if max_width <= 0.0 {
        return logical_lines.into_iter().take(2).collect();
    }

    let mut out = Vec::with_capacity(2);
    let mut idx = 0_usize;

    while idx < logical_lines.len() && out.len() < 2 {
        let line = &logical_lines[idx];
        let remaining_logical_lines = logical_lines.len() - idx - 1;

        if out.len() == 1 {
            // Second (final) display line: fit as much as possible and append '…' if anything remains.
            if remaining_logical_lines == 0
                && text.shape_line(line, font, font_size_px, bold, None).width <= max_width
            {
                out.push(line.clone());
            } else {
                let fitted =
                    truncate_single_line_to_width(line, font, font_size_px, bold, max_width, text);
                let with_ellipsis = if fitted.ends_with('…') {
                    fitted
                } else {
                    truncate_single_line_to_width(
                        &format!("{fitted} …"),
                        font,
                        font_size_px,
                        bold,
                        max_width,
                        text,
                    )
                };
                out.push(with_ellipsis);
            }
            break;
        }

        // First display line: if it fits cleanly, push it and advance to the next logical line.
        if text.shape_line(line, font, font_size_px, bold, None).width <= max_width {
            out.push(line.clone());
            idx += 1;
            continue;
        }

        // Otherwise split the first logical line at max_width, wrapping the remainder onto line 2.
        let (head, tail) = split_fitting_prefix(line, font, font_size_px, bold, max_width, text);
        out.push(head);
        let rest = if remaining_logical_lines > 0 {
            format!("{tail} {}", logical_lines[idx + 1..].join(" "))
        } else {
            tail
        };
        if !rest.is_empty() {
            out.push(truncate_single_line_to_width(
                &rest,
                font,
                font_size_px,
                bold,
                max_width,
                text,
            ));
        }
        break;
    }

    out
}

fn split_fitting_prefix(
    line: &str,
    font: &str,
    font_size_px: f32,
    bold: bool,
    max_width: f32,
    text: &mut TextEngine,
) -> (String, String) {
    let chars: Vec<char> = line.chars().collect();
    let mut lo = 1_usize.min(chars.len());
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect();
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

    // Prefer breaking on a space boundary if one exists inside the fitting prefix.
    let mut split_at = lo;
    if split_at < chars.len() && !chars[split_at].is_whitespace() {
        if let Some(space_pos) = chars[..split_at].iter().rposition(|c| c.is_whitespace()) {
            if space_pos > 0 {
                split_at = space_pos;
            }
        }
    }

    let head: String = chars[..split_at]
        .iter()
        .collect::<String>()
        .trim_end()
        .to_string();
    let tail: String = chars[split_at..]
        .iter()
        .collect::<String>()
        .trim_start()
        .to_string();
    (head, tail)
}

fn fit_input_with_cursor(
    before: &str,
    after: &str,
    font: &str,
    font_size_px: f32,
    max_width: f32,
    text: &mut TextEngine,
) -> (String, String) {
    let before_w = text
        .shape_line(before, font, font_size_px, false, None)
        .width;
    let after_w = text
        .shape_line(after, font, font_size_px, false, None)
        .width;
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

    let tail_before: String = before_chars[before_start..].iter().collect();
    let visible_before = if before_start > 0 { format!("…{tail_before}") } else { tail_before };
    let used_w = text
        .shape_line(&visible_before, font, font_size_px, false, None)
        .width;

    let mut lo = 0_usize;
    let mut hi = after_chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let head: String = after_chars[..mid].iter().collect();
        let candidate = if mid < after_chars.len() { format!("{head}…") } else { head };
        let cand_w = text
            .shape_line(&candidate, font, font_size_px, false, None)
            .width;
        if used_w + cand_w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let head_after: String = after_chars[..lo].iter().collect();
    let visible_after = if lo < after_chars.len() {
        let ellip_cand = format!("{head_after}…");
        let ellip_w = text
            .shape_line(&ellip_cand, font, font_size_px, false, None)
            .width;
        if used_w + ellip_w <= max_width {
            ellip_cand
        } else {
            String::new()
        }
    } else {
        head_after
    };
    (visible_before, visible_after)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use {super::*, crate::clipboard::ThumbnailRgba};

    const NO_MODS: KeyModifiers =
        KeyModifiers { ctrl: false, alt: false, shift: false, logo: false };

    fn rect_center(rect: RectF) -> (f32, f32) {
        (rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)
    }

    #[test]
    fn clipboard_view_filters_navigates_and_emits_select_pin_delete() {
        let mut history = ClipboardHistory::new(20, 8 * 1024 * 1024);
        let id_old = history
            .insert(
                ClipboardPayload::text(
                    "First line of a very long copied snippet\nSecond line of text\nThird line should truncate",
                ),
                100,
            )
            .expect("insert old text");
        let id_img = history
            .insert(
                ClipboardPayload::image(
                    "image/png",
                    Arc::from(vec![1_u8, 2, 3, 4]),
                    1280,
                    720,
                    Some(ThumbnailRgba {
                        width: 48,
                        height: 27,
                        rgba: Arc::from(vec![255_u8; 48 * 27 * 4]),
                    }),
                ),
                200,
            )
            .expect("insert image");
        let id_new = history
            .insert(ClipboardPayload::text("cargo test --lib clipboard"), 300)
            .expect("insert new text");
        assert_eq!(history.toggle_pin(id_img), Some(true));

        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = ClipboardView::new();
        assert_eq!(view.search_query(), "");

        view.layout(
            &mut text,
            &history,
            &theme,
            CLIPBOARD_LOGICAL_W as f32,
            CLIPBOARD_LOGICAL_H as f32,
            1.0,
        );

        // Verify all outer and body draw ops fit inside the popup bounds.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(
                    rect.x >= -0.5
                        && rect.y >= -0.5
                        && rect.x + rect.width <= CLIPBOARD_LOGICAL_W as f32 + 0.5
                        && rect.y + rect.height <= CLIPBOARD_LOGICAL_H as f32 + 0.5,
                    "outer draw op out of bounds: {rect:?}"
                );
            }
        }

        // Verify 2-line wrapping truncates the 3-line text entry to at most 2 lines with ellipsis.
        let wrapped = wrap_two_lines_to_width(
            "First line of a very long copied snippet\nSecond line of text\nThird line should truncate",
            &theme.font,
            12.5,
            false,
            280.0,
            &mut text,
        );
        assert_eq!(wrapped.len(), 2);
        assert!(wrapped[1].ends_with('…'), "expected ellipsis on line 2: {wrapped:?}");

        // Hit-test "Clear" button in header.
        let clear_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| view.hit_map.get(&hr.id) == Some(&ClipboardUiAction::ClearUnpinned))
            .map(|hr| hr.rect)
            .expect("clear button hit rect");
        let (cx, cy) = rect_center(clear_rect);
        assert_eq!(view.hit_test(cx, cy), Some(ClipboardUiAction::ClearUnpinned));

        // Hit-test row body, Pin button, Delete button, and image thumbnail slot.
        let new_row_rect = view
            .body_layout()
            .hit_rects
            .iter()
            .find(|hr| view.hit_map.get(&hr.id) == Some(&ClipboardUiAction::Select(id_new)))
            .map(|hr| hr.rect)
            .expect("newest row hit rect");
        let (rx, ry) = rect_center(new_row_rect);
        assert_eq!(view.hit_test(rx, ry), Some(ClipboardUiAction::Select(id_new)));

        let pin_rect = view
            .body_layout()
            .hit_rects
            .iter()
            .find(|hr| view.hit_map.get(&hr.id) == Some(&ClipboardUiAction::TogglePin(id_new)))
            .map(|hr| hr.rect)
            .expect("pin button hit rect");
        let (px, py) = rect_center(pin_rect);
        assert_eq!(view.hit_test(px, py), Some(ClipboardUiAction::TogglePin(id_new)));

        let del_rect = view
            .body_layout()
            .hit_rects
            .iter()
            .find(|hr| view.hit_map.get(&hr.id) == Some(&ClipboardUiAction::Delete(id_old)))
            .map(|hr| hr.rect)
            .expect("delete button hit rect");
        let (dx, dy) = rect_center(del_rect);
        assert_eq!(view.hit_test(dx, dy), Some(ClipboardUiAction::Delete(id_old)));

        let thumb_rect = *view
            .thumb_rects
            .get(&id_img)
            .expect("image entry thumbnail slot rect");
        let (tx, ty) = rect_center(thumb_rect);
        assert_eq!(view.hit_test(tx, ty), Some(ClipboardUiAction::Select(id_img)));

        // Keyboard navigation across visible IDs (newest-first order).
        let all_ids = [id_new, id_img, id_old];
        assert_eq!(view.selected_idx(), 0);
        assert_eq!(view.handle_key(XKB_KEY_UP, "", NO_MODS, &all_ids), ClipboardKeyOutcome::None);
        assert_eq!(
            view.handle_key(XKB_KEY_DOWN, "", NO_MODS, &all_ids),
            ClipboardKeyOutcome::Redraw
        );
        assert_eq!(view.selected_idx(), 1);
        assert_eq!(
            view.handle_key(XKB_KEY_RETURN, "\r", NO_MODS, &all_ids),
            ClipboardKeyOutcome::Action(ClipboardUiAction::Select(id_img))
        );

        // Delete with empty search emits Delete(selected_id).
        assert_eq!(
            view.handle_key(XKB_KEY_DELETE, "", NO_MODS, &all_ids),
            ClipboardKeyOutcome::Action(ClipboardUiAction::Delete(id_img))
        );

        // Typing into search updates query, resets selection to 0, and Delete edits search instead.
        assert_eq!(view.handle_key(0x0070, "p", NO_MODS, &all_ids), ClipboardKeyOutcome::Redraw);
        assert_eq!(view.handle_key(0x006e, "n", NO_MODS, &all_ids), ClipboardKeyOutcome::Redraw);
        assert_eq!(view.handle_key(0x0067, "g", NO_MODS, &all_ids), ClipboardKeyOutcome::Redraw);
        assert_eq!(view.search_query(), "png");
        assert_eq!(view.selected_idx(), 0);

        let filtered_ids: Vec<u64> = history
            .filter(view.search_query())
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(filtered_ids, vec![id_img]);

        // Move cursor left and forward-delete 'g' via XKB_KEY_DELETE while search is non-empty.
        assert_eq!(
            view.handle_key(0xff51, "", NO_MODS, &filtered_ids),
            ClipboardKeyOutcome::Redraw
        );
        assert_eq!(
            view.handle_key(XKB_KEY_DELETE, "", NO_MODS, &filtered_ids),
            ClipboardKeyOutcome::Redraw
        );
        assert_eq!(view.search_query(), "pn");

        // Escape emits Close.
        assert_eq!(
            view.handle_key(XKB_KEY_ESCAPE, "\x1b", NO_MODS, &filtered_ids),
            ClipboardKeyOutcome::Action(ClipboardUiAction::Close)
        );

        // Scrolling with overflowing entries and reset() behavior.
        let mut many = ClipboardHistory::new(50, 8 * 1024 * 1024);
        for i in 0..20 {
            many.insert(ClipboardPayload::text(format!("clipboard item #{i}")), 1000 + i);
        }
        view.reset();
        assert_eq!(view.search_query(), "");
        view.layout(
            &mut text,
            &many,
            &theme,
            CLIPBOARD_LOGICAL_W as f32,
            CLIPBOARD_LOGICAL_H as f32,
            1.0,
        );
        assert!(view.scroll_by(80.0));
        assert!(view.scroll_y() > 0.0);
        assert!(view.scroll_by(-10_000.0));
        assert_eq!(view.scroll_y(), 0.0);

        view.reset();
        assert_eq!(view.search_query(), "");
        assert_eq!(view.scroll_y(), 0.0);
        assert_eq!(view.selected_idx(), 0);
    }

    #[test]
    fn scrollbar_drag_and_track_jump_work() {
        let mut many = ClipboardHistory::new(50, 8 * 1024 * 1024);
        for i in 0..24 {
            many.insert(ClipboardPayload::text(format!("clipboard entry #{i}")), 1000 + i);
        }

        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = ClipboardView::new();
        view.layout(
            &mut text,
            &many,
            &theme,
            CLIPBOARD_LOGICAL_W as f32,
            CLIPBOARD_LOGICAL_H as f32,
            1.0,
        );

        let (hit_rect, thumb_rect, pad, track_h) =
            view.scrollbar_geometry().expect("scrollbar geometry");
        let (sx, sy) = rect_center(thumb_rect);
        assert!(view.is_over_scrollbar(sx, sy));
        assert_eq!(view.hit_test(sx, sy), None);

        assert!(view.begin_scrollbar_drag(sx, sy));
        assert!(view.is_dragging_scrollbar());

        let bottom_y = hit_rect.y + pad + track_h;
        assert!(view.drag_scrollbar_to(bottom_y));
        assert!(view.scroll_y() > 0.0);
        assert!((view.scroll_y() - view.max_scroll).abs() < 1e-2);

        assert!(view.end_scrollbar_drag());
        assert!(!view.is_dragging_scrollbar());

        // Track click near the top jumps scroll_y back near 0.
        let top_x = hit_rect.x + hit_rect.width * 0.5;
        let top_y = hit_rect.y + pad + 1.0;
        assert!(view.begin_scrollbar_drag(top_x, top_y));
        assert!(view.scroll_y() < view.max_scroll * 0.25);
        assert!(view.end_scrollbar_drag());
    }

    #[test]
    fn search_box_hover_clear_button_and_caret_visibility_work() {
        let mut history = ClipboardHistory::new(20, 8 * 1024 * 1024);
        history.insert(ClipboardPayload::text("alpha item"), 100);
        history.insert(ClipboardPayload::text("beta item"), 200);

        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let mut view = ClipboardView::new();

        assert!(view.caret_visible());
        assert!(view.set_caret_visible(false));
        assert!(!view.set_caret_visible(false));
        assert!(!view.caret_visible());
        assert!(view.set_caret_visible(true));
        assert!(view.caret_visible());

        view.layout(
            &mut text,
            &history,
            &theme,
            CLIPBOARD_LOGICAL_W as f32,
            CLIPBOARD_LOGICAL_H as f32,
            1.0,
        );

        let search_rect = view.search_box_rect.expect("search box rect");
        let (sbx, sby) = rect_center(search_rect);
        assert!(view.is_over_search_box(sbx, sby));
        assert!(!view.is_over_clear_search(sbx, sby));
        assert!(view.clear_search_rect.is_none());
        assert!(!view.clear_search());

        let ids: Vec<u64> = history.filter("").into_iter().map(|e| e.id).collect();
        assert_eq!(view.handle_key(0x0061, "a", NO_MODS, &ids), ClipboardKeyOutcome::Redraw);
        assert_eq!(view.search_query(), "a");
        view.layout(
            &mut text,
            &history,
            &theme,
            CLIPBOARD_LOGICAL_W as f32,
            CLIPBOARD_LOGICAL_H as f32,
            1.0,
        );

        let clear_rect = view
            .clear_search_rect
            .expect("clear search rect when non-empty");
        let (cx, cy) = rect_center(clear_rect);
        assert!(view.is_over_clear_search(cx, cy));
        assert!(!view.is_over_search_box(cx, cy));
        assert!(view.set_hover(cx, cy));
        assert!(view.clear_search_hovered);
        assert!(!view.search_hovered);

        assert!(view.clear_search());
        assert_eq!(view.search_query(), "");
        assert_eq!(view.scroll_y(), 0.0);
        assert!(view.caret_visible());
        assert!(view.clear_search_rect.is_none());
        assert!(!view.clear_search_hovered);
    }
}
