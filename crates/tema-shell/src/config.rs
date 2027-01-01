use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    io::ErrorKind,
    os::unix::io::{AsRawFd, RawFd},
    path::{Path, PathBuf},
};

use {
    crate::recorder::{AudioCaptureMode, RecordingContainer},
    inotify::{Inotify, WatchDescriptor, WatchMask},
    kdl::{KdlDocument, KdlNode, KdlValue},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BarPosition {
    Top,
    #[default]
    Bottom,
}

/// Horizontal bar section hosting the `workspaces` module.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BarWorkspacesPosition {
    #[default]
    Left,
    Center,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ThemePreset {
    #[default]
    ClearNavy,
    GraphiteIce,
    TokyoNight,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextRenderingMode {
    /// CoreText-inspired linear-light SkMaskGamma (gamma = 1.8, contrast = 0.25).
    /// Balanced across LCD, HiDPI, and OLED displays.
    #[default]
    CoreText,
    /// Perceptual contrast enhancement: alpha^(1/1.45) dark-on-light,
    /// alpha^(1/0.90) light-on-dark anti-bloom for high-contrast OLED panels.
    Oled,
    /// Strict IEC 61966-2-1 sRGB linear-light coverage approximation (contrast = 0.0).
    Accurate,
    /// Naive sRGB alpha blending (unmodified glyph coverage).
    Stock,
}

impl TextRenderingMode {
    pub fn as_shader_mode(self) -> i32 {
        match self {
            Self::Stock => 0,
            Self::CoreText => 1,
            Self::Oled => 2,
            Self::Accurate => 3,
        }
    }

    /// `true` for modes that pair coverage blending with Clearstem auto-tapering stem darkening.
    pub fn uses_stem_darkening(self) -> bool {
        matches!(self, Self::CoreText | Self::Oled)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 0xFF }
    }

    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BarModule {
    Tray,
    Workspaces {
        count: Option<u32>,
        preview_enabled: bool,
        preview_live: bool,
        card_width: u32,
    },
    Title,
    Media,
    Stats {
        interval_ms: Option<u32>,
        quantize: bool,
        show_cpu: bool,
        show_memory: bool,
        show_temp: bool,
        show_net: bool,
    },
    Audio {
        step: u32,
    },
    Battery {
        warn_below: u32,
    },
    Clock {
        format: String,
    },
    ControlCenter,
    Drives,
    Pill {
        spacing: u32,
        children: Vec<BarModule>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BarConfig {
    pub position: BarPosition,
    pub height: u32,
    pub radius: u32,
    pub left: Vec<BarModule>,
    pub center: Vec<BarModule>,
    pub right: Vec<BarModule>,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            position: BarPosition::Bottom,
            height: 38,
            radius: 8,
            left: vec![
                BarModule::Tray,
                BarModule::Workspaces {
                    count: None,
                    preview_enabled: true,
                    preview_live: true,
                    card_width: 248,
                },
                BarModule::Title,
            ],
            center: vec![BarModule::Media],
            right: vec![
                BarModule::Drives,
                BarModule::Stats {
                    interval_ms: None,
                    quantize: true,
                    show_cpu: true,
                    show_memory: true,
                    show_temp: true,
                    show_net: true,
                },
                BarModule::Pill {
                    spacing: 12,
                    children: vec![
                        BarModule::Audio { step: 3 },
                        BarModule::Battery { warn_below: 20 },
                    ],
                },
                BarModule::Clock { format: "%H:%M".to_string() },
                BarModule::ControlCenter,
            ],
        }
    }
}

impl BarConfig {
    /// Returns [`BarWorkspacesPosition::Center`] when `BarModule::Workspaces` is present
    /// anywhere in `self.center` (including inside a `BarModule::Pill`), otherwise
    /// [`BarWorkspacesPosition::Left`].
    pub fn workspaces_position(&self) -> BarWorkspacesPosition {
        if modules_contain_workspaces(&self.center) {
            BarWorkspacesPosition::Center
        } else {
            BarWorkspacesPosition::Left
        }
    }
}

fn modules_contain_workspaces(modules: &[BarModule]) -> bool {
    modules.iter().any(|m| match m {
        BarModule::Workspaces { .. } => true,
        BarModule::Pill { children, .. } => modules_contain_workspaces(children),
        _ => false,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThemeConfig {
    pub preset: ThemePreset,
    pub font: String,
    pub text_rendering: TextRenderingMode,
    pub background: Rgba,
    pub surface: Rgba,
    pub accent: Rgba,
    pub text: Rgba,
    pub secondary_text: Rgba,
    pub muted: Rgba,
    pub highlight: Rgba,
    pub danger: Rgba,
    pub success: Rgba,
}

impl ThemeConfig {
    pub fn from_preset(preset: ThemePreset) -> Self {
        let font = "JetBrainsMono Nerd Font".to_string();
        let text_rendering = TextRenderingMode::default();
        match preset {
            ThemePreset::ClearNavy => Self {
                preset,
                font,
                text_rendering,
                background: Rgba::rgb(0x14, 0x19, 0x23),
                surface: Rgba::rgb(0x1D, 0x25, 0x34),
                accent: Rgba::rgb(0x2E, 0x3E, 0x59),
                text: Rgba::rgb(0xE6, 0xED, 0xF7),
                secondary_text: Rgba::rgb(0xB7, 0xC5, 0xDB),
                muted: Rgba::rgb(0x7C, 0x8D, 0xA8),
                highlight: Rgba::rgb(0x6B, 0xA4, 0xFF),
                danger: Rgba::rgb(0xF0, 0x6A, 0x6A),
                success: Rgba::rgb(0x5E, 0xD3, 0xA1),
            },
            ThemePreset::GraphiteIce => Self {
                preset,
                font,
                text_rendering,
                background: Rgba::rgb(0x18, 0x1A, 0x1F),
                surface: Rgba::rgb(0x22, 0x26, 0x2E),
                accent: Rgba::rgb(0x35, 0x3D, 0x4B),
                text: Rgba::rgb(0xE8, 0xEC, 0xF2),
                secondary_text: Rgba::rgb(0xB9, 0xC2, 0xCF),
                muted: Rgba::rgb(0x82, 0x8C, 0x9B),
                highlight: Rgba::rgb(0x5B, 0x9B, 0xF8),
                danger: Rgba::rgb(0xE0, 0x6C, 0x75),
                success: Rgba::rgb(0x73, 0xC9, 0x91),
            },
            ThemePreset::TokyoNight => Self {
                preset,
                font,
                text_rendering,
                background: Rgba::rgb(0x1A, 0x1B, 0x26),
                surface: Rgba::rgb(0x24, 0x28, 0x3B),
                accent: Rgba::rgb(0x3B, 0x42, 0x61),
                text: Rgba::rgb(0xC0, 0xCA, 0xF5),
                secondary_text: Rgba::rgb(0xA9, 0xB1, 0xD6),
                muted: Rgba::rgb(0x73, 0x7A, 0xA2),
                highlight: Rgba::rgb(0x7A, 0xA2, 0xF7),
                danger: Rgba::rgb(0xF7, 0x76, 0x8E),
                success: Rgba::rgb(0x73, 0xDA, 0xCA),
            },
        }
    }
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self::from_preset(ThemePreset::ClearNavy)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WallpaperMode {
    Gradient(Vec<Rgba>),
    Image(PathBuf),
    Directory(PathBuf),
}

impl WallpaperMode {
    /// Return the default gradient wallpaper harmonized with `preset`.
    pub fn for_preset(preset: ThemePreset) -> Self {
        match preset {
            ThemePreset::ClearNavy => Self::Gradient(vec![
                Rgba::rgb(0x16, 0x3D, 0x57),
                Rgba::rgb(0x0E, 0x24, 0x36),
                Rgba::rgb(0x0A, 0x14, 0x1E),
            ]),
            ThemePreset::GraphiteIce => Self::Gradient(vec![
                Rgba::rgb(0x2A, 0x30, 0x3A),
                Rgba::rgb(0x1B, 0x1F, 0x26),
                Rgba::rgb(0x11, 0x13, 0x18),
            ]),
            ThemePreset::TokyoNight => Self::Gradient(vec![
                Rgba::rgb(0x2B, 0x30, 0x56),
                Rgba::rgb(0x1D, 0x20, 0x38),
                Rgba::rgb(0x13, 0x14, 0x21),
            ]),
        }
    }
}

impl Default for WallpaperMode {
    fn default() -> Self {
        Self::for_preset(ThemePreset::ClearNavy)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputOverride {
    pub name: String,
    pub bar_position: Option<BarPosition>,
    pub bar_height: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AnimationStyle {
    #[default]
    Smooth,
    Spring,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AnimationsConfig {
    pub style: AnimationStyle,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LauncherLayout {
    #[default]
    Palette,
    Split,
    Bento,
    Minimal,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LauncherConfig {
    pub layout: LauncherLayout,
    pub terminal: Option<String>,
    pub max_results: u32,
    pub show_actions: bool,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            layout: LauncherLayout::Palette,
            terminal: None,
            max_results: 8,
            show_actions: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SwitcherStyle {
    #[default]
    Strip,
    Dock,
    Carousel,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SwitcherAnimation {
    #[default]
    Lift,
    Glide,
    Both,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SwitcherConfig {
    pub style: SwitcherStyle,
    pub card_width: u32,
    pub animation: SwitcherAnimation,
}

impl Default for SwitcherConfig {
    fn default() -> Self {
        Self {
            style: SwitcherStyle::Strip,
            card_width: 200,
            animation: SwitcherAnimation::Lift,
        }
    }
}

pub const DEFAULT_DEVICE_RULE_COOLDOWN_MS: u64 = 1500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceRuleEvent {
    Plug,
    Unplug,
    Mount,
    Unmount,
}

impl DeviceRuleEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plug => "plug",
            Self::Unplug => "unplug",
            Self::Mount => "mount",
            Self::Unmount => "unmount",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceRuleCategory {
    Storage,
    Mtp,
    Camera,
    Audio,
    Gamepad,
    Monitor,
    Usb,
}

impl DeviceRuleCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Mtp => "mtp",
            Self::Camera => "camera",
            Self::Audio => "audio",
            Self::Gamepad => "gamepad",
            Self::Monitor => "monitor",
            Self::Usb => "usb",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceRule {
    pub on: DeviceRuleEvent,
    pub category: Option<DeviceRuleCategory>,
    pub vid_pid: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub run: Vec<String>,
    pub allow_when_locked: bool,
    pub cooldown_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationPosition {
    #[default]
    Auto,
    TopRight,
    TopLeft,
    TopCenter,
    BottomRight,
    BottomLeft,
    BottomCenter,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationMonitor {
    #[default]
    Primary,
    Focused,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationAppMode {
    #[default]
    Default,
    Silent,
    Blocked,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationSoundPreset {
    #[default]
    Subtle,
    Chime,
    Pop,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LockScreenNotificationMode {
    Off,
    #[default]
    Private,
    Full,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationAppRule {
    pub app_name: String,
    pub mode: NotificationAppMode,
    pub bypass_dnd: bool,
    pub sound: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationsConfig {
    pub enabled: bool,
    pub position: NotificationPosition,
    pub monitor: NotificationMonitor,
    pub width: u32,
    pub max_visible: u32,
    pub history_limit: u32,
    pub timeout_low_ms: u32,
    pub timeout_normal_ms: u32,
    pub critical_bypass_dnd: bool,
    pub silence_in_fullscreen: bool,
    pub show_countdown: bool,
    pub hide_body: bool,
    pub pause_on_hover: bool,
    pub lock_screen: LockScreenNotificationMode,
    pub sound_enabled: bool,
    pub sound_preset: NotificationSoundPreset,
    pub sound_file: Option<PathBuf>,
    pub sound_volume: u32,
    pub app_rules: Vec<NotificationAppRule>,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            position: NotificationPosition::Auto,
            monitor: NotificationMonitor::Primary,
            width: 360,
            max_visible: 4,
            history_limit: 50,
            timeout_low_ms: 4_000,
            timeout_normal_ms: 5_000,
            critical_bypass_dnd: true,
            silence_in_fullscreen: false,
            show_countdown: true,
            hide_body: false,
            pause_on_hover: true,
            lock_screen: LockScreenNotificationMode::Private,
            sound_enabled: true,
            sound_preset: NotificationSoundPreset::Subtle,
            sound_file: None,
            sound_volume: 70,
            app_rules: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevicesConfig {
    pub auto_mount: bool,
    pub auto_open: bool,
    pub file_manager: Option<String>,
    pub terminal: Option<String>,
    pub notify_storage: bool,
    pub notify_monitors: bool,
    pub notify_usb_audio: bool,
    pub auto_switch_usb_audio: bool,
    pub notify_mtp: bool,
    pub notify_gamepads: bool,
    pub rules: Vec<DeviceRule>,
}

impl Default for DevicesConfig {
    fn default() -> Self {
        Self {
            auto_mount: false,
            auto_open: false,
            file_manager: None,
            terminal: None,
            notify_storage: true,
            notify_monitors: true,
            notify_usb_audio: true,
            auto_switch_usb_audio: false,
            notify_mtp: true,
            notify_gamepads: true,
            rules: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OsdPosition {
    #[default]
    BottomCenter,
    TopCenter,
    Center,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OsdConfig {
    pub enabled: bool,
    pub position: OsdPosition,
    pub timeout_ms: u32,
    pub margin: i32,
}

impl Default for OsdConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            position: OsdPosition::BottomCenter,
            timeout_ms: 1500,
            margin: 48,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WeekStart {
    #[default]
    Monday,
    Sunday,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CalDavAccountConfig {
    pub url: String,
    pub username: Option<String>,
    pub password_cmd: Vec<String>,
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CalendarConfig {
    pub week_start: WeekStart,
    pub show_week_numbers: bool,
    pub ics_paths: Vec<String>,
    pub caldav: Vec<CalDavAccountConfig>,
    pub eds_enabled: bool,
}

impl CalendarConfig {
    pub fn has_agenda_sources(&self) -> bool {
        !self.ics_paths.is_empty() || !self.caldav.is_empty() || self.eds_enabled
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TemperatureUnit {
    #[default]
    Celsius,
    Fahrenheit,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindSpeedUnit {
    #[default]
    Kmh,
    Mph,
}

/// Fixed-point geographic coordinates (`deg * 10_000`, ~11 m precision) so `ShellConfig` keeps `Eq`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GeoCoord {
    pub lat_e4: i32, // [-900_000, 900_000]
    pub lon_e4: i32, // [-1_800_000, 1_800_000]
}

impl GeoCoord {
    pub fn from_degrees(lat: f64, lon: f64) -> Option<Self> {
        if !lat.is_finite() || !lon.is_finite() {
            return None;
        }
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return None;
        }
        let lat_e4 = (lat * 10_000.0).round() as i32;
        let lon_e4 = (lon * 10_000.0).round() as i32;
        Some(Self {
            lat_e4: lat_e4.clamp(-900_000, 900_000),
            lon_e4: lon_e4.clamp(-1_800_000, 1_800_000),
        })
    }

    pub fn lat_deg(self) -> f64 {
        f64::from(self.lat_e4) / 10_000.0
    }

    pub fn lon_deg(self) -> f64 {
        f64::from(self.lon_e4) / 10_000.0
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WeatherConfig {
    pub enabled: bool,
    pub location: Option<GeoCoord>,
    pub location_name: Option<String>,
    pub auto_location: bool,
    pub temperature_unit: TemperatureUnit,
    pub wind_unit: WindSpeedUnit,
    pub show_in_bar: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipboardConfig {
    pub enabled: bool,
    pub max_items: usize,
    pub max_image_mb: usize,
    pub persist: bool,
    pub clear_on_lock: bool,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_items: 100,
            max_image_mb: 32,
            persist: false,
            clear_on_lock: false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutostartConfig {
    pub enabled: bool,
}

impl Default for AutostartConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LidCloseAction {
    Ignore,
    Lock,
    PowerOffOutputs,
    #[default]
    Suspend,
    Hibernate,
    HybridSleep,
}

impl LidCloseAction {
    pub fn as_kdl_str(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Lock => "lock",
            Self::PowerOffOutputs => "power-off-outputs",
            Self::Suspend => "suspend",
            Self::Hibernate => "hibernate",
            Self::HybridSleep => "hybrid-sleep",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CriticalBatteryAction {
    Ignore,
    #[default]
    Suspend,
    Hibernate,
    HybridSleep,
    PowerOff,
}

impl CriticalBatteryAction {
    pub fn as_kdl_str(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Suspend => "suspend",
            Self::Hibernate => "hibernate",
            Self::HybridSleep => "hybrid-sleep",
            Self::PowerOff => "poweroff",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PowerConfig {
    pub lid_close_ac: LidCloseAction,
    pub lid_close_battery: LidCloseAction,
    pub ignore_lid_when_docked: bool,
    pub lock_before_suspend: bool,
    pub low_battery_percent: u8,
    pub critical_battery_percent: u8,
    pub critical_action_percent: u8,
    pub critical_battery_action: CriticalBatteryAction,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            lid_close_ac: LidCloseAction::Suspend,
            lid_close_battery: LidCloseAction::Suspend,
            ignore_lid_when_docked: true,
            lock_before_suspend: true,
            low_battery_percent: 20,
            critical_battery_percent: 10,
            critical_action_percent: 5,
            critical_battery_action: CriticalBatteryAction::Suspend,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordingUserConfig {
    pub output_dir: Option<PathBuf>,
    pub container: RecordingContainer,
    pub fps: u32,
    pub audio: AudioCaptureMode,
    pub paint_cursors: bool,
}

impl Default for RecordingUserConfig {
    fn default() -> Self {
        Self {
            output_dir: None,
            container: RecordingContainer::Mp4,
            fps: 60,
            audio: AudioCaptureMode::None,
            paint_cursors: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceAlertsConfig {
    pub enabled: bool,
    pub notifications: bool,
    pub cpu_warn_pct: u8,
    pub cpu_crit_pct: u8,
    pub cpu_psi_crit_avg10: u8,
    pub ram_warn_pct: u8,
    pub ram_crit_pct: u8,
    pub ram_psi_crit_avg10: u8,
    pub ram_swap_crit_pct: u8,
    pub temp_warn_c: u16,
    pub temp_crit_c: u16,
    pub sustained_secs: u64,
    pub cooldown_secs: u64,
}

impl Default for ResourceAlertsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            notifications: true,
            cpu_warn_pct: 85,
            cpu_crit_pct: 95,
            cpu_psi_crit_avg10: 25,
            ram_warn_pct: 80,
            ram_crit_pct: 92,
            ram_psi_crit_avg10: 20,
            ram_swap_crit_pct: 40,
            temp_warn_c: 80,
            temp_crit_c: 92,
            sustained_secs: 15,
            cooldown_secs: 300,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShellConfig {
    pub bar: BarConfig,
    pub theme: ThemeConfig,
    pub wallpaper: WallpaperMode,
    pub outputs: Vec<OutputOverride>,
    pub animations: AnimationsConfig,
    pub launcher: LauncherConfig,
    pub switcher: SwitcherConfig,
    pub notifications: NotificationsConfig,
    pub devices: DevicesConfig,
    pub osd: OsdConfig,
    pub clipboard: ClipboardConfig,
    pub calendar: CalendarConfig,
    pub weather: WeatherConfig,
    pub autostart: AutostartConfig,
    pub power: PowerConfig,
    pub resource_alerts: ResourceAlertsConfig,
    pub recording: RecordingUserConfig,
}

impl ShellConfig {
    pub fn bar_for_output(&self, output_name: Option<&str>) -> BarConfig {
        let mut bar = self.bar.clone();
        if let Some(name) = output_name {
            for ov in &self.outputs {
                if ov.name == name {
                    if let Some(position) = ov.bar_position {
                        bar.position = position;
                    }
                    if let Some(height) = ov.bar_height {
                        bar.height = height;
                    }
                }
            }
        }
        bar
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("KDL syntax error at line {line}, column {column}: {message}")]
    Syntax { line: usize, column: usize, message: String },
    #[error("invalid config value for `{field}`: {message}")]
    InvalidValue { field: String, message: String },
}

const MAX_INCLUDE_DEPTH: usize = 16;

fn config_base_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
                .unwrap_or_else(|| PathBuf::from(".config"))
        })
}

/// Unified default config path: `$XDG_CONFIG_HOME/tema/config.kdl`
/// (falling back to `$HOME/.config/tema/config.kdl`).
pub fn default_config_path() -> PathBuf {
    config_base_dir().join("tema").join("config.kdl")
}

/// Legacy standalone config path: `$XDG_CONFIG_HOME/tema-shell/config.kdl`
/// (falling back to `$HOME/.config/tema-shell/config.kdl`).
pub fn legacy_config_path() -> PathBuf {
    config_base_dir().join("tema-shell").join("config.kdl")
}

pub fn parse_hex_rgba(s: &str) -> Result<Rgba, ConfigError> {
    let Some(hex) = s.strip_prefix('#') else {
        return Err(ConfigError::InvalidValue {
            field: "color".to_string(),
            message: format!("invalid hex color `{s}` (expected #RRGGBB or #RRGGBBAA)"),
        });
    };

    if (hex.len() != 6 && hex.len() != 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ConfigError::InvalidValue {
            field: "color".to_string(),
            message: format!("invalid hex color `{s}` (expected #RRGGBB or #RRGGBBAA)"),
        });
    }

    let parse_byte = |range: std::ops::Range<usize>| {
        u8::from_str_radix(&hex[range], 16).map_err(|_| ConfigError::InvalidValue {
            field: "color".to_string(),
            message: format!("invalid hex color `{s}`"),
        })
    };

    let r = parse_byte(0..2)?;
    let g = parse_byte(2..4)?;
    let b = parse_byte(4..6)?;
    let a = if hex.len() == 8 { parse_byte(6..8)? } else { 0xFF };

    Ok(Rgba::new(r, g, b, a))
}

fn parse_kdl_document(source: &str) -> Result<KdlDocument, ConfigError> {
    source.parse::<KdlDocument>().map_err(|err| {
        let (offset, message) = err
            .diagnostics
            .iter()
            .find(|diag| diag.span.offset() > 0)
            .or_else(|| err.diagnostics.first())
            .map(|diag| {
                let msg = diag
                    .message
                    .clone()
                    .or_else(|| diag.label.clone())
                    .unwrap_or_else(|| "invalid KDL syntax".to_string());
                (diag.span.offset(), msg)
            })
            .unwrap_or_else(|| (0, "invalid KDL syntax".to_string()));
        let (line, column) = offset_to_line_col(source, offset);
        ConfigError::Syntax { line, column, message }
    })
}

fn apply_shell_nodes(doc: &KdlDocument, config: &mut ShellConfig) -> Result<(), ConfigError> {
    let mut has_wallpaper = false;
    for node in doc.nodes() {
        let name = normalize_key(node.name().value());
        match name.as_str() {
            "bar" => parse_bar_node(node, &mut config.bar)?,
            "theme" => parse_theme_node(node, &mut config.theme)?,
            "wallpaper" => {
                config.wallpaper = parse_wallpaper_node(node)?;
                has_wallpaper = true;
            }
            "output" => config.outputs.push(parse_output_node(node)?),
            "animations" => parse_animations_node(node, &mut config.animations)?,
            "launcher" => parse_launcher_node(node, &mut config.launcher)?,
            "switcher" => parse_switcher_node(node, &mut config.switcher)?,
            "notifications" => parse_notifications_node(node, &mut config.notifications)?,
            "devices" => parse_devices_node(node, &mut config.devices)?,
            "osd" => parse_osd_node(node, &mut config.osd)?,
            "clipboard" => parse_clipboard_node(node, &mut config.clipboard)?,
            "calendar" => parse_calendar_node(node, &mut config.calendar)?,
            "weather" => parse_weather_node(node, &mut config.weather)?,
            "autostart" => parse_autostart_node(node, &mut config.autostart)?,
            "power" => parse_power_node(node, &mut config.power)?,
            "resource_alerts" => parse_resource_alerts_node(node, &mut config.resource_alerts)?,
            "recording" => parse_recording_node(node, &mut config.recording)?,
            _ => {
                return Err(ConfigError::InvalidValue {
                    field: node.name().value().to_string(),
                    message: format!("unknown top-level node `{}`", node.name().value()),
                });
            }
        }
    }

    if !has_wallpaper {
        config.wallpaper = WallpaperMode::for_preset(config.theme.preset);
    }

    Ok(())
}

fn require_shell_block(node: &KdlNode) -> Result<&KdlDocument, ConfigError> {
    ensure_no_entries(node, "shell")?;
    node.children()
        .ok_or_else(|| invalid("shell", "expected `{ ... }` block"))
}

fn parse_include_node(node: &KdlNode) -> Result<(String, bool), ConfigError> {
    ensure_no_children(node, "include")?;

    let mut positional = Vec::new();
    for entry in node.entries() {
        if entry.name().is_none() {
            positional.push(entry.value());
        }
    }
    if positional.len() != 1 {
        return Err(invalid(
            "include",
            format!(
                "expected exactly 1 positional argument in `include`, got {}",
                positional.len()
            ),
        ));
    }
    let raw_path = expect_string("include", positional[0])?;
    if raw_path.is_empty() {
        return Err(invalid("include", "`include` path must not be empty"));
    }

    let mut optional = false;
    let mut seen_props = BTreeSet::new();
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        let key = prop.value();
        if !seen_props.insert(key) {
            return Err(invalid("include", format!("duplicate property `{key}` in `include`")));
        }
        match key {
            "optional" => {
                optional = expect_bool("include", entry.value())?;
            }
            other => {
                return Err(invalid("include", format!("unknown property `{other}` in `include`")));
            }
        }
    }

    Ok((raw_path.to_string(), optional))
}

fn resolve_include_path(base_file: &Path, raw: &str) -> Result<PathBuf, ConfigError> {
    let home = std::env::var_os("HOME");
    resolve_include_path_with_home(base_file, raw, home.as_deref())
}

fn resolve_include_path_with_home(
    base_file: &Path,
    raw: &str,
    home: Option<&OsStr>,
) -> Result<PathBuf, ConfigError> {
    if raw == "~" || raw.starts_with("~/") {
        let home = home.filter(|h| !h.is_empty()).ok_or_else(|| {
            invalid("include", format!("cannot expand `~` in include `{raw}`: HOME is not set"))
        })?;
        let home_path = Path::new(home);
        if raw == "~" {
            Ok(home_path.to_path_buf())
        } else {
            Ok(home_path.join(&raw[2..]))
        }
    } else if Path::new(raw).is_absolute() {
        Ok(PathBuf::from(raw))
    } else {
        Ok(base_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(raw))
    }
}

fn load_unified_doc_recursive(
    path: &Path,
    doc: &KdlDocument,
    depth: usize,
    active_stack: &mut Vec<PathBuf>,
    config: &mut ShellConfig,
    saw_shell: &mut bool,
) -> Result<(), ConfigError> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(invalid(
            "include",
            format!("include depth exceeded maximum ({MAX_INCLUDE_DEPTH})"),
        ));
    }

    let canonical_key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if active_stack.contains(&canonical_key) {
        return Err(invalid(
            "include",
            format!("circular config include detected: `{}`", path.display()),
        ));
    }

    active_stack.push(canonical_key);
    let result = (|| {
        for node in doc.nodes() {
            match node.name().value() {
                "include" => {
                    let (raw_path, optional) = parse_include_node(node)?;
                    let target_path = resolve_include_path(path, &raw_path)?;
                    let child_source = match std::fs::read_to_string(&target_path) {
                        Ok(contents) => contents,
                        Err(err) if err.kind() == ErrorKind::NotFound && optional => continue,
                        Err(source) => return Err(ConfigError::Io { path: target_path, source }),
                    };
                    let child_doc = parse_kdl_document(&child_source)?;
                    load_unified_doc_recursive(
                        &target_path,
                        &child_doc,
                        depth + 1,
                        active_stack,
                        config,
                        saw_shell,
                    )?;
                }
                "shell" => {
                    let children = require_shell_block(node)?;
                    apply_shell_nodes(children, config)?;
                    *saw_shell = true;
                }
                _ => {}
            }
        }
        Ok(())
    })();
    active_stack.pop();
    result
}

fn is_unified_kdl_doc(doc: &KdlDocument) -> bool {
    doc.nodes().iter().any(|node| {
        matches!(
            node.name().value(),
            "shell"
                | "include"
                | "general"
                | "binds"
                | "mouse-binds"
                | "gestures"
                | "input"
                | "tiling"
                | "decorations"
                | "effects"
                | "night-light"
                | "xwayland"
                | "session-management"
                | "color-management"
                | "seat"
                | "idle"
        )
    })
}

pub fn parse_kdl(source: &str) -> Result<ShellConfig, ConfigError> {
    let doc = parse_kdl_document(source)?;
    let mut config = ShellConfig::default();
    apply_shell_nodes(&doc, &mut config)?;
    Ok(config)
}

/// Parses `shell { ... }` blocks from a unified `tema` KDL document string,
/// ignoring unrelated compositor sections and `include` directives.
/// Returns `(config, saw_shell_block)`.
pub fn parse_unified_kdl(source: &str) -> Result<(ShellConfig, bool), ConfigError> {
    let doc = parse_kdl_document(source)?;
    let mut config = ShellConfig::default();
    let mut saw_shell = false;
    for node in doc.nodes() {
        if node.name().value() == "shell" {
            let children = require_shell_block(node)?;
            apply_shell_nodes(children, &mut config)?;
            saw_shell = true;
        }
    }
    Ok((config, saw_shell))
}

/// Loads `ShellConfig` from a unified `tema` config file, following `include`
/// directives (`~`/`~/`, absolute, relative, `optional=#true`, depth cap 16,
/// cycle detection) in document order (later-overrides-earlier).
/// Returns `(config, saw_shell_block)`.
pub fn load_unified_from_path(path: &Path) -> Result<(ShellConfig, bool), ConfigError> {
    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok((ShellConfig::default(), false));
        }
        Err(source) => return Err(ConfigError::Io { path: path.to_path_buf(), source }),
    };

    let doc = parse_kdl_document(&source)?;
    let mut config = ShellConfig::default();
    let mut active_stack = Vec::new();
    let mut saw_shell = false;
    load_unified_doc_recursive(path, &doc, 0, &mut active_stack, &mut config, &mut saw_shell)?;
    Ok((config, saw_shell))
}

fn load_legacy_fallback(legacy_path: &Path) -> Result<Option<ShellConfig>, ConfigError> {
    match std::fs::read_to_string(legacy_path) {
        Ok(legacy_source) => parse_kdl(&legacy_source).map(Some),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Io { path: legacy_path.to_path_buf(), source }),
    }
}

fn load_from_path_with_paths(
    path: &Path,
    default_path: &Path,
    legacy_path: &Path,
) -> Result<ShellConfig, ConfigError> {
    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if path == default_path {
                if let Some(cfg) = load_legacy_fallback(legacy_path)? {
                    return Ok(cfg);
                }
            }
            return Ok(ShellConfig::default());
        }
        Err(source) => return Err(ConfigError::Io { path: path.to_path_buf(), source }),
    };

    let doc = parse_kdl_document(&source)?;
    if path == default_path || is_unified_kdl_doc(&doc) {
        let mut config = ShellConfig::default();
        let mut active_stack = Vec::new();
        let mut saw_shell = false;
        load_unified_doc_recursive(path, &doc, 0, &mut active_stack, &mut config, &mut saw_shell)?;
        if !saw_shell && path == default_path {
            if let Some(cfg) = load_legacy_fallback(legacy_path)? {
                return Ok(cfg);
            }
        }
        Ok(config)
    } else {
        let mut config = ShellConfig::default();
        apply_shell_nodes(&doc, &mut config)?;
        Ok(config)
    }
}

pub fn load_from_path(path: &Path) -> Result<ShellConfig, ConfigError> {
    load_from_path_with_paths(path, &default_config_path(), &legacy_config_path())
}

pub struct ConfigWatcher {
    inotify: Inotify,
    path: PathBuf,
    parent: PathBuf,
    file_name: Option<OsString>,
    parent_watch: Option<WatchDescriptor>,
    ancestor_watch: Option<(WatchDescriptor, PathBuf)>,
    target_watch: Option<(WatchDescriptor, PathBuf, OsString)>,
}

impl ConfigWatcher {
    const DIR_MASK: WatchMask = WatchMask::CLOSE_WRITE
        .union(WatchMask::MOVED_TO)
        .union(WatchMask::CREATE)
        .union(WatchMask::DELETE);
    const ANCESTOR_MASK: WatchMask = WatchMask::CREATE.union(WatchMask::MOVED_TO);

    pub fn new(path: PathBuf) -> std::io::Result<Self> {
        let inotify = Inotify::init()?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let file_name = path.file_name().map(OsStr::to_os_string);

        let mut watcher = Self {
            inotify,
            path,
            parent,
            file_name,
            parent_watch: None,
            ancestor_watch: None,
            target_watch: None,
        };
        watcher.sync_watches()?;
        Ok(watcher)
    }

    fn sync_watches(&mut self) -> std::io::Result<bool> {
        let mut parent_newly_watched = false;

        if self.parent_watch.is_none() {
            match self.inotify.watches().add(&self.parent, Self::DIR_MASK) {
                Ok(wd) => {
                    self.parent_watch = Some(wd);
                    parent_newly_watched = true;
                    if let Some((anc_wd, _)) = self.ancestor_watch.take() {
                        let _ = self.inotify.watches().remove(anc_wd);
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    self.install_ancestor_watch()?;
                }
                Err(err) => return Err(err),
            }
        }

        self.sync_symlink_target_watch();
        Ok(parent_newly_watched)
    }

    fn install_ancestor_watch(&mut self) -> std::io::Result<()> {
        let nearest = self.parent.ancestors().skip(1).find(|anc| {
            !anc.as_os_str().is_empty() && std::fs::metadata(anc).is_ok_and(|m| m.is_dir())
        });
        let Some(anc) = nearest else {
            return Ok(());
        };
        if self.ancestor_watch.as_ref().is_some_and(|(_, p)| p == anc) {
            return Ok(());
        }
        if let Some((old_wd, _)) = self.ancestor_watch.take() {
            let _ = self.inotify.watches().remove(old_wd);
        }
        match self.inotify.watches().add(anc, Self::ANCESTOR_MASK) {
            Ok(wd) => {
                self.ancestor_watch = Some((wd, anc.to_path_buf()));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        Ok(())
    }

    fn sync_symlink_target_watch(&mut self) {
        let desired = std::fs::symlink_metadata(&self.path)
            .ok()
            .filter(|m| m.file_type().is_symlink())
            .and_then(|_| std::fs::canonicalize(&self.path).ok())
            .and_then(|resolved| {
                let target_parent = resolved.parent()?.to_path_buf();
                let target_name = resolved.file_name()?.to_os_string();
                let canonical_parent =
                    std::fs::canonicalize(&self.parent).unwrap_or_else(|_| self.parent.clone());
                if target_parent == canonical_parent {
                    None
                } else {
                    Some((target_parent, target_name))
                }
            });

        match desired {
            Some((target_parent, target_name)) => {
                if self
                    .target_watch
                    .as_ref()
                    .is_some_and(|(_, p, n)| p == &target_parent && n == &target_name)
                {
                    return;
                }
                if let Some((old_wd, _, _)) = self.target_watch.take() {
                    let _ = self.inotify.watches().remove(old_wd);
                }
                if let Ok(wd) = self.inotify.watches().add(&target_parent, Self::DIR_MASK) {
                    self.target_watch = Some((wd, target_parent, target_name));
                }
            }
            None => {
                if let Some((old_wd, _, _)) = self.target_watch.take() {
                    let _ = self.inotify.watches().remove(old_wd);
                }
            }
        }
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.inotify.as_raw_fd()
    }

    pub fn drain_changed(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        let mut changed = false;
        let mut resync_needed = false;

        loop {
            match self.inotify.read_events(&mut buf) {
                Ok(events) => {
                    for event in events {
                        if self
                            .ancestor_watch
                            .as_ref()
                            .is_some_and(|(wd, _)| *wd == event.wd)
                        {
                            resync_needed = true;
                            continue;
                        }
                        if self.parent_watch.as_ref().is_some_and(|wd| *wd == event.wd) {
                            if let (Some(target), Some(name)) =
                                (self.file_name.as_deref(), event.name)
                            {
                                if name == target {
                                    changed = true;
                                    resync_needed = true;
                                }
                            }
                            continue;
                        }
                        if let Some((wd, _, target_name)) = self.target_watch.as_ref() {
                            if *wd == event.wd && event.name == Some(target_name.as_os_str()) {
                                changed = true;
                            }
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        if resync_needed || self.parent_watch.is_none() {
            if let Ok(newly_watched) = self.sync_watches() {
                if newly_watched && self.path.exists() {
                    changed = true;
                }
            }
        }

        changed
    }
}

fn offset_to_line_col(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let mut line = 1usize;
    let mut column = 1usize;
    for (idx, ch) in source.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn normalize_key(key: &str) -> String {
    key.replace('-', "_")
}

fn invalid(field: impl Into<String>, message: impl Into<String>) -> ConfigError {
    ConfigError::InvalidValue { field: field.into(), message: message.into() }
}

fn expect_string<'a>(field: &str, value: &'a KdlValue) -> Result<&'a str, ConfigError> {
    value
        .as_string()
        .ok_or_else(|| invalid(field, "expected string"))
}

fn expect_bool(field: &str, value: &KdlValue) -> Result<bool, ConfigError> {
    value
        .as_bool()
        .ok_or_else(|| invalid(field, "expected boolean (#true or #false)"))
}

fn expect_u32(field: &str, value: &KdlValue) -> Result<u32, ConfigError> {
    let raw = value
        .as_integer()
        .ok_or_else(|| invalid(field, "expected non-negative integer"))?;
    u32::try_from(raw).map_err(|_| invalid(field, format!("integer `{raw}` out of range for u32")))
}

fn expect_i32(field: &str, value: &KdlValue) -> Result<i32, ConfigError> {
    let raw = value
        .as_integer()
        .ok_or_else(|| invalid(field, "expected integer"))?;
    i32::try_from(raw).map_err(|_| invalid(field, format!("integer `{raw}` out of range for i32")))
}

fn expect_u64(field: &str, value: &KdlValue) -> Result<u64, ConfigError> {
    let raw = value
        .as_integer()
        .ok_or_else(|| invalid(field, "expected non-negative integer"))?;
    u64::try_from(raw).map_err(|_| invalid(field, format!("integer `{raw}` out of range for u64")))
}

fn expect_f64(field: &str, value: &KdlValue) -> Result<f64, ConfigError> {
    let val = match value {
        KdlValue::Float(f) => *f,
        KdlValue::Integer(i) => *i as f64,
        _ => return Err(invalid(field, "expected number")),
    };
    if !val.is_finite() {
        return Err(invalid(field, "expected finite number"));
    }
    Ok(val)
}

fn parse_bar_position(field: &str, value: &KdlValue) -> Result<BarPosition, ConfigError> {
    let s = expect_string(field, value)?;
    match s {
        "top" => Ok(BarPosition::Top),
        "bottom" => Ok(BarPosition::Bottom),
        _ => Err(invalid(field, format!("expected \"top\" or \"bottom\", got `{s}`"))),
    }
}

fn ensure_no_children(node: &KdlNode, field: &str) -> Result<(), ConfigError> {
    if node.children().is_some() {
        return Err(invalid(field, "unexpected child block"));
    }
    Ok(())
}

fn parse_bar_node(node: &KdlNode, bar: &mut BarConfig) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("bar", "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "position" => bar.position = parse_bar_position("bar.position", entry.value())?,
            "height" => bar.height = expect_u32("bar.height", entry.value())?,
            "radius" => bar.radius = expect_u32("bar.radius", entry.value())?,
            other => {
                return Err(invalid(
                    format!("bar.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            match child.name().value() {
                "left" => bar.left = parse_bar_section(child, "bar.left")?,
                "center" => bar.center = parse_bar_section(child, "bar.center")?,
                "right" => bar.right = parse_bar_section(child, "bar.right")?,
                other => {
                    return Err(invalid(
                        format!("bar.{other}"),
                        format!("unknown bar child node `{other}`"),
                    ));
                }
            }
        }
    }

    Ok(())
}

fn parse_bar_section(node: &KdlNode, field: &str) -> Result<Vec<BarModule>, ConfigError> {
    let mut modules = Vec::new();

    for entry in node.entries() {
        if let Some(prop) = entry.name() {
            return Err(invalid(
                format!("{field}.{}", prop.value()),
                format!("unexpected property `{}`", prop.value()),
            ));
        }
        let name = expect_string(field, entry.value())?;
        modules.push(parse_bar_module_shorthand(name, field)?);
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            modules.push(parse_bar_module_node(child, field)?);
        }
    }

    Ok(modules)
}

fn parse_bar_module_shorthand(name: &str, field: &str) -> Result<BarModule, ConfigError> {
    match normalize_key(name).as_str() {
        "tray" => Ok(BarModule::Tray),
        "workspaces" => Ok(BarModule::Workspaces {
            count: None,
            preview_enabled: true,
            preview_live: true,
            card_width: 248,
        }),
        "title" => Ok(BarModule::Title),
        "media" => Ok(BarModule::Media),
        "stats" => Ok(BarModule::Stats {
            interval_ms: None,
            quantize: true,
            show_cpu: true,
            show_memory: true,
            show_temp: true,
            show_net: true,
        }),
        "audio" => Ok(BarModule::Audio { step: 3 }),
        "battery" => Ok(BarModule::Battery { warn_below: 20 }),
        "clock" => Ok(BarModule::Clock { format: "%H:%M".to_string() }),
        "control_center" => Ok(BarModule::ControlCenter),
        "drives" => Ok(BarModule::Drives),
        "pill" => Ok(BarModule::Pill { spacing: 12, children: Vec::new() }),
        _ => Err(invalid(field, format!("unknown bar module `{name}`"))),
    }
}

fn parse_bar_module_node(node: &KdlNode, parent_field: &str) -> Result<BarModule, ConfigError> {
    let raw_name = node.name().value();
    let field = format!("{parent_field}.{raw_name}");
    match normalize_key(raw_name).as_str() {
        "tray" => {
            ensure_no_entries(node, &field)?;
            ensure_no_children(node, &field)?;
            Ok(BarModule::Tray)
        }
        "title" => {
            ensure_no_entries(node, &field)?;
            ensure_no_children(node, &field)?;
            Ok(BarModule::Title)
        }
        "media" => {
            ensure_no_entries(node, &field)?;
            ensure_no_children(node, &field)?;
            Ok(BarModule::Media)
        }
        "control_center" => {
            ensure_no_entries(node, &field)?;
            ensure_no_children(node, &field)?;
            Ok(BarModule::ControlCenter)
        }
        "drives" => {
            ensure_no_entries(node, &field)?;
            ensure_no_children(node, &field)?;
            Ok(BarModule::Drives)
        }
        "workspaces" => parse_workspaces_node(node, &field),
        "stats" => parse_stats_node(node, &field),
        "audio" => parse_audio_node(node, &field),
        "battery" => parse_battery_node(node, &field),
        "clock" => parse_clock_node(node, &field),
        "pill" => parse_pill_node(node, &field),
        _ => Err(invalid(field, format!("unknown bar module `{raw_name}`"))),
    }
}

fn ensure_no_entries(node: &KdlNode, field: &str) -> Result<(), ConfigError> {
    if !node.entries().is_empty() {
        return Err(invalid(field, "unexpected arguments or properties"));
    }
    Ok(())
}

fn parse_workspaces_node(node: &KdlNode, field: &str) -> Result<BarModule, ConfigError> {
    let mut count = None;
    let mut preview_enabled = true;
    let mut preview_live = true;
    let mut card_width = 248;

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid(field, "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "count" => count = Some(expect_u32(&format!("{field}.count"), entry.value())?),
            other => {
                return Err(invalid(
                    format!("{field}.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            if child.name().value() != "preview" {
                return Err(invalid(
                    format!("{field}.{}", child.name().value()),
                    format!("unknown child node `{}`", child.name().value()),
                ));
            }
            let preview_field = format!("{field}.preview");
            ensure_no_children(child, &preview_field)?;
            for entry in child.entries() {
                let Some(prop) = entry.name() else {
                    return Err(invalid(&preview_field, "unexpected positional argument"));
                };
                match normalize_key(prop.value()).as_str() {
                    "enabled" => {
                        preview_enabled =
                            expect_bool(&format!("{preview_field}.enabled"), entry.value())?
                    }
                    "live" => {
                        preview_live = expect_bool(&format!("{preview_field}.live"), entry.value())?
                    }
                    "card_width" => {
                        card_width =
                            expect_u32(&format!("{preview_field}.card_width"), entry.value())?
                    }
                    other => {
                        return Err(invalid(
                            format!("{preview_field}.{other}"),
                            format!("unknown property `{}`", prop.value()),
                        ));
                    }
                }
            }
        }
    }

    Ok(BarModule::Workspaces { count, preview_enabled, preview_live, card_width })
}

fn parse_stats_node(node: &KdlNode, field: &str) -> Result<BarModule, ConfigError> {
    let mut interval_ms = None;
    let mut quantize = true;
    let mut show_cpu = true;
    let mut show_memory = true;
    let mut show_temp = true;
    let mut show_net = true;

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid(field, "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "interval_ms" => {
                interval_ms = Some(expect_u32(&format!("{field}.interval_ms"), entry.value())?)
            }
            "quantize" => quantize = expect_bool(&format!("{field}.quantize"), entry.value())?,
            other => {
                return Err(invalid(
                    format!("{field}.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            if child.name().value() != "metrics" {
                return Err(invalid(
                    format!("{field}.{}", child.name().value()),
                    format!("unknown child node `{}`", child.name().value()),
                ));
            }
            let metrics_field = format!("{field}.metrics");
            ensure_no_children(child, &metrics_field)?;
            show_cpu = false;
            show_memory = false;
            show_temp = false;
            show_net = false;

            for entry in child.entries() {
                if let Some(prop) = entry.name() {
                    return Err(invalid(
                        format!("{metrics_field}.{}", prop.value()),
                        format!("unexpected property `{}`", prop.value()),
                    ));
                }
                let metric = expect_string(&metrics_field, entry.value())?;
                match metric {
                    "cpu" => show_cpu = true,
                    "memory" => show_memory = true,
                    "temp" => show_temp = true,
                    "net" => show_net = true,
                    _ => {
                        return Err(invalid(&metrics_field, format!("unknown metric `{metric}`")));
                    }
                }
            }
        }
    }

    Ok(BarModule::Stats {
        interval_ms,
        quantize,
        show_cpu,
        show_memory,
        show_temp,
        show_net,
    })
}

fn parse_audio_node(node: &KdlNode, field: &str) -> Result<BarModule, ConfigError> {
    ensure_no_children(node, field)?;
    let mut step = 3;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid(field, "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "step" => step = expect_u32(&format!("{field}.step"), entry.value())?,
            other => {
                return Err(invalid(
                    format!("{field}.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }
    Ok(BarModule::Audio { step })
}

fn parse_battery_node(node: &KdlNode, field: &str) -> Result<BarModule, ConfigError> {
    ensure_no_children(node, field)?;
    let mut warn_below = 20;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid(field, "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "warn_below" => warn_below = expect_u32(&format!("{field}.warn_below"), entry.value())?,
            other => {
                return Err(invalid(
                    format!("{field}.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }
    Ok(BarModule::Battery { warn_below })
}

fn parse_clock_node(node: &KdlNode, field: &str) -> Result<BarModule, ConfigError> {
    ensure_no_children(node, field)?;
    let mut format = "%H:%M".to_string();
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid(field, "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "format" => {
                format = expect_string(&format!("{field}.format"), entry.value())?.to_string()
            }
            other => {
                return Err(invalid(
                    format!("{field}.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }
    Ok(BarModule::Clock { format })
}

fn parse_pill_node(node: &KdlNode, field: &str) -> Result<BarModule, ConfigError> {
    let mut spacing = 12;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid(field, "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "spacing" => spacing = expect_u32(&format!("{field}.spacing"), entry.value())?,
            other => {
                return Err(invalid(
                    format!("{field}.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    let mut children_mods = Vec::new();
    if let Some(children) = node.children() {
        for child in children.nodes() {
            children_mods.push(parse_bar_module_node(child, field)?);
        }
    }

    Ok(BarModule::Pill { spacing, children: children_mods })
}

fn parse_theme_node(node: &KdlNode, theme: &mut ThemeConfig) -> Result<(), ConfigError> {
    let mut preset_override = None;
    let mut font_override = None;
    let mut text_rendering_override = None;

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("theme", "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "preset" => {
                let s = expect_string("theme.preset", entry.value())?;
                let preset = match normalize_key(s).as_str() {
                    "clear_navy" => ThemePreset::ClearNavy,
                    "graphite_ice" => ThemePreset::GraphiteIce,
                    "tokyo_night" => ThemePreset::TokyoNight,
                    _ => {
                        return Err(invalid("theme.preset", format!("unknown theme preset `{s}`")));
                    }
                };
                preset_override = Some(preset);
            }
            "font" => {
                font_override = Some(expect_string("theme.font", entry.value())?.to_string());
            }
            "text_rendering" => {
                let s = expect_string("theme.text-rendering", entry.value())?;
                let mode = match normalize_key(s).as_str() {
                    "coretext" => TextRenderingMode::CoreText,
                    "oled" | "balanced" => TextRenderingMode::Oled,
                    "accurate" => TextRenderingMode::Accurate,
                    "stock" => TextRenderingMode::Stock,
                    _ => {
                        return Err(invalid(
                            "theme.text-rendering",
                            format!(
                                "unknown text-rendering mode `{s}`; expected \"coretext\", \"oled\", \"accurate\", or \"stock\""
                            ),
                        ));
                    }
                };
                text_rendering_override = Some(mode);
            }
            other => {
                return Err(invalid(
                    format!("theme.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    if let Some(preset) = preset_override {
        let prev_font = theme.font.clone();
        let prev_text_rendering = theme.text_rendering;
        *theme = ThemeConfig::from_preset(preset);
        theme.font = prev_font;
        theme.text_rendering = prev_text_rendering;
    }
    if let Some(font) = font_override {
        theme.font = font;
    }
    if let Some(mode) = text_rendering_override {
        theme.text_rendering = mode;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let child_name = child.name().value();
            let field = format!("theme.{child_name}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected hex color argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional hex color argument"));
            }
            let color_str = expect_string(&field, first.value())?;
            let color = parse_hex_rgba(color_str).map_err(|err| match err {
                ConfigError::InvalidValue { message, .. } => invalid(&field, message),
                other => other,
            })?;

            match normalize_key(child_name).as_str() {
                "background" => theme.background = color,
                "surface" => theme.surface = color,
                "accent" => theme.accent = color,
                "text" => theme.text = color,
                "secondary_text" => theme.secondary_text = color,
                "muted" => theme.muted = color,
                "highlight" => theme.highlight = color,
                "danger" => theme.danger = color,
                "success" => theme.success = color,
                _ => {
                    return Err(invalid(field, format!("unknown theme child node `{child_name}`")));
                }
            }
        }
    }

    Ok(())
}

fn parse_wallpaper_node(node: &KdlNode) -> Result<WallpaperMode, ConfigError> {
    let mut mode: Option<String> = None;
    let mut path: Option<PathBuf> = None;

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("wallpaper", "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "mode" => {
                mode = Some(expect_string("wallpaper.mode", entry.value())?.to_string());
            }
            "path" => {
                let p = expect_string("wallpaper.path", entry.value())?;
                if p.is_empty() {
                    return Err(invalid("wallpaper.path", "path cannot be empty"));
                }
                path = Some(PathBuf::from(p));
            }
            other => {
                return Err(invalid(
                    format!("wallpaper.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    let mode_str = mode.as_deref().unwrap_or("gradient");
    match mode_str {
        "gradient" => {
            if path.is_some() {
                return Err(invalid(
                    "wallpaper.path",
                    "`path` is not valid when mode is \"gradient\"",
                ));
            }
            let mut colors = Vec::new();
            let mut has_colors_node = false;
            if let Some(children) = node.children() {
                for child in children.nodes() {
                    if child.name().value() != "colors" {
                        return Err(invalid(
                            format!("wallpaper.{}", child.name().value()),
                            format!("unknown child node `{}`", child.name().value()),
                        ));
                    }
                    has_colors_node = true;
                    ensure_no_children(child, "wallpaper.colors")?;
                    for entry in child.entries() {
                        if let Some(prop) = entry.name() {
                            return Err(invalid(
                                format!("wallpaper.colors.{}", prop.value()),
                                format!("unexpected property `{}`", prop.value()),
                            ));
                        }
                        let s = expect_string("wallpaper.colors", entry.value())?;
                        let color = parse_hex_rgba(s).map_err(|err| match err {
                            ConfigError::InvalidValue { message, .. } => {
                                invalid("wallpaper.colors", message)
                            }
                            other => other,
                        })?;
                        colors.push(color);
                    }
                    if colors.is_empty() {
                        return Err(invalid(
                            "wallpaper.colors",
                            "at least one gradient color is required",
                        ));
                    }
                }
            }
            if has_colors_node {
                Ok(WallpaperMode::Gradient(colors))
            } else {
                Ok(WallpaperMode::default())
            }
        }
        "image" => {
            ensure_no_children(node, "wallpaper")?;
            let path = path
                .ok_or_else(|| invalid("wallpaper.path", "missing `path` for image wallpaper"))?;
            Ok(WallpaperMode::Image(path))
        }
        "directory" => {
            ensure_no_children(node, "wallpaper")?;
            let path = path.ok_or_else(|| {
                invalid("wallpaper.path", "missing `path` for directory wallpaper")
            })?;
            Ok(WallpaperMode::Directory(path))
        }
        other => Err(invalid("wallpaper.mode", format!("unknown wallpaper mode `{other}`"))),
    }
}

fn parse_output_node(node: &KdlNode) -> Result<OutputOverride, ConfigError> {
    let mut entries = node.entries().iter();
    let Some(first) = entries.next() else {
        return Err(invalid("output", "expected output connector name"));
    };
    if first.name().is_some() || entries.next().is_some() {
        return Err(invalid("output", "expected a single positional connector name argument"));
    }
    let name = expect_string("output", first.value())?;
    if name.is_empty() {
        return Err(invalid("output", "connector name cannot be empty"));
    }

    let mut bar_position = None;
    let mut bar_height = None;

    if let Some(children) = node.children() {
        for child in children.nodes() {
            if child.name().value() != "bar" {
                return Err(invalid(
                    format!("output.{name}.{}", child.name().value()),
                    format!("unknown child node `{}`", child.name().value()),
                ));
            }
            let bar_field = format!("output.{name}.bar");
            ensure_no_children(child, &bar_field)?;
            for entry in child.entries() {
                let Some(prop) = entry.name() else {
                    return Err(invalid(&bar_field, "unexpected positional argument"));
                };
                match normalize_key(prop.value()).as_str() {
                    "position" => {
                        bar_position = Some(parse_bar_position(
                            &format!("{bar_field}.position"),
                            entry.value(),
                        )?);
                    }
                    "height" => {
                        bar_height =
                            Some(expect_u32(&format!("{bar_field}.height"), entry.value())?);
                    }
                    other => {
                        return Err(invalid(
                            format!("{bar_field}.{other}"),
                            format!("unknown property `{}`", prop.value()),
                        ));
                    }
                }
            }
        }
    }

    Ok(OutputOverride { name: name.to_string(), bar_position, bar_height })
}

fn parse_animations_node(
    node: &KdlNode,
    animations: &mut AnimationsConfig,
) -> Result<(), ConfigError> {
    ensure_no_children(node, "animations")?;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("animations", "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "style" => {
                let s = expect_string("animations.style", entry.value())?;
                match s.trim().to_ascii_lowercase().as_str() {
                    "smooth" => animations.style = AnimationStyle::Smooth,
                    "spring" => animations.style = AnimationStyle::Spring,
                    _ => {
                        log::warn!("unknown animations.style `{s}`, keeping `smooth`");
                        animations.style = AnimationStyle::Smooth;
                    }
                }
            }
            other => {
                return Err(invalid(
                    format!("animations.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }
    Ok(())
}

fn parse_launcher_node(node: &KdlNode, launcher: &mut LauncherConfig) -> Result<(), ConfigError> {
    ensure_no_children(node, "launcher")?;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("launcher", "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "layout" => {
                let s = expect_string("launcher.layout", entry.value())?;
                launcher.layout = match s.trim().to_ascii_lowercase().as_str() {
                    "palette" => LauncherLayout::Palette,
                    "split" => LauncherLayout::Split,
                    "bento" => LauncherLayout::Bento,
                    "minimal" => LauncherLayout::Minimal,
                    _ => {
                        return Err(invalid(
                            "launcher.layout",
                            format!(
                                "expected \"palette\", \"split\", \"bento\", or \"minimal\", got `{s}`"
                            ),
                        ));
                    }
                };
            }
            "terminal" => {
                let s = expect_string("launcher.terminal", entry.value())?;
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(invalid("launcher.terminal", "terminal command must not be empty"));
                }
                launcher.terminal = Some(trimmed.to_string());
            }
            "max_results" => {
                let v = expect_u32("launcher.max_results", entry.value())?;
                if !(1..=50).contains(&v) {
                    return Err(invalid(
                        "launcher.max_results",
                        format!("expected integer in 1..=50, got {v}"),
                    ));
                }
                launcher.max_results = v;
            }
            "show_actions" => {
                launcher.show_actions = expect_bool("launcher.show_actions", entry.value())?;
            }
            other => {
                return Err(invalid(
                    format!("launcher.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }
    Ok(())
}

fn parse_switcher_node(node: &KdlNode, switcher: &mut SwitcherConfig) -> Result<(), ConfigError> {
    ensure_no_children(node, "switcher")?;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("switcher", "unexpected positional argument"));
        };
        match normalize_key(prop.value()).as_str() {
            "style" => {
                let s = expect_string("switcher.style", entry.value())?;
                switcher.style = match s.trim().to_ascii_lowercase().as_str() {
                    "strip" => SwitcherStyle::Strip,
                    "dock" => SwitcherStyle::Dock,
                    "carousel" => SwitcherStyle::Carousel,
                    _ => {
                        return Err(invalid(
                            "switcher.style",
                            format!("expected \"strip\", \"dock\", or \"carousel\", got `{s}`"),
                        ));
                    }
                };
            }
            "card_width" => {
                let v = expect_u32("switcher.card_width", entry.value())?;
                if !(140..=360).contains(&v) {
                    return Err(invalid(
                        "switcher.card_width",
                        format!("expected integer in 140..=360, got {v}"),
                    ));
                }
                switcher.card_width = v;
            }
            "animation" => {
                let s = expect_string("switcher.animation", entry.value())?;
                switcher.animation = match s.trim().to_ascii_lowercase().as_str() {
                    "lift" => SwitcherAnimation::Lift,
                    "glide" => SwitcherAnimation::Glide,
                    "both" => SwitcherAnimation::Both,
                    _ => {
                        return Err(invalid(
                            "switcher.animation",
                            format!("expected \"lift\", \"glide\", or \"both\", got `{s}`"),
                        ));
                    }
                };
            }
            other => {
                return Err(invalid(
                    format!("switcher.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }
    Ok(())
}

fn parse_bounded_u32(
    field: &str,
    value: &KdlValue,
    min: u32,
    max: u32,
) -> Result<u32, ConfigError> {
    let v = expect_u32(field, value)?;
    if !(min..=max).contains(&v) {
        return Err(invalid(field, format!("expected integer in {min}..={max}, got {v}")));
    }
    Ok(v)
}

fn parse_notification_app_rule_node(node: &KdlNode) -> Result<NotificationAppRule, ConfigError> {
    ensure_no_children(node, "notifications.app")?;

    let mut positional = Vec::new();
    for entry in node.entries() {
        if entry.name().is_none() {
            positional.push(entry.value());
        }
    }
    if positional.len() != 1 {
        return Err(invalid(
            "notifications.app",
            format!("expected exactly 1 positional argument, got {}", positional.len()),
        ));
    }
    let raw_name = expect_string("notifications.app", positional[0])?;
    let app_name = raw_name.trim().to_string();
    if app_name.is_empty() {
        return Err(invalid("notifications.app", "app name must not be empty"));
    }

    let mut mode = NotificationAppMode::Default;
    let mut bypass_dnd = false;
    let mut sound = None;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        match normalize_key(prop.value()).as_str() {
            "mode" => {
                let s = expect_string("notifications.app.mode", entry.value())?;
                mode = match s.trim().to_ascii_lowercase().as_str() {
                    "default" => NotificationAppMode::Default,
                    "silent" => NotificationAppMode::Silent,
                    "blocked" => NotificationAppMode::Blocked,
                    _ => {
                        return Err(invalid(
                            "notifications.app.mode",
                            format!("expected \"default\", \"silent\", or \"blocked\", got `{s}`"),
                        ));
                    }
                };
            }
            "bypass_dnd" => {
                bypass_dnd = expect_bool("notifications.app.bypass_dnd", entry.value())?;
            }
            "sound" => {
                sound = Some(expect_bool("notifications.app.sound", entry.value())?);
            }
            other => {
                return Err(invalid(
                    format!("notifications.app.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    Ok(NotificationAppRule { app_name, mode, bypass_dnd, sound })
}

fn parse_notifications_node(
    node: &KdlNode,
    notif: &mut NotificationsConfig,
) -> Result<(), ConfigError> {
    ensure_no_entries(node, "notifications")?;
    let Some(children) = node.children() else {
        return Ok(());
    };

    for child in children.nodes() {
        let raw_name = child.name().value();
        if normalize_key(raw_name) == "app" {
            let rule = parse_notification_app_rule_node(child)?;
            if let Some(existing) = notif
                .app_rules
                .iter_mut()
                .find(|r| r.app_name.eq_ignore_ascii_case(&rule.app_name))
            {
                *existing = rule;
            } else {
                notif.app_rules.push(rule);
            }
            continue;
        }

        let field = format!("notifications.{raw_name}");
        ensure_no_children(child, &field)?;

        let entries = child.entries();
        if entries.len() != 1 || entries[0].name().is_some() {
            return Err(invalid(&field, "expected exactly 1 positional argument"));
        }
        let value = entries[0].value();

        match normalize_key(raw_name).as_str() {
            "enabled" => notif.enabled = expect_bool(&field, value)?,
            "position" => {
                let s = expect_string(&field, value)?;
                notif.position = match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
                    "auto" => NotificationPosition::Auto,
                    "top-right" => NotificationPosition::TopRight,
                    "top-left" => NotificationPosition::TopLeft,
                    "top-center" => NotificationPosition::TopCenter,
                    "bottom-right" => NotificationPosition::BottomRight,
                    "bottom-left" => NotificationPosition::BottomLeft,
                    "bottom-center" => NotificationPosition::BottomCenter,
                    _ => {
                        return Err(invalid(
                            &field,
                            format!(
                                "expected \"auto\", \"top-right\", \"top-left\", \"top-center\", \"bottom-right\", \"bottom-left\", or \"bottom-center\", got `{s}`"
                            ),
                        ));
                    }
                };
            }
            "monitor" => {
                let s = expect_string(&field, value)?;
                notif.monitor = match s.trim().to_ascii_lowercase().as_str() {
                    "primary" => NotificationMonitor::Primary,
                    "focused" => NotificationMonitor::Focused,
                    _ => {
                        return Err(invalid(
                            &field,
                            format!("expected \"primary\" or \"focused\", got `{s}`"),
                        ));
                    }
                };
            }
            "width" => notif.width = parse_bounded_u32(&field, value, 240, 600)?,
            "max_visible" => notif.max_visible = parse_bounded_u32(&field, value, 1, 8)?,
            "history_limit" => notif.history_limit = parse_bounded_u32(&field, value, 0, 200)?,
            "timeout_low_ms" => notif.timeout_low_ms = parse_bounded_u32(&field, value, 0, 60_000)?,
            "timeout_normal_ms" => {
                notif.timeout_normal_ms = parse_bounded_u32(&field, value, 0, 60_000)?
            }
            "critical_bypass_dnd" => notif.critical_bypass_dnd = expect_bool(&field, value)?,
            "silence_in_fullscreen" => notif.silence_in_fullscreen = expect_bool(&field, value)?,
            "show_countdown" => notif.show_countdown = expect_bool(&field, value)?,
            "hide_body" => notif.hide_body = expect_bool(&field, value)?,
            "pause_on_hover" => notif.pause_on_hover = expect_bool(&field, value)?,
            "lock_screen" => {
                let s = expect_string(&field, value)?;
                notif.lock_screen = match s.trim().to_ascii_lowercase().as_str() {
                    "off" => LockScreenNotificationMode::Off,
                    "private" => LockScreenNotificationMode::Private,
                    "full" => LockScreenNotificationMode::Full,
                    _ => {
                        return Err(invalid(
                            &field,
                            format!("expected \"off\", \"private\", or \"full\", got `{s}`"),
                        ));
                    }
                };
            }
            "sound_enabled" => notif.sound_enabled = expect_bool(&field, value)?,
            "sound_preset" => {
                let s = expect_string(&field, value)?;
                notif.sound_preset = match s.trim().to_ascii_lowercase().as_str() {
                    "subtle" => NotificationSoundPreset::Subtle,
                    "chime" => NotificationSoundPreset::Chime,
                    "pop" => NotificationSoundPreset::Pop,
                    "custom" => NotificationSoundPreset::Custom,
                    _ => {
                        return Err(invalid(
                            &field,
                            format!(
                                "expected \"subtle\", \"chime\", \"pop\", or \"custom\", got `{s}`"
                            ),
                        ));
                    }
                };
            }
            "sound_file" => {
                let s = expect_string(&field, value)?;
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(invalid(&field, "sound file path must not be empty"));
                }
                notif.sound_file = Some(PathBuf::from(trimmed));
            }
            "sound_volume" => notif.sound_volume = parse_bounded_u32(&field, value, 0, 100)?,
            _ => {
                return Err(invalid(&field, format!("unknown child node `{raw_name}`")));
            }
        }
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum DevicesField {
    AutoMount,
    AutoOpen,
    FileManager,
    Terminal,
    NotifyStorage,
    NotifyMonitors,
    NotifyUsbAudio,
    AutoSwitchUsbAudio,
    NotifyMtp,
    NotifyGamepads,
}

fn parse_devices_field(key: &str) -> Option<DevicesField> {
    match key {
        "auto_mount" => Some(DevicesField::AutoMount),
        "auto_open" => Some(DevicesField::AutoOpen),
        "file_manager" => Some(DevicesField::FileManager),
        "terminal" => Some(DevicesField::Terminal),
        "notify_storage" => Some(DevicesField::NotifyStorage),
        "notify_monitors" => Some(DevicesField::NotifyMonitors),
        "notify_usb_audio" => Some(DevicesField::NotifyUsbAudio),
        "auto_switch_usb_audio" => Some(DevicesField::AutoSwitchUsbAudio),
        "notify_mtp" => Some(DevicesField::NotifyMtp),
        "notify_gamepads" => Some(DevicesField::NotifyGamepads),
        _ => None,
    }
}

fn parse_non_empty_command(field: &str, value: &KdlValue) -> Result<String, ConfigError> {
    let s = expect_string(field, value)?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(invalid(field, "command must not be empty"));
    }
    Ok(trimmed.to_string())
}

fn apply_devices_setting(
    setting: DevicesField,
    field: &str,
    value: &KdlValue,
    devices: &mut DevicesConfig,
) -> Result<(), ConfigError> {
    match setting {
        DevicesField::AutoMount => {
            devices.auto_mount = expect_bool(field, value)?;
        }
        DevicesField::AutoOpen => {
            devices.auto_open = expect_bool(field, value)?;
        }
        DevicesField::FileManager => {
            devices.file_manager = Some(parse_non_empty_command(field, value)?);
        }
        DevicesField::Terminal => {
            devices.terminal = Some(parse_non_empty_command(field, value)?);
        }
        DevicesField::NotifyStorage => {
            devices.notify_storage = expect_bool(field, value)?;
        }
        DevicesField::NotifyMonitors => {
            devices.notify_monitors = expect_bool(field, value)?;
        }
        DevicesField::NotifyUsbAudio => {
            devices.notify_usb_audio = expect_bool(field, value)?;
        }
        DevicesField::AutoSwitchUsbAudio => {
            devices.auto_switch_usb_audio = expect_bool(field, value)?;
        }
        DevicesField::NotifyMtp => {
            devices.notify_mtp = expect_bool(field, value)?;
        }
        DevicesField::NotifyGamepads => {
            devices.notify_gamepads = expect_bool(field, value)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct DeviceRuleDraft {
    on: Option<DeviceRuleEvent>,
    category: Option<DeviceRuleCategory>,
    vid_pid: Option<String>,
    label: Option<String>,
    uuid: Option<String>,
    run: Option<Vec<String>>,
    allow_when_locked: bool,
    cooldown_ms: u64,
}

fn parse_device_rule_event(field: &str, value: &KdlValue) -> Result<DeviceRuleEvent, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().as_str() {
        "plug" => Ok(DeviceRuleEvent::Plug),
        "unplug" => Ok(DeviceRuleEvent::Unplug),
        "mount" => Ok(DeviceRuleEvent::Mount),
        "unmount" => Ok(DeviceRuleEvent::Unmount),
        _ => Err(invalid(
            field,
            format!("expected \"plug\", \"unplug\", \"mount\", or \"unmount\", got `{s}`"),
        )),
    }
}

fn parse_device_rule_category(
    field: &str,
    value: &KdlValue,
) -> Result<DeviceRuleCategory, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().as_str() {
        "storage" => Ok(DeviceRuleCategory::Storage),
        "mtp" => Ok(DeviceRuleCategory::Mtp),
        "camera" => Ok(DeviceRuleCategory::Camera),
        "audio" => Ok(DeviceRuleCategory::Audio),
        "gamepad" => Ok(DeviceRuleCategory::Gamepad),
        "monitor" => Ok(DeviceRuleCategory::Monitor),
        "usb" => Ok(DeviceRuleCategory::Usb),
        _ => Err(invalid(
            field,
            format!(
                "expected \"storage\", \"mtp\", \"camera\", \"audio\", \"gamepad\", \"monitor\", or \"usb\", got `{s}`"
            ),
        )),
    }
}

fn parse_vid_pid(field: &str, value: &KdlValue) -> Result<String, ConfigError> {
    let s = expect_string(field, value)?.trim();
    let Some((vid, pid)) = s.split_once(':') else {
        return Err(invalid(field, format!("expected `vvvv:pppp` hex pair, got `{s}`")));
    };
    if vid.len() != 4
        || pid.len() != 4
        || !vid.bytes().all(|b| b.is_ascii_hexdigit())
        || !pid.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid(field, format!("expected `vvvv:pppp` hex pair, got `{s}`")));
    }
    Ok(format!("{}:{}", vid.to_ascii_lowercase(), pid.to_ascii_lowercase()))
}

fn parse_non_empty_rule_value(field: &str, value: &KdlValue) -> Result<String, ConfigError> {
    let s = expect_string(field, value)?;
    if s.trim().is_empty() {
        return Err(invalid(field, "value must not be empty"));
    }
    Ok(s.to_string())
}

fn apply_device_rule_scalar(
    key: &str,
    field: &str,
    value: &KdlValue,
    draft: &mut DeviceRuleDraft,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "on" => draft.on = Some(parse_device_rule_event(field, value)?),
        "category" => draft.category = Some(parse_device_rule_category(field, value)?),
        "vid_pid" => draft.vid_pid = Some(parse_vid_pid(field, value)?),
        "label" => draft.label = Some(parse_non_empty_rule_value(field, value)?),
        "uuid" => draft.uuid = Some(parse_non_empty_rule_value(field, value)?.trim().to_string()),
        "allow_when_locked" => draft.allow_when_locked = expect_bool(field, value)?,
        "cooldown_ms" => draft.cooldown_ms = expect_u64(field, value)?,
        "run" if is_property => {
            return Err(invalid(
                field,
                "`run` must be a child node `run \"cmd\" \"arg1\" ...`, not a property",
            ));
        }
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_device_rule_run_node(node: &KdlNode) -> Result<Vec<String>, ConfigError> {
    let field = "devices.rule.run";
    ensure_no_children(node, field)?;
    let mut argv = Vec::new();
    for entry in node.entries() {
        if let Some(prop) = entry.name() {
            return Err(invalid(
                field,
                format!("unexpected named property `{}` on `run`", prop.value()),
            ));
        }
        let arg = expect_string(field, entry.value())?;
        argv.push(arg.to_string());
    }
    if argv.is_empty() {
        return Err(invalid(field, "`run` requires at least one command argument"));
    }
    if argv[0].trim().is_empty() {
        return Err(invalid(field, "`run` command executable must not be empty"));
    }
    Ok(argv)
}

fn parse_device_rule_node(node: &KdlNode) -> Result<DeviceRule, ConfigError> {
    let mut draft = DeviceRuleDraft {
        cooldown_ms: DEFAULT_DEVICE_RULE_COOLDOWN_MS,
        ..Default::default()
    };

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("devices.rule", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("devices.rule.{key}");
        apply_device_rule_scalar(&key, &field, entry.value(), &mut draft, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            if key == "run" {
                draft.run = Some(parse_device_rule_run_node(child)?);
                continue;
            }
            let field = format!("devices.rule.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_device_rule_scalar(&key, &field, first.value(), &mut draft, false)?;
        }
    }

    let Some(on) = draft.on else {
        return Err(invalid("devices.rule.on", "missing required `on` event"));
    };
    let Some(run) = draft.run else {
        return Err(invalid("devices.rule.run", "missing required `run` command"));
    };
    if draft.category.is_none()
        && draft.vid_pid.is_none()
        && draft.label.is_none()
        && draft.uuid.is_none()
    {
        return Err(invalid(
            "devices.rule",
            "rule must specify at least one match predicate (`category`, `vid-pid`, `label`, or `uuid`)",
        ));
    }

    Ok(DeviceRule {
        on,
        category: draft.category,
        vid_pid: draft.vid_pid,
        label: draft.label,
        uuid: draft.uuid,
        run,
        allow_when_locked: draft.allow_when_locked,
        cooldown_ms: draft.cooldown_ms,
    })
}

fn parse_devices_node(node: &KdlNode, devices: &mut DevicesConfig) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("devices", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("devices.{key}");
        let Some(setting) = parse_devices_field(&key) else {
            return Err(invalid(field, format!("unknown property `{}`", prop.value())));
        };
        apply_devices_setting(setting, &field, entry.value(), devices)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            if key == "rule" {
                devices.rules.push(parse_device_rule_node(child)?);
                continue;
            }
            let field = format!("devices.{key}");
            let Some(setting) = parse_devices_field(&key) else {
                return Err(invalid(field, format!("unknown child node `{raw_key}`")));
            };
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_devices_setting(setting, &field, first.value(), devices)?;
        }
    }

    Ok(())
}

fn parse_lid_close_action(
    field: &str,
    value: &KdlValue,
    allow_hibernate: bool,
) -> Result<LidCloseAction, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "ignore" => Ok(LidCloseAction::Ignore),
        "lock" => Ok(LidCloseAction::Lock),
        "power-off-outputs" => Ok(LidCloseAction::PowerOffOutputs),
        "suspend" => Ok(LidCloseAction::Suspend),
        "hibernate" if allow_hibernate => Ok(LidCloseAction::Hibernate),
        "hybrid-sleep" if allow_hibernate => Ok(LidCloseAction::HybridSleep),
        _ if allow_hibernate => Err(invalid(
            field,
            format!(
                "expected \"ignore\", \"lock\", \"power-off-outputs\", \"suspend\", \"hibernate\", or \"hybrid-sleep\", got `{s}`"
            ),
        )),
        _ => Err(invalid(
            field,
            format!(
                "expected \"ignore\", \"lock\", \"power-off-outputs\", or \"suspend\", got `{s}`"
            ),
        )),
    }
}

fn parse_critical_battery_action(
    field: &str,
    value: &KdlValue,
) -> Result<CriticalBatteryAction, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "ignore" => Ok(CriticalBatteryAction::Ignore),
        "suspend" => Ok(CriticalBatteryAction::Suspend),
        "hibernate" => Ok(CriticalBatteryAction::Hibernate),
        "hybrid-sleep" => Ok(CriticalBatteryAction::HybridSleep),
        "poweroff" | "power-off" => Ok(CriticalBatteryAction::PowerOff),
        _ => Err(invalid(
            field,
            format!(
                "expected \"ignore\", \"suspend\", \"hibernate\", \"hybrid-sleep\", or \"poweroff\", got `{s}`"
            ),
        )),
    }
}

fn apply_power_setting(
    key: &str,
    field: &str,
    value: &KdlValue,
    power: &mut PowerConfig,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "lid_close_ac" => power.lid_close_ac = parse_lid_close_action(field, value, false)?,
        "lid_close_battery" => {
            power.lid_close_battery = parse_lid_close_action(field, value, true)?;
        }
        "ignore_lid_when_docked" => power.ignore_lid_when_docked = expect_bool(field, value)?,
        "lock_before_suspend" => power.lock_before_suspend = expect_bool(field, value)?,
        "low_battery_percent" => {
            power.low_battery_percent = parse_bounded_u32(field, value, 5, 50)? as u8;
        }
        "critical_battery_percent" => {
            power.critical_battery_percent = parse_bounded_u32(field, value, 3, 40)? as u8;
        }
        "critical_action_percent" => {
            power.critical_action_percent = parse_bounded_u32(field, value, 2, 30)? as u8;
        }
        "critical_battery_action" => {
            power.critical_battery_action = parse_critical_battery_action(field, value)?;
        }
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_power_node(node: &KdlNode, power: &mut PowerConfig) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("power", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("power.{key}");
        apply_power_setting(&key, &field, entry.value(), power, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            let field = format!("power.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_power_setting(&key, &field, first.value(), power, false)?;
        }
    }

    if !(power.low_battery_percent > power.critical_battery_percent
        && power.critical_battery_percent > power.critical_action_percent)
    {
        return Err(invalid(
            "power",
            format!(
                "battery thresholds must satisfy low ({}) > critical ({}) > action ({})",
                power.low_battery_percent,
                power.critical_battery_percent,
                power.critical_action_percent,
            ),
        ));
    }

    Ok(())
}

fn apply_resource_alerts_setting(
    key: &str,
    field: &str,
    value: &KdlValue,
    cfg: &mut ResourceAlertsConfig,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "enabled" => cfg.enabled = expect_bool(field, value)?,
        "notifications" => cfg.notifications = expect_bool(field, value)?,
        "cpu_warn_pct" => cfg.cpu_warn_pct = parse_bounded_u32(field, value, 1, 100)? as u8,
        "cpu_crit_pct" => cfg.cpu_crit_pct = parse_bounded_u32(field, value, 1, 100)? as u8,
        "cpu_psi_crit_avg10" => {
            cfg.cpu_psi_crit_avg10 = parse_bounded_u32(field, value, 0, 100)? as u8;
        }
        "ram_warn_pct" => cfg.ram_warn_pct = parse_bounded_u32(field, value, 1, 100)? as u8,
        "ram_crit_pct" => cfg.ram_crit_pct = parse_bounded_u32(field, value, 1, 100)? as u8,
        "ram_psi_crit_avg10" => {
            cfg.ram_psi_crit_avg10 = parse_bounded_u32(field, value, 0, 100)? as u8;
        }
        "ram_swap_crit_pct" => {
            cfg.ram_swap_crit_pct = parse_bounded_u32(field, value, 0, 100)? as u8;
        }
        "temp_warn_c" => cfg.temp_warn_c = parse_bounded_u32(field, value, 1, 130)? as u16,
        "temp_crit_c" => cfg.temp_crit_c = parse_bounded_u32(field, value, 1, 130)? as u16,
        "sustained_secs" => {
            let secs = expect_u64(field, value)?;
            if secs < 1 {
                return Err(invalid(field, format!("expected integer >= 1, got {secs}")));
            }
            cfg.sustained_secs = secs;
        }
        "cooldown_secs" => {
            let secs = expect_u64(field, value)?;
            if secs < 10 {
                return Err(invalid(field, format!("expected integer >= 10, got {secs}")));
            }
            cfg.cooldown_secs = secs;
        }
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_resource_alerts_node(
    node: &KdlNode,
    cfg: &mut ResourceAlertsConfig,
) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("resource_alerts", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("resource_alerts.{key}");
        apply_resource_alerts_setting(&key, &field, entry.value(), cfg, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            let field = format!("resource_alerts.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_resource_alerts_setting(&key, &field, first.value(), cfg, false)?;
        }
    }

    if !(0 < cfg.cpu_warn_pct && cfg.cpu_warn_pct < cfg.cpu_crit_pct && cfg.cpu_crit_pct <= 100) {
        return Err(invalid(
            "resource_alerts",
            format!(
                "CPU thresholds must satisfy 0 < warn ({}) < crit ({}) <= 100",
                cfg.cpu_warn_pct, cfg.cpu_crit_pct
            ),
        ));
    }
    if !(0 < cfg.ram_warn_pct && cfg.ram_warn_pct < cfg.ram_crit_pct && cfg.ram_crit_pct <= 100) {
        return Err(invalid(
            "resource_alerts",
            format!(
                "RAM thresholds must satisfy 0 < warn ({}) < crit ({}) <= 100",
                cfg.ram_warn_pct, cfg.ram_crit_pct
            ),
        ));
    }
    if !(cfg.cpu_psi_crit_avg10 <= 100
        && cfg.ram_psi_crit_avg10 <= 100
        && cfg.ram_swap_crit_pct <= 100)
    {
        return Err(invalid("resource_alerts", "PSI and swap thresholds must be <= 100"));
    }
    if !(0 < cfg.temp_warn_c && cfg.temp_warn_c < cfg.temp_crit_c && cfg.temp_crit_c <= 130) {
        return Err(invalid(
            "resource_alerts",
            format!(
                "temperature thresholds must satisfy 0 < warn ({}) < crit ({}) <= 130",
                cfg.temp_warn_c, cfg.temp_crit_c
            ),
        ));
    }
    if !(cfg.sustained_secs >= 1 && cfg.cooldown_secs >= 10) {
        return Err(invalid(
            "resource_alerts",
            "sustained_secs must be >= 1 and cooldown_secs must be >= 10",
        ));
    }

    Ok(())
}

fn parse_osd_position(field: &str, value: &KdlValue) -> Result<OsdPosition, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "bottom-center" => Ok(OsdPosition::BottomCenter),
        "top-center" => Ok(OsdPosition::TopCenter),
        "center" => Ok(OsdPosition::Center),
        _ => Err(invalid(
            field,
            format!("expected \"bottom-center\", \"top-center\", or \"center\", got `{s}`"),
        )),
    }
}

fn apply_osd_setting(
    key: &str,
    field: &str,
    value: &KdlValue,
    osd: &mut OsdConfig,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "enabled" => osd.enabled = expect_bool(field, value)?,
        "position" => osd.position = parse_osd_position(field, value)?,
        "timeout_ms" => osd.timeout_ms = expect_u32(field, value)?.clamp(300, 10_000),
        "margin" => osd.margin = expect_i32(field, value)?.clamp(0, 256),
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_osd_node(node: &KdlNode, osd: &mut OsdConfig) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("osd", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("osd.{key}");
        apply_osd_setting(&key, &field, entry.value(), osd, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            let field = format!("osd.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_osd_setting(&key, &field, first.value(), osd, false)?;
        }
    }

    Ok(())
}

fn parse_bounded_usize(
    field: &str,
    value: &KdlValue,
    min: usize,
    max: usize,
) -> Result<usize, ConfigError> {
    let raw = expect_u64(field, value)?;
    if !(min as u64..=max as u64).contains(&raw) {
        return Err(invalid(field, format!("expected integer in {min}..={max}, got {raw}")));
    }
    Ok(raw as usize)
}

fn apply_clipboard_setting(
    key: &str,
    field: &str,
    value: &KdlValue,
    clipboard: &mut ClipboardConfig,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "enabled" => clipboard.enabled = expect_bool(field, value)?,
        "max_items" => clipboard.max_items = parse_bounded_usize(field, value, 1, 1000)?,
        "max_image_mb" => clipboard.max_image_mb = parse_bounded_usize(field, value, 1, 256)?,
        "persist" => clipboard.persist = expect_bool(field, value)?,
        "clear_on_lock" => clipboard.clear_on_lock = expect_bool(field, value)?,
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_clipboard_node(
    node: &KdlNode,
    clipboard: &mut ClipboardConfig,
) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("clipboard", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("clipboard.{key}");
        apply_clipboard_setting(&key, &field, entry.value(), clipboard, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            let field = format!("clipboard.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_clipboard_setting(&key, &field, first.value(), clipboard, false)?;
        }
    }

    Ok(())
}

fn parse_week_start(field: &str, value: &KdlValue) -> Result<WeekStart, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().as_str() {
        "monday" => Ok(WeekStart::Monday),
        "sunday" => Ok(WeekStart::Sunday),
        _ => Err(invalid(field, format!("expected \"monday\" or \"sunday\", got `{s}`"))),
    }
}

fn parse_caldav_url(field: &str, value: &KdlValue) -> Result<String, ConfigError> {
    let s = expect_string(field, value)?.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"));
    if rest.is_none_or(|r| r.is_empty()) {
        return Err(invalid(field, "CalDAV `url` must start with `https://` or `http://`"));
    }
    Ok(s.to_string())
}

fn parse_caldav_password_cmd_node(node: &KdlNode) -> Result<Vec<String>, ConfigError> {
    let field = "calendar.caldav.password-cmd";
    ensure_no_children(node, field)?;
    let mut argv = Vec::new();
    for entry in node.entries() {
        if let Some(prop) = entry.name() {
            return Err(invalid(
                field,
                format!("unexpected named property `{}` on `password-cmd`", prop.value()),
            ));
        }
        let arg = expect_string(field, entry.value())?;
        argv.push(arg.to_string());
    }
    if argv.is_empty() {
        return Err(invalid(field, "`password-cmd` requires at least one command argument"));
    }
    if argv[0].trim().is_empty() {
        return Err(invalid(field, "`password-cmd` command executable must not be empty"));
    }
    Ok(argv)
}

#[derive(Default)]
struct CalDavAccountDraft {
    url: Option<String>,
    username: Option<String>,
    password_cmd: Vec<String>,
    label: Option<String>,
}

fn apply_caldav_scalar(
    key: &str,
    field: &str,
    value: &KdlValue,
    draft: &mut CalDavAccountDraft,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "url" => draft.url = Some(parse_caldav_url(field, value)?),
        "username" => draft.username = Some(parse_non_empty_rule_value(field, value)?),
        "label" => draft.label = Some(parse_non_empty_rule_value(field, value)?),
        "password_cmd" if is_property => {
            return Err(invalid(
                "calendar.caldav.password-cmd",
                "`password-cmd` must be a child node `password-cmd \"cmd\" \"arg1\" ...`, not a property",
            ));
        }
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_caldav_node(node: &KdlNode) -> Result<CalDavAccountConfig, ConfigError> {
    let mut draft = CalDavAccountDraft::default();

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("calendar.caldav", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("calendar.caldav.{key}");
        apply_caldav_scalar(&key, &field, entry.value(), &mut draft, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            if key == "password_cmd" {
                draft.password_cmd = parse_caldav_password_cmd_node(child)?;
                continue;
            }
            let field = format!("calendar.caldav.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_caldav_scalar(&key, &field, first.value(), &mut draft, false)?;
        }
    }

    let Some(url) = draft.url else {
        return Err(invalid("calendar.caldav.url", "missing required `url`"));
    };

    Ok(CalDavAccountConfig {
        url,
        username: draft.username,
        password_cmd: draft.password_cmd,
        label: draft.label,
    })
}

fn apply_calendar_setting(
    key: &str,
    field: &str,
    value: &KdlValue,
    calendar: &mut CalendarConfig,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "week_start" => calendar.week_start = parse_week_start(field, value)?,
        "show_week_numbers" => calendar.show_week_numbers = expect_bool(field, value)?,
        "eds_enabled" => calendar.eds_enabled = expect_bool(field, value)?,
        "ics_path" if !is_property => {
            let path = expect_string(field, value)?;
            if path.trim().is_empty() {
                return Err(invalid(field, "ics-path cannot be empty"));
            }
            calendar.ics_paths.push(path.to_string());
        }
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_calendar_node(node: &KdlNode, calendar: &mut CalendarConfig) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("calendar", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("calendar.{key}");
        apply_calendar_setting(&key, &field, entry.value(), calendar, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            if key == "caldav" {
                calendar.caldav.push(parse_caldav_node(child)?);
                continue;
            }
            let field = format!("calendar.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_calendar_setting(&key, &field, first.value(), calendar, false)?;
        }
    }

    Ok(())
}

fn parse_temperature_unit(field: &str, value: &KdlValue) -> Result<TemperatureUnit, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().as_str() {
        "celsius" => Ok(TemperatureUnit::Celsius),
        "fahrenheit" => Ok(TemperatureUnit::Fahrenheit),
        _ => Err(invalid(field, format!("expected \"celsius\" or \"fahrenheit\", got `{s}`"))),
    }
}

fn parse_wind_speed_unit(field: &str, value: &KdlValue) -> Result<WindSpeedUnit, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().as_str() {
        "kmh" => Ok(WindSpeedUnit::Kmh),
        "mph" => Ok(WindSpeedUnit::Mph),
        _ => Err(invalid(field, format!("expected \"kmh\" or \"mph\", got `{s}`"))),
    }
}

fn apply_weather_setting(
    key: &str,
    field: &str,
    value: &KdlValue,
    weather: &mut WeatherConfig,
    lat: &mut Option<f64>,
    lon: &mut Option<f64>,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "enabled" => weather.enabled = expect_bool(field, value)?,
        "latitude" => {
            let v = expect_f64(field, value)?;
            if !(-90.0..=90.0).contains(&v) {
                return Err(invalid(field, format!("expected latitude in -90..=90, got {v}")));
            }
            *lat = Some(v);
        }
        "longitude" => {
            let v = expect_f64(field, value)?;
            if !(-180.0..=180.0).contains(&v) {
                return Err(invalid(field, format!("expected longitude in -180..=180, got {v}")));
            }
            *lon = Some(v);
        }
        "location_name" => {
            let s = expect_string(field, value)?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(invalid(field, "location-name must not be empty"));
            }
            weather.location_name = Some(trimmed.to_string());
        }
        "auto_location" => weather.auto_location = expect_bool(field, value)?,
        "temperature_unit" => weather.temperature_unit = parse_temperature_unit(field, value)?,
        "wind_unit" => weather.wind_unit = parse_wind_speed_unit(field, value)?,
        "show_in_bar" => weather.show_in_bar = expect_bool(field, value)?,
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_weather_node(node: &KdlNode, weather: &mut WeatherConfig) -> Result<(), ConfigError> {
    let mut lat = weather.location.map(|c| c.lat_deg());
    let mut lon = weather.location.map(|c| c.lon_deg());

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("weather", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("weather.{key}");
        apply_weather_setting(&key, &field, entry.value(), weather, &mut lat, &mut lon, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            let field = format!("weather.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_weather_setting(&key, &field, first.value(), weather, &mut lat, &mut lon, false)?;
        }
    }

    match (lat, lon) {
        (Some(la), Some(lo)) => {
            weather.location = GeoCoord::from_degrees(la, lo);
        }
        (Some(_), None) => {
            return Err(invalid("weather.longitude", "longitude is required when latitude is set"));
        }
        (None, Some(_)) => {
            return Err(invalid("weather.latitude", "latitude is required when longitude is set"));
        }
        (None, None) => {}
    }

    Ok(())
}

fn parse_autostart_node(
    node: &KdlNode,
    autostart: &mut AutostartConfig,
) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("autostart", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("autostart.{key}");
        match key.as_str() {
            "enabled" => autostart.enabled = expect_bool(&field, entry.value())?,
            other => {
                return Err(invalid(
                    format!("autostart.{other}"),
                    format!("unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            let field = format!("autostart.{key}");
            match key.as_str() {
                "enabled" => {
                    ensure_no_children(child, &field)?;
                    let mut arg_iter = child.entries().iter();
                    let Some(first) = arg_iter.next() else {
                        return Err(invalid(&field, "expected value argument"));
                    };
                    if first.name().is_some() || arg_iter.next().is_some() {
                        return Err(invalid(&field, "expected single positional value argument"));
                    }
                    autostart.enabled = expect_bool(&field, first.value())?;
                }
                _ => {
                    return Err(invalid(field, format!("unknown child node `{raw_key}`")));
                }
            }
        }
    }

    Ok(())
}

fn parse_recording_container(
    field: &str,
    value: &KdlValue,
) -> Result<RecordingContainer, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().as_str() {
        "mp4" => Ok(RecordingContainer::Mp4),
        "mkv" => Ok(RecordingContainer::Mkv),
        "webm" => Ok(RecordingContainer::Webm),
        _ => Err(invalid(field, format!("expected \"mp4\", \"mkv\", or \"webm\", got `{s}`"))),
    }
}

fn parse_recording_audio(field: &str, value: &KdlValue) -> Result<AudioCaptureMode, ConfigError> {
    let s = expect_string(field, value)?;
    match s.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(AudioCaptureMode::None),
        "system" => Ok(AudioCaptureMode::SystemMonitor),
        "mic" => Ok(AudioCaptureMode::Microphone),
        "both" => Ok(AudioCaptureMode::Both),
        _ => Err(invalid(
            field,
            format!("expected \"none\", \"system\", \"mic\", or \"both\", got `{s}`"),
        )),
    }
}

fn apply_recording_setting(
    key: &str,
    field: &str,
    value: &KdlValue,
    recording: &mut RecordingUserConfig,
    is_property: bool,
) -> Result<(), ConfigError> {
    match key {
        "output_dir" => {
            let s = expect_string(field, value)?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(invalid(field, "recording output-dir must not be empty"));
            }
            recording.output_dir = Some(PathBuf::from(trimmed));
        }
        "container" => recording.container = parse_recording_container(field, value)?,
        "fps" => recording.fps = parse_bounded_u32(field, value, 0, 240)?,
        "audio" => recording.audio = parse_recording_audio(field, value)?,
        "paint_cursors" => recording.paint_cursors = expect_bool(field, value)?,
        other => {
            let kind = if is_property { "property" } else { "child node" };
            return Err(invalid(field, format!("unknown {kind} `{other}`")));
        }
    }
    Ok(())
}

fn parse_recording_node(
    node: &KdlNode,
    recording: &mut RecordingUserConfig,
) -> Result<(), ConfigError> {
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            return Err(invalid("recording", "unexpected positional argument"));
        };
        let key = normalize_key(prop.value());
        let field = format!("recording.{key}");
        apply_recording_setting(&key, &field, entry.value(), recording, true)?;
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let raw_key = child.name().value();
            let key = normalize_key(raw_key);
            let field = format!("recording.{key}");
            ensure_no_children(child, &field)?;

            let mut arg_iter = child.entries().iter();
            let Some(first) = arg_iter.next() else {
                return Err(invalid(&field, "expected value argument"));
            };
            if first.name().is_some() || arg_iter.next().is_some() {
                return Err(invalid(&field, "expected single positional value argument"));
            }
            apply_recording_setting(&key, &field, first.value(), recording, false)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::{
            fs,
            time::{SystemTime, UNIX_EPOCH},
        },
    };

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tema-shell-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn default_config_matches_clear_navy_palette() {
        let cfg = ShellConfig::default();

        assert_eq!(cfg.theme.preset, ThemePreset::ClearNavy);
        assert_eq!(cfg.theme.font, "JetBrainsMono Nerd Font");
        assert_eq!(cfg.animations.style, AnimationStyle::Smooth);
        assert_eq!(cfg.theme.background, Rgba::rgb(0x14, 0x19, 0x23));
        assert_eq!(cfg.theme.surface, Rgba::rgb(0x1D, 0x25, 0x34));
        assert_eq!(cfg.theme.accent, Rgba::rgb(0x2E, 0x3E, 0x59));
        assert_eq!(cfg.theme.text, Rgba::rgb(0xE6, 0xED, 0xF7));
        assert_eq!(cfg.theme.secondary_text, Rgba::rgb(0xB7, 0xC5, 0xDB));
        assert_eq!(cfg.theme.muted, Rgba::rgb(0x7C, 0x8D, 0xA8));
        assert_eq!(cfg.theme.highlight, Rgba::rgb(0x6B, 0xA4, 0xFF));
        assert_eq!(cfg.theme.danger, Rgba::rgb(0xF0, 0x6A, 0x6A));
        assert_eq!(cfg.theme.success, Rgba::rgb(0x5E, 0xD3, 0xA1));

        assert_eq!(cfg.bar.position, BarPosition::Bottom);
        assert_eq!(cfg.bar.height, 38);
        assert_eq!(cfg.bar.radius, 8);
        assert_eq!(
            cfg.wallpaper,
            WallpaperMode::Gradient(vec![
                Rgba::rgb(0x16, 0x3D, 0x57),
                Rgba::rgb(0x0E, 0x24, 0x36),
                Rgba::rgb(0x0A, 0x14, 0x1E),
            ])
        );
    }

    #[test]
    fn parse_kdl_shorthand_and_nested_bar_modules() {
        let kdl = r##"
            bar position="top" height=42 radius=12 {
                left "tray" "title" "drives"
                center {
                    workspaces count=8 {
                        preview enabled=#true live=#false card-width=300
                    }
                }
                right {
                    drives
                    stats interval_ms=500 {
                        metrics "cpu" "temp"
                    }
                    pill spacing=8 {
                        audio step=5
                        battery warn-below=15
                    }
                    clock format="%Y-%m-%d %H:%M"
                    control-center
                }
            }
        "##;

        let cfg = parse_kdl(kdl).expect("valid KDL");
        assert_eq!(cfg.bar.position, BarPosition::Top);
        assert_eq!(cfg.bar.height, 42);
        assert_eq!(cfg.bar.radius, 12);
        assert_eq!(cfg.bar.left, vec![BarModule::Tray, BarModule::Title, BarModule::Drives]);
        assert_eq!(
            cfg.bar.center,
            vec![BarModule::Workspaces {
                count: Some(8),
                preview_enabled: true,
                preview_live: false,
                card_width: 300,
            }]
        );
        assert_eq!(
            cfg.bar.right,
            vec![
                BarModule::Drives,
                BarModule::Stats {
                    interval_ms: Some(500),
                    quantize: true,
                    show_cpu: true,
                    show_memory: false,
                    show_temp: true,
                    show_net: false,
                },
                BarModule::Pill {
                    spacing: 8,
                    children: vec![
                        BarModule::Audio { step: 5 },
                        BarModule::Battery { warn_below: 15 },
                    ],
                },
                BarModule::Clock { format: "%Y-%m-%d %H:%M".to_string() },
                BarModule::ControlCenter,
            ]
        );
    }

    #[test]
    fn parse_stats_node_defaults_to_adaptive_quantized_and_accepts_overrides() {
        let default_cfg = parse_kdl(
            r#"
            bar {
                right "stats"
            }
            "#,
        )
        .expect("shorthand stats");
        assert_eq!(
            default_cfg.bar.right,
            vec![BarModule::Stats {
                interval_ms: None,
                quantize: true,
                show_cpu: true,
                show_memory: true,
                show_temp: true,
                show_net: true,
            }]
        );

        let node_defaults = parse_kdl(
            r#"
            bar {
                right {
                    stats
                }
            }
            "#,
        )
        .expect("node stats with defaults");
        assert_eq!(node_defaults.bar.right, default_cfg.bar.right);

        let overrides = parse_kdl(
            r#"
            bar {
                left {
                    stats interval_ms=500 quantize=#false
                }
                right {
                    stats interval-ms=2500 quantize=#true {
                        metrics "cpu" "net"
                    }
                }
            }
            "#,
        )
        .expect("stats with overrides");
        assert_eq!(
            overrides.bar.left,
            vec![BarModule::Stats {
                interval_ms: Some(500),
                quantize: false,
                show_cpu: true,
                show_memory: true,
                show_temp: true,
                show_net: true,
            }]
        );
        assert_eq!(
            overrides.bar.right,
            vec![BarModule::Stats {
                interval_ms: Some(2500),
                quantize: true,
                show_cpu: true,
                show_memory: false,
                show_temp: false,
                show_net: true,
            }]
        );

        let err = parse_kdl(
            r#"
            bar {
                right {
                    stats quantize="yes"
                }
            }
            "#,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }));
    }

    #[test]
    fn parse_kdl_theme_preset_with_color_override() {
        let kdl = r##"
            theme preset="tokyo_night" font="Inter" {
                background "#11223380"
                secondary-text "#ABCDEF"
            }
            wallpaper mode="gradient" {
                colors "#010203" "#040506FF"
            }
        "##;

        let cfg = parse_kdl(kdl).expect("valid KDL");
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg.theme.font, "Inter");
        assert_eq!(cfg.theme.background, Rgba::new(0x11, 0x22, 0x33, 0x80));
        assert_eq!(cfg.theme.secondary_text, Rgba::rgb(0xAB, 0xCD, 0xEF));
        // Unmodified colors match TokyoNight preset.
        assert_eq!(cfg.theme.surface, Rgba::rgb(0x24, 0x28, 0x3B));
        assert_eq!(cfg.theme.highlight, Rgba::rgb(0x7A, 0xA2, 0xF7));
        assert_eq!(
            cfg.wallpaper,
            WallpaperMode::Gradient(
                vec![Rgba::rgb(0x01, 0x02, 0x03), Rgba::rgb(0x04, 0x05, 0x06),]
            )
        );
    }

    #[test]
    fn parse_kdl_output_override_applies_to_matching_connector() {
        let kdl = r#"
            bar position="bottom" height=38
            output "eDP-1" {
                bar position="top" height=44
            }
            output "DP-1" {
                bar height=32
            }
        "#;

        let cfg = parse_kdl(kdl).expect("valid KDL");
        let edp = cfg.bar_for_output(Some("eDP-1"));
        assert_eq!(edp.position, BarPosition::Top);
        assert_eq!(edp.height, 44);

        let dp1 = cfg.bar_for_output(Some("DP-1"));
        assert_eq!(dp1.position, BarPosition::Bottom);
        assert_eq!(dp1.height, 32);

        let other = cfg.bar_for_output(Some("HDMI-A-1"));
        assert_eq!(other.position, BarPosition::Bottom);
        assert_eq!(other.height, 38);

        let none = cfg.bar_for_output(None);
        assert_eq!(none, cfg.bar);
    }

    #[test]
    fn parse_kdl_reports_line_and_column_on_syntax_error() {
        let kdl = "bar position=\"top\"\n  theme {\n";
        let err = parse_kdl(kdl).expect_err("syntax error expected");
        match err {
            ConfigError::Syntax { line, column, message } => {
                assert_eq!(line, 2);
                assert_eq!(column, 9);
                assert!(!message.is_empty());
            }
            other => panic!("expected ConfigError::Syntax, got {other:?}"),
        }
    }

    #[test]
    fn parse_kdl_rejects_invalid_color_and_unknown_node() {
        let bad_color = r##"
            theme {
                background "#12345"
            }
        "##;
        assert!(matches!(parse_kdl(bad_color), Err(ConfigError::InvalidValue { .. })));
        assert!(matches!(parse_hex_rgba("#+12233"), Err(ConfigError::InvalidValue { .. })));

        let unknown_node = r#"
            unknown-section foo="bar"
        "#;
        assert!(matches!(parse_kdl(unknown_node), Err(ConfigError::InvalidValue { .. })));
    }

    #[test]
    fn config_watcher_detects_direct_write_and_atomic_rename() {
        let dir = unique_temp_dir("watcher");
        let cfg_path = dir.join("config.kdl");
        fs::write(&cfg_path, "bar position=\"bottom\"\n").expect("write initial");

        let mut watcher = ConfigWatcher::new(cfg_path.clone()).expect("init watcher");
        assert!(watcher.as_raw_fd() >= 0);
        assert!(!watcher.drain_changed());

        // Unrelated file change must not trigger.
        let other = dir.join("unrelated.txt");
        fs::write(&other, "ignore me").expect("write other");
        assert!(!watcher.drain_changed());

        // Direct write to target file triggers CLOSE_WRITE.
        fs::write(&cfg_path, "bar position=\"top\"\n").expect("direct write");
        assert!(watcher.drain_changed());
        assert!(!watcher.drain_changed());

        // Atomic editor save (write temp file + rename over target) triggers MOVED_TO.
        let tmp_path = dir.join(".config.kdl.tmp");
        fs::write(&tmp_path, "bar position=\"bottom\"\n").expect("write temp");
        fs::rename(&tmp_path, &cfg_path).expect("atomic rename");
        assert!(watcher.drain_changed());
        assert!(!watcher.drain_changed());

        // Relative single-segment path normalizes empty parent to "." without error,
        // and missing parent dir succeeds without watch descriptor.
        let rel_watcher = ConfigWatcher::new(PathBuf::from("config.kdl"));
        assert!(rel_watcher.is_ok());

        let missing_watcher = ConfigWatcher::new(dir.join("missing-subdir").join("config.kdl"));
        assert!(missing_watcher.is_ok());
        assert!(!missing_watcher.unwrap().drain_changed());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_path_returns_default_when_missing() {
        let missing = PathBuf::from("/nonexistent-tema-shell-test-dir/config.kdl");
        let cfg = load_from_path(&missing).expect("missing file falls back to default");
        assert_eq!(cfg, ShellConfig::default());
    }

    #[test]
    fn parse_kdl_wallpaper_modes_and_preset_variants() {
        let img_kdl = r#"
            theme preset="graphite-ice"
            wallpaper mode="image" path="/usr/share/wallpapers/bg.png"
            bar {
                left "workspaces" "stats" "audio" "battery" "clock" "media" "control_center"
            }
        "#;
        let cfg = parse_kdl(img_kdl).expect("valid image wallpaper KDL");
        assert_eq!(cfg.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg.theme.background, Rgba::rgb(0x18, 0x1A, 0x1F));
        assert_eq!(
            cfg.wallpaper,
            WallpaperMode::Image(PathBuf::from("/usr/share/wallpapers/bg.png"))
        );
        assert_eq!(cfg.bar.left.len(), 7);
        assert_eq!(cfg.bar.left.last(), Some(&BarModule::ControlCenter));

        let dir_kdl = r#"
            wallpaper mode="directory" path="/usr/share/wallpapers"
        "#;
        let dir_cfg = parse_kdl(dir_kdl).expect("valid directory wallpaper KDL");
        assert_eq!(
            dir_cfg.wallpaper,
            WallpaperMode::Directory(PathBuf::from("/usr/share/wallpapers"))
        );

        let missing_path = r#"wallpaper mode="image""#;
        assert!(matches!(parse_kdl(missing_path), Err(ConfigError::InvalidValue { .. })));
    }

    #[test]
    fn config_parses_animations_style_smooth_and_spring() {
        assert_eq!(ShellConfig::default().animations.style, AnimationStyle::Smooth);

        let smooth_cfg = parse_kdl(r#"animations style="smooth""#).expect("smooth KDL");
        assert_eq!(smooth_cfg.animations.style, AnimationStyle::Smooth);

        let spring_cfg = parse_kdl(r#"animations style="spring""#).expect("spring KDL");
        assert_eq!(spring_cfg.animations.style, AnimationStyle::Spring);

        let unknown_cfg =
            parse_kdl(r#"animations style="elastic""#).expect("unknown style falls back");
        assert_eq!(unknown_cfg.animations.style, AnimationStyle::Smooth);
    }

    #[test]
    fn launcher_defaults_when_omitted() {
        let cfg = ShellConfig::default();
        assert_eq!(
            cfg.launcher,
            LauncherConfig {
                layout: LauncherLayout::Palette,
                terminal: None,
                max_results: 8,
                show_actions: true,
            }
        );

        let parsed = parse_kdl("").expect("empty KDL");
        assert_eq!(parsed.launcher, LauncherConfig::default());
    }

    #[test]
    fn launcher_parses_all_layouts_and_properties() {
        for (raw, expected) in [
            ("palette", LauncherLayout::Palette),
            ("Split", LauncherLayout::Split),
            (" bento ", LauncherLayout::Bento),
            ("MINIMAL", LauncherLayout::Minimal),
        ] {
            let kdl = format!("launcher layout=\"{raw}\"");
            let cfg = parse_kdl(&kdl).expect("valid launcher layout");
            assert_eq!(cfg.launcher.layout, expected);
        }

        let kdl = r#"
            launcher layout="bento" terminal="  alacritty -e  " max-results=12 show-actions=#false
        "#;
        let cfg = parse_kdl(kdl).expect("valid launcher config");
        assert_eq!(cfg.launcher.layout, LauncherLayout::Bento);
        assert_eq!(cfg.launcher.terminal.as_deref(), Some("alacritty -e"));
        assert_eq!(cfg.launcher.max_results, 12);
        assert!(!cfg.launcher.show_actions);

        let snake_kdl = r#"
            launcher max_results=50 show_actions=#true
        "#;
        let snake_cfg = parse_kdl(snake_kdl).expect("valid snake_case launcher config");
        assert_eq!(snake_cfg.launcher.max_results, 50);
        assert!(snake_cfg.launcher.show_actions);
    }

    #[test]
    fn launcher_rejects_invalid_layout_bounds_empty_terminal_and_children() {
        assert!(matches!(
            parse_kdl(r#"launcher layout="grid""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "launcher.layout"
        ));
        assert!(matches!(
            parse_kdl(r#"launcher max-results=0"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "launcher.max_results"
        ));
        assert!(matches!(
            parse_kdl(r#"launcher max-results=51"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "launcher.max_results"
        ));
        assert!(matches!(
            parse_kdl(r#"launcher terminal="   ""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "launcher.terminal"
        ));
        assert!(matches!(
            parse_kdl("launcher {\n foo\n}"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "launcher"
        ));
        assert!(matches!(
            parse_kdl(r#"launcher "positional""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "launcher"
        ));
        assert!(matches!(
            parse_kdl(r#"launcher unknown-prop=#true"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "launcher.unknown_prop"
        ));
    }

    #[test]
    fn switcher_defaults_to_strip_and_200px() {
        let cfg = ShellConfig::default();
        assert_eq!(
            cfg.switcher,
            SwitcherConfig {
                style: SwitcherStyle::Strip,
                card_width: 200,
                animation: SwitcherAnimation::Lift,
            }
        );

        let parsed = parse_kdl("").expect("empty KDL");
        assert_eq!(parsed.switcher, SwitcherConfig::default());
    }

    #[test]
    fn switcher_animation_defaults_to_lift_and_parses_all_variants() {
        assert_eq!(ShellConfig::default().switcher.animation, SwitcherAnimation::Lift);

        for (raw, expected) in [
            ("lift", SwitcherAnimation::Lift),
            ("Glide", SwitcherAnimation::Glide),
            (" both ", SwitcherAnimation::Both),
        ] {
            let kdl = format!("switcher animation=\"{raw}\"");
            let cfg = parse_kdl(&kdl).expect("valid switcher animation");
            assert_eq!(cfg.switcher.animation, expected);
        }

        assert!(matches!(
            parse_kdl(r#"switcher animation="bounce""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "switcher.animation"
        ));
    }

    #[test]
    fn parses_switcher_style_and_card_width() {
        for (raw, expected) in [
            ("strip", SwitcherStyle::Strip),
            ("Dock", SwitcherStyle::Dock),
            (" carousel ", SwitcherStyle::Carousel),
        ] {
            let kdl = format!("switcher style=\"{raw}\"");
            let cfg = parse_kdl(&kdl).expect("valid switcher style");
            assert_eq!(cfg.switcher.style, expected);
        }

        let cfg = parse_kdl(r#"switcher style="dock" card-width=240"#).expect("valid switcher");
        assert_eq!(cfg.switcher.style, SwitcherStyle::Dock);
        assert_eq!(cfg.switcher.card_width, 240);

        let min_cfg = parse_kdl("switcher card_width=140").expect("min card_width");
        assert_eq!(min_cfg.switcher.card_width, 140);

        let max_cfg = parse_kdl("switcher card-width=360").expect("max card_width");
        assert_eq!(max_cfg.switcher.card_width, 360);
    }

    #[test]
    fn rejects_invalid_switcher_style_and_card_width_bounds() {
        assert!(matches!(
            parse_kdl(r#"switcher style="grid""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "switcher.style"
        ));
        assert!(matches!(
            parse_kdl("switcher card-width=100"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "switcher.card_width"
        ));
        assert!(matches!(
            parse_kdl("switcher card-width=400"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "switcher.card_width"
        ));
        assert!(matches!(
            parse_kdl("switcher {\n foo\n}"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "switcher"
        ));
        assert!(matches!(
            parse_kdl(r#"switcher "positional""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "switcher"
        ));
        assert!(matches!(
            parse_kdl(r#"switcher unknown-prop=#true"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "switcher.unknown_prop"
        ));
    }

    #[test]
    fn config_watcher_watches_missing_parent_dir_and_symlink_target() {
        let base = std::env::temp_dir().join(format!(
            "tema-shell-watcher-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).expect("create base temp dir");

        // 1. Missing parent directory created after ConfigWatcher::new.
        let nested_dir = base.join("tema-shell");
        let cfg_path = nested_dir.join("config.kdl");
        let mut watcher = ConfigWatcher::new(cfg_path.clone()).expect("init watcher");
        assert!(!watcher.drain_changed());

        std::fs::create_dir_all(&nested_dir).expect("create nested dir");
        std::fs::write(&cfg_path, "bar position=\"top\"\n").expect("write initial config");
        assert!(watcher.drain_changed(), "watcher should detect config created in new parent dir");

        // Subsequent edits in the newly watched parent dir must also be detected.
        let tmp_path = nested_dir.join(".config.kdl.tmp");
        std::fs::write(&tmp_path, "bar position=\"bottom\"\n").expect("write tmp");
        std::fs::rename(&tmp_path, &cfg_path).expect("atomic rename");
        assert!(watcher.drain_changed(), "watcher should detect atomic rename after upgrade");

        // 2. Symlink pointing into another directory.
        let target_dir = base.join("dotfiles");
        std::fs::create_dir_all(&target_dir).expect("create target dir");
        let target_file = target_dir.join("shell.kdl");
        std::fs::write(&target_file, "theme preset=\"clear_navy\"\n").expect("write target");
        let link_dir = base.join("link-dir");
        std::fs::create_dir_all(&link_dir).expect("create link dir");
        let link_path = link_dir.join("config.kdl");
        std::os::unix::fs::symlink(&target_file, &link_path).expect("create symlink");

        let mut sym_watcher = ConfigWatcher::new(link_path).expect("init symlink watcher");
        assert!(!sym_watcher.drain_changed());
        let target_tmp = target_dir.join(".shell.kdl.tmp");
        std::fs::write(&target_tmp, "theme preset=\"tokyo_night\"\n").expect("write target tmp");
        std::fs::rename(&target_tmp, &target_file).expect("rename target");
        assert!(
            sym_watcher.drain_changed(),
            "watcher should detect atomic rename on symlink target"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_unified_kdl_extracts_shell_block_and_ignores_compositor_sections() {
        let unified = r#"
            general {
                outer-gap 12
            }
            animations {
                duration-ms 180
            }
            output "eDP-1" {
                scale 1.5
            }
            binds {
                Mod+Return { spawn "foot"; }
            }
            shell {
                theme preset="tokyo_night"
                bar position="top" height=42
                switcher style="dock"
            }
        "#;

        let (cfg, saw_shell) = parse_unified_kdl(unified).expect("valid unified KDL");
        assert!(saw_shell);
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg.bar.position, BarPosition::Top);
        assert_eq!(cfg.bar.height, 42);
        assert_eq!(cfg.switcher.style, SwitcherStyle::Dock);

        let (no_shell_cfg, no_shell) =
            parse_unified_kdl("general { outer-gap 8 }\n").expect("unified without shell");
        assert!(!no_shell);
        assert_eq!(no_shell_cfg, ShellConfig::default());

        assert!(matches!(
            parse_unified_kdl("shell preset=\"tokyo_night\""),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "shell"
        ));
        assert!(matches!(
            parse_unified_kdl("shell"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "shell"
        ));
    }

    #[test]
    fn load_unified_from_path_follows_includes_later_overrides_earlier() {
        let dir = unique_temp_dir("unified-include");
        let base_path = dir.join("base.kdl");
        let root_path = dir.join("config.kdl");

        fs::write(
            &base_path,
            r#"
                shell {
                    theme preset="graphite_ice"
                    bar height=40
                }
            "#,
        )
        .expect("write base");

        fs::write(
            &root_path,
            r#"
                include "base.kdl"
                include "missing.kdl" optional=#true
                shell {
                    bar height=48
                }
            "#,
        )
        .expect("write root");

        let (cfg, saw_shell) = load_unified_from_path(&root_path).expect("load unified");
        assert!(saw_shell);
        assert_eq!(cfg.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg.bar.height, 48);

        // Missing root file returns default with saw_shell == false.
        let (missing_cfg, missing_saw) =
            load_unified_from_path(&dir.join("does-not-exist.kdl")).expect("missing root");
        assert!(!missing_saw);
        assert_eq!(missing_cfg, ShellConfig::default());

        // Missing required include returns ConfigError::Io.
        let req_missing_root = dir.join("req-missing.kdl");
        fs::write(&req_missing_root, "include \"absent.kdl\"\n").expect("write req missing");
        assert!(matches!(
            load_unified_from_path(&req_missing_root),
            Err(ConfigError::Io { ref path, .. }) if path == &dir.join("absent.kdl")
        ));

        // Include cycle returns ConfigError::InvalidValue with field == "include".
        let cycle_a = dir.join("cycle-a.kdl");
        let cycle_b = dir.join("cycle-b.kdl");
        fs::write(&cycle_a, "include \"cycle-b.kdl\"\n").expect("write cycle a");
        fs::write(&cycle_b, "include \"cycle-a.kdl\"\n").expect("write cycle b");
        assert!(matches!(
            load_unified_from_path(&cycle_a),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "include"
        ));

        // Depth cap > 16 returns ConfigError::InvalidValue with field == "include".
        let depth_dir = dir.join("depth");
        fs::create_dir_all(&depth_dir).expect("create depth dir");
        for level in 1..=18 {
            let file = depth_dir.join(format!("l{level}.kdl"));
            let content = if level < 18 {
                format!("include \"l{}.kdl\"\n", level + 1)
            } else {
                "shell { bar height=50 }\n".to_string()
            };
            fs::write(&file, content).expect("write depth file");
        }
        assert!(matches!(
            load_unified_from_path(&depth_dir.join("l1.kdl")),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "include"
        ));

        // Malformed include returns ConfigError::InvalidValue with field == "include".
        let bad_include = dir.join("bad-include.kdl");
        for snippet in [
            "include",
            "include \"\"",
            "include 1",
            "include \"a.kdl\" \"b.kdl\"",
            "include \"a.kdl\" unknown=#true",
            "include \"a.kdl\" optional=\"yes\"",
            "include \"a.kdl\" optional=#true optional=#false",
            "include \"a.kdl\" { child; }",
        ] {
            fs::write(&bad_include, snippet).expect("write bad include");
            assert!(
                matches!(
                    load_unified_from_path(&bad_include),
                    Err(ConfigError::InvalidValue { ref field, .. }) if field == "include"
                ),
                "expected invalid include error for `{snippet}`"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_path_handles_legacy_fallback_and_standalone_compat() {
        let dir = unique_temp_dir("legacy-fallback");
        let default_path = dir.join("tema").join("config.kdl");
        let legacy_path = dir.join("tema-shell").join("config.kdl");
        let standalone_path = dir.join("standalone.kdl");

        fs::create_dir_all(default_path.parent().expect("default parent")).expect("mkdir tema");
        fs::create_dir_all(legacy_path.parent().expect("legacy parent")).expect("mkdir legacy");

        fs::write(&legacy_path, "theme preset=\"graphite_ice\"\nbar height=44\n")
            .expect("write legacy");
        fs::write(&standalone_path, "bar position=\"top\" height=36\n").expect("write standalone");

        // (a) Missing unified file falls back to legacy file.
        let cfg_missing = load_from_path_with_paths(&default_path, &default_path, &legacy_path)
            .expect("fallback on missing unified");
        assert_eq!(cfg_missing.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg_missing.bar.height, 44);

        // (b) Unified file without shell { ... } falls back to legacy file.
        fs::write(&default_path, "general { outer-gap 8 }\n").expect("write unified without shell");
        let cfg_no_shell = load_from_path_with_paths(&default_path, &default_path, &legacy_path)
            .expect("fallback when unified has no shell block");
        assert_eq!(cfg_no_shell.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg_no_shell.bar.height, 44);

        // (c) Unified file with shell { ... } does NOT fall back to legacy file.
        fs::write(
            &default_path,
            "general { outer-gap 8 }\nshell {\n    theme preset=\"tokyo_night\"\n}\n",
        )
        .expect("write unified with shell");
        let cfg_with_shell = load_from_path_with_paths(&default_path, &default_path, &legacy_path)
            .expect("unified with shell block");
        assert_eq!(cfg_with_shell.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg_with_shell.bar.height, BarConfig::default().height);

        // (d) Standalone non-default path parses directly.
        let cfg_standalone =
            load_from_path_with_paths(&standalone_path, &default_path, &legacy_path)
                .expect("standalone path");
        assert_eq!(cfg_standalone.bar.position, BarPosition::Top);
        assert_eq!(cfg_standalone.bar.height, 36);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn notifications_defaults_match_spec() {
        let cfg = NotificationsConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.position, NotificationPosition::Auto);
        assert_eq!(cfg.monitor, NotificationMonitor::Primary);
        assert_eq!(cfg.width, 360);
        assert_eq!(cfg.max_visible, 4);
        assert_eq!(cfg.history_limit, 50);
        assert_eq!(cfg.timeout_low_ms, 4_000);
        assert_eq!(cfg.timeout_normal_ms, 5_000);
        assert!(cfg.critical_bypass_dnd);
        assert!(!cfg.silence_in_fullscreen);
        assert!(cfg.show_countdown);
        assert!(!cfg.hide_body);
        assert!(cfg.pause_on_hover);
        assert_eq!(ShellConfig::default().notifications, cfg);
    }

    #[test]
    fn parses_notifications_block_all_fields() {
        let block = r#"
            notifications {
                enabled #false
                position "bottom-left"
                monitor "focused"
                width 480
                max-visible 6
                history-limit 120
                timeout-low-ms 2500
                timeout-normal-ms 8000
                critical-bypass-dnd #false
                silence-in-fullscreen #true
                show-countdown #false
                hide-body #true
                pause-on-hover #false
            }
        "#;

        let check = |cfg: &ShellConfig| {
            let n = &cfg.notifications;
            assert!(!n.enabled);
            assert_eq!(n.position, NotificationPosition::BottomLeft);
            assert_eq!(n.monitor, NotificationMonitor::Focused);
            assert_eq!(n.width, 480);
            assert_eq!(n.max_visible, 6);
            assert_eq!(n.history_limit, 120);
            assert_eq!(n.timeout_low_ms, 2500);
            assert_eq!(n.timeout_normal_ms, 8000);
            assert!(!n.critical_bypass_dnd);
            assert!(n.silence_in_fullscreen);
            assert!(!n.show_countdown);
            assert!(n.hide_body);
            assert!(!n.pause_on_hover);
        };

        let standalone = parse_kdl(block).expect("parse standalone notifications");
        check(&standalone);

        let unified_src = format!("general {{ outer-gap 8 }}\nshell {{\n{block}\n}}\n");
        let (unified, saw_shell) =
            parse_unified_kdl(&unified_src).expect("parse unified notifications");
        assert!(saw_shell);
        check(&unified);

        // Empty notifications node keeps defaults, and underscore position variants are accepted.
        let empty = parse_kdl("notifications\n").expect("empty notifications node");
        assert_eq!(empty.notifications, NotificationsConfig::default());

        let underscore = parse_kdl("notifications { position \"top_center\" }\n")
            .expect("underscore position variant");
        assert_eq!(underscore.notifications.position, NotificationPosition::TopCenter);
    }

    #[test]
    fn rejects_invalid_notifications_values() {
        let invalid_snippets = [
            "notifications enabled=#true",
            "notifications \"arg\"",
            "notifications { enabled }",
            "notifications { enabled #true #false }",
            "notifications { enabled value=#true }",
            "notifications { enabled #true { nested; } }",
            "notifications { width 239 }",
            "notifications { width 601 }",
            "notifications { max-visible 0 }",
            "notifications { max-visible 9 }",
            "notifications { history-limit 201 }",
            "notifications { timeout-low-ms 60001 }",
            "notifications { timeout-normal-ms 60001 }",
            "notifications { position \"center\" }",
            "notifications { monitor \"secondary\" }",
            "notifications { unknown-key #true }",
        ];

        for snippet in invalid_snippets {
            let err = parse_kdl(snippet).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { .. }),
                "expected InvalidValue for `{snippet}`, got {err:?}"
            );
        }
    }

    #[test]
    fn parses_notification_app_rules_and_deduplicates_case_insensitively() {
        let kdl = r#"
            notifications {
                app "Firefox" mode="silent" bypass-dnd=#false
                app "Slack"
                app "Signal" mode="blocked" bypass_dnd=#true
                app "firefox" mode="default" bypass-dnd=#true
            }
        "#;

        let cfg = parse_kdl(kdl).expect("parse app rules");
        assert_eq!(
            cfg.notifications.app_rules,
            vec![
                NotificationAppRule {
                    app_name: "firefox".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: true,
                    sound: None,
                },
                NotificationAppRule {
                    app_name: "Slack".to_string(),
                    mode: NotificationAppMode::Default,
                    bypass_dnd: false,
                    sound: None,
                },
                NotificationAppRule {
                    app_name: "Signal".to_string(),
                    mode: NotificationAppMode::Blocked,
                    bypass_dnd: true,
                    sound: None,
                },
            ]
        );

        let unified = format!("shell {{\n{kdl}\n}}\n");
        let (unified_cfg, saw_shell) =
            parse_unified_kdl(&unified).expect("parse unified app rules");
        assert!(saw_shell);
        assert_eq!(unified_cfg.notifications.app_rules, cfg.notifications.app_rules);

        let invalid_snippets = [
            "notifications { app \"\" mode=\"silent\" }",
            "notifications { app \"   \" }",
            "notifications { app mode=\"silent\" }",
            "notifications { app \"Firefox\" \"Extra\" }",
            "notifications { app 42 }",
            "notifications { app \"Firefox\" mode=\"loud\" }",
            "notifications { app \"Firefox\" bypass-dnd=\"yes\" }",
            "notifications { app \"Firefox\" unknown=#true }",
            "notifications { app \"Firefox\" { nested; } }",
        ];
        for snippet in invalid_snippets {
            let err = parse_kdl(snippet).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { .. }),
                "expected InvalidValue for `{snippet}`, got {err:?}"
            );
        }
    }

    #[test]
    fn parses_notification_sound_fields_and_per_app_sound() {
        let defaults = NotificationsConfig::default();
        assert!(defaults.sound_enabled);
        assert_eq!(defaults.sound_preset, NotificationSoundPreset::Subtle);
        assert_eq!(defaults.sound_file, None);
        assert_eq!(defaults.sound_volume, 70);

        let kdl = r#"
            notifications {
                sound-enabled #false
                sound-preset "chime"
                sound-file "  /usr/share/sounds/chime.ogg  "
                sound-volume 45
                app "Slack" mode="default" bypass-dnd=#false sound=#false
                app "Signal" sound=#true
                app "Firefox"
            }
        "#;

        let check = |cfg: &ShellConfig| {
            assert!(!cfg.notifications.sound_enabled);
            assert_eq!(cfg.notifications.sound_preset, NotificationSoundPreset::Chime);
            assert_eq!(
                cfg.notifications.sound_file,
                Some(PathBuf::from("/usr/share/sounds/chime.ogg"))
            );
            assert_eq!(cfg.notifications.sound_volume, 45);
            assert_eq!(
                cfg.notifications.app_rules,
                vec![
                    NotificationAppRule {
                        app_name: "Slack".to_string(),
                        mode: NotificationAppMode::Default,
                        bypass_dnd: false,
                        sound: Some(false),
                    },
                    NotificationAppRule {
                        app_name: "Signal".to_string(),
                        mode: NotificationAppMode::Default,
                        bypass_dnd: false,
                        sound: Some(true),
                    },
                    NotificationAppRule {
                        app_name: "Firefox".to_string(),
                        mode: NotificationAppMode::Default,
                        bypass_dnd: false,
                        sound: None,
                    },
                ]
            );
        };

        let standalone = parse_kdl(kdl).expect("parse sound fields");
        check(&standalone);

        let unified = format!("shell {{\n{kdl}\n}}\n");
        let (unified_cfg, saw_shell) = parse_unified_kdl(&unified).expect("parse unified sound");
        assert!(saw_shell);
        check(&unified_cfg);

        // `sound-preset "custom"` without `sound-file` is valid; `pop` and boundary volumes work.
        let custom_no_file = parse_kdl(
            r#"
            notifications {
                sound-preset "custom"
                sound-volume 0
            }
            "#,
        )
        .expect("custom preset without sound-file");
        assert_eq!(custom_no_file.notifications.sound_preset, NotificationSoundPreset::Custom);
        assert_eq!(custom_no_file.notifications.sound_file, None);
        assert_eq!(custom_no_file.notifications.sound_volume, 0);

        let pop_full = parse_kdl(
            r#"
            notifications {
                sound-preset "POP"
                sound-volume 100
            }
            "#,
        )
        .expect("pop preset and max volume");
        assert_eq!(pop_full.notifications.sound_preset, NotificationSoundPreset::Pop);
        assert_eq!(pop_full.notifications.sound_volume, 100);

        for snippet in [
            "notifications { sound-volume 101 }",
            "notifications { sound-volume -1 }",
            "notifications { sound-preset \"bell\" }",
            "notifications { sound-file \"\" }",
            "notifications { sound-file \"   \" }",
            "notifications { sound-enabled \"yes\" }",
            "notifications { app \"Slack\" sound=\"no\" }",
        ] {
            let err = parse_kdl(snippet).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { .. }),
                "expected InvalidValue for `{snippet}`, got {err:?}"
            );
        }
    }

    #[test]
    fn parses_lock_screen_notification_mode() {
        let defaults = NotificationsConfig::default();
        assert_eq!(defaults.lock_screen, LockScreenNotificationMode::Private);

        for (raw, expected) in [
            ("off", LockScreenNotificationMode::Off),
            ("private", LockScreenNotificationMode::Private),
            ("full", LockScreenNotificationMode::Full),
            ("  FULL  ", LockScreenNotificationMode::Full),
        ] {
            let kdl = format!("notifications {{\n    lock-screen \"{raw}\"\n}}\n");
            let standalone = parse_kdl(&kdl).expect("parse lock-screen");
            assert_eq!(standalone.notifications.lock_screen, expected);

            let unified_src = format!("shell {{\n{kdl}}}\n");
            let (unified, saw_shell) =
                parse_unified_kdl(&unified_src).expect("parse unified lock-screen");
            assert!(saw_shell);
            assert_eq!(unified.notifications.lock_screen, expected);
        }

        for snippet in [
            "notifications { lock-screen \"summary\" }",
            "notifications { lock-screen #true }",
            "notifications { lock-screen }",
        ] {
            let err = parse_kdl(snippet).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { .. }),
                "expected InvalidValue for `{snippet}`, got {err:?}"
            );
        }
    }

    #[test]
    fn parse_devices_config_unified_and_legacy_with_defaults() {
        let default_cfg = ShellConfig::default();
        assert_eq!(
            default_cfg.devices,
            DevicesConfig {
                auto_mount: false,
                auto_open: false,
                file_manager: None,
                terminal: None,
                notify_storage: true,
                notify_monitors: true,
                notify_usb_audio: true,
                auto_switch_usb_audio: false,
                notify_mtp: true,
                notify_gamepads: true,
                rules: Vec::new(),
            }
        );

        let empty_cfg = parse_kdl("").expect("empty KDL");
        assert_eq!(empty_cfg.devices, DevicesConfig::default());

        let unified = r#"
            shell {
                devices {
                    auto-mount #true
                    auto-open #true
                    file-manager "thunar"
                    terminal "alacritty"
                    notify-storage #false
                    notify-monitors #false
                    notify-usb-audio #false
                    auto-switch-usb-audio #true
                    notify-mtp #false
                    notify-gamepads #false
                }
            }
        "#;
        let (unified_cfg, saw_shell) = parse_unified_kdl(unified).expect("valid unified devices");
        assert!(saw_shell);
        assert_eq!(
            unified_cfg.devices,
            DevicesConfig {
                auto_mount: true,
                auto_open: true,
                file_manager: Some("thunar".to_string()),
                terminal: Some("alacritty".to_string()),
                notify_storage: false,
                notify_monitors: false,
                notify_usb_audio: false,
                auto_switch_usb_audio: true,
                notify_mtp: false,
                notify_gamepads: false,
                rules: Vec::new(),
            }
        );

        let legacy_children = r#"
            devices {
                auto_mount #true
                file_manager "  nautilus  "
                notify_storage #false
                auto_switch_usb_audio #true
                notify_mtp #false
            }
        "#;
        let legacy_cfg = parse_kdl(legacy_children).expect("valid legacy devices children");
        assert_eq!(
            legacy_cfg.devices,
            DevicesConfig {
                auto_mount: true,
                auto_open: false,
                file_manager: Some("nautilus".to_string()),
                terminal: None,
                notify_storage: false,
                notify_monitors: true,
                notify_usb_audio: true,
                auto_switch_usb_audio: true,
                notify_mtp: false,
                notify_gamepads: true,
                rules: Vec::new(),
            }
        );

        let legacy_props = r#"
            devices auto-mount=#true auto-open=#true file-manager="dolphin" terminal="kitty" notify-storage=#false notify-monitors=#false notify-usb-audio=#false auto-switch-usb-audio=#true notify-mtp=#false notify-gamepads=#false
        "#;
        let props_cfg = parse_kdl(legacy_props).expect("valid devices properties");
        assert_eq!(
            props_cfg.devices,
            DevicesConfig {
                auto_mount: true,
                auto_open: true,
                file_manager: Some("dolphin".to_string()),
                terminal: Some("kitty".to_string()),
                notify_storage: false,
                notify_monitors: false,
                notify_usb_audio: false,
                auto_switch_usb_audio: true,
                notify_mtp: false,
                notify_gamepads: false,
                rules: Vec::new(),
            }
        );
    }

    #[test]
    fn parse_devices_config_rejects_unknown_key_and_empty_command() {
        assert!(matches!(
            parse_kdl(r#"devices unknown-prop=#true"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.unknown_prop"
        ));
        assert!(matches!(
            parse_kdl("devices {\n unknown-child #true\n}"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.unknown_child"
        ));
        assert!(matches!(
            parse_kdl(r#"devices { file-manager "   " }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.file_manager"
        ));
        assert!(matches!(
            parse_kdl(r#"devices terminal="""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.terminal"
        ));
        assert!(matches!(
            parse_kdl("devices {\n auto-mount #true {\n nested #false\n }\n}"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.auto_mount"
        ));
        assert!(matches!(
            parse_kdl(r#"devices "positional""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices"
        ));
        assert!(matches!(
            parse_kdl(r#"devices { auto-mount "yes" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.auto_mount"
        ));
        assert!(matches!(
            parse_kdl("devices {\n auto-mount\n}"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.auto_mount"
        ));
    }

    #[test]
    fn parse_devices_rules_valid_and_invalid() {
        let valid_unified = r#"
            shell {
                devices {
                    rule {
                        on "mount"
                        category "storage"
                        label "BACKUP_*"
                        uuid "ABCD-1234"
                        vid-pid "1050:0407"
                        run "/usr/local/bin/backup.sh" "--full"
                        allow-when-locked #true
                        cooldown-ms 2500
                    }
                    rule on="plug" vid_pid="1A2B:3C4D" allow_when_locked=#false {
                        on "unplug"
                        run "/usr/bin/notify-send" "unplugged"
                    }
                }
            }
        "#;
        let (cfg, saw_shell) = parse_unified_kdl(valid_unified).expect("valid unified rules");
        assert!(saw_shell);
        assert_eq!(cfg.devices.rules.len(), 2);
        assert_eq!(
            cfg.devices.rules[0],
            DeviceRule {
                on: DeviceRuleEvent::Mount,
                category: Some(DeviceRuleCategory::Storage),
                vid_pid: Some("1050:0407".to_string()),
                label: Some("BACKUP_*".to_string()),
                uuid: Some("ABCD-1234".to_string()),
                run: vec!["/usr/local/bin/backup.sh".to_string(), "--full".to_string(),],
                allow_when_locked: true,
                cooldown_ms: 2500,
            }
        );
        assert_eq!(
            cfg.devices.rules[1],
            DeviceRule {
                on: DeviceRuleEvent::Unplug,
                category: None,
                vid_pid: Some("1a2b:3c4d".to_string()),
                label: None,
                uuid: None,
                run: vec!["/usr/bin/notify-send".to_string(), "unplugged".to_string(),],
                allow_when_locked: false,
                cooldown_ms: DEFAULT_DEVICE_RULE_COOLDOWN_MS,
            }
        );

        // Missing `on`
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule { category "usb"; run "/usr/bin/true" } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule.on"
        ));

        // Missing `run`
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule { on "plug"; category "usb" } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule.run"
        ));

        // Missing match predicate
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule { on "plug"; run "/usr/bin/true" } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule"
        ));

        // Invalid `vid-pid`
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule { on "plug"; vid-pid "123:zzzz"; run "/usr/bin/true" } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule.vid_pid"
        ));

        // `run` as property is rejected
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule on="plug" category="usb" run="/usr/bin/true" } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule.run"
        ));

        // Named property on `run` is rejected
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule { on "plug"; category "usb"; run cmd="/usr/bin/true" } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule.run"
        ));

        // Empty `run` executable is rejected
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule { on "plug"; category "usb"; run "   " } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule.run"
        ));

        // Positional arg on `rule` is rejected
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule "bad" { on "plug"; category "usb"; run "/usr/bin/true" } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule"
        ));

        // Unknown property on `rule` is rejected
        assert!(matches!(
            parse_unified_kdl(
                r#"shell { devices { rule unknown-prop=#true { on "plug"; category "usb"; run "/usr/bin/true" } } }"#
            ),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "devices.rule.unknown_prop"
        ));
    }

    #[test]
    fn theme_text_rendering_defaults_to_coretext() {
        let cfg = ShellConfig::default();
        assert_eq!(cfg.theme.text_rendering, TextRenderingMode::CoreText);
        assert_eq!(
            ThemeConfig::from_preset(ThemePreset::ClearNavy).text_rendering,
            TextRenderingMode::CoreText
        );
        assert_eq!(
            ThemeConfig::from_preset(ThemePreset::GraphiteIce).text_rendering,
            TextRenderingMode::CoreText
        );
        assert_eq!(
            ThemeConfig::from_preset(ThemePreset::TokyoNight).text_rendering,
            TextRenderingMode::CoreText
        );
        assert_eq!(TextRenderingMode::Stock.as_shader_mode(), 0);
        assert_eq!(TextRenderingMode::CoreText.as_shader_mode(), 1);
        assert_eq!(TextRenderingMode::Oled.as_shader_mode(), 2);
        assert_eq!(TextRenderingMode::Accurate.as_shader_mode(), 3);
        assert!(TextRenderingMode::CoreText.uses_stem_darkening());
        assert!(TextRenderingMode::Oled.uses_stem_darkening());
        assert!(!TextRenderingMode::Accurate.uses_stem_darkening());
        assert!(!TextRenderingMode::Stock.uses_stem_darkening());
    }

    #[test]
    fn parse_theme_text_rendering_all_modes_and_balanced_alias() {
        assert_eq!(
            parse_kdl(r#"theme text-rendering="coretext""#)
                .unwrap()
                .theme
                .text_rendering,
            TextRenderingMode::CoreText
        );
        assert_eq!(
            parse_kdl(r#"theme text-rendering="oled""#)
                .unwrap()
                .theme
                .text_rendering,
            TextRenderingMode::Oled
        );
        assert_eq!(
            parse_kdl(r#"theme text-rendering="balanced""#)
                .unwrap()
                .theme
                .text_rendering,
            TextRenderingMode::Oled
        );
        assert_eq!(
            parse_kdl(r#"theme text-rendering="accurate""#)
                .unwrap()
                .theme
                .text_rendering,
            TextRenderingMode::Accurate
        );
        assert_eq!(
            parse_kdl(r#"theme text-rendering="stock""#)
                .unwrap()
                .theme
                .text_rendering,
            TextRenderingMode::Stock
        );
    }

    #[test]
    fn parse_theme_text_rendering_preserved_across_preset_overlay() {
        let kdl = r#"
            shell {
                theme text-rendering="oled"
                theme preset="tokyo_night"
            }
        "#;
        let (cfg, _) = parse_unified_kdl(kdl).expect("valid unified KDL");
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg.theme.text_rendering, TextRenderingMode::Oled);
    }

    #[test]
    fn parse_theme_text_rendering_rejects_unknown_mode() {
        let err = parse_kdl(r#"theme text-rendering="subpixel""#).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidValue { ref field, .. } if field == "theme.text-rendering"
        ));
    }

    #[test]
    fn osd_defaults_and_kdl_parsing() {
        let default_cfg = ShellConfig::default();
        assert_eq!(
            default_cfg.osd,
            OsdConfig {
                enabled: true,
                position: OsdPosition::BottomCenter,
                timeout_ms: 1500,
                margin: 48,
            }
        );

        let empty_cfg = parse_kdl("").expect("empty KDL");
        assert_eq!(empty_cfg.osd, OsdConfig::default());

        let unified = r#"
            shell {
                osd {
                    enabled #false
                    position "top-center"
                    timeout-ms 2400
                    margin 32
                }
            }
        "#;
        let (unified_cfg, saw_shell) = parse_unified_kdl(unified).expect("valid unified osd");
        assert!(saw_shell);
        assert_eq!(
            unified_cfg.osd,
            OsdConfig {
                enabled: false,
                position: OsdPosition::TopCenter,
                timeout_ms: 2400,
                margin: 32,
            }
        );

        // Values outside bounds are clamped to 300..=10000 and 0..=256.
        let clamped_low = parse_kdl(
            r#"
                osd {
                    position "center"
                    timeout_ms 50
                    margin -20
                }
            "#,
        )
        .expect("clamped low osd");
        assert_eq!(
            clamped_low.osd,
            OsdConfig {
                enabled: true,
                position: OsdPosition::Center,
                timeout_ms: 300,
                margin: 0,
            }
        );

        let clamped_high =
            parse_kdl(r#"osd enabled=#true position="bottom_center" timeout-ms=25000 margin=999"#)
                .expect("clamped high osd");
        assert_eq!(
            clamped_high.osd,
            OsdConfig {
                enabled: true,
                position: OsdPosition::BottomCenter,
                timeout_ms: 10_000,
                margin: 256,
            }
        );

        for (snippet, expected_field) in [
            (r#"osd "positional""#, "osd"),
            (r#"osd unknown-prop=#true"#, "osd.unknown_prop"),
            ("osd {\n unknown-child #true\n}", "osd.unknown_child"),
            (r#"osd { position "left" }"#, "osd.position"),
            (r#"osd { enabled "yes" }"#, "osd.enabled"),
            (r#"osd { timeout-ms -5 }"#, "osd.timeout_ms"),
            (r#"osd { margin "far" }"#, "osd.margin"),
            ("osd {\n margin\n}", "osd.margin"),
            ("osd {\n margin 10 {\n nested #true\n }\n}", "osd.margin"),
        ] {
            assert!(
                matches!(
                    parse_kdl(snippet),
                    Err(ConfigError::InvalidValue { ref field, .. }) if field == expected_field
                ),
                "expected InvalidValue on `{expected_field}` for `{snippet}`"
            );
        }
    }

    #[test]
    fn clipboard_defaults_and_kdl_parsing() {
        let def = ShellConfig::default().clipboard;
        assert_eq!(
            def,
            ClipboardConfig {
                enabled: true,
                max_items: 100,
                max_image_mb: 32,
                persist: false,
                clear_on_lock: false,
            }
        );

        let block_kdl = r#"
            shell {
                clipboard {
                    enabled #false
                    max-items 250
                    max-image-mb 64
                    persist #true
                    clear-on-lock #true
                }
            }
        "#;
        let (block_cfg, saw_shell) = parse_unified_kdl(block_kdl).expect("valid clipboard block");
        assert!(saw_shell);
        assert_eq!(
            block_cfg.clipboard,
            ClipboardConfig {
                enabled: false,
                max_items: 250,
                max_image_mb: 64,
                persist: true,
                clear_on_lock: true,
            }
        );

        let inline_kdl = r#"
            clipboard enabled=#true max-items=10 max-image-mb=128 persist=#true clear-on-lock=#false
        "#;
        let inline_cfg = parse_kdl(inline_kdl).expect("valid inline clipboard");
        assert_eq!(
            inline_cfg.clipboard,
            ClipboardConfig {
                enabled: true,
                max_items: 10,
                max_image_mb: 128,
                persist: true,
                clear_on_lock: false,
            }
        );

        // Bounds and error checks
        assert!(matches!(
            parse_kdl("clipboard { max-items 0 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "clipboard.max_items"
        ));
        assert!(matches!(
            parse_kdl("clipboard { max-items 1001 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "clipboard.max_items"
        ));
        assert!(matches!(
            parse_kdl("clipboard { max-image-mb 0 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "clipboard.max_image_mb"
        ));
        assert!(matches!(
            parse_kdl("clipboard { max-image-mb 257 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "clipboard.max_image_mb"
        ));
        assert!(matches!(
            parse_kdl("clipboard unknown-prop=#true"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "clipboard.unknown_prop"
        ));
        assert!(matches!(
            parse_kdl(r#"clipboard "bad""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "clipboard"
        ));
    }

    #[test]
    fn autostart_defaults_and_kdl_parsing() {
        let default_cfg = ShellConfig::default();
        assert_eq!(default_cfg.autostart, AutostartConfig { enabled: true });

        let prop_cfg = parse_kdl("autostart enabled=#false").expect("valid property syntax");
        assert!(!prop_cfg.autostart.enabled);

        let block_cfg = parse_kdl("autostart {\n enabled #false\n}").expect("valid block syntax");
        assert!(!block_cfg.autostart.enabled);

        let (unified_prop, saw_shell) =
            parse_unified_kdl("shell { autostart enabled=#false }").expect("valid unified prop");
        assert!(saw_shell);
        assert!(!unified_prop.autostart.enabled);

        let (unified_block, saw_shell) = parse_unified_kdl("shell { autostart { enabled #true } }")
            .expect("valid unified block");
        assert!(saw_shell);
        assert!(unified_block.autostart.enabled);

        assert!(matches!(
            parse_kdl("autostart unknown=#true"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "autostart.unknown"
        ));
        assert!(matches!(
            parse_kdl("autostart { enabled \"yes\" }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "autostart.enabled"
        ));
    }

    #[test]
    fn power_defaults_and_kdl_parsing() {
        let default_cfg = ShellConfig::default();
        assert_eq!(
            default_cfg.power,
            PowerConfig {
                lid_close_ac: LidCloseAction::Suspend,
                lid_close_battery: LidCloseAction::Suspend,
                ignore_lid_when_docked: true,
                lock_before_suspend: true,
                low_battery_percent: 20,
                critical_battery_percent: 10,
                critical_action_percent: 5,
                critical_battery_action: CriticalBatteryAction::Suspend,
            }
        );

        let prop_cfg = parse_kdl(
            r#"power lid-close-ac="lock" lid-close-battery="hibernate" ignore-lid-when-docked=#false lock-before-suspend=#false"#,
        )
        .expect("valid power property syntax");
        assert_eq!(
            prop_cfg.power,
            PowerConfig {
                lid_close_ac: LidCloseAction::Lock,
                lid_close_battery: LidCloseAction::Hibernate,
                ignore_lid_when_docked: false,
                lock_before_suspend: false,
                ..PowerConfig::default()
            }
        );

        let block_cfg = parse_kdl(
            r#"
            power {
                lid-close-ac "power_off_outputs"
                lid-close-battery "HYBRID_SLEEP"
                ignore-lid-when-docked #false
                lock-before-suspend #true
            }
            "#,
        )
        .expect("valid power block syntax");
        assert_eq!(
            block_cfg.power,
            PowerConfig {
                lid_close_ac: LidCloseAction::PowerOffOutputs,
                lid_close_battery: LidCloseAction::HybridSleep,
                ignore_lid_when_docked: false,
                lock_before_suspend: true,
                ..PowerConfig::default()
            }
        );

        let (unified_cfg, saw_shell) = parse_unified_kdl(
            r#"
            shell {
                power {
                    lid-close-ac "ignore"
                    lid-close-battery "power-off-outputs"
                    ignore-lid-when-docked #true
                    lock-before-suspend #false
                }
            }
            "#,
        )
        .expect("valid unified power block");
        assert!(saw_shell);
        assert_eq!(
            unified_cfg.power,
            PowerConfig {
                lid_close_ac: LidCloseAction::Ignore,
                lid_close_battery: LidCloseAction::PowerOffOutputs,
                ignore_lid_when_docked: true,
                lock_before_suspend: false,
                ..PowerConfig::default()
            }
        );

        for (snippet, expected_field) in [
            (r#"power "bad""#, "power"),
            (r#"power unknown-prop=#true"#, "power.unknown_prop"),
            (r#"power { unknown-child "x" }"#, "power.unknown_child"),
            (r#"power lid-close-ac="hibernate""#, "power.lid_close_ac"),
            (r#"power lid-close-ac="hybrid-sleep""#, "power.lid_close_ac"),
            (r#"power lid-close-ac="bogus""#, "power.lid_close_ac"),
            (r#"power lid-close-battery="bogus""#, "power.lid_close_battery"),
            (r#"power ignore-lid-when-docked="yes""#, "power.ignore_lid_when_docked"),
            (r#"power lock-before-suspend=1"#, "power.lock_before_suspend"),
            (r#"power { lid-close-ac }"#, "power.lid_close_ac"),
            (r#"power { lid-close-ac "lock" "extra" }"#, "power.lid_close_ac"),
            (r#"power { lid-close-ac { nested #true } }"#, "power.lid_close_ac"),
        ] {
            assert!(
                matches!(
                    parse_kdl(snippet),
                    Err(ConfigError::InvalidValue { ref field, .. }) if field == expected_field
                ),
                "expected InvalidValue on `{expected_field}` for `{snippet}`"
            );
        }
    }

    #[test]
    fn power_battery_kdl_parsing_and_threshold_ordering() {
        let (cfg, saw_shell) = parse_unified_kdl(
            r#"
            shell {
                power {
                    low-battery-percent 25
                    critical-battery-percent 12
                    critical-action-percent 7
                    critical-battery-action "hibernate"
                }
            }
            "#,
        )
        .expect("valid battery policy");
        assert!(saw_shell);
        assert_eq!(cfg.power.low_battery_percent, 25);
        assert_eq!(cfg.power.critical_battery_percent, 12);
        assert_eq!(cfg.power.critical_action_percent, 7);
        assert_eq!(cfg.power.critical_battery_action, CriticalBatteryAction::Hibernate);

        for (raw, expected) in [
            ("ignore", CriticalBatteryAction::Ignore),
            ("suspend", CriticalBatteryAction::Suspend),
            ("hibernate", CriticalBatteryAction::Hibernate),
            ("hybrid-sleep", CriticalBatteryAction::HybridSleep),
            ("poweroff", CriticalBatteryAction::PowerOff),
        ] {
            let parsed = parse_kdl(&format!(r#"power critical-battery-action="{raw}""#))
                .expect("valid critical-battery-action");
            assert_eq!(parsed.power.critical_battery_action, expected);
            assert_eq!(expected.as_kdl_str(), raw);
        }

        for (snippet, expected_field) in [
            (r#"power low-battery-percent=4"#, "power.low_battery_percent"),
            (r#"power low-battery-percent=51"#, "power.low_battery_percent"),
            (r#"power critical-battery-percent=2"#, "power.critical_battery_percent"),
            (r#"power critical-battery-percent=41"#, "power.critical_battery_percent"),
            (r#"power critical-action-percent=1"#, "power.critical_action_percent"),
            (r#"power critical-action-percent=31"#, "power.critical_action_percent"),
            (r#"power critical-battery-action="lock""#, "power.critical_battery_action"),
            // Ordering violations: low > critical > action
            (r#"power low-battery-percent=10 critical-battery-percent=10"#, "power"),
            (r#"power low-battery-percent=12 critical-battery-percent=15"#, "power"),
            (r#"power critical-battery-percent=5 critical-action-percent=5"#, "power"),
            (r#"power critical-battery-percent=5 critical-action-percent=8"#, "power"),
        ] {
            assert!(
                matches!(
                    parse_kdl(snippet),
                    Err(ConfigError::InvalidValue { ref field, .. }) if field == expected_field
                ),
                "expected InvalidValue on `{expected_field}` for `{snippet}`"
            );
        }
    }

    #[test]
    fn recording_kdl_defaults_and_parsing() {
        let default_cfg = ShellConfig::default();
        assert_eq!(
            default_cfg.recording,
            RecordingUserConfig {
                output_dir: None,
                container: RecordingContainer::Mp4,
                fps: 60,
                audio: AudioCaptureMode::None,
                paint_cursors: true,
            }
        );

        let block_kdl = r#"
            shell {
                recording {
                    output-dir "~/Screencasts"
                    container "mkv"
                    fps 120
                    audio "both"
                    paint-cursors #false
                }
            }
        "#;
        let (block_cfg, saw_shell) = parse_unified_kdl(block_kdl).expect("valid recording block");
        assert!(saw_shell);
        assert_eq!(
            block_cfg.recording,
            RecordingUserConfig {
                output_dir: Some(PathBuf::from("~/Screencasts")),
                container: RecordingContainer::Mkv,
                fps: 120,
                audio: AudioCaptureMode::Both,
                paint_cursors: false,
            }
        );

        let inline_kdl = r#"
            recording output-dir="/tmp/caps" container="webm" fps=0 audio="system" paint-cursors=#true
        "#;
        let inline_cfg = parse_kdl(inline_kdl).expect("valid inline recording");
        assert_eq!(
            inline_cfg.recording,
            RecordingUserConfig {
                output_dir: Some(PathBuf::from("/tmp/caps")),
                container: RecordingContainer::Webm,
                fps: 0,
                audio: AudioCaptureMode::SystemMonitor,
                paint_cursors: true,
            }
        );

        let mic_cfg = parse_kdl(r#"recording audio="mic""#).expect("valid mic audio");
        assert_eq!(mic_cfg.recording.audio, AudioCaptureMode::Microphone);

        let none_cfg = parse_kdl(r#"recording audio="none" container="mp4""#).expect("valid none");
        assert_eq!(none_cfg.recording.audio, AudioCaptureMode::None);
        assert_eq!(none_cfg.recording.container, RecordingContainer::Mp4);

        assert!(matches!(
            parse_kdl(r#"recording { output-dir "   " }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "recording.output_dir"
        ));
        assert!(matches!(
            parse_kdl(r#"recording { container "avi" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "recording.container"
        ));
        assert!(matches!(
            parse_kdl("recording { fps 241 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "recording.fps"
        ));
        assert!(matches!(
            parse_kdl(r#"recording { audio "invalid" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "recording.audio"
        ));
        assert!(matches!(
            parse_kdl("recording unknown-prop=#true"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "recording.unknown_prop"
        ));
        assert!(matches!(
            parse_kdl(r#"recording "bad""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "recording"
        ));
    }

    #[test]
    fn calendar_defaults_and_kdl_parsing() {
        let def = ShellConfig::default().calendar;
        assert_eq!(
            def,
            CalendarConfig {
                week_start: WeekStart::Monday,
                show_week_numbers: false,
                ics_paths: Vec::new(),
                ..CalendarConfig::default()
            }
        );

        let block_kdl = r#"
            shell {
                calendar {
                    week-start "sunday"
                    show-week-numbers #true
                }
            }
        "#;
        let (block_cfg, saw_shell) = parse_unified_kdl(block_kdl).expect("valid calendar block");
        assert!(saw_shell);
        assert_eq!(
            block_cfg.calendar,
            CalendarConfig {
                week_start: WeekStart::Sunday,
                show_week_numbers: true,
                ics_paths: Vec::new(),
                ..CalendarConfig::default()
            }
        );

        let inline_kdl = r#"
            calendar week-start="sunday" show-week-numbers=#true
        "#;
        let inline_cfg = parse_kdl(inline_kdl).expect("valid inline calendar");
        assert_eq!(
            inline_cfg.calendar,
            CalendarConfig {
                week_start: WeekStart::Sunday,
                show_week_numbers: true,
                ics_paths: Vec::new(),
                ..CalendarConfig::default()
            }
        );

        let reset_kdl = r#"
            calendar {
                week-start "monday"
                show-week-numbers #false
            }
        "#;
        let reset_cfg = parse_kdl(reset_kdl).expect("valid monday block");
        assert_eq!(
            reset_cfg.calendar,
            CalendarConfig {
                week_start: WeekStart::Monday,
                show_week_numbers: false,
                ics_paths: Vec::new(),
                ..CalendarConfig::default()
            }
        );

        assert!(matches!(
            parse_kdl(r#"calendar { week-start "tuesday" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.week_start"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { show-week-numbers "yes" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.show_week_numbers"
        ));
        assert!(matches!(
            parse_kdl("calendar unknown-prop=#true"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.unknown_prop"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar "bad""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar"
        ));
    }

    #[test]
    fn calendar_ics_paths_kdl_parsing() {
        let kdl = r#"
            shell {
                calendar {
                    week-start "monday"
                    ics-path "~/.local/share/calendars/personal.ics"
                    ics-path "/var/lib/calendars/work"
                }
            }
        "#;
        let (cfg, saw_shell) = parse_unified_kdl(kdl).expect("valid calendar ics-path config");
        assert!(saw_shell);
        assert_eq!(
            cfg.calendar.ics_paths,
            vec![
                "~/.local/share/calendars/personal.ics".to_string(),
                "/var/lib/calendars/work".to_string(),
            ]
        );

        assert!(matches!(
            parse_kdl(r#"calendar { ics-path "" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.ics_path"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { ics-path "   " }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.ics_path"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { ics-path #true }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.ics_path"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar ics-path="/tmp/work.ics""#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.ics_path"
        ));
    }

    #[test]
    fn calendar_caldav_and_eds_kdl_parsing() {
        assert!(!CalendarConfig::default().has_agenda_sources());
        assert!(CalendarConfig {
            ics_paths: vec!["/tmp/a.ics".to_string()],
            ..CalendarConfig::default()
        }
        .has_agenda_sources());
        assert!(
            CalendarConfig { eds_enabled: true, ..CalendarConfig::default() }.has_agenda_sources()
        );

        let kdl = r#"
            shell {
                calendar {
                    eds-enabled #true
                    caldav {
                        url "https://cal.example.com/dav/work/"
                        username "alice@example.com"
                        password-cmd "pass" "show" "caldav/work"
                        label "Work"
                    }
                    caldav url="http://127.0.0.1:5232/alice/public/" label="Public"
                }
            }
        "#;
        let (cfg, saw_shell) = parse_unified_kdl(kdl).expect("valid caldav & eds config");
        assert!(saw_shell);
        assert!(cfg.calendar.eds_enabled);
        assert!(cfg.calendar.has_agenda_sources());
        assert_eq!(
            cfg.calendar.caldav,
            vec![
                CalDavAccountConfig {
                    url: "https://cal.example.com/dav/work/".to_string(),
                    username: Some("alice@example.com".to_string()),
                    password_cmd: vec![
                        "pass".to_string(),
                        "show".to_string(),
                        "caldav/work".to_string(),
                    ],
                    label: Some("Work".to_string()),
                },
                CalDavAccountConfig {
                    url: "http://127.0.0.1:5232/alice/public/".to_string(),
                    username: None,
                    password_cmd: Vec::new(),
                    label: Some("Public".to_string()),
                },
            ]
        );

        let inline_eds =
            parse_kdl("calendar eds-enabled=#false").expect("valid inline eds-enabled");
        assert!(!inline_eds.calendar.eds_enabled);

        assert!(matches!(
            parse_kdl(r#"calendar { caldav { label "NoUrl" } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.url"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav { url "ftp://example.com/cal" } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.url"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav { url "https://" } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.url"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav { url "https://example.com/cal"; username "   " } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.username"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav { url "https://example.com/cal"; label "" } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.label"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav { url "https://example.com/cal"; password-cmd } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.password-cmd"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav { url "https://example.com/cal"; password-cmd "  " } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.password-cmd"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav url="https://example.com/cal" password-cmd="pass" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav.password-cmd"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { caldav "bad" { url "https://example.com/cal" } }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.caldav"
        ));
        assert!(matches!(
            parse_kdl(r#"calendar { eds-enabled "yes" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "calendar.eds_enabled"
        ));
    }

    #[test]
    fn weather_kdl_parsing_and_coord_bounds() {
        let def = ShellConfig::default().weather;
        assert_eq!(
            def,
            WeatherConfig {
                enabled: false,
                location: None,
                location_name: None,
                auto_location: false,
                temperature_unit: TemperatureUnit::Celsius,
                wind_unit: WindSpeedUnit::Kmh,
                show_in_bar: false,
            }
        );

        assert_eq!(GeoCoord::from_degrees(90.0001, 0.0), None);
        assert_eq!(GeoCoord::from_degrees(-90.0001, 0.0), None);
        assert_eq!(GeoCoord::from_degrees(0.0, 180.0001), None);
        assert_eq!(GeoCoord::from_degrees(0.0, -180.0001), None);
        assert_eq!(GeoCoord::from_degrees(f64::NAN, 0.0), None);
        assert_eq!(GeoCoord::from_degrees(0.0, f64::INFINITY), None);

        let coord = GeoCoord::from_degrees(48.8566, 2.3522).expect("valid coord");
        assert!((coord.lat_deg() - 48.8566).abs() < 1e-4);
        assert!((coord.lon_deg() - 2.3522).abs() < 1e-4);

        let block_kdl = r#"
            shell {
                weather {
                    enabled #true
                    latitude 48.8566
                    longitude 2.3522
                    location-name "Paris, France"
                    auto-location #true
                    temperature-unit "fahrenheit"
                    wind-unit "mph"
                    show-in-bar #true
                }
            }
        "#;
        let (block_cfg, saw_shell) = parse_unified_kdl(block_kdl).expect("valid weather block");
        assert!(saw_shell);
        assert_eq!(
            block_cfg.weather,
            WeatherConfig {
                enabled: true,
                location: GeoCoord::from_degrees(48.8566, 2.3522),
                location_name: Some("Paris, France".to_string()),
                auto_location: true,
                temperature_unit: TemperatureUnit::Fahrenheit,
                wind_unit: WindSpeedUnit::Mph,
                show_in_bar: true,
            }
        );

        // Integer coordinates must also be accepted by expect_f64.
        let inline_kdl = r#"
            weather enabled=#true latitude=45 longitude=-73 temperature-unit="celsius" wind-unit="kmh"
        "#;
        let inline_cfg = parse_kdl(inline_kdl).expect("valid inline weather");
        assert_eq!(inline_cfg.weather.location, GeoCoord::from_degrees(45.0, -73.0));
        assert_eq!(inline_cfg.weather.temperature_unit, TemperatureUnit::Celsius);
        assert_eq!(inline_cfg.weather.wind_unit, WindSpeedUnit::Kmh);

        // Half-specified coordinates must fail with ConfigError rather than dropping silently.
        assert!(matches!(
            parse_kdl("weather { latitude 48.85 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "weather.longitude"
        ));
        assert!(matches!(
            parse_kdl("weather longitude=2.35"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "weather.latitude"
        ));

        // Out-of-bounds coordinates and invalid enum values must fail.
        assert!(matches!(
            parse_kdl("weather { latitude 91.0; longitude 0.0 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "weather.latitude"
        ));
        assert!(matches!(
            parse_kdl("weather { latitude 0.0; longitude -181.0 }"),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "weather.longitude"
        ));
        assert!(matches!(
            parse_kdl(r#"weather { temperature-unit "kelvin" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "weather.temperature_unit"
        ));
        assert!(matches!(
            parse_kdl(r#"weather { wind-unit "knots" }"#),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "weather.wind_unit"
        ));
    }

    #[test]
    fn bar_workspaces_position_detects_left_center_and_pill() {
        assert_eq!(BarConfig::default().workspaces_position(), BarWorkspacesPosition::Left);

        let default_ws = BarModule::Workspaces {
            count: None,
            preview_enabled: true,
            preview_live: true,
            card_width: 248,
        };

        let in_center = BarConfig {
            left: vec![BarModule::Tray, BarModule::Title],
            center: vec![default_ws.clone(), BarModule::Media],
            ..BarConfig::default()
        };
        assert_eq!(in_center.workspaces_position(), BarWorkspacesPosition::Center);

        let in_center_pill = BarConfig {
            left: vec![BarModule::Tray, BarModule::Title],
            center: vec![BarModule::Pill {
                spacing: 8,
                children: vec![default_ws, BarModule::Media],
            }],
            ..BarConfig::default()
        };
        assert_eq!(in_center_pill.workspaces_position(), BarWorkspacesPosition::Center);

        let absent_from_both = BarConfig {
            left: vec![BarModule::Tray, BarModule::Title],
            center: vec![BarModule::Media],
            ..BarConfig::default()
        };
        assert_eq!(absent_from_both.workspaces_position(), BarWorkspacesPosition::Left);
    }

    #[test]
    fn parse_resource_alerts_kdl_defaults_and_overrides() {
        let def_cfg = parse_kdl("").expect("empty kdl parses");
        assert_eq!(def_cfg.resource_alerts, ResourceAlertsConfig::default());

        let block_kdl = r#"
            resource-alerts {
                enabled #false
                notifications #false
                cpu-warn-pct 70
                cpu-crit-pct 90
                cpu-psi-crit-avg10 30
                ram-warn-pct 75
                ram-crit-pct 88
                ram-psi-crit-avg10 15
                ram-swap-crit-pct 50
                temp-warn-c 75
                temp-crit-c 95
                sustained-secs 20
                cooldown-secs 120
            }
        "#;
        let block_cfg = parse_kdl(block_kdl).expect("valid resource-alerts block");
        assert_eq!(
            block_cfg.resource_alerts,
            ResourceAlertsConfig {
                enabled: false,
                notifications: false,
                cpu_warn_pct: 70,
                cpu_crit_pct: 90,
                cpu_psi_crit_avg10: 30,
                ram_warn_pct: 75,
                ram_crit_pct: 88,
                ram_psi_crit_avg10: 15,
                ram_swap_crit_pct: 50,
                temp_warn_c: 75,
                temp_crit_c: 95,
                sustained_secs: 20,
                cooldown_secs: 120,
            }
        );

        let inline_kdl = r#"
            resource_alerts cpu_warn_pct=80 cpu_crit_pct=96 temp_warn_c=78 temp_crit_c=90 sustained_secs=5 cooldown_secs=60
        "#;
        let inline_cfg = parse_kdl(inline_kdl).expect("valid inline resource_alerts");
        assert_eq!(inline_cfg.resource_alerts.cpu_warn_pct, 80);
        assert_eq!(inline_cfg.resource_alerts.cpu_crit_pct, 96);
        assert_eq!(inline_cfg.resource_alerts.temp_warn_c, 78);
        assert_eq!(inline_cfg.resource_alerts.temp_crit_c, 90);
        assert_eq!(inline_cfg.resource_alerts.sustained_secs, 5);
        assert_eq!(inline_cfg.resource_alerts.cooldown_secs, 60);
    }

    #[test]
    fn parse_resource_alerts_rejects_invalid_thresholds() {
        let invalid_cases = [
            "resource-alerts cpu-warn-pct=0",
            "resource-alerts cpu-warn-pct=95 cpu-crit-pct=95",
            "resource-alerts cpu-warn-pct=96 cpu-crit-pct=90",
            "resource-alerts cpu-crit-pct=101",
            "resource-alerts ram-warn-pct=0",
            "resource-alerts ram-warn-pct=92 ram-crit-pct=92",
            "resource-alerts ram-crit-pct=101",
            "resource-alerts cpu-psi-crit-avg10=101",
            "resource-alerts ram-psi-crit-avg10=101",
            "resource-alerts ram-swap-crit-pct=101",
            "resource-alerts temp-warn-c=0",
            "resource-alerts temp-warn-c=92 temp-crit-c=92",
            "resource-alerts temp-crit-c=131",
            "resource-alerts sustained-secs=0",
            "resource-alerts cooldown-secs=9",
        ];
        for kdl in invalid_cases {
            assert!(
                matches!(parse_kdl(kdl), Err(ConfigError::InvalidValue { .. })),
                "expected InvalidValue for `{kdl}`"
            );
        }
    }
}
