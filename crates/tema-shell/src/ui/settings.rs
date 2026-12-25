use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{
        AnimationStyle, BarPosition, LauncherLayout, Rgba, ShellConfig, SwitcherAnimation,
        SwitcherStyle, ThemeConfig, ThemePreset,
    },
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    settings::kdl_edit::{
        CompositorSettings, OutputScaleSetting, VrrMode, MAX_NIGHT_BRIGHTNESS,
        MIN_NIGHT_BRIGHTNESS, MIN_NIGHT_TEMPERATURE_KELVIN,
    },
    ui::layout::{
        compute_layout, fade_rgba, DrawOp, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
        UiNode,
    },
};

const SIDEBAR_WIDTH_LOGICAL: f32 = 210.0;
const HEADER_HEIGHT_LOGICAL: f32 = 52.0;
const CONTENT_UNBOUNDED_HEIGHT_LOGICAL: f32 = 4096.0;
const CONTENT_PADDING_LOGICAL: f32 = 24.0;

const HIT_SLIDER_BAR_HEIGHT: HitId = HitId(1);
const HIT_SLIDER_BAR_RADIUS: HitId = HitId(2);
const HIT_SLIDER_LAUNCHER_MAX_RESULTS: HitId = HitId(3);
const HIT_SLIDER_OUTER_GAP: HitId = HitId(4);
const HIT_SLIDER_INNER_GAP: HitId = HitId(5);
const HIT_SLIDER_NIGHT_LIGHT_TEMPERATURE: HitId = HitId(6);
const HIT_SLIDER_NIGHT_LIGHT_BRIGHTNESS: HitId = HitId(7);
const HIT_SLIDER_SWITCHER_CARD_WIDTH: HitId = HitId(8);
const FIRST_CHROME_HIT_ID: u64 = 100;
const FIRST_CONTENT_HIT_ID: u64 = 1000;

const BAR_HEIGHT_MIN: u32 = 24;
const BAR_HEIGHT_MAX: u32 = 96;
const BAR_RADIUS_MIN: u32 = 0;
const BAR_RADIUS_MAX: u32 = 32;
const LAUNCHER_MAX_RESULTS_MIN: u32 = 1;
const LAUNCHER_MAX_RESULTS_MAX: u32 = 50;
const SWITCHER_CARD_WIDTH_MIN: u32 = 140;
const SWITCHER_CARD_WIDTH_MAX: u32 = 360;
const GAP_MIN: u32 = 0;
const GAP_MAX: u32 = 64;
const NIGHT_TEMP_MIN: u32 = MIN_NIGHT_TEMPERATURE_KELVIN;
const NIGHT_TEMP_MAX: u32 = 6500;

const TERMINAL_PRESETS: [&str; 4] = ["alacritty -e", "kitty", "foot", "wezterm start --"];

/// Active navigation page in [`SettingsView`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SettingsPage {
    #[default]
    Appearance,
    Bar,
    Launcher,
    WindowSwitcher,
    DisplaysGaps,
    NightLightInput,
}

impl SettingsPage {
    fn title(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Bar => "Bar",
            Self::Launcher => "Launcher",
            Self::WindowSwitcher => "Window Switcher",
            Self::DisplaysGaps => "Displays & Gaps",
            Self::NightLightInput => "Night Light & Input",
        }
    }
}

/// Compositor state and settings shown in [`SettingsView`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompositorUiData {
    pub settings: CompositorSettings,
    pub outputs: Vec<tema_ipc::Output>,
    pub ipc_connected: bool,
}

/// Interactive horizontal slider in [`SettingsView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsSlider {
    BarHeight,
    BarRadius,
    LauncherMaxResults,
    SwitcherCardWidth,
    OuterGap,
    InnerGap,
    NightLightTemperature,
    NightLightBrightness,
}

impl SettingsSlider {
    fn hit_id(self) -> HitId {
        match self {
            Self::BarHeight => HIT_SLIDER_BAR_HEIGHT,
            Self::BarRadius => HIT_SLIDER_BAR_RADIUS,
            Self::LauncherMaxResults => HIT_SLIDER_LAUNCHER_MAX_RESULTS,
            Self::SwitcherCardWidth => HIT_SLIDER_SWITCHER_CARD_WIDTH,
            Self::OuterGap => HIT_SLIDER_OUTER_GAP,
            Self::InnerGap => HIT_SLIDER_INNER_GAP,
            Self::NightLightTemperature => HIT_SLIDER_NIGHT_LIGHT_TEMPERATURE,
            Self::NightLightBrightness => HIT_SLIDER_NIGHT_LIGHT_BRIGHTNESS,
        }
    }

    fn from_hit_id(id: HitId) -> Option<Self> {
        match id {
            HIT_SLIDER_BAR_HEIGHT => Some(Self::BarHeight),
            HIT_SLIDER_BAR_RADIUS => Some(Self::BarRadius),
            HIT_SLIDER_LAUNCHER_MAX_RESULTS => Some(Self::LauncherMaxResults),
            HIT_SLIDER_SWITCHER_CARD_WIDTH => Some(Self::SwitcherCardWidth),
            HIT_SLIDER_OUTER_GAP => Some(Self::OuterGap),
            HIT_SLIDER_INNER_GAP => Some(Self::InnerGap),
            HIT_SLIDER_NIGHT_LIGHT_TEMPERATURE => Some(Self::NightLightTemperature),
            HIT_SLIDER_NIGHT_LIGHT_BRIGHTNESS => Some(Self::NightLightBrightness),
            _ => None,
        }
    }
}

/// Interactive action emitted by [`SettingsView`] hit-testing or slider dragging.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsAction {
    SelectPage(SettingsPage),
    CloseWindow,
    DragWindow,
    SetThemePreset(ThemePreset),
    SetAnimationStyle(AnimationStyle),
    SetBarPosition(BarPosition),
    SetBarHeight(u32),
    SetBarRadius(u32),
    SetLauncherLayout(LauncherLayout),
    SetLauncherMaxResults(u32),
    SetLauncherShowActions(bool),
    SetLauncherTerminal(Option<String>),
    SetSwitcherStyle(SwitcherStyle),
    SetSwitcherAnimation(SwitcherAnimation),
    SetSwitcherCardWidth(u32),
    SetOuterGap(u32),
    SetInnerGap(u32),
    SetVrr(VrrMode),
    SetOutputScale(String, OutputScaleSetting),
    SetNightLightEnabled(bool),
    SetNightLightTemperature(u32),
    SetNightLightBrightness(f32),
    SetTouchpadNaturalScroll(bool),
}

/// Status pill displayed in the Sidebar Studio header bar.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SettingsStatus {
    pub message: Option<String>,
    pub is_error: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum HoverTarget {
    Action(SettingsAction),
    Slider(SettingsSlider),
}

/// Sidebar Studio settings view laid out with `taffy` and painted via [`GlesRenderer`].
pub struct SettingsView {
    active_page: SettingsPage,
    scroll_offset: f32,
    max_scroll: f32,
    content_height: f32,
    content_rect: RectF,
    hovered: Option<HoverTarget>,
    chrome_layout: LayoutOutput,
    content_layout: LayoutOutput,
    chrome_hits: HashMap<HitId, SettingsAction>,
    content_hits: HashMap<HitId, SettingsAction>,
    slider_rects: Vec<(SettingsSlider, RectF)>,
}

impl Default for SettingsView {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsView {
    /// Create a new [`SettingsView`] on [`SettingsPage::Appearance`].
    pub fn new() -> Self {
        Self {
            active_page: SettingsPage::default(),
            scroll_offset: 0.0,
            max_scroll: 0.0,
            content_height: 0.0,
            content_rect: RectF { x: 0.0, y: 0.0, width: 1.0, height: 1.0 },
            hovered: None,
            chrome_layout: LayoutOutput::default(),
            content_layout: LayoutOutput::default(),
            chrome_hits: HashMap::new(),
            content_hits: HashMap::new(),
            slider_rects: Vec::new(),
        }
    }

    /// Return the currently selected [`SettingsPage`].
    pub fn active_page(&self) -> SettingsPage {
        self.active_page
    }

    /// Switches page, resetting `scroll_offset = 0.0` and `hovered = None`.
    pub fn set_active_page(&mut self, page: SettingsPage) {
        self.active_page = page;
        self.scroll_offset = 0.0;
        self.hovered = None;
    }

    /// Scrolls the content pane by `delta_phys_px` physical pixels, clamped to `0.0..=max_scroll`.
    pub fn scroll_by(&mut self, delta_phys_px: f32) -> bool {
        if !delta_phys_px.is_finite() {
            return false;
        }
        let next = (self.scroll_offset + delta_phys_px).clamp(0.0, self.max_scroll);
        if (next - self.scroll_offset).abs() < 1e-3 {
            return false;
        }
        self.scroll_offset = next;
        true
    }

    /// Update the hovered control from physical coordinates `(phys_x, phys_y)`,
    /// returning `true` if hover state changed.
    pub fn set_hovered(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next = self.hover_target_at(phys_x, phys_y);
        if self.hovered == next {
            return false;
        }
        self.hovered = next;
        true
    }

    /// Clear any active hover highlight, returning `true` if one was set.
    pub fn clear_hover(&mut self) -> bool {
        if self.hovered.is_none() {
            return false;
        }
        self.hovered = None;
        true
    }

    /// Hit-test interactive controls at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<SettingsAction> {
        if rect_contains(self.content_rect, phys_x, phys_y) {
            let id = self.content_layout.hit_test(phys_x, phys_y)?;
            if let Some(slider) = SettingsSlider::from_hit_id(id) {
                return self.slider_value_for_x(slider, phys_x);
            }
            return self.content_hits.get(&id).cloned();
        }
        let id = self.chrome_layout.hit_test(phys_x, phys_y)?;
        self.chrome_hits.get(&id).cloned()
    }

    /// Identify which slider track contains `(phys_x, phys_y)` inside the visible content pane
    /// and compute its corresponding value action.
    pub fn slider_at(&self, phys_x: f32, phys_y: f32) -> Option<(SettingsSlider, SettingsAction)> {
        if !rect_contains(self.content_rect, phys_x, phys_y) {
            return None;
        }
        let (slider, _) = self
            .slider_rects
            .iter()
            .find(|(_, rect)| rect_contains(*rect, phys_x, phys_y))?;
        let action = self.slider_value_for_x(*slider, phys_x)?;
        Some((*slider, action))
    }

    /// Map pointer physical X coordinate against `slider`'s laid-out track rect to a clamped value.
    pub fn slider_value_for_x(
        &self,
        slider: SettingsSlider,
        phys_x: f32,
    ) -> Option<SettingsAction> {
        if !phys_x.is_finite() {
            return None;
        }
        let (_, rect) = self.slider_rects.iter().find(|(s, _)| *s == slider)?;
        if rect.width <= 0.0 || !rect.width.is_finite() {
            return None;
        }
        let ratio = ((phys_x - rect.x) / rect.width).clamp(0.0, 1.0);
        Some(slider_value_from_ratio(slider, ratio))
    }

    /// Compute the split chrome + scrollable content layouts for `(phys_w, phys_h)` at `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        text: &mut TextEngine,
        config: &ShellConfig,
        compositor: &CompositorUiData,
        status: &SettingsStatus,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        self.chrome_hits.clear();
        self.content_hits.clear();
        self.slider_rects.clear();

        let s = if scale.is_finite() { scale.max(0.5) } else { 1.0 };
        let w = (phys_w as f32).max(1.0);
        let h = (phys_h as f32).max(1.0);
        let sidebar_w = (SIDEBAR_WIDTH_LOGICAL * s).round();
        let header_h = (HEADER_HEIGHT_LOGICAL * s).round();
        let content_rect = RectF {
            x: sidebar_w,
            y: header_h,
            width: (w - sidebar_w).max(1.0),
            height: (h - header_h).max(1.0),
        };
        self.content_rect = content_rect;

        let border_w = (1.0 * s).max(1.0);
        let chrome_root = build_chrome_tree(
            config,
            status,
            self.active_page,
            self.hovered.as_ref(),
            sidebar_w,
            header_h,
            w,
            h,
            s,
            border_w,
            &mut self.chrome_hits,
        );
        self.chrome_layout = compute_layout(&chrome_root, w, h, text);

        let pad = CONTENT_PADDING_LOGICAL * s;
        let content_children = build_page_content(
            self.active_page,
            config,
            compositor,
            self.hovered.as_ref(),
            s,
            border_w,
            &mut self.content_hits,
        );
        let content_root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::length(content_rect.width),
                    height: Dimension::auto(),
                },
                padding: uniform_padding(pad),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(16.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(content_children),
        };

        let mut content_layout = compute_layout(
            &content_root,
            content_rect.width,
            CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s,
            text,
        );

        let max_bottom = measure_layout_bottom(&content_layout);
        let content_h = (max_bottom + pad).max(content_rect.height);
        self.content_height = content_h;
        self.max_scroll = (content_h - content_rect.height).max(0.0);
        self.scroll_offset = self.scroll_offset.clamp(0.0, self.max_scroll);

        offset_layout(&mut content_layout, content_rect.x, content_rect.y - self.scroll_offset);
        for hr in &content_layout.hit_rects {
            if let Some(slider) = SettingsSlider::from_hit_id(hr.id) {
                self.slider_rects.push((slider, hr.rect));
            }
        }
        self.content_layout = content_layout;
    }

    /// Recompute layout and paint chrome, clipped scrollable content, and scrollbar thumb.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
        compositor: &CompositorUiData,
        status: &SettingsStatus,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        self.layout(text, config, compositor, status, phys_w, phys_h, scale);
        self.chrome_layout.paint(renderer, text);

        renderer.set_clip(Some(self.content_rect));
        self.content_layout.paint(renderer, text);
        renderer.set_clip(None);

        if self.max_scroll > 0.0 && self.content_height > 0.0 {
            let s = if scale.is_finite() { scale.max(0.5) } else { 1.0 };
            let track_pad = 6.0 * s;
            let thumb_w = 4.0 * s;
            let track_h = (self.content_rect.height - 2.0 * track_pad).max(16.0 * s);
            let visible_frac = (self.content_rect.height / self.content_height).clamp(0.0, 1.0);
            let thumb_h = (track_h * visible_frac).clamp((24.0 * s).min(track_h), track_h);
            let scroll_frac = (self.scroll_offset / self.max_scroll).clamp(0.0, 1.0);
            let thumb_y = self.content_rect.y + track_pad + (track_h - thumb_h) * scroll_frac;
            let thumb_x = self.content_rect.x + self.content_rect.width - thumb_w - 4.0 * s;
            renderer.draw_rounded_rect(
                RectF { x: thumb_x, y: thumb_y, width: thumb_w, height: thumb_h },
                rounded_style(
                    fade_rgba(config.theme.muted, 0.55),
                    thumb_w * 0.5,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                ),
            );
        }
    }

    fn hover_target_at(&self, phys_x: f32, phys_y: f32) -> Option<HoverTarget> {
        if rect_contains(self.content_rect, phys_x, phys_y) {
            let id = self.content_layout.hit_test(phys_x, phys_y)?;
            if let Some(slider) = SettingsSlider::from_hit_id(id) {
                return Some(HoverTarget::Slider(slider));
            }
            return self.content_hits.get(&id).cloned().map(HoverTarget::Action);
        }
        let id = self.chrome_layout.hit_test(phys_x, phys_y)?;
        let action = self.chrome_hits.get(&id)?;
        if matches!(action, SettingsAction::DragWindow) {
            return None;
        }
        Some(HoverTarget::Action(action.clone()))
    }
}

fn slider_value_from_ratio(slider: SettingsSlider, ratio: f32) -> SettingsAction {
    let r = if ratio.is_finite() { ratio.clamp(0.0, 1.0) } else { 0.0 };
    match slider {
        SettingsSlider::BarHeight => {
            let val = (24.0 + r * 72.0).round() as u32;
            SettingsAction::SetBarHeight(val.clamp(BAR_HEIGHT_MIN, BAR_HEIGHT_MAX))
        }
        SettingsSlider::BarRadius => {
            let val = (r * 32.0).round() as u32;
            SettingsAction::SetBarRadius(val.clamp(BAR_RADIUS_MIN, BAR_RADIUS_MAX))
        }
        SettingsSlider::LauncherMaxResults => {
            let val = (1.0 + r * 49.0).round() as u32;
            SettingsAction::SetLauncherMaxResults(
                val.clamp(LAUNCHER_MAX_RESULTS_MIN, LAUNCHER_MAX_RESULTS_MAX),
            )
        }
        SettingsSlider::SwitcherCardWidth => {
            let val = (((SWITCHER_CARD_WIDTH_MIN as f32
                + r * (SWITCHER_CARD_WIDTH_MAX - SWITCHER_CARD_WIDTH_MIN) as f32)
                / 4.0)
                .round() as u32
                * 4)
            .clamp(SWITCHER_CARD_WIDTH_MIN, SWITCHER_CARD_WIDTH_MAX);
            SettingsAction::SetSwitcherCardWidth(val)
        }
        SettingsSlider::OuterGap => {
            let val = (r * 64.0).round() as u32;
            SettingsAction::SetOuterGap(val.clamp(GAP_MIN, GAP_MAX))
        }
        SettingsSlider::InnerGap => {
            let val = (r * 64.0).round() as u32;
            SettingsAction::SetInnerGap(val.clamp(GAP_MIN, GAP_MAX))
        }
        SettingsSlider::NightLightTemperature => {
            let val = (((1000.0 + r * 5500.0) / 50.0).round() as u32 * 50)
                .clamp(NIGHT_TEMP_MIN, NIGHT_TEMP_MAX);
            SettingsAction::SetNightLightTemperature(val)
        }
        SettingsSlider::NightLightBrightness => {
            let val = (((0.1 + r * 0.9) * 20.0).round() / 20.0)
                .clamp(MIN_NIGHT_BRIGHTNESS, MAX_NIGHT_BRIGHTNESS);
            SettingsAction::SetNightLightBrightness(val)
        }
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn measure_layout_bottom(layout: &LayoutOutput) -> f32 {
    let mut max_y = 0.0_f32;
    for op in &layout.draw_ops {
        let bottom = match op {
            DrawOp::RoundedRect { rect, .. } | DrawOp::Gradient { rect, .. } => {
                rect.y + rect.height
            }
            DrawOp::Text { y, shaped, .. } => y + shaped.height,
        };
        max_y = max_y.max(bottom);
    }
    for hr in &layout.hit_rects {
        max_y = max_y.max(hr.rect.y + hr.rect.height);
    }
    max_y
}

fn offset_layout(layout: &mut LayoutOutput, dx: f32, dy: f32) {
    for op in &mut layout.draw_ops {
        match op {
            DrawOp::RoundedRect { rect, .. } | DrawOp::Gradient { rect, .. } => {
                rect.x += dx;
                rect.y += dy;
            }
            DrawOp::Text { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
        }
    }
    for hr in &mut layout.hit_rects {
        hr.rect.x += dx;
        hr.rect.y += dy;
    }
}

fn alloc_hit(
    next_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
    action: SettingsAction,
) -> HitId {
    let id = HitId(*next_id);
    *next_id += 1;
    hits.insert(id, action);
    id
}

fn is_action_hovered(hovered: Option<&HoverTarget>, action: &SettingsAction) -> bool {
    matches!(hovered, Some(HoverTarget::Action(h)) if h == action)
}

fn is_slider_hovered(hovered: Option<&HoverTarget>, slider: SettingsSlider) -> bool {
    matches!(hovered, Some(HoverTarget::Slider(s)) if *s == slider)
}

fn uniform_padding(v: f32) -> taffy::Rect<LengthPercentage> {
    taffy::Rect {
        left: LengthPercentage::length(v),
        right: LengthPercentage::length(v),
        top: LengthPercentage::length(v),
        bottom: LengthPercentage::length(v),
    }
}

fn zero_rgba() -> Rgba {
    Rgba::new(0, 0, 0, 0)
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
        shadow_color: zero_rgba(),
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

#[allow(clippy::too_many_arguments)]
fn build_chrome_tree(
    config: &ShellConfig,
    status: &SettingsStatus,
    active_page: SettingsPage,
    hovered: Option<&HoverTarget>,
    sidebar_w: f32,
    header_h: f32,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let theme = &config.theme;
    let mut next_hit_id = FIRST_CHROME_HIT_ID;

    let brand_hit = alloc_hit(&mut next_hit_id, hits, SettingsAction::DragWindow);
    let brand_dot = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(8.0 * s),
                height: Dimension::length(8.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };
    let brand_header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(header_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(16.0 * s),
                right: LengthPercentage::length(16.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(9.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(brand_hit),
        content: UiContent::Container(vec![
            brand_dot,
            text_node("Tema Settings", theme, 14.0 * s, true, theme.text),
        ]),
    };

    let nav_body = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(16.0 * s),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            nav_section_label("SHELL", theme, 4.0 * s, s),
            nav_pill(
                "Appearance",
                SettingsPage::Appearance,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "Bar",
                SettingsPage::Bar,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "Launcher",
                SettingsPage::Launcher,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "Window Switcher",
                SettingsPage::WindowSwitcher,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_section_label("COMPOSITOR", theme, 16.0 * s, s),
            nav_pill(
                "Displays & Gaps",
                SettingsPage::DisplaysGaps,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "Night Light & Input",
                SettingsPage::NightLightInput,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
        ]),
    };

    let sidebar_inner = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![brand_header, nav_body]),
    };

    let sidebar_border = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(border_w),
                height: Dimension::percent(1.0),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(theme.accent, 0.0, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let sidebar = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(sidebar_w),
                height: Dimension::percent(1.0),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(theme.surface, 0.0, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(vec![sidebar_inner, sidebar_border]),
    };

    let title_drag_hit = alloc_hit(&mut next_hit_id, hits, SettingsAction::DragWindow);
    let title_area = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(title_drag_hit),
        content: UiContent::Container(vec![text_node(
            active_page.title(),
            theme,
            15.0 * s,
            true,
            theme.text,
        )]),
    };

    let mut right_items = Vec::new();
    if let Some(msg) = status.message.as_deref().filter(|m| !m.is_empty()) {
        let pill_color = if status.is_error { theme.danger } else { theme.success };
        right_items.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                padding: taffy::Rect {
                    left: LengthPercentage::length(10.0 * s),
                    right: LengthPercentage::length(10.0 * s),
                    top: LengthPercentage::length(4.0 * s),
                    bottom: LengthPercentage::length(4.0 * s),
                },
                border: uniform_padding(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(pill_color, 0.16),
                999.0 * s,
                border_w,
                fade_rgba(pill_color, 0.65),
            )),
            hit_id: None,
            content: UiContent::Container(vec![text_node(msg, theme, 11.0 * s, true, pill_color)]),
        });
    }

    let close_hovered = is_action_hovered(hovered, &SettingsAction::CloseWindow);
    let close_hit = alloc_hit(&mut next_hit_id, hits, SettingsAction::CloseWindow);
    let (close_fill, close_border, close_text) = if close_hovered {
        (fade_rgba(theme.danger, 0.22), theme.danger, theme.danger)
    } else {
        (fade_rgba(theme.surface, 0.9), theme.accent, theme.secondary_text)
    };
    let close_btn = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(28.0 * s),
                height: Dimension::length(28.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            close_fill,
            8.0 * s,
            border_w,
            close_border,
        )),
        hit_id: Some(close_hit),
        content: UiContent::Container(vec![text_node("×", theme, 15.0 * s, true, close_text)]),
    };
    right_items.push(close_btn);

    let header_right = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(10.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(right_items),
    };

    let header_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length((header_h - border_w).max(1.0)),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(24.0 * s),
                right: LengthPercentage::length(18.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![title_area, header_right]),
    };

    let header_border = UiNode {
        style: Style {
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(border_w),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(theme.accent, 0.0, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let right_header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(header_h),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.surface, 0.45),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![header_row, header_border]),
    };

    let right_column = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![right_header]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![sidebar, right_column]),
    }
}

fn nav_section_label(label: &str, theme: &ThemeConfig, top_margin: f32, s: f32) -> UiNode {
    UiNode {
        style: Style {
            margin: taffy::Rect {
                left: LengthPercentageAuto::length(8.0 * s),
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::length(top_margin),
                bottom: LengthPercentageAuto::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.to_string(),
            font_family: theme.font.clone(),
            font_size_px: 10.0 * s,
            bold: true,
            color: theme.muted,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn nav_pill(
    label: &str,
    page: SettingsPage,
    active_page: SettingsPage,
    hovered: Option<&HoverTarget>,
    theme: &ThemeConfig,
    s: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let action = SettingsAction::SelectPage(page);
    let active = active_page == page;
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let (fill, text_color) = if active {
        (theme.accent, theme.text)
    } else if is_hovered {
        (fade_rgba(theme.accent, 0.45), theme.text)
    } else {
        (zero_rgba(), theme.secondary_text)
    };

    let indicator_color = if active { theme.highlight } else { zero_rgba() };
    let indicator = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(3.0 * s),
                height: Dimension::length(16.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            indicator_color,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    UiNode {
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
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, 0.0, zero_rgba())),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            indicator,
            text_node(label, theme, 12.0 * s, active, text_color),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_page_content(
    page: SettingsPage,
    config: &ShellConfig,
    compositor: &CompositorUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let theme = &config.theme;
    let mut next_hit_id = FIRST_CONTENT_HIT_ID;

    match page {
        SettingsPage::Appearance => {
            let presets = [
                (ThemePreset::ClearNavy, "Clear Navy"),
                (ThemePreset::GraphiteIce, "Graphite Ice"),
                (ThemePreset::TokyoNight, "Tokyo Night"),
            ];
            let cards: Vec<UiNode> = presets
                .into_iter()
                .map(|(preset, label)| {
                    theme_swatch_card(
                        preset,
                        label,
                        theme,
                        hovered,
                        s,
                        border_w,
                        &mut next_hit_id,
                        hits,
                    )
                })
                .collect();

            let theme_row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::length(12.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(cards),
            };

            let theme_card = setting_card(
                theme,
                vec![
                    setting_header(
                        theme,
                        "Theme Preset",
                        Some("Applies live to both Tema Settings and the desktop shell"),
                        s,
                    ),
                    theme_row,
                ],
                s,
                border_w,
            );

            let anim_pills = segmented_pills(
                theme,
                &[
                    (
                        "Smooth",
                        config.animations.style == AnimationStyle::Smooth,
                        SettingsAction::SetAnimationStyle(AnimationStyle::Smooth),
                    ),
                    (
                        "Spring",
                        config.animations.style == AnimationStyle::Spring,
                        SettingsAction::SetAnimationStyle(AnimationStyle::Spring),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let bar_pos_pills = segmented_pills(
                theme,
                &[
                    (
                        "Top",
                        config.bar.position == BarPosition::Top,
                        SettingsAction::SetBarPosition(BarPosition::Top),
                    ),
                    (
                        "Bottom",
                        config.bar.position == BarPosition::Bottom,
                        SettingsAction::SetBarPosition(BarPosition::Bottom),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            vec![
                theme_card,
                setting_row_card(
                    theme,
                    "Animations",
                    Some("Motion curve used across popups and overlays"),
                    anim_pills,
                    s,
                    border_w,
                ),
                setting_row_card(
                    theme,
                    "Bar Position",
                    Some("Quick toggle for the panel screen edge"),
                    bar_pos_pills,
                    s,
                    border_w,
                ),
            ]
        }
        SettingsPage::Bar => {
            let pos_pills = segmented_pills(
                theme,
                &[
                    (
                        "Top",
                        config.bar.position == BarPosition::Top,
                        SettingsAction::SetBarPosition(BarPosition::Top),
                    ),
                    (
                        "Bottom",
                        config.bar.position == BarPosition::Bottom,
                        SettingsAction::SetBarPosition(BarPosition::Bottom),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let height_ratio = ((config.bar.height as f32 - BAR_HEIGHT_MIN as f32)
                / (BAR_HEIGHT_MAX - BAR_HEIGHT_MIN) as f32)
                .clamp(0.0, 1.0);
            let height_card = slider_card(
                theme,
                "Height",
                Some("Panel thickness in logical pixels (24–96 px)"),
                format!("{} px", config.bar.height),
                SettingsSlider::BarHeight,
                height_ratio,
                hovered,
                s,
                border_w,
            );

            let radius_ratio = (config.bar.radius as f32 / BAR_RADIUS_MAX as f32).clamp(0.0, 1.0);
            let radius_card = slider_card(
                theme,
                "Corner Radius",
                Some("Outer corner rounding of the bar surface (0–32 px)"),
                format!("{} px", config.bar.radius),
                SettingsSlider::BarRadius,
                radius_ratio,
                hovered,
                s,
                border_w,
            );

            vec![
                setting_row_card(
                    theme,
                    "Position",
                    Some("Screen edge where the status bar anchors"),
                    pos_pills,
                    s,
                    border_w,
                ),
                height_card,
                radius_card,
            ]
        }
        SettingsPage::Launcher => {
            let layout_pills = segmented_pills(
                theme,
                &[
                    (
                        "Palette",
                        config.launcher.layout == LauncherLayout::Palette,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Palette),
                    ),
                    (
                        "Split",
                        config.launcher.layout == LauncherLayout::Split,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Split),
                    ),
                    (
                        "Bento",
                        config.launcher.layout == LauncherLayout::Bento,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Bento),
                    ),
                    (
                        "Minimal",
                        config.launcher.layout == LauncherLayout::Minimal,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Minimal),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let max_results_ratio = ((config.launcher.max_results as f32
                - LAUNCHER_MAX_RESULTS_MIN as f32)
                / (LAUNCHER_MAX_RESULTS_MAX - LAUNCHER_MAX_RESULTS_MIN) as f32)
                .clamp(0.0, 1.0);
            let max_results_card = slider_card(
                theme,
                "Max Results",
                Some("Maximum search results shown in the launcher (1–50)"),
                format!("{}", config.launcher.max_results),
                SettingsSlider::LauncherMaxResults,
                max_results_ratio,
                hovered,
                s,
                border_w,
            );

            let toggle = toggle_switch(
                theme,
                config.launcher.show_actions,
                SettingsAction::SetLauncherShowActions(!config.launcher.show_actions),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let mut terminal_options: Vec<(&str, bool, SettingsAction)> = vec![(
                "Auto-Detect",
                config.launcher.terminal.is_none(),
                SettingsAction::SetLauncherTerminal(None),
            )];
            for &preset in &TERMINAL_PRESETS {
                terminal_options.push((
                    preset,
                    config.launcher.terminal.as_deref() == Some(preset),
                    SettingsAction::SetLauncherTerminal(Some(preset.to_string())),
                ));
            }

            let mut terminal_pill_nodes: Vec<UiNode> = terminal_options
                .into_iter()
                .map(|(label, active, action)| {
                    pill_button(
                        theme,
                        label,
                        active,
                        Some(action),
                        hovered,
                        s,
                        border_w,
                        &mut next_hit_id,
                        hits,
                    )
                })
                .collect();

            if let Some(custom) = config
                .launcher
                .terminal
                .as_deref()
                .filter(|cmd| !TERMINAL_PRESETS.contains(cmd))
            {
                terminal_pill_nodes.push(pill_button(
                    theme,
                    &format!("Custom: {custom}"),
                    true,
                    None,
                    hovered,
                    s,
                    border_w,
                    &mut next_hit_id,
                    hits,
                ));
            }

            let terminal_group = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    flex_wrap: FlexWrap::Wrap,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::length(8.0 * s),
                        height: LengthPercentage::length(8.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(terminal_pill_nodes),
            };

            let terminal_card = setting_card(
                theme,
                vec![
                    setting_header(
                        theme,
                        "Terminal",
                        Some("Command prefix used when launching terminal desktop entries"),
                        s,
                    ),
                    terminal_group,
                ],
                s,
                border_w,
            );

            vec![
                setting_card(
                    theme,
                    vec![
                        setting_header(
                            theme,
                            "Layout",
                            Some("Visual arrangement of the application launcher"),
                            s,
                        ),
                        layout_pills,
                    ],
                    s,
                    border_w,
                ),
                max_results_card,
                setting_row_card(
                    theme,
                    "Show System Actions",
                    Some("Include lock, suspend, reboot, and power actions in results"),
                    toggle,
                    s,
                    border_w,
                ),
                terminal_card,
            ]
        }
        SettingsPage::WindowSwitcher => {
            let style_pills = segmented_pills(
                theme,
                &[
                    (
                        "Thumbnail Strip",
                        config.switcher.style == SwitcherStyle::Strip,
                        SettingsAction::SetSwitcherStyle(SwitcherStyle::Strip),
                    ),
                    (
                        "Icon Dock",
                        config.switcher.style == SwitcherStyle::Dock,
                        SettingsAction::SetSwitcherStyle(SwitcherStyle::Dock),
                    ),
                    (
                        "Focus Carousel",
                        config.switcher.style == SwitcherStyle::Carousel,
                        SettingsAction::SetSwitcherStyle(SwitcherStyle::Carousel),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let animation_pills = segmented_pills(
                theme,
                &[
                    (
                        "Lift & Pop",
                        config.switcher.animation == SwitcherAnimation::Lift,
                        SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Lift),
                    ),
                    (
                        "Gliding Frame",
                        config.switcher.animation == SwitcherAnimation::Glide,
                        SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Glide),
                    ),
                    (
                        "Lift + Glide",
                        config.switcher.animation == SwitcherAnimation::Both,
                        SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Both),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let width_ratio = ((config.switcher.card_width as f32
                - SWITCHER_CARD_WIDTH_MIN as f32)
                / (SWITCHER_CARD_WIDTH_MAX - SWITCHER_CARD_WIDTH_MIN) as f32)
                .clamp(0.0, 1.0);
            let card_width_card = slider_card(
                theme,
                "Strip Card Width",
                Some("Thumbnail card width in logical pixels for Thumbnail Strip (140–360 px)"),
                format!("{} px", config.switcher.card_width),
                SettingsSlider::SwitcherCardWidth,
                width_ratio,
                hovered,
                s,
                border_w,
            );

            vec![
                setting_card(
                    theme,
                    vec![
                        setting_header(
                            theme,
                            "Switcher Layout",
                            Some("Visual style of the Alt+Tab window switcher overlay"),
                            s,
                        ),
                        style_pills,
                    ],
                    s,
                    border_w,
                ),
                setting_card(
                    theme,
                    vec![
                        setting_header(
                            theme,
                            "Selection Animation",
                            Some("Transition style when cycling windows in Thumbnail Strip"),
                            s,
                        ),
                        animation_pills,
                    ],
                    s,
                    border_w,
                ),
                card_width_card,
            ]
        }
        SettingsPage::DisplaysGaps => {
            struct DisplayRow {
                name: String,
                status: String,
                live_scale: Option<f64>,
            }

            let mut display_rows: Vec<DisplayRow> = compositor
                .outputs
                .iter()
                .map(|output| {
                    let status = if output.enabled && output.width > 0 && output.height > 0 {
                        format!(
                            "{}x{} @ {}Hz",
                            output.width,
                            output.height,
                            (output.refresh_mhz + 500) / 1000
                        )
                    } else {
                        "Disabled".to_string()
                    };
                    let live_scale =
                        (output.scale.is_finite() && output.scale > 0.0).then_some(output.scale);
                    DisplayRow { name: output.name.clone(), status, live_scale }
                })
                .collect();

            for name in compositor.settings.output_scales.keys() {
                if !compositor.outputs.iter().any(|o| o.name == *name) {
                    display_rows.push(DisplayRow {
                        name: name.clone(),
                        status: "Disconnected".to_string(),
                        live_scale: None,
                    });
                }
            }

            let mut display_children = vec![setting_header(
                theme,
                "Connected Displays",
                Some("Per-output scaling written to ~/.config/tema/config.kdl"),
                s,
            )];

            if display_rows.is_empty() {
                display_children.push(text_node(
                    "No connected outputs detected",
                    theme,
                    12.0 * s,
                    false,
                    theme.muted,
                ));
            } else {
                let scale_options = [
                    ("Auto", OutputScaleSetting::Auto),
                    ("1x", OutputScaleSetting::Factor(1.0)),
                    ("1.25x", OutputScaleSetting::Factor(1.25)),
                    ("1.5x", OutputScaleSetting::Factor(1.5)),
                    ("1.75x", OutputScaleSetting::Factor(1.75)),
                    ("2x", OutputScaleSetting::Factor(2.0)),
                ];
                for row in display_rows {
                    let configured = compositor
                        .settings
                        .output_scales
                        .get(&row.name)
                        .copied()
                        .unwrap_or(OutputScaleSetting::Auto);
                    let scale_label = match configured {
                        OutputScaleSetting::Auto => match row.live_scale {
                            Some(live) => format!("Auto ({live:.2}x)"),
                            None => "Auto".to_string(),
                        },
                        OutputScaleSetting::Factor(f) => format!("{f:.2}x"),
                    };
                    let subtitle = format!("{} · Scale: {scale_label}", row.status);
                    let pills: Vec<UiNode> = scale_options
                        .iter()
                        .map(|(label, target)| {
                            pill_button(
                                theme,
                                label,
                                output_scale_matches(configured, *target),
                                Some(SettingsAction::SetOutputScale(row.name.clone(), *target)),
                                hovered,
                                s,
                                border_w,
                                &mut next_hit_id,
                                hits,
                            )
                        })
                        .collect();
                    let pill_row = UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            flex_wrap: FlexWrap::Wrap,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::auto(),
                            },
                            gap: Size {
                                width: LengthPercentage::length(8.0 * s),
                                height: LengthPercentage::length(8.0 * s),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(pills),
                    };
                    display_children.push(UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Column,
                            box_sizing: BoxSizing::BorderBox,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::auto(),
                            },
                            padding: uniform_padding(12.0 * s),
                            border: uniform_padding(border_w),
                            gap: Size {
                                width: LengthPercentage::ZERO,
                                height: LengthPercentage::length(10.0 * s),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::RoundedRect(rounded_style(
                            fade_rgba(theme.background, 0.55),
                            8.0 * s,
                            border_w,
                            theme.accent,
                        )),
                        hit_id: None,
                        content: UiContent::Container(vec![
                            setting_header(theme, &row.name, Some(&subtitle), s),
                            pill_row,
                        ]),
                    });
                }
            }

            let displays_card = setting_card(theme, display_children, s, border_w);

            let vrr_pills = segmented_pills(
                theme,
                &[
                    (
                        "Off",
                        compositor.settings.vrr == VrrMode::Off,
                        SettingsAction::SetVrr(VrrMode::Off),
                    ),
                    (
                        "On",
                        compositor.settings.vrr == VrrMode::On,
                        SettingsAction::SetVrr(VrrMode::On),
                    ),
                    (
                        "Auto",
                        compositor.settings.vrr == VrrMode::Auto,
                        SettingsAction::SetVrr(VrrMode::Auto),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let vrr_card = setting_row_card(
                theme,
                "Variable Refresh Rate (VRR)",
                Some("Adaptive sync mode for supported displays"),
                vrr_pills,
                s,
                border_w,
            );

            let outer_ratio = (compositor.settings.outer_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let inner_ratio = (compositor.settings.inner_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let gaps_card = setting_card(
                theme,
                vec![
                    setting_header(
                        theme,
                        "Window Gaps",
                        Some("Spacing around and between tiled windows (0–64 px)"),
                        s,
                    ),
                    slider_block(
                        theme,
                        "Outer Gap",
                        None,
                        format!("{} px", compositor.settings.outer_gap),
                        SettingsSlider::OuterGap,
                        outer_ratio,
                        hovered,
                        s,
                        border_w,
                    ),
                    slider_block(
                        theme,
                        "Inner Gap",
                        None,
                        format!("{} px", compositor.settings.inner_gap),
                        SettingsSlider::InnerGap,
                        inner_ratio,
                        hovered,
                        s,
                        border_w,
                    ),
                ],
                s,
                border_w,
            );

            vec![displays_card, vrr_card, gaps_card]
        }
        SettingsPage::NightLightInput => {
            let nl_subtitle = if compositor.ipc_connected {
                "Live via tema IPC"
            } else {
                "Saved to tema/config.kdl (compositor offline)"
            };
            let nl_toggle = toggle_switch(
                theme,
                compositor.settings.night_light_enabled,
                SettingsAction::SetNightLightEnabled(!compositor.settings.night_light_enabled),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let nl_header = row_with_control(theme, "Night Light", Some(nl_subtitle), nl_toggle, s);

            let temp_ratio = ((compositor.settings.night_light_temperature as f32
                - NIGHT_TEMP_MIN as f32)
                / (NIGHT_TEMP_MAX - NIGHT_TEMP_MIN) as f32)
                .clamp(0.0, 1.0);
            let temp_block = slider_block(
                theme,
                "Color Temperature",
                Some("Warmth applied while Night Light is enabled (1000–6500 K)"),
                format!("{} K", compositor.settings.night_light_temperature),
                SettingsSlider::NightLightTemperature,
                temp_ratio,
                hovered,
                s,
                border_w,
            );

            let brightness_clamped = compositor
                .settings
                .night_light_brightness
                .clamp(MIN_NIGHT_BRIGHTNESS, MAX_NIGHT_BRIGHTNESS);
            let brightness_ratio = ((brightness_clamped - MIN_NIGHT_BRIGHTNESS)
                / (MAX_NIGHT_BRIGHTNESS - MIN_NIGHT_BRIGHTNESS))
                .clamp(0.0, 1.0);
            let brightness_pct = (brightness_clamped * 100.0).round() as u32;
            let brightness_block = slider_block(
                theme,
                "Night Brightness",
                Some("Screen dimming level during Night Light (10%–100%)"),
                format!("{brightness_pct}%"),
                SettingsSlider::NightLightBrightness,
                brightness_ratio,
                hovered,
                s,
                border_w,
            );

            let night_light_card =
                setting_card(theme, vec![nl_header, temp_block, brightness_block], s, border_w);

            let tp_toggle = toggle_switch(
                theme,
                compositor.settings.touchpad_natural_scroll,
                SettingsAction::SetTouchpadNaturalScroll(
                    !compositor.settings.touchpad_natural_scroll,
                ),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let touchpad_card = setting_row_card(
                theme,
                "Touchpad Natural Scroll",
                Some("Invert vertical and horizontal touchpad scrolling direction"),
                tp_toggle,
                s,
                border_w,
            );

            vec![night_light_card, touchpad_card]
        }
    }
}

fn output_scale_matches(configured: OutputScaleSetting, target: OutputScaleSetting) -> bool {
    match (configured, target) {
        (OutputScaleSetting::Auto, OutputScaleSetting::Auto) => true,
        (OutputScaleSetting::Factor(a), OutputScaleSetting::Factor(b)) => (a - b).abs() < 0.01,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn theme_swatch_card(
    preset: ThemePreset,
    label: &str,
    active_theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let preview = ThemeConfig::from_preset(preset);
    let active = active_theme.preset == preset;
    let action = SettingsAction::SetThemePreset(preset);
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let (border_width, border_color, fill) = if active {
        (2.0 * s, active_theme.highlight, fade_rgba(active_theme.highlight, 0.12))
    } else if is_hovered {
        (border_w, active_theme.highlight, fade_rgba(active_theme.accent, 0.35))
    } else {
        (border_w, active_theme.accent, fade_rgba(active_theme.background, 0.7))
    };

    let swatch_colors = [preview.background, preview.surface, preview.highlight, preview.accent];
    let swatch_dots: Vec<UiNode> = swatch_colors
        .into_iter()
        .map(|color| UiNode {
            style: Style {
                size: Size {
                    width: Dimension::length(16.0 * s),
                    height: Dimension::length(16.0 * s),
                },
                border: uniform_padding(border_w),
                box_sizing: BoxSizing::BorderBox,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                color,
                999.0 * s,
                border_w,
                fade_rgba(preview.text, 0.2),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        })
        .collect();

    let preview_banner = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(42.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            preview.background,
            8.0 * s,
            border_w,
            preview.accent,
        )),
        hit_id: None,
        content: UiContent::Container(swatch_dots),
    };

    let label_color = if active { active_theme.text } else { active_theme.secondary_text };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            box_sizing: BoxSizing::BorderBox,
            padding: uniform_padding(10.0 * s),
            border: uniform_padding(border_width),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            10.0 * s,
            border_width,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            preview_banner,
            text_node(label, active_theme, 12.0 * s, active, label_color),
        ]),
    }
}

fn setting_card(theme: &ThemeConfig, children: Vec<UiNode>, s: f32, border_w: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(16.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            12.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn setting_header(theme: &ThemeConfig, title: &str, subtitle: Option<&str>, s: f32) -> UiNode {
    let mut children = vec![text_node(title, theme, 13.0 * s, true, theme.text)];
    if let Some(sub) = subtitle {
        children.push(text_node(sub, theme, 11.0 * s, false, theme.muted));
    }
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn row_with_control(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    control: UiNode,
    s: f32,
) -> UiNode {
    let header = setting_header(theme, title, subtitle, s);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(16.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    min_size: Size {
                        width: LengthPercentageAuto::length(0.0),
                        height: LengthPercentageAuto::auto(),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![header]),
            },
            control,
        ]),
    }
}

fn setting_row_card(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    control: UiNode,
    s: f32,
    border_w: f32,
) -> UiNode {
    let row = row_with_control(theme, title, subtitle, control, s);
    setting_card(theme, vec![row], s, border_w)
}

#[allow(clippy::too_many_arguments)]
fn segmented_pills(
    theme: &ThemeConfig,
    options: &[(&str, bool, SettingsAction)],
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let pills: Vec<UiNode> = options
        .iter()
        .map(|(label, active, action)| {
            pill_button(
                theme,
                label,
                *active,
                Some(action.clone()),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )
        })
        .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(pills),
    }
}

#[allow(clippy::too_many_arguments)]
fn pill_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    action: Option<SettingsAction>,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let is_hovered = action
        .as_ref()
        .is_some_and(|act| is_action_hovered(hovered, act));
    let hit_id = action.map(|act| alloc_hit(next_hit_id, hits, act));

    let (fill, border_color, text_color) = if active {
        (fade_rgba(theme.highlight, 0.22), theme.highlight, theme.text)
    } else if is_hovered {
        (fade_rgba(theme.accent, 0.65), theme.highlight, theme.text)
    } else {
        (theme.background, theme.accent, theme.secondary_text)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(30.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, border_w, border_color)),
        hit_id,
        content: UiContent::Container(vec![text_node(label, theme, 11.5 * s, active, text_color)]),
    }
}

#[allow(clippy::too_many_arguments)]
fn toggle_switch(
    theme: &ThemeConfig,
    enabled: bool,
    action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let track_fill = if enabled { theme.highlight } else { theme.background };
    let border_color = if is_hovered || enabled { theme.highlight } else { theme.accent };
    let knob_color = if enabled { theme.background } else { theme.text };

    let knob = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(18.0 * s),
                height: Dimension::length(18.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            knob_color,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: if enabled {
                JustifyContent::FLEX_END
            } else {
                JustifyContent::FLEX_START
            },
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(44.0 * s),
                height: Dimension::length(24.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(3.0 * s),
                right: LengthPercentage::length(3.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            track_fill,
            999.0 * s,
            border_w,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![knob]),
    }
}

#[allow(clippy::too_many_arguments)]
fn slider_block(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    value_label: String,
    slider: SettingsSlider,
    ratio: f32,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let clamped = if ratio.is_finite() { ratio.clamp(0.0, 1.0) } else { 0.0 };
    let is_hovered = is_slider_hovered(hovered, slider);

    let top_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            setting_header(theme, title, subtitle, s),
            UiNode {
                style: Style {
                    box_sizing: BoxSizing::BorderBox,
                    flex_shrink: 0.0,
                    padding: taffy::Rect {
                        left: LengthPercentage::length(10.0 * s),
                        right: LengthPercentage::length(10.0 * s),
                        top: LengthPercentage::length(4.0 * s),
                        bottom: LengthPercentage::length(4.0 * s),
                    },
                    border: uniform_padding(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.background,
                    6.0 * s,
                    border_w,
                    theme.accent,
                )),
                hit_id: None,
                content: UiContent::Container(vec![text_node(
                    value_label,
                    theme,
                    11.5 * s,
                    true,
                    theme.highlight,
                )]),
            },
        ]),
    };

    let thumb_d = 16.0 * s;
    let track_h = 22.0 * s;
    let thumb = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(thumb_d),
                height: Dimension::length(thumb_d),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.text,
            999.0 * s,
            border_w,
            fade_rgba(theme.background, 0.45),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let fill_node = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(clamped),
                height: Dimension::percent(1.0),
            },
            min_size: Size {
                width: LengthPercentageAuto::length(thumb_d + 6.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(3.0 * s),
                right: LengthPercentage::length(3.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![thumb]),
    };

    let track_border = if is_hovered { theme.highlight } else { theme.accent };
    let track = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(track_h),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            999.0 * s,
            border_w,
            track_border,
        )),
        hit_id: Some(slider.hit_id()),
        content: UiContent::Container(vec![fill_node]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(10.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![top_row, track]),
    }
}

#[allow(clippy::too_many_arguments)]
fn slider_card(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    value_label: String,
    slider: SettingsSlider,
    ratio: f32,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let block =
        slider_block(theme, title, subtitle, value_label, slider, ratio, hovered, s, border_w);
    setting_card(theme, vec![block], s, border_w)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit_center(view: &SettingsView, target: &SettingsAction) -> Option<(f32, f32)> {
        let hit_id = view
            .chrome_hits
            .iter()
            .chain(view.content_hits.iter())
            .find_map(|(id, act)| (act == target).then_some(*id))?;
        let hr = view
            .chrome_layout
            .hit_rects
            .iter()
            .chain(view.content_layout.hit_rects.iter())
            .find(|hr| hr.id == hit_id)?;
        Some((hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5))
    }

    #[test]
    fn appearance_page_exposes_all_three_theme_presets_and_nav_hits() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        view.layout(&mut text, &config, &compositor, &status, 920, 640, 1.0);

        for target in [
            SettingsAction::SetThemePreset(ThemePreset::ClearNavy),
            SettingsAction::SetThemePreset(ThemePreset::GraphiteIce),
            SettingsAction::SetThemePreset(ThemePreset::TokyoNight),
            SettingsAction::SelectPage(SettingsPage::Bar),
            SettingsAction::CloseWindow,
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }

    #[test]
    fn bar_page_sliders_map_pointer_x_to_clamped_bounds() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bar);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        view.layout(&mut text, &config, &compositor, &status, 920, 640, 1.0);

        let height_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::BarHeight).then_some(*r))
            .expect("missing BarHeight slider rect");
        let height_cy = height_rect.y + height_rect.height * 0.5;
        assert_eq!(
            view.slider_at(height_rect.x, height_cy),
            Some((SettingsSlider::BarHeight, SettingsAction::SetBarHeight(24)))
        );
        assert_eq!(
            view.slider_at(height_rect.x + height_rect.width - 0.1, height_cy),
            Some((SettingsSlider::BarHeight, SettingsAction::SetBarHeight(96)))
        );
        assert_eq!(
            view.slider_value_for_x(SettingsSlider::BarHeight, height_rect.x - 20.0),
            Some(SettingsAction::SetBarHeight(24))
        );
        assert_eq!(
            view.slider_value_for_x(SettingsSlider::BarHeight, height_rect.x + height_rect.width),
            Some(SettingsAction::SetBarHeight(96))
        );

        let radius_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::BarRadius).then_some(*r))
            .expect("missing BarRadius slider rect");
        let radius_cy = radius_rect.y + radius_rect.height * 0.5;
        assert_eq!(
            view.slider_at(radius_rect.x, radius_cy),
            Some((SettingsSlider::BarRadius, SettingsAction::SetBarRadius(0)))
        );
        assert_eq!(
            view.slider_at(radius_rect.x + radius_rect.width - 0.1, radius_cy),
            Some((SettingsSlider::BarRadius, SettingsAction::SetBarRadius(32)))
        );
    }

    #[test]
    fn launcher_page_exposes_layouts_toggle_and_terminal_presets() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Launcher);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        view.layout(&mut text, &config, &compositor, &status, 920, 640, 1.0);

        for target in [
            SettingsAction::SetLauncherLayout(LauncherLayout::Palette),
            SettingsAction::SetLauncherLayout(LauncherLayout::Split),
            SettingsAction::SetLauncherLayout(LauncherLayout::Bento),
            SettingsAction::SetLauncherLayout(LauncherLayout::Minimal),
            SettingsAction::SetLauncherShowActions(!config.launcher.show_actions),
            SettingsAction::SetLauncherTerminal(None),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }

    #[test]
    fn scrolled_content_clips_hits_and_sliders_at_content_rect() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bar);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        // Small height forces scrolling so sliders can scroll above header.
        view.layout(&mut text, &config, &compositor, &status, 920, 260, 1.0);
        assert!(view.max_scroll > 0.0);
        assert!(view.scroll_by(view.max_scroll));
        view.layout(&mut text, &config, &compositor, &status, 920, 260, 1.0);

        let height_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::BarHeight).then_some(*r))
            .expect("missing BarHeight slider rect");
        // Verify a coordinate inside the header cannot hit/slide scrolled-above content.
        let header_y = 20.0;
        let test_x = height_rect.x + height_rect.width * 0.5;
        assert_eq!(view.slider_at(test_x, header_y), None);
        assert!(!matches!(view.hit_test(test_x, header_y), Some(SettingsAction::SetBarHeight(_))));
    }

    #[test]
    fn displays_gaps_page_exposes_output_scales_vrr_and_gap_sliders() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::DisplaysGaps);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut compositor = CompositorUiData::default();
        compositor.ipc_connected = true;
        compositor.outputs.push(tema_ipc::Output {
            name: "eDP-1".to_string(),
            make: "BOE".to_string(),
            model: "Panel".to_string(),
            description: "Built-in display".to_string(),
            enabled: true,
            x: 0,
            y: 0,
            width: 2560,
            height: 1600,
            refresh_mhz: 120_000,
            scale: 1.5,
            active_workspace: None,
            powered: true,
        });
        let status = SettingsStatus::default();

        view.layout(&mut text, &config, &compositor, &status, 920, 640, 1.0);

        for target in [
            SettingsAction::SetOutputScale("eDP-1".to_string(), OutputScaleSetting::Auto),
            SettingsAction::SetOutputScale("eDP-1".to_string(), OutputScaleSetting::Factor(1.5)),
            SettingsAction::SetVrr(VrrMode::Auto),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        let outer_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::OuterGap).then_some(*r))
            .expect("missing OuterGap slider rect");
        let outer_cy = outer_rect.y + outer_rect.height * 0.5;
        assert_eq!(
            view.slider_at(outer_rect.x, outer_cy),
            Some((SettingsSlider::OuterGap, SettingsAction::SetOuterGap(0)))
        );
        assert_eq!(
            view.slider_at(outer_rect.x + outer_rect.width - 0.1, outer_cy),
            Some((SettingsSlider::OuterGap, SettingsAction::SetOuterGap(64)))
        );

        let inner_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::InnerGap).then_some(*r))
            .expect("missing InnerGap slider rect");
        let inner_cy = inner_rect.y + inner_rect.height * 0.5;
        assert_eq!(
            view.slider_at(inner_rect.x, inner_cy),
            Some((SettingsSlider::InnerGap, SettingsAction::SetInnerGap(0)))
        );
        assert_eq!(
            view.slider_at(inner_rect.x + inner_rect.width - 0.1, inner_cy),
            Some((SettingsSlider::InnerGap, SettingsAction::SetInnerGap(64)))
        );
    }

    #[test]
    fn night_light_input_page_exposes_toggles_and_sliders() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::NightLightInput);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        view.layout(&mut text, &config, &compositor, &status, 920, 640, 1.0);

        for target in [
            SettingsAction::SetNightLightEnabled(!compositor.settings.night_light_enabled),
            SettingsAction::SetTouchpadNaturalScroll(!compositor.settings.touchpad_natural_scroll),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        let temp_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::NightLightTemperature).then_some(*r))
            .expect("missing NightLightTemperature slider rect");
        let temp_cy = temp_rect.y + temp_rect.height * 0.5;
        assert_eq!(
            view.slider_at(temp_rect.x, temp_cy),
            Some((
                SettingsSlider::NightLightTemperature,
                SettingsAction::SetNightLightTemperature(1000)
            ))
        );
        assert_eq!(
            view.slider_at(temp_rect.x + temp_rect.width - 0.1, temp_cy),
            Some((
                SettingsSlider::NightLightTemperature,
                SettingsAction::SetNightLightTemperature(6500)
            ))
        );

        let brightness_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::NightLightBrightness).then_some(*r))
            .expect("missing NightLightBrightness slider rect");
        let brightness_cy = brightness_rect.y + brightness_rect.height * 0.5;
        assert_eq!(
            view.slider_at(brightness_rect.x, brightness_cy),
            Some((
                SettingsSlider::NightLightBrightness,
                SettingsAction::SetNightLightBrightness(0.1)
            ))
        );
        assert_eq!(
            view.slider_at(brightness_rect.x + brightness_rect.width - 0.1, brightness_cy),
            Some((
                SettingsSlider::NightLightBrightness,
                SettingsAction::SetNightLightBrightness(1.0)
            ))
        );
    }

    #[test]
    fn window_switcher_page_emits_set_switcher_animation_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::WindowSwitcher);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        view.layout(&mut text, &config, &compositor, &status, 920, 640, 1.0);

        for target in [
            SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Lift),
            SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Glide),
            SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Both),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }
}
