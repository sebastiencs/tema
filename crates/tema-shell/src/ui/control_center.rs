use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    audio::{AudioDevice, AudioState},
    bluetooth::{BluetoothBusyOp, BluetoothDevice, BluetoothState},
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig, ThemePreset},
    dbus::DbusSnapshot,
    ddc::DdcSnapshot,
    ipc::TemaState,
    network::{WifiConnectionStage, WifiState},
    notifications::{Notification, Urgency},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    screenshot::{ScreenshotMode, SCREENSHOT_DELAY_OPTIONS},
    storage::{format_capacity_bytes, RemovableVolume, VolumeKind},
    system::PowerAction,
    ui::{
        anim::MotionFloat,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
    },
};

pub const CC_LOGICAL_W: u32 = 368;
pub const CC_LOGICAL_H: u32 = 380;

const HIT_VOLUME_SLIDER: HitId = HitId(1);
const HIT_BRIGHTNESS_SLIDER: HitId = HitId(2);
const HIT_DDC_SLIDER_BASE: u64 = 3;
const MAX_DDC_SLIDERS: usize = 6;
const FIRST_BUTTON_HIT_ID: u64 = 10;

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);
/// Duration to hold the optimistic slider value after release or scroll while
/// PipeWire / D-Bus confirms the new value asynchronously (prevents snap-back flicker).
pub const SLIDER_SETTLE_HOLD: Duration = Duration::from_millis(150);
const MAX_AUDIO_SINKS: usize = 3;
const MAX_AUDIO_SOURCES: usize = 2;
const MAX_WIFI_APS: usize = 3;
const MAX_BT_DEVICES: usize = 3;
const MAX_NOTIFICATION_HISTORY: usize = 3;
const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Collapsible inline drawer inside [`ControlCenterView`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlCenterDrawer {
    Wifi,
    Bluetooth,
    Audio,
    Screenshot,
    Drives,
}

/// Interactive slider inside the Control Center.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlCenterSlider {
    Volume,
    Brightness,
    DdcBrightness(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SliderOverride {
    slider: ControlCenterSlider,
    pct: u8,
    /// `None` while actively dragging; `Some(deadline)` while holding optimistically after release/scroll.
    expires_at: Option<Instant>,
}

/// Interactive action emitted when clicking inside [`ControlCenterView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlCenterAction {
    ToggleDrawer(ControlCenterDrawer),
    ToggleNightLight,
    ToggleDnd,
    ClearNotifications,
    ToggleWifi(bool),
    ScanWifi,
    ConnectWifi(String),
    CancelWifiConnect,
    DisconnectWifi,
    OpenWifiSettings,
    ToggleBluetooth(bool),
    ToggleBtDiscovery,
    ConnectBluetooth(String),
    DisconnectBluetooth(String),
    CancelBluetoothOp(String),
    ToggleMute,
    SetVolumePct(u8),
    SelectSink(String),
    SelectSource(String),
    SetBrightnessPct(u8),
    SetDdcBrightnessPct { connector: String, percent: u8 },
    SetScreenshotDelay(u8),
    TakeScreenshot { mode: ScreenshotMode, delay_secs: u8 },
    ToggleRecording,
    InspectWindow,
    OpenSettings,
    PowerOffDisplays,
    Power(PowerAction),
    RefreshDrives,
    OpenDriveMount(String),
    OpenDriveTerminal(String),
    MountDriveVolume(String),
    UnlockDriveVolume(String),
    EjectDrive(String),
}

#[derive(Clone, Debug, PartialEq)]
struct ControlCenterLayoutCacheKey {
    theme: ThemeConfig,
    audio: AudioState,
    dbus: DbusSnapshot,
    ddc: DdcSnapshot,
    tema: TemaState,
    expanded: Option<ControlCenterDrawer>,
    spinner_frame: u8,
    screenshot_delay_secs: u8,
    recording_active: bool,
    slider_override: Option<(ControlCenterSlider, u8)>,
    phys_w_bits: u32,
    phys_h_bits: u32,
    scale_bits: u32,
    atlas_generation: u64,
}

/// Control Center overlay view laid out with `taffy` and painted via [`GlesRenderer`].
pub struct ControlCenterView {
    opened: bool,
    open_anim: MotionFloat,
    expanded: Option<ControlCenterDrawer>,
    spinner_frame: u8,
    screenshot_delay_secs: u8,
    recording_active: bool,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, ControlCenterAction>,
    volume_track_rect: Option<RectF>,
    brightness_track_rect: Option<RectF>,
    ddc_track_rects: Vec<(String, RectF)>,
    slider_override: Option<SliderOverride>,
    cache_key: Option<ControlCenterLayoutCacheKey>,
    base_layout: LayoutOutput,
    base_hit_actions: HashMap<HitId, ControlCenterAction>,
    #[cfg(test)]
    layout_recompute_count: usize,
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
            expanded: None,
            spinner_frame: 0,
            screenshot_delay_secs: 0,
            recording_active: false,
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            volume_track_rect: None,
            brightness_track_rect: None,
            ddc_track_rects: Vec::new(),
            slider_override: None,
            cache_key: None,
            base_layout: LayoutOutput::default(),
            base_hit_actions: HashMap::new(),
            #[cfg(test)]
            layout_recompute_count: 0,
        }
    }

    /// Update the configured screenshot delay in seconds.
    pub fn set_screenshot_delay(&mut self, secs: u8) {
        self.screenshot_delay_secs = secs;
    }

    /// Currently configured screenshot delay in seconds.
    pub fn screenshot_delay(&self) -> u8 {
        self.screenshot_delay_secs
    }

    /// Update whether a screen recording is currently active.
    pub fn set_recording_active(&mut self, active: bool) {
        self.recording_active = active;
    }

    /// Toggle `drawer` open or closed; opening one drawer closes any other open drawer.
    pub fn toggle_drawer(&mut self, drawer: ControlCenterDrawer) {
        if self.expanded == Some(drawer) {
            self.expanded = None;
        } else {
            self.expanded = Some(drawer);
        }
    }

    /// Explicitly set or clear the expanded drawer (used when opening directly to `Drives`).
    pub fn set_expanded(&mut self, drawer: Option<ControlCenterDrawer>) {
        self.expanded = drawer;
    }

    /// Currently expanded inline drawer, if any.
    pub fn expanded_drawer(&self) -> Option<ControlCenterDrawer> {
        self.expanded
    }

    /// Update the active braille spinner frame index for Wi-Fi and Bluetooth progress indicators.
    pub fn set_spinner_frame(&mut self, frame: u8) {
        self.spinner_frame = frame;
    }

    /// Whether the Control Center is open and its expanded drawer has an active async operation.
    pub fn has_active_progress(&self, dbus: &DbusSnapshot) -> bool {
        self.open_anim.target() > 0.0
            && ((self.expanded == Some(ControlCenterDrawer::Wifi)
                && dbus.wifi.available
                && (dbus.wifi.scanning || dbus.wifi.connecting_ssid.is_some()))
                || (self.expanded == Some(ControlCenterDrawer::Bluetooth)
                    && dbus.bluetooth.available
                    && (dbus.bluetooth.discovering || dbus.bluetooth.busy_device.is_some())))
    }

    /// Compute the preferred logical height for the current state, drawers, and sections.
    pub fn preferred_height(
        &self,
        audio: &AudioState,
        dbus: &DbusSnapshot,
        ddc: &DdcSnapshot,
    ) -> u32 {
        let mut h: u32 = 302;
        if dbus.brightness.device.is_some() {
            h += 56;
        }
        h += 56 * ddc.displays.len().min(MAX_DDC_SLIDERS) as u32;
        match self.expanded {
            Some(ControlCenterDrawer::Wifi) if dbus.wifi.available => {
                let count = dbus.wifi.access_points.len().min(MAX_WIFI_APS).max(1) as u32;
                let err_h = if dbus.wifi.last_error.is_some() { 24 } else { 0 };
                h += 44 + 28 * count + err_h;
            }
            Some(ControlCenterDrawer::Bluetooth) if dbus.bluetooth.available => {
                let count = if !dbus.bluetooth.powered {
                    1
                } else {
                    dbus.bluetooth
                        .devices
                        .iter()
                        .filter(|d| d.paired || d.connected)
                        .count()
                        .min(MAX_BT_DEVICES)
                        .max(1) as u32
                };
                let err_h = if dbus
                    .bluetooth
                    .last_error
                    .as_deref()
                    .is_some_and(|e| !e.is_empty())
                {
                    24
                } else {
                    0
                };
                h += 44 + 28 * count + err_h;
            }
            Some(ControlCenterDrawer::Audio) => {
                let sinks = audio.sinks.len().min(MAX_AUDIO_SINKS) as u32;
                let sources = audio.sources.len().min(MAX_AUDIO_SOURCES) as u32;
                if sinks == 0 && sources == 0 {
                    h += 48;
                } else {
                    let mut audio_h = 24;
                    if sinks > 0 {
                        audio_h += 18 + 26 * sinks;
                    }
                    if sources > 0 {
                        audio_h += 18 + 26 * sources;
                    }
                    h += audio_h;
                }
            }
            Some(ControlCenterDrawer::Screenshot) => {
                h += 92;
            }
            Some(ControlCenterDrawer::Drives) => {
                let visible_volume_count: usize = dbus
                    .storage
                    .drives
                    .iter()
                    .map(|d| visible_drive_volumes(dbus, &d.object_path).count())
                    .sum();
                let row_count = (dbus.storage.drives.len() + visible_volume_count).min(6) as u32;
                h += 44 + 34 * row_count.max(1);
            }
            _ => {}
        }
        if dbus.notifications.history.is_empty() {
            h += 24;
        } else {
            let count = dbus
                .notifications
                .history
                .len()
                .min(MAX_NOTIFICATION_HISTORY) as u32;
            h += 38 + 34 * count;
        }
        h.clamp(300, 720)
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
        ddc: &DdcSnapshot,
        tema: &TemaState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);

        let key = ControlCenterLayoutCacheKey {
            theme: config.theme.clone(),
            audio: audio.clone(),
            dbus: dbus.clone(),
            ddc: ddc.clone(),
            tema: tema.clone(),
            expanded: self.expanded,
            spinner_frame: if self.has_active_progress(dbus) { self.spinner_frame } else { 0 },
            screenshot_delay_secs: self.screenshot_delay_secs,
            recording_active: self.recording_active,
            slider_override: self.slider_override.map(|o| (o.slider, o.pct)),
            phys_w_bits: w.to_bits(),
            phys_h_bits: h.to_bits(),
            scale_bits: s.to_bits(),
            atlas_generation: text.atlas().generation(),
        };

        if self.cache_key.as_ref() != Some(&key) {
            self.base_hit_actions.clear();

            let theme = &config.theme;
            let pad = 10.0 * s;
            let gap = 7.0 * s;
            let border_w = (1.0 * s).max(1.0);
            let mut next_hit_id = FIRST_BUTTON_HIT_ID;

            let header = build_header(
                theme,
                dbus,
                self.expanded,
                self.recording_active,
                &mut next_hit_id,
                &mut self.base_hit_actions,
                s,
                border_w,
            );
            let mut sections = vec![header];
            if self.expanded == Some(ControlCenterDrawer::Screenshot) {
                sections.push(build_screenshot_drawer(
                    theme,
                    self.screenshot_delay_secs,
                    &mut next_hit_id,
                    &mut self.base_hit_actions,
                    s,
                    border_w,
                ));
            }
            let tiles_grid = build_bento_tiles_grid(
                theme,
                tema,
                dbus,
                self.expanded,
                &mut next_hit_id,
                &mut self.base_hit_actions,
                s,
                border_w,
            );
            sections.push(tiles_grid);

            match self.expanded {
                Some(ControlCenterDrawer::Wifi) if dbus.wifi.available => {
                    sections.push(build_wifi_drawer(
                        theme,
                        &dbus.wifi,
                        self.spinner_frame,
                        &mut next_hit_id,
                        &mut self.base_hit_actions,
                        s,
                        border_w,
                    ));
                }
                Some(ControlCenterDrawer::Bluetooth) if dbus.bluetooth.available => {
                    sections.push(build_bluetooth_drawer(
                        theme,
                        &dbus.bluetooth,
                        self.spinner_frame,
                        &mut next_hit_id,
                        &mut self.base_hit_actions,
                        s,
                        border_w,
                    ));
                }
                Some(ControlCenterDrawer::Drives) => {
                    sections.push(build_drives_drawer(
                        theme,
                        dbus,
                        &mut next_hit_id,
                        &mut self.base_hit_actions,
                        s,
                        border_w,
                    ));
                }
                _ => {}
            }

            sections.push(build_sliders_card(
                theme,
                audio,
                dbus,
                ddc,
                self.expanded == Some(ControlCenterDrawer::Audio),
                self.slider_override.map(|o| (o.slider, o.pct)),
                &mut next_hit_id,
                &mut self.base_hit_actions,
                s,
                border_w,
            ));

            sections.push(build_notifications_section(
                theme,
                &dbus.notifications.history,
                &mut next_hit_id,
                &mut self.base_hit_actions,
                s,
                border_w,
            ));

            sections.push(build_power_footer(
                theme,
                &mut next_hit_id,
                &mut self.base_hit_actions,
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

        self.volume_track_rect = None;
        self.brightness_track_rect = None;
        self.ddc_track_rects.clear();
        for hr in &self.last_layout.hit_rects {
            if hr.id == HIT_VOLUME_SLIDER {
                self.volume_track_rect = Some(hr.rect);
            } else if hr.id == HIT_BRIGHTNESS_SLIDER {
                self.brightness_track_rect = Some(hr.rect);
            }
        }
        self.ddc_track_rects = ddc
            .displays
            .iter()
            .take(MAX_DDC_SLIDERS)
            .enumerate()
            .filter_map(|(i, display)| {
                let target = HitId(HIT_DDC_SLIDER_BASE + i as u64);
                self.last_layout
                    .hit_rects
                    .iter()
                    .find(|hr| hr.id == target)
                    .map(|hr| (display.connector.clone(), hr.rect))
            })
            .collect();
    }

    /// Recompute layout and paint all Control Center sections via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        audio: &AudioState,
        dbus: &DbusSnapshot,
        ddc: &DdcSnapshot,
        tema: &TemaState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, audio, dbus, ddc, tema, phys_w, phys_h, scale, text);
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
        if let Some(idx) = ddc_slider_index_from_hit(id, self.ddc_track_rects.len()) {
            let (connector, rect) = &self.ddc_track_rects[idx];
            return slider_pct_for_x(*rect, phys_x).map(|percent| {
                ControlCenterAction::SetDdcBrightnessPct { connector: connector.clone(), percent }
            });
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

    /// Physical pixel rectangles of laid-out external DDC slider tracks paired with connector names.
    pub fn ddc_track_rects(&self) -> &[(String, RectF)] {
        &self.ddc_track_rects
    }

    /// Begin dragging `slider` at initial clamped percentage `pct`.
    pub fn begin_slider_drag(&mut self, slider: ControlCenterSlider, pct: u8) {
        self.slider_override = Some(SliderOverride { slider, pct: pct.min(100), expires_at: None });
    }

    /// Update the active slider drag from pointer physical X coordinate.
    /// Clamps to `0..=100` against the slider's laid-out track rect (ignoring Y so
    /// vertical pointer drift keeps sliding smoothly). Returns `Some((slider, pct))`
    /// only when the percentage changed.
    pub fn update_slider_drag(&mut self, phys_x: f32) -> Option<(ControlCenterSlider, u8)> {
        let ov = self
            .slider_override
            .as_mut()
            .filter(|o| o.expires_at.is_none())?;
        let track_rect = match ov.slider {
            ControlCenterSlider::Volume => self.volume_track_rect?,
            ControlCenterSlider::Brightness => self.brightness_track_rect?,
            ControlCenterSlider::DdcBrightness(idx) => self.ddc_track_rects.get(idx)?.1,
        };
        let next_pct = slider_pct_for_x(track_rect, phys_x)?;
        if next_pct == ov.pct {
            return None;
        }
        ov.pct = next_pct;
        Some((ov.slider, next_pct))
    }

    /// End any active slider drag, transitioning its optimistic display into a
    /// `SLIDER_SETTLE_HOLD` hold until `now + SLIDER_SETTLE_HOLD` so the thumb does
    /// not snap back before PipeWire / D-Bus confirms the final value.
    /// Returns the final `(slider, pct)` if a drag was active.
    pub fn end_slider_drag(&mut self, now: Instant) -> Option<(ControlCenterSlider, u8)> {
        let ov = self
            .slider_override
            .as_mut()
            .filter(|o| o.expires_at.is_none())?;
        ov.expires_at = Some(now + SLIDER_SETTLE_HOLD);
        Some((ov.slider, ov.pct))
    }

    /// Hold an optimistic value for `slider` until `now + SLIDER_SETTLE_HOLD`
    /// (used by scroll-wheel brightness stepping so rapid detents accumulate cleanly).
    pub fn set_slider_optimistic(&mut self, slider: ControlCenterSlider, pct: u8, now: Instant) {
        self.slider_override = Some(SliderOverride {
            slider,
            pct: pct.min(100),
            expires_at: Some(now + SLIDER_SETTLE_HOLD),
        });
    }

    /// Clear any optimistic slider override if it matches `slider`.
    pub fn clear_slider_override(&mut self, slider: ControlCenterSlider) {
        if self.slider_override.is_some_and(|ov| ov.slider == slider) {
            self.slider_override = None;
        }
    }

    /// Expire any post-release/scroll settle hold that has reached its deadline
    /// (or already matches `actual_vol` / `actual_brightness` / `ddc`). Returns `true` if cleared.
    pub fn expire_slider_override(
        &mut self,
        now: Instant,
        actual_vol: u8,
        actual_brightness: u8,
        ddc: &DdcSnapshot,
    ) -> bool {
        if let Some(ov) = self.slider_override {
            if let Some(exp) = ov.expires_at {
                let confirmed = match ov.slider {
                    ControlCenterSlider::Volume => actual_vol == ov.pct,
                    ControlCenterSlider::Brightness => actual_brightness == ov.pct,
                    ControlCenterSlider::DdcBrightness(idx) => {
                        ddc.displays.get(idx).is_some_and(|d| d.percent == ov.pct)
                    }
                };
                if confirmed || now >= exp {
                    self.slider_override = None;
                    return true;
                }
            }
        }
        false
    }

    /// Deadline of any active post-release/scroll settle hold (for poll timeout), if any.
    pub fn slider_override_deadline(&self) -> Option<Instant> {
        self.slider_override.and_then(|o| o.expires_at)
    }

    /// Displayed brightness percentage (optimistic override if active for `Brightness`, else `actual`).
    pub fn displayed_brightness_pct(&self, actual: u8) -> u8 {
        match self.slider_override {
            Some(ov) if ov.slider == ControlCenterSlider::Brightness => ov.pct,
            _ => actual,
        }
    }

    /// Displayed DDC brightness percentage for `idx` (optimistic override if active, else `actual`).
    pub fn displayed_ddc_brightness_pct(&self, idx: usize, actual: u8) -> u8 {
        match self.slider_override {
            Some(ov) if ov.slider == ControlCenterSlider::DdcBrightness(idx) => ov.pct,
            _ => actual,
        }
    }

    /// Currently dragged slider, if any (`expires_at.is_none()`).
    pub fn dragging_slider(&self) -> Option<ControlCenterSlider> {
        self.slider_override
            .filter(|o| o.expires_at.is_none())
            .map(|o| o.slider)
    }

    /// Identify which slider track contains physical coordinates `(phys_x, phys_y)`, if any.
    pub fn slider_at(&self, phys_x: f32, phys_y: f32) -> Option<ControlCenterSlider> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        if id == HIT_VOLUME_SLIDER {
            Some(ControlCenterSlider::Volume)
        } else if id == HIT_BRIGHTNESS_SLIDER {
            Some(ControlCenterSlider::Brightness)
        } else if let Some(idx) = ddc_slider_index_from_hit(id, self.ddc_track_rects.len()) {
            Some(ControlCenterSlider::DdcBrightness(idx))
        } else {
            None
        }
    }
}

fn ddc_slider_index_from_hit(id: HitId, count: usize) -> Option<usize> {
    let limit = count.min(MAX_DDC_SLIDERS) as u64;
    if id.0 >= HIT_DDC_SLIDER_BASE && id.0 < HIT_DDC_SLIDER_BASE + limit {
        Some((id.0 - HIT_DDC_SLIDER_BASE) as usize)
    } else {
        None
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

fn icon_node(glyph: impl Into<String>, theme: &ThemeConfig, size_px: f32, color: Rgba) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.into(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold: false,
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

fn build_header_icon_pill(
    theme: &ThemeConfig,
    glyph: &str,
    active: bool,
    active_color: Rgba,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, icon_color) = if active {
        (active_color, active_color, theme.background)
    } else {
        (theme.surface, theme.accent, theme.text)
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
                width: Dimension::length(26.0 * s),
                height: Dimension::length(22.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![icon_node(glyph, theme, 12.0 * s, icon_color)]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_header(
    theme: &ThemeConfig,
    dbus: &DbusSnapshot,
    expanded: Option<ControlCenterDrawer>,
    recording_active: bool,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let dot = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(7.0 * s),
                height: Dimension::length(7.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            999.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let left = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(7.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            dot,
            text_node("Control Center", theme, 13.0 * s, true, theme.text),
        ]),
    };

    let right_text = if dbus.battery.is_present {
        format!("{:.0}% \u{f0e7}", dbus.battery.percentage.clamp(0.0, 100.0))
    } else {
        match theme.preset {
            ThemePreset::ClearNavy => "ClearNavy",
            ThemePreset::GraphiteIce => "GraphiteIce",
            ThemePreset::TokyoNight => "TokyoNight",
        }
        .to_string()
    };

    let inspect_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::InspectWindow);
    let inspect_pill = build_header_icon_pill(
        theme,
        "\u{f01a4}",
        false,
        theme.highlight,
        inspect_hit,
        s,
        border_w,
    );

    let mut right_children =
        vec![text_node(right_text, theme, 10.0 * s, false, theme.muted), inspect_pill];

    if !dbus.storage.drives.is_empty()
        || !dbus.storage.volumes.is_empty()
        || expanded == Some(ControlCenterDrawer::Drives)
    {
        let drives_hit = alloc_hit_id(
            next_hit_id,
            hit_actions,
            ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Drives),
        );
        right_children.push(build_header_icon_pill(
            theme,
            "\u{f287}",
            expanded == Some(ControlCenterDrawer::Drives),
            theme.highlight,
            drives_hit,
            s,
            border_w,
        ));
    }

    let camera_hit = alloc_hit_id(
        next_hit_id,
        hit_actions,
        ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Screenshot),
    );
    let camera_pill = build_header_icon_pill(
        theme,
        "\u{f0100}",
        expanded == Some(ControlCenterDrawer::Screenshot),
        theme.highlight,
        camera_hit,
        s,
        border_w,
    );
    right_children.push(camera_pill);

    let record_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleRecording);
    let record_pill = build_header_icon_pill(
        theme,
        "\u{f044a}",
        recording_active,
        theme.danger,
        record_hit,
        s,
        border_w,
    );
    right_children.push(record_pill);

    let right = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(7.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(right_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(22.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(2.0 * s),
                right: LengthPercentage::length(2.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![left, right]),
    }
}

fn build_screenshot_drawer(
    theme: &ThemeConfig,
    delay_secs: u8,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let mut delay_pills = Vec::with_capacity(5);
    delay_pills.push(text_node("Delay", theme, 9.5 * s, false, theme.muted));
    for secs in SCREENSHOT_DELAY_OPTIONS {
        let active = delay_secs == secs;
        let hit_id =
            alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::SetScreenshotDelay(secs));
        let (fill, border, text_color) = if active {
            (theme.highlight, theme.highlight, theme.background)
        } else {
            (theme.background, theme.accent, theme.secondary_text)
        };
        delay_pills.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::auto(),
                    height: Dimension::length(18.0 * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(6.0 * s),
                    right: LengthPercentage::length(6.0 * s),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                border: uniform_padding(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border)),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![text_node(
                format!("{secs}s"),
                theme,
                9.0 * s,
                active,
                text_color,
            )]),
        });
    }

    let delay_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(4.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(delay_pills),
    };

    let top_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(22.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("SCREENSHOT", theme, 9.5 * s, true, theme.muted),
            delay_row,
        ]),
    };

    let mode_buttons = [
        ("\u{f0e51}  Full", ScreenshotMode::Full),
        ("\u{f0489}  Zone", ScreenshotMode::Zone),
        ("\u{f05af}  Window", ScreenshotMode::Window),
    ]
    .into_iter()
    .map(|(label, mode)| {
        let hit_id = alloc_hit_id(
            next_hit_id,
            hit_actions,
            ControlCenterAction::TakeScreenshot { mode, delay_secs },
        );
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
                    height: Dimension::length(40.0 * s),
                },
                border: uniform_padding(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                with_alpha(theme.background, 160),
                8.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![text_node(
                label,
                theme,
                10.5 * s,
                true,
                theme.text,
            )]),
        }
    })
    .collect();

    let modes_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(mode_buttons),
    };

    drawer_card(theme, vec![top_row, modes_row], s, border_w)
}

fn build_tile_icon_box(
    icon: &str,
    theme: &ThemeConfig,
    size_px: f32,
    color: Rgba,
    s: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(22.0 * s),
                height: Dimension::auto(),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![icon_node(icon, theme, size_px, color)]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_split_bento_tile(
    theme: &ThemeConfig,
    icon: &str,
    title: &str,
    subtitle: String,
    active: bool,
    available: bool,
    drawer_open: bool,
    toggle_hit: Option<HitId>,
    drawer_hit: Option<HitId>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, icon_color, title_color, sub_color, chevron_color, divider_color) =
        if active && available {
            (
                theme.highlight,
                theme.highlight,
                theme.background,
                theme.background,
                with_alpha(theme.background, 215),
                theme.background,
                with_alpha(theme.background, 60),
            )
        } else {
            (
                theme.surface,
                if drawer_open { theme.highlight } else { theme.accent },
                if available { theme.text } else { theme.muted },
                if available { theme.text } else { theme.muted },
                theme.muted,
                theme.secondary_text,
                theme.accent,
            )
        };

    let labels = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(1.5 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 11.5 * s, true, title_color),
            text_node(subtitle, theme, 9.5 * s, false, sub_color),
        ]),
    };

    let left_part = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            padding: taffy::Rect {
                left: LengthPercentage::length(11.0 * s),
                right: LengthPercentage::length(6.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(10.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: toggle_hit,
        content: UiContent::Container(vec![
            build_tile_icon_box(icon, theme, 16.0 * s, icon_color, s),
            labels,
        ]),
    };

    let mut children = vec![left_part];
    if let Some(d_hit) = drawer_hit {
        let divider = UiNode {
            style: Style {
                size: Size {
                    width: Dimension::length(1.0 * s),
                    height: Dimension::length(28.0 * s),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                divider_color,
                0.0,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        };

        let chevron_bg = if drawer_open {
            let tint = if active {
                with_alpha(theme.background, 28)
            } else {
                with_alpha(theme.highlight, 32)
            };
            UiBackground::RoundedRect(rounded_style(tint, 0.0, 0.0, Rgba::new(0, 0, 0, 0)))
        } else {
            UiBackground::None
        };

        let right_part = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(28.0 * s),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: chevron_bg,
            hit_id: Some(d_hit),
            content: UiContent::Container(vec![text_node(
                "›",
                theme,
                14.0 * s,
                true,
                chevron_color,
            )]),
        };

        children.push(divider);
        children.push(right_part);
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(54.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 12.0 * s, border_w, border)),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_full_bento_tile(
    theme: &ThemeConfig,
    icon: &str,
    title: &str,
    subtitle: String,
    active: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, icon_color, title_color, sub_color) = if active {
        (
            Rgba::new(theme.highlight.r, theme.highlight.g, theme.highlight.b, 46),
            theme.highlight,
            theme.highlight,
            theme.highlight,
            theme.text,
        )
    } else {
        (theme.surface, theme.accent, theme.secondary_text, theme.text, theme.muted)
    };

    let labels = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(1.5 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 11.5 * s, true, title_color),
            text_node(subtitle, theme, 9.5 * s, false, sub_color),
        ]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(54.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(11.0 * s),
                right: LengthPercentage::length(11.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(10.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 12.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            build_tile_icon_box(icon, theme, 16.0 * s, icon_color, s),
            labels,
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_bento_tiles_grid(
    theme: &ThemeConfig,
    tema: &TemaState,
    dbus: &DbusSnapshot,
    expanded: Option<ControlCenterDrawer>,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let wifi = &dbus.wifi;
    let wifi_sub = if !wifi.available {
        "Unavailable".to_string()
    } else if wifi.hardware_blocked {
        "HW Off".to_string()
    } else if !wifi.enabled {
        "Off".to_string()
    } else if let Some(stage) = wifi.connecting_stage {
        stage.label().to_string()
    } else if let Some(ssid) = wifi.active_ssid.as_deref() {
        sanitize_and_truncate(ssid, 14)
    } else {
        "On".to_string()
    };
    let (wifi_toggle_hit, wifi_drawer_hit) = if !wifi.available {
        (None, None)
    } else if wifi.hardware_blocked {
        (
            None,
            Some(alloc_hit_id(
                next_hit_id,
                hit_actions,
                ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Wifi),
            )),
        )
    } else {
        (
            Some(alloc_hit_id(
                next_hit_id,
                hit_actions,
                ControlCenterAction::ToggleWifi(!wifi.enabled),
            )),
            Some(alloc_hit_id(
                next_hit_id,
                hit_actions,
                ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Wifi),
            )),
        )
    };
    let wifi_tile = build_split_bento_tile(
        theme,
        "\u{f1eb}",
        "Wi-Fi",
        wifi_sub,
        wifi.enabled && !wifi.hardware_blocked,
        wifi.available,
        expanded == Some(ControlCenterDrawer::Wifi),
        wifi_toggle_hit,
        wifi_drawer_hit,
        s,
        border_w,
    );

    let bt = &dbus.bluetooth;
    let connected_bt_name = bt.devices.iter().find(|d| d.connected).map(|d| {
        let raw = if d.name.is_empty() { d.address.as_str() } else { d.name.as_str() };
        sanitize_and_truncate(raw, 14)
    });
    let bt_sub = if !bt.available {
        "Unavailable".to_string()
    } else if !bt.powered {
        "Off".to_string()
    } else if let Some(name) = connected_bt_name {
        name
    } else {
        "On".to_string()
    };
    let (bt_toggle_hit, bt_drawer_hit) = if bt.available {
        (
            Some(alloc_hit_id(
                next_hit_id,
                hit_actions,
                ControlCenterAction::ToggleBluetooth(!bt.powered),
            )),
            Some(alloc_hit_id(
                next_hit_id,
                hit_actions,
                ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Bluetooth),
            )),
        )
    } else {
        (None, None)
    };
    let bt_tile = build_split_bento_tile(
        theme,
        "\u{f293}",
        "Bluetooth",
        bt_sub,
        bt.powered,
        bt.available,
        expanded == Some(ControlCenterDrawer::Bluetooth),
        bt_toggle_hit,
        bt_drawer_hit,
        s,
        border_w,
    );

    let nl = tema.night_light;
    let nl_sub = if nl.enabled { format!("On · {}K", nl.temperature) } else { "Off".to_string() };
    let nl_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleNightLight);
    let nl_tile = build_full_bento_tile(
        theme,
        "\u{f186}",
        "Night Light",
        nl_sub,
        nl.enabled,
        nl_hit,
        s,
        border_w,
    );

    let dnd = dbus.notifications.dnd;
    let dnd_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleDnd);
    let dnd_tile = build_full_bento_tile(
        theme,
        "\u{f1f6}",
        "Do Not Disturb",
        if dnd { "Silenced" } else { "Off" }.to_string(),
        dnd,
        dnd_hit,
        s,
        border_w,
    );

    let row1 = UiNode {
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
        content: UiContent::Container(vec![wifi_tile, bt_tile]),
    };

    let row2 = UiNode {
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
        content: UiContent::Container(vec![nl_tile, dnd_tile]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![row1, row2]),
    }
}

fn build_small_action_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    danger: bool,
    hit_id: Option<HitId>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let enabled = hit_id.is_some();
    let (fill, border, text_color) = if !enabled {
        (theme.background, theme.accent, theme.muted)
    } else if danger {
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
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(18.0 * s),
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
        hit_id,
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            9.0 * s,
            enabled && (active || danger),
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
    hit_id: Option<HitId>,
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
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 7.0 * s, border_w, border)),
        hit_id,
        content: UiContent::Container(children),
    }
}

fn drawer_card(theme: &ThemeConfig, children: Vec<UiNode>, s: f32, border_w: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(7.0 * s),
                bottom: LengthPercentage::length(7.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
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

fn build_drawer_header(
    theme: &ThemeConfig,
    title: &str,
    action_label: &str,
    action_active: bool,
    action_hit: Option<HitId>,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(18.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 9.5 * s, true, theme.muted),
            build_small_action_button(
                theme,
                action_label,
                action_active,
                false,
                action_hit,
                s,
                border_w,
            ),
        ]),
    }
}

fn build_wifi_drawer(
    theme: &ThemeConfig,
    wifi: &WifiState,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let spinner_glyph = SPINNER_FRAMES[spinner_frame as usize % SPINNER_FRAMES.len()];
    let can_scan = wifi.enabled && !wifi.hardware_blocked;
    let scan_label = if can_scan && wifi.scanning {
        format!("{spinner_glyph} Scan")
    } else {
        "Scan".to_string()
    };
    let scan_hit =
        can_scan.then(|| alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ScanWifi));
    let mut children = vec![build_drawer_header(
        theme,
        "WI-FI NETWORKS",
        &scan_label,
        can_scan && wifi.scanning,
        scan_hit,
        s,
        border_w,
    )];

    if let Some(err) = wifi.last_error.as_deref() {
        children.push(UiNode {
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
                sanitize_and_truncate(err, 42),
                theme,
                9.0 * s,
                false,
                theme.danger,
            )]),
        });
    }

    if wifi.hardware_blocked {
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(22.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "Wi-Fi disabled by hardware switch",
                theme,
                9.5 * s,
                false,
                theme.muted,
            )]),
        });
    } else if !wifi.enabled {
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(22.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "Wi-Fi is turned off",
                theme,
                9.5 * s,
                false,
                theme.muted,
            )]),
        });
    } else if wifi.access_points.is_empty() {
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(22.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No networks found",
                theme,
                9.5 * s,
                false,
                theme.muted,
            )]),
        });
    } else {
        for ap in wifi.access_points.iter().take(MAX_WIFI_APS) {
            let is_connecting_this = wifi.connecting_ssid.as_deref() == Some(ap.ssid.as_str());
            let action = if is_connecting_this {
                ControlCenterAction::CancelWifiConnect
            } else if ap.active {
                ControlCenterAction::DisconnectWifi
            } else if ap.saved || !ap.secured {
                ControlCenterAction::ConnectWifi(ap.ssid.clone())
            } else {
                ControlCenterAction::OpenWifiSettings
            };
            let hit_id = Some(alloc_hit_id(next_hit_id, hit_actions, action));
            let prefix = if is_connecting_this {
                format!("{spinner_glyph} ")
            } else if ap.active {
                "● ".to_string()
            } else {
                "○ ".to_string()
            };
            let left = format!("{prefix}{}", sanitize_and_truncate(&ap.ssid, 22));
            let right = if is_connecting_this {
                let stage = wifi
                    .connecting_stage
                    .unwrap_or(WifiConnectionStage::Connecting);
                stage.label().to_string()
            } else if ap.secured {
                format!("{}% [*]", ap.strength)
            } else {
                format!("{}%", ap.strength)
            };
            children.push(build_list_row(
                theme,
                left,
                Some(right),
                ap.active || is_connecting_this,
                hit_id,
                22.0 * s,
                s,
                border_w,
            ));
        }
    }

    drawer_card(theme, children, s, border_w)
}

fn build_bluetooth_drawer(
    theme: &ThemeConfig,
    bt: &BluetoothState,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let spinner_glyph = SPINNER_FRAMES[spinner_frame as usize % SPINNER_FRAMES.len()];
    let can_scan = bt.powered && !(bt.discovering && !bt.discovery_owned);
    let scan_label = if bt.powered && bt.discovering {
        format!("{spinner_glyph} Stop")
    } else {
        "Scan".to_string()
    };
    let scan_hit = can_scan
        .then(|| alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleBtDiscovery));
    let mut children = vec![build_drawer_header(
        theme,
        "BLUETOOTH DEVICES",
        &scan_label,
        bt.powered && bt.discovering,
        scan_hit,
        s,
        border_w,
    )];

    if let Some(err) = bt.last_error.as_deref().filter(|e| !e.is_empty()) {
        children.push(UiNode {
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
                sanitize_and_truncate(err, 42),
                theme,
                9.0 * s,
                false,
                theme.danger,
            )]),
        });
    }

    if !bt.powered {
        let off_msg = if bt.power_state.is_blocked() {
            "Bluetooth blocked (rfkill)"
        } else {
            "Bluetooth is turned off"
        };
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(22.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                off_msg,
                theme,
                9.5 * s,
                false,
                theme.muted,
            )]),
        });
    } else {
        let visible_devices: Vec<&BluetoothDevice> = bt
            .devices
            .iter()
            .filter(|d| d.paired || d.connected)
            .take(MAX_BT_DEVICES)
            .collect();
        if visible_devices.is_empty() {
            children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(22.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![text_node(
                    "No paired devices",
                    theme,
                    9.5 * s,
                    false,
                    theme.muted,
                )]),
            });
        } else {
            for dev in visible_devices {
                let busy_op = bt
                    .busy_device
                    .as_ref()
                    .and_then(|(path, op)| (path == &dev.object_path).then_some(*op));
                let hit_id = if matches!(
                    busy_op,
                    Some(BluetoothBusyOp::Connecting | BluetoothBusyOp::Pairing)
                ) {
                    Some(alloc_hit_id(
                        next_hit_id,
                        hit_actions,
                        ControlCenterAction::CancelBluetoothOp(dev.object_path.clone()),
                    ))
                } else if bt.busy_device.is_some() {
                    None
                } else {
                    let action = if dev.connected {
                        ControlCenterAction::DisconnectBluetooth(dev.object_path.clone())
                    } else {
                        ControlCenterAction::ConnectBluetooth(dev.object_path.clone())
                    };
                    Some(alloc_hit_id(next_hit_id, hit_actions, action))
                };
                let prefix = if busy_op.is_some() {
                    format!("{spinner_glyph} ")
                } else if dev.connected {
                    "● ".to_string()
                } else {
                    "○ ".to_string()
                };
                let display =
                    if dev.name.is_empty() { dev.address.as_str() } else { dev.name.as_str() };
                let left = format!("{prefix}{}", sanitize_and_truncate(display, 22));
                let right = if let Some(op) = busy_op {
                    if matches!(op, BluetoothBusyOp::Connecting | BluetoothBusyOp::Pairing) {
                        format!("{} Cancel", op.label())
                    } else {
                        op.label().to_string()
                    }
                } else if dev.connected {
                    if let Some(pct) = dev.battery_pct {
                        format!("Connected · {pct}%")
                    } else {
                        "Connected".to_string()
                    }
                } else {
                    "Paired".to_string()
                };
                children.push(build_list_row(
                    theme,
                    left,
                    Some(right),
                    dev.connected || busy_op.is_some(),
                    hit_id,
                    22.0 * s,
                    s,
                    border_w,
                ));
            }
        }
    }

    drawer_card(theme, children, s, border_w)
}

fn visible_drive_volumes<'a>(
    dbus: &'a DbusSnapshot,
    drive_path: &'a str,
) -> impl Iterator<Item = &'a RemovableVolume> {
    dbus.storage.volumes.iter().filter(move |v| {
        v.drive_path == drive_path && !(v.kind == VolumeKind::Encrypted && !v.locked)
    })
}

fn build_drives_drawer(
    theme: &ThemeConfig,
    dbus: &DbusSnapshot,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let refresh_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::RefreshDrives);
    let mut children = vec![build_drawer_header(
        theme,
        "REMOVABLE DRIVES",
        "Refresh",
        false,
        Some(refresh_hit),
        s,
        border_w,
    )];

    if dbus.storage.drives.is_empty() {
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(22.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No removable drives",
                theme,
                9.5 * s,
                false,
                theme.muted,
            )]),
        });
        return drawer_card(theme, children, s, border_w);
    }

    let mut rendered_rows = 0usize;
    for drive in &dbus.storage.drives {
        if rendered_rows >= 6 {
            break;
        }
        rendered_rows += 1;

        let drive_name = drive.display_name();
        let eject_hit = alloc_hit_id(
            next_hit_id,
            hit_actions,
            ControlCenterAction::EjectDrive(drive.object_path.clone()),
        );
        let eject_btn =
            build_small_action_button(theme, "Eject", false, false, Some(eject_hit), s, border_w);

        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::SPACE_BETWEEN,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(24.0 * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(2.0 * s),
                    right: LengthPercentage::length(2.0 * s),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(sanitize_and_truncate(&drive_name, 24), theme, 9.5 * s, true, theme.text),
                eject_btn,
            ]),
        });

        for vol in visible_drive_volumes(dbus, &drive.object_path) {
            if rendered_rows >= 6 {
                break;
            }
            rendered_rows += 1;

            let label = sanitize_and_truncate(
                &format!(
                    "{} ({})",
                    vol.display_label(Some(&drive_name)),
                    format_capacity_bytes(vol.size_bytes)
                ),
                24,
            );

            let mut action_nodes = Vec::new();
            if vol.kind == VolumeKind::Encrypted && vol.locked {
                let unlock_hit = alloc_hit_id(
                    next_hit_id,
                    hit_actions,
                    ControlCenterAction::UnlockDriveVolume(vol.object_path.clone()),
                );
                action_nodes.push(build_small_action_button(
                    theme,
                    "Unlock",
                    false,
                    false,
                    Some(unlock_hit),
                    s,
                    border_w,
                ));
            } else if let Some(mp) = vol.mount_points.first() {
                let open_hit = alloc_hit_id(
                    next_hit_id,
                    hit_actions,
                    ControlCenterAction::OpenDriveMount(mp.clone()),
                );
                let term_hit = alloc_hit_id(
                    next_hit_id,
                    hit_actions,
                    ControlCenterAction::OpenDriveTerminal(mp.clone()),
                );
                action_nodes.push(build_small_action_button(
                    theme,
                    "Open",
                    false,
                    false,
                    Some(open_hit),
                    s,
                    border_w,
                ));
                action_nodes.push(build_small_action_button(
                    theme,
                    "Term",
                    false,
                    false,
                    Some(term_hit),
                    s,
                    border_w,
                ));
            } else if vol.kind == VolumeKind::Filesystem {
                let mount_hit = alloc_hit_id(
                    next_hit_id,
                    hit_actions,
                    ControlCenterAction::MountDriveVolume(vol.object_path.clone()),
                );
                action_nodes.push(build_small_action_button(
                    theme,
                    "Mount",
                    false,
                    false,
                    Some(mount_hit),
                    s,
                    border_w,
                ));
            }

            let actions_row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_shrink: 0.0,
                    gap: Size {
                        width: LengthPercentage::length(4.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(action_nodes),
            };

            children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::SPACE_BETWEEN,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(28.0 * s),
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
                background: UiBackground::RoundedRect(rounded_style(
                    with_alpha(theme.background, 160),
                    7.0 * s,
                    border_w,
                    theme.accent,
                )),
                hit_id: None,
                content: UiContent::Container(vec![
                    text_node(label, theme, 9.5 * s, false, theme.secondary_text),
                    actions_row,
                ]),
            });
        }
    }

    drawer_card(theme, children, s, border_w)
}

fn build_pill_slider(
    theme: &ThemeConfig,
    hit_id: HitId,
    pct: u8,
    fill_color: Rgba,
    icon: &str,
    s: f32,
    border_w: f32,
) -> UiNode {
    let clamped = (pct.min(100) as f32) / 100.0;
    let track_h = 26.0 * s;
    let thumb_d = 18.0 * s;
    let icon_inside_fill = pct >= 16;

    let thumb_node = UiNode {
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
            with_alpha(theme.background, 90),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let fill_bg = if pct == 0 {
        UiBackground::None
    } else {
        UiBackground::RoundedRect(rounded_style(fill_color, 13.0 * s, 0.0, Rgba::new(0, 0, 0, 0)))
    };

    let mut fill_children = Vec::with_capacity(2);
    if icon_inside_fill {
        fill_children.push(icon_node(icon, theme, 12.0 * s, theme.background));
    }
    fill_children.push(thumb_node);

    let fill_node = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: if icon_inside_fill {
                JustifyContent::SPACE_BETWEEN
            } else {
                JustifyContent::FLEX_END
            },
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(clamped),
                height: Dimension::percent(1.0),
            },
            min_size: Size {
                width: LengthPercentageAuto::length(24.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(if icon_inside_fill { 9.0 * s } else { 3.0 * s }),
                right: LengthPercentage::length(3.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: fill_bg,
        hit_id: None,
        content: UiContent::Container(fill_children),
    };

    let mut children = vec![fill_node];
    if !icon_inside_fill {
        children.push(UiNode {
            style: Style {
                margin: taffy::Rect {
                    left: LengthPercentageAuto::length(6.0 * s),
                    right: LengthPercentageAuto::ZERO,
                    top: LengthPercentageAuto::ZERO,
                    bottom: LengthPercentageAuto::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Icon(TextSpec {
                text: icon.to_string(),
                font_family: theme.font.clone(),
                font_size_px: 12.0 * s,
                bold: false,
                color: theme.text,
            }),
        });
    }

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
            13.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_audio_device_group(
    theme: &ThemeConfig,
    label: &str,
    devices: &[AudioDevice],
    max_items: usize,
    active_name: Option<&str>,
    make_action: impl Fn(&str) -> ControlCenterAction,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let mut rows = Vec::with_capacity(1 + devices.len().min(max_items));
    rows.push(UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(14.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(label, theme, 9.0 * s, true, theme.muted)]),
    });

    for dev in devices.iter().take(max_items) {
        let is_active = active_name == Some(dev.name.as_str());
        let hit_id = alloc_hit_id(next_hit_id, hit_actions, make_action(&dev.name));
        let display =
            if dev.description.is_empty() { dev.name.as_str() } else { dev.description.as_str() };
        let prefix = if is_active { "● " } else { "○ " };
        let title = format!("{prefix}{}", sanitize_and_truncate(display, 32));
        rows.push(build_list_row(
            theme,
            title,
            None,
            is_active,
            Some(hit_id),
            22.0 * s,
            s,
            border_w,
        ));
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
        content: UiContent::Container(rows),
    }
}

fn build_audio_picker(
    theme: &ThemeConfig,
    audio: &AudioState,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let default_sink = audio.default_sink();
    let active_sink = default_sink.map(|d| d.name.as_str());
    let active_source = audio
        .default_source_name
        .as_deref()
        .filter(|name| audio.sources.iter().any(|src| src.name == *name))
        .or_else(|| audio.sources.first().map(|src| src.name.as_str()));

    let mut groups = Vec::new();
    if !audio.sinks.is_empty() {
        groups.push(build_audio_device_group(
            theme,
            "Output",
            &audio.sinks,
            MAX_AUDIO_SINKS,
            active_sink,
            |name| ControlCenterAction::SelectSink(name.to_string()),
            next_hit_id,
            hit_actions,
            s,
            border_w,
        ));
    }
    if !audio.sources.is_empty() {
        groups.push(build_audio_device_group(
            theme,
            "Input",
            &audio.sources,
            MAX_AUDIO_SOURCES,
            active_source,
            |name| ControlCenterAction::SelectSource(name.to_string()),
            next_hit_id,
            hit_actions,
            s,
            border_w,
        ));
    }
    if groups.is_empty() {
        groups.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(18.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "No audio devices",
                theme,
                9.5 * s,
                false,
                theme.muted,
            )]),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(groups),
    }
}

fn push_brightness_slider_nodes(
    children: &mut Vec<UiNode>,
    theme: &ThemeConfig,
    hit_id: HitId,
    label: &str,
    pct: u8,
    s: f32,
    border_w: f32,
) {
    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(18.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(sanitize_and_truncate(label, 28), theme, 11.0 * s, true, theme.text),
            text_node(format!("{pct}%"), theme, 10.0 * s, false, theme.secondary_text),
        ]),
    };
    let slider = build_pill_slider(theme, hit_id, pct, theme.success, "\u{f00e0}", s, border_w);
    children.push(header);
    children.push(slider);
}

#[allow(clippy::too_many_arguments)]
fn build_sliders_card(
    theme: &ThemeConfig,
    audio: &AudioState,
    dbus: &DbusSnapshot,
    ddc: &DdcSnapshot,
    audio_expanded: bool,
    slider_override: Option<(ControlCenterSlider, u8)>,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let default_sink = audio.default_sink();
    let vol_pct = match slider_override {
        Some((ControlCenterSlider::Volume, pct)) => pct,
        _ => default_sink.map(|d| d.volume_pct).unwrap_or(0),
    };
    let muted = default_sink.map(|d| d.muted).unwrap_or(false);

    let mute_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ToggleMute);
    let devices_hit = alloc_hit_id(
        next_hit_id,
        hit_actions,
        ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Audio),
    );

    let mute_btn = build_small_action_button(
        theme,
        if muted { "Muted" } else { "Mute" },
        false,
        muted,
        Some(mute_hit),
        s,
        border_w,
    );
    let devices_btn = build_small_action_button(
        theme,
        "Devices ›",
        audio_expanded,
        false,
        Some(devices_hit),
        s,
        border_w,
    );

    let sound_right = UiNode {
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
        content: UiContent::Container(vec![
            mute_btn,
            text_node(
                format!("{vol_pct}%"),
                theme,
                10.0 * s,
                false,
                if muted { theme.danger } else { theme.secondary_text },
            ),
            devices_btn,
        ]),
    };

    let sound_header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(20.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Sound", theme, 11.0 * s, true, theme.text),
            sound_right,
        ]),
    };

    let sound_fill = if muted { theme.muted } else { theme.highlight };
    let sound_icon = if muted { "\u{f0581}" } else { "\u{f028}" };
    let sound_slider =
        build_pill_slider(theme, HIT_VOLUME_SLIDER, vol_pct, sound_fill, sound_icon, s, border_w);

    let mut children = vec![sound_header, sound_slider];

    if audio_expanded {
        children.push(build_audio_picker(theme, audio, next_hit_id, hit_actions, s, border_w));
    }

    if dbus.brightness.device.is_some() {
        let pct = match slider_override {
            Some((ControlCenterSlider::Brightness, pct)) => pct,
            _ => dbus.brightness.percent(),
        };
        push_brightness_slider_nodes(
            &mut children,
            theme,
            HIT_BRIGHTNESS_SLIDER,
            "Display",
            pct,
            s,
            border_w,
        );
    }

    for (i, display) in ddc.displays.iter().take(MAX_DDC_SLIDERS).enumerate() {
        let pct = match slider_override {
            Some((ControlCenterSlider::DdcBrightness(idx), pct)) if idx == i => pct,
            _ => display.percent.min(100),
        };
        let label = if display.label.trim().is_empty() {
            display.connector.as_str()
        } else {
            display.label.as_str()
        };
        push_brightness_slider_nodes(
            &mut children,
            theme,
            HitId(HIT_DDC_SLIDER_BASE + i as u64),
            label,
            pct,
            s,
            border_w,
        );
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(9.0 * s),
                bottom: LengthPercentage::length(9.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(6.0 * s),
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

fn build_notifications_section(
    theme: &ThemeConfig,
    history: &[Notification],
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    if history.is_empty() {
        return UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(22.0 * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(4.0 * s),
                    right: LengthPercentage::length(4.0 * s),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                "\u{f009a} No unread notifications",
                theme,
                10.0 * s,
                false,
                theme.muted,
            )]),
        };
    }

    let clear_hit = alloc_hit_id(next_hit_id, hit_actions, ControlCenterAction::ClearNotifications);
    let clear_btn =
        build_small_action_button(theme, "Clear", false, false, Some(clear_hit), s, border_w);

    let header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(18.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(
                format!("NOTIFICATIONS ({})", history.len()),
                theme,
                9.5 * s,
                true,
                theme.muted,
            ),
            clear_btn,
        ]),
    };

    let mut children = Vec::with_capacity(1 + MAX_NOTIFICATION_HISTORY);
    children.push(header);

    for notif in history.iter().take(MAX_NOTIFICATION_HISTORY) {
        let dot_color = match notif.urgency {
            Urgency::Critical => theme.danger,
            Urgency::Normal => theme.highlight,
            Urgency::Low => theme.muted,
        };
        let headline =
            if !notif.summary.is_empty() { notif.summary.as_str() } else { notif.body.as_str() };
        let line = if notif.app_name.is_empty() {
            sanitize_and_truncate(headline, 40)
        } else {
            format!(
                "{}: {}",
                sanitize_and_truncate(&notif.app_name, 11),
                sanitize_and_truncate(headline, 26)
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
                box_sizing: BoxSizing::BorderBox,
                gap: Size {
                    width: LengthPercentage::length(7.0 * s),
                    height: LengthPercentage::ZERO,
                },
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(26.0 * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(8.0 * s),
                    right: LengthPercentage::length(8.0 * s),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                with_alpha(theme.background, 140),
                7.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                dot,
                text_node(line, theme, 9.5 * s, false, theme.secondary_text),
            ]),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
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

fn svg_icon_node(svg: &'static [u8], size_px: f32, color: Rgba) -> UiNode {
    UiNode {
        style: Style { flex_shrink: 0.0, ..Default::default() },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::SvgIcon { svg, size_px, color },
    }
}

const SVG_POWER_SETTINGS: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.604.852.997 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>"##;

const SVG_POWER_DISPLAY_OFF: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M17 17H4a2 2 0 0 1-2-2V5c0-1.1.9-2 2-2h1"/><path d="M22 15V5a2 2 0 0 0-2-2H9"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/><line x1="2" y1="2" x2="22" y2="22"/></svg>"##;

const SVG_POWER_LOCK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="11" width="18" height="11" rx="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/></svg>"##;

const SVG_POWER_SUSPEND: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg>"##;

const SVG_POWER_REBOOT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36L21 8"/><polyline points="21 3 21 8 16 8"/></svg>"##;

const SVG_POWER_OFF: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M18.36 6.64a9 9 0 1 1-12.73 0"/><line x1="12" y1="2" x2="12" y2="12"/></svg>"##;

fn build_power_button(
    theme: &ThemeConfig,
    svg: &'static [u8],
    label: &str,
    action: ControlCenterAction,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, ControlCenterAction>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let is_poweroff = action == ControlCenterAction::Power(PowerAction::PowerOff);
    let hit_id = alloc_hit_id(next_hit_id, hit_actions, action);
    let (fill, border, icon_color, label_color) = if is_poweroff {
        (with_alpha(theme.danger, 35), theme.danger, theme.danger, theme.danger)
    } else {
        (theme.surface, theme.accent, theme.text, theme.muted)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(44.0 * s),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 10.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            svg_icon_node(svg, 15.0 * s, icon_color),
            text_node(label, theme, 9.5 * s, false, label_color),
        ]),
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
        (SVG_POWER_SETTINGS, "Settings", ControlCenterAction::OpenSettings),
        (SVG_POWER_DISPLAY_OFF, "Screen", ControlCenterAction::PowerOffDisplays),
        (SVG_POWER_LOCK, "Lock", ControlCenterAction::Power(PowerAction::Lock)),
        (SVG_POWER_SUSPEND, "Sleep", ControlCenterAction::Power(PowerAction::Suspend)),
        (SVG_POWER_REBOOT, "Reboot", ControlCenterAction::Power(PowerAction::Reboot)),
        (SVG_POWER_OFF, "Power", ControlCenterAction::Power(PowerAction::PowerOff)),
    ]
    .into_iter()
    .map(|(svg, label, action)| {
        build_power_button(theme, svg, label, action, next_hit_id, hit_actions, s, border_w)
    })
    .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            margin: taffy::Rect {
                left: LengthPercentageAuto::ZERO,
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::auto(),
                bottom: LengthPercentageAuto::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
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
        crate::{
            battery::BatteryState, ddc::DdcDisplay, network::WifiAccessPoint,
            notifications::NotificationState, storage::RemovableDrive, system::BrightnessState,
            ui::layout::DrawOp,
        },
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

    fn assert_all_ops_in_bounds(view: &ControlCenterView, phys_w: f32, phys_h: f32) {
        for op in &view.last_layout().draw_ops {
            match op {
                DrawOp::RoundedRect { rect, .. } => {
                    assert!(rect.x >= -0.5 && rect.y >= -0.5, "negative rect: {rect:?}");
                    assert!(rect.x + rect.width <= phys_w + 0.5, "width overflow: {rect:?}");
                    assert!(
                        rect.y + rect.height <= phys_h + 0.5,
                        "height overflow ({phys_h}): {rect:?}"
                    );
                }
                DrawOp::Text { x, y, shaped, .. } => {
                    assert!(*x >= -0.5 && *y >= -0.5, "negative text pos: ({x}, {y})");
                    assert!(
                        *y + shaped.height <= phys_h + 1.0,
                        "text height overflow ({phys_h}): y={y} h={}",
                        shaped.height
                    );
                }
                DrawOp::Gradient { rect, .. } | DrawOp::SvgIcon { rect, .. } => {
                    assert!(rect.x + rect.width <= phys_w + 0.5);
                    assert!(rect.y + rect.height <= phys_h + 0.5);
                }
            }
        }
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
                    ..Default::default()
                },
                AudioDevice {
                    id: 11,
                    name: "sink-hdmi".to_string(),
                    description: "HDMI Audio".to_string(),
                    is_sink: true,
                    volume_pct: 80,
                    muted: false,
                    channels: 2,
                    ..Default::default()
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
                    ..Default::default()
                },
                AudioDevice {
                    id: 21,
                    name: "src-usb".to_string(),
                    description: "USB Headset Mic".to_string(),
                    is_sink: false,
                    volume_pct: 90,
                    muted: false,
                    channels: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn sample_dbus(with_brightness: bool, with_notifications: bool) -> DbusSnapshot {
        let mut notifications = NotificationState::default();
        if with_notifications {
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
        }

        DbusSnapshot {
            battery: BatteryState { is_present: true, percentage: 86.0, ..Default::default() },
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
            wifi: WifiState {
                available: true,
                enabled: true,
                device_path: Some("/org/freedesktop/NetworkManager/Devices/1".to_string()),
                active_ssid: Some("OfficeNet".to_string()),
                saved_ssids: Vec::new(),
                access_points: vec![
                    WifiAccessPoint {
                        ssid: "OfficeNet".to_string(),
                        strength: 92,
                        secured: true,
                        active: true,
                        saved: false,
                        ..Default::default()
                    },
                    WifiAccessPoint {
                        ssid: "Home5G".to_string(),
                        strength: 78,
                        secured: true,
                        active: false,
                        saved: false,
                        ..Default::default()
                    },
                    WifiAccessPoint {
                        ssid: "GuestOpen".to_string(),
                        strength: 55,
                        secured: false,
                        active: false,
                        saved: false,
                        ..Default::default()
                    },
                    WifiAccessPoint {
                        ssid: "OverflowNet".to_string(),
                        strength: 20,
                        secured: true,
                        active: false,
                        saved: false,
                        ..Default::default()
                    },
                ],
                last_error: None,
                ..Default::default()
            },
            bluetooth: BluetoothState {
                available: true,
                powered: true,
                discovering: false,
                adapter_path: Some("/org/bluez/hci0".to_string()),
                devices: vec![
                    BluetoothDevice {
                        object_path: "/org/bluez/hci0/dev_11_22".to_string(),
                        address: "11:22:33:44:55:66".to_string(),
                        name: "WH-1000XM5".to_string(),
                        icon: None,
                        paired: true,
                        trusted: false,
                        connected: true,
                        battery_pct: None,
                        ..Default::default()
                    },
                    BluetoothDevice {
                        object_path: "/org/bluez/hci0/dev_AA_BB".to_string(),
                        address: "AA:BB:CC:DD:EE:FF".to_string(),
                        name: "Keychron K2".to_string(),
                        icon: None,
                        paired: true,
                        trusted: false,
                        connected: false,
                        battery_pct: None,
                        ..Default::default()
                    },
                    BluetoothDevice {
                        object_path: "/org/bluez/hci0/dev_CC_DD".to_string(),
                        address: "CC:DD:EE:FF:00:11".to_string(),
                        name: "MX Master".to_string(),
                        icon: None,
                        paired: true,
                        trusted: false,
                        connected: false,
                        battery_pct: None,
                        ..Default::default()
                    },
                    BluetoothDevice {
                        object_path: "/org/bluez/hci0/dev_99_00".to_string(),
                        address: "99:00:11:22:33:44".to_string(),
                        name: "Unpaired Beacon".to_string(),
                        icon: None,
                        paired: false,
                        trusted: false,
                        connected: false,
                        battery_pct: None,
                        ..Default::default()
                    },
                ],
                last_error: None,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn control_center_view_layouts_bento_tiles_sliders_and_drawers() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let dbus = sample_dbus(true, true);
        let tema = TemaState {
            night_light: NightLightInfo { enabled: true, temperature: 3400, brightness: 1.0 },
            ..Default::default()
        };

        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        assert_eq!(CC_LOGICAL_W, 368);
        assert_eq!(CC_LOGICAL_H, 380);
        assert_eq!(view.expanded_drawer(), None);

        let ddc = DdcSnapshot::default();
        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, phys_h);

        // Thick 26px pill slider tracks extracted with positive widths.
        let vol_rect = view.volume_track_rect().expect("volume track rect");
        let bri_rect = view.brightness_track_rect().expect("brightness track rect");
        assert!(vol_rect.width > 100.0 && (vol_rect.height - 26.0).abs() <= 0.5);
        assert!(bri_rect.width > 100.0 && (bri_rect.height - 26.0).abs() <= 0.5);

        // Hit-test volume slider across filled and unfilled areas (thumb & icon have hit_id: None).
        let vol_cy = vol_rect.y + vol_rect.height * 0.5;
        assert_eq!(view.hit_test(vol_rect.x, vol_cy), Some(ControlCenterAction::SetVolumePct(0)));
        assert_eq!(
            view.hit_test(vol_rect.x + vol_rect.width * 0.25, vol_cy),
            Some(ControlCenterAction::SetVolumePct(25))
        );
        assert_eq!(
            view.hit_test(vol_rect.x + vol_rect.width * 0.6, vol_cy),
            Some(ControlCenterAction::SetVolumePct(60))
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

        // Collapsed state hits split tiles, toggles, mute, drawer toggles, clear, and power bar.
        let expected_collapsed = [
            ControlCenterAction::ToggleWifi(false),
            ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Wifi),
            ControlCenterAction::ToggleBluetooth(false),
            ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Bluetooth),
            ControlCenterAction::ToggleNightLight,
            ControlCenterAction::ToggleDnd,
            ControlCenterAction::ToggleMute,
            ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Audio),
            ControlCenterAction::ClearNotifications,
            ControlCenterAction::OpenSettings,
            ControlCenterAction::PowerOffDisplays,
            ControlCenterAction::Power(PowerAction::Lock),
            ControlCenterAction::Power(PowerAction::Suspend),
            ControlCenterAction::Power(PowerAction::Reboot),
            ControlCenterAction::Power(PowerAction::PowerOff),
        ];
        for action in expected_collapsed {
            let (cx, cy) = hit_center_for(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }
        // Drawer-only actions are hidden while collapsed.
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            ControlCenterAction::ScanWifi
                | ControlCenterAction::ToggleBtDiscovery
                | ControlCenterAction::SelectSink(_)
                | ControlCenterAction::SelectSource(_)
        )));

        // Outside surface returns None.
        assert_eq!(view.hit_test(phys_w + 10.0, 10.0), None);

        // All 6 embedded power footer SVGs decode cleanly via resvg.
        for svg in [
            SVG_POWER_SETTINGS,
            SVG_POWER_DISPLAY_OFF,
            SVG_POWER_LOCK,
            SVG_POWER_SUSPEND,
            SVG_POWER_REBOOT,
            SVG_POWER_OFF,
        ] {
            let decoded = crate::icons::decode_svg_bytes(svg, 24)
                .expect("embedded power footer SVG must decode cleanly");
            assert_eq!((decoded.width, decoded.height), (24, 24));
            assert!(decoded.rgba.iter().skip(3).step_by(4).any(|&a| a > 0));
        }

        // When brightness.device is None, brightness slider is omitted.
        let no_bri_dbus = sample_dbus(false, false);
        let compact_h = view.preferred_height(&AudioState::default(), &no_bri_dbus, &ddc) as f32;
        view.layout(
            &config,
            &AudioState::default(),
            &no_bri_dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            compact_h,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, compact_h);
        assert!(view.brightness_track_rect().is_none());
        assert!(view.volume_track_rect().is_some());
        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ClearNotifications));
    }

    #[test]
    fn control_center_drawer_toggling_and_preferred_height() {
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
            ..Default::default()
        });
        audio.sources.push(AudioDevice {
            id: 22,
            name: "src-cam".to_string(),
            description: "Webcam Mic".to_string(),
            is_sink: false,
            volume_pct: 80,
            muted: false,
            channels: 1,
            ..Default::default()
        });

        let mut dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;

        // Compact base height (brightness present, no notifications, collapsed).
        let base_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(base_h, 302 + 56 + 24);
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            base_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, base_h as f32);

        // Expand Wi-Fi drawer.
        view.toggle_drawer(ControlCenterDrawer::Wifi);
        assert_eq!(view.expanded_drawer(), Some(ControlCenterDrawer::Wifi));
        let wifi_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(wifi_h, base_h + 44 + 28 * 3);
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            wifi_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, wifi_h as f32);

        for action in [
            ControlCenterAction::ScanWifi,
            ControlCenterAction::DisconnectWifi,
            ControlCenterAction::OpenWifiSettings,
            ControlCenterAction::ConnectWifi("GuestOpen".to_string()),
        ] {
            let (cx, cy) = hit_center_for(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }
        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ConnectWifi("OverflowNet".to_string())));

        // Switch directly to Bluetooth drawer.
        view.toggle_drawer(ControlCenterDrawer::Bluetooth);
        assert_eq!(view.expanded_drawer(), Some(ControlCenterDrawer::Bluetooth));
        let bt_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(bt_h, base_h + 44 + 28 * 3);
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            bt_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, bt_h as f32);

        for action in [
            ControlCenterAction::ToggleBtDiscovery,
            ControlCenterAction::DisconnectBluetooth("/org/bluez/hci0/dev_11_22".to_string()),
            ControlCenterAction::ConnectBluetooth("/org/bluez/hci0/dev_AA_BB".to_string()),
            ControlCenterAction::ConnectBluetooth("/org/bluez/hci0/dev_CC_DD".to_string()),
        ] {
            let (cx, cy) = hit_center_for(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }
        assert!(!view.hit_actions.values().any(|a| {
            *a == ControlCenterAction::ConnectBluetooth("/org/bluez/hci0/dev_99_00".to_string())
        }));

        // Switch to Audio drawer (3 sinks, 2 sources capped).
        view.toggle_drawer(ControlCenterDrawer::Audio);
        assert_eq!(view.expanded_drawer(), Some(ControlCenterDrawer::Audio));
        let audio_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(audio_h, base_h + 24 + (18 + 26 * 3) + (18 + 26 * 2));
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            audio_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, audio_h as f32);

        for action in [
            ControlCenterAction::SelectSink("sink-analog".to_string()),
            ControlCenterAction::SelectSink("sink-hdmi".to_string()),
            ControlCenterAction::SelectSink("sink-dp".to_string()),
            ControlCenterAction::SelectSource("src-mic".to_string()),
            ControlCenterAction::SelectSource("src-usb".to_string()),
        ] {
            let (cx, cy) = hit_center_for(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }
        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::SelectSource("src-cam".to_string())));

        // Empty audio drawer uses minimum 48px and fits cleanly.
        let empty_audio_h = view.preferred_height(&AudioState::default(), &dbus, &ddc);
        assert_eq!(empty_audio_h, base_h + 48);
        view.layout(
            &config,
            &AudioState::default(),
            &dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            empty_audio_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, empty_audio_h as f32);

        // Toggle same drawer again closes it.
        view.toggle_drawer(ControlCenterDrawer::Audio);
        assert_eq!(view.expanded_drawer(), None);
        assert_eq!(view.preferred_height(&audio, &dbus, &ddc), base_h);

        // Unavailable Wi-Fi and Bluetooth omit chevron/toggle actions and drawer height.
        dbus.wifi.available = false;
        dbus.bluetooth.available = false;
        view.toggle_drawer(ControlCenterDrawer::Wifi);
        assert_eq!(view.preferred_height(&audio, &dbus, &ddc), base_h);
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            base_h as f32,
            1.0,
            &mut text,
        );
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            ControlCenterAction::ToggleWifi(_)
                | ControlCenterAction::ScanWifi
                | ControlCenterAction::ToggleBluetooth(_)
                | ControlCenterAction::ToggleBtDiscovery
                | ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Wifi)
                | ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Bluetooth)
        )));

        // Non-empty notifications + expanded drawer still fits inside preferred_height <= 720.
        let full_dbus = sample_dbus(true, true);
        view.toggle_drawer(ControlCenterDrawer::Audio);
        let max_h = view.preferred_height(&audio, &full_dbus, &ddc);
        assert!(max_h <= 720);
        view.layout(
            &config,
            &audio,
            &full_dbus,
            &ddc,
            &TemaState::default(),
            phys_w,
            max_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, max_h as f32);
    }

    #[test]
    fn control_center_motion_float_open_close_transforms_sliders_and_settles() {
        let mut config = ShellConfig::default();
        let audio = sample_audio();
        let dbus = sample_dbus(true, true);
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;

        // Default constructed view renders settled at 1.0.
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        let settled_vol = view.volume_track_rect().expect("settled vol rect");
        let settled_bri = view.brightness_track_rect().expect("settled bri rect");

        // Smooth open animation starts at 0.0 and scales/slides/fades slider rects.
        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.has_active_animations());

        config.bar.position = BarPosition::Bottom;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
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
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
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

    #[test]
    fn control_center_screenshot_header_button_and_drawer_delay_and_modes() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;

        assert_eq!(view.screenshot_delay(), 0);
        let collapsed_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(collapsed_h, 302 + 56 + 24);

        // Header inspect pill and camera pill are present while collapsed and add 0 px height.
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &tema,
            phys_w,
            collapsed_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, collapsed_h as f32);
        let (inspect_x, inspect_y) = hit_center_for(&view, &ControlCenterAction::InspectWindow);
        assert_eq!(view.hit_test(inspect_x, inspect_y), Some(ControlCenterAction::InspectWindow));
        let (cam_x, cam_y) = hit_center_for(
            &view,
            &ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Screenshot),
        );
        assert!(inspect_x < cam_x, "inspect pill should sit before camera pill");
        assert_eq!(
            view.hit_test(cam_x, cam_y),
            Some(ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Screenshot))
        );
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            ControlCenterAction::SetScreenshotDelay(_) | ControlCenterAction::TakeScreenshot { .. }
        )));

        // Expanding Screenshot drawer increases preferred_height by 92 px.
        view.toggle_drawer(ControlCenterDrawer::Screenshot);
        assert_eq!(view.expanded_drawer(), Some(ControlCenterDrawer::Screenshot));
        let expanded_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(expanded_h, collapsed_h + 92);

        view.set_screenshot_delay(5);
        assert_eq!(view.screenshot_delay(), 5);

        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, expanded_h as f32, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, expanded_h as f32);

        for secs in SCREENSHOT_DELAY_OPTIONS {
            let act = ControlCenterAction::SetScreenshotDelay(secs);
            let (cx, cy) = hit_center_for(&view, &act);
            assert_eq!(view.hit_test(cx, cy), Some(act));
        }

        for mode in [ScreenshotMode::Full, ScreenshotMode::Zone, ScreenshotMode::Window] {
            let act = ControlCenterAction::TakeScreenshot { mode, delay_secs: 5 };
            let (cx, cy) = hit_center_for(&view, &act);
            assert_eq!(view.hit_test(cx, cy), Some(act));
        }

        // Verify HiDPI layout fits cleanly in bounds too.
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &tema,
            phys_w * 2.0,
            (expanded_h * 2) as f32,
            2.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w * 2.0, (expanded_h * 2) as f32);
    }

    #[test]
    fn control_center_record_button_emits_toggle_recording() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let dbus = sample_dbus(true, false);
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;
        let ddc = DdcSnapshot::default();
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;

        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, phys_h);

        let (cam_x, _) = hit_center_for(
            &view,
            &ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Screenshot),
        );
        let (rec_x, rec_y) = hit_center_for(&view, &ControlCenterAction::ToggleRecording);
        assert!(cam_x < rec_x, "record pill should sit next to camera pill");
        assert_eq!(view.hit_test(rec_x, rec_y), Some(ControlCenterAction::ToggleRecording));

        let rec_rect = view
            .last_layout
            .hit_rects
            .iter()
            .find(|hr| view.hit_actions.get(&hr.id) == Some(&ControlCenterAction::ToggleRecording))
            .expect("record hit rect")
            .rect;
        let idle_fill = view
            .last_layout
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style }
                    if (rect.x - rec_rect.x).abs() < 0.5
                        && (rect.y - rec_rect.y).abs() < 0.5
                        && (rect.width - rec_rect.width).abs() < 0.5 =>
                {
                    Some(style.fill)
                }
                _ => None,
            })
            .expect("record pill rounded rect");
        assert_eq!(idle_fill, config.theme.surface);

        // Setting recording_active invalidates layout cache and highlights the pill in theme.danger.
        let recomputes_before = view.layout_recompute_count;
        view.set_recording_active(true);
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, recomputes_before + 1);
        assert_all_ops_in_bounds(&view, phys_w, phys_h);

        let active_fill = view
            .last_layout
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style }
                    if (rect.x - rec_rect.x).abs() < 0.5
                        && (rect.y - rec_rect.y).abs() < 0.5
                        && (rect.width - rec_rect.width).abs() < 0.5 =>
                {
                    Some(style.fill)
                }
                _ => None,
            })
            .expect("active record pill rounded rect");
        assert_eq!(active_fill, config.theme.danger);
    }

    fn collect_node_texts(node: &UiNode, out: &mut Vec<String>) {
        match &node.content {
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
            UiContent::SvgIcon { .. } => {}
            UiContent::Container(children) => {
                for child in children {
                    collect_node_texts(child, out);
                }
            }
        }
    }

    fn sliders_card_texts(
        view: &ControlCenterView,
        config: &ShellConfig,
        audio: &AudioState,
        dbus: &DbusSnapshot,
        ddc: &DdcSnapshot,
    ) -> Vec<String> {
        let mut next_hit_id = FIRST_BUTTON_HIT_ID;
        let mut hit_actions = HashMap::new();
        let node = build_sliders_card(
            &config.theme,
            audio,
            dbus,
            ddc,
            false,
            view.slider_override.map(|o| (o.slider, o.pct)),
            &mut next_hit_id,
            &mut hit_actions,
            1.0,
            1.0,
        );
        let mut texts = Vec::new();
        collect_node_texts(&node, &mut texts);
        texts
    }

    fn rounded_rects(view: &ControlCenterView) -> Vec<(f32, f32, f32, f32)> {
        view.last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { rect, .. } => Some((rect.x, rect.y, rect.width, rect.height)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn slider_drag_clamps_deduplicates_and_overrides_rendered_value() {
        let config = ShellConfig::default();
        let mut audio = sample_audio();
        audio.sinks[0].volume_pct = 50;
        let dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        assert_eq!(dbus.brightness.percent(), 40);
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();

        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);

        let vol_rect = view.volume_track_rect().expect("volume track rect");
        let bri_rect = view.brightness_track_rect().expect("brightness track rect");

        // slider_at identifies Volume, Brightness, and None outside tracks.
        assert_eq!(
            view.slider_at(vol_rect.x + vol_rect.width * 0.5, vol_rect.y + vol_rect.height * 0.5),
            Some(ControlCenterSlider::Volume)
        );
        assert_eq!(
            view.slider_at(bri_rect.x + bri_rect.width * 0.5, bri_rect.y + bri_rect.height * 0.5),
            Some(ControlCenterSlider::Brightness)
        );
        assert_eq!(view.slider_at(phys_w + 10.0, 10.0), None);
        assert_eq!(view.slider_at(2.0, 2.0), None);

        // Dragging clamps to 0..=100, deduplicates identical percentages, and ignores Y drift.
        view.begin_slider_drag(ControlCenterSlider::Volume, 50);
        assert_eq!(view.dragging_slider(), Some(ControlCenterSlider::Volume));
        assert_eq!(view.slider_override_deadline(), None);
        assert_eq!(view.update_slider_drag(vol_rect.x + vol_rect.width * 0.5), None);
        assert_eq!(
            view.update_slider_drag(vol_rect.x - 100.0),
            Some((ControlCenterSlider::Volume, 0))
        );
        assert_eq!(
            view.update_slider_drag(vol_rect.x + vol_rect.width + 100.0),
            Some((ControlCenterSlider::Volume, 100))
        );
        assert_eq!(
            view.update_slider_drag(vol_rect.x + vol_rect.width * 0.5),
            Some((ControlCenterSlider::Volume, 50))
        );
        assert_eq!(
            view.update_slider_drag(vol_rect.x + vol_rect.width * 0.73),
            Some((ControlCenterSlider::Volume, 73))
        );

        // Re-running layout while dragging at 73 renders "73%" even though AudioState is 50%.
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        let texts = sliders_card_texts(&view, &config, &audio, &dbus, &ddc);
        assert!(texts.iter().any(|t| t == "73%"), "expected 73% in {texts:?}");
        assert!(!texts.iter().any(|t| t == "50%"), "unexpected 50% in {texts:?}");

        let mut ref_audio_73 = audio.clone();
        ref_audio_73.sinks[0].volume_pct = 73;
        let mut ref_view_73 = ControlCenterView::new();
        ref_view_73.layout(
            &config,
            &ref_audio_73,
            &dbus,
            &ddc,
            &tema,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        assert_eq!(rounded_rects(&view), rounded_rects(&ref_view_73));

        // Ending drag enters SLIDER_SETTLE_HOLD without snapping back before deadline.
        let t0 = Instant::now();
        assert_eq!(view.end_slider_drag(t0), Some((ControlCenterSlider::Volume, 73)));
        assert_eq!(view.dragging_slider(), None);
        assert_eq!(view.slider_override_deadline(), Some(t0 + SLIDER_SETTLE_HOLD));
        assert!(!view.expire_slider_override(t0 + Duration::from_millis(50), 50, 40, &ddc));

        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        let hold_texts = sliders_card_texts(&view, &config, &audio, &dbus, &ddc);
        assert!(hold_texts.iter().any(|t| t == "73%"), "expected 73% hold in {hold_texts:?}");
        assert_eq!(rounded_rects(&view), rounded_rects(&ref_view_73));

        // Deadline expiry reverts rendered value to 50%.
        assert!(view.expire_slider_override(t0 + SLIDER_SETTLE_HOLD, 50, 40, &ddc));
        assert_eq!(view.slider_override_deadline(), None);
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        let reverted_texts = sliders_card_texts(&view, &config, &audio, &dbus, &ddc);
        assert!(reverted_texts.iter().any(|t| t == "50%"), "expected 50% in {reverted_texts:?}");

        // Early confirmation clears override as soon as actual matches override pct.
        view.begin_slider_drag(ControlCenterSlider::Volume, 73);
        assert_eq!(view.end_slider_drag(t0), Some((ControlCenterSlider::Volume, 73)));
        assert!(view.expire_slider_override(t0 + Duration::from_millis(10), 73, 40, &ddc));
        assert_eq!(view.slider_override_deadline(), None);

        // clear_slider_override only clears matching slider.
        view.set_slider_optimistic(ControlCenterSlider::Volume, 65, t0);
        view.clear_slider_override(ControlCenterSlider::Brightness);
        assert_eq!(view.slider_override_deadline(), Some(t0 + SLIDER_SETTLE_HOLD));
        view.clear_slider_override(ControlCenterSlider::Volume);
        assert_eq!(view.slider_override_deadline(), None);

        // Optimistic Brightness override updates displayed_brightness_pct and renders "45%".
        view.set_slider_optimistic(ControlCenterSlider::Brightness, 45, t0);
        assert_eq!(view.displayed_brightness_pct(40), 45);
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        let bri_texts = sliders_card_texts(&view, &config, &audio, &dbus, &ddc);
        assert!(bri_texts.iter().any(|t| t == "45%"), "expected 45% in {bri_texts:?}");
        assert!(!bri_texts.iter().any(|t| t == "40%"), "unexpected 40% in {bri_texts:?}");

        let mut ref_dbus_45 = sample_dbus(true, false);
        ref_dbus_45.brightness.current = 450;
        let mut ref_view_45 = ControlCenterView::new();
        ref_view_45.layout(
            &config,
            &audio,
            &ref_dbus_45,
            &ddc,
            &tema,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        assert_eq!(rounded_rects(&view), rounded_rects(&ref_view_45));
    }

    #[test]
    fn control_center_reuses_cached_base_layout_across_open_animation_frames() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;

        let t0 = Instant::now();
        view.set_open(true, AnimationStyle::Smooth, t0);
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 1);
        assert!(view.volume_track_rect().is_some());

        for offset_ms in [45_u64, 90, 180] {
            assert!(view.step_animations(t0 + Duration::from_millis(offset_ms)));
            view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
            assert_eq!(view.layout_recompute_count, 1);
            assert!(view.volume_track_rect().is_some());
        }

        view.toggle_drawer(ControlCenterDrawer::Wifi);
        let expanded_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, expanded_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 2);
        assert!(view.volume_track_rect().is_some());
    }

    fn sample_drive(
        object_path: &str,
        vendor: &str,
        model: &str,
        size_bytes: u64,
    ) -> RemovableDrive {
        RemovableDrive {
            object_path: object_path.to_string(),
            vendor: vendor.to_string(),
            model: model.to_string(),
            connection_bus: "usb".to_string(),
            removable: true,
            media_removable: true,
            ejectable: true,
            can_power_off: true,
            optical: false,
            size_bytes,
        }
    }

    fn sample_volume(
        object_path: &str,
        drive_path: &str,
        label: &str,
        size_bytes: u64,
        kind: VolumeKind,
        mount_points: Vec<&str>,
        locked: bool,
    ) -> RemovableVolume {
        RemovableVolume {
            object_path: object_path.to_string(),
            drive_path: drive_path.to_string(),
            crypto_backing_path: None,
            cleartext_path: None,
            device_path: "/dev/sdb1".to_string(),
            label: label.to_string(),
            uuid: "1234-5678".to_string(),
            fs_type: if kind == VolumeKind::Encrypted { "crypto_LUKS" } else { "ext4" }.to_string(),
            size_bytes,
            kind,
            mount_points: mount_points.into_iter().map(str::to_string).collect(),
            locked,
        }
    }

    #[test]
    fn control_center_drives_drawer_lists_volumes_and_hit_tests_open_term_mount_and_eject() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let phys_w = CC_LOGICAL_W as f32;

        // With no drives attached, header Drives pill is omitted and empty drawer shows hint.
        let empty_dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        let mut view = ControlCenterView::new();
        let base_h = view.preferred_height(&audio, &empty_dbus, &ddc);
        view.layout(
            &config,
            &audio,
            &empty_dbus,
            &ddc,
            &tema,
            phys_w,
            base_h as f32,
            1.0,
            &mut text,
        );
        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Drives)));

        view.set_expanded(Some(ControlCenterDrawer::Drives));
        assert_eq!(view.expanded_drawer(), Some(ControlCenterDrawer::Drives));
        let empty_drawer_h = view.preferred_height(&audio, &empty_dbus, &ddc);
        assert_eq!(empty_drawer_h, base_h + 44 + 34);
        view.layout(
            &config,
            &audio,
            &empty_dbus,
            &ddc,
            &tema,
            phys_w,
            empty_drawer_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, empty_drawer_h as f32);
        let (refresh_x, refresh_y) = hit_center_for(&view, &ControlCenterAction::RefreshDrives);
        assert_eq!(view.hit_test(refresh_x, refresh_y), Some(ControlCenterAction::RefreshDrives));
        let (hdr_x, hdr_y) =
            hit_center_for(&view, &ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Drives));
        assert_eq!(
            view.hit_test(hdr_x, hdr_y),
            Some(ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Drives))
        );

        // Populate drives with mounted, unmounted, locked-LUKS, and unlocked-LUKS-backing volumes.
        let mut dbus = sample_dbus(true, false);
        let drive_path = "/org/freedesktop/UDisks2/drives/SanDisk_Ultra";
        let drive2_path = "/org/freedesktop/UDisks2/drives/Backup_SSD";
        dbus.storage.drives = vec![
            sample_drive(drive_path, "SanDisk", "Ultra", 16_000_000_000),
            sample_drive(drive2_path, "Samsung", "T7", 500_000_000_000),
        ];
        dbus.storage.volumes = vec![
            sample_volume(
                "/org/freedesktop/UDisks2/block_devices/sdb1",
                drive_path,
                "TRAVEL",
                8_000_000_000,
                VolumeKind::Filesystem,
                vec!["/run/media/user/TRAVEL"],
                false,
            ),
            sample_volume(
                "/org/freedesktop/UDisks2/block_devices/sdb2",
                drive_path,
                "DATA",
                4_000_000_000,
                VolumeKind::Filesystem,
                vec![],
                false,
            ),
            sample_volume(
                "/org/freedesktop/UDisks2/block_devices/sdb3",
                drive_path,
                "SECRET",
                4_000_000_000,
                VolumeKind::Encrypted,
                vec![],
                true,
            ),
            // Unlocked LUKS backing container must be hidden by visible_drive_volumes.
            sample_volume(
                "/org/freedesktop/UDisks2/block_devices/sdc1",
                drive2_path,
                "LUKS_BACKING",
                500_000_000_000,
                VolumeKind::Encrypted,
                vec![],
                false,
            ),
        ];

        // 2 drives + 3 visible volumes (sdc1 skipped) = 5 rows.
        view.set_expanded(None);
        assert_eq!(view.preferred_height(&audio, &dbus, &ddc), base_h);
        view.set_expanded(Some(ControlCenterDrawer::Drives));
        let expanded_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(expanded_h, base_h + 44 + 34 * 5);

        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, expanded_h as f32, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, expanded_h as f32);

        for expected in [
            ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Drives),
            ControlCenterAction::RefreshDrives,
            ControlCenterAction::EjectDrive(drive_path.to_string()),
            ControlCenterAction::EjectDrive(drive2_path.to_string()),
            ControlCenterAction::OpenDriveMount("/run/media/user/TRAVEL".to_string()),
            ControlCenterAction::OpenDriveTerminal("/run/media/user/TRAVEL".to_string()),
            ControlCenterAction::MountDriveVolume(
                "/org/freedesktop/UDisks2/block_devices/sdb2".to_string(),
            ),
            ControlCenterAction::UnlockDriveVolume(
                "/org/freedesktop/UDisks2/block_devices/sdb3".to_string(),
            ),
        ] {
            let (cx, cy) = hit_center_for(&view, &expected);
            assert_eq!(view.hit_test(cx, cy), Some(expected));
        }

        // Verify the locked volume has no Mount action, and unlocked backing sdc1 emits neither Mount nor Unlock.
        assert!(!view.hit_actions.values().any(|a| {
            *a == ControlCenterAction::MountDriveVolume(
                "/org/freedesktop/UDisks2/block_devices/sdb3".to_string(),
            ) || *a
                == ControlCenterAction::MountDriveVolume(
                    "/org/freedesktop/UDisks2/block_devices/sdc1".to_string(),
                )
                || *a
                    == ControlCenterAction::UnlockDriveVolume(
                        "/org/freedesktop/UDisks2/block_devices/sdc1".to_string(),
                    )
        }));
        let mut drawer_texts = Vec::new();
        let mut dummy_hit_id = FIRST_BUTTON_HIT_ID;
        let mut dummy_hits = HashMap::new();
        let drawer_node =
            build_drives_drawer(&config.theme, &dbus, &mut dummy_hit_id, &mut dummy_hits, 1.0, 1.0);
        collect_node_texts(&drawer_node, &mut drawer_texts);
        assert!(drawer_texts.iter().any(|t| t == "Unlock"), "expected Unlock in {drawer_texts:?}");
        assert!(
            !drawer_texts.iter().any(|t| t.contains("LUKS_BACKING")),
            "unlocked LUKS backing volume should be hidden: {drawer_texts:?}"
        );

        // Verify 6-row cap and HiDPI layout bounds when >6 rows are present.
        for idx in 0..4 {
            dbus.storage.volumes.push(sample_volume(
                &format!("/org/freedesktop/UDisks2/block_devices/sdc{}", idx + 2),
                drive2_path,
                &format!("PART{}", idx + 2),
                100_000_000_000,
                VolumeKind::Filesystem,
                vec![],
                false,
            ));
        }
        let capped_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(capped_h, base_h + 44 + 34 * 6);
        view.layout(
            &config,
            &audio,
            &dbus,
            &ddc,
            &tema,
            phys_w * 2.0,
            (capped_h * 2) as f32,
            2.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w * 2.0, (capped_h * 2) as f32);
    }

    #[test]
    fn ddc_external_brightness_sliders_render_and_emit_actions() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let no_bri_dbus = sample_dbus(false, false);
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;

        let mut ddc = DdcSnapshot {
            displays: vec![
                DdcDisplay {
                    connector: "DP-1".to_string(),
                    label: "DELL U2723QE".to_string(),
                    i2c_bus: 4,
                    current: 40,
                    max_value: 100,
                    percent: 40,
                },
                DdcDisplay {
                    connector: "HDMI-A-1".to_string(),
                    label: "LG UltraFine".to_string(),
                    i2c_bus: 5,
                    current: 75,
                    max_value: 100,
                    percent: 75,
                },
            ],
            permission_denied: false,
            permission_hint: None,
        };

        let base_no_ddc = view.preferred_height(&audio, &no_bri_dbus, &DdcSnapshot::default());
        let ddc_h = view.preferred_height(&audio, &no_bri_dbus, &ddc);
        assert_eq!(ddc_h, base_no_ddc + 56 * 2);

        view.layout(
            &config,
            &audio,
            &no_bri_dbus,
            &ddc,
            &tema,
            phys_w,
            ddc_h as f32,
            1.0,
            &mut text,
        );
        assert_all_ops_in_bounds(&view, phys_w, ddc_h as f32);
        assert!(view.brightness_track_rect().is_none());
        assert_eq!(view.ddc_track_rects().len(), 2);
        assert_eq!(view.ddc_track_rects()[0].0, "DP-1");
        assert_eq!(view.ddc_track_rects()[1].0, "HDMI-A-1");

        let dp1_rect = view.ddc_track_rects()[0].1;
        let hdmi_rect = view.ddc_track_rects()[1].1;
        assert_eq!(
            view.slider_at(dp1_rect.x + dp1_rect.width * 0.5, dp1_rect.y + dp1_rect.height * 0.5),
            Some(ControlCenterSlider::DdcBrightness(0))
        );
        assert_eq!(
            view.slider_at(
                hdmi_rect.x + hdmi_rect.width * 0.5,
                hdmi_rect.y + hdmi_rect.height * 0.5
            ),
            Some(ControlCenterSlider::DdcBrightness(1))
        );
        assert_eq!(
            view.hit_test(dp1_rect.x + dp1_rect.width * 0.25, dp1_rect.y + dp1_rect.height * 0.5),
            Some(ControlCenterAction::SetDdcBrightnessPct {
                connector: "DP-1".to_string(),
                percent: 25,
            })
        );
        assert_eq!(
            view.hit_test(
                hdmi_rect.x + hdmi_rect.width * 0.75,
                hdmi_rect.y + hdmi_rect.height * 0.5
            ),
            Some(ControlCenterAction::SetDdcBrightnessPct {
                connector: "HDMI-A-1".to_string(),
                percent: 75,
            })
        );

        let texts = sliders_card_texts(&view, &config, &audio, &no_bri_dbus, &ddc);
        assert!(texts.iter().any(|t| t == "DELL U2723QE"), "missing DELL label in {texts:?}");
        assert!(texts.iter().any(|t| t == "LG UltraFine"), "missing LG label in {texts:?}");
        assert!(texts.iter().any(|t| t == "40%"));
        assert!(texts.iter().any(|t| t == "75%"));

        // Dragging DP-1 overrides its displayed percentage and settles/confirms via expire_slider_override.
        view.begin_slider_drag(ControlCenterSlider::DdcBrightness(0), 40);
        assert_eq!(
            view.update_slider_drag(dp1_rect.x + dp1_rect.width * 0.8),
            Some((ControlCenterSlider::DdcBrightness(0), 80))
        );
        assert_eq!(view.displayed_ddc_brightness_pct(0, 40), 80);
        view.layout(
            &config,
            &audio,
            &no_bri_dbus,
            &ddc,
            &tema,
            phys_w,
            ddc_h as f32,
            1.0,
            &mut text,
        );
        let drag_texts = sliders_card_texts(&view, &config, &audio, &no_bri_dbus, &ddc);
        assert!(drag_texts.iter().any(|t| t == "80%"), "expected 80% in {drag_texts:?}");

        let t0 = Instant::now();
        assert_eq!(view.end_slider_drag(t0), Some((ControlCenterSlider::DdcBrightness(0), 80)));
        assert!(!view.expire_slider_override(t0 + Duration::from_millis(50), 60, 0, &ddc));
        ddc.displays[0].percent = 80;
        assert!(view.expire_slider_override(t0 + Duration::from_millis(50), 60, 0, &ddc));
        assert_eq!(view.displayed_ddc_brightness_pct(0, 80), 80);

        // Unified internal + external displays both render, and >6 DDC displays cap at 6 sliders.
        let bri_dbus = sample_dbus(true, false);
        let many_ddc = DdcSnapshot {
            displays: (0..7)
                .map(|i| DdcDisplay {
                    connector: format!("DP-{i}"),
                    label: format!("Ext-{i}"),
                    i2c_bus: i as u32,
                    current: 50,
                    max_value: 100,
                    percent: 50,
                })
                .collect(),
            permission_denied: false,
            permission_hint: None,
        };
        let capped_h = view.preferred_height(&audio, &bri_dbus, &many_ddc);
        assert_eq!(capped_h, (302 + 56 + 56 * 6 + 24).min(720));
        view.layout(
            &config,
            &audio,
            &bri_dbus,
            &many_ddc,
            &tema,
            phys_w,
            capped_h as f32,
            1.0,
            &mut text,
        );
        assert!(view.brightness_track_rect().is_some());
        assert_eq!(view.ddc_track_rects().len(), 6);
        assert_all_ops_in_bounds(&view, phys_w, capped_h as f32);
    }

    #[test]
    fn control_center_has_active_progress_and_idle_cache_stability() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        let phys_w = CC_LOGICAL_W as f32;

        // Collapsed view never reports active progress, even when scanning/busy.
        dbus.wifi.scanning = true;
        dbus.bluetooth.discovering = true;
        assert!(!view.has_active_progress(&dbus));

        // Idle layout does not bust cache when spinner_frame changes.
        dbus.wifi.scanning = false;
        dbus.bluetooth.discovering = false;
        view.set_expanded(Some(ControlCenterDrawer::Wifi));
        assert!(!view.has_active_progress(&dbus));
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 1);
        view.set_spinner_frame(3);
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 1);

        // Active Wi-Fi scanning or connecting enables progress and updates layout per frame.
        dbus.wifi.scanning = true;
        assert!(view.has_active_progress(&dbus));
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_eq!(view.layout_recompute_count, 2);

        dbus.wifi.scanning = false;
        dbus.wifi.connecting_ssid = Some("Home5G".to_string());
        assert!(view.has_active_progress(&dbus));

        // Switching to Bluetooth drawer checks bt.discovering / bt.busy_device.
        view.set_expanded(Some(ControlCenterDrawer::Bluetooth));
        assert!(!view.has_active_progress(&dbus));
        dbus.bluetooth.discovering = true;
        assert!(view.has_active_progress(&dbus));
        dbus.bluetooth.discovering = false;
        dbus.bluetooth.busy_device =
            Some(("/org/bluez/hci0/dev_AA_BB".to_string(), BluetoothBusyOp::Connecting));
        assert!(view.has_active_progress(&dbus));

        // Closing Control Center disables active progress immediately.
        view.set_open(false, AnimationStyle::Smooth, Instant::now());
        assert!(!view.has_active_progress(&dbus));
    }

    #[test]
    fn control_center_wifi_drawer_renders_spinner_stage_and_disables_competing_hits() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut dbus = sample_dbus(true, false);
        dbus.wifi.scanning = true;
        dbus.wifi.connecting_ssid = Some("Home5G".to_string());
        dbus.wifi.connecting_stage = Some(WifiConnectionStage::Authenticating);
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        view.set_expanded(Some(ControlCenterDrawer::Wifi));
        view.set_spinner_frame(2);

        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, phys_h);

        let mut hit_id = FIRST_BUTTON_HIT_ID;
        let mut hits = HashMap::new();
        let drawer =
            build_wifi_drawer(&config.theme, &dbus.wifi, 2, &mut hit_id, &mut hits, 1.0, 1.0);
        let mut texts = Vec::new();
        collect_node_texts(&drawer, &mut texts);

        let glyph = SPINNER_FRAMES[2];
        assert!(
            texts.iter().any(|t| t == &format!("{glyph} Scan")),
            "expected animated Scan header in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == &format!("{glyph} Home5G")),
            "expected spinner prefix on connecting SSID in {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Authenticating…"), "expected stage label in {texts:?}");

        // Connecting AP emits CancelWifiConnect while GuestOpen keeps ConnectWifi.
        let (cancel_x, cancel_y) = hit_center_for(&view, &ControlCenterAction::CancelWifiConnect);
        assert_eq!(view.hit_test(cancel_x, cancel_y), Some(ControlCenterAction::CancelWifiConnect));
        let guest_action = ControlCenterAction::ConnectWifi("GuestOpen".to_string());
        let (guest_x, guest_y) = hit_center_for(&view, &guest_action);
        assert_eq!(view.hit_test(guest_x, guest_y), Some(guest_action));
        // Active connected AP keeps DisconnectWifi, and Scan remains clickable.
        let (dc_x, dc_y) = hit_center_for(&view, &ControlCenterAction::DisconnectWifi);
        assert_eq!(view.hit_test(dc_x, dc_y), Some(ControlCenterAction::DisconnectWifi));
        let (scan_x, scan_y) = hit_center_for(&view, &ControlCenterAction::ScanWifi);
        assert_eq!(view.hit_test(scan_x, scan_y), Some(ControlCenterAction::ScanWifi));
    }

    #[test]
    fn control_center_bluetooth_drawer_renders_busy_device_and_disables_hits() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut dbus = sample_dbus(true, false);
        dbus.bluetooth.discovering = true;
        dbus.bluetooth.discovery_owned = true;
        dbus.bluetooth.busy_device =
            Some(("/org/bluez/hci0/dev_AA_BB".to_string(), BluetoothBusyOp::Connecting));
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        view.set_expanded(Some(ControlCenterDrawer::Bluetooth));
        view.set_spinner_frame(4);

        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, phys_h);

        let mut hit_id = FIRST_BUTTON_HIT_ID;
        let mut hits = HashMap::new();
        let drawer = build_bluetooth_drawer(
            &config.theme,
            &dbus.bluetooth,
            4,
            &mut hit_id,
            &mut hits,
            1.0,
            1.0,
        );
        let mut texts = Vec::new();
        collect_node_texts(&drawer, &mut texts);

        let glyph = SPINNER_FRAMES[4];
        assert!(
            texts.iter().any(|t| t == &format!("{glyph} Stop")),
            "expected animated Stop header in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == &format!("{glyph} Keychron K2")),
            "expected spinner prefix on busy Bluetooth device in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Connecting… Cancel"),
            "expected Connecting… Cancel label in {texts:?}"
        );

        // Only CancelBluetoothOp for the busy device should be emitted; Connect/Disconnect remain disabled.
        assert!(!view.hit_actions.values().any(|a| matches!(
            a,
            ControlCenterAction::ConnectBluetooth(_) | ControlCenterAction::DisconnectBluetooth(_)
        )));
        let cancel_action =
            ControlCenterAction::CancelBluetoothOp("/org/bluez/hci0/dev_AA_BB".to_string());
        let (cancel_x, cancel_y) = hit_center_for(&view, &cancel_action);
        assert_eq!(view.hit_test(cancel_x, cancel_y), Some(cancel_action));
        let (scan_x, scan_y) = hit_center_for(&view, &ControlCenterAction::ToggleBtDiscovery);
        assert_eq!(view.hit_test(scan_x, scan_y), Some(ControlCenterAction::ToggleBtDiscovery));
    }

    #[test]
    fn bluetooth_drawer_height_error_battery_and_cancel_action() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        view.set_expanded(Some(ControlCenterDrawer::Bluetooth));

        let phys_w = CC_LOGICAL_W as f32;

        // Connected device battery % and last_error increases preferred_height by 24 px.
        dbus.bluetooth.devices[0].battery_pct = Some(75);
        let no_err_h = view.preferred_height(&audio, &dbus, &ddc);
        let err_msg = "Connection failed: br-connection-page-timeout";
        dbus.bluetooth.last_error = Some(err_msg.to_string());
        let with_err_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(with_err_h, no_err_h + 24);

        // Busy Pairing device emits CancelBluetoothOp and non-owned discovery disables ToggleBtDiscovery.
        dbus.bluetooth.discovering = true;
        dbus.bluetooth.discovery_owned = false;
        dbus.bluetooth.busy_device =
            Some(("/org/bluez/hci0/dev_AA_BB".to_string(), BluetoothBusyOp::Pairing));
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, with_err_h as f32, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, with_err_h as f32);

        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ToggleBtDiscovery));
        let cancel_action =
            ControlCenterAction::CancelBluetoothOp("/org/bluez/hci0/dev_AA_BB".to_string());
        let (cx, cy) = hit_center_for(&view, &cancel_action);
        assert_eq!(view.hit_test(cx, cy), Some(cancel_action));

        let mut hit_id = FIRST_BUTTON_HIT_ID;
        let mut hits = HashMap::new();
        let drawer = build_bluetooth_drawer(
            &config.theme,
            &dbus.bluetooth,
            0,
            &mut hit_id,
            &mut hits,
            1.0,
            1.0,
        );
        let mut texts = Vec::new();
        collect_node_texts(&drawer, &mut texts);
        assert!(texts.iter().any(|t| t == "Connected · 75%"), "missing battery label in {texts:?}");
        assert!(
            texts.iter().any(|t| t == "Pairing… Cancel"),
            "missing Pairing… Cancel in {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t == &sanitize_and_truncate(err_msg, 42)),
            "missing error row in {texts:?}"
        );

        // Powered off + rfkill: preferred_height uses 1 row even with paired devices, shows rfkill notice, disables scan.
        dbus.bluetooth.powered = false;
        dbus.bluetooth.power_state = crate::bluetooth::BluetoothPowerState::Blocked;
        dbus.bluetooth.last_error = None;
        let off_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(off_h, no_err_h - 28 * 2);
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, off_h as f32, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, off_h as f32);
        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ToggleBtDiscovery));

        let off_drawer = build_bluetooth_drawer(
            &config.theme,
            &dbus.bluetooth,
            0,
            &mut hit_id,
            &mut hits,
            1.0,
            1.0,
        );
        let mut off_texts = Vec::new();
        collect_node_texts(&off_drawer, &mut off_texts);
        assert!(
            off_texts.iter().any(|t| t == "Bluetooth blocked (rfkill)"),
            "missing rfkill notice in {off_texts:?}"
        );
    }

    #[test]
    fn wifi_tile_and_drawer_show_live_stage_allow_cancel_and_switch_ap() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut dbus = sample_dbus(true, false);
        dbus.wifi.connecting_ssid = Some("OfficeNet".to_string());
        dbus.wifi.connecting_stage = Some(WifiConnectionStage::ObtainingIp);
        if let Some(office) = dbus
            .wifi
            .access_points
            .iter_mut()
            .find(|ap| ap.ssid == "OfficeNet")
        {
            office.active = false;
            office.saved = true;
        }
        dbus.wifi.active_ssid = None;
        if let Some(home) = dbus
            .wifi
            .access_points
            .iter_mut()
            .find(|ap| ap.ssid == "Home5G")
        {
            home.saved = false;
            home.secured = true;
        }

        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        view.set_expanded(Some(ControlCenterDrawer::Wifi));

        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, phys_h);

        let mut hit_id = FIRST_BUTTON_HIT_ID;
        let mut hits = HashMap::new();
        let tiles = build_bento_tiles_grid(
            &config.theme,
            &tema,
            &dbus,
            Some(ControlCenterDrawer::Wifi),
            &mut hit_id,
            &mut hits,
            1.0,
            1.0,
        );
        let mut tile_texts = Vec::new();
        collect_node_texts(&tiles, &mut tile_texts);
        assert!(
            tile_texts.iter().any(|t| t == "Obtaining IP…"),
            "expected live stage on Wi-Fi tile in {tile_texts:?}"
        );

        let (cancel_x, cancel_y) = hit_center_for(&view, &ControlCenterAction::CancelWifiConnect);
        assert_eq!(view.hit_test(cancel_x, cancel_y), Some(ControlCenterAction::CancelWifiConnect));
        let guest_action = ControlCenterAction::ConnectWifi("GuestOpen".to_string());
        let (guest_x, guest_y) = hit_center_for(&view, &guest_action);
        assert_eq!(view.hit_test(guest_x, guest_y), Some(guest_action));
        let (settings_x, settings_y) =
            hit_center_for(&view, &ControlCenterAction::OpenWifiSettings);
        assert_eq!(
            view.hit_test(settings_x, settings_y),
            Some(ControlCenterAction::OpenWifiSettings)
        );

        // Hardware rfkill disables the Wi-Fi tile toggle while keeping drawer toggle active.
        dbus.wifi.hardware_blocked = true;
        dbus.wifi.connecting_ssid = None;
        dbus.wifi.connecting_stage = None;
        let phys_h_rfkill = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h_rfkill, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, phys_h_rfkill);
        assert!(!view
            .hit_actions
            .values()
            .any(|a| matches!(a, ControlCenterAction::ToggleWifi(_))));
        assert!(view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ToggleDrawer(ControlCenterDrawer::Wifi)));

        let mut rfkill_hits = HashMap::new();
        let rfkill_tiles = build_bento_tiles_grid(
            &config.theme,
            &tema,
            &dbus,
            Some(ControlCenterDrawer::Wifi),
            &mut hit_id,
            &mut rfkill_hits,
            1.0,
            1.0,
        );
        let mut rfkill_texts = Vec::new();
        collect_node_texts(&rfkill_tiles, &mut rfkill_texts);
        assert!(
            rfkill_texts.iter().any(|t| t == "HW Off"),
            "expected HW Off subtitle in {rfkill_texts:?}"
        );
    }

    #[test]
    fn wifi_drawer_disables_scan_when_wifi_off() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut dbus = sample_dbus(true, false);
        dbus.wifi.enabled = false;
        dbus.wifi.active_ssid = None;
        dbus.wifi.access_points.clear();
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        view.set_expanded(Some(ControlCenterDrawer::Wifi));

        let phys_w = CC_LOGICAL_W as f32;
        let phys_h = view.preferred_height(&audio, &dbus, &ddc) as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, phys_h);

        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ScanWifi));

        let mut hit_id = FIRST_BUTTON_HIT_ID;
        let mut hits = HashMap::new();
        let drawer =
            build_wifi_drawer(&config.theme, &dbus.wifi, 0, &mut hit_id, &mut hits, 1.0, 1.0);
        let mut texts = Vec::new();
        collect_node_texts(&drawer, &mut texts);
        assert!(
            texts.iter().any(|t| t == "Wi-Fi is turned off"),
            "expected off message in {texts:?}"
        );

        // Hardware rfkill also disables Scan and shows hardware switch notice.
        dbus.wifi.enabled = true;
        dbus.wifi.hardware_blocked = true;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, phys_h, 1.0, &mut text);
        assert!(!view
            .hit_actions
            .values()
            .any(|a| *a == ControlCenterAction::ScanWifi));
        let rfkill_drawer =
            build_wifi_drawer(&config.theme, &dbus.wifi, 0, &mut hit_id, &mut hits, 1.0, 1.0);
        let mut rfkill_texts = Vec::new();
        collect_node_texts(&rfkill_drawer, &mut rfkill_texts);
        assert!(
            rfkill_texts
                .iter()
                .any(|t| t == "Wi-Fi disabled by hardware switch"),
            "expected hardware switch message in {rfkill_texts:?}"
        );
    }

    #[test]
    fn wifi_drawer_shows_error_row_within_preferred_height() {
        let config = ShellConfig::default();
        let audio = sample_audio();
        let mut dbus = sample_dbus(true, false);
        let ddc = DdcSnapshot::default();
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut view = ControlCenterView::new();
        view.set_expanded(Some(ControlCenterDrawer::Wifi));

        let no_err_h = view.preferred_height(&audio, &dbus, &ddc);
        let err_msg = "Authentication failed for \"Home5G\" (wrong password or rejected)";
        dbus.wifi.last_error = Some(err_msg.to_string());
        let with_err_h = view.preferred_height(&audio, &dbus, &ddc);
        assert_eq!(with_err_h, no_err_h + 24);

        let phys_w = CC_LOGICAL_W as f32;
        view.layout(&config, &audio, &dbus, &ddc, &tema, phys_w, with_err_h as f32, 1.0, &mut text);
        assert_all_ops_in_bounds(&view, phys_w, with_err_h as f32);

        let mut hit_id = FIRST_BUTTON_HIT_ID;
        let mut hits = HashMap::new();
        let drawer =
            build_wifi_drawer(&config.theme, &dbus.wifi, 0, &mut hit_id, &mut hits, 1.0, 1.0);
        let mut texts = Vec::new();
        collect_node_texts(&drawer, &mut texts);
        let expected_err = sanitize_and_truncate(err_msg, 42);
        assert!(
            texts.iter().any(|t| t == &expected_err),
            "expected truncated error row {expected_err:?} in {texts:?}"
        );
    }
}
