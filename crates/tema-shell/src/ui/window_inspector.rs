use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::layout::{
        compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode,
    },
};

pub const INSPECTOR_CARD_LOGICAL_W: f32 = 440.0;

const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1500);
const SCRIM_PICKING_COLOR: Rgba = Rgba::new(10, 14, 22, 115);
const SCRIM_INSPECTING_COLOR: Rgba = Rgba::new(10, 14, 22, 130);
const CROSSHAIR_ICON: &str = "\u{f01a4}";
const COPY_ICON: &str = "\u{f018f}";
const HIT_CARD_BG: HitId = HitId(1);
const FIRST_ACTION_HIT_ID: u64 = 10;

/// Candidate window on the active workspace for interactive inspection.
#[derive(Clone, Debug)]
pub struct WindowInspectTarget {
    pub window: tema_ipc::Window,
    /// Output-local physical pixel rectangle `(x, y, width, height)`.
    pub rect: RectF,
}

/// Interactive action emitted when clicking inside [`WindowInspectorView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowInspectorAction {
    Copy { label: String, value: String },
    PickAnother,
    Close,
}

#[derive(Clone, Debug)]
enum InspectorMode {
    Picking { targets: Vec<WindowInspectTarget>, hovered: Option<usize> },
    Inspecting { target: WindowInspectTarget, copied: Option<(String, Instant)> },
}

/// Interactive fullscreen Window Inspector overlay (`xprop` equivalent) with hover picking
/// and a pinned glassmorphic Inspector Card.
pub struct WindowInspectorView {
    mode: InspectorMode,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, WindowInspectorAction>,
    card_rect: Option<RectF>,
}

impl WindowInspectorView {
    /// Create a [`WindowInspectorView`] starting in interactive window-picking mode.
    pub fn new(targets: Vec<WindowInspectTarget>) -> Self {
        Self {
            mode: InspectorMode::Picking { targets, hovered: None },
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            card_rect: None,
        }
    }

    /// Whether the overlay is currently in hover-to-pick mode.
    pub fn is_picking(&self) -> bool {
        matches!(self.mode, InspectorMode::Picking { .. })
    }

    /// Whether the overlay is currently showing the pinned Inspector Card.
    pub fn is_inspecting(&self) -> bool {
        matches!(self.mode, InspectorMode::Inspecting { .. })
    }

    /// Currently hovered window target in Picking mode, if any.
    pub fn hovered_target(&self) -> Option<&WindowInspectTarget> {
        match &self.mode {
            InspectorMode::Picking { targets, hovered } => hovered.and_then(|idx| targets.get(idx)),
            InspectorMode::Inspecting { .. } => None,
        }
    }

    /// Currently inspected window in Inspecting mode, if any.
    pub fn inspected_window(&self) -> Option<&tema_ipc::Window> {
        match &self.mode {
            InspectorMode::Picking { .. } => None,
            InspectorMode::Inspecting { target, .. } => Some(&target.window),
        }
    }

    /// Rescale target rectangles when the overlay fractional scale changes.
    pub fn rescale_targets(&mut self, factor: f32) {
        match &mut self.mode {
            InspectorMode::Picking { targets, .. } => {
                for target in targets {
                    scale_rect(&mut target.rect, factor);
                }
            }
            InspectorMode::Inspecting { target, .. } => {
                scale_rect(&mut target.rect, factor);
            }
        }
    }

    /// Update hover state in Picking mode; returns true when dirty.
    pub fn on_motion(&mut self, phys_x: f32, phys_y: f32) -> bool {
        match &mut self.mode {
            InspectorMode::Picking { targets, hovered } => {
                let next = targets
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, target)| {
                        target.window.floating && rect_contains(target.rect, phys_x, phys_y)
                    })
                    .or_else(|| {
                        targets.iter().enumerate().rev().find(|(_, target)| {
                            !target.window.floating && rect_contains(target.rect, phys_x, phys_y)
                        })
                    })
                    .map(|(idx, _)| idx);
                let changed = *hovered != next;
                *hovered = next;
                changed
            }
            InspectorMode::Inspecting { .. } => false,
        }
    }

    /// Handle left-click at physical `(phys_x, phys_y)`.
    /// In Picking mode: transitions to Inspecting on the hovered target (returns `None`).
    /// In Inspecting mode: returns the hit `WindowInspectorAction` (or `Some(Close)` if outside the card).
    pub fn on_click(&mut self, phys_x: f32, phys_y: f32) -> Option<WindowInspectorAction> {
        if self.is_picking() {
            self.on_motion(phys_x, phys_y);
            let picked = match &self.mode {
                InspectorMode::Picking { targets, hovered } => {
                    hovered.and_then(|idx| targets.get(idx)).cloned()
                }
                InspectorMode::Inspecting { .. } => None,
            };
            return if let Some(target) = picked {
                self.mode = InspectorMode::Inspecting { target, copied: None };
                self.last_layout = LayoutOutput::default();
                self.hit_actions.clear();
                self.card_rect = None;
                None
            } else {
                Some(WindowInspectorAction::Close)
            };
        }

        let Some(card_rect) = self.card_rect else {
            return None;
        };
        if let Some(action) = self
            .last_layout
            .hit_test(phys_x, phys_y)
            .and_then(|id| self.hit_actions.get(&id).cloned())
        {
            return Some(action);
        }
        if rect_contains(card_rect, phys_x, phys_y) {
            None
        } else {
            Some(WindowInspectorAction::Close)
        }
    }

    /// Reset back to Picking mode with freshly collected targets (clearing `card_rect`,
    /// `last_layout`, `hit_actions`, and any active copied feedback).
    pub fn start_picking(&mut self, targets: Vec<WindowInspectTarget>) {
        self.mode = InspectorMode::Picking { targets, hovered: None };
        self.last_layout = LayoutOutput::default();
        self.hit_actions.clear();
        self.card_rect = None;
    }

    /// Record transient `"Copied <label>"` confirmation shown for 1.5s.
    pub fn note_copied(&mut self, label: String, now: Instant) {
        if let InspectorMode::Inspecting { copied, .. } = &mut self.mode {
            *copied = Some((label, now + COPY_FEEDBACK_DURATION));
        }
    }

    /// Clear expired copied feedback; returns true if state changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        match &mut self.mode {
            InspectorMode::Inspecting { copied, .. } => {
                if copied
                    .as_ref()
                    .is_some_and(|(_, deadline)| now >= *deadline)
                {
                    *copied = None;
                    true
                } else {
                    false
                }
            }
            InspectorMode::Picking { .. } => false,
        }
    }

    /// Exact deadline when transient copied feedback expires (for `PollTimeout` scheduling).
    pub fn feedback_deadline(&self) -> Option<Instant> {
        match &self.mode {
            InspectorMode::Inspecting { copied, .. } => copied.as_ref().map(|(_, d)| *d),
            InspectorMode::Picking { .. } => None,
        }
    }

    /// Whether pointer is hovering a clickable control in Inspecting mode.
    pub fn is_hovering_interactive(&self, phys_x: f32, phys_y: f32) -> bool {
        if !self.is_inspecting() {
            return false;
        }
        self.last_layout
            .hit_test(phys_x, phys_y)
            .is_some_and(|id| self.hit_actions.contains_key(&id))
    }

    /// Lay out the Inspecting card into `self.last_layout`, `self.hit_actions`, and `self.card_rect`
    /// without requiring a GL context (called by `render` and unit tests).
    pub fn layout_card(
        &mut self,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        now: Instant,
        text: &mut TextEngine,
    ) {
        self.hit_actions.clear();
        self.card_rect = None;

        let InspectorMode::Inspecting { target, copied } = &self.mode else {
            self.last_layout = LayoutOutput::default();
            return;
        };

        if phys_w <= 0.0 || phys_h <= 0.0 {
            self.last_layout = LayoutOutput::default();
            return;
        }

        let s = scale.max(0.5);
        let theme = &config.theme;
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let card_w = (INSPECTOR_CARD_LOGICAL_W * s).min((w - 32.0 * s).max(160.0));
        let border_w = (1.0 * s).max(1.0);
        let pad_x = 18.0 * s;
        let pad_y = 16.0 * s;
        let inner_w = (card_w - 2.0 * (pad_x + border_w)).max(80.0);

        let mut next_hit_id = FIRST_ACTION_HIT_ID;
        let header =
            build_header_row(theme, inner_w, s, border_w, &mut next_hit_id, &mut self.hit_actions);

        let window = &target.window;
        let mut rows = Vec::with_capacity(5);
        rows.push(build_copy_row(
            "App ID",
            if window.app_id.is_empty() { "(empty)" } else { &window.app_id },
            (!window.app_id.is_empty()).then(|| window.app_id.clone()),
            theme,
            inner_w,
            s,
            border_w,
            text,
            &mut next_hit_id,
            &mut self.hit_actions,
        ));
        rows.push(build_copy_row(
            "Title",
            if window.title.is_empty() { "(empty)" } else { &window.title },
            (!window.title.is_empty()).then(|| window.title.clone()),
            theme,
            inner_w,
            s,
            border_w,
            text,
            &mut next_hit_id,
            &mut self.hit_actions,
        ));

        let (geom_display, geom_copy) = match window.rect {
            Some(r) => (
                format!("{} × {}  @  ({}, {})", r.width, r.height, r.x, r.y),
                Some(format!("size {} {}", r.width, r.height)),
            ),
            None => ("(unavailable)".to_string(), None),
        };
        rows.push(build_copy_row(
            "Geometry",
            &geom_display,
            geom_copy,
            theme,
            inner_w,
            s,
            border_w,
            text,
            &mut next_hit_id,
            &mut self.hit_actions,
        ));

        let (ws_display, ws_copy) = format_workspace_field(window);
        rows.push(build_copy_row(
            "Workspace",
            &ws_display,
            ws_copy,
            theme,
            inner_w,
            s,
            border_w,
            text,
            &mut next_hit_id,
            &mut self.hit_actions,
        ));

        rows.push(build_mode_row(
            window,
            theme,
            inner_w,
            s,
            border_w,
            &mut next_hit_id,
            &mut self.hit_actions,
        ));

        let rows_col = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(6.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(rows),
        };

        let active_copied = copied
            .as_ref()
            .and_then(|(label, deadline)| (now < *deadline).then_some(label.as_str()));
        let footer = build_footer_row(
            window,
            active_copied,
            theme,
            inner_w,
            s,
            border_w,
            text,
            &mut next_hit_id,
            &mut self.hit_actions,
        );

        let card_node = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(card_w), height: Dimension::auto() },
                max_size: Size {
                    width: LengthPercentageAuto::length(card_w),
                    height: LengthPercentageAuto::length((h - 32.0 * s).max(120.0)),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::length(pad_y),
                    bottom: LengthPercentage::length(pad_y),
                },
                border: uniform_rect(border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(12.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: theme.background,
                radius: 14.0 * s,
                border_width: border_w,
                border_color: theme.accent,
                shadow_radius: 18.0 * s,
                shadow_offset_y: 6.0 * s,
                shadow_color: Rgba::new(0, 0, 0, 110),
            }),
            hit_id: Some(HIT_CARD_BG),
            content: UiContent::Container(vec![header, rows_col, footer]),
        };

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![card_node]),
        };

        self.last_layout = compute_layout(&root, w, h, text);
        self.card_rect = self
            .last_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_CARD_BG)
            .map(|hr| hr.rect);
    }

    /// Render the Window Inspector overlay (picking scrim/highlight/pill or pinned Inspector Card).
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        now: Instant,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        if phys_w <= 0.0 || phys_h <= 0.0 {
            return;
        }
        let s = scale.max(0.5);

        match &self.mode {
            InspectorMode::Picking { targets, hovered } => {
                if let Some(target) = hovered.and_then(|idx| targets.get(idx)) {
                    let sel = clamp_rect(target.rect, phys_w, phys_h);
                    render_scrim_and_border(
                        config,
                        phys_w,
                        phys_h,
                        s,
                        sel,
                        SCRIM_PICKING_COLOR,
                        renderer,
                    );
                    render_hover_pill(config, phys_w, phys_h, s, sel, target, renderer, text);
                } else {
                    render_idle_hint(
                        config,
                        phys_w,
                        phys_h,
                        s,
                        "Click a window to inspect  ·  Esc to cancel",
                        renderer,
                        text,
                    );
                }
            }
            InspectorMode::Inspecting { target, .. } => {
                let sel = clamp_rect(target.rect, phys_w, phys_h);
                render_scrim_and_border(
                    config,
                    phys_w,
                    phys_h,
                    s,
                    sel,
                    SCRIM_INSPECTING_COLOR,
                    renderer,
                );
                self.layout_card(config, phys_w, phys_h, scale, now, text);
                self.last_layout.paint(renderer, text);
            }
        }
    }
}

fn kdl_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

fn window_mode_str(window: &tema_ipc::Window) -> &'static str {
    if window.fullscreen {
        "fullscreen"
    } else if window.maximized {
        "maximized"
    } else if window.floating {
        "floating"
    } else {
        "tiled"
    }
}

/// Format a KDL `window-rule` block matching `window`'s current mode (and floating size).
pub fn format_window_rule(window: &tema_ipc::Window) -> String {
    let matcher = if !window.app_id.is_empty() {
        format!("app-id=\"{}\"", kdl_escape(&window.app_id))
    } else {
        format!("title=\"{}\"", kdl_escape(&window.title))
    };

    let mode = window_mode_str(window);
    let mut lines = vec![format!("    mode \"{mode}\"")];
    if mode == "floating" {
        if let Some(r) = window.rect {
            if r.width > 0 && r.height > 0 {
                lines.push(format!("    size {} {}", r.width, r.height));
            }
        }
    }

    format!("window-rule {matcher} {{\n{}\n}}", lines.join("\n"))
}

fn format_workspace_field(window: &tema_ipc::Window) -> (String, Option<String>) {
    let output = window.output.as_deref().filter(|s| !s.is_empty());
    if let Some(idx) = window.workspace_index {
        let display = match output {
            Some(out) => format!("Workspace {idx}  ·  {out}"),
            None => format!("Workspace {idx}"),
        };
        (display, Some(idx.to_string()))
    } else if let Some(ws) = window.workspace.as_deref().filter(|s| !s.is_empty()) {
        let display = match output {
            Some(out) => format!("{ws}  ·  {out}"),
            None => ws.to_string(),
        };
        (display, Some(ws.to_string()))
    } else if let Some(out) = output {
        (out.to_string(), None)
    } else {
        ("(unknown)".to_string(), None)
    }
}

fn alloc_hit_id(
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, WindowInspectorAction>,
    action: WindowInspectorAction,
) -> HitId {
    let id = HitId(*next_hit_id);
    *next_hit_id += 1;
    hit_actions.insert(id, action);
    id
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

fn flat_style(fill: Rgba) -> RoundedRectStyle {
    rounded_style(fill, 0.0, 0.0, Rgba::new(0, 0, 0, 0))
}

fn pill_style(fill: Rgba, border_color: Rgba, radius: f32, scale: f32) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius,
        border_width: (1.0 * scale).max(1.0),
        border_color,
        shadow_radius: 12.0 * scale,
        shadow_offset_y: 4.0 * scale,
        shadow_color: Rgba::new(0, 0, 0, 90),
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
        style: Style { flex_shrink: 0.0, ..Default::default() },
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

fn build_header_row(
    theme: &ThemeConfig,
    inner_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, WindowInspectorAction>,
) -> UiNode {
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
            icon_node(CROSSHAIR_ICON, theme, 14.5 * s, theme.highlight),
            text_node("Window Inspector", theme, 14.0 * s, true, theme.text, None),
        ]),
    };

    let pick_hit = alloc_hit_id(next_hit_id, hit_actions, WindowInspectorAction::PickAnother);
    let pick_pill = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::length(4.0 * s),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            8.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(pick_hit),
        content: UiContent::Container(vec![text_node(
            "Pick Another",
            theme,
            11.0 * s,
            true,
            theme.secondary_text,
            None,
        )]),
    };

    let close_hit = alloc_hit_id(next_hit_id, hit_actions, WindowInspectorAction::Close);
    let close_pill = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(24.0 * s),
                height: Dimension::length(24.0 * s),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            8.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(close_hit),
        content: UiContent::Container(vec![text_node(
            "×",
            theme,
            13.0 * s,
            true,
            theme.secondary_text,
            None,
        )]),
    };

    let controls = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![pick_pill, close_pill]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![title_group, controls]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_copy_row(
    label: &str,
    display_value: &str,
    copy_value: Option<String>,
    theme: &ThemeConfig,
    inner_w: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, WindowInspectorAction>,
) -> UiNode {
    let row_pad_x = 10.0 * s;
    let row_pad_y = 7.0 * s;
    let label_w = 74.0 * s;
    let icon_reserve = if copy_value.is_some() { 26.0 * s } else { 0.0 };
    let val_max_w =
        (inner_w - 2.0 * (row_pad_x + border_w) - label_w - icon_reserve - 16.0 * s).max(40.0);
    let truncated =
        truncate_single_line_to_width(display_value, &theme.font, 12.0 * s, false, val_max_w, text);

    let is_copyable = copy_value.is_some();
    let hit_id = copy_value.map(|value| {
        alloc_hit_id(
            next_hit_id,
            hit_actions,
            WindowInspectorAction::Copy { label: label.to_string(), value },
        )
    });

    let label_node = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size { width: Dimension::length(label_w), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            11.0 * s,
            false,
            theme.muted,
            Some(label_w),
        )]),
    };

    let val_color = if is_copyable { theme.text } else { theme.muted };
    let value_node = UiNode {
        style: Style { flex_grow: 1.0, flex_shrink: 1.0, ..Default::default() },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            truncated,
            theme,
            12.0 * s,
            false,
            val_color,
            Some(val_max_w),
        )]),
    };

    let mut children = vec![label_node, value_node];
    if is_copyable {
        children.push(copy_badge(theme, s));
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(row_pad_x),
                right: LengthPercentage::length(row_pad_x),
                top: LengthPercentage::length(row_pad_y),
                bottom: LengthPercentage::length(row_pad_y),
            },
            border: uniform_rect(border_w),
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            8.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id,
        content: UiContent::Container(children),
    }
}

fn build_mode_row(
    window: &tema_ipc::Window,
    theme: &ThemeConfig,
    inner_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, WindowInspectorAction>,
) -> UiNode {
    let row_pad_x = 10.0 * s;
    let row_pad_y = 7.0 * s;
    let label_w = 74.0 * s;
    let mode = window_mode_str(window);

    let hit_id = alloc_hit_id(
        next_hit_id,
        hit_actions,
        WindowInspectorAction::Copy { label: "Mode".to_string(), value: mode.to_string() },
    );

    let label_node = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size { width: Dimension::length(label_w), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            "Mode",
            theme,
            11.0 * s,
            false,
            theme.muted,
            Some(label_w),
        )]),
    };

    let mut mode_items = vec![text_node(mode, theme, 12.0 * s, false, theme.text, None)];
    if window.xwayland {
        mode_items.push(badge_pill("XWayland", theme.highlight, theme, s, border_w));
    }
    if window.modal {
        mode_items.push(badge_pill("Modal", theme.danger, theme, s, border_w));
    }
    if window.sandbox.is_some() {
        mode_items.push(badge_pill("Sandbox", theme.highlight, theme, s, border_w));
    }

    let value_group = UiNode {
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
        content: UiContent::Container(mode_items),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(row_pad_x),
                right: LengthPercentage::length(row_pad_x),
                top: LengthPercentage::length(row_pad_y),
                bottom: LengthPercentage::length(row_pad_y),
            },
            border: uniform_rect(border_w),
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            8.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![label_node, value_group, copy_badge(theme, s)]),
    }
}

fn copy_badge(theme: &ThemeConfig, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(5.0 * s),
                right: LengthPercentage::length(5.0 * s),
                top: LengthPercentage::length(3.0 * s),
                bottom: LengthPercentage::length(3.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(flat_style(fade_rgba(theme.accent, 0.45))),
        hit_id: None,
        content: UiContent::Container(vec![icon_node(
            COPY_ICON,
            theme,
            11.0 * s,
            theme.secondary_text,
        )]),
    }
}

fn badge_pill(label: &str, accent: Rgba, theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(6.0 * s),
                right: LengthPercentage::length(6.0 * s),
                top: LengthPercentage::length(1.5 * s),
                bottom: LengthPercentage::length(1.5 * s),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(accent, 0.22),
            5.0 * s,
            border_w,
            fade_rgba(accent, 0.7),
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            9.5 * s,
            true,
            theme.secondary_text,
            None,
        )]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_footer_row(
    window: &tema_ipc::Window,
    copied_label: Option<&str>,
    theme: &ThemeConfig,
    inner_w: f32,
    s: f32,
    border_w: f32,
    text: &mut TextEngine,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, WindowInspectorAction>,
) -> UiNode {
    let rule_hit = alloc_hit_id(
        next_hit_id,
        hit_actions,
        WindowInspectorAction::Copy {
            label: "window-rule".to_string(),
            value: format_window_rule(window),
        },
    );
    let copy_rule_btn = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
            },
            border: uniform_rect(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            9.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: Some(rule_hit),
        content: UiContent::Container(vec![text_node(
            "Copy window-rule",
            theme,
            12.0 * s,
            true,
            theme.background,
            None,
        )]),
    };

    let mut children = vec![copy_rule_btn];
    if let Some(label) = copied_label {
        let msg = truncate_single_line_to_width(
            &format!("✓ Copied {label}"),
            &theme.font,
            11.5 * s,
            true,
            (inner_w - 170.0 * s).max(60.0),
            text,
        );
        children.push(text_node(msg, theme, 11.5 * s, true, theme.success, None));
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::length(inner_w), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(10.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn scale_rect(rect: &mut RectF, factor: f32) {
    rect.x *= factor;
    rect.y *= factor;
    rect.width *= factor;
    rect.height *= factor;
}

fn clamp_rect(raw: RectF, phys_w: f32, phys_h: f32) -> RectF {
    let x0 = raw.x.clamp(0.0, phys_w);
    let y0 = raw.y.clamp(0.0, phys_h);
    let x1 = (raw.x + raw.width).clamp(x0, phys_w);
    let y1 = (raw.y + raw.height).clamp(y0, phys_h);
    RectF { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
}

fn render_scrim_and_border(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    sel: RectF,
    scrim_color: Rgba,
    renderer: &mut GlesRenderer,
) {
    let scrims = [
        RectF { x: 0.0, y: 0.0, width: phys_w, height: sel.y },
        RectF {
            x: 0.0,
            y: sel.y + sel.height,
            width: phys_w,
            height: (phys_h - (sel.y + sel.height)).max(0.0),
        },
        RectF { x: 0.0, y: sel.y, width: sel.x, height: sel.height },
        RectF {
            x: sel.x + sel.width,
            y: sel.y,
            width: (phys_w - (sel.x + sel.width)).max(0.0),
            height: sel.height,
        },
    ];
    for rect in scrims {
        renderer.draw_rounded_rect(rect, flat_style(scrim_color));
    }

    let border_w = (2.0 * s).max(2.0);
    if sel.width > 0.0 || sel.height > 0.0 {
        renderer.draw_rounded_rect(
            RectF {
                x: sel.x - border_w,
                y: sel.y - border_w,
                width: sel.width + 2.0 * border_w,
                height: sel.height + 2.0 * border_w,
            },
            RoundedRectStyle {
                fill: Rgba::new(0, 0, 0, 0),
                radius: 0.0,
                border_width: border_w,
                border_color: config.theme.highlight,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_hover_pill(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    sel: RectF,
    target: &WindowInspectTarget,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;
    let logical_w = (target.rect.width / s).round().max(0.0) as u32;
    let logical_h = (target.rect.height / s).round().max(0.0) as u32;

    let mut parts = Vec::with_capacity(3);
    let app_id = target.window.app_id.trim();
    if !app_id.is_empty() {
        parts.push(app_id.to_string());
    }
    let clean_title: String = target
        .window
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !clean_title.is_empty() {
        parts.push(truncate_chars(&clean_title, 48));
    }
    parts.push(format!("{logical_w} × {logical_h}"));

    let pad_x = 10.0 * s;
    let pad_y = 5.0 * s;
    let margin = 4.0 * s;
    let max_text_w = (phys_w - 2.0 * (margin + pad_x)).max(40.0);
    let label = truncate_single_line_to_width(
        &parts.join("  ·  "),
        &theme.font,
        12.0 * s,
        true,
        max_text_w,
        text,
    );
    let shaped = text.shape_line(&label, &theme.font, 12.0 * s, true, None);

    let pill_w = shaped.width + 2.0 * pad_x;
    let pill_h = shaped.height + 2.0 * pad_y;
    let gap = 8.0 * s;

    let pill_x = sel.x.clamp(margin, (phys_w - pill_w - margin).max(margin));
    let pill_y = if sel.y >= pill_h + gap + margin {
        sel.y - pill_h - gap
    } else if sel.y + sel.height + pill_h + gap + margin <= phys_h {
        sel.y + sel.height + gap
    } else {
        (sel.y + gap).clamp(margin, (phys_h - pill_h - margin).max(margin))
    };

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        pill_style(theme.background, theme.accent, 6.0 * s, s),
    );
    renderer.draw_text(pill_x + pad_x, pill_y + pad_y, &shaped, theme.text);
}

fn render_idle_hint(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    hint: &str,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;
    renderer.draw_rounded_rect(
        RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
        flat_style(SCRIM_PICKING_COLOR),
    );

    let shaped = text.shape_line(hint, &theme.font, 13.0 * s, false, None);
    let pad_x = 18.0 * s;
    let pad_y = 10.0 * s;
    let pill_w = shaped.width + 2.0 * pad_x;
    let pill_h = shaped.height + 2.0 * pad_y;
    let pill_x = (phys_w - pill_w) * 0.5;
    let pill_y = (phys_h - pill_h) * 0.5;

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        pill_style(theme.background, theme.accent, 10.0 * s, s),
    );
    renderer.draw_text(pill_x + pad_x, pill_y + pad_y, &shaped, theme.text);
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let count = raw.chars().count();
    if count <= max_chars {
        return raw.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = raw.chars().take(keep).collect();
    out.push('…');
    out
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

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::ui::layout::DrawOp,
        tema_ipc::{Window, WindowRect, WindowSandbox},
    };

    fn sample_window(id: u64, app_id: &str, title: &str, floating: bool) -> Window {
        Window {
            id,
            title: title.to_string(),
            app_id: app_id.to_string(),
            workspace: Some("main".to_string()),
            output: Some("eDP-1".to_string()),
            floating,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: Some(1),
            foreign_toplevel_id: Some(format!("tl-{id}")),
            rect: Some(WindowRect { x: 100, y: 80, width: 640, height: 480 }),
            xwayland: false,
        }
    }

    #[test]
    fn format_window_rule_covers_modes_floating_size_and_escaping() {
        let tiled = sample_window(1, "org.example.App", "Main", false);
        assert_eq!(
            format_window_rule(&tiled),
            "window-rule app-id=\"org.example.App\" {\n    mode \"tiled\"\n}"
        );

        let mut maximized = tiled.clone();
        maximized.maximized = true;
        assert_eq!(
            format_window_rule(&maximized),
            "window-rule app-id=\"org.example.App\" {\n    mode \"maximized\"\n}"
        );

        let mut fullscreen = maximized.clone();
        fullscreen.floating = true;
        fullscreen.fullscreen = true;
        assert_eq!(
            format_window_rule(&fullscreen),
            "window-rule app-id=\"org.example.App\" {\n    mode \"fullscreen\"\n}"
        );

        let floating = sample_window(2, "tema-settings", "Settings", true);
        assert_eq!(
            format_window_rule(&floating),
            "window-rule app-id=\"tema-settings\" {\n    mode \"floating\"\n    size 640 480\n}"
        );

        let mut zero_dim_floating = floating.clone();
        zero_dim_floating.rect = Some(WindowRect { x: 0, y: 0, width: 0, height: 480 });
        assert_eq!(
            format_window_rule(&zero_dim_floating),
            "window-rule app-id=\"tema-settings\" {\n    mode \"floating\"\n}"
        );

        let escaped_title = sample_window(3, "", "Quote \"this\" \\ path", false);
        assert_eq!(
            format_window_rule(&escaped_title),
            "window-rule title=\"Quote \\\"this\\\" \\\\ path\" {\n    mode \"tiled\"\n}"
        );
    }

    #[test]
    fn picking_prefers_floating_and_click_transitions_to_inspecting() {
        let targets = vec![
            WindowInspectTarget {
                window: sample_window(1, "term", "Tiled Left", false),
                rect: RectF { x: 0.0, y: 0.0, width: 640.0, height: 720.0 },
            },
            WindowInspectTarget {
                window: sample_window(2, "settings", "Floating Lower", true),
                rect: RectF { x: 200.0, y: 150.0, width: 300.0, height: 240.0 },
            },
            WindowInspectTarget {
                window: sample_window(3, "popup", "Floating Top", true),
                rect: RectF { x: 280.0, y: 200.0, width: 260.0, height: 200.0 },
            },
            WindowInspectTarget {
                window: sample_window(4, "browser", "Tiled Right", false),
                rect: RectF { x: 640.0, y: 0.0, width: 640.0, height: 720.0 },
            },
        ];

        let mut view = WindowInspectorView::new(targets.clone());
        assert!(view.is_picking());
        assert!(!view.is_inspecting());
        assert!(view.hovered_target().is_none());
        assert!(view.inspected_window().is_none());

        // Overlap of Floating Top, Floating Lower, and Tiled Left -> Floating Top wins.
        assert!(view.on_motion(320.0, 240.0));
        assert_eq!(view.hovered_target().map(|t| t.window.id), Some(3));

        // Floating Lower over Tiled Left -> Floating Lower wins even though Tiled Right is later.
        assert!(view.on_motion(220.0, 180.0));
        assert_eq!(view.hovered_target().map(|t| t.window.id), Some(2));

        // Clicking empty space in Picking mode closes the overlay.
        assert_eq!(view.on_click(2000.0, 2000.0), Some(WindowInspectorAction::Close));
        assert!(view.is_picking());

        // Rescale targets by 2x and click inside rescaled Floating Lower without prior motion.
        view.rescale_targets(2.0);
        assert_eq!(view.on_click(440.0, 360.0), None);
        assert!(!view.is_picking());
        assert!(view.is_inspecting());
        assert_eq!(view.inspected_window().map(|w| w.id), Some(2));
        assert!(!view.on_motion(100.0, 100.0));

        // Rescaling in Inspecting mode also updates the inspected window rect.
        view.rescale_targets(0.5);
        match &view.mode {
            InspectorMode::Inspecting { target, .. } => {
                assert_eq!(target.rect.x, 200.0);
                assert_eq!(target.rect.y, 150.0);
                assert_eq!(target.rect.width, 300.0);
                assert_eq!(target.rect.height, 240.0);
            }
            InspectorMode::Picking { .. } => panic!("expected Inspecting mode"),
        }

        // Start picking again resets state cleanly.
        view.start_picking(targets);
        assert!(view.is_picking());
        assert!(view.hovered_target().is_none());
        assert!(view.inspected_window().is_none());
    }

    #[test]
    fn inspecting_click_outside_closes_and_copy_feedback_expires() {
        let mut win = sample_window(7, "org.mozilla.firefox", "Mozilla Firefox", true);
        win.xwayland = true;
        win.modal = true;
        win.sandbox = Some(WindowSandbox {
            engine: Some("flatpak".to_string()),
            app_id: Some("org.mozilla.firefox".to_string()),
            instance_id: None,
        });

        let target = WindowInspectTarget {
            window: win.clone(),
            rect: RectF { x: 100.0, y: 80.0, width: 640.0, height: 480.0 },
        };
        let mut view = WindowInspectorView::new(vec![target]);
        assert_eq!(view.on_click(200.0, 150.0), None);
        assert!(view.is_inspecting());

        // Before the first layout pass, card_rect is None so clicks do not falsely close.
        assert_eq!(view.on_click(10.0, 10.0), None);

        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let t0 = Instant::now();
        view.layout_card(&config, 1280.0, 720.0, 1.0, t0, &mut text);

        let card_rect = view.card_rect.expect("card_rect after layout_card");
        assert!((card_rect.width - INSPECTOR_CARD_LOGICAL_W).abs() < 0.5);
        assert!(card_rect.x > 0.0 && card_rect.y > 0.0);

        // Clicking card background (padding corner) is absorbed and not interactive.
        let bg_x = card_rect.x + 4.0;
        let bg_y = card_rect.y + 4.0;
        assert!(!view.is_hovering_interactive(bg_x, bg_y));
        assert_eq!(view.on_click(bg_x, bg_y), None);

        // Clicking outside card emits Close.
        assert_eq!(view.on_click(4.0, 4.0), Some(WindowInspectorAction::Close));

        // Verify key hit targets exist and respond to clicks.
        let find_center = |v: &WindowInspectorView,
                           pred: &dyn Fn(&WindowInspectorAction) -> bool|
         -> (f32, f32) {
            let (id, _) = v
                .hit_actions
                .iter()
                .find(|(_, act)| pred(act))
                .expect("expected hit action");
            let hr = v
                .last_layout
                .hit_rects
                .iter()
                .rev()
                .find(|hr| hr.id == *id)
                .expect("expected hit rect");
            (hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5)
        };

        let (app_x, app_y) = find_center(
            &view,
            &|a| matches!(a, WindowInspectorAction::Copy { label, .. } if label == "App ID"),
        );
        assert!(view.is_hovering_interactive(app_x, app_y));
        assert_eq!(
            view.on_click(app_x, app_y),
            Some(WindowInspectorAction::Copy {
                label: "App ID".to_string(),
                value: "org.mozilla.firefox".to_string(),
            })
        );

        let (geom_x, geom_y) = find_center(
            &view,
            &|a| matches!(a, WindowInspectorAction::Copy { label, .. } if label == "Geometry"),
        );
        assert_eq!(
            view.on_click(geom_x, geom_y),
            Some(WindowInspectorAction::Copy {
                label: "Geometry".to_string(),
                value: "size 640 480".to_string(),
            })
        );

        let (rule_x, rule_y) = find_center(
            &view,
            &|a| matches!(a, WindowInspectorAction::Copy { label, .. } if label == "window-rule"),
        );
        assert_eq!(
            view.on_click(rule_x, rule_y),
            Some(WindowInspectorAction::Copy {
                label: "window-rule".to_string(),
                value: format_window_rule(&win),
            })
        );

        let (pick_x, pick_y) = find_center(&view, &|a| *a == WindowInspectorAction::PickAnother);
        assert_eq!(view.on_click(pick_x, pick_y), Some(WindowInspectorAction::PickAnother));

        // Copy feedback lifecycle: active for 1.5s, rendered in success color, cleared on tick.
        view.note_copied("window-rule".to_string(), t0);
        assert_eq!(view.feedback_deadline(), Some(t0 + COPY_FEEDBACK_DURATION));
        assert!(!view.tick(t0 + Duration::from_millis(500)));

        view.layout_card(&config, 1280.0, 720.0, 1.0, t0 + Duration::from_millis(500), &mut text);
        assert!(view
            .last_layout
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.success)));

        assert!(view.tick(t0 + COPY_FEEDBACK_DURATION));
        assert_eq!(view.feedback_deadline(), None);
        assert!(!view.tick(t0 + COPY_FEEDBACK_DURATION + Duration::from_millis(10)));

        view.layout_card(&config, 1280.0, 720.0, 1.0, t0 + COPY_FEEDBACK_DURATION, &mut text);
        assert!(!view
            .last_layout
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.success)));

        // start_picking clears card_rect, last_layout, hit_actions, and copied feedback.
        view.note_copied("App ID".to_string(), t0);
        assert!(view.feedback_deadline().is_some());
        view.start_picking(Vec::new());
        assert!(view.is_picking());
        assert!(view.card_rect.is_none());
        assert!(view.hit_actions.is_empty());
        assert!(view.last_layout.draw_ops.is_empty());
        assert!(view.feedback_deadline().is_none());
    }
}
