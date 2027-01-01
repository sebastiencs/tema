use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Position, Size, Style,
};

use crate::{
    config::{AnimationStyle, LauncherLayout, Rgba, ShellConfig, ThemeConfig},
    launcher::{
        state::{
            BENTO_GRID_COLUMNS, BENTO_GRID_MAX_TILES, BENTO_LIST_MAX_VISIBLE_ROWS,
            MINIMAL_MAX_VISIBLE_ROWS, SPLIT_MAX_QUICK_ACTIONS, SPLIT_MAX_VISIBLE_ROWS,
        },
        EffectiveMode, LauncherItem, LauncherItemKind, LauncherSection, LauncherState,
    },
    render::{GlesRenderer, GlesTexture, RoundedRectStyle, TextEngine},
    ui::{
        anim::MotionFloat,
        layout::{
            compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
            UiNode,
        },
    },
};

pub const LAUNCHER_PALETTE_W: u32 = 620;
pub const LAUNCHER_PALETTE_H: u32 = 480;
pub const PALETTE_MAX_VISIBLE_ROWS: usize = 6;
pub const LAUNCHER_SPLIT_W: u32 = 760;
pub const LAUNCHER_SPLIT_H: u32 = 440;
pub const LAUNCHER_BENTO_W: u32 = 660;
pub const LAUNCHER_BENTO_H: u32 = 480;
pub const LAUNCHER_MINIMAL_W: u32 = 480;
pub const LAUNCHER_MINIMAL_H: u32 = 360;

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);
const DEFAULT_ICON_CACHE_ENTRIES: usize = 128;
const ICON_SIZE_PX: u32 = 64;

/// Return the logical `(width, height)` for the given [`LauncherLayout`].
pub fn launcher_logical_size(layout: LauncherLayout) -> (u32, u32) {
    match layout {
        LauncherLayout::Palette => (LAUNCHER_PALETTE_W, LAUNCHER_PALETTE_H),
        LauncherLayout::Split => (LAUNCHER_SPLIT_W, LAUNCHER_SPLIT_H),
        LauncherLayout::Bento => (LAUNCHER_BENTO_W, LAUNCHER_BENTO_H),
        LauncherLayout::Minimal => (LAUNCHER_MINIMAL_W, LAUNCHER_MINIMAL_H),
    }
}

/// Interactive hit-test action emitted by [`LauncherView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LauncherUiAction {
    SelectAndActivate(usize),
    ActivateDesktopAction(usize),
    SelectBentoTab(EffectiveMode),
}

/// Lazy GPU texture cache for launcher icons with negative caching and bounded eviction.
pub struct LauncherIconCache {
    textures: HashMap<String, Option<GlesTexture>>,
    max_entries: usize,
}

impl Default for LauncherIconCache {
    fn default() -> Self {
        Self::new()
    }
}

impl LauncherIconCache {
    /// Create an empty [`LauncherIconCache`] capped at 128 entries.
    pub fn new() -> Self {
        Self {
            textures: HashMap::new(),
            max_entries: DEFAULT_ICON_CACHE_ENTRIES,
        }
    }

    /// Look up `icon_name` in cache or decode and upload it on demand (caching misses as `None`).
    pub fn get_or_load(
        &mut self,
        renderer: &mut GlesRenderer,
        icon_name: &str,
    ) -> Option<&GlesTexture> {
        if self.textures.contains_key(icon_name) {
            return self
                .textures
                .get(icon_name)
                .and_then(|entry| entry.as_ref());
        }

        if self.textures.len() >= self.max_entries {
            self.textures.clear();
        }

        let uploaded = crate::icons::load_icon(icon_name, ICON_SIZE_PX, None).and_then(|decoded| {
            renderer
                .upload_rgba_texture(decoded.width, decoded.height, &decoded.rgba)
                .ok()
        });
        self.textures.insert(icon_name.to_string(), uploaded);
        self.textures
            .get(icon_name)
            .and_then(|entry| entry.as_ref())
    }

    /// Drop all cached GPU textures and negative cache entries.
    pub fn clear(&mut self) {
        self.textures.clear();
    }
}

/// GPU-rendered Command Palette launcher view backed by `taffy`.
pub struct LauncherView {
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, LauncherUiAction>,
    icon_slots: Vec<(HitId, Option<String>, String)>,
    popover_hit_id: Option<HitId>,
    hover_item: Option<usize>,
    open_anim: MotionFloat,
    closing: bool,
}

impl Default for LauncherView {
    fn default() -> Self {
        Self::new()
    }
}

impl LauncherView {
    /// Create a settled [`LauncherView`].
    pub fn new() -> Self {
        Self {
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            icon_slots: Vec::new(),
            popover_hit_id: None,
            hover_item: None,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            closing: false,
        }
    }

    /// Start the open animation from `0.0 -> 1.0` with `style` at `now`.
    pub fn start_open(&mut self, style: AnimationStyle, now: Instant) {
        self.closing = false;
        self.hover_item = None;
        self.open_anim.set_style(style);
        self.open_anim.snap(0.0);
        self.open_anim.set_target(1.0, now);
    }

    /// Start the close animation toward `0.0` with `style` at `now`.
    pub fn start_close(&mut self, style: AnimationStyle, now: Instant) {
        self.closing = true;
        self.open_anim.set_style(style);
        self.open_anim.set_target(0.0, now);
    }

    /// Advance the open/close animation to `now`, returning `true` while still active or changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.open_anim.step(now) || self.open_anim.is_active()
    }

    /// Whether the launcher is currently closing.
    pub fn is_closing(&self) -> bool {
        self.closing
    }

    /// Whether the close animation has finished and settled near `0.0`.
    pub fn close_complete(&self) -> bool {
        self.closing && !self.open_anim.is_active() && self.open_anim.value() <= 0.01
    }

    /// Update the hovered result row from physical pointer coordinates, returning `true` if changed.
    pub fn set_hover(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next = match self.hit_test(phys_x, phys_y) {
            Some(LauncherUiAction::SelectAndActivate(idx)) => Some(idx),
            _ => None,
        };
        if self.hover_item == next {
            return false;
        }
        self.hover_item = next;
        true
    }

    /// Clear any active row hover on pointer leave, returning `true` if hover was set.
    pub fn clear_hover(&mut self) -> bool {
        self.hover_item.take().is_some()
    }

    /// Hit-test interactive targets at `(phys_x, phys_y)`, skipping unmapped icon-slot rects
    /// and blocking fallthrough behind an open actions popover.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<LauncherUiAction> {
        for hr in self.last_layout.hit_rects.iter().rev() {
            let inside = phys_x >= hr.rect.x
                && phys_x < hr.rect.x + hr.rect.width
                && phys_y >= hr.rect.y
                && phys_y < hr.rect.y + hr.rect.height;
            if !inside {
                continue;
            }
            if Some(hr.id) == self.popover_hit_id {
                return None;
            }
            if let Some(action) = self.hit_actions.get(&hr.id).copied() {
                return Some(action);
            }
        }
        None
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Compute the active launcher layout's `taffy` tree for `(phys_w, phys_h)` at `scale`.
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        state: &LauncherState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        self.hit_actions.clear();
        self.icon_slots.clear();
        self.popover_hit_id = None;

        let theme = &config.theme;
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let border_w = (1.0 * s).max(1.0);
        let inner_w = (w - 2.0 * border_w).max(80.0);
        let mut next_hit_id = 1u64;

        let root = match config.launcher.layout {
            LauncherLayout::Palette => build_palette_root(
                theme,
                state,
                self.hover_item,
                w,
                h,
                inner_w,
                s,
                border_w,
                &mut self.popover_hit_id,
                &mut next_hit_id,
                &mut self.hit_actions,
                &mut self.icon_slots,
                text,
            ),
            LauncherLayout::Split => build_split_root(
                theme,
                state,
                self.hover_item,
                w,
                h,
                inner_w,
                s,
                border_w,
                &mut next_hit_id,
                &mut self.hit_actions,
                &mut self.icon_slots,
                text,
            ),
            LauncherLayout::Bento => build_bento_root(
                theme,
                state,
                self.hover_item,
                w,
                h,
                inner_w,
                s,
                border_w,
                &mut next_hit_id,
                &mut self.hit_actions,
                &mut self.icon_slots,
                text,
            ),
            LauncherLayout::Minimal => build_minimal_root(
                theme,
                state,
                self.hover_item,
                w,
                h,
                inner_w,
                s,
                border_w,
                &mut next_hit_id,
                &mut self.hit_actions,
                &mut self.icon_slots,
                text,
            ),
        };

        self.last_layout = compute_layout(&root, w, h, text);

        let t = self.open_anim.value().clamp(0.0, 1.0);
        if (t - 1.0).abs() > 1e-4 {
            self.last_layout.apply_motion_transform(
                w,
                h,
                0.0,
                (1.0 - t) * -10.0 * s,
                0.96 + 0.04 * t,
                t,
            );
        }
    }

    /// Recompute layout, paint all nodes, and render cached icons or monograms.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        state: &LauncherState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        icons: &mut LauncherIconCache,
    ) {
        self.layout(config, state, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);

        let s = scale.max(0.5);
        let t = self.open_anim.value().clamp(0.0, 1.0);
        let alpha = (t * 255.0).round().clamp(0.0, 255.0) as u8;
        if alpha == 0 {
            return;
        }
        let anim_scale = 0.96 + 0.04 * t;

        let gen_before_monograms = text.atlas().generation();
        let mut pending_monograms = Vec::new();
        for (slot_id, icon_name, monogram) in &self.icon_slots {
            let Some(rect) = self
                .last_layout
                .hit_rects
                .iter()
                .find(|hr| hr.id == *slot_id)
                .map(|hr| hr.rect)
            else {
                continue;
            };

            if let Some(name) = icon_name.as_deref() {
                if let Some(tex) = icons.get_or_load(renderer, name) {
                    renderer.draw_texture(
                        rect,
                        6.0 * s * anim_scale,
                        tex,
                        Rgba::new(255, 255, 255, alpha),
                    );
                    continue;
                }
            }

            if !monogram.is_empty() {
                let font_size = (rect.height * 0.45).max(6.0);
                let shaped = text.shape_line(monogram, &config.theme.font, font_size, true, None);
                let gx = rect.x + (rect.width - shaped.width) * 0.5;
                let gy = rect.y + (rect.height - shaped.height) * 0.5;
                pending_monograms.push((gx, gy, monogram.as_str(), font_size, shaped));
            }
        }

        if !pending_monograms.is_empty() {
            if text.atlas().generation() != gen_before_monograms {
                for _attempt in 0..4 {
                    let gen_before = text.atlas().generation();
                    for (_, _, monogram, font_size, shaped) in &mut pending_monograms {
                        *shaped =
                            text.shape_line(monogram, &config.theme.font, *font_size, true, None);
                    }
                    if text.atlas().generation() == gen_before {
                        break;
                    }
                }
            }
            renderer.sync_text_atlas(text);
            let color = fade_rgba(config.theme.secondary_text, t);
            for (gx, gy, _, _, shaped) in &pending_monograms {
                renderer.draw_text(*gx, *gy, shaped, color);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_palette_root(
    theme: &ThemeConfig,
    state: &LauncherState,
    hover_item: Option<usize>,
    w: f32,
    h: f32,
    inner_w: f32,
    s: f32,
    border_w: f32,
    popover_hit_id_out: &mut Option<HitId>,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let search_bar = build_search_bar(theme, state, inner_w, 48.0, s, border_w, text);
    let divider = build_divider(theme, s);
    let results = build_results_list(
        theme,
        state,
        hover_item,
        inner_w,
        state.visible_rows.min(PALETTE_MAX_VISIBLE_ROWS),
        s,
        border_w,
        next_hit_id,
        hit_actions,
        icon_slots,
        text,
    );
    let footer = build_footer(theme, state, s);

    let mut root_children = vec![search_bar, divider, results, footer];
    if state.actions_popover_open && !state.selected_app_actions().is_empty() {
        let popover_hit_id = HitId(900_000);
        *popover_hit_id_out = Some(popover_hit_id);
        root_children.push(build_actions_popover(
            theme,
            state,
            s,
            border_w,
            popover_hit_id,
            next_hit_id,
            hit_actions,
            text,
        ));
    }

    build_card_root(theme, w, h, border_w, 14.0 * s, root_children)
}

#[allow(clippy::too_many_arguments)]
fn build_split_root(
    theme: &ThemeConfig,
    state: &LauncherState,
    hover_item: Option<usize>,
    w: f32,
    h: f32,
    inner_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let search_bar = build_search_bar(theme, state, inner_w, 46.0, s, border_w, text);
    let divider = build_divider(theme, s);

    let left_w = (inner_w * 0.55).max(80.0);
    let right_w = (inner_w - left_w - border_w).max(80.0);

    let left_pane = build_split_left_pane(
        theme,
        state,
        hover_item,
        left_w,
        s,
        border_w,
        next_hit_id,
        hit_actions,
        icon_slots,
        text,
    );
    let v_divider = build_vertical_divider(theme, s);
    let right_pane = build_split_inspector(
        theme,
        state,
        right_w,
        s,
        border_w,
        next_hit_id,
        hit_actions,
        icon_slots,
        text,
    );

    let body = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![left_pane, v_divider, right_pane]),
    };

    build_card_root(theme, w, h, border_w, 14.0 * s, vec![search_bar, divider, body])
}

#[allow(clippy::too_many_arguments)]
fn build_split_left_pane(
    theme: &ThemeConfig,
    state: &LauncherState,
    hover_item: Option<usize>,
    pane_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let pad_x = 10.0 * s;
    let pad_y = 8.0 * s;
    let row_w = (pane_w - 2.0 * pad_x).max(60.0 * s);

    if state.items.is_empty() {
        return UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                justify_content: JustifyContent::CENTER,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::percent(0.55),
                    height: Dimension::percent(1.0),
                },
                padding: uniform_rect(pad_x),
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No matches",
                theme,
                13.0 * s,
                false,
                theme.muted,
            )]),
        };
    }

    let max_rows = state.visible_rows.min(SPLIT_MAX_VISIBLE_ROWS);
    let start = state.scroll_offset.min(state.items.len());
    let end = (start + max_rows).min(state.items.len());
    let mut children = Vec::with_capacity(end - start);

    for idx in start..end {
        let item = &state.items[idx];
        let row_hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        hit_actions.insert(row_hit_id, LauncherUiAction::SelectAndActivate(idx));

        let icon_hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        icon_slots.push((icon_hit_id, item.icon_name.clone(), monogram_for_item(item)));

        let is_selected = idx == state.selected;
        let is_hovered = !is_selected && hover_item == Some(idx);

        children.push(build_compact_row(
            theme,
            item,
            row_hit_id,
            icon_hit_id,
            is_selected,
            is_hovered,
            row_w,
            38.0,
            24.0,
            5.0,
            13.0,
            10.0,
            8.0,
            8.0,
            s,
            border_w,
            text,
        ));
    }

    let list_col = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    };

    let mut pane_children = vec![list_col];
    if let Some(scrollbar) =
        build_scrollbar(theme, state.items.len(), max_rows, state.scroll_offset, s)
    {
        pane_children.push(scrollbar);
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(0.55),
                height: Dimension::percent(1.0),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            gap: Size {
                width: LengthPercentage::length(4.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(pane_children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_split_inspector(
    theme: &ThemeConfig,
    state: &LauncherState,
    pane_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let margin = 8.0 * s;
    let pad = 12.0 * s;
    let content_w = (pane_w - 2.0 * (margin + pad)).max(60.0 * s);

    let Some(item) = state.selected_item() else {
        return UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                justify_content: JustifyContent::CENTER,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                margin: uniform_rect_auto(margin),
                padding: uniform_rect(pad),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.surface, 0.45),
                10.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No selection",
                theme,
                12.5 * s,
                false,
                theme.muted,
            )]),
        };
    };

    let mut top_sections: Vec<UiNode> = Vec::new();
    let button_label: &'static str;

    match &item.kind {
        LauncherItemKind::Calc(res) => {
            button_label = "Copy Result (↵)";
            top_sections.push(text_node("CALCULATOR RESULT", theme, 10.5 * s, true, theme.muted));
            let formatted = truncate_single_line_to_width(
                &res.formatted,
                &theme.font,
                24.0 * s,
                true,
                content_w,
                text,
            );
            top_sections.push(text_node(formatted, theme, 24.0 * s, true, theme.highlight));
            let expr = truncate_single_line_to_width(
                &res.expression,
                &theme.font,
                12.5 * s,
                false,
                content_w,
                text,
            );
            top_sections.push(text_node(expr, theme, 12.5 * s, false, theme.secondary_text));

            if res.hex.is_some() || res.bin.is_some() {
                let card_gap = 8.0 * s;
                let col_count = usize::from(res.hex.is_some()) + usize::from(res.bin.is_some());
                let card_w = ((content_w - card_gap * (col_count.saturating_sub(1) as f32))
                    / col_count.max(1) as f32
                    - 16.0 * s)
                    .max(40.0 * s);
                let mut cards = Vec::new();
                if let Some(hex) = res.hex.as_deref() {
                    cards.push(build_inspector_kv_card(
                        "HEX", hex, theme, card_w, s, border_w, text,
                    ));
                }
                if let Some(bin) = res.bin.as_deref() {
                    cards.push(build_inspector_kv_card(
                        "BIN", bin, theme, card_w, s, border_w, text,
                    ));
                }
                top_sections.push(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        gap: Size {
                            width: LengthPercentage::length(card_gap),
                            height: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(cards),
                });
            }
        }
        LauncherItemKind::App { exec, actions, .. } => {
            button_label = "Launch App (↵)";
            top_sections.push(build_inspector_header(
                theme,
                item,
                content_w,
                s,
                border_w,
                next_hit_id,
                icon_slots,
                text,
            ));

            let exec_str = truncate_single_line_to_width(
                &format!("$ {exec}"),
                &theme.font,
                11.5 * s,
                false,
                (content_w - 16.0 * s).max(40.0 * s),
                text,
            );
            top_sections.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(8.0 * s),
                        right: LengthPercentage::length(8.0 * s),
                        top: LengthPercentage::length(5.0 * s),
                        bottom: LengthPercentage::length(5.0 * s),
                    },
                    border: uniform_rect(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.surface,
                    6.0 * s,
                    border_w,
                    fade_rgba(theme.accent, 0.45),
                )),
                hit_id: None,
                content: UiContent::Container(vec![text_node(
                    exec_str,
                    theme,
                    11.5 * s,
                    false,
                    theme.secondary_text,
                )]),
            });

            if !actions.is_empty() {
                top_sections.push(text_node("QUICK ACTIONS", theme, 10.5 * s, true, theme.muted));
                let max_action_w = (content_w - 20.0 * s).max(40.0 * s);
                let mut action_rows = Vec::new();
                for (action_idx, action) in actions.iter().enumerate().take(SPLIT_MAX_QUICK_ACTIONS)
                {
                    let action_hit_id = HitId(*next_hit_id);
                    *next_hit_id += 1;
                    hit_actions
                        .insert(action_hit_id, LauncherUiAction::ActivateDesktopAction(action_idx));

                    let is_focused =
                        state.split_actions_focused && action_idx == state.action_selected;
                    let (fill, row_border_color) = if is_focused {
                        (theme.accent, fade_rgba(theme.highlight, 0.65))
                    } else {
                        (fade_rgba(theme.surface, 0.75), fade_rgba(theme.accent, 0.4))
                    };
                    let label = truncate_single_line_to_width(
                        &action.name,
                        &theme.font,
                        12.0 * s,
                        is_focused,
                        max_action_w,
                        text,
                    );
                    action_rows.push(UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            align_items: AlignItems::CENTER,
                            box_sizing: BoxSizing::BorderBox,
                            flex_shrink: 0.0,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::length(28.0 * s),
                            },
                            padding: taffy::Rect {
                                left: LengthPercentage::length(10.0 * s),
                                right: LengthPercentage::length(10.0 * s),
                                top: LengthPercentage::ZERO,
                                bottom: LengthPercentage::ZERO,
                            },
                            border: uniform_rect(border_w),
                            ..Default::default()
                        },
                        background: UiBackground::RoundedRect(rounded_style(
                            fill,
                            6.0 * s,
                            border_w,
                            row_border_color,
                        )),
                        hit_id: Some(action_hit_id),
                        content: UiContent::Container(vec![text_node(
                            label,
                            theme,
                            12.0 * s,
                            is_focused,
                            theme.text,
                        )]),
                    });
                }
                top_sections.push(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Column,
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        gap: Size {
                            width: LengthPercentage::ZERO,
                            height: LengthPercentage::length(3.0 * s),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(action_rows),
                });
            }
        }
        LauncherItemKind::Window { app_id, workspace_badge, .. } => {
            button_label = "Focus Window (↵)";
            top_sections.push(build_inspector_header(
                theme,
                item,
                content_w,
                s,
                border_w,
                next_hit_id,
                icon_slots,
                text,
            ));

            let ws_val = workspace_badge.as_deref().unwrap_or("—");
            let app_val = if app_id.is_empty() { "—" } else { app_id.as_str() };
            let meta_val_w = (content_w - 96.0 * s).max(40.0 * s);
            let meta_card = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    padding: uniform_rect(10.0 * s),
                    border: uniform_rect(border_w),
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(6.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.surface,
                    8.0 * s,
                    border_w,
                    fade_rgba(theme.accent, 0.5),
                )),
                hit_id: None,
                content: UiContent::Container(vec![
                    build_metadata_row("Workspace", ws_val, theme, meta_val_w, s, text),
                    build_metadata_row("App ID", app_val, theme, meta_val_w, s, text),
                ]),
            };
            top_sections.push(meta_card);
        }
        LauncherItemKind::Action(_) | LauncherItemKind::ShellRun { .. } => {
            button_label = "Run (↵)";
            top_sections.push(build_inspector_header(
                theme,
                item,
                content_w,
                s,
                border_w,
                next_hit_id,
                icon_slots,
                text,
            ));
        }
    }

    let top_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(top_sections),
    };

    let btn_hit_id = HitId(*next_hit_id);
    *next_hit_id += 1;
    hit_actions.insert(btn_hit_id, LauncherUiAction::SelectAndActivate(state.selected));
    let primary_button = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(34.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            8.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(btn_hit_id),
        content: UiContent::Container(vec![text_node(
            button_label,
            theme,
            12.5 * s,
            true,
            theme.background,
        )]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            margin: uniform_rect_auto(margin),
            padding: uniform_rect(pad),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.surface, 0.45),
            10.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(vec![top_group, primary_button]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_inspector_header(
    theme: &ThemeConfig,
    item: &LauncherItem,
    content_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let icon_dim = 44.0 * s;
    let gap = 10.0 * s;
    let icon_hit_id = HitId(*next_hit_id);
    *next_hit_id += 1;
    icon_slots.push((icon_hit_id, item.icon_name.clone(), monogram_for_item(item)));

    let icon_slot = UiNode {
        style: Style {
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(icon_dim),
                height: Dimension::length(icon_dim),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            9.0 * s,
            border_w,
            fade_rgba(theme.accent, 0.55),
        )),
        hit_id: Some(icon_hit_id),
        content: UiContent::Container(Vec::new()),
    };

    let max_text_w = (content_w - icon_dim - gap).max(40.0 * s);
    let title =
        truncate_single_line_to_width(&item.title, &theme.font, 14.5 * s, true, max_text_w, text);
    let mut text_children = vec![text_node(title, theme, 14.5 * s, true, theme.text)];
    if !item.subtitle.is_empty() {
        let subtitle = truncate_single_line_to_width(
            &item.subtitle,
            &theme.font,
            12.0 * s,
            false,
            max_text_w,
            text,
        );
        if !subtitle.is_empty() {
            text_children.push(text_node(subtitle, theme, 12.0 * s, false, theme.muted));
        }
    }

    let text_col = UiNode {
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
        content: UiContent::Container(text_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![icon_slot, text_col]),
    }
}

fn build_inspector_kv_card(
    label: &str,
    value: &str,
    theme: &ThemeConfig,
    max_val_w: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
) -> UiNode {
    let val = truncate_single_line_to_width(value, &theme.font, 12.0 * s, true, max_val_w, text);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            padding: uniform_rect(8.0 * s),
            border: uniform_rect(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            8.0 * s,
            border_w,
            fade_rgba(theme.accent, 0.5),
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(label, theme, 10.0 * s, true, theme.muted),
            text_node(val, theme, 12.0 * s, true, theme.text),
        ]),
    }
}

fn build_metadata_row(
    label: &str,
    value: &str,
    theme: &ThemeConfig,
    max_val_w: f32,
    s: f32,
    text: &mut TextEngine,
) -> UiNode {
    let val = truncate_single_line_to_width(value, &theme.font, 12.0 * s, true, max_val_w, text);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(label, theme, 11.5 * s, false, theme.muted),
            text_node(val, theme, 12.0 * s, true, theme.text),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_bento_root(
    theme: &ThemeConfig,
    state: &LauncherState,
    hover_item: Option<usize>,
    w: f32,
    h: f32,
    inner_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let search_bar = build_search_bar(theme, state, inner_w, 46.0, s, border_w, text);
    let top_divider = build_divider(theme, s);
    let mode_bar = build_bento_mode_bar(theme, state, s, border_w, next_hit_id, hit_actions);
    let mid_divider = build_divider(theme, s);

    let body = if state.is_bento_grid_active() {
        build_bento_grid(
            theme,
            state,
            hover_item,
            inner_w,
            s,
            border_w,
            next_hit_id,
            hit_actions,
            icon_slots,
            text,
        )
    } else {
        build_results_list(
            theme,
            state,
            hover_item,
            inner_w,
            state.visible_rows.min(BENTO_LIST_MAX_VISIBLE_ROWS),
            s,
            border_w,
            next_hit_id,
            hit_actions,
            icon_slots,
            text,
        )
    };

    build_card_root(
        theme,
        w,
        h,
        border_w,
        14.0 * s,
        vec![search_bar, top_divider, mode_bar, mid_divider, body],
    )
}

fn build_bento_mode_bar(
    theme: &ThemeConfig,
    state: &LauncherState,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
) -> UiNode {
    const TABS: [(EffectiveMode, &str); 5] = [
        (EffectiveMode::All, "All"),
        (EffectiveMode::Apps, "Apps"),
        (EffectiveMode::Windows, "Windows"),
        (EffectiveMode::Calc, "Calc"),
        (EffectiveMode::Actions, "Actions"),
    ];

    let active_tab = if has_explicit_prefix(state.input.text()) {
        state.effective_mode
    } else {
        state.bento_tab
    };

    let mut pills = Vec::with_capacity(TABS.len());
    for (tab, label) in TABS {
        let hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        hit_actions.insert(hit_id, LauncherUiAction::SelectBentoTab(tab));

        let is_active = tab == active_tab;
        let (fill, pill_border_w, border_color, text_color) = if is_active {
            (theme.highlight, 0.0, Rgba::new(0, 0, 0, 0), theme.background)
        } else {
            (theme.surface, border_w, fade_rgba(theme.accent, 0.65), theme.secondary_text)
        };

        pills.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                flex_shrink: 0.0,
                padding: taffy::Rect {
                    left: LengthPercentage::length(12.0 * s),
                    right: LengthPercentage::length(12.0 * s),
                    top: LengthPercentage::length(4.0 * s),
                    bottom: LengthPercentage::length(4.0 * s),
                },
                border: uniform_rect(pill_border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fill,
                999.0 * s,
                pill_border_w,
                border_color,
            )),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![text_node(
                label,
                theme,
                11.5 * s,
                is_active,
                text_color,
            )]),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(38.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            0.0,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(pills),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_bento_grid(
    theme: &ThemeConfig,
    state: &LauncherState,
    hover_item: Option<usize>,
    inner_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let pad_x = 14.0 * s;
    let pad_y = 14.0 * s;
    let gap = 10.0 * s;

    if state.items.is_empty() {
        return build_empty_results(theme, pad_x, pad_y, s);
    }

    let max_tiles = state.visible_rows.min(BENTO_GRID_MAX_TILES);
    let start = state.scroll_offset.min(state.items.len());
    let end = (start + max_tiles).min(state.items.len());

    let tile_w = ((inner_w - 2.0 * pad_x - (BENTO_GRID_COLUMNS as f32 - 1.0) * gap)
        / BENTO_GRID_COLUMNS as f32)
        .max(60.0 * s);
    let tile_pad_x = 10.0 * s;
    let tile_text_w = (tile_w - 2.0 * tile_pad_x).max(40.0 * s);

    let mut rows = Vec::new();
    let indices: Vec<usize> = (start..end).collect();
    for chunk in indices.chunks(BENTO_GRID_COLUMNS) {
        let mut row_tiles = Vec::with_capacity(BENTO_GRID_COLUMNS);
        for &idx in chunk {
            let item = &state.items[idx];
            let tile_hit_id = HitId(*next_hit_id);
            *next_hit_id += 1;
            hit_actions.insert(tile_hit_id, LauncherUiAction::SelectAndActivate(idx));

            let icon_hit_id = HitId(*next_hit_id);
            *next_hit_id += 1;
            icon_slots.push((icon_hit_id, item.icon_name.clone(), monogram_for_item(item)));

            let is_selected = idx == state.selected;
            let is_hovered = !is_selected && hover_item == Some(idx);

            row_tiles.push(build_bento_tile(
                theme,
                item,
                tile_hit_id,
                icon_hit_id,
                is_selected,
                is_hovered,
                tile_text_w,
                tile_pad_x,
                s,
                border_w,
                text,
            ));
        }

        // Pad incomplete final rows so remaining tiles preserve 4-column width.
        for _ in chunk.len()..BENTO_GRID_COLUMNS {
            row_tiles.push(UiNode {
                style: Style {
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            });
        }

        rows.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(170.0 * s),
                },
                gap: Size {
                    width: LengthPercentage::length(gap),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(row_tiles),
        });
    }

    let grid_col = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(gap),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(rows),
    };

    let mut body_children = vec![grid_col];
    if let Some(scrollbar) =
        build_scrollbar(theme, state.items.len(), max_tiles, state.scroll_offset, s)
    {
        body_children.push(scrollbar);
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(body_children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_bento_tile(
    theme: &ThemeConfig,
    item: &LauncherItem,
    tile_hit_id: HitId,
    icon_hit_id: HitId,
    is_selected: bool,
    is_hovered: bool,
    tile_text_w: f32,
    tile_pad_x: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
) -> UiNode {
    let (fill, border_color) = if is_selected {
        (theme.accent, fade_rgba(theme.highlight, 0.7))
    } else if is_hovered {
        (fade_rgba(theme.surface, 0.95), fade_rgba(theme.accent, 0.65))
    } else {
        (fade_rgba(theme.surface, 0.6), fade_rgba(theme.accent, 0.35))
    };

    let icon_dim = 36.0 * s;
    let icon_slot = UiNode {
        style: Style {
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(icon_dim),
                height: Dimension::length(icon_dim),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            8.0 * s,
            border_w,
            fade_rgba(theme.accent, 0.5),
        )),
        hit_id: Some(icon_hit_id),
        content: UiContent::Container(Vec::new()),
    };

    let title =
        truncate_single_line_to_width(&item.title, &theme.font, 12.5 * s, true, tile_text_w, text);
    let mut tile_children = vec![icon_slot, text_node(title, theme, 12.5 * s, true, theme.text)];

    if !item.badge.is_empty() {
        let (badge_fill, badge_border, badge_text) = item_badge_colors(theme, &item.kind);
        tile_children.push(pill_badge_node(
            &item.badge,
            badge_fill,
            badge_border,
            badge_text,
            theme,
            9.5 * s,
            s,
            border_w,
        ));
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            padding: taffy::Rect {
                left: LengthPercentage::length(tile_pad_x),
                right: LengthPercentage::length(tile_pad_x),
                top: LengthPercentage::length(10.0 * s),
                bottom: LengthPercentage::length(10.0 * s),
            },
            border: uniform_rect(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            10.0 * s,
            border_w,
            border_color,
        )),
        hit_id: Some(tile_hit_id),
        content: UiContent::Container(tile_children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_minimal_root(
    theme: &ThemeConfig,
    state: &LauncherState,
    hover_item: Option<usize>,
    w: f32,
    h: f32,
    inner_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let search_bar = build_search_bar(theme, state, inner_w, 40.0, s, border_w, text);
    let divider = build_divider(theme, s);

    let pad_x = 8.0 * s;
    let pad_y = 8.0 * s;
    let row_w = (inner_w - 2.0 * pad_x).max(60.0 * s);

    let body = if state.items.is_empty() {
        build_empty_results(theme, pad_x, pad_y, s)
    } else {
        let max_rows = state.visible_rows.min(MINIMAL_MAX_VISIBLE_ROWS);
        let start = state.scroll_offset.min(state.items.len());
        let end = (start + max_rows).min(state.items.len());
        let mut rows = Vec::with_capacity(end - start);

        for idx in start..end {
            let item = &state.items[idx];
            let row_hit_id = HitId(*next_hit_id);
            *next_hit_id += 1;
            hit_actions.insert(row_hit_id, LauncherUiAction::SelectAndActivate(idx));

            let icon_hit_id = HitId(*next_hit_id);
            *next_hit_id += 1;
            icon_slots.push((icon_hit_id, item.icon_name.clone(), monogram_for_item(item)));

            let is_selected = idx == state.selected;
            let is_hovered = !is_selected && hover_item == Some(idx);

            rows.push(build_compact_row(
                theme,
                item,
                row_hit_id,
                icon_hit_id,
                is_selected,
                is_hovered,
                row_w,
                34.0,
                20.0,
                4.0,
                13.0,
                9.5,
                8.0,
                8.0,
                s,
                border_w,
                text,
            ));
        }

        let rows_col = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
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
            content: UiContent::Container(rows),
        };

        let mut body_children = vec![rows_col];
        if let Some(scrollbar) =
            build_scrollbar(theme, state.items.len(), max_rows, state.scroll_offset, s)
        {
            body_children.push(scrollbar);
        }

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                box_sizing: BoxSizing::BorderBox,
                flex_grow: 1.0,
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::length(pad_y),
                    bottom: LengthPercentage::length(pad_y),
                },
                gap: Size {
                    width: LengthPercentage::length(4.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(body_children),
        }
    };

    build_card_root(theme, w, h, border_w, 12.0 * s, vec![search_bar, divider, body])
}

fn build_card_root(
    theme: &ThemeConfig,
    w: f32,
    h: f32,
    border_w: f32,
    radius: f32,
    children: Vec<UiNode>,
) -> UiNode {
    UiNode {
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
            radius,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn has_explicit_prefix(query: &str) -> bool {
    query.starts_with('>') || query.starts_with('=') || query.starts_with("w ")
}

fn build_search_bar(
    theme: &ThemeConfig,
    state: &LauncherState,
    inner_w: f32,
    height_px: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
) -> UiNode {
    let pad_x = if height_px <= 42.0 { 12.0 * s } else { 16.0 * s };
    let gap_x = 10.0 * s;
    let icon_glyph = "󰍉";
    let icon_size = if height_px <= 42.0 { 14.5 * s } else { 16.0 * s };
    let icon_w = text
        .shape_line(icon_glyph, &theme.font, icon_size, false, None)
        .width;

    let mode_pill = mode_pill_node(theme, state.effective_mode, s, border_w);
    let pill_w = if let Some((label, _, _, _)) = mode_badge_style(theme, state.effective_mode) {
        let label_w = text
            .shape_line(label, &theme.font, 11.0 * s, true, None)
            .width;
        label_w + 18.0 * s + 2.0 * border_w + gap_x
    } else {
        0.0
    };

    let counter_font_size = 11.0 * s;
    let counter_text = if state.items.is_empty() {
        None
    } else {
        Some(format!("{} / {}", state.selected + 1, state.items.len()))
    };
    let counter_w = counter_text
        .as_deref()
        .map(|label| {
            text.shape_line(label, &theme.font, counter_font_size, false, None)
                .width
                + gap_x
        })
        .unwrap_or(0.0);

    let avail_text_w = (inner_w - 2.0 * pad_x - icon_w - gap_x - pill_w - counter_w).max(60.0 * s);
    let input_font_size = if height_px <= 42.0 { 13.5 * s } else { 14.5 * s };
    let (display_text, display_color) = if state.input.is_empty() {
        (
            truncate_single_line_to_width(
                "Search apps, windows, math, or > command…",
                &theme.font,
                input_font_size,
                false,
                avail_text_w,
                text,
            ),
            theme.muted,
        )
    } else {
        let (before, after) = state.input.split_at_cursor();
        (
            fit_input_with_cursor(before, after, &theme.font, input_font_size, avail_text_w, text),
            theme.text,
        )
    };

    let mut children = vec![
        text_node(icon_glyph, theme, icon_size, false, theme.highlight),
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
            content: UiContent::Container(vec![text_node(
                display_text,
                theme,
                input_font_size,
                false,
                display_color,
            )]),
        },
    ];
    if let Some(counter) = counter_text {
        children.push(text_node(counter, theme, counter_font_size, false, theme.muted));
    }
    if let Some(pill) = mode_pill {
        children.push(pill);
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(height_px * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(gap_x),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn mode_badge_style(
    theme: &ThemeConfig,
    mode: EffectiveMode,
) -> Option<(&'static str, Rgba, Rgba, Rgba)> {
    match mode {
        EffectiveMode::All => None,
        EffectiveMode::Apps => {
            Some(("Apps", fade_rgba(theme.accent, 0.55), theme.accent, theme.secondary_text))
        }
        EffectiveMode::Windows => Some((
            "Windows",
            fade_rgba(theme.highlight, 0.18),
            fade_rgba(theme.highlight, 0.5),
            theme.highlight,
        )),
        EffectiveMode::Calc => Some((
            "Calc",
            fade_rgba(theme.success, 0.18),
            fade_rgba(theme.success, 0.5),
            theme.success,
        )),
        EffectiveMode::Actions => {
            Some(("Actions", fade_rgba(theme.accent, 0.55), theme.accent, theme.secondary_text))
        }
        EffectiveMode::ShellRun => Some((
            "Shell",
            fade_rgba(theme.success, 0.18),
            fade_rgba(theme.success, 0.5),
            theme.success,
        )),
    }
}

fn mode_pill_node(
    theme: &ThemeConfig,
    mode: EffectiveMode,
    s: f32,
    border_w: f32,
) -> Option<UiNode> {
    let (label, fill, border_color, text_color) = mode_badge_style(theme, mode)?;
    Some(pill_badge_node(label, fill, border_color, text_color, theme, 11.0 * s, s, border_w))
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
            theme.accent,
            0.0,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    }
}

fn build_vertical_divider(theme: &ThemeConfig, s: f32) -> UiNode {
    UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length((1.0 * s).max(1.0)),
                height: Dimension::percent(1.0),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.accent,
            0.0,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    }
}

fn build_empty_results(theme: &ThemeConfig, pad_x: f32, pad_y: f32, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            "No matches",
            theme,
            13.5 * s,
            false,
            theme.muted,
        )]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_results_list(
    theme: &ThemeConfig,
    state: &LauncherState,
    hover_item: Option<usize>,
    inner_w: f32,
    max_visible_rows: usize,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    icon_slots: &mut Vec<(HitId, Option<String>, String)>,
    text: &mut TextEngine,
) -> UiNode {
    let pad_x = 12.0 * s;
    let pad_y = 8.0 * s;
    let row_inner_base_w = (inner_w - 2.0 * pad_x).max(60.0 * s);

    if state.items.is_empty() {
        return build_empty_results(theme, pad_x, pad_y, s);
    }

    let max_rows = max_visible_rows.max(1);
    let start = state.scroll_offset.min(state.items.len());
    let end = (start + max_rows).min(state.items.len());
    let show_headers = state.effective_mode == EffectiveMode::All;
    let empty_query = state.input.is_empty();

    let mut children = Vec::with_capacity((end - start) * 2);
    let mut prev_section: Option<LauncherSection> = None;

    for idx in start..end {
        let item = &state.items[idx];
        if show_headers && prev_section != Some(item.section) {
            prev_section = Some(item.section);
            children.push(build_section_header(section_title(item.section, empty_query), theme, s));
        }

        let row_hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        hit_actions.insert(row_hit_id, LauncherUiAction::SelectAndActivate(idx));

        let icon_hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        icon_slots.push((icon_hit_id, item.icon_name.clone(), monogram_for_item(item)));

        let is_selected = idx == state.selected;
        let is_hovered = !is_selected && hover_item == Some(idx);

        children.push(build_result_row(
            theme,
            item,
            row_hit_id,
            icon_hit_id,
            is_selected,
            is_hovered,
            row_inner_base_w,
            s,
            border_w,
            text,
        ));
    }

    let rows_col = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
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
        content: UiContent::Container(children),
    };

    let mut body_children = vec![rows_col];
    if let Some(scrollbar) =
        build_scrollbar(theme, state.items.len(), max_rows, state.scroll_offset, s)
    {
        body_children.push(scrollbar);
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(body_children),
    }
}

fn build_scrollbar(
    theme: &ThemeConfig,
    total: usize,
    visible: usize,
    scroll_offset: usize,
    s: f32,
) -> Option<UiNode> {
    if visible == 0 || total <= visible {
        return None;
    }

    let thumb_frac = (visible as f32 / total as f32).clamp(0.10, 1.0);
    let max_scroll = total.saturating_sub(visible).max(1) as f32;
    let pos_frac = (scroll_offset as f32 / max_scroll).clamp(0.0, 1.0);
    let free_frac = (1.0 - thumb_frac).max(0.0);
    let top_grow = pos_frac * free_frac;
    let bottom_grow = (1.0 - pos_frac) * free_frac;

    let bar_w = (4.0 * s).max(2.0);
    let radius = bar_w * 0.5;

    let mut track_children = Vec::with_capacity(3);
    if top_grow > 0.0001 {
        track_children.push(UiNode {
            style: Style { flex_grow: top_grow, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
    }
    track_children.push(UiNode {
        style: Style {
            flex_grow: thumb_frac,
            min_size: Size {
                width: LengthPercentageAuto::percent(1.0),
                height: LengthPercentageAuto::length(20.0 * s),
            },
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.highlight, 0.7),
            radius,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    });
    if bottom_grow > 0.0001 {
        track_children.push(UiNode {
            style: Style { flex_grow: bottom_grow, ..Default::default() },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        });
    }

    Some(UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(bar_w),
                height: Dimension::percent(1.0),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.accent, 0.3),
            radius,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(track_children),
    })
}

fn section_title(section: LauncherSection, empty_query: bool) -> &'static str {
    match section {
        LauncherSection::Calculator => "CALCULATOR",
        LauncherSection::Windows => "OPEN WINDOWS",
        LauncherSection::Applications => {
            if empty_query {
                "FREQUENT APPS"
            } else {
                "APPLICATIONS"
            }
        }
        LauncherSection::Actions => "ACTIONS",
        LauncherSection::ShellRun => "SHELL COMMAND",
    }
}

fn build_section_header(title: &str, theme: &ThemeConfig, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(20.0 * s),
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
        content: UiContent::Container(vec![text_node(title, theme, 10.5 * s, true, theme.muted)]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_result_row(
    theme: &ThemeConfig,
    item: &LauncherItem,
    row_hit_id: HitId,
    icon_hit_id: HitId,
    is_selected: bool,
    is_hovered: bool,
    row_w: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
) -> UiNode {
    let row_pad_x = 10.0 * s;
    let row_gap = 10.0 * s;
    let icon_dim = 32.0 * s;

    let (row_fill, row_border_w, row_border_color) = if is_selected {
        (theme.accent, border_w, fade_rgba(theme.highlight, 0.55))
    } else if is_hovered {
        (fade_rgba(theme.surface, 0.85), border_w, fade_rgba(theme.accent, 0.5))
    } else {
        (Rgba::new(0, 0, 0, 0), 0.0, Rgba::new(0, 0, 0, 0))
    };

    let badge_font_size = 10.5 * s;
    let badge_w = if item.badge.is_empty() {
        0.0
    } else {
        let tw = text
            .shape_line(&item.badge, &theme.font, badge_font_size, true, None)
            .width;
        tw + 16.0 * s + 2.0 * border_w + row_gap
    };

    let max_text_w = (row_w - 2.0 * row_pad_x - icon_dim - row_gap - badge_w).max(60.0 * s);
    let title_str =
        truncate_single_line_to_width(&item.title, &theme.font, 13.5 * s, true, max_text_w, text);
    let mut text_children = vec![text_node(title_str, theme, 13.5 * s, true, theme.text)];
    if !item.subtitle.is_empty() {
        let subtitle_str = truncate_single_line_to_width(
            &item.subtitle,
            &theme.font,
            11.5 * s,
            false,
            max_text_w,
            text,
        );
        if !subtitle_str.is_empty() {
            text_children.push(text_node(subtitle_str, theme, 11.5 * s, false, theme.muted));
        }
    }

    let icon_slot = UiNode {
        style: Style {
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(icon_dim),
                height: Dimension::length(icon_dim),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            7.0 * s,
            border_w,
            fade_rgba(theme.accent, 0.5),
        )),
        hit_id: Some(icon_hit_id),
        content: UiContent::Container(Vec::new()),
    };

    let text_col = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(1.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(text_children),
    };

    let mut row_children = vec![icon_slot, text_col];
    if !item.badge.is_empty() {
        let (fill, border_color, text_color) = item_badge_colors(theme, &item.kind);
        row_children.push(pill_badge_node(
            &item.badge,
            fill,
            border_color,
            text_color,
            theme,
            badge_font_size,
            s,
            border_w,
        ));
    }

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
                left: LengthPercentage::length(row_pad_x),
                right: LengthPercentage::length(row_pad_x),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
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
            8.0 * s,
            row_border_w,
            row_border_color,
        )),
        hit_id: Some(row_hit_id),
        content: UiContent::Container(row_children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_compact_row(
    theme: &ThemeConfig,
    item: &LauncherItem,
    row_hit_id: HitId,
    icon_hit_id: HitId,
    is_selected: bool,
    is_hovered: bool,
    row_w: f32,
    row_height_px: f32,
    icon_dim_px: f32,
    icon_radius_px: f32,
    title_font_px: f32,
    badge_font_px: f32,
    row_pad_x_px: f32,
    row_gap_px: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
) -> UiNode {
    let row_pad_x = row_pad_x_px * s;
    let row_gap = row_gap_px * s;
    let icon_dim = icon_dim_px * s;
    let title_font = title_font_px * s;
    let badge_font = badge_font_px * s;

    let (row_fill, row_border_w, row_border_color) = if is_selected {
        (theme.accent, border_w, fade_rgba(theme.highlight, 0.55))
    } else if is_hovered {
        (fade_rgba(theme.surface, 0.85), border_w, fade_rgba(theme.accent, 0.5))
    } else {
        (Rgba::new(0, 0, 0, 0), 0.0, Rgba::new(0, 0, 0, 0))
    };

    let badge_w = if item.badge.is_empty() {
        0.0
    } else {
        let tw = text
            .shape_line(&item.badge, &theme.font, badge_font, true, None)
            .width;
        tw + 16.0 * s + 2.0 * border_w + row_gap
    };

    let max_text_w = (row_w - 2.0 * row_pad_x - icon_dim - row_gap - badge_w).max(40.0 * s);
    let title_str = truncate_single_line_to_width(
        &item.title,
        &theme.font,
        title_font,
        is_selected,
        max_text_w,
        text,
    );

    let icon_slot = UiNode {
        style: Style {
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(icon_dim),
                height: Dimension::length(icon_dim),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            icon_radius_px * s,
            border_w,
            fade_rgba(theme.accent, 0.5),
        )),
        hit_id: Some(icon_hit_id),
        content: UiContent::Container(Vec::new()),
    };

    let title_box = UiNode {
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
        content: UiContent::Container(vec![text_node(
            title_str,
            theme,
            title_font,
            is_selected,
            theme.text,
        )]),
    };

    let mut row_children = vec![icon_slot, title_box];
    if !item.badge.is_empty() {
        let (fill, border_color, text_color) = item_badge_colors(theme, &item.kind);
        row_children.push(pill_badge_node(
            &item.badge,
            fill,
            border_color,
            text_color,
            theme,
            badge_font,
            s,
            border_w,
        ));
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(row_height_px * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(row_pad_x),
                right: LengthPercentage::length(row_pad_x),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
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
            7.0 * s,
            row_border_w,
            row_border_color,
        )),
        hit_id: Some(row_hit_id),
        content: UiContent::Container(row_children),
    }
}

fn item_badge_colors(theme: &ThemeConfig, kind: &LauncherItemKind) -> (Rgba, Rgba, Rgba) {
    match kind {
        LauncherItemKind::Window { .. } => {
            (fade_rgba(theme.highlight, 0.18), fade_rgba(theme.highlight, 0.5), theme.highlight)
        }
        LauncherItemKind::Calc(_) | LauncherItemKind::ShellRun { .. } => {
            (fade_rgba(theme.success, 0.18), fade_rgba(theme.success, 0.5), theme.success)
        }
        LauncherItemKind::App { .. } | LauncherItemKind::Action(_) => {
            (fade_rgba(theme.accent, 0.45), theme.accent, theme.secondary_text)
        }
    }
}

fn build_footer(theme: &ThemeConfig, state: &LauncherState, s: f32) -> UiNode {
    let primary_hint = match state.selected_item().map(|item| &item.kind) {
        Some(LauncherItemKind::Calc(_)) => "↵ Copy",
        Some(LauncherItemKind::Window { .. }) => "↵ Focus",
        _ => "↵ Open",
    };

    let mut left_hints =
        vec![text_node(primary_hint, theme, 11.0 * s, false, theme.secondary_text)];
    let action_count = state.selected_app_actions().len();
    if action_count > 0 {
        left_hints.push(text_node(
            format!("⇥ Actions ({action_count})"),
            theme,
            11.0 * s,
            false,
            theme.highlight,
        ));
    }

    let left_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(14.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(left_hints),
    };

    let right_hint = text_node("w · > · =   Esc Close", theme, 11.0 * s, false, theme.muted);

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
                height: Dimension::length(34.0 * s),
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
        content: UiContent::Container(vec![left_group, right_hint]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_actions_popover(
    theme: &ThemeConfig,
    state: &LauncherState,
    s: f32,
    border_w: f32,
    popover_hit_id: HitId,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, LauncherUiAction>,
    text: &mut TextEngine,
) -> UiNode {
    let popover_w = 240.0 * s;
    let pad = 6.0 * s;
    let row_pad_x = 10.0 * s;
    let max_label_w = (popover_w - 2.0 * (pad + row_pad_x + border_w)).max(60.0 * s);

    let mut children = Vec::with_capacity(state.selected_app_actions().len() + 1);
    children.push(UiNode {
        style: Style {
            padding: taffy::Rect {
                left: LengthPercentage::length(row_pad_x),
                right: LengthPercentage::length(row_pad_x),
                top: LengthPercentage::length(2.0 * s),
                bottom: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            "ACTIONS",
            theme,
            10.0 * s,
            true,
            theme.muted,
        )]),
    });

    for (action_idx, action) in state.selected_app_actions().iter().enumerate() {
        let hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        hit_actions.insert(hit_id, LauncherUiAction::ActivateDesktopAction(action_idx));

        let is_selected = action_idx == state.action_selected;
        let (fill, row_border_w, border_color) = if is_selected {
            (theme.accent, border_w, fade_rgba(theme.highlight, 0.55))
        } else {
            (Rgba::new(0, 0, 0, 0), 0.0, Rgba::new(0, 0, 0, 0))
        };

        let label = truncate_single_line_to_width(
            &action.name,
            &theme.font,
            12.0 * s,
            is_selected,
            max_label_w,
            text,
        );

        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(30.0 * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(row_pad_x),
                    right: LengthPercentage::length(row_pad_x),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                border: uniform_rect(row_border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fill,
                6.0 * s,
                row_border_w,
                border_color,
            )),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![text_node(
                label,
                theme,
                12.0 * s,
                is_selected,
                theme.text,
            )]),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            position: Position::Absolute,
            inset: taffy::Rect {
                left: LengthPercentageAuto::auto(),
                right: LengthPercentageAuto::length(14.0 * s),
                top: LengthPercentageAuto::auto(),
                bottom: LengthPercentageAuto::length(42.0 * s),
            },
            size: Size {
                width: Dimension::length(popover_w),
                height: Dimension::auto(),
            },
            padding: uniform_rect(pad),
            border: uniform_rect(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: theme.surface,
            radius: 10.0 * s,
            border_width: border_w,
            border_color: theme.highlight,
            shadow_radius: 10.0 * s,
            shadow_offset_y: 3.0 * s,
            shadow_color: Rgba::new(0, 0, 0, 120),
        }),
        hit_id: Some(popover_hit_id),
        content: UiContent::Container(children),
    }
}

fn monogram_for_item(item: &LauncherItem) -> String {
    item.title
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".to_string())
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
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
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

fn uniform_rect(v: f32) -> taffy::Rect<LengthPercentage> {
    taffy::Rect {
        left: LengthPercentage::length(v),
        right: LengthPercentage::length(v),
        top: LengthPercentage::length(v),
        bottom: LengthPercentage::length(v),
    }
}

fn uniform_rect_auto(v: f32) -> taffy::Rect<LengthPercentageAuto> {
    taffy::Rect {
        left: LengthPercentageAuto::length(v),
        right: LengthPercentageAuto::length(v),
        top: LengthPercentageAuto::length(v),
        bottom: LengthPercentageAuto::length(v),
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
) -> String {
    let full = format!("{before}│{after}");
    if max_width <= 0.0
        || text
            .shape_line(&full, font, font_size_px, false, None)
            .width
            <= max_width
    {
        return full;
    }

    let before_chars: Vec<char> = before.chars().collect();
    let after_chars: Vec<char> = after.chars().collect();

    // First trim trailing chars from `after` if `before + "│"` still fits comfortably.
    let mut before_start = 0usize;
    let before_only = format!("{before}│");
    if text
        .shape_line(&before_only, font, font_size_px, false, None)
        .width
        > max_width
    {
        // Keep the tail of `before` so the cursor stays visible on the right edge.
        let mut lo = 0usize;
        let mut hi = before_chars.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let tail: String = before_chars[mid..].iter().collect();
            let candidate = if mid > 0 { format!("…{tail}│") } else { format!("{tail}│") };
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
    let prefix = if before_start > 0 {
        format!("…{visible_before}│")
    } else {
        format!("{visible_before}│")
    };

    let mut lo = 0usize;
    let mut hi = after_chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let tail: String = after_chars[..mid].iter().collect();
        let candidate = if mid < after_chars.len() {
            format!("{prefix}{tail}…")
        } else {
            format!("{prefix}{tail}")
        };
        if text
            .shape_line(&candidate, font, font_size_px, false, None)
            .width
            <= max_width
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let visible_after: String = after_chars[..lo].iter().collect();
    if lo < after_chars.len() {
        format!("{prefix}{visible_after}…")
    } else {
        format!("{prefix}{visible_after}")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::{
        ctl::LauncherMode,
        launcher::{DesktopAction, DesktopEntry, FrecencyStore, QueryContext},
        ui::layout::DrawOp,
    };

    use super::*;

    fn empty_frecency() -> FrecencyStore {
        FrecencyStore::load(PathBuf::from("/nonexistent/tema-shell-ui-launcher-test-frecency.json"))
    }

    fn sample_entry(id: &str, name: &str, actions: Vec<DesktopAction>) -> DesktopEntry {
        DesktopEntry {
            id: id.to_string(),
            name: name.to_string(),
            generic_name: Some("Browser".to_string()),
            comment: Some(format!("Launch {name} with a long descriptive comment to test clean single line truncation")),
            icon: None,
            exec: id.to_string(),
            working_dir: None,
            terminal: false,
            keywords: Vec::new(),
            categories: Vec::new(),
            startup_wm_class: None,
            actions,
        }
    }

    #[test]
    fn palette_layout_emits_row_and_popover_hit_targets() {
        let entries = vec![
            sample_entry(
                "org.mozilla.firefox",
                "Firefox Web Browser",
                vec![
                    DesktopAction {
                        id: "new-window".to_string(),
                        name: "Open a New Window".to_string(),
                        icon: None,
                        exec: "firefox --new-window".to_string(),
                    },
                    DesktopAction {
                        id: "new-private-window".to_string(),
                        name: "Open a New Private Window".to_string(),
                        icon: None,
                        exec: "firefox --private-window".to_string(),
                    },
                ],
            ),
            sample_entry("org.gnome.Console", "Console", Vec::new()),
            sample_entry("org.gnome.Files", "Files", Vec::new()),
            sample_entry("org.gnome.TextEditor", "Text Editor", Vec::new()),
            sample_entry("org.gnome.Settings", "Settings", Vec::new()),
            sample_entry("org.gnome.Calculator", "Calculator", Vec::new()),
        ];
        let windows = vec![tema_ipc::Window {
            id: 42,
            app_id: "ghostty".to_string(),
            title: "cargo test".to_string(),
            workspace: Some("ws-1".to_string()),
            workspace_index: Some(1),
            output: Some("DP-1".to_string()),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            foreign_toplevel_id: None,
            rect: None,
            xwayland: false,
        }];
        let workspaces = vec![tema_ipc::Workspace {
            id: "ws-1".to_string(),
            name: "1".to_string(),
            index: 1,
            coordinates: vec![1],
            outputs: vec!["DP-1".to_string()],
            focused: true,
            active: true,
            windows: 1,
            monocle: false,
            monocle_index: 0,
            monocle_count: 0,
        }];
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &windows,
            workspaces: &workspaces,
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        let config = ShellConfig::default();
        let mut state = LauncherState::new(LauncherMode::All, PALETTE_MAX_VISIBLE_ROWS);
        state.refresh(&ctx);

        let mut text = TextEngine::new();
        let mut view = LauncherView::new();
        view.layout(
            &config,
            &state,
            LAUNCHER_PALETTE_W as f32,
            LAUNCHER_PALETTE_H as f32,
            1.0,
            &mut text,
        );

        let out = view.last_layout();
        for op in &out.draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(
                    rect.x >= 0.0
                        && rect.y >= 0.0
                        && rect.x + rect.width <= LAUNCHER_PALETTE_W as f32 + 0.5
                        && rect.y + rect.height <= LAUNCHER_PALETTE_H as f32 + 0.5,
                    "draw op out of palette bounds: {rect:?}"
                );
            }
        }

        // Verify all 6 visible rows have hit targets and icon slots do not shadow their parent row.
        assert_eq!(view.icon_slots.len(), PALETTE_MAX_VISIBLE_ROWS);
        let first_slot_id = view.icon_slots[0].0;
        let first_slot_rect = out
            .hit_rects
            .iter()
            .find(|hr| hr.id == first_slot_id)
            .map(|hr| hr.rect)
            .expect("first icon slot rect");
        assert_eq!(
            view.hit_test(
                first_slot_rect.x + first_slot_rect.width * 0.5,
                first_slot_rect.y + first_slot_rect.height * 0.5,
            ),
            Some(LauncherUiAction::SelectAndActivate(0))
        );

        // Hover updates on row 1 and clears cleanly.
        let second_slot_id = view.icon_slots[1].0;
        let second_slot_rect = out
            .hit_rects
            .iter()
            .find(|hr| hr.id == second_slot_id)
            .map(|hr| hr.rect)
            .expect("second icon slot rect");
        let hx = second_slot_rect.x + second_slot_rect.width * 0.5;
        let hy = second_slot_rect.y + second_slot_rect.height * 0.5;
        assert!(view.set_hover(hx, hy));
        assert!(!view.set_hover(hx, hy));
        assert!(view.clear_hover());
        assert!(!view.clear_hover());
        assert_eq!(view.hit_test(2.0, 2.0), None);

        // Select Firefox and open its Tab actions popover.
        let firefox_idx = state
            .items
            .iter()
            .position(|item| item.id == "app:org.mozilla.firefox")
            .expect("firefox item");
        assert!(state.select_index(firefox_idx));
        state.actions_popover_open = true;
        state.action_selected = 1;
        view.layout(
            &config,
            &state,
            LAUNCHER_PALETTE_W as f32,
            LAUNCHER_PALETTE_H as f32,
            1.0,
            &mut text,
        );

        let popover_rects: Vec<_> = view
            .last_layout()
            .hit_rects
            .iter()
            .filter_map(|hr| match view.hit_actions.get(&hr.id) {
                Some(LauncherUiAction::ActivateDesktopAction(idx)) => Some((*idx, hr.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(popover_rects.len(), 2);
        for (action_idx, rect) in popover_rects {
            assert_eq!(
                view.hit_test(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5),
                Some(LauncherUiAction::ActivateDesktopAction(action_idx))
            );
        }

        // Clicking the popover header/padding blocks underlying result rows instead of falling through.
        let popover_id = view.popover_hit_id.expect("popover hit id");
        let popover_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == popover_id)
            .map(|hr| hr.rect)
            .expect("popover container rect");
        let header_x = popover_rect.x + popover_rect.width * 0.5;
        let header_y = popover_rect.y + 4.0;
        assert!(view.last_layout().hit_rects.iter().any(|hr| {
            matches!(view.hit_actions.get(&hr.id), Some(LauncherUiAction::SelectAndActivate(_)))
                && header_x >= hr.rect.x
                && header_x < hr.rect.x + hr.rect.width
                && header_y >= hr.rect.y
                && header_y < hr.rect.y + hr.rect.height
        }));
        assert_eq!(view.hit_test(header_x, header_y), None);

        // Empty query result renders "No matches" and emits no interactive hit targets.
        state.input.set_text("zzzznonexistentapp12345");
        state.refresh(&ctx);
        assert!(state.items.is_empty());
        view.layout(
            &config,
            &state,
            LAUNCHER_PALETTE_W as f32,
            LAUNCHER_PALETTE_H as f32,
            1.0,
            &mut text,
        );
        assert!(view.hit_actions.is_empty());
        assert!(view.icon_slots.is_empty());
    }

    #[test]
    fn palette_open_and_close_animations_settle() {
        let mut view = LauncherView::default();
        let t0 = Instant::now();

        // Smooth open + close lifecycle.
        view.start_open(AnimationStyle::Smooth, t0);
        assert!(!view.is_closing());
        assert!(!view.close_complete());
        // Frame 0 (elapsed == 0) must still return true so frame scheduling does not stall.
        assert!(view.tick(t0));
        assert!(view.tick(t0 + Duration::from_millis(90)));
        assert!(view.tick(t0 + Duration::from_millis(250)));
        assert!(!view.tick(t0 + Duration::from_millis(260)));

        let t1 = t0 + Duration::from_millis(300);
        view.start_close(AnimationStyle::Smooth, t1);
        assert!(view.is_closing());
        assert!(!view.close_complete());
        assert!(view.tick(t1));
        assert!(view.tick(t1 + Duration::from_millis(200)));
        assert!(!view.tick(t1 + Duration::from_millis(220)));
        assert!(view.close_complete());

        // Spring open + close lifecycle.
        let t2 = t1 + Duration::from_millis(300);
        view.start_open(AnimationStyle::Spring, t2);
        assert!(!view.is_closing());
        assert!(!view.close_complete());
        let mut now = t2;
        for _ in 0..180 {
            now += Duration::from_millis(16);
            if !view.tick(now) {
                break;
            }
        }
        assert!(!view.tick(now + Duration::from_millis(16)));

        view.start_close(AnimationStyle::Spring, now);
        assert!(view.is_closing());
        for _ in 0..180 {
            now += Duration::from_millis(16);
            if !view.tick(now) {
                break;
            }
        }
        assert!(view.close_complete());
    }

    #[test]
    fn launcher_logical_size_returns_expected_dimensions_for_all_layouts() {
        assert_eq!(
            launcher_logical_size(LauncherLayout::Palette),
            (LAUNCHER_PALETTE_W, LAUNCHER_PALETTE_H)
        );
        assert_eq!(
            launcher_logical_size(LauncherLayout::Split),
            (LAUNCHER_SPLIT_W, LAUNCHER_SPLIT_H)
        );
        assert_eq!(
            launcher_logical_size(LauncherLayout::Bento),
            (LAUNCHER_BENTO_W, LAUNCHER_BENTO_H)
        );
        assert_eq!(
            launcher_logical_size(LauncherLayout::Minimal),
            (LAUNCHER_MINIMAL_W, LAUNCHER_MINIMAL_H)
        );
        assert_eq!((LAUNCHER_PALETTE_W, LAUNCHER_PALETTE_H), (620, 480));
        assert_eq!((LAUNCHER_SPLIT_W, LAUNCHER_SPLIT_H), (760, 440));
        assert_eq!((LAUNCHER_BENTO_W, LAUNCHER_BENTO_H), (660, 480));
        assert_eq!((LAUNCHER_MINIMAL_W, LAUNCHER_MINIMAL_H), (480, 360));
    }

    fn test_window_and_workspace() -> (Vec<tema_ipc::Window>, Vec<tema_ipc::Workspace>) {
        let windows = vec![tema_ipc::Window {
            id: 42,
            app_id: "ghostty".to_string(),
            title: "cargo test".to_string(),
            workspace: Some("ws-1".to_string()),
            workspace_index: Some(1),
            output: Some("DP-1".to_string()),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            foreign_toplevel_id: None,
            rect: None,
            xwayland: false,
        }];
        let workspaces = vec![tema_ipc::Workspace {
            id: "ws-1".to_string(),
            name: "1".to_string(),
            index: 1,
            coordinates: vec![1],
            outputs: vec!["DP-1".to_string()],
            focused: true,
            active: true,
            windows: 1,
            monocle: false,
            monocle_index: 0,
            monocle_count: 0,
        }];
        (windows, workspaces)
    }

    fn sample_entries_many() -> Vec<DesktopEntry> {
        let many_actions: Vec<DesktopAction> = (1..=5)
            .map(|i| DesktopAction {
                id: format!("act-{i}"),
                name: format!("Action {i}"),
                icon: None,
                exec: format!("firefox --act-{i}"),
            })
            .collect();
        let mut entries = vec![sample_entry("org.mozilla.firefox", "Firefox", many_actions)];
        for i in 1..=9 {
            entries.push(sample_entry(
                &format!("org.example.app{i}"),
                &format!("Example App {i}"),
                Vec::new(),
            ));
        }
        entries
    }

    fn assert_draw_ops_within(view: &LauncherView, max_w: f32, max_h: f32) {
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(
                    rect.x >= 0.0
                        && rect.y >= 0.0
                        && rect.x + rect.width <= max_w + 0.5
                        && rect.y + rect.height <= max_h + 0.5,
                    "draw op out of ({max_w}x{max_h}) bounds: {rect:?}"
                );
            }
        }
    }

    #[test]
    fn split_layout_emits_list_inspector_and_action_hit_targets() {
        let entries = sample_entries_many();
        let (windows, workspaces) = test_window_and_workspace();
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &windows,
            workspaces: &workspaces,
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        let mut config = ShellConfig::default();
        config.launcher.layout = LauncherLayout::Split;
        let mut state = LauncherState::new(LauncherMode::All, 8);
        state.set_layout(LauncherLayout::Split, 8);
        state.refresh(&ctx);

        let firefox_idx = state
            .items
            .iter()
            .position(|item| item.id == "app:org.mozilla.firefox")
            .expect("firefox item");
        assert!(state.select_index(firefox_idx));
        state.split_actions_focused = true;
        state.action_selected = 1;

        let mut text = TextEngine::new();
        let mut view = LauncherView::new();
        view.layout(
            &config,
            &state,
            LAUNCHER_SPLIT_W as f32,
            LAUNCHER_SPLIT_H as f32,
            1.0,
            &mut text,
        );
        assert_draw_ops_within(&view, LAUNCHER_SPLIT_W as f32, LAUNCHER_SPLIT_H as f32);

        // Left pane caps at SPLIT_MAX_VISIBLE_ROWS (7) + 1 primary inspector button = 8 SelectAndActivate targets.
        let select_targets: Vec<_> = view
            .last_layout()
            .hit_rects
            .iter()
            .filter_map(|hr| match view.hit_actions.get(&hr.id) {
                Some(LauncherUiAction::SelectAndActivate(idx)) => Some((*idx, hr.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(select_targets.len(), SPLIT_MAX_VISIBLE_ROWS + 1);
        assert_eq!(
            select_targets.last().map(|(idx, _)| *idx),
            Some(firefox_idx),
            "primary inspector button should activate selected index"
        );

        // Left pane 24x24 icon slots (7) + right inspector 44x44 icon slot (1) = 8 icon slots.
        assert_eq!(view.icon_slots.len(), SPLIT_MAX_VISIBLE_ROWS + 1);
        let inspector_slot_id = view.icon_slots.last().expect("inspector icon slot").0;
        let inspector_slot_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == inspector_slot_id)
            .map(|hr| hr.rect)
            .expect("inspector icon slot rect");
        assert!((inspector_slot_rect.width - 44.0).abs() < 0.5);
        assert!((inspector_slot_rect.height - 44.0).abs() < 0.5);

        // Quick Actions in inspector are capped at SPLIT_MAX_QUICK_ACTIONS (4).
        let action_targets: Vec<_> = view
            .last_layout()
            .hit_rects
            .iter()
            .filter_map(|hr| match view.hit_actions.get(&hr.id) {
                Some(LauncherUiAction::ActivateDesktopAction(idx)) => Some((*idx, hr.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(action_targets.len(), SPLIT_MAX_QUICK_ACTIONS);
        for (action_idx, rect) in action_targets {
            assert_eq!(
                view.hit_test(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5),
                Some(LauncherUiAction::ActivateDesktopAction(action_idx))
            );
        }

        // Calc query renders Calc inspector without Quick Actions and keeps Copy Result button clickable.
        state.input.set_text("= 255");
        state.refresh(&ctx);
        view.layout(
            &config,
            &state,
            LAUNCHER_SPLIT_W as f32,
            LAUNCHER_SPLIT_H as f32,
            1.0,
            &mut text,
        );
        assert_draw_ops_within(&view, LAUNCHER_SPLIT_W as f32, LAUNCHER_SPLIT_H as f32);
        assert!(view
            .hit_actions
            .values()
            .all(|a| !matches!(a, LauncherUiAction::ActivateDesktopAction(_))));
        assert!(view
            .hit_actions
            .values()
            .any(|a| *a == LauncherUiAction::SelectAndActivate(state.selected)));

        // Empty result renders cleanly with zero hit targets and zero icon slots.
        state.input.set_text("zzzznonexistentapp12345");
        state.refresh(&ctx);
        view.layout(
            &config,
            &state,
            LAUNCHER_SPLIT_W as f32,
            LAUNCHER_SPLIT_H as f32,
            1.0,
            &mut text,
        );
        assert!(view.hit_actions.is_empty());
        assert!(view.icon_slots.is_empty());
    }

    #[test]
    fn bento_layout_emits_mode_tab_and_grid_tile_hit_targets() {
        let entries = sample_entries_many();
        let (windows, workspaces) = test_window_and_workspace();
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &windows,
            workspaces: &workspaces,
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        let mut config = ShellConfig::default();
        config.launcher.layout = LauncherLayout::Bento;
        let mut state = LauncherState::new(LauncherMode::All, 8);
        state.set_layout(LauncherLayout::Bento, 8);
        state.refresh(&ctx);
        assert!(state.is_bento_grid_active());

        let mut text = TextEngine::new();
        let mut view = LauncherView::new();
        view.layout(
            &config,
            &state,
            LAUNCHER_BENTO_W as f32,
            LAUNCHER_BENTO_H as f32,
            1.0,
            &mut text,
        );
        assert_draw_ops_within(&view, LAUNCHER_BENTO_W as f32, LAUNCHER_BENTO_H as f32);

        // 5 mode tab pills.
        let tab_targets: Vec<_> = view
            .last_layout()
            .hit_rects
            .iter()
            .filter_map(|hr| match view.hit_actions.get(&hr.id) {
                Some(LauncherUiAction::SelectBentoTab(tab)) => Some((*tab, hr.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(tab_targets.len(), 5);
        for (tab, rect) in tab_targets {
            assert_eq!(
                view.hit_test(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5),
                Some(LauncherUiAction::SelectBentoTab(tab))
            );
        }

        // 8 grid tiles in 2 rows x 4 columns with 36x36 icon slots.
        let tile_targets: Vec<_> = view
            .last_layout()
            .hit_rects
            .iter()
            .filter_map(|hr| match view.hit_actions.get(&hr.id) {
                Some(LauncherUiAction::SelectAndActivate(idx)) => Some((*idx, hr.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(tile_targets.len(), BENTO_GRID_MAX_TILES);
        assert_eq!(view.icon_slots.len(), BENTO_GRID_MAX_TILES);

        // Verify 4-column layout: tiles 0..4 share row y, tile 4 starts on second row.
        assert!((tile_targets[0].1.y - tile_targets[3].1.y).abs() < 0.5);
        assert!(tile_targets[3].1.x > tile_targets[0].1.x);
        assert!(tile_targets[4].1.y > tile_targets[0].1.y + 50.0);

        let first_slot_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == view.icon_slots[0].0)
            .map(|hr| hr.rect)
            .expect("bento icon slot");
        assert!((first_slot_rect.width - 36.0).abs() < 0.5);
        assert!((first_slot_rect.height - 36.0).abs() < 0.5);
        assert_eq!(
            view.hit_test(
                first_slot_rect.x + first_slot_rect.width * 0.5,
                first_slot_rect.y + first_slot_rect.height * 0.5,
            ),
            Some(LauncherUiAction::SelectAndActivate(0))
        );

        // Non-empty query switches Bento to list mode capped at BENTO_LIST_MAX_VISIBLE_ROWS (6).
        state.input.set_text("Example");
        state.refresh(&ctx);
        assert!(!state.is_bento_grid_active());
        view.layout(
            &config,
            &state,
            LAUNCHER_BENTO_W as f32,
            LAUNCHER_BENTO_H as f32,
            1.0,
            &mut text,
        );
        let list_count = view
            .hit_actions
            .values()
            .filter(|a| matches!(a, LauncherUiAction::SelectAndActivate(_)))
            .count();
        assert_eq!(list_count, BENTO_LIST_MAX_VISIBLE_ROWS);
    }

    #[test]
    fn minimal_layout_emits_compact_row_hit_targets() {
        let entries = sample_entries_many();
        let (windows, workspaces) = test_window_and_workspace();
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &windows,
            workspaces: &workspaces,
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        let mut config = ShellConfig::default();
        config.launcher.layout = LauncherLayout::Minimal;
        let mut state = LauncherState::new(LauncherMode::All, 8);
        state.set_layout(LauncherLayout::Minimal, 8);
        state.refresh(&ctx);

        let mut text = TextEngine::new();
        let mut view = LauncherView::new();
        view.layout(
            &config,
            &state,
            LAUNCHER_MINIMAL_W as f32,
            LAUNCHER_MINIMAL_H as f32,
            1.0,
            &mut text,
        );
        assert_draw_ops_within(&view, LAUNCHER_MINIMAL_W as f32, LAUNCHER_MINIMAL_H as f32);

        let row_targets: Vec<_> = view
            .last_layout()
            .hit_rects
            .iter()
            .filter_map(|hr| match view.hit_actions.get(&hr.id) {
                Some(LauncherUiAction::SelectAndActivate(idx)) => Some((*idx, hr.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(row_targets.len(), MINIMAL_MAX_VISIBLE_ROWS);
        assert_eq!(view.icon_slots.len(), MINIMAL_MAX_VISIBLE_ROWS);
        assert_eq!(view.hit_actions.len(), MINIMAL_MAX_VISIBLE_ROWS);

        let first_slot_rect = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == view.icon_slots[0].0)
            .map(|hr| hr.rect)
            .expect("minimal icon slot");
        assert!((first_slot_rect.width - 20.0).abs() < 0.5);
        assert!((first_slot_rect.height - 20.0).abs() < 0.5);
        assert_eq!(
            view.hit_test(
                first_slot_rect.x + first_slot_rect.width * 0.5,
                first_slot_rect.y + first_slot_rect.height * 0.5,
            ),
            Some(LauncherUiAction::SelectAndActivate(0))
        );

        // Empty query emits zero hit targets and zero icon slots.
        state.input.set_text("zzzznonexistentapp12345");
        state.refresh(&ctx);
        view.layout(
            &config,
            &state,
            LAUNCHER_MINIMAL_W as f32,
            LAUNCHER_MINIMAL_H as f32,
            1.0,
            &mut text,
        );
        assert!(view.hit_actions.is_empty());
        assert!(view.icon_slots.is_empty());
    }
}
