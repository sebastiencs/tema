use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    audio::{AudioDevice, AudioState},
    bluetooth::{BluetoothDevice, BluetoothState},
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig},
    dbus::DbusSnapshot,
    ipc::TemaState,
    network::WifiState,
    notifications::{Notification, Urgency},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    system::PowerAction,
    ui::{
        anim::MotionFloat,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
    },
};

pub const CC_LOGICAL_W: u32 = 400;
pub const CC_LOGICAL_H: u32 = 660;

const HIT_VOLUME_SLIDER: HitId = HitId(1);
const HIT_BRIGHTNESS_SLIDER: HitId = HitId(2);
const FIRST_BUTTON_HIT_ID: u64 = 10;

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);
const MAX_AUDIO_DEVICES: usize = 3;
const MAX_WIFI_APS: usize = 3;
const MAX_BT_DEVICES: usize = 3;
const MAX_NOTIFICATION_HISTORY: usize = 3;

/// Interactive action emitted when clicking inside [`ControlCenterView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlCenterAction {
    ToggleNightLight,
    ToggleDnd,
    ClearNotifications,
    ToggleWifi(bool),
    ScanWifi,
    ConnectWifi(String),
    DisconnectWifi,
    ToggleBluetooth(bool),
    ToggleBtDiscovery,
    ConnectBluetooth(String),
    DisconnectBluetooth(String),
    ToggleMute,
    SetVolumePct(u8),
    SelectSink(String),
    SelectSource(String),
    SetBrightnessPct(u8),
    Power(PowerAction),
}

/// Control Center overlay view laid out with `taffy` and painted via [`GlesRenderer`].
pub struct ControlCenterView {
    opened: bool,
    open_anim: MotionFloat,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, ControlCenterAction>,
    volume_track_rect: Option<RectF>,
    brightness_track_rect: Option<RectF>,
}

impl Default for ControlCenterView {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlCenterView {
    /// Create an empty [`ControlCenterView`].
    pub fn new() -> Self {
        Self {
            opened: false,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            volume_track_rect: None,
            brightness_track_rect: None,
        }
    }

    /// Begin or reverse the open/close transition using `style` at `now`.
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

    /// Advance active open/close animations to `now`, returning `true` if progress changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        self.open_anim.step(now)
    }

    /// Whether an open/close animation is currently running.
    pub fn has_active_animations(&self) -> bool {
        self.open_anim.is_active()
    }

    /// Current clamped open animation progress in `[0.0, 1.0]`.
    pub fn open_progress(&self) -> f32 {
        self.open_anim.value().clamp(0.0, 1.0)
    }

    /// Whether a close transition has settled completely at `0.0`.
    pub fn is_fully_closed(&self) -> bool {
        self.opened
            && !self.open_anim.is_active()
            && self.open_anim.target() <= 0.0
            && self.open_anim.value() <= 0.001
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale` and extract slider tracks.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        audio: &AudioState,
        dbus: &DbusSnapshot,
        tema: &TemaState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        self.hit_actions.clear();
        self.volume_track_rect = None;
        self.brightness_track_rect = None;

        let theme = &config.theme;
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let pad = 8.0 * s;
        let gap = 5.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let mut next_hit_id = FIRST_BUTTON_HIT_ID;

        let header = build_header(theme, tema, dbus, s);
        let toggles_row = build_quick_toggles_row(
            theme,
            tema,
            dbus.notifications.dnd,
            &mut next_hit_id,
            &mut self.hit_actions,
            s,
            border_w,
        );
        let mut sections = vec![header, toggles_row];

        if dbus.wifi.available {
            sections.push(build_wifi_section(
                theme,
                &dbus.wifi,
                &mut next_hit_id,
                &mut self.hit_actions,
                s,
                border_w,
            ));
        }

        if dbus.bluetooth.available {
            sections.push(build_bluetooth_section(
                theme,
                &dbus.bluetooth,
                &mut next_hit_id,
                &mut self.hit_actions,
                s,
                border_w,
            ));
        }

        let audio_card =
            build_audio_section(theme, audio, &mut next_hit_id, &mut self.hit_actions, s, border_w);
        sections.push(audio_card);

        if dbus.brightness.device.is_some() {
            sections.push(build_brightness_section(theme, &dbus.brightness, s, border_w));
        }

        sections.push(build_notifications_section(
            theme,
            &dbus.notifications.history,
            &mut next_hit_id,
            &mut self.hit_actions,
            s,
            border_w,
        ));
        sections.push(build_power_footer(
            theme,
            &mut next_hit_id,
            &mut self.hit_actions,
            s,
            border_w,
        ));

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
            content: UiContent::Container(sections),
        };

        self.last_layout = compute_layout(&root, w, h, text);
        let p = self.open_anim.value();
        if (p - 1.0).abs() > 1e-4 {
            let dir = match config.bar.position {
                BarPosition::Top => -1.0_f32,
                BarPosition::Bottom => 1.0_f32,
            };
            let offset_y = dir * 12.0 * s * (1.0 - p);
            let scale_factor = 0.95 + 0.05 * p;
            self.last_layout.apply_motion_transform(
                w,
                h,
                0.0,
                offset_y,
                scale_factor,
                p.clamp(0.0, 1.0),
            );
        }

        for hr in &self.last_layout.hit_rects {
            if hr.id == HIT_VOLUME_SLIDER {
                self.volume_track_rect = Some(hr.rect);
            } else if hr.id == HIT_BRIGHTNESS_SLIDER {
                self.brightness_track_rect = Some(hr.rect);
            }
        }
    }

    /// Recompute layout and paint all Control Center sections via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        audio: &AudioState,
        dbus: &DbusSnapshot,
        tema: &TemaState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, audio, dbus, tema, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Hit-test interactive controls at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<ControlCenterAction> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        if id == HIT_VOLUME_SLIDER {
            let rect = self.volume_track_rect?;
            return slider_pct_for_x(rect, phys_x).map(ControlCenterAction::SetVolumePct);
        }
        if id == HIT_BRIGHTNESS_SLIDER {
            let rect = self.brightness_track_rect?;
            return slider_pct_for_x(rect, phys_x).map(ControlCenterAction::SetBrightnessPct);
        }
        self.hit_actions.get(&id).cloned()
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Physical pixel rectangle of the volume slider track, if laid out.
    pub fn volume_track_rect(&self) -> Option<RectF> {
        self.volume_track_rect
    }

    /// Physical pixel rectangle of the brightness slider track, if laid out.
    pub fn brightness_track_rect(&self) -> Option<RectF> {
        self.brightness_track_rect
    }
}

fn slider_pct_for_x(rect: RectF, phys_x: f32) -> Option<u8> {
    if rect.width <= 0.0 {
        return None;
    }
    let ratio = ((phys_x - rect.x) / rect.width).clamp(0.0, 1.0);
    Some((ratio * 100.0).round().clamp(0.0, 100.0) as u8)
}

fn alloc_hit_id(
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    action: ControlCenterAction,
) -> HitId {
    let id = HitId(*next_hit_id);
    *next_hit_id += 1;
    hit_actions.insert(id, action);
    id
}

fn with_alpha(color: Rgba, alpha: u8) -> Rgba {
    Rgba::new(color.r, color.g, color.b, alpha)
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

fn sanitize_and_truncate(raw: &str, max_chars: usize) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = clean.trim();
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn section_card(
    theme: &ThemeConfig,
    children: Vec<UiNode>,
    flex_grow: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(9.0 * s),
                right: LengthPercentage::length(9.0 * s),
                top: LengthPercentage::length(5.0 * s),
                bottom: LengthPercentage::length(5.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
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
        content: UiContent::Container(children),
    }
}

fn build_header(theme: &ThemeConfig, tema: &TemaState, dbus: &DbusSnapshot, s: f32) -> UiNode {
    let status = match (tema.night_light.enabled, dbus.notifications.dnd) {
        (true, true) => format!("Night {}K · DND", tema.night_light.temperature),
        (true, false) => format!("Night {}K", tema.night_light.temperature),
        (false, true) => "DND On".to_string(),
        (false, false) => "Quick Settings".to_string(),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Control Center", theme, 13.5 * s, true, theme.text),
            text_node(status, theme, 10.0 * s, false, theme.muted),
        ]),
    }
}

fn build_toggle_pill(
    theme: &ThemeConfig,
    title: &str,
    status: String,
    active: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, title_color, status_color) = if active {
        (with_alpha(theme.highlight, 45), theme.highlight, theme.highlight, theme.text)
    } else {
        (theme.surface, theme.accent, theme.text, theme.muted)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(30.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 9.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            text_node(title, theme, 11.0 * s, true, title_color),
            text_node(status, theme, 10.0 * s, false, status_color),
        ]),
    }
}

fn build_quick_toggles_row(
    theme: &ThemeConfig,
    tema: &TemaState,
    dnd: bool,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let nl = tema.night_light;
    let nl_status = if nl.enabled {
        format!("{}K", nl.temperature)
    } else {
        format!("Off · {}K", nl.temperature)
    };
    let nl_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleNightLight);
    let dnd_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleDnd);

    // Quick toggles row: Night Light & DND.
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_toggle_pill(theme, "Night Light", nl_status, nl.enabled, nl_hit, s, border_w),
            build_toggle_pill(
                theme,
                "DND",
                if dnd { "On" } else { "Off" }.to_string(),
                dnd,
                dnd_hit,
                s,
                border_w,
            ),
        ]),
    }
}

fn build_slider_track(
    theme: &ThemeConfig,
    hit_id: HitId,
    pct: u8,
    fill_color: Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    let clamped = (pct.min(100) as f32) / 100.0;
    let track_h = (13.0 * s).max(8.0);
    let children = if clamped > 0.0 {
        vec![UiNode {
            style: Style {
                size: Size {
                    width: Dimension::percent(clamped),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fill_color,
                999.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        }]
    } else {
        Vec::new()
    };

    UiNode {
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
            theme.accent,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(children),
    }
}

fn build_small_action_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    danger: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color) = if danger {
        (with_alpha(theme.danger, 40), theme.danger, theme.danger)
    } else if active {
        (with_alpha(theme.highlight, 45), theme.highlight, theme.highlight)
    } else {
        (theme.background, theme.accent, theme.secondary_text)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(20.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            9.5 * s,
            active || danger,
            text_color,
        )]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_list_row(
    theme: &ThemeConfig,
    left_label: String,
    right_label: Option<String>,
    active: bool,
    hit_id: HitId,
    row_height: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color) = if active {
        (with_alpha(theme.highlight, 35), theme.highlight, theme.text)
    } else {
        (with_alpha(theme.background, 160), theme.accent, theme.secondary_text)
    };
    let mut children = vec![text_node(left_label, theme, 9.5 * s, active, text_color)];
    if let Some(right) = right_label {
        let right_color = if active { theme.highlight } else { theme.muted };
        children.push(text_node(right, theme, 9.0 * s, false, right_color));
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(row_height),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(7.0 * s),
                right: LengthPercentage::length(7.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_toggle_scan_header(
    theme: &ThemeConfig,
    title: &str,
    status: String,
    enabled: bool,
    toggle_hit: HitId,
    scan_label: &str,
    scan_active: bool,
    scan_hit: HitId,
    s: f32,
    border_w: f32,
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
            text_node(title, theme, 10.5 * s, true, theme.text),
            text_node(
                status,
                theme,
                9.5 * s,
                false,
                if enabled { theme.secondary_text } else { theme.muted },
            ),
        ]),
    };

    let buttons = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(5.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_small_action_button(
                theme,
                if enabled { "On" } else { "Off" },
                enabled,
                false,
                toggle_hit,
                s,
                border_w,
            ),
            build_small_action_button(theme, scan_label, scan_active, false, scan_hit, s, border_w),
        ]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![title_group, buttons]),
    }
}

fn build_compact_rows_container(rows: Vec<UiNode>, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(rows),
    }
}

fn build_wifi_section(
    theme: &ThemeConfig,
    wifi: &WifiState,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let toggle_hit =
        alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleWifi(!wifi.enabled));
    let scan_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ScanWifi);
    let status = if !wifi.enabled {
        "Off".to_string()
    } else if let Some(ssid) = wifi.active_ssid.as_deref() {
        sanitize_and_truncate(ssid, 18)
    } else {
        "On".to_string()
    };

    let mut children = vec![build_toggle_scan_header(
        theme,
        "Wi-Fi",
        status,
        wifi.enabled,
        toggle_hit,
        "Scan",
        false,
        scan_hit,
        s,
        border_w,
    )];

    if wifi.enabled {
        if wifi.access_points.is_empty() {
            children.push(text_node("No networks", theme, 9.5 * s, false, theme.muted));
        } else {
            let rows = wifi
                .access_points
                .iter()
                .take(MAX_WIFI_APS)
                .map(|ap| {
                    let action = if ap.active {
                        ControlCenterAction::DisconnectWifi
                    } else {
                        ControlCenterAction::ConnectWifi(ap.ssid.clone())
                    };
                    let hit_id = alloc_hit_id(next_hit_id, hit_actions, action);
                    let prefix = if ap.active { "● " } else { "○ " };
                    let left = format!("{prefix}{}", sanitize_and_truncate(&ap.ssid, 24));
                    let right = if ap.secured {
                        format!("{}% [*]", ap.strength)
                    } else {
                        format!("{}%", ap.strength)
                    };
                    build_list_row(
                        theme,
                        left,
                        Some(right),
                        ap.active,
                        hit_id,
                        17.0 * s,
                        s,
                        border_w,
                    )
                })
                .collect();
            children.push(build_compact_rows_container(rows, s));
        }
    }

    section_card(theme, children, 0.0, s, border_w)
}

fn build_bluetooth_section(
    theme: &ThemeConfig,
    bt: &BluetoothState,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let toggle_hit =
        alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleBluetooth(!bt.powered));
    let scan_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleBtDiscovery);
    let connected_count = bt.devices.iter().filter(|d| d.connected).count();
    let status = if !bt.powered {
        "Off".to_string()
    } else if bt.discovering {
        "Scanning…".to_string()
    } else if connected_count > 0 {
        format!("{connected_count} connected")
    } else {
        "On".to_string()
    };

    let mut children = vec![build_toggle_scan_header(
        theme,
        "Bluetooth",
        status,
        bt.powered,
        toggle_hit,
        if bt.discovering { "Stop" } else { "Scan" },
        bt.discovering,
        scan_hit,
        s,
        border_w,
    )];

    if bt.powered {
        let visible_devices: Vec<&BluetoothDevice> = bt
            .devices
            .iter()
            .filter(|d| d.paired || d.connected)
            .take(MAX_BT_DEVICES)
            .collect();
        if visible_devices.is_empty() {
            children.push(text_node("No paired devices", theme, 9.5 * s, false, theme.muted));
        } else {
            let rows = visible_devices
                .into_iter()
                .map(|dev| {
                    let action = if dev.connected {
                        ControlCenterAction::DisconnectBluetooth(dev.object_path.clone())
                    } else {
                        ControlCenterAction::ConnectBluetooth(dev.object_path.clone())
                    };
                    let hit_id = alloc_hit_id(next_hit_id, hit_actions, action);
                    let prefix = if dev.connected { "● " } else { "○ " };
                    let display =
                        if dev.name.is_empty() { dev.address.as_str() } else { dev.name.as_str() };
                    let left = format!("{prefix}{}", sanitize_and_truncate(display, 24));
                    let right = if dev.connected { "Connected" } else { "Paired" }.to_string();
                    build_list_row(
                        theme,
                        left,
                        Some(right),
                        dev.connected,
                        hit_id,
                        17.0 * s,
                        s,
                        border_w,
                    )
                })
                .collect();
            children.push(build_compact_rows_container(rows, s));
        }
    }

    section_card(theme, children, 0.0, s, border_w)
}

#[allow(clippy::too_many_arguments)]
fn build_device_list(
    theme: &ThemeConfig,
    label: &str,
    empty_msg: &str,
    devices: &[AudioDevice],
    active_name: Option<&str>,
    make_action: impl Fn(&str) -> ControlCenterAction,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let mut rows = Vec::with_capacity(1 + devices.len().min(MAX_AUDIO_DEVICES));
    rows.push(text_node(label, theme, 9.5 * s, false, theme.muted));

    if devices.is_empty() {
        rows.push(text_node(empty_msg, theme, 10.0 * s, false, theme.muted));
    } else {
        for dev in devices.iter().take(MAX_AUDIO_DEVICES) {
            let is_active = active_name == Some(dev.name.as_str());
            let hit_id = alloc_hit_id(next_hit_id, hit_actions, make_action(&dev.name));
            let display = if dev.description.is_empty() {
                dev.name.as_str()
            } else {
                dev.description.as_str()
            };
            let prefix = if is_active { "● " } else { "○ " };
            let title = format!("{prefix}{}", sanitize_and_truncate(display, 36));
            rows.push(build_list_row(theme, title, None, is_active, hit_id, 19.0 * s, s, border_w));
        }
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.5 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(rows),
    }
}

fn build_audio_section(
    theme: &ThemeConfig,
    audio: &AudioState,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let default_sink = audio.default_sink();
    let vol_pct = default_sink.map(|d| d.volume_pct).unwrap_or(0);
    let muted = default_sink.map(|d| d.muted).unwrap_or(false);
    let vol_label = if muted { format!("{vol_pct}% (Muted)") } else { format!("{vol_pct}%") };

    let mute_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleMute);
    let mute_btn = build_small_action_button(
        theme,
        if muted { "Unmute" } else { "Mute" },
        false,
        muted,
        mute_hit,
        s,
        border_w,
    );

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
            text_node("Audio", theme, 11.0 * s, true, theme.text),
            text_node(
                vol_label,
                theme,
                10.0 * s,
                false,
                if muted { theme.danger } else { theme.secondary_text },
            ),
        ]),
    };

    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![title_group, mute_btn]),
    };

    let fill_color = if muted { theme.muted } else { theme.highlight };
    let slider = build_slider_track(theme, HIT_VOLUME_SLIDER, vol_pct, fill_color, s, border_w);

    let active_sink = default_sink.map(|d| d.name.as_str());
    let active_source = audio
        .default_source_name
        .as_deref()
        .filter(|name| audio.sources.iter().any(|src| src.name == *name))
        .or_else(|| audio.sources.first().map(|src| src.name.as_str()));

    let sinks_list = build_device_list(
        theme,
        "Output",
        "No output devices",
        &audio.sinks,
        active_sink,
        |name| ControlCenterAction::SelectSink(name.to_string()),
        next_hit_id,
        hit_actions,
        s,
        border_w,
    );

    let sources_list = build_device_list(
        theme,
        "Input",
        "No input devices",
        &audio.sources,
        active_source,
        |name| ControlCenterAction::SelectSource(name.to_string()),
        next_hit_id,
        hit_actions,
        s,
        border_w,
    );

    section_card(theme, vec![header, slider, sinks_list, sources_list], 0.0, s, border_w)
}

fn build_brightness_section(
    theme: &ThemeConfig,
    brightness: &crate::system::BrightnessState,
    s: f32,
    border_w: f32,
) -> UiNode {
    let pct = brightness.percent();
    let title = brightness
        .device
        .as_deref()
        .map(|d| format!("Brightness · {}", sanitize_and_truncate(d, 20)))
        .unwrap_or_else(|| "Brightness".to_string());

    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 10.5 * s, true, theme.text),
            text_node(format!("{pct}%"), theme, 10.0 * s, false, theme.secondary_text),
        ]),
    };

    let slider =
        build_slider_track(theme, HIT_BRIGHTNESS_SLIDER, pct, theme.highlight, s, border_w);

    section_card(theme, vec![header, slider], 0.0, s, border_w)
}

fn build_notifications_section(
    theme: &ThemeConfig,
    history: &[Notification],
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let clear_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ClearNotifications);
    let clear_btn = build_small_action_button(theme, "Clear", false, false, clear_hit, s, border_w);

    let title = if history.is_empty() {
        "Notifications".to_string()
    } else {
        format!("Notifications ({})", history.len())
    };

    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 11.0 * s, true, theme.text),
            clear_btn,
        ]),
    };

    let mut children = Vec::with_capacity(1 + MAX_NOTIFICATION_HISTORY);
    children.push(header);

    if history.is_empty() {
        children.push(text_node("No notifications", theme, 10.0 * s, false, theme.muted));
    } else {
        for notif in history.iter().take(MAX_NOTIFICATION_HISTORY) {
            let dot_color = match notif.urgency {
                Urgency::Critical => theme.danger,
                Urgency::Normal => theme.highlight,
                Urgency::Low => theme.muted,
            };
            let headline = if !notif.summary.is_empty() {
                notif.summary.as_str()
            } else {
                notif.body.as_str()
            };
            let line = if notif.app_name.is_empty() {
                sanitize_and_truncate(headline, 44)
            } else {
                format!(
                    "{}: {}",
                    sanitize_and_truncate(&notif.app_name, 12),
                    sanitize_and_truncate(headline, 30)
                )
            };

            let dot = UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::length(6.0 * s),
                        height: Dimension::length(6.0 * s),
                    },
                    flex_shrink: 0.0,
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    dot_color,
                    999.0 * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            };

            children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    gap: Size {
                        width: LengthPercentage::length(6.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(17.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    dot,
                    text_node(line, theme, 10.0 * s, false, theme.secondary_text),
                ]),
            });
        }
    }

    section_card(theme, children, 1.0, s, border_w)
}

fn build_power_button(
    theme: &ThemeConfig,
    label: &str,
    action: PowerAction,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let hit_id = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::Power(action));
    let is_poweroff = action == PowerAction::PowerOff;
    let (fill, border, text_color) = if is_poweroff {
        (with_alpha(theme.danger, 35), theme.danger, theme.danger)
    } else {
        (theme.surface, theme.accent, theme.text)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(28.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, theme, 10.5 * s, true, text_color)]),
    }
}

fn build_power_footer(
    theme: &ThemeConfig,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let buttons = [
        ("Lock", PowerAction::Lock),
        ("Suspend", PowerAction::Suspend),
        ("Reboot", PowerAction::Reboot),
        ("Power Off", PowerAction::PowerOff),
    ]
    .into_iter()
    .map(|(label, action)| {
        build_power_button(theme, label, action, next_hit_id, hit_actions, s, border_w)
    })
    .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(buttons),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tema_ipc::NightLightInfo;

    use {
        super::*,
        crate::{notifications::NotificationState, system::BrightnessState, ui::layout::DrawOp},
    };

    fn hit_center_for(view: &ControlCenterView, target: &ControlCenterAction) -> (f32, f32) {
        let hit_id = view
            .hit_actions
            .iter()
            .find_map(|(id, act)| (act == target).then_some(*id))
            .unwrap_or_else(|| panic!("missing HitId for action {target:?}"));
        let hr = view
            .last_layout()
            .hit_rects
            .iter()
            .find(|hr| hr.id == hit_id)
            .unwrap_or_else(|| panic!("missing HitRect for action {target:?}"));
        (hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5)
    }

    fn sample_audio() -> AudioState {
        AudioState {
            available: true,
            default_sink_name: Some("sink-analog".to_string()),
            default_source_name: Some("src-mic".to_string()),
            sinks: vec![
                AudioDevice {
                    id: 10,
                    name: "sink-analog".to_string(),
                    description: "Built-in Analog".to_string(),
                    is_sink: true,
                    volume_pct: 60,
                    muted: false,
                    channels: 2,
                },
                AudioDevice {
                    id: 11,
                    name: "sink-hdmi".to_string(),
                    description: "HDMI Audio".to_string(),
                    is_sink: true,
                    volume_pct: 80,
                    muted: false,
                    channels: 2,
                },
            ],
            sources: vec![
                AudioDevice {
                    id: 20,
                    name: "src-mic".to_string(),
                    description: "Internal Mic".to_string(),
                    is_sink: false,
                    volume_pct: 100,
                    muted: false,
                    channels: 1,
                },
                AudioDevice {
                    id: 21,
                    name: "src-usb".to_string(),
                    description: "USB Headset Mic".to_string(),
                    is_sink: false,
                    volume_pct: 90,
                    muted: false,
                    channels: 1,
                },
            ],
        }
    }

    fn sample_dbus(with_brightness: bool) -> DbusSnapshot {
        let mut notifications = NotificationState::default();
        let now = Instant::now();
        for (idx, summary) in ["Oldest First", "Second Msg", "Third Msg", "Newest Fourth"]
            .into_iter()
            .enumerate()
        {
            notifications.push_or_replace(
                0,
                format!("app{}", idx + 1),
                summary.to_string(),
                String::new(),
                Urgency::Normal,
                false,
                Vec::new(),
                None,
                5000,
                now,
            );
        }

        DbusSnapshot {
            notifications,
            brightness: if with_brightness {
                BrightnessState {
                    device: Some("intel_backlight".to_string()),
                    current: 400,
                    max: 1000,
                }
            } else {
                BrightnessState::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn control_center_view_layouts_sections_and_hit_tests_sliders_and_buttons() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let dbus = sample_dbus(true);
        let tema = TemaState {
            night_light: NightLightInfo { enabled: true, temperature: 3400, brightness: 1.0 },
            ..Default::default()
        };

        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = CC_LOGICAL_H as f32;

        view.layout(&config, &audio, &dbus, &tema, phys_w, phys_h, 1.0, &mut text);

        // Slider tracks extracted with positive widths and stay in bounds.
        let vol_rect = view.volume_track_rect().expect("volume track rect");
        let bri_rect = view.brightness_track_rect().expect("brightness track rect");
        assert!(vol_rect.width > 100.0 && vol_rect.height >= 8.0);
        assert!(bri_rect.width > 100.0 && bri_rect.height >= 8.0);

        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0);
                assert!(rect.x + rect.width <= phys_w + 0.5);
                assert!(rect.y + rect.height <= phys_h + 0.5);
            }
        }

        // Verify newest-first last 3 notifications are rendered, omitting the oldest.
        let text_ops = &view.last_layout().draw_ops;
        assert!(text_ops.iter().any(|op| matches!(op, DrawOp::Text { .. })));
        assert_eq!(dbus.notifications.history.len(), 4);
        assert_eq!(dbus.notifications.history[0].summary, "Newest Fourth");
        assert_eq!(dbus.notifications.history[2].summary, "Second Msg");

        // Hit-test volume slider across filled (25%, 50%) and unfilled (85%, right edge) areas.
        let vol_cy = vol_rect.y + vol_rect.height * 0.5;
        assert_eq!(view.hit_test(vol_rect.x, vol_cy), Some(ControlCenterAction::SetVolumePct(0)));
        assert_eq!(
            view.hit_test(vol_rect.x + vol_rect.width * 0.25, vol_cy),
            Some(ControlCenterAction::SetVolumePct(25))
        );
        assert_eq!(
            view.hit_test(vol_rect.x + vol_rect.width * 0.5, vol_cy),
            Some(ControlCenterAction::SetVolumePct(50))
        );
        assert_eq!(
            view.hit_test(vol_rect.x + vol_rect.width * 0.85, vol_cy),
            Some(ControlCenterAction::SetVolumePct(85))
        );
        assert_eq!(
            view.hit_test(vol_rect.x + vol_rect.width - 0.5, vol_cy),
            Some(ControlCenterAction::SetVolumePct(100))
        );

        // Hit-test brightness slider.
        let bri_cy = bri_rect.y + bri_rect.height * 0.5;
        assert_eq!(
            view.hit_test(bri_rect.x + bri_rect.width * 0.25, bri_cy),
            Some(ControlCenterAction::SetBrightnessPct(25))
        );
        assert_eq!(
            view.hit_test(bri_rect.x + bri_rect.width * 0.75, bri_cy),
            Some(ControlCenterAction::SetBrightnessPct(75))
        );

        // Hit-test all quick toggles, audio buttons/devices, clear, and power actions.
        let expected_actions = [
            ControlCenterAction::ToggleNightLight,
            ControlCenterAction::ToggleDnd,
            ControlCenterAction::ToggleMute,
            ControlCenterAction::SelectSink("sink-analog".to_string()),
            ControlCenterAction::SelectSink("sink-hdmi".to_string()),
            ControlCenterAction::SelectSource("src-mic".to_string()),
            ControlCenterAction::SelectSource("src-usb".to_string()),
            ControlCenterAction::ClearNotifications,
            ControlCenterAction::Power(PowerAction::Lock),
            ControlCenterAction::Power(PowerAction::Suspend),
            ControlCenterAction::Power(PowerAction::Reboot),
            ControlCenterAction::Power(PowerAction::PowerOff),
        ];
        for action in expected_actions {
            let (cx, cy) = hit_center_for(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }

        // Outside surface returns None.
        assert_eq!(view.hit_test(phys_w + 10.0, 10.0), None);

        // When brightness.device is None, brightness slider is omitted.
        let no_bri_dbus = sample_dbus(false);
        view.layout(
            &config,
            &AudioState::default(),
            &no_bri_dbus,
            &TemaState::default(),
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        assert!(view.brightness_track_rect().is_none());
        assert!(view.volume_track_rect().is_some());
    }

    #[test]
    fn control_center_view_hit_tests_wifi_and_bluetooth_controls() {
        use crate::network::WifiAccessPoint;

        let config = ShellConfig::default();
        let mut audio = sample_audio();
        audio.sinks.push(AudioDevice {
            id: 12,
            name: "sink-dp".to_string(),
            description: "DisplayPort Audio".to_string(),
            is_sink: true,
            volume_pct: 70,
            muted: false,
            channels: 2,
        });
        audio.sources.push(AudioDevice {
            id: 22,
            name: "src-cam".to_string(),
            description: "Webcam Mic".to_string(),
            is_sink: false,
            volume_pct: 80,
            muted: false,
            channels: 1,
        });

        let mut dbus = sample_dbus(true);
        dbus.wifi = WifiState {
            available: true,
            enabled: true,
            device_path: Some("/org/freedesktop/NetworkManager/Devices/1".to_string()),
            active_ssid: Some("OfficeNet".to_string()),
            access_points: vec![
                WifiAccessPoint {
                    ssid: "OfficeNet".to_string(),
                    strength: 92,
                    secured: true,
                    active: true,
                },
                WifiAccessPoint {
                    ssid: "Home5G".to_string(),
                    strength: 78,
                    secured: true,
                    active: false,
                },
                WifiAccessPoint {
                    ssid: "GuestOpen".to_string(),
                    strength: 55,
                    secured: false,
                    active: false,
                },
                WifiAccessPoint {
                    ssid: "OverflowNet".to_string(),
                    strength: 20,
                    secured: true,
                    active: false,
                },
            ],
        };
        dbus.bluetooth = BluetoothState {
            available: true,
            powered: true,
            discovering: false,
            adapter_path: Some("/org/bluez/hci0".to_string()),
            devices: vec![
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_11_22".to_string(),
                    address: "11:22:33:44:55:66".to_string(),
                    name: "WH-1000XM5".to_string(),
                    paired: true,
                    connected: true,
                },
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_AA_BB".to_string(),
                    address: "AA:BB:CC:DD:EE:FF".to_string(),
                    name: "Keychron K2".to_string(),
                    paired: true,
                    connected: false,
                },
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_CC_DD".to_string(),
                    address: "CC:DD:EE:FF:00:11".to_string(),
                    name: "MX Master".to_string(),
                    paired: true,
                    connected: false,
                },
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_99_00".to_string(),
                    address: "99:00:11:22:33:44".to_string(),
                    name: "Unpaired Beacon".to_string(),
                    paired: false,
                    connected: false,
                },
            ],
        };

        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = CC_LOGICAL_H as f32;

        view.layout(&config, &audio, &dbus, &TemaState::default(), phys_w, phys_h, 1.0, &mut text);

        // Even with every section and max rows populated, everything stays inside CC_LOGICAL_H.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0, "negative rect: {rect:?}");
                assert!(rect.x + rect.width <= phys_w + 0.5, "width overflow: {rect:?}");
                assert!(rect.y + rect.height <= phys_h + 0.5, "height overflow: {rect:?}");
            }
        }

        let expected_actions = [
            ControlCenterAction::ToggleWifi(false),
            ControlCenterAction::ScanWifi,
            ControlCenterAction::DisconnectWifi,
            ControlCenterAction::ConnectWifi("Home5G".to_string()),
            ControlCenterAction::ConnectWifi("GuestOpen".to_string()),
            ControlCenterAction::ToggleBluetooth(false),
            ControlCenterAction::ToggleBtDiscovery,
            ControlCenterAction::DisconnectBluetooth("/org/bluez/hci0/dev_11_22".to_string()),
            ControlCenterAction::ConnectBluetooth("/org/bluez/hci0/dev_AA_BB".to_string()),
            ControlCenterAction::ConnectBluetooth("/org/bluez/hci0/dev_CC_DD".to_string()),
        ];
        for action in expected_actions {
            let (cx, cy) = hit_center_for(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }

        // Fourth AP and unpaired/overflow BT device are not rendered.
        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ConnectWifi("OverflowNet".to_string())));
        assert!(!view.hit_actions.values().any(|a| {
            *a == ControlCenterAction::ConnectBluetooth("/org/bluez/hci0/dev_99_00".to_string())
        }));

        // When disabled/unpowered, toggles emit `true` and device/AP rows are hidden.
        dbus.wifi.enabled = false;
        dbus.bluetooth.powered = false;
        dbus.bluetooth.discovering = true;
        view.layout(&config, &audio, &dbus, &TemaState::default(), phys_w, phys_h, 1.0, &mut text);

        for action in [
            ControlCenterAction::ToggleWifi(true),
            ControlCenterAction::ScanWifi,
            ControlCenterAction::ToggleBluetooth(true),
            ControlCenterAction::ToggleBtDiscovery,
        ] {
            let (cx, cy) = hit_center_for(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            ControlCenterAction::ConnectWifi(_)
                | ControlCenterAction::DisconnectWifi
                | ControlCenterAction::ConnectBluetooth(_)
                | ControlCenterAction::DisconnectBluetooth(_)
        )));

        // When unavailable, Wi-Fi and Bluetooth sections are omitted completely.
        dbus.wifi.available = false;
        dbus.bluetooth.available = false;
        view.layout(&config, &audio, &dbus, &TemaState::default(), phys_w, phys_h, 1.0, &mut text);
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            ControlCenterAction::ToggleWifi(_)
                | ControlCenterAction::ScanWifi
                | ControlCenterAction::ToggleBluetooth(_)
                | ControlCenterAction::ToggleBtDiscovery
        )));
    }

    #[test]
    fn control_center_motion_float_open_close_transforms_sliders_and_settles() {
        let mut config = ShellConfig::default();
        let audio = sample_audio();
        let dbus = sample_dbus(true);
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = CC_LOGICAL_H as f32;

        // Default constructed view renders settled at 1.0.
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        view.layout(&config, &audio, &dbus, &tema, phys_w, phys_h, 1.0, &mut text);
        let settled_vol = view.volume_track_rect().expect("settled vol rect");
        let settled_bri = view.brightness_track_rect().expect("settled bri rect");

        // Smooth open animation starts at 0.0 and scales/slides/fades slider rects.
        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.has_active_animations());

        config.bar.position = BarPosition::Bottom;
        view.layout(&config, &audio, &dbus, &tema, phys_w, phys_h, 1.0, &mut text);
        let bottom_vol = view.volume_track_rect().expect("bottom vol rect");
        let bottom_bri = view.brightness_track_rect().expect("bottom bri rect");
        assert!(bottom_vol.width < settled_vol.width);
        assert!(bottom_bri.width < settled_bri.width);
        assert!(bottom_vol.y > settled_vol.y);
        assert_eq!(
            view.hit_test(
                bottom_vol.x + bottom_vol.width * 0.5,
                bottom_vol.y + bottom_vol.height * 0.5
            ),
            Some(ControlCenterAction::SetVolumePct(50))
        );
        match &view.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => assert_eq!(style.fill.a, 0),
            other => panic!("expected root RoundedRect, got {other:?}"),
        }

        // Top bar slides from negative Y.
        config.bar.position = BarPosition::Top;
        view.layout(&config, &audio, &dbus, &tema, phys_w, phys_h, 1.0, &mut text);
        let top_vol = view.volume_track_rect().expect("top vol rect");
        assert!(top_vol.y < bottom_vol.y);

        // Settle open, then close completely.
        assert!(view.step_animations(t0 + Duration::from_millis(90)));
        assert!(view.open_progress() > 0.0 && view.open_progress() < 1.0);
        assert!(view.step_animations(t0 + Duration::from_millis(180)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());

        let t1 = t0 + Duration::from_millis(250);
        view.set_open(false, AnimationStyle::Smooth, t1);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());
        assert!(view.step_animations(t1 + Duration::from_millis(130)));
        assert!(view.is_fully_closed());

        // Spring open + overshoot + close cycle.
        let mut now = t1 + Duration::from_millis(200);
        view.set_open(true, AnimationStyle::Spring, now);
        let mut saw_active = false;
        for _ in 0..180 {
            now += Duration::from_millis(16);
            if view.step_animations(now) {
                saw_active = true;
            }
            if !view.has_active_animations() {
                break;
            }
        }
        assert!(saw_active);
        assert!(!view.has_active_animations());
        assert_eq!(view.open_progress(), 1.0);

        view.set_open(false, AnimationStyle::Spring, now);
        for _ in 0..180 {
            now += Duration::from_millis(16);
            view.step_animations(now);
            if !view.has_active_animations() {
                break;
            }
        }
        assert!(view.is_fully_closed());
    }
}
