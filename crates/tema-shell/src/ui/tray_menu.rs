use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    tray::MenuItem,
    ui::{
        anim::MotionFloat,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
    },
};

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);

const MENU_PAD_LOGICAL: u32 = 8;
const ROW_HEIGHT_LOGICAL: u32 = 28;
const ROW_GAP_LOGICAL: u32 = 2;
const SEP_HEIGHT_LOGICAL: u32 = 9;
const ROW_PAD_X_LOGICAL: u32 = 10;
const INDENT_LOGICAL: u32 = 16;
const MIN_MENU_WIDTH_LOGICAL: u32 = 180;
const MAX_MENU_WIDTH_LOGICAL: u32 = 340;

/// Interactive action produced when clicking an enabled item in [`TrayMenuView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayMenuAction {
    ClickItem(i32),
}

#[derive(Clone, Debug, PartialEq)]
struct TrayMenuLayoutCacheKey {
    theme: ThemeConfig,
    items: Vec<MenuItem>,
    hovered: Option<i32>,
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
    hovered: Option<i32>,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, TrayMenuAction>,
    cache_key: Option<TrayMenuLayoutCacheKey>,
    base_layout: LayoutOutput,
    base_hit_actions: HashMap<HitId, TrayMenuAction>,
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
            hovered: None,
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            cache_key: None,
            base_layout: LayoutOutput::default(),
            base_hit_actions: HashMap::new(),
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

    /// Compute logical popup `(width, height)` for the visible flattened `items` tree.
    pub fn preferred_size(items: &[MenuItem]) -> (u32, u32) {
        let mut rows = Vec::new();
        flatten_visible_items(items, 0, &mut rows);

        if rows.is_empty() {
            return (MIN_MENU_WIDTH_LOGICAL, MENU_PAD_LOGICAL * 2 + ROW_HEIGHT_LOGICAL + 2);
        }

        let mut max_row_w = MIN_MENU_WIDTH_LOGICAL;
        let mut total_rows_h = 0u32;

        for row in &rows {
            if row.item.is_separator {
                total_rows_h += SEP_HEIGHT_LOGICAL;
            } else {
                total_rows_h += ROW_HEIGHT_LOGICAL;
                let label = format_item_label(row.item);
                let text_w = (label.chars().count() as f32 * 7.8).ceil() as u32;
                let indent = (row.depth as u32) * INDENT_LOGICAL;
                let row_w = MENU_PAD_LOGICAL * 2 + ROW_PAD_X_LOGICAL * 2 + indent + text_w + 12;
                max_row_w = max_row_w.max(row_w);
            }
        }

        let gaps = (rows.len().saturating_sub(1) as u32) * ROW_GAP_LOGICAL;
        let width = max_row_w.clamp(MIN_MENU_WIDTH_LOGICAL, MAX_MENU_WIDTH_LOGICAL);
        let height = MENU_PAD_LOGICAL * 2 + total_rows_h + gaps + 2;
        (width, height)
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
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let key = TrayMenuLayoutCacheKey {
            theme: config.theme.clone(),
            items: items.to_vec(),
            hovered: self.hovered,
            phys_w_bits: w.to_bits(),
            phys_h_bits: h.to_bits(),
            scale_bits: s.to_bits(),
            atlas_generation: text.atlas().generation(),
        };

        if self.cache_key.as_ref() != Some(&key) {
            self.base_hit_actions.clear();

            let pad = MENU_PAD_LOGICAL as f32 * s;
            let gap = ROW_GAP_LOGICAL as f32 * s;
            let border_w = (1.0 * s).max(1.0);
            let theme = &config.theme;

            let mut rows = Vec::new();
            flatten_visible_items(items, 0, &mut rows);

            let mut children = Vec::with_capacity(rows.len().max(1));
            if rows.is_empty() {
                children.push(build_empty_row(theme, s));
            } else {
                let mut next_hit_id = 1u64;
                let content_w = (w - 2.0 * (pad + border_w)).max(1.0);
                for row in rows {
                    if row.item.is_separator {
                        children.push(build_separator_row(theme, s, border_w));
                        continue;
                    }

                    let hit_id = if row.item.enabled {
                        let id = HitId(next_hit_id);
                        next_hit_id += 1;
                        self.base_hit_actions
                            .insert(id, TrayMenuAction::ClickItem(row.item.id));
                        Some(id)
                    } else {
                        None
                    };

                    let is_hovered = row.item.enabled && self.hovered == Some(row.item.id);
                    children.push(build_item_row(
                        theme, row.item, row.depth, hit_id, is_hovered, content_w, s, border_w,
                    ));
                }
            }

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
                    12.0 * s,
                    border_w,
                    theme.accent,
                )),
                hit_id: None,
                content: UiContent::Container(children),
            };

            self.base_layout = compute_layout(&root, w, h, text);
            self.cache_key = Some(key);
            #[cfg(test)]
            {
                self.layout_recompute_count += 1;
            }
        }

        self.last_layout = self.base_layout.clone();
        self.hit_actions = self.base_hit_actions.clone();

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
    }

    /// Hit-test enabled menu items at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<TrayMenuAction> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        self.hit_actions.get(&id).copied()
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

fn format_item_label(item: &MenuItem) -> String {
    let prefix = match item.toggle_type.as_deref() {
        Some("checkmark") => {
            if item.toggle_state == 1 {
                "[x] "
            } else {
                "[ ] "
            }
        }
        Some("radio") => {
            if item.toggle_state == 1 {
                "(o) "
            } else {
                "( ) "
            }
        }
        _ => "",
    };
    if prefix.is_empty() {
        item.label.clone()
    } else {
        format!("{prefix}{}", item.label)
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
    label: String,
    theme: &ThemeConfig,
    size_px: f32,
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
            text: label,
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold: false,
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
            theme.muted,
            None,
        )]),
    }
}

fn build_separator_row(theme: &ThemeConfig, s: f32, line_h: f32) -> UiNode {
    let line = UiNode {
        style: Style {
            size: Size { width: Dimension::auto(), height: Dimension::length(line_h) },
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

#[allow(clippy::too_many_arguments)]
fn build_item_row(
    theme: &ThemeConfig,
    item: &MenuItem,
    depth: usize,
    hit_id: Option<HitId>,
    is_hovered: bool,
    content_w: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let pad_left = (ROW_PAD_X_LOGICAL as f32 + depth as f32 * INDENT_LOGICAL as f32) * s;
    let pad_right = ROW_PAD_X_LOGICAL as f32 * s;
    let text_max_w = (content_w - pad_left - pad_right - 2.0 * border_w).max(20.0);

    let fg = if !item.enabled { theme.muted } else { theme.text };

    let background = if is_hovered {
        UiBackground::RoundedRect(rounded_style(theme.surface, 8.0 * s, border_w, theme.highlight))
    } else {
        UiBackground::None
    };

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
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background,
        hit_id,
        content: UiContent::Container(vec![text_node(
            format_item_label(item),
            theme,
            12.0 * s,
            fg,
            Some(text_max_w),
        )]),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp};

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
            MenuItem {
                id: 3,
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
                children: vec![],
            },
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
                children: vec![MenuItem {
                    id: 5,
                    label: "Hidden Child".to_string(),
                    enabled: true,
                    visible: true,
                    is_separator: false,
                    toggle_type: None,
                    toggle_state: -1,
                    icon_name: None,
                    icon_data: None,
                    shortcut: None,
                    children_display: None,
                    children: vec![],
                }],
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
            MenuItem {
                id: 7,
                label: "Quit".to_string(),
                enabled: true,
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
        ]
    }

    #[test]
    fn tray_menu_view_layouts_items_skips_hidden_and_hit_tests_enabled_only() {
        let config = ShellConfig::default();
        let items = sample_menu();
        let (w, h) = TrayMenuView::preferred_size(&items);
        assert!(w >= MIN_MENU_WIDTH_LOGICAL && w <= MAX_MENU_WIDTH_LOGICAL);

        let mut text = TextEngine::new();
        let mut view = TrayMenuView::new();
        assert!(view.set_hovered(Some(7)));
        assert!(!view.set_hovered(Some(7)));
        assert_eq!(view.hovered(), Some(7));

        view.layout(&config, &items, w as f32, h as f32, 1.0, &mut text);

        // Hidden item + hidden child are skipped; disabled item has no HitId -> 3 clickable items (1, 2, 7).
        assert_eq!(view.last_layout().hit_rects.len(), 3);

        let texts: Vec<(f32, f32, Rgba)> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { x, y, color, .. } => Some((*x, *y, *color)),
                _ => None,
            })
            .collect();

        assert_eq!(texts.len(), 4);
        assert_eq!(format_item_label(&items[0]), "[x] Enable Wi-Fi");
        assert_eq!(format_item_label(&items[0].children[0]), "(o) HomeNet");

        // Submenu child is indented relative to top-level items.
        assert!(texts[1].0 > texts[0].0);

        // Disabled item uses muted foreground color.
        assert_eq!(texts[2].2, config.theme.muted);

        // Separator line uses theme.accent, and hovered item emits surface/highlight rounded rect.
        let rounded: Vec<_> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { style, .. } => Some(*style),
                _ => None,
            })
            .collect();
        assert!(rounded.iter().any(|s| s.fill == config.theme.accent));
        assert!(rounded
            .iter()
            .any(|s| s.fill == config.theme.surface && s.border_color == config.theme.highlight));

        // Hit-testing enabled items returns ClickItem(id); disabled item and separator return None.
        let mid_x = w as f32 * 0.5;
        assert_eq!(view.hit_test(mid_x, texts[0].1 + 4.0), Some(TrayMenuAction::ClickItem(1)));
        assert_eq!(view.hit_test(mid_x, texts[1].1 + 4.0), Some(TrayMenuAction::ClickItem(2)));
        assert_eq!(view.hit_test(mid_x, texts[2].1 + 4.0), None);
        assert_eq!(view.hit_test(mid_x, texts[3].1 + 4.0), Some(TrayMenuAction::ClickItem(7)));
        assert_eq!(view.hit_test(2.0, 2.0), None);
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
            _ => panic!("expected root RoundedRect"),
        };
        assert!(top_root.y < 0.0);

        config.bar.position = BarPosition::Bottom;
        view.layout(&config, &items, phys_w, phys_h, 1.0, &mut text);
        let bottom_root = match view.last_layout().draw_ops.first() {
            Some(DrawOp::RoundedRect { rect, .. }) => *rect,
            _ => panic!("expected root RoundedRect"),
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
                    assert!(rect.width > phys_w);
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
}
