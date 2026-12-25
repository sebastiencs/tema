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
    launcher::{EffectiveMode, LauncherItem, LauncherItemKind, LauncherSection, LauncherState},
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
const DEFAULT_ICON_CACHE_ENTRIES: usize = 256;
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
    /// Create an empty [`LauncherIconCache`] capped at 256 entries.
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

    /// Compute the Command Palette (`palette`) `taffy` layout for `(phys_w, phys_h)` at `scale`.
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

        let search_bar = build_search_bar(theme, state, inner_w, s, border_w, text);
        let divider = build_divider(theme, s);
        let results = build_results_list(
            theme,
            state,
            self.hover_item,
            inner_w,
            s,
            border_w,
            &mut next_hit_id,
            &mut self.hit_actions,
            &mut self.icon_slots,
            text,
        );
        let footer = build_footer(theme, state, s);

        let mut root_children = vec![search_bar, divider, results, footer];
        if state.actions_popover_open && !state.selected_app_actions().is_empty() {
            let popover_hit_id = HitId(900_000);
            self.popover_hit_id = Some(popover_hit_id);
            root_children.push(build_actions_popover(
                theme,
                state,
                s,
                border_w,
                popover_hit_id,
                &mut next_hit_id,
                &mut self.hit_actions,
                text,
            ));
        }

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
            content: UiContent::Container(root_children),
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

    /// Recompute layout, paint all `palette` nodes, and render cached icons or monograms.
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
                let shaped = text.shape_line(
                    monogram,
                    &config.theme.font,
                    14.0 * s * anim_scale,
                    true,
                    None,
                );
                let gx = rect.x + (rect.width - shaped.width) * 0.5;
                let gy = rect.y + (rect.height - shaped.height) * 0.5;
                pending_monograms.push((gx, gy, shaped));
            }
        }

        if !pending_monograms.is_empty() {
            renderer.sync_text_atlas(text);
            let color = fade_rgba(config.theme.secondary_text, t);
            for (gx, gy, shaped) in &pending_monograms {
                renderer.draw_text(*gx, *gy, shaped, color);
            }
        }
    }
}

fn build_search_bar(
    theme: &ThemeConfig,
    state: &LauncherState,
    inner_w: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
) -> UiNode {
    let pad_x = 16.0 * s;
    let gap_x = 10.0 * s;
    let icon_glyph = "󰍉";
    let icon_size = 16.0 * s;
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

    let avail_text_w = (inner_w - 2.0 * pad_x - icon_w - gap_x - pill_w).max(60.0 * s);
    let input_font_size = 14.5 * s;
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
                height: Dimension::length(48.0 * s),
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

#[allow(clippy::too_many_arguments)]
fn build_results_list(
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
    let pad_x = 12.0 * s;
    let pad_y = 8.0 * s;
    let row_inner_base_w = (inner_w - 2.0 * pad_x).max(60.0 * s);

    if state.items.is_empty() {
        return UiNode {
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
        };
    }

    let max_rows = state.visible_rows.min(PALETTE_MAX_VISIBLE_ROWS);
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

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            flex_grow: 1.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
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
            border: uniform_rect(row_border_w),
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
}
