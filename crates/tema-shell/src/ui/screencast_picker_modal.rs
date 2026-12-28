use std::{collections::HashMap, time::Instant};

use {
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection,
        JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
    },
    xkbcommon::xkb::keysyms,
};

use crate::{
    config::{AnimationStyle, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, GlesTexture, RectF, RoundedRectStyle, TextEngine},
    ui::{
        fade_rgba,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
        lerp_rgba, ModalMotion,
    },
};

pub const SCREENCAST_PICKER_LOGICAL_W: u32 = 760;
pub const SCREENCAST_PICKER_LOGICAL_H: u32 = 520;
pub const SCREENCAST_PICKER_MAX_VISIBLE_CARDS: usize = 6;

const HIT_TAB_MONITORS: HitId = HitId(1);
const HIT_TAB_WINDOWS: HitId = HitId(2);
const HIT_REMEMBER: HitId = HitId(3);
const HIT_CANCEL: HitId = HitId(4);
const HIT_CONFIRM: HitId = HitId(5);
const CARD_HIT_BASE: u64 = 100;
const THUMB_SENTINEL_BASE: u64 = u64::MAX - 100;

const MONITOR_ICON: &str = "\u{f108}";
const WINDOW_ICON: &str = "\u{f2d0}";
const CHECK_ICON: &str = "\u{f00c}";

/// Canonical item ID constructor for monitor sources shared with the portal worker.
pub fn monitor_item_id(wl_output_id: u32) -> String {
    format!("monitor:{wl_output_id}")
}

/// Canonical item ID constructor for window sources shared with the portal worker.
pub fn window_item_id(handle_id: u32) -> String {
    format!("window:{handle_id}")
}

/// Active source-category tab in [`ScreenCastPickerModalView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScreenCastPickerTab {
    Monitors,
    Windows,
}

/// Selectable monitor or window entry displayed in [`ScreenCastPickerModalView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScreenCastPickerItem {
    /// Stable item key from `monitor_item_id` or `window_item_id`.
    pub id: String,
    pub tab: ScreenCastPickerTab,
    pub title: String,
    pub subtitle: String,
    /// Native dimensions `(width, height)` when known (0 for windows before capture;
    /// `build_and_render` prefers `tex.width()`/`tex.height()` when a live texture is present,
    /// falling back to `(source_width, source_height)` or `16:9`).
    pub source_width: u32,
    pub source_height: u32,
}

/// Configuration describing what the ScreenCast picker allows for the current session.
#[derive(Clone, Debug)]
pub struct ScreenCastPickerConfig {
    pub app_id: String,
    pub allow_monitors: bool,
    pub allow_windows: bool,
    pub multiple: bool,
    pub allow_persist: bool,
}

/// User action emitted by pointer hit-testing or keyboard handling on [`ScreenCastPickerModalView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScreenCastPickerAction {
    SelectTab(ScreenCastPickerTab),
    ToggleItem(String),
    ToggleRemember,
    Confirm,
    Cancel,
}

/// Centered `LAYER_OVERLAY` ScreenCast Source Picker modal view with live-thumbnail slots.
pub struct ScreenCastPickerModalView {
    active_tab: ScreenCastPickerTab,
    selected_ids: Vec<String>,
    focused_index: usize,
    remember: bool,
    last_layout: LayoutOutput,
    card_thumb_rects: Vec<(String, RectF)>,
    card_hit_map: Vec<(HitId, String)>,
    motion: ModalMotion,
}

impl ScreenCastPickerModalView {
    /// Create a new [`ScreenCastPickerModalView`] for `cfg`, pre-selecting the first item
    /// on the initial active tab if present.
    pub fn new(cfg: &ScreenCastPickerConfig, items: &[ScreenCastPickerItem]) -> Self {
        let active_tab = if cfg.allow_monitors {
            ScreenCastPickerTab::Monitors
        } else {
            ScreenCastPickerTab::Windows
        };
        let selected_ids = items
            .iter()
            .find(|item| item.tab == active_tab)
            .map(|item| vec![item.id.clone()])
            .unwrap_or_default();

        Self {
            active_tab,
            selected_ids,
            focused_index: 0,
            remember: false,
            last_layout: LayoutOutput::default(),
            card_thumb_rects: Vec::new(),
            card_hit_map: Vec::new(),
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

    /// Currently active source-category tab.
    pub fn active_tab(&self) -> ScreenCastPickerTab {
        self.active_tab
    }

    /// Currently selected source IDs.
    pub fn selected_ids(&self) -> &[String] {
        &self.selected_ids
    }

    /// Whether `"Remember this choice"` is checked.
    pub fn remember(&self) -> bool {
        self.remember
    }

    /// Toggle the `"Remember this choice"` checkbox state.
    pub fn toggle_remember(&mut self) {
        self.remember = !self.remember;
    }

    /// Switch to `tab` and reset keyboard focus to the first card.
    pub fn set_tab(&mut self, tab: ScreenCastPickerTab) {
        self.active_tab = tab;
        self.focused_index = 0;
    }

    /// Select or toggle `id` according to `multiple`.
    pub fn toggle_item(&mut self, id: &str, multiple: bool) {
        if !multiple {
            self.selected_ids.clear();
            self.selected_ids.push(id.to_string());
        } else if let Some(pos) = self.selected_ids.iter().position(|existing| existing == id) {
            self.selected_ids.remove(pos);
        } else {
            self.selected_ids.push(id.to_string());
        }
    }

    /// Whether at least one source is currently selected so Share can confirm.
    pub fn can_confirm(&self) -> bool {
        !self.selected_ids.is_empty()
    }

    /// Remove any selected IDs that are no longer present in `valid_ids`.
    pub fn prune_missing_items(&mut self, valid_ids: &[String]) {
        self.selected_ids
            .retain(|id| valid_ids.iter().any(|valid| valid == id));
    }

    /// Physical thumbnail slot rectangles for the currently visible cards, already transformed
    /// by the modal's active open/close/nudge motion.
    pub fn card_thumb_rects(&self) -> &[(String, RectF)] {
        &self.card_thumb_rects
    }

    /// Return up to [`SCREENCAST_PICKER_MAX_VISIBLE_CARDS`] item IDs belonging to `active_tab`.
    pub fn visible_item_ids(&self, items: &[ScreenCastPickerItem]) -> Vec<String> {
        items
            .iter()
            .filter(|item| item.tab == self.active_tab)
            .take(SCREENCAST_PICKER_MAX_VISIBLE_CARDS)
            .map(|item| item.id.clone())
            .collect()
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale` and extract `card_thumb_rects`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        picker_cfg: &ScreenCastPickerConfig,
        items: &[ScreenCastPickerItem],
        hovered_hit: Option<HitId>,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        let theme = &config.theme;
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let pad_x = 24.0 * s;
        let pad_top = 20.0 * s;
        let pad_bottom = 20.0 * s;
        let gap = 14.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let inner_w = (w - 2.0 * (pad_x + border_w)).max(120.0);

        self.card_thumb_rects.clear();
        self.card_hit_map.clear();

        let visible_items: Vec<&ScreenCastPickerItem> = items
            .iter()
            .filter(|item| item.tab == self.active_tab)
            .take(SCREENCAST_PICKER_MAX_VISIBLE_CARDS)
            .collect();

        let header_h = 36.0 * s;
        let footer_h = 38.0 * s;
        let body_h = (h - pad_top - pad_bottom - 2.0 * border_w - header_h - footer_h - 2.0 * gap)
            .max(120.0);

        let header = build_header(
            theme,
            picker_cfg,
            self.active_tab,
            hovered_hit,
            inner_w,
            header_h,
            s,
            border_w,
        );
        let body = build_grid_body(
            theme,
            &visible_items,
            self.active_tab,
            &self.selected_ids,
            self.focused_index,
            picker_cfg.multiple,
            hovered_hit,
            inner_w,
            body_h,
            s,
            &mut self.card_hit_map,
        );
        let footer = build_footer(
            theme,
            picker_cfg,
            self.remember,
            self.can_confirm(),
            hovered_hit,
            inner_w,
            footer_h,
            s,
            border_w,
        );

        let card_border = lerp_rgba(theme.accent, theme.highlight, 0.25);
        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::STRETCH,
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
            content: UiContent::Container(vec![header, body, footer]),
        };

        self.last_layout = compute_layout(&root, w, h, text);

        let mut extracted_thumbs: Vec<(usize, RectF)> = Vec::new();
        self.last_layout.hit_rects.retain(|hr| {
            if hr.id.0 <= THUMB_SENTINEL_BASE
                && hr.id.0 > THUMB_SENTINEL_BASE - SCREENCAST_PICKER_MAX_VISIBLE_CARDS as u64
            {
                let idx = (THUMB_SENTINEL_BASE - hr.id.0) as usize;
                extracted_thumbs.push((idx, hr.rect));
                false
            } else {
                true
            }
        });
        extracted_thumbs.sort_by_key(|(idx, _)| *idx);
        for (idx, rect) in extracted_thumbs {
            if let Some(item) = visible_items.get(idx) {
                self.card_thumb_rects.push((item.id.clone(), rect));
            }
        }

        self.motion.apply_to_layout(&mut self.last_layout, w, h, s);
        let (dx, dy, card_scale, alpha) = self.motion.transform(s);
        if (alpha - 1.0).abs() > 1e-4
            || (card_scale - 1.0).abs() > 1e-4
            || dx.abs() > 1e-3
            || dy.abs() > 1e-3
        {
            let cx = w * 0.5;
            let cy = h * 0.5;
            for (_, rect) in &mut self.card_thumb_rects {
                rect.x = cx + (rect.x - cx) * card_scale + dx;
                rect.y = cy + (rect.y - cy) * card_scale + dy;
                rect.width *= card_scale;
                rect.height *= card_scale;
            }
        }
    }

    /// Recompute layout, paint the modal UI, and render live thumbnails or placeholders.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
        picker_cfg: &ScreenCastPickerConfig,
        items: &[ScreenCastPickerItem],
        thumbnails: &HashMap<String, &GlesTexture>,
        hovered_hit: Option<HitId>,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) {
        self.layout(config, picker_cfg, items, hovered_hit, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);

        let s = scale.max(0.5);
        let (_, _, card_scale, alpha) = self.motion.transform(s);
        let tint = fade_rgba(Rgba::rgb(0xFF, 0xFF, 0xFF), alpha);
        if tint.a == 0 {
            return;
        }
        let thumb_radius = 8.0 * s * card_scale;
        let border_w = (1.0 * s).max(1.0) * card_scale;

        for (item_id, thumb_rect) in &self.card_thumb_rects {
            if let Some(tex) = thumbnails.get(item_id) {
                let fitted_rect =
                    letterbox_rect(*thumb_rect, tex.width().max(1), tex.height().max(1));
                renderer.draw_texture(fitted_rect, thumb_radius, tex, tint);
            } else {
                let placeholder_fill = fade_rgba(
                    lerp_rgba(config.theme.background, config.theme.surface, 0.35),
                    alpha,
                );
                let placeholder_border = fade_rgba(config.theme.accent, 0.55 * alpha);
                renderer.draw_rounded_rect(
                    *thumb_rect,
                    rounded_style(placeholder_fill, thumb_radius, border_w, placeholder_border),
                );

                let is_monitor = items
                    .iter()
                    .find(|it| &it.id == item_id)
                    .map(|it| it.tab == ScreenCastPickerTab::Monitors)
                    .unwrap_or_else(|| self.active_tab == ScreenCastPickerTab::Monitors);
                let glyph = if is_monitor { MONITOR_ICON } else { WINDOW_ICON };
                let mut shaped =
                    text.shape_line(glyph, &config.theme.font, 26.0 * s * card_scale, false, None);
                shaped.normalize_to_ink_bounds();
                let gx = thumb_rect.x + (thumb_rect.width - shaped.width) * 0.5;
                let gy = thumb_rect.y + (thumb_rect.height - shaped.height) * 0.5;
                renderer.sync_text_atlas(text);
                renderer.draw_text(gx, gy, &shaped, fade_rgba(config.theme.muted, alpha));
            }
        }
    }

    /// Hit-test tabs, source cards, remember toggle, and footer buttons at `(px, py)`.
    pub fn hit_test(&self, px: f32, py: f32) -> Option<(HitId, ScreenCastPickerAction)> {
        if self.motion.is_closing() {
            return None;
        }
        let hit_id = self.last_layout.hit_test(px, py)?;
        match hit_id {
            HIT_TAB_MONITORS => {
                Some((hit_id, ScreenCastPickerAction::SelectTab(ScreenCastPickerTab::Monitors)))
            }
            HIT_TAB_WINDOWS => {
                Some((hit_id, ScreenCastPickerAction::SelectTab(ScreenCastPickerTab::Windows)))
            }
            HIT_REMEMBER => Some((hit_id, ScreenCastPickerAction::ToggleRemember)),
            HIT_CANCEL => Some((hit_id, ScreenCastPickerAction::Cancel)),
            HIT_CONFIRM => self
                .can_confirm()
                .then_some((hit_id, ScreenCastPickerAction::Confirm)),
            _ => self
                .card_hit_map
                .iter()
                .find(|(card_hit, _)| *card_hit == hit_id)
                .map(|(_, item_id)| (hit_id, ScreenCastPickerAction::ToggleItem(item_id.clone()))),
        }
    }

    /// Translate an XKB keysym into a [`ScreenCastPickerAction`] without mutating tab,
    /// selection, or remember state (only `focused_index` updates for arrow navigation).
    pub fn handle_key(
        &mut self,
        keysym: u32,
        picker_cfg: &ScreenCastPickerConfig,
        items: &[ScreenCastPickerItem],
    ) -> Option<ScreenCastPickerAction> {
        match keysym {
            keysyms::KEY_Escape => Some(ScreenCastPickerAction::Cancel),
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => self
                .can_confirm()
                .then_some(ScreenCastPickerAction::Confirm),
            keysyms::KEY_Tab => {
                if picker_cfg.allow_monitors && picker_cfg.allow_windows {
                    let other_tab = match self.active_tab {
                        ScreenCastPickerTab::Monitors => ScreenCastPickerTab::Windows,
                        ScreenCastPickerTab::Windows => ScreenCastPickerTab::Monitors,
                    };
                    Some(ScreenCastPickerAction::SelectTab(other_tab))
                } else {
                    None
                }
            }
            keysyms::KEY_Left | keysyms::KEY_Up => {
                let visible = self.visible_item_ids(items);
                if visible.is_empty() {
                    return None;
                }
                let len = visible.len();
                let cur = self.focused_index.min(len - 1);
                self.focused_index = if cur == 0 { len - 1 } else { cur - 1 };
                if !picker_cfg.multiple {
                    Some(ScreenCastPickerAction::ToggleItem(visible[self.focused_index].clone()))
                } else {
                    None
                }
            }
            keysyms::KEY_Right | keysyms::KEY_Down => {
                let visible = self.visible_item_ids(items);
                if visible.is_empty() {
                    return None;
                }
                let len = visible.len();
                let cur = self.focused_index.min(len - 1);
                self.focused_index = (cur + 1) % len;
                if !picker_cfg.multiple {
                    Some(ScreenCastPickerAction::ToggleItem(visible[self.focused_index].clone()))
                } else {
                    None
                }
            }
            keysyms::KEY_space => {
                if !picker_cfg.multiple {
                    return None;
                }
                let visible = self.visible_item_ids(items);
                if visible.is_empty() {
                    return None;
                }
                let idx = self.focused_index.min(visible.len() - 1);
                Some(ScreenCastPickerAction::ToggleItem(visible[idx].clone()))
            }
            _ => None,
        }
    }
}

fn letterbox_rect(bounds: RectF, src_w: u32, src_h: u32) -> RectF {
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return bounds;
    }
    let sw = src_w.max(1) as f32;
    let sh = src_h.max(1) as f32;
    let scale = (bounds.width / sw).min(bounds.height / sh);
    let w = (sw * scale).min(bounds.width);
    let h = (sh * scale).min(bounds.height);
    RectF {
        x: bounds.x + (bounds.width - w) * 0.5,
        y: bounds.y + (bounds.height - h) * 0.5,
        width: w,
        height: h,
    }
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

#[allow(clippy::too_many_arguments)]
fn build_header(
    theme: &ThemeConfig,
    picker_cfg: &ScreenCastPickerConfig,
    active_tab: ScreenCastPickerTab,
    hovered_hit: Option<HitId>,
    inner_w: f32,
    header_h: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let app = picker_cfg.app_id.trim();
    let raw_title = if app.is_empty() {
        "Share Screen".to_string()
    } else {
        format!("Share Screen with {app}")
    };
    let title = truncate_chars(&raw_title, 38);

    let title_node = text_node(title, theme, 15.0 * s, true, theme.text, Some(inner_w * 0.62));

    let mut tab_nodes = Vec::new();
    if picker_cfg.allow_monitors {
        tab_nodes.push(build_tab_pill(
            "Monitors",
            MONITOR_ICON,
            active_tab == ScreenCastPickerTab::Monitors,
            hovered_hit == Some(HIT_TAB_MONITORS),
            HIT_TAB_MONITORS,
            theme,
            s,
        ));
    }
    if picker_cfg.allow_windows {
        tab_nodes.push(build_tab_pill(
            "Windows",
            WINDOW_ICON,
            active_tab == ScreenCastPickerTab::Windows,
            hovered_hit == Some(HIT_TAB_WINDOWS),
            HIT_TAB_WINDOWS,
            theme,
            s,
        ));
    }

    let tabs_container = if tab_nodes.is_empty() {
        UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        }
    } else {
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                padding: uniform_rect(3.0 * s),
                border: uniform_rect(border_w),
                gap: Size {
                    width: LengthPercentage::length(4.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.surface,
                10.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(tab_nodes),
        }
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(inner_w),
                height: Dimension::length(header_h),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![title_node, tabs_container]),
    }
}

fn build_tab_pill(
    label: &str,
    glyph: &str,
    active: bool,
    hovered: bool,
    hit_id: HitId,
    theme: &ThemeConfig,
    s: f32,
) -> UiNode {
    let fill = if active {
        theme.highlight
    } else if hovered {
        lerp_rgba(theme.surface, theme.accent, 0.7)
    } else {
        Rgba::new(0, 0, 0, 0)
    };
    let text_color = if active {
        theme.background
    } else if hovered {
        theme.text
    } else {
        theme.secondary_text
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(5.0 * s),
                bottom: LengthPercentage::length(5.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            7.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            icon_node(glyph, theme, 12.0 * s, text_color),
            text_node(label, theme, 12.0 * s, active, text_color, None),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_grid_body(
    theme: &ThemeConfig,
    visible_items: &[&ScreenCastPickerItem],
    active_tab: ScreenCastPickerTab,
    selected_ids: &[String],
    focused_index: usize,
    multiple: bool,
    hovered_hit: Option<HitId>,
    inner_w: f32,
    body_h: f32,
    s: f32,
    card_hit_map: &mut Vec<(HitId, String)>,
) -> UiNode {
    if visible_items.is_empty() {
        let (glyph, msg) = match active_tab {
            ScreenCastPickerTab::Monitors => (MONITOR_ICON, "No monitors available"),
            ScreenCastPickerTab::Windows => (WINDOW_ICON, "No windows available"),
        };
        return UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_grow: 1.0,
                size: Size {
                    width: Dimension::length(inner_w),
                    height: Dimension::length(body_h),
                },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(10.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.surface, 0.55),
                12.0 * s,
                (1.0 * s).max(1.0),
                fade_rgba(theme.accent, 0.5),
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                icon_node(glyph, theme, 28.0 * s, theme.muted),
                text_node(
                    msg,
                    theme,
                    13.0 * s,
                    false,
                    theme.secondary_text,
                    Some(inner_w - 40.0 * s),
                ),
            ]),
        };
    }

    let count = visible_items.len();
    let cols = if count >= 5 { 3 } else { 2 };
    let rows = count.div_ceil(cols);
    let grid_gap = 12.0 * s;
    let card_pad = 8.0 * s;
    let card_border_w = (1.5 * s).max(1.5);
    let meta_gap = 6.0 * s;
    let meta_h = 32.0 * s;
    let card_overhead_h = 2.0 * (card_pad + card_border_w) + meta_gap + meta_h;

    let max_row_h = ((body_h - (rows.saturating_sub(1) as f32) * grid_gap) / rows as f32).max(80.0);
    let max_thumb_h = (max_row_h - card_overhead_h).max(40.0);

    let max_card_w = (inner_w - ((cols - 1) as f32) * grid_gap) / cols as f32;
    let max_thumb_w = (max_card_w - 2.0 * (card_pad + card_border_w)).max(60.0);

    let thumb_h_from_w = max_thumb_w * (9.0 / 16.0);
    let (thumb_w, thumb_h) = if thumb_h_from_w <= max_thumb_h {
        (max_thumb_w, thumb_h_from_w)
    } else {
        (max_thumb_h * (16.0 / 9.0), max_thumb_h)
    };
    let card_w = thumb_w + 2.0 * (card_pad + card_border_w);
    let card_h = thumb_h + card_overhead_h;
    let clamped_focus = focused_index.min(count - 1);

    let mut row_nodes = Vec::with_capacity(rows);
    for (row_idx, chunk) in visible_items.chunks(cols).enumerate() {
        let mut row_cards = Vec::with_capacity(chunk.len());
        for (col_idx, item) in chunk.iter().enumerate() {
            let idx = row_idx * cols + col_idx;
            let hit_id = HitId(CARD_HIT_BASE + idx as u64);
            let thumb_sentinel = HitId(THUMB_SENTINEL_BASE - idx as u64);
            card_hit_map.push((hit_id, item.id.clone()));

            let is_selected = selected_ids.iter().any(|id| id == &item.id);
            let is_hovered = hovered_hit == Some(hit_id);
            let is_focused = idx == clamped_focus;

            row_cards.push(build_source_card(
                theme,
                item,
                card_w,
                card_h,
                thumb_w,
                thumb_h,
                card_pad,
                card_border_w,
                meta_gap,
                meta_h,
                is_selected,
                is_hovered,
                is_focused,
                multiple,
                hit_id,
                thumb_sentinel,
                s,
            ));
        }

        row_nodes.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::CENTER,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::length(inner_w),
                    height: Dimension::length(card_h),
                },
                gap: Size {
                    width: LengthPercentage::length(grid_gap),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(row_cards),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            size: Size {
                width: Dimension::length(inner_w),
                height: Dimension::length(body_h),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(grid_gap),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(row_nodes),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_source_card(
    theme: &ThemeConfig,
    item: &ScreenCastPickerItem,
    card_w: f32,
    card_h: f32,
    thumb_w: f32,
    thumb_h: f32,
    card_pad: f32,
    card_border_w: f32,
    meta_gap: f32,
    meta_h: f32,
    is_selected: bool,
    is_hovered: bool,
    is_focused: bool,
    multiple: bool,
    hit_id: HitId,
    thumb_sentinel: HitId,
    s: f32,
) -> UiNode {
    let fill = if is_selected {
        lerp_rgba(theme.surface, theme.highlight, 0.14)
    } else if is_hovered {
        lerp_rgba(theme.surface, theme.accent, 0.45)
    } else {
        theme.surface
    };
    let border_color = if is_selected {
        theme.highlight
    } else if is_hovered {
        lerp_rgba(theme.accent, theme.highlight, 0.6)
    } else if is_focused {
        lerp_rgba(theme.accent, theme.highlight, 0.35)
    } else {
        theme.accent
    };

    let thumb_slot = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(thumb_w),
                height: Dimension::length(thumb_h),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            lerp_rgba(theme.background, theme.surface, 0.3),
            8.0 * s,
            (1.0 * s).max(1.0),
            fade_rgba(theme.accent, 0.55),
        )),
        hit_id: Some(thumb_sentinel),
        content: UiContent::Container(Vec::new()),
    };

    let badge_size = 18.0 * s;
    let text_max_w = (thumb_w - badge_size - 8.0 * s).max(40.0);
    let title_size = 11.5 * s;
    let sub_size = 10.0 * s;
    let title_max_chars = ((text_max_w / (0.64 * title_size)).floor() as usize).max(8);
    let sub_max_chars = ((text_max_w / (0.64 * sub_size)).floor() as usize).max(10);

    let title_text = truncate_chars(item.title.trim(), title_max_chars);
    let sub_raw = if item.subtitle.trim().is_empty() {
        match item.tab {
            ScreenCastPickerTab::Monitors => "Display".to_string(),
            ScreenCastPickerTab::Windows => "Window".to_string(),
        }
    } else {
        item.subtitle.trim().to_string()
    };
    let sub_text = truncate_chars(&sub_raw, sub_max_chars);

    let text_col = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            size: Size { width: Dimension::auto(), height: Dimension::length(meta_h) },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(1.5 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title_text, theme, title_size, true, theme.text, Some(text_max_w)),
            text_node(sub_text, theme, sub_size, false, theme.secondary_text, Some(text_max_w)),
        ]),
    };

    let badge_node = if is_selected {
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(badge_size),
                    height: Dimension::length(badge_size),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.highlight,
                badge_size * 0.5,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(vec![icon_node(
                CHECK_ICON,
                theme,
                10.5 * s,
                theme.background,
            )]),
        }
    } else {
        let ring_color = if multiple { theme.accent } else { fade_rgba(theme.accent, 0.35) };
        UiNode {
            style: Style {
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(badge_size),
                    height: Dimension::length(badge_size),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                Rgba::new(0, 0, 0, 0),
                badge_size * 0.5,
                (1.2 * s).max(1.0),
                ring_color,
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        }
    };

    let meta_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size {
                width: Dimension::length(thumb_w),
                height: Dimension::length(meta_h),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_col, badge_node]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(card_w),
                height: Dimension::length(card_h),
            },
            padding: uniform_rect(card_pad),
            border: uniform_rect(card_border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(meta_gap),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            12.0 * s,
            card_border_w,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![thumb_slot, meta_row]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_footer(
    theme: &ThemeConfig,
    picker_cfg: &ScreenCastPickerConfig,
    remember: bool,
    can_confirm: bool,
    hovered_hit: Option<HitId>,
    inner_w: f32,
    footer_h: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let mut children = Vec::new();

    if picker_cfg.allow_persist {
        children.push(build_remember_toggle(
            theme,
            remember,
            hovered_hit == Some(HIT_REMEMBER),
            s,
            border_w,
        ));
    }

    children.push(UiNode {
        style: Style { flex_grow: 1.0, ..Default::default() },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    });

    let cancel_hover = hovered_hit == Some(HIT_CANCEL);
    let cancel_fill =
        if cancel_hover { lerp_rgba(theme.surface, theme.accent, 0.45) } else { theme.surface };
    let cancel_border =
        if cancel_hover { lerp_rgba(theme.accent, theme.highlight, 0.5) } else { theme.accent };

    let confirm_hover = can_confirm && hovered_hit == Some(HIT_CONFIRM);
    let (confirm_fill, confirm_border, confirm_text) = if !can_confirm {
        (fade_rgba(theme.surface, 0.7), fade_rgba(theme.accent, 0.5), theme.muted)
    } else if confirm_hover {
        let hi = lerp_rgba(theme.highlight, Rgba::rgb(0xFF, 0xFF, 0xFF), 0.16);
        (hi, hi, theme.background)
    } else {
        (theme.highlight, theme.highlight, theme.background)
    };

    let buttons = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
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
                "Cancel",
                cancel_fill,
                cancel_border,
                theme.text,
                HIT_CANCEL,
                theme,
                border_w,
                s,
            ),
            build_action_button(
                "Share",
                confirm_fill,
                confirm_border,
                confirm_text,
                HIT_CONFIRM,
                theme,
                border_w,
                s,
            ),
        ]),
    };
    children.push(buttons);

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(inner_w),
                height: Dimension::length(footer_h),
            },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn build_remember_toggle(
    theme: &ThemeConfig,
    remember: bool,
    hovered: bool,
    s: f32,
    border_w: f32,
) -> UiNode {
    let box_size = 18.0 * s;
    let box_fill = if remember {
        theme.highlight
    } else if hovered {
        lerp_rgba(theme.surface, theme.accent, 0.5)
    } else {
        theme.surface
    };
    let box_border = if remember {
        theme.highlight
    } else if hovered {
        lerp_rgba(theme.accent, theme.highlight, 0.5)
    } else {
        theme.accent
    };
    let checkbox_children = if remember {
        vec![icon_node(CHECK_ICON, theme, 10.5 * s, theme.background)]
    } else {
        Vec::new()
    };

    let checkbox = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(box_size),
                height: Dimension::length(box_size),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            box_fill,
            5.0 * s,
            border_w,
            box_border,
        )),
        hit_id: None,
        content: UiContent::Container(checkbox_children),
    };

    let label = text_node(
        "Remember this choice",
        theme,
        12.0 * s,
        false,
        if hovered { theme.text } else { theme.secondary_text },
        None,
    );

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(4.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::length(4.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_REMEMBER),
        content: UiContent::Container(vec![checkbox, label]),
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
    let btn_h = (36.0 * s).max(24.0);
    let btn_w = 104.0 * s;
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::CENTER,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(btn_w),
                height: Dimension::length(btn_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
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

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp, std::time::Duration};

    fn sample_cfg(
        allow_monitors: bool,
        allow_windows: bool,
        multiple: bool,
        allow_persist: bool,
    ) -> ScreenCastPickerConfig {
        ScreenCastPickerConfig {
            app_id: "obs-studio".to_string(),
            allow_monitors,
            allow_windows,
            multiple,
            allow_persist,
        }
    }

    fn sample_items() -> Vec<ScreenCastPickerItem> {
        vec![
            ScreenCastPickerItem {
                id: monitor_item_id(1),
                tab: ScreenCastPickerTab::Monitors,
                title: "DP-1".to_string(),
                subtitle: "2560x1440".to_string(),
                source_width: 2560,
                source_height: 1440,
            },
            ScreenCastPickerItem {
                id: monitor_item_id(2),
                tab: ScreenCastPickerTab::Monitors,
                title: "HDMI-A-1".to_string(),
                subtitle: "1920x1080".to_string(),
                source_width: 1920,
                source_height: 1080,
            },
            ScreenCastPickerItem {
                id: window_item_id(10),
                tab: ScreenCastPickerTab::Windows,
                title: "Mozilla Firefox".to_string(),
                subtitle: "firefox".to_string(),
                source_width: 0,
                source_height: 0,
            },
            ScreenCastPickerItem {
                id: window_item_id(11),
                tab: ScreenCastPickerTab::Windows,
                title: "Alacritty".to_string(),
                subtitle: "Alacritty".to_string(),
                source_width: 0,
                source_height: 0,
            },
        ]
    }

    fn hit_rect(out: &LayoutOutput, id: HitId) -> RectF {
        out.hit_rects
            .iter()
            .find(|hr| hr.id == id)
            .map(|hr| hr.rect)
            .expect("expected hit rect")
    }

    #[test]
    fn screencast_picker_single_and_multi_select_behavior() {
        let items = sample_items();

        // Single-select pre-selects first item on active tab and replaces selection.
        let single_cfg = sample_cfg(true, true, false, true);
        let mut view = ScreenCastPickerModalView::new(&single_cfg, &items);
        assert_eq!(view.active_tab(), ScreenCastPickerTab::Monitors);
        assert_eq!(view.selected_ids(), &[monitor_item_id(1)]);
        assert!(view.can_confirm());

        view.toggle_item(&monitor_item_id(2), false);
        assert_eq!(view.selected_ids(), &[monitor_item_id(2)]);

        // Re-selecting in single-select keeps it selected.
        view.toggle_item(&monitor_item_id(2), false);
        assert_eq!(view.selected_ids(), &[monitor_item_id(2)]);

        // Multi-select toggles items independently and can become empty.
        let multi_cfg = sample_cfg(true, true, true, true);
        let mut multi_view = ScreenCastPickerModalView::new(&multi_cfg, &items);
        assert_eq!(multi_view.selected_ids(), &[monitor_item_id(1)]);

        multi_view.toggle_item(&monitor_item_id(2), true);
        assert_eq!(multi_view.selected_ids(), &[monitor_item_id(1), monitor_item_id(2)]);

        multi_view.toggle_item(&monitor_item_id(1), true);
        assert_eq!(multi_view.selected_ids(), &[monitor_item_id(2)]);
        assert!(multi_view.can_confirm());

        multi_view.toggle_item(&monitor_item_id(2), true);
        assert!(multi_view.selected_ids().is_empty());
        assert!(!multi_view.can_confirm());

        // Prune removes stale IDs while keeping valid ones.
        multi_view.toggle_item(&monitor_item_id(1), true);
        multi_view.toggle_item(&window_item_id(10), true);
        multi_view.prune_missing_items(&[window_item_id(10), monitor_item_id(2)]);
        assert_eq!(multi_view.selected_ids(), &[window_item_id(10)]);
    }

    #[test]
    fn screencast_picker_tabs_and_layout_hit_testing() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let items = sample_items();

        // Monitors-only hides Windows tab.
        let mon_only_cfg = sample_cfg(true, false, false, false);
        let mut mon_view = ScreenCastPickerModalView::new(&mon_only_cfg, &items);
        mon_view.layout(
            &config,
            &mon_only_cfg,
            &items,
            None,
            SCREENCAST_PICKER_LOGICAL_W as f32,
            SCREENCAST_PICKER_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        assert!(mon_view
            .last_layout()
            .hit_rects
            .iter()
            .any(|hr| hr.id == HIT_TAB_MONITORS));
        assert!(!mon_view
            .last_layout()
            .hit_rects
            .iter()
            .any(|hr| hr.id == HIT_TAB_WINDOWS));
        assert!(!mon_view
            .last_layout()
            .hit_rects
            .iter()
            .any(|hr| hr.id == HIT_REMEMBER));
        assert_eq!(mon_view.card_thumb_rects().len(), 2);

        // Both tabs + allow_persist shows all controls and populates thumb rects.
        let both_cfg = sample_cfg(true, true, true, true);
        let mut view = ScreenCastPickerModalView::new(&both_cfg, &items);
        view.layout(
            &config,
            &both_cfg,
            &items,
            None,
            SCREENCAST_PICKER_LOGICAL_W as f32,
            SCREENCAST_PICKER_LOGICAL_H as f32,
            1.0,
            &mut text,
        );

        let out = view.last_layout();
        for op in &out.draw_ops {
            match op {
                DrawOp::RoundedRect { rect, .. } => {
                    assert!(rect.x >= -0.5 && rect.y >= -0.5);
                    assert!(rect.x + rect.width <= SCREENCAST_PICKER_LOGICAL_W as f32 + 0.5);
                    assert!(rect.y + rect.height <= SCREENCAST_PICKER_LOGICAL_H as f32 + 0.5);
                }
                DrawOp::Text { x, y, shaped, .. } => {
                    assert!(*x >= 0.0 && *y >= 0.0);
                    assert!(*x + shaped.width <= SCREENCAST_PICKER_LOGICAL_W as f32 + 0.5);
                    assert!(*y + shaped.height <= SCREENCAST_PICKER_LOGICAL_H as f32 + 0.5);
                }
                DrawOp::Gradient { .. } | DrawOp::SvgIcon { .. } => {}
            }
        }

        // Click Windows tab.
        let win_tab_rect = hit_rect(out, HIT_TAB_WINDOWS);
        assert_eq!(
            view.hit_test(
                win_tab_rect.x + win_tab_rect.width * 0.5,
                win_tab_rect.y + win_tab_rect.height * 0.5,
            ),
            Some((
                HIT_TAB_WINDOWS,
                ScreenCastPickerAction::SelectTab(ScreenCastPickerTab::Windows)
            ))
        );

        // Click Remember toggle.
        let rem_rect = hit_rect(out, HIT_REMEMBER);
        assert_eq!(
            view.hit_test(rem_rect.x + rem_rect.width * 0.5, rem_rect.y + rem_rect.height * 0.5),
            Some((HIT_REMEMBER, ScreenCastPickerAction::ToggleRemember))
        );

        // Click Cancel & Share.
        let cancel_rect = hit_rect(out, HIT_CANCEL);
        assert_eq!(
            view.hit_test(
                cancel_rect.x + cancel_rect.width * 0.5,
                cancel_rect.y + cancel_rect.height * 0.5,
            ),
            Some((HIT_CANCEL, ScreenCastPickerAction::Cancel))
        );

        let confirm_rect = hit_rect(out, HIT_CONFIRM);
        assert_eq!(
            view.hit_test(
                confirm_rect.x + confirm_rect.width * 0.5,
                confirm_rect.y + confirm_rect.height * 0.5,
            ),
            Some((HIT_CONFIRM, ScreenCastPickerAction::Confirm))
        );

        // Click card thumbnail area hits the card (sentinels were stripped).
        let thumbs = view.card_thumb_rects().to_vec();
        assert_eq!(thumbs.len(), 2);
        assert_eq!(thumbs[0].0, monitor_item_id(1));
        assert_eq!(thumbs[1].0, monitor_item_id(2));
        assert_eq!(
            view.hit_test(
                thumbs[1].1.x + thumbs[1].1.width * 0.5,
                thumbs[1].1.y + thumbs[1].1.height * 0.5,
            ),
            Some((
                HitId(CARD_HIT_BASE + 1),
                ScreenCastPickerAction::ToggleItem(monitor_item_id(2))
            ))
        );

        // Disabled Share does not return Confirm when selection is empty.
        view.toggle_item(&monitor_item_id(1), true);
        assert!(!view.can_confirm());
        assert_eq!(
            view.hit_test(
                confirm_rect.x + confirm_rect.width * 0.5,
                confirm_rect.y + confirm_rect.height * 0.5,
            ),
            None
        );
    }

    #[test]
    fn screencast_picker_keyboard_navigation_and_confirm_cancel() {
        let items = sample_items();

        // Single-select: Tab switches tab (pure return), Escape cancels, Return confirms, arrows move + return ToggleItem.
        let single_cfg = sample_cfg(true, true, false, true);
        let mut view = ScreenCastPickerModalView::new(&single_cfg, &items);

        assert_eq!(
            view.handle_key(keysyms::KEY_Escape, &single_cfg, &items),
            Some(ScreenCastPickerAction::Cancel)
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, &single_cfg, &items),
            Some(ScreenCastPickerAction::Confirm)
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_KP_Enter, &single_cfg, &items),
            Some(ScreenCastPickerAction::Confirm)
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_Tab, &single_cfg, &items),
            Some(ScreenCastPickerAction::SelectTab(ScreenCastPickerTab::Windows))
        );
        // Tab did NOT mutate active_tab directly (caller applies set_tab).
        assert_eq!(view.active_tab(), ScreenCastPickerTab::Monitors);

        // Arrow right moves focus to second monitor and returns ToggleItem in single-select.
        assert_eq!(
            view.handle_key(keysyms::KEY_Right, &single_cfg, &items),
            Some(ScreenCastPickerAction::ToggleItem(monitor_item_id(2)))
        );
        // Arrow left wraps/moves back to first monitor.
        assert_eq!(
            view.handle_key(keysyms::KEY_Left, &single_cfg, &items),
            Some(ScreenCastPickerAction::ToggleItem(monitor_item_id(1)))
        );

        // Tab does nothing when only one tab is allowed.
        let mon_only_cfg = sample_cfg(true, false, false, false);
        assert_eq!(view.handle_key(keysyms::KEY_Tab, &mon_only_cfg, &items), None);

        // Multi-select: arrows return None (focus only), KEY_space returns ToggleItem without mutating selection.
        let multi_cfg = sample_cfg(true, true, true, true);
        let mut multi_view = ScreenCastPickerModalView::new(&multi_cfg, &items);
        assert_eq!(multi_view.selected_ids(), &[monitor_item_id(1)]);

        assert_eq!(multi_view.handle_key(keysyms::KEY_Right, &multi_cfg, &items), None);
        assert_eq!(
            multi_view.handle_key(keysyms::KEY_space, &multi_cfg, &items),
            Some(ScreenCastPickerAction::ToggleItem(monitor_item_id(2)))
        );
        // Pure return: selection unchanged until caller calls toggle_item.
        assert_eq!(multi_view.selected_ids(), &[monitor_item_id(1)]);
        multi_view.toggle_item(&monitor_item_id(2), true);
        assert_eq!(multi_view.selected_ids(), &[monitor_item_id(1), monitor_item_id(2)]);

        // Return disabled when nothing selected.
        multi_view.toggle_item(&monitor_item_id(1), true);
        multi_view.toggle_item(&monitor_item_id(2), true);
        assert!(!multi_view.can_confirm());
        assert_eq!(multi_view.handle_key(keysyms::KEY_Return, &multi_cfg, &items), None);
    }

    #[test]
    fn screencast_picker_grid_six_cards_and_motion_transforms_thumb_rects() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let cfg = sample_cfg(false, true, true, true);
        let six_windows: Vec<ScreenCastPickerItem> = (1..=7)
            .map(|i| ScreenCastPickerItem {
                id: window_item_id(i),
                tab: ScreenCastPickerTab::Windows,
                title: format!("Window Title Number {i} With Extra Long Name"),
                subtitle: format!("app-{i}"),
                source_width: 0,
                source_height: 0,
            })
            .collect();

        let mut view = ScreenCastPickerModalView::new(&cfg, &six_windows);
        assert_eq!(view.visible_item_ids(&six_windows).len(), SCREENCAST_PICKER_MAX_VISIBLE_CARDS);

        // Settled 2x HiDPI layout fits 6 cards cleanly within scaled bounds.
        let w2 = SCREENCAST_PICKER_LOGICAL_W as f32 * 2.0;
        let h2 = SCREENCAST_PICKER_LOGICAL_H as f32 * 2.0;
        view.layout(&config, &cfg, &six_windows, None, w2, h2, 2.0, &mut text);
        assert_eq!(view.card_thumb_rects().len(), 6);
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= -0.5 && rect.y >= -0.5);
                assert!(rect.x + rect.width <= w2 + 0.5);
                assert!(rect.y + rect.height <= h2 + 0.5);
            }
        }
        let settled_first = view.card_thumb_rects()[0].1;

        // Open animation transforms card_thumb_rects in sync with layout.
        let t0 = Instant::now();
        view.start_open(AnimationStyle::Smooth, t0);
        let _ = view.tick(t0 + Duration::from_millis(20));
        view.layout(&config, &cfg, &six_windows, None, w2, h2, 2.0, &mut text);
        let anim_first = view.card_thumb_rects()[0].1;
        assert!(anim_first.width < settled_first.width);
        assert!(anim_first.height < settled_first.height);
    }

    #[test]
    fn letterbox_rect_preserves_aspect_ratio_inside_bounds() {
        let bounds = RectF { x: 10.0, y: 20.0, width: 160.0, height: 90.0 };
        let exact = letterbox_rect(bounds, 1920, 1080);
        assert!((exact.width - 160.0).abs() < 1e-3);
        assert!((exact.height - 90.0).abs() < 1e-3);

        // Portrait 1:2 inside 160x90 -> height 90, width 45, centered horizontally.
        let portrait = letterbox_rect(bounds, 500, 1000);
        assert!((portrait.width - 45.0).abs() < 1e-3);
        assert!((portrait.height - 90.0).abs() < 1e-3);
        assert!((portrait.x - (10.0 + (160.0 - 45.0) * 0.5)).abs() < 1e-3);

        // Ultrawide 32:9 inside 160x90 -> width 160, height 45, centered vertically.
        let ultrawide = letterbox_rect(bounds, 3200, 900);
        assert!((ultrawide.width - 160.0).abs() < 1e-3);
        assert!((ultrawide.height - 45.0).abs() < 1e-3);
        assert!((ultrawide.y - (20.0 + (90.0 - 45.0) * 0.5)).abs() < 1e-3);
    }
}
