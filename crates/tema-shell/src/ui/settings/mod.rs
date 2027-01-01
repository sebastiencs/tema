use std::collections::{BTreeMap, HashMap};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, LengthPercentage,
    LengthPercentageAuto, Size, Style,
};

use crate::{
    about::SystemAboutInfo,
    audio::AudioState,
    autostart::AutostartEntry,
    bluetooth::{BluetoothPairingKind, BluetoothPairingPrompt},
    config::{
        AnimationStyle, BarPosition, BarWorkspacesPosition, CriticalBatteryAction, LauncherLayout,
        LidCloseAction, LockScreenNotificationMode, NotificationAppRule, NotificationMonitor,
        NotificationPosition, NotificationSoundPreset, Rgba, ShellConfig, SwitcherAnimation,
        SwitcherStyle, TemperatureUnit, ThemePreset, WindSpeedUnit,
    },
    dbus::{
        DbusSnapshot, FirewallProtocol, PermissionCategory, PermissionDecision, SharingUnitScope,
    },
    ddc::DdcSnapshot,
    launcher::desktop::DesktopEntry,
    network::VpnImportKind,
    render::{GlesRenderer, RectF, TextEngine},
    settings::{
        default_apps::{DefaultAppCategory, DefaultAppsState},
        kdl_edit::{
            AccelProfile, CompositorSettings, OutputScaleSetting, ScrollMethod, VrrMode,
            MAX_NIGHT_BRIGHTNESS, MIN_NIGHT_BRIGHTNESS, MIN_NIGHT_TEMPERATURE_KELVIN,
        },
    },
    ui::{
        launcher::LauncherIconCache,
        layout::{
            compute_layout, fade_rgba, DrawOp, HitId, LayoutOutput, UiBackground, UiContent, UiNode,
        },
        text_input::{TextInput, TextInputEvent},
    },
    vpn::{MullvadQuantumMode, WarpMode},
    wayland::xkb::KeyModifiers,
    weather::GeoSearchResult,
};

mod about;
mod autostart;
mod bluetooth;
mod chrome;
mod datetime;
mod desktop;
mod displays;
mod fingerprint;
mod firewall;
mod firmware;
mod input;
mod keyboard;
mod locale;
mod pages;
mod power;
mod printers;
mod privacy;
mod sharing;
mod sound;
mod widgets;
mod wifi;
use widgets::{rounded_style, uniform_padding};
pub use {datetime::find_bar_clock_format, displays::output_logical_size};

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
const HIT_SLIDER_OUTPUT_VOLUME: HitId = HitId(9);
const HIT_SLIDER_INPUT_VOLUME: HitId = HitId(10);
const HIT_SLIDER_TOUCHPAD_ACCEL_SPEED: HitId = HitId(11);
const HIT_SLIDER_MOUSE_ACCEL_SPEED: HitId = HitId(12);
const HIT_SLIDER_BRIGHTNESS: HitId = HitId(13);
const HIT_SLIDER_DDC_BASE: u64 = 20;
pub(super) const MAX_DDC_SLIDERS: usize = 8;
const FIRST_CHROME_HIT_ID: u64 = 100;
const FIRST_CONTENT_HIT_ID: u64 = 1000;
const HIT_MODAL_BACKDROP: HitId = HitId(90);
const HIT_MODAL_CARD: HitId = HitId(91);
const HIT_WIFI_LIST_SLOT: HitId = HitId(95);
const HIT_SIDEBAR_NAV_SLOT: HitId = HitId(96);
const HIT_MODAL_BODY_SLOT: HitId = HitId(97);
pub(super) const HIT_MODAL_TEXT_INPUT: HitId = HitId(u64::MAX - 20);
pub(super) const HIT_AUTOSTART_INFO: HitId = HitId(98);
pub(super) const HIT_DROPDOWN_BACKDROP: HitId = HitId(92);
pub(super) const HIT_DROPDOWN_CARD: HitId = HitId(93);
pub(super) const HIT_DROPDOWN_LIST_SLOT: HitId = HitId(94);
const FIRST_MODAL_HIT_ID: u64 = 5000;
pub(super) const FIRST_DROPDOWN_HIT_ID: u64 = 6000;
const FIRST_WIFI_LIST_HIT_ID: u64 = 7000;
const FIRST_SIDEBAR_NAV_HIT_ID: u64 = 8000;
const FIRST_MODAL_BODY_HIT_ID: u64 = 9000;
pub(super) const FIRST_CONTENT_ICON_HIT_ID: u64 = 10_000;
pub(super) const FIRST_DROPDOWN_ICON_HIT_ID: u64 = 11_000;
const WIFI_LIST_MAX_HEIGHT_LOGICAL: f32 = 260.0;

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
    Wifi,
    Bluetooth,
    Sound,
    Power,
    #[default]
    Appearance,
    Bar,
    Launcher,
    WindowSwitcher,
    TilingGaps,
    Displays,
    MouseTouchpad,
    Keyboard,
    Printers,
    Devices,
    Firmware,
    Notifications,
    Privacy,
    DefaultApps,
    StartupApps,
    DateTime,
    Locale,
    Sharing,
    UsersAbout,
}

impl SettingsPage {
    /// Parse a case-insensitive CLI page name (e.g. `"displays"`, `"sound"`, `"wifi"`).
    pub fn from_cli_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "wifi" => Some(Self::Wifi),
            "bluetooth" => Some(Self::Bluetooth),
            "sound" | "audio" => Some(Self::Sound),
            "power" => Some(Self::Power),
            "appearance" | "theme" => Some(Self::Appearance),
            "bar" => Some(Self::Bar),
            "launcher" => Some(Self::Launcher),
            "switcher" | "window_switcher" => Some(Self::WindowSwitcher),
            "tiling" | "tiling_gaps" => Some(Self::TilingGaps),
            "displays" | "monitors" => Some(Self::Displays),
            "mouse" | "mouse_touchpad" => Some(Self::MouseTouchpad),
            "keyboard" => Some(Self::Keyboard),
            "printers" => Some(Self::Printers),
            "devices" => Some(Self::Devices),
            "firmware" | "fwupd" => Some(Self::Firmware),
            "notifications" | "notifications_apps" => Some(Self::Notifications),
            "privacy" | "permissions" => Some(Self::Privacy),
            "default_apps" | "apps" => Some(Self::DefaultApps),
            "startup" | "autostart" | "startup_apps" => Some(Self::StartupApps),
            "datetime" | "date_time" | "weather" | "calendar" => Some(Self::DateTime),
            "locale" | "language" | "region" => Some(Self::Locale),
            "sharing" | "screen_sharing" | "file_sharing" => Some(Self::Sharing),
            "about" | "users_about" => Some(Self::UsersAbout),
            _ => None,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Wifi => "Wi-Fi & Network",
            Self::Bluetooth => "Bluetooth",
            Self::Sound => "Sound",
            Self::Power => "Power",
            Self::Appearance => "Appearance",
            Self::Bar => "Bar",
            Self::Launcher => "Launcher",
            Self::WindowSwitcher => "Window Switcher",
            Self::TilingGaps => "Tiling & Gaps",
            Self::Displays => "Displays",
            Self::MouseTouchpad => "Mouse & Touchpad",
            Self::Keyboard => "Keyboard & Shortcuts",
            Self::Printers => "Printers",
            Self::Devices => "Devices",
            Self::Firmware => "Firmware",
            Self::Notifications => "Notifications",
            Self::Privacy => "Privacy & Permissions",
            Self::DefaultApps => "Default Applications",
            Self::StartupApps => "Startup Applications",
            Self::DateTime => "Date & Time",
            Self::Locale => "Region & Language",
            Self::Sharing => "Sharing",
            Self::UsersAbout => "Users & About",
        }
    }
}

/// Active modal overlay state in [`SettingsView`].
#[derive(Clone, Debug)]
pub enum SettingsModal {
    WifiPassword {
        ssid: String,
        input: TextInput,
        show_password: bool,
        error: Option<String>,
    },
    BluetoothPairing {
        prompt: BluetoothPairingPrompt,
        input: TextInput,
        error: Option<String>,
    },
    ShortcutCapture {
        old_combo: String,
        action_label: String,
        captured: Option<String>,
        error: Option<String>,
    },
    AddNotificationApp {
        input: TextInput,
        error: Option<String>,
    },
    SetNotificationSoundFile {
        input: TextInput,
        error: Option<String>,
    },
    ImportVpn {
        input: TextInput,
        kind: VpnImportKind,
        error: Option<String>,
    },
    AddAutostart {
        name: TextInput,
        command: TextInput,
        active_field: u8,
        error: Option<String>,
    },
    AddPrinter {
        uri: TextInput,
        name: TextInput,
        location: TextInput,
        ppd_search: TextInput,
        selected_ppd: Option<String>,
        selected_info: String,
        name_auto_filled: bool,
        focused: AddPrinterField,
        error: Option<String>,
    },
    PrinterOptions {
        printer_name: String,
        pending: BTreeMap<String, String>,
        error: Option<String>,
    },
    PrinterDetails {
        printer_name: String,
        info: TextInput,
        location: TextInput,
        device_uri: TextInput,
        shared: bool,
        ppd_search: TextInput,
        selected_ppd: Option<String>,
        focused: PrinterDetailsField,
        error: Option<String>,
    },
    AddFirewallPort {
        zone: String,
        port: TextInput,
        protocol: FirewallProtocol,
        error: Option<String>,
    },
    WeatherLocation {
        query: TextInput,
        results: Vec<GeoSearchResult>,
        searching: bool,
        error: Option<String>,
    },
}

/// Outcome of routing a key press through [`SettingsView::handle_key`].
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsKeyOutcome {
    /// Key was not consumed (no modal open; caller may handle e.g. Escape to quit).
    Unhandled,
    /// Modal text/state changed; redraw needed.
    Redraw,
    /// User pressed Enter in a modal, emitting an action to execute.
    Action(SettingsAction),
}

/// Compositor state and settings shown in [`SettingsView`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompositorUiData {
    pub settings: CompositorSettings,
    pub outputs: Vec<tema_ipc::Output>,
    pub ipc_connected: bool,
    pub selected_output: Option<String>,
    pub display_revert_secs_left: Option<u8>,
}

/// Desktop notifications and default-applications state shown in [`SettingsView`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DesktopUiData {
    pub dnd: Option<bool>,
    pub default_apps: DefaultAppsState,
    pub notification_apps: Vec<String>,
    pub autostart_entries: Vec<AutostartEntry>,
    pub installed_apps: Vec<DesktopEntry>,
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
    OutputVolume,
    InputVolume,
    TouchpadAccelSpeed,
    MouseAccelSpeed,
    Brightness,
    DdcBrightness(usize),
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
            Self::OutputVolume => HIT_SLIDER_OUTPUT_VOLUME,
            Self::InputVolume => HIT_SLIDER_INPUT_VOLUME,
            Self::TouchpadAccelSpeed => HIT_SLIDER_TOUCHPAD_ACCEL_SPEED,
            Self::MouseAccelSpeed => HIT_SLIDER_MOUSE_ACCEL_SPEED,
            Self::Brightness => HIT_SLIDER_BRIGHTNESS,
            Self::DdcBrightness(idx) => HitId(HIT_SLIDER_DDC_BASE + idx as u64),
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
            HIT_SLIDER_OUTPUT_VOLUME => Some(Self::OutputVolume),
            HIT_SLIDER_INPUT_VOLUME => Some(Self::InputVolume),
            HIT_SLIDER_TOUCHPAD_ACCEL_SPEED => Some(Self::TouchpadAccelSpeed),
            HIT_SLIDER_MOUSE_ACCEL_SPEED => Some(Self::MouseAccelSpeed),
            HIT_SLIDER_BRIGHTNESS => Some(Self::Brightness),
            HitId(raw)
                if raw >= HIT_SLIDER_DDC_BASE
                    && raw < HIT_SLIDER_DDC_BASE + MAX_DDC_SLIDERS as u64 =>
            {
                Some(Self::DdcBrightness((raw - HIT_SLIDER_DDC_BASE) as usize))
            }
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
    PickWallpaperImage,
    PickWallpaperDirectory,
    ResetWallpaperDefault,
    SetAnimationStyle(AnimationStyle),
    SetBarPosition(BarPosition),
    SetBarWorkspacesPosition(BarWorkspacesPosition),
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
    SelectDisplayOutput(String),
    SetOutputMode(String, String),
    SetOutputPosition(String, i32, i32),
    AlignOutputsSideBySide,
    SetOutputEnabled(String, bool),
    KeepDisplayChanges,
    RevertDisplayChanges,
    SetNightLightEnabled(bool),
    SetNightLightTemperature(u32),
    SetNightLightBrightness(f32),
    SetTouchpadTap(bool),
    SetTouchpadNaturalScroll(bool),
    SetTouchpadDwt(bool),
    SetTouchpadLeftHanded(bool),
    SetTouchpadScrollMethod(ScrollMethod),
    SetTouchpadAccelProfile(AccelProfile),
    SetTouchpadAccelSpeed(f32),
    SetMouseNaturalScroll(bool),
    SetMouseLeftHanded(bool),
    SetMouseAccelProfile(AccelProfile),
    SetMouseAccelSpeed(f32),
    SetKeyboardLayout(String),
    SetKeyboardVariant(String),
    SetKeyboardOptions(String),
    SetKeyboardRepeatRate(i32),
    SetKeyboardRepeatDelay(i32),
    OpenShortcutCapture {
        old_combo: String,
        action_label: String,
    },
    RebindShortcut {
        old_combo: String,
        new_combo: String,
    },
    ToggleWifi(bool),
    ScanWifi,
    ConnectWifi {
        ssid: String,
        secured: bool,
        saved: bool,
    },
    DisconnectWifi,
    CancelWifiConnect,
    DismissWifiError,
    ForgetWifi(String),
    ConnectVpn(String),
    DisconnectVpn(String),
    CancelVpnConnect(String),
    ClearVpnError,
    OpenImportVpnModal,
    SetImportVpnKind(VpnImportKind),
    SubmitImportVpn,
    SetVpnAutoconnect {
        uuid: String,
        autoconnect: bool,
    },
    RequestRemoveVpn(String),
    CancelRemoveVpn,
    ConfirmRemoveVpn(String),
    TailscaleSetRunning(bool),
    TailscaleLogin,
    OpenTailscaleAuthUrl(String),
    TailscaleSetExitNode(Option<String>),
    TailscaleSetExitNodeAllowLan(bool),
    TailscaleSetCorpDns(bool),
    TailscaleSetRouteAll(bool),
    TailscaleSetShieldsUp(bool),
    TailscaleSwitchProfile(String),
    ClearTailscaleError,
    ToggleTailscalePeers,
    CopyToClipboard(String),
    MullvadConnect,
    MullvadDisconnect,
    MullvadSetCountry(String),
    MullvadSetLockdown(bool),
    MullvadSetQuantum(MullvadQuantumMode),
    ClearMullvadError,
    WarpConnect,
    WarpDisconnect,
    WarpSetMode(WarpMode),
    ClearWarpError,
    SubmitWifiPassword,
    CancelModal,
    ToggleShowPassword,
    ToggleBluetooth(bool),
    ToggleBluetoothScan,
    ConnectBluetooth(String),
    DisconnectBluetooth(String),
    PairBluetooth(String),
    SetBluetoothTrusted {
        path: String,
        trusted: bool,
    },
    RemoveBluetooth(String),
    CancelBluetoothOp(String),
    SetBluetoothBlocked {
        path: String,
        blocked: bool,
    },
    SetBluetoothDiscoverable(bool),
    ClearBluetoothError,
    ConfirmBluetoothPairing {
        request_id: u64,
        pin: Option<String>,
    },
    CancelBluetoothPairing(u64),
    SetDefaultAudioSink(String),
    SetDefaultAudioSource(String),
    SetOutputVolume(u8),
    SetInputVolume(u8),
    SetAudioNodeVolume {
        node_id: u32,
        volume_pct: u8,
    },
    SetAudioNodeMute {
        node_id: u32,
        muted: bool,
    },
    SetBrightnessPct(u8),
    SetDdcBrightnessPct {
        connector: String,
        percent: u8,
    },
    SetPowerProfile(String),
    SetIdleScreenBlank(Option<u64>),
    SetIdleLock(Option<u64>),
    SetIdleSuspend(Option<u64>),
    SetPowerLidCloseAc(LidCloseAction),
    SetPowerLidCloseBattery(LidCloseAction),
    SetPowerIgnoreLidWhenDocked(bool),
    SetPowerLockBeforeSuspend(bool),
    SetPowerLowBatteryPct(u8),
    SetPowerCriticalBatteryPct(u8),
    SetPowerCriticalActionPct(u8),
    SetPowerCriticalBatteryAction(CriticalBatteryAction),
    SetDnd(bool),
    SendTestNotification,
    SetNotificationsEnabled(bool),
    SetNotificationsPosition(NotificationPosition),
    SetNotificationsMonitor(NotificationMonitor),
    SetNotificationsWidth(u32),
    SetNotificationsMaxVisible(u32),
    SetNotificationsHistoryLimit(u32),
    SetNotificationsTimeoutLowMs(u32),
    SetNotificationsTimeoutNormalMs(u32),
    SetNotificationsCriticalBypassDnd(bool),
    SetNotificationsSilenceInFullscreen(bool),
    SetNotificationsShowCountdown(bool),
    SetNotificationsHideBody(bool),
    SetNotificationsLockScreen(LockScreenNotificationMode),
    SetNotificationsPauseOnHover(bool),
    SetNotificationsSoundEnabled(bool),
    SetNotificationsSoundPreset(NotificationSoundPreset),
    SetNotificationsSoundFile(Option<String>),
    SetNotificationsSoundVolume(u32),
    OpenNotificationSoundFileModal,
    SubmitNotificationSoundFile,
    PreviewNotificationSound,
    SetNotificationAppRule(NotificationAppRule),
    RemoveNotificationAppRule(String),
    OpenAddNotificationAppModal,
    SubmitAddNotificationApp,
    SetDefaultApp {
        category: DefaultAppCategory,
        desktop_id: String,
    },
    ToggleAutostartEntry {
        filename: String,
        enabled: bool,
    },
    RemoveAutostartEntry(String),
    AddAutostartFromApp {
        name: String,
        exec: String,
        comment: Option<String>,
        icon: Option<String>,
        terminal: bool,
    },
    OpenAddAutostartModal,
    FocusAddAutostartField(u8),
    SubmitAddAutostart,
    SetNtp(bool),
    SetTimezone(String),
    SetBarClockFormat(String),
    SetWeatherEnabled(bool),
    SetWeatherShowInBar(bool),
    SetWeatherAutoLocation(bool),
    SetWeatherTempUnit(TemperatureUnit),
    SetWeatherWindUnit(WindSpeedUnit),
    OpenWeatherLocationModal,
    SearchWeatherLocation,
    SelectWeatherLocation {
        name: String,
        lat_e4: i32,
        lon_e4: i32,
    },
    ClearWeatherLocation,
    RefreshPrinters,
    OpenAddPrinterModal,
    DiscoverPrinters,
    SelectDiscoveredPrinter {
        uri: String,
        info: String,
        location: String,
    },
    FocusAddPrinterField(AddPrinterField),
    SubmitAddPrinter,
    SetDefaultPrinter(String),
    SetPrinterEnabled {
        name: String,
        enabled: bool,
    },
    PrintTestPage(String),
    RequestRemovePrinter(String),
    CancelRemovePrinter,
    ConfirmRemovePrinter(String),
    CancelPrintJob(i32),
    HoldPrintJob(i32),
    ResumePrintJob(i32),
    RestartPrintJob(i32),
    DismissPrinterFeedback,
    OpenPrinterOptions(String),
    SelectPrinterOption {
        key: String,
        value: String,
    },
    SubmitPrinterOptions,
    OpenPrinterDetails(String),
    FocusPrinterDetailsField(PrinterDetailsField),
    TogglePrinterDetailsShared,
    SelectPrinterDetailsPpd(Option<String>),
    SubmitPrinterDetails,
    SelectAddPrinterPpd(Option<String>),
    LoadPrinterPpds,
    SetDevicesAutoMount(bool),
    SetDevicesAutoOpen(bool),
    SetDevicesNotifyStorage(bool),
    SetDevicesNotifyMonitors(bool),
    SetDevicesNotifyUsbAudio(bool),
    SetDevicesAutoSwitchUsbAudio(bool),
    SetDevicesNotifyMtp(bool),
    SetDevicesNotifyGamepads(bool),
    SetLocaleLang(String),
    SetLocaleCategory {
        category: LocaleCategory,
        value: Option<String>,
    },
    LaunchImeConfig(String),
    SelectFingerprintFinger(String),
    StartFingerprintEnroll(String),
    CancelFingerprintEnroll,
    DeleteAllFingerprints,
    SetClipboardClearOnLock(bool),
    SetAppPermission {
        app_id: String,
        category: PermissionCategory,
        decision: PermissionDecision,
    },
    SetPortalCameraDenied(bool),
    RevokeScreencastTokens,
    RefreshPermissions,
    RefreshFirmware,
    RefreshFirmwareMetadata,
    InstallFirmwareUpdates,
    InstallFirmwareDevice(String),
    SelectFirewallZone(String),
    SetFirewallPanicMode(bool),
    ToggleFirewallService {
        zone: String,
        service: String,
        allowed: bool,
    },
    OpenAddFirewallPortModal(String),
    SetFirewallModalProtocol(FirewallProtocol),
    SubmitAddFirewallPort,
    RemoveFirewallPort {
        zone: String,
        port: String,
        protocol: FirewallProtocol,
    },
    RefreshFirewall,
    RefreshSharing,
    ToggleSharingService {
        scope: SharingUnitScope,
        unit_name: String,
        active: bool,
    },
    ToggleDropdown(DropdownId),
    CloseDropdown,
}

/// Locale format category override (`LC_TIME`, `LC_NUMERIC`, `LC_MONETARY`, `LC_MEASUREMENT`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocaleCategory {
    Time,
    Numeric,
    Monetary,
    Measurement,
}

/// Identifier for a floating dropdown popover menu in [`SettingsView`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DropdownId {
    DisplayResolution,
    DisplayRefreshRate,
    DefaultApp(DefaultAppCategory),
    Timezone,
    LocaleLang,
    LocaleTime,
    LocaleNumeric,
    LocaleMonetary,
    LocaleMeasurement,
    KeyboardLayout,
    KeyboardVariant,
    SoundOutput,
    SoundInput,
    NotificationPosition,
    NotificationLowTimeout,
    NotificationNormalTimeout,
    LauncherTerminal,
    AddAutostartApp,
    FingerprintFinger,
    FirewallZone,
    PowerLidCloseAc,
    PowerLidCloseBattery,
    PowerCriticalBatteryAction,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct DropdownOption {
    pub label: String,
    pub subtitle: Option<String>,
    pub selected: bool,
    pub action: SettingsAction,
}

pub(super) type DropdownRegistry = HashMap<DropdownId, Vec<DropdownOption>>;

/// Focusable text input fields in the Add Printer modal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AddPrinterField {
    #[default]
    Uri,
    Name,
    Location,
    PpdSearch,
}

/// Focusable text input fields in the Printer Details modal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrinterDetailsField {
    #[default]
    Info,
    Location,
    DeviceUri,
    PpdSearch,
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
    Scrollbar,
    WifiListScrollbar,
    ModalBodyScrollbar,
    DropdownScrollbar,
    AutostartInfo,
}

/// Sidebar Studio settings view laid out with `taffy` and painted via [`GlesRenderer`].
pub struct SettingsView {
    active_page: SettingsPage,
    scroll_offset: f32,
    scroll_target: f32,
    max_scroll: f32,
    content_height: f32,
    content_rect: RectF,
    last_scale: f32,
    scrollbar_drag_grab_y: Option<f32>,
    spinner_frame: u8,
    wifi_list_scroll: f32,
    wifi_list_max_scroll: f32,
    wifi_list_content_height: f32,
    wifi_list_rect: Option<RectF>,
    wifi_list_drag_grab_y: Option<f32>,
    wifi_list_layout: LayoutOutput,
    wifi_list_hits: HashMap<HitId, SettingsAction>,
    hovered: Option<HoverTarget>,
    chrome_layout: LayoutOutput,
    content_layout: LayoutOutput,
    chrome_hits: HashMap<HitId, SettingsAction>,
    content_hits: HashMap<HitId, SettingsAction>,
    sidebar_nav_rect: Option<RectF>,
    sidebar_nav_layout: LayoutOutput,
    sidebar_nav_hits: HashMap<HitId, SettingsAction>,
    sidebar_scroll: f32,
    sidebar_max_scroll: f32,
    laid_out_sidebar_scroll: f32,
    slider_rects: Vec<(SettingsSlider, RectF)>,
    modal: Option<SettingsModal>,
    modal_layout: LayoutOutput,
    modal_hits: HashMap<HitId, SettingsAction>,
    modal_input_rects: Vec<RectF>,
    modal_body_rect: Option<RectF>,
    modal_body_drag_grab_y: Option<f32>,
    modal_body_layout: LayoutOutput,
    modal_body_hits: HashMap<HitId, SettingsAction>,
    modal_scroll: f32,
    modal_max_scroll: f32,
    laid_out_modal_scroll: f32,
    open_dropdown: Option<DropdownId>,
    dropdown_layout: LayoutOutput,
    dropdown_hits: HashMap<HitId, SettingsAction>,
    dropdown_list_rect: Option<RectF>,
    dropdown_list_layout: LayoutOutput,
    dropdown_list_hits: HashMap<HitId, SettingsAction>,
    dropdown_scroll: f32,
    dropdown_max_scroll: f32,
    laid_out_dropdown_scroll: f32,
    dropdown_drag_grab_y: Option<f32>,
    icon_cache: LauncherIconCache,
    content_icon_slots: Vec<(RectF, Option<String>, String)>,
    dropdown_icon_slots: Vec<(RectF, Option<String>, String)>,
    autostart_info_rect: Option<RectF>,
    tooltip_layout: LayoutOutput,
    confirming_remove_printer: Option<String>,
    confirm_remove_vpn: Option<String>,
    tailscale_peers_expanded: bool,
    selected_enroll_finger: String,
    selected_firewall_zone: Option<String>,
    ddc: DdcSnapshot,
    ddc_connectors: Vec<String>,
    layout_valid: bool,
    laid_out_size: (u32, u32, u32), // (phys_w, phys_h, scale.to_bits())
    laid_out_atlas_gen: u64,
    laid_out_scroll_offset: f32,
    laid_out_wifi_scroll: f32,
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
            scroll_target: 0.0,
            max_scroll: 0.0,
            content_height: 0.0,
            content_rect: RectF { x: 0.0, y: 0.0, width: 1.0, height: 1.0 },
            last_scale: 1.0,
            scrollbar_drag_grab_y: None,
            spinner_frame: 0,
            wifi_list_scroll: 0.0,
            wifi_list_max_scroll: 0.0,
            wifi_list_content_height: 0.0,
            wifi_list_rect: None,
            wifi_list_drag_grab_y: None,
            wifi_list_layout: LayoutOutput::default(),
            wifi_list_hits: HashMap::new(),
            hovered: None,
            chrome_layout: LayoutOutput::default(),
            content_layout: LayoutOutput::default(),
            chrome_hits: HashMap::new(),
            content_hits: HashMap::new(),
            sidebar_nav_rect: None,
            sidebar_nav_layout: LayoutOutput::default(),
            sidebar_nav_hits: HashMap::new(),
            sidebar_scroll: 0.0,
            sidebar_max_scroll: 0.0,
            laid_out_sidebar_scroll: 0.0,
            slider_rects: Vec::new(),
            modal: None,
            modal_layout: LayoutOutput::default(),
            modal_hits: HashMap::new(),
            modal_input_rects: Vec::new(),
            modal_body_rect: None,
            modal_body_drag_grab_y: None,
            modal_body_layout: LayoutOutput::default(),
            modal_body_hits: HashMap::new(),
            modal_scroll: 0.0,
            modal_max_scroll: 0.0,
            laid_out_modal_scroll: 0.0,
            open_dropdown: None,
            dropdown_layout: LayoutOutput::default(),
            dropdown_hits: HashMap::new(),
            dropdown_list_rect: None,
            dropdown_list_layout: LayoutOutput::default(),
            dropdown_list_hits: HashMap::new(),
            dropdown_scroll: 0.0,
            dropdown_max_scroll: 0.0,
            laid_out_dropdown_scroll: 0.0,
            dropdown_drag_grab_y: None,
            icon_cache: LauncherIconCache::new(),
            content_icon_slots: Vec::new(),
            dropdown_icon_slots: Vec::new(),
            autostart_info_rect: None,
            tooltip_layout: LayoutOutput::default(),
            confirming_remove_printer: None,
            confirm_remove_vpn: None,
            tailscale_peers_expanded: false,
            selected_enroll_finger: "right-index-finger".to_string(),
            selected_firewall_zone: None,
            ddc: DdcSnapshot::default(),
            ddc_connectors: Vec::new(),
            layout_valid: false,
            laid_out_size: (0, 0, 0),
            laid_out_atlas_gen: 0,
            laid_out_scroll_offset: 0.0,
            laid_out_wifi_scroll: 0.0,
        }
    }

    /// Return the currently open modal, if any.
    pub fn modal(&self) -> Option<&SettingsModal> {
        self.modal.as_ref()
    }

    /// Return the currently open dropdown popover ID, if any.
    pub fn open_dropdown_id(&self) -> Option<DropdownId> {
        self.open_dropdown
    }

    /// Toggle a dropdown popover by `id`, returning `true` if it is now open.
    pub fn toggle_dropdown(&mut self, id: DropdownId) -> bool {
        self.scroll_target = self.scroll_offset;
        self.hovered = None;
        self.dropdown_scroll = 0.0;
        self.dropdown_drag_grab_y = None;
        self.layout_valid = false;
        if self.open_dropdown == Some(id) {
            self.open_dropdown = None;
            false
        } else {
            self.open_dropdown = Some(id);
            true
        }
    }

    /// Close any open dropdown popover, returning `true` if one was open.
    pub fn close_dropdown(&mut self) -> bool {
        if self.open_dropdown.take().is_some() {
            self.hovered = None;
            self.dropdown_scroll = 0.0;
            self.dropdown_drag_grab_y = None;
            self.layout_valid = false;
            true
        } else {
            false
        }
    }

    /// Open the inline Wi-Fi passphrase modal for `ssid`.
    pub fn open_wifi_password_modal(&mut self, ssid: String) {
        self.close_dropdown();
        self.modal = Some(SettingsModal::WifiPassword {
            ssid,
            input: TextInput::new(128),
            show_password: false,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Open the live keyboard shortcut capture modal for `old_combo`.
    pub fn open_shortcut_capture_modal(&mut self, old_combo: String, action_label: String) {
        self.close_dropdown();
        self.modal = Some(SettingsModal::ShortcutCapture {
            old_combo,
            action_label,
            captured: None,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Open the inline modal to add a per-application notification rule.
    pub fn open_add_notification_app_modal(&mut self) {
        self.close_dropdown();
        self.modal =
            Some(SettingsModal::AddNotificationApp { input: TextInput::new(128), error: None });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Return the current text input when the add-notification-app modal is open.
    pub fn add_notification_app_input(&self) -> Option<&str> {
        match &self.modal {
            Some(SettingsModal::AddNotificationApp { input, .. }) => Some(input.text()),
            _ => None,
        }
    }

    /// Open the inline modal to set a custom notification sound file path.
    pub fn open_notification_sound_file_modal(&mut self, current: Option<&str>) {
        self.close_dropdown();
        let mut input = TextInput::new(512);
        if let Some(path) = current {
            input.set_text(path);
        }
        self.modal = Some(SettingsModal::SetNotificationSoundFile { input, error: None });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Return the current text input when the notification-sound-file modal is open.
    pub fn notification_sound_file_input(&self) -> Option<&str> {
        match &self.modal {
            Some(SettingsModal::SetNotificationSoundFile { input, .. }) => Some(input.text()),
            _ => None,
        }
    }

    /// Open the inline modal to import a NetworkManager VPN profile (`.conf` or `.ovpn`).
    pub fn open_import_vpn_modal(&mut self) {
        self.modal = Some(SettingsModal::ImportVpn {
            input: TextInput::new(512),
            kind: VpnImportKind::WireGuard,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Select the VPN import profile kind inside the Import VPN modal.
    pub fn set_import_vpn_kind(&mut self, kind: VpnImportKind) {
        if let Some(SettingsModal::ImportVpn { kind: slot, error, .. }) = &mut self.modal {
            *slot = kind;
            *error = None;
            self.layout_valid = false;
        }
    }

    /// Return `(path, kind)` when the Import VPN modal is open.
    pub fn import_vpn_submission(&self) -> Option<(String, VpnImportKind)> {
        match &self.modal {
            Some(SettingsModal::ImportVpn { input, kind, .. }) => {
                Some((input.text().trim().to_string(), *kind))
            }
            _ => None,
        }
    }

    /// Open the inline modal to add a custom startup command.
    pub fn open_add_autostart_modal(&mut self) {
        self.close_dropdown();
        self.modal = Some(SettingsModal::AddAutostart {
            name: TextInput::new(128),
            command: TextInput::new(512),
            active_field: 0,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Focus a text field inside the Add Startup Command modal (`0` = name, `1` = command).
    pub fn focus_add_autostart_field(&mut self, field: u8) {
        if let Some(SettingsModal::AddAutostart { active_field, .. }) = &mut self.modal {
            *active_field = field.min(1);
            self.layout_valid = false;
        }
    }

    /// Return `(name, command)` when the Add Startup Command modal is open.
    pub fn add_autostart_fields(&self) -> Option<(&str, &str)> {
        match &self.modal {
            Some(SettingsModal::AddAutostart { name, command, .. }) => {
                Some((name.text(), command.text()))
            }
            _ => None,
        }
    }

    /// Select the active firewall zone displayed in the Wi-Fi & Network firewall section.
    pub fn set_selected_firewall_zone(&mut self, zone: String) {
        self.selected_firewall_zone = Some(zone);
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Open the inline modal to add a custom firewall port or range in `zone`.
    pub fn open_add_firewall_port_modal(&mut self, zone: String) {
        self.close_dropdown();
        self.modal = Some(SettingsModal::AddFirewallPort {
            zone,
            port: TextInput::new(32),
            protocol: FirewallProtocol::Tcp,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Update the protocol pill selected in the Add Firewall Port modal.
    pub fn set_firewall_modal_protocol(&mut self, protocol: FirewallProtocol) {
        if let Some(SettingsModal::AddFirewallPort { protocol: slot, error, .. }) = &mut self.modal
        {
            *slot = protocol;
            *error = None;
        }
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Return `(zone, port, protocol)` when the Add Firewall Port modal is open.
    pub fn add_firewall_port_submission(&self) -> Option<(String, String, FirewallProtocol)> {
        match &self.modal {
            Some(SettingsModal::AddFirewallPort { zone, port, protocol, .. }) => {
                Some((zone.clone(), port.text().trim().to_string(), *protocol))
            }
            _ => None,
        }
    }

    /// Open the Add Printer modal with discovery, manual URI inputs, and PPD driver picker.
    pub fn open_add_printer_modal(&mut self) {
        self.close_dropdown();
        self.modal = Some(SettingsModal::AddPrinter {
            uri: TextInput::new(256),
            name: TextInput::new(64),
            location: TextInput::new(128),
            ppd_search: TextInput::new(128),
            selected_ppd: None,
            selected_info: String::new(),
            name_auto_filled: true,
            focused: AddPrinterField::Uri,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Focus a text field inside the Add Printer modal.
    pub fn focus_add_printer_field(&mut self, field: AddPrinterField) {
        if let Some(SettingsModal::AddPrinter { focused, .. }) = &mut self.modal {
            *focused = field;
            self.layout_valid = false;
        }
    }

    /// Select or clear the pending PPD driver inside the Add Printer modal.
    pub fn select_add_printer_ppd(&mut self, ppd: Option<String>) {
        if let Some(SettingsModal::AddPrinter { selected_ppd, error, .. }) = &mut self.modal {
            *selected_ppd = ppd;
            *error = None;
            self.layout_valid = false;
        }
    }

    /// Populate Add Printer inputs from a discovered device and focus Queue Name.
    pub fn select_discovered_printer(&mut self, uri: &str, info: &str, location: &str) {
        if let Some(SettingsModal::AddPrinter {
            uri: uri_input,
            name: name_input,
            location: location_input,
            selected_ppd,
            selected_info,
            name_auto_filled,
            focused,
            error,
            ..
        }) = &mut self.modal
        {
            uri_input.set_text(uri);
            *selected_ppd = None;
            *selected_info = info.to_string();
            if name_input.text().is_empty() || *name_auto_filled {
                name_input.set_text(printers::sanitize_queue_name(info));
                *name_auto_filled = true;
            }
            location_input.set_text(location);
            *error = None;
            *focused = AddPrinterField::Name;
            self.layout_valid = false;
        }
    }

    /// Validate and consume the Add Printer modal submission, returning
    /// `(name, uri, ppd, info, location)`.
    pub fn take_add_printer_submission(
        &mut self,
    ) -> Result<(String, String, String, String, String), String> {
        let Some(SettingsModal::AddPrinter {
            uri,
            name,
            location,
            selected_ppd,
            selected_info,
            error,
            ..
        }) = &mut self.modal
        else {
            return Err("Add Printer modal is not open".to_string());
        };

        let uri_val = uri.text().trim().to_string();
        if !uri_val.contains("://") {
            let msg =
                "Enter a valid printer URI (e.g. ipp://, socket://, lpd://, usb://)".to_string();
            *error = Some(msg.clone());
            self.layout_valid = false;
            return Err(msg);
        }

        let name_val = name.text().trim().to_string();
        if name_val.is_empty()
            || name_val
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '/' | '#' | '?'))
        {
            let msg = "Queue name must be non-empty without spaces, /, #, or ?".to_string();
            *error = Some(msg.clone());
            self.layout_valid = false;
            return Err(msg);
        }

        let ppd_val = if let Some(ppd) = selected_ppd.as_ref() {
            ppd.clone()
        } else if crate::printers::uri_supports_everywhere(&uri_val) {
            "everywhere".to_string()
        } else {
            let msg = "Select a driver/PPD below for non-IPP printers".to_string();
            *error = Some(msg.clone());
            self.layout_valid = false;
            return Err(msg);
        };

        let location_val = location.text().trim().to_string();
        let info_val =
            if selected_info.trim().is_empty() { name_val.clone() } else { selected_info.clone() };

        self.modal = None;
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
        Ok((name_val, uri_val, ppd_val, info_val, location_val))
    }

    /// Open the Printing Options modal for `printer_name`.
    pub fn open_printer_options_modal(&mut self, printer_name: String) {
        self.close_dropdown();
        self.modal = Some(SettingsModal::PrinterOptions {
            printer_name,
            pending: BTreeMap::new(),
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Record a pending IPP option selection in the Printing Options modal.
    pub fn select_printer_option(&mut self, key: String, value: String) {
        if let Some(SettingsModal::PrinterOptions { pending, error, .. }) = &mut self.modal {
            pending.insert(key, value);
            *error = None;
            self.layout_valid = false;
        }
    }

    /// Consume the Printing Options modal, returning `(printer_name, changed_options)` if any
    /// pending selections differ from `loaded_options`.
    pub fn take_printer_options_submission(
        &mut self,
        loaded_options: &BTreeMap<String, crate::printers::PrinterOptions>,
    ) -> Option<(String, BTreeMap<String, Option<String>>)> {
        if !matches!(self.modal, Some(SettingsModal::PrinterOptions { .. })) {
            return None;
        }
        let Some(SettingsModal::PrinterOptions { printer_name, pending, .. }) = self.modal.take()
        else {
            return None;
        };

        let current = loaded_options.get(&printer_name);
        let mut changes = BTreeMap::new();
        for (key, new_val) in pending {
            let current_default = current.and_then(|opts| match key.as_str() {
                "media" => opts.media_default.as_deref(),
                "sides" => opts.sides_default.as_deref(),
                "print-color-mode" => opts.color_mode_default.as_deref(),
                "orientation-requested" => opts.orientation_default.as_deref(),
                "print-quality" => opts.quality_default.as_deref(),
                "printer-resolution" => opts.resolution_default.as_deref(),
                _ => None,
            });
            if current_default != Some(new_val.as_str()) {
                changes.insert(key, Some(new_val));
            }
        }

        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
        if changes.is_empty() {
            None
        } else {
            Some((printer_name, changes))
        }
    }

    /// Open the Printer Details modal pre-filled from `printer`.
    pub fn open_printer_details_modal(&mut self, printer: &crate::printers::PrinterInfo) {
        self.close_dropdown();
        let mut info = TextInput::new(128);
        info.set_text(&printer.info);
        let mut location = TextInput::new(128);
        location.set_text(&printer.location);
        let mut device_uri = TextInput::new(256);
        device_uri.set_text(&printer.device_uri);
        self.modal = Some(SettingsModal::PrinterDetails {
            printer_name: printer.name.clone(),
            info,
            location,
            device_uri,
            shared: printer.is_shared,
            ppd_search: TextInput::new(128),
            selected_ppd: None,
            focused: PrinterDetailsField::Info,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Focus a text field inside the Printer Details modal.
    pub fn focus_printer_details_field(&mut self, field: PrinterDetailsField) {
        if let Some(SettingsModal::PrinterDetails { focused, .. }) = &mut self.modal {
            *focused = field;
            self.layout_valid = false;
        }
    }

    /// Toggle the network sharing flag inside the Printer Details modal.
    pub fn toggle_printer_details_shared(&mut self) {
        if let Some(SettingsModal::PrinterDetails { shared, error, .. }) = &mut self.modal {
            *shared = !*shared;
            *error = None;
            self.layout_valid = false;
        }
    }

    /// Select or clear the pending PPD driver inside the Printer Details modal.
    pub fn select_printer_details_ppd(&mut self, ppd: Option<String>) {
        if let Some(SettingsModal::PrinterDetails { selected_ppd, error, .. }) = &mut self.modal {
            *selected_ppd = ppd;
            *error = None;
            self.layout_valid = false;
        }
    }

    /// Validate and consume the Printer Details modal submission, returning
    /// `(name, info, location, device_uri, shared, new_ppd)`.
    #[allow(clippy::type_complexity)]
    pub fn take_printer_details_submission(
        &mut self,
    ) -> Result<(String, String, String, String, bool, Option<String>), String> {
        let Some(SettingsModal::PrinterDetails {
            printer_name,
            info,
            location,
            device_uri,
            shared,
            selected_ppd,
            error,
            ..
        }) = &mut self.modal
        else {
            return Err("Printer Details modal is not open".to_string());
        };

        let uri_val = device_uri.text().trim().to_string();
        if !uri_val.contains("://") {
            let msg = "Enter a valid device URI (e.g. ipp://, socket://, usb://)".to_string();
            *error = Some(msg.clone());
            self.layout_valid = false;
            return Err(msg);
        }

        let name_val = printer_name.clone();
        let info_val = info.text().trim().to_string();
        let location_val = location.text().trim().to_string();
        let shared_val = *shared;
        let ppd_val = selected_ppd.clone();

        self.modal = None;
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
        Ok((name_val, info_val, location_val, uri_val, shared_val, ppd_val))
    }
    /// Open the Weather city search modal.
    pub fn open_weather_location_modal(&mut self) {
        self.close_dropdown();
        self.modal = Some(SettingsModal::WeatherLocation {
            query: TextInput::new(128),
            results: Vec::new(),
            searching: false,
            error: None,
        });
        self.modal_scroll = 0.0;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Return the current search query when the Weather location modal is open.
    pub fn weather_location_query(&self) -> Option<&str> {
        match &self.modal {
            Some(SettingsModal::WeatherLocation { query, .. }) => Some(query.text()),
            _ => None,
        }
    }

    /// Mark the Weather location modal as actively searching (clearing previous errors and results).
    pub fn set_weather_searching(&mut self, searching: bool) {
        if let Some(SettingsModal::WeatherLocation { searching: slot, error, results, .. }) =
            &mut self.modal
        {
            *slot = searching;
            if searching {
                *error = None;
                results.clear();
            }
            self.layout_valid = false;
        }
    }

    /// Update the Weather location modal with geocoding search results or an error message.
    pub fn set_weather_search_results(&mut self, res: Result<Vec<GeoSearchResult>, String>) {
        if let Some(SettingsModal::WeatherLocation { results, searching, error, .. }) =
            &mut self.modal
        {
            *searching = false;
            match res {
                Ok(items) => {
                    *error = if items.is_empty() {
                        Some("No matching cities found".to_string())
                    } else {
                        None
                    };
                    *results = items;
                }
                Err(err) => {
                    results.clear();
                    *error = Some(err);
                }
            }
            self.layout_valid = false;
        }
    }

    /// Close any open modal and clear active hover state.
    pub fn close_modal(&mut self) {
        self.modal = None;
        self.modal_input_rects.clear();
        self.modal_scroll = 0.0;
        self.modal_body_drag_grab_y = None;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Toggle passphrase visibility when the Wi-Fi password modal is open.
    pub fn toggle_modal_show_password(&mut self) {
        if let Some(SettingsModal::WifiPassword { show_password, .. }) = &mut self.modal {
            *show_password = !*show_password;
        }
        self.layout_valid = false;
    }

    /// Update the validation or connection error shown in the active modal.
    pub fn set_modal_error(&mut self, error: Option<String>) {
        match &mut self.modal {
            Some(SettingsModal::WifiPassword { error: slot, .. })
            | Some(SettingsModal::ShortcutCapture { error: slot, .. })
            | Some(SettingsModal::AddNotificationApp { error: slot, .. })
            | Some(SettingsModal::SetNotificationSoundFile { error: slot, .. })
            | Some(SettingsModal::ImportVpn { error: slot, .. })
            | Some(SettingsModal::AddAutostart { error: slot, .. })
            | Some(SettingsModal::AddPrinter { error: slot, .. })
            | Some(SettingsModal::PrinterOptions { error: slot, .. })
            | Some(SettingsModal::PrinterDetails { error: slot, .. })
            | Some(SettingsModal::AddFirewallPort { error: slot, .. })
            | Some(SettingsModal::WeatherLocation { error: slot, .. }) => {
                *slot = error;
            }
            _ => {}
        }
        self.layout_valid = false;
    }

    /// Return `(ssid, passphrase)` when the Wi-Fi password modal is open.
    pub fn wifi_password_credentials(&self) -> Option<(String, String)> {
        match &self.modal {
            Some(SettingsModal::WifiPassword { ssid, input, .. }) => {
                Some((ssid.clone(), input.text().to_string()))
            }
            _ => None,
        }
    }

    /// Synchronize the Bluetooth pairing modal with `DbusSnapshot.bluetooth.pending_pairing`.
    pub fn sync_bluetooth_pairing_modal(
        &mut self,
        pending: Option<&BluetoothPairingPrompt>,
    ) -> bool {
        match (pending, &mut self.modal) {
            (Some(p), Some(SettingsModal::BluetoothPairing { prompt, .. }))
                if prompt.request_id == p.request_id =>
            {
                if *prompt != *p {
                    *prompt = p.clone();
                    self.layout_valid = false;
                    true
                } else {
                    false
                }
            }
            (Some(p), None) | (Some(p), Some(SettingsModal::BluetoothPairing { .. })) => {
                self.close_dropdown();
                self.modal = Some(SettingsModal::BluetoothPairing {
                    prompt: p.clone(),
                    input: TextInput::new(32),
                    error: None,
                });
                self.modal_scroll = 0.0;
                self.hovered = None;
                self.layout_valid = false;
                true
            }
            (Some(_), Some(_)) => false,
            (None, Some(SettingsModal::BluetoothPairing { .. })) => {
                self.modal = None;
                self.modal_scroll = 0.0;
                self.hovered = None;
                self.layout_valid = false;
                true
            }
            (None, _) => false,
        }
    }

    /// Route a key press into the active modal, returning [`SettingsKeyOutcome::Unhandled`]
    /// when no modal is open.
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        modifiers: KeyModifiers,
    ) -> SettingsKeyOutcome {
        if self.modal.is_none()
            && self.open_dropdown.is_some()
            && keysym == xkbcommon::xkb::keysyms::KEY_Escape
        {
            self.close_dropdown();
            return SettingsKeyOutcome::Redraw;
        }
        let Some(modal) = &mut self.modal else {
            return SettingsKeyOutcome::Unhandled;
        };
        self.layout_valid = false;

        let is_escape = keysym == xkbcommon::xkb::keysyms::KEY_Escape;
        let is_enter = keysym == xkbcommon::xkb::keysyms::KEY_Return
            || keysym == xkbcommon::xkb::keysyms::KEY_KP_Enter;

        match modal {
            SettingsModal::WifiPassword { input, error, .. } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitWifiPassword);
                }
                if input.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::BluetoothPairing { prompt, input, error } => {
                let request_id = prompt.request_id;
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Action(SettingsAction::CancelBluetoothPairing(
                        request_id,
                    ));
                }
                if is_enter {
                    let action = match prompt.kind {
                        BluetoothPairingKind::ConfirmPasskey(_)
                        | BluetoothPairingKind::Authorize
                        | BluetoothPairingKind::AuthorizeService { .. } => {
                            SettingsAction::ConfirmBluetoothPairing { request_id, pin: None }
                        }
                        BluetoothPairingKind::DisplayPasskey { .. }
                        | BluetoothPairingKind::DisplayPinCode(_) => {
                            SettingsAction::CancelBluetoothPairing(request_id)
                        }
                        BluetoothPairingKind::RequestPinCode => {
                            let trimmed = input.text().trim().to_string();
                            if trimmed.is_empty() {
                                *error = Some("PIN cannot be empty".into());
                                return SettingsKeyOutcome::Redraw;
                            }
                            SettingsAction::ConfirmBluetoothPairing {
                                request_id,
                                pin: Some(trimmed),
                            }
                        }
                        BluetoothPairingKind::RequestPasskey => {
                            let trimmed = input.text().trim().to_string();
                            if trimmed
                                .parse::<u32>()
                                .ok()
                                .filter(|&n| n <= 999_999)
                                .is_none()
                            {
                                *error = Some("Enter a 6-digit numeric passkey".into());
                                return SettingsKeyOutcome::Redraw;
                            }
                            SettingsAction::ConfirmBluetoothPairing {
                                request_id,
                                pin: Some(trimmed),
                            }
                        }
                    };
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Action(action);
                }
                if matches!(
                    prompt.kind,
                    BluetoothPairingKind::RequestPinCode | BluetoothPairingKind::RequestPasskey
                ) && input.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed
                {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::ShortcutCapture { old_combo, captured, error, .. } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter
                    && !modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.logo
                    && !modifiers.shift
                {
                    if let Some(new_combo) = captured {
                        return SettingsKeyOutcome::Action(SettingsAction::RebindShortcut {
                            old_combo: old_combo.clone(),
                            new_combo: new_combo.clone(),
                        });
                    }
                    *error = Some("Press a key combination first".into());
                    return SettingsKeyOutcome::Redraw;
                }
                if let Some(combo) = format_captured_shortcut(keysym, modifiers) {
                    *captured = Some(combo);
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::AddNotificationApp { input, error } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitAddNotificationApp);
                }
                if input.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::SetNotificationSoundFile { input, error } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitNotificationSoundFile);
                }
                if input.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::ImportVpn { input, kind, error } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitImportVpn);
                }
                if input.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                    if let Some(detected) = VpnImportKind::from_path(input.text()) {
                        *kind = detected;
                    }
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::AddAutostart { name, command, active_field, error } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitAddAutostart);
                }
                let is_shift_tab = keysym == xkbcommon::xkb::keysyms::KEY_ISO_Left_Tab
                    || (keysym == xkbcommon::xkb::keysyms::KEY_Tab && modifiers.shift);
                let is_tab = keysym == xkbcommon::xkb::keysyms::KEY_Tab && !modifiers.shift;
                if is_shift_tab || is_tab {
                    *active_field = if *active_field == 0 { 1 } else { 0 };
                    return SettingsKeyOutcome::Redraw;
                }
                let target = if *active_field == 0 { name } else { command };
                if target.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::AddPrinter {
                uri,
                name,
                location,
                ppd_search,
                name_auto_filled,
                focused,
                error,
                ..
            } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitAddPrinter);
                }
                let is_shift_tab = keysym == xkbcommon::xkb::keysyms::KEY_ISO_Left_Tab
                    || (keysym == xkbcommon::xkb::keysyms::KEY_Tab && modifiers.shift);
                let is_tab = keysym == xkbcommon::xkb::keysyms::KEY_Tab && !modifiers.shift;
                if is_shift_tab {
                    *focused = match *focused {
                        AddPrinterField::Uri => AddPrinterField::PpdSearch,
                        AddPrinterField::Name => AddPrinterField::Uri,
                        AddPrinterField::Location => AddPrinterField::Name,
                        AddPrinterField::PpdSearch => AddPrinterField::Location,
                    };
                    return SettingsKeyOutcome::Redraw;
                }
                if is_tab {
                    *focused = match *focused {
                        AddPrinterField::Uri => AddPrinterField::Name,
                        AddPrinterField::Name => AddPrinterField::Location,
                        AddPrinterField::Location => AddPrinterField::PpdSearch,
                        AddPrinterField::PpdSearch => AddPrinterField::Uri,
                    };
                    return SettingsKeyOutcome::Redraw;
                }
                let target = match *focused {
                    AddPrinterField::Uri => uri,
                    AddPrinterField::Name => name,
                    AddPrinterField::Location => location,
                    AddPrinterField::PpdSearch => ppd_search,
                };
                if target.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                    if *focused == AddPrinterField::Name {
                        *name_auto_filled = false;
                    }
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::PrinterOptions { .. } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitPrinterOptions);
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::PrinterDetails {
                info,
                location,
                device_uri,
                ppd_search,
                focused,
                error,
                ..
            } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitPrinterDetails);
                }
                let is_shift_tab = keysym == xkbcommon::xkb::keysyms::KEY_ISO_Left_Tab
                    || (keysym == xkbcommon::xkb::keysyms::KEY_Tab && modifiers.shift);
                let is_tab = keysym == xkbcommon::xkb::keysyms::KEY_Tab && !modifiers.shift;
                if is_shift_tab {
                    *focused = match *focused {
                        PrinterDetailsField::Info => PrinterDetailsField::PpdSearch,
                        PrinterDetailsField::Location => PrinterDetailsField::Info,
                        PrinterDetailsField::DeviceUri => PrinterDetailsField::Location,
                        PrinterDetailsField::PpdSearch => PrinterDetailsField::DeviceUri,
                    };
                    return SettingsKeyOutcome::Redraw;
                }
                if is_tab {
                    *focused = match *focused {
                        PrinterDetailsField::Info => PrinterDetailsField::Location,
                        PrinterDetailsField::Location => PrinterDetailsField::DeviceUri,
                        PrinterDetailsField::DeviceUri => PrinterDetailsField::PpdSearch,
                        PrinterDetailsField::PpdSearch => PrinterDetailsField::Info,
                    };
                    return SettingsKeyOutcome::Redraw;
                }
                let target = match *focused {
                    PrinterDetailsField::Info => info,
                    PrinterDetailsField::Location => location,
                    PrinterDetailsField::DeviceUri => device_uri,
                    PrinterDetailsField::PpdSearch => ppd_search,
                };
                if target.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::AddFirewallPort { port, error, .. } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SubmitAddFirewallPort);
                }
                if port.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
            SettingsModal::WeatherLocation { query, error, .. } => {
                if is_escape {
                    self.modal = None;
                    self.modal_scroll = 0.0;
                    self.hovered = None;
                    return SettingsKeyOutcome::Redraw;
                }
                if is_enter {
                    return SettingsKeyOutcome::Action(SettingsAction::SearchWeatherLocation);
                }
                if query.handle_key(keysym, utf8, modifiers) == TextInputEvent::Changed {
                    *error = None;
                }
                SettingsKeyOutcome::Redraw
            }
        }
    }

    /// Return the currently selected [`SettingsPage`].
    pub fn active_page(&self) -> SettingsPage {
        self.active_page
    }

    /// Update the external DDC/CI display brightness snapshot displayed on the Displays page.
    pub fn set_ddc(&mut self, ddc: DdcSnapshot) {
        if self.ddc != ddc {
            self.ddc_connectors = ddc
                .displays
                .iter()
                .take(MAX_DDC_SLIDERS)
                .map(|d| d.connector.clone())
                .collect();
            self.ddc = ddc;
            self.layout_valid = false;
        }
    }

    /// Update the animated spinner frame used while Wi-Fi, Bluetooth, or Printers is busy.
    pub fn set_spinner_frame(&mut self, frame: u8) {
        self.spinner_frame = frame;
        self.layout_valid = false;
    }

    /// Set or clear the printer name awaiting inline two-step remove confirmation.
    pub fn set_confirming_remove_printer(&mut self, name: Option<String>) {
        self.confirming_remove_printer = name;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Set or clear the VPN connection path awaiting inline two-step remove confirmation.
    pub fn set_confirm_remove_vpn(&mut self, conn_path: Option<String>) {
        self.confirm_remove_vpn = conn_path;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Toggle whether the Tailscale peer list is expanded on the Wi-Fi & Network page.
    pub fn toggle_tailscale_peers_expanded(&mut self) {
        self.tailscale_peers_expanded = !self.tailscale_peers_expanded;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Return the currently selected finger identifier for fingerprint enrollment.
    pub fn selected_enroll_finger(&self) -> &str {
        &self.selected_enroll_finger
    }

    /// Set the finger identifier selected for fingerprint enrollment.
    pub fn set_selected_enroll_finger(&mut self, finger: String) {
        self.selected_enroll_finger = finger;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Switches page, resetting `scroll_offset = 0.0` and `hovered = None`.
    pub fn set_active_page(&mut self, page: SettingsPage) {
        self.close_dropdown();
        self.active_page = page;
        self.scroll_offset = 0.0;
        self.scroll_target = 0.0;
        self.scrollbar_drag_grab_y = None;
        self.wifi_list_scroll = 0.0;
        self.wifi_list_drag_grab_y = None;
        self.confirming_remove_printer = None;
        self.confirm_remove_vpn = None;
        self.hovered = None;
        self.layout_valid = false;
    }

    /// Scrolls the active scrollable modal body or content pane immediately by `delta_phys_px`
    /// physical pixels, clamped to its scroll bounds.
    pub fn scroll_by(&mut self, delta_phys_px: f32) -> bool {
        if !delta_phys_px.is_finite() {
            return false;
        }
        if self.modal.is_some() {
            if self.modal_max_scroll <= 0.0 {
                return false;
            }
            let next = (self.modal_scroll + delta_phys_px).clamp(0.0, self.modal_max_scroll);
            if (next - self.modal_scroll).abs() < 1e-3 {
                return false;
            }
            self.modal_scroll = next;
            if self.layout_valid {
                self.sync_cached_scroll_offsets();
            }
            return true;
        }
        if self.open_dropdown.is_some() {
            self.close_dropdown();
        }
        let next = (self.scroll_offset + delta_phys_px).clamp(0.0, self.max_scroll);
        self.scroll_target = next;
        if (next - self.scroll_offset).abs() < 1e-3 {
            return false;
        }
        self.scroll_offset = next;
        if self.layout_valid {
            self.sync_cached_scroll_offsets();
        }
        true
    }

    fn wifi_list_visible_clip(&self) -> Option<RectF> {
        let wr = self.wifi_list_rect?;
        let x0 = wr.x.max(self.content_rect.x);
        let y0 = wr.y.max(self.content_rect.y);
        let x1 = (wr.x + wr.width).min(self.content_rect.x + self.content_rect.width);
        let y1 = (wr.y + wr.height).min(self.content_rect.y + self.content_rect.height);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(RectF { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
    }

    /// Queue an adaptive, smooth-gliding scroll delta from a Wayland vertical pointer axis event.
    /// Small continuous deltas (touchpad two-finger scroll) use a 1.5× multiplier, while discrete
    /// mouse-wheel notches (`|value| >= 8.0`) use a 4.0× multiplier.
    /// When the pointer hovers the inner scrollable Wi-Fi network list and it can scroll in the
    /// requested direction, scrolls that list first.
    pub fn scroll_axis_smooth(
        &mut self,
        logical_delta: f64,
        scale: f32,
        pointer_phys: Option<(f32, f32)>,
    ) -> bool {
        if !logical_delta.is_finite() {
            return false;
        }
        let s = if scale.is_finite() { scale.max(0.5) } else { 1.0 };
        let mult = if logical_delta.abs() < 8.0 { 1.5 } else { 4.0 };
        let delta_phys = logical_delta as f32 * mult * s;

        if self.modal.is_some() {
            if self.modal_max_scroll <= 0.0 {
                return false;
            }
            let next = (self.modal_scroll + delta_phys).clamp(0.0, self.modal_max_scroll);
            if (next - self.modal_scroll).abs() < 1e-3 {
                return false;
            }
            self.modal_scroll = next;
            if self.layout_valid {
                self.sync_cached_scroll_offsets();
            }
            return true;
        }

        if self.open_dropdown.is_some() {
            if let (Some((px, py)), Some(clip)) = (pointer_phys, self.dropdown_list_rect) {
                if rect_contains(clip, px, py) {
                    let next =
                        (self.dropdown_scroll + delta_phys).clamp(0.0, self.dropdown_max_scroll);
                    let changed = (next - self.dropdown_scroll).abs() >= 1e-3;
                    if changed {
                        self.dropdown_scroll = next;
                        if self.layout_valid {
                            self.sync_cached_scroll_offsets();
                        }
                    }
                    return changed;
                }
            }
            self.close_dropdown();
            return true;
        }

        if let (Some((px, py)), Some(clip)) = (pointer_phys, self.sidebar_nav_rect) {
            if rect_contains(clip, px, py) {
                if self.sidebar_max_scroll <= 0.0 {
                    return false;
                }
                let next = (self.sidebar_scroll + delta_phys).clamp(0.0, self.sidebar_max_scroll);
                if (next - self.sidebar_scroll).abs() < 1e-3 {
                    return false;
                }
                self.sidebar_scroll = next;
                if self.layout_valid {
                    self.sync_cached_scroll_offsets();
                }
                return true;
            }
        }

        if self.wifi_list_max_scroll > 0.0 {
            if let (Some((px, py)), Some(clip)) = (pointer_phys, self.wifi_list_visible_clip()) {
                if rect_contains(clip, px, py) {
                    let next =
                        (self.wifi_list_scroll + delta_phys).clamp(0.0, self.wifi_list_max_scroll);
                    if (next - self.wifi_list_scroll).abs() >= 1e-3 {
                        self.wifi_list_scroll = next;
                        if self.layout_valid {
                            self.sync_cached_scroll_offsets();
                        }
                        return true;
                    }
                }
            }
        }

        if self.max_scroll <= 0.0 {
            return false;
        }
        let next_target = (self.scroll_target + delta_phys).clamp(0.0, self.max_scroll);
        if (next_target - self.scroll_target).abs() < 1e-3
            && (next_target - self.scroll_offset).abs() < 1e-3
        {
            return false;
        }
        self.scroll_target = next_target;
        true
    }

    /// Advance the smooth scroll glide animation by `dt_secs`, returning `true` if `scroll_offset` changed.
    pub fn tick_scroll_animation(&mut self, dt_secs: f32) -> bool {
        if self.scrollbar_drag_grab_y.is_some() {
            return false;
        }
        let diff = self.scroll_target - self.scroll_offset;
        if diff.abs() < 0.5 {
            self.scroll_offset = self.scroll_target;
            let changed = diff.abs() > 1e-4;
            if changed && self.layout_valid {
                self.sync_cached_scroll_offsets();
            }
            return changed;
        }
        let dt = if dt_secs.is_finite() { dt_secs.clamp(0.001, 0.05) } else { 0.016 };
        let alpha = 1.0 - (-dt * 22.0).exp();
        self.scroll_offset = (self.scroll_offset + diff * alpha).clamp(0.0, self.max_scroll);
        if self.layout_valid {
            self.sync_cached_scroll_offsets();
        }
        true
    }

    /// Return `true` while a smooth scroll glide is still converging to `scroll_target`.
    pub fn is_scroll_animating(&self) -> bool {
        self.scrollbar_drag_grab_y.is_none()
            && (self.scroll_target - self.scroll_offset).abs() >= 0.5
    }

    fn scrollbar_geometry(&self) -> Option<(RectF, RectF, f32, f32)> {
        if self.max_scroll <= 0.0 || self.content_height <= 0.0 {
            return None;
        }
        let s = if self.last_scale.is_finite() { self.last_scale.max(0.5) } else { 1.0 };
        let track_pad = 6.0 * s;
        let track_h = (self.content_rect.height - 2.0 * track_pad).max(16.0 * s);
        let visible_frac = (self.content_rect.height / self.content_height).clamp(0.0, 1.0);
        let thumb_h = (track_h * visible_frac).clamp((24.0 * s).min(track_h), track_h);
        let scroll_frac = (self.scroll_offset / self.max_scroll).clamp(0.0, 1.0);
        let thumb_y = self.content_rect.y + track_pad + (track_h - thumb_h) * scroll_frac;
        let active = self.scrollbar_drag_grab_y.is_some()
            || matches!(self.hovered, Some(HoverTarget::Scrollbar));
        let thumb_w = if active { 7.0 * s } else { 4.0 * s };
        let thumb_x = self.content_rect.x + self.content_rect.width - thumb_w - 4.0 * s;
        let hit_w = 14.0 * s;
        let hit_rect = RectF {
            x: self.content_rect.x + self.content_rect.width - hit_w,
            y: self.content_rect.y,
            width: hit_w,
            height: self.content_rect.height,
        };
        let thumb_rect = RectF { x: thumb_x, y: thumb_y, width: thumb_w, height: thumb_h };
        Some((hit_rect, thumb_rect, track_pad, track_h))
    }

    fn wifi_list_scrollbar_geometry(&self) -> Option<(RectF, RectF, f32, f32)> {
        if self.wifi_list_max_scroll <= 0.0 || self.wifi_list_content_height <= 0.0 {
            return None;
        }
        let wr = self.wifi_list_rect?;
        let s = if self.last_scale.is_finite() { self.last_scale.max(0.5) } else { 1.0 };
        let pad = 4.0 * s;
        let track_h = (wr.height - 2.0 * pad).max(12.0 * s);
        let visible_frac = (wr.height / self.wifi_list_content_height).clamp(0.0, 1.0);
        let thumb_h = (track_h * visible_frac).clamp((20.0 * s).min(track_h), track_h);
        let frac = (self.wifi_list_scroll / self.wifi_list_max_scroll).clamp(0.0, 1.0);
        let thumb_y = wr.y + pad + (track_h - thumb_h) * frac;
        let active = self.wifi_list_drag_grab_y.is_some()
            || matches!(self.hovered, Some(HoverTarget::WifiListScrollbar));
        let thumb_w = if active { 6.5 * s } else { 4.0 * s };
        let thumb_x = wr.x + wr.width - thumb_w - 3.0 * s;
        let hit_w = 12.0 * s;
        let hit_rect = RectF {
            x: wr.x + wr.width - hit_w,
            y: wr.y,
            width: hit_w,
            height: wr.height,
        };
        let thumb_rect = RectF { x: thumb_x, y: thumb_y, width: thumb_w, height: thumb_h };
        Some((hit_rect, thumb_rect, pad, track_h))
    }

    fn modal_body_scrollbar_geometry(&self) -> Option<(RectF, RectF, f32, f32)> {
        if self.modal.is_none() || self.modal_max_scroll <= 0.0 {
            return None;
        }
        let clip = self.modal_body_rect?;
        let s = if self.last_scale.is_finite() { self.last_scale.max(0.5) } else { 1.0 };
        let pad = 4.0 * s;
        let track_h = (clip.height - 2.0 * pad).max(12.0 * s);
        let total_h = (clip.height + self.modal_max_scroll).max(1.0);
        let visible_frac = (clip.height / total_h).clamp(0.0, 1.0);
        let thumb_h = (track_h * visible_frac).clamp((20.0 * s).min(track_h), track_h);
        let frac = (self.modal_scroll / self.modal_max_scroll).clamp(0.0, 1.0);
        let thumb_y = clip.y + pad + (track_h - thumb_h) * frac;
        let active = self.modal_body_drag_grab_y.is_some()
            || matches!(self.hovered, Some(HoverTarget::ModalBodyScrollbar));
        let thumb_w = if active { 6.5 * s } else { 4.0 * s };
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

    fn dropdown_scrollbar_geometry(&self) -> Option<(RectF, RectF, f32, f32)> {
        if self.open_dropdown.is_none() || self.dropdown_max_scroll <= 0.0 {
            return None;
        }
        let clip = self.dropdown_list_rect?;
        let s = if self.last_scale.is_finite() { self.last_scale.max(0.5) } else { 1.0 };
        let pad = 4.0 * s;
        let track_h = (clip.height - 2.0 * pad).max(12.0 * s);
        let total_h = (clip.height + self.dropdown_max_scroll).max(1.0);
        let visible_frac = (clip.height / total_h).clamp(0.0, 1.0);
        let thumb_h = (track_h * visible_frac).clamp((20.0 * s).min(track_h), track_h);
        let frac = (self.dropdown_scroll / self.dropdown_max_scroll).clamp(0.0, 1.0);
        let thumb_y = clip.y + pad + (track_h - thumb_h) * frac;
        let active = self.dropdown_drag_grab_y.is_some()
            || matches!(self.hovered, Some(HoverTarget::DropdownScrollbar));
        let thumb_w = if active { 6.5 * s } else { 4.0 * s };
        let thumb_x = clip.x + clip.width - thumb_w - 2.0 * s;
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

    /// Begin dragging the modal body scrollbar, open dropdown scrollbar, inner Wi-Fi list
    /// scrollbar, or main content scrollbar if `(phys_x, phys_y)` hits its right-edge track strip.
    /// Clicking the thumb preserves the grab offset; clicking the track jumps the thumb there.
    pub fn begin_scrollbar_drag(&mut self, phys_x: f32, phys_y: f32) -> bool {
        if self.modal.is_some() {
            let Some((hit_rect, thumb_rect, _, _)) = self.modal_body_scrollbar_geometry() else {
                return false;
            };
            if !rect_contains(hit_rect, phys_x, phys_y) {
                return false;
            }
            if phys_y >= thumb_rect.y && phys_y <= thumb_rect.y + thumb_rect.height {
                self.modal_body_drag_grab_y = Some(phys_y - thumb_rect.y);
            } else {
                self.modal_body_drag_grab_y = Some(thumb_rect.height * 0.5);
                self.drag_scrollbar_to(phys_y);
            }
            return true;
        }
        if self.open_dropdown.is_some() {
            let Some((hit_rect, thumb_rect, _, _)) = self.dropdown_scrollbar_geometry() else {
                return false;
            };
            if !rect_contains(hit_rect, phys_x, phys_y) {
                return false;
            }
            if phys_y >= thumb_rect.y && phys_y <= thumb_rect.y + thumb_rect.height {
                self.dropdown_drag_grab_y = Some(phys_y - thumb_rect.y);
            } else {
                self.dropdown_drag_grab_y = Some(thumb_rect.height * 0.5);
                self.drag_scrollbar_to(phys_y);
            }
            return true;
        }
        if let (Some(clip), Some((hit_rect, thumb_rect, _, _))) =
            (self.wifi_list_visible_clip(), self.wifi_list_scrollbar_geometry())
        {
            if rect_contains(clip, phys_x, phys_y) && rect_contains(hit_rect, phys_x, phys_y) {
                if phys_y >= thumb_rect.y && phys_y <= thumb_rect.y + thumb_rect.height {
                    self.wifi_list_drag_grab_y = Some(phys_y - thumb_rect.y);
                } else {
                    self.wifi_list_drag_grab_y = Some(thumb_rect.height * 0.5);
                    self.drag_scrollbar_to(phys_y);
                }
                return true;
            }
        }
        let Some((hit_rect, thumb_rect, _, _)) = self.scrollbar_geometry() else {
            return false;
        };
        if !rect_contains(hit_rect, phys_x, phys_y) {
            return false;
        }
        self.scroll_target = self.scroll_offset;
        if phys_y >= thumb_rect.y && phys_y <= thumb_rect.y + thumb_rect.height {
            self.scrollbar_drag_grab_y = Some(phys_y - thumb_rect.y);
        } else {
            self.scrollbar_drag_grab_y = Some(thumb_rect.height * 0.5);
            self.drag_scrollbar_to(phys_y);
        }
        true
    }

    /// Update scroll position while dragging an active scrollbar thumb.
    pub fn drag_scrollbar_to(&mut self, phys_y: f32) -> bool {
        if let Some(grab_y) = self.modal_body_drag_grab_y {
            let Some((_, thumb_rect, pad, track_h)) = self.modal_body_scrollbar_geometry() else {
                return false;
            };
            let Some(clip) = self.modal_body_rect else {
                return false;
            };
            let travel = (track_h - thumb_rect.height).max(1.0);
            let track_top = clip.y + pad;
            let frac = ((phys_y - grab_y - track_top) / travel).clamp(0.0, 1.0);
            let next = frac * self.modal_max_scroll;
            let changed = (next - self.modal_scroll).abs() >= 1e-3;
            self.modal_scroll = next;
            if changed && self.layout_valid {
                self.sync_cached_scroll_offsets();
            }
            return changed;
        }
        if let Some(grab_y) = self.dropdown_drag_grab_y {
            let Some((_, thumb_rect, pad, track_h)) = self.dropdown_scrollbar_geometry() else {
                return false;
            };
            let Some(clip) = self.dropdown_list_rect else {
                return false;
            };
            let travel = (track_h - thumb_rect.height).max(1.0);
            let track_top = clip.y + pad;
            let frac = ((phys_y - grab_y - track_top) / travel).clamp(0.0, 1.0);
            let next = frac * self.dropdown_max_scroll;
            let changed = (next - self.dropdown_scroll).abs() >= 1e-3;
            self.dropdown_scroll = next;
            if changed && self.layout_valid {
                self.sync_cached_scroll_offsets();
            }
            return changed;
        }
        if let Some(grab_y) = self.wifi_list_drag_grab_y {
            let Some((_, thumb_rect, pad, track_h)) = self.wifi_list_scrollbar_geometry() else {
                return false;
            };
            let Some(wr) = self.wifi_list_rect else {
                return false;
            };
            let travel = (track_h - thumb_rect.height).max(1.0);
            let track_top = wr.y + pad;
            let frac = ((phys_y - grab_y - track_top) / travel).clamp(0.0, 1.0);
            let next = frac * self.wifi_list_max_scroll;
            let changed = (next - self.wifi_list_scroll).abs() >= 1e-3;
            self.wifi_list_scroll = next;
            if changed && self.layout_valid {
                self.sync_cached_scroll_offsets();
            }
            return changed;
        }
        let Some(grab_y) = self.scrollbar_drag_grab_y else {
            return false;
        };
        let Some((_, thumb_rect, track_pad, track_h)) = self.scrollbar_geometry() else {
            return false;
        };
        let travel = (track_h - thumb_rect.height).max(1.0);
        let track_top = self.content_rect.y + track_pad;
        let frac = ((phys_y - grab_y - track_top) / travel).clamp(0.0, 1.0);
        let next = frac * self.max_scroll;
        let changed = (next - self.scroll_offset).abs() >= 1e-3;
        self.scroll_offset = next;
        self.scroll_target = next;
        if changed && self.layout_valid {
            self.sync_cached_scroll_offsets();
        }
        changed
    }

    /// Finish an active scrollbar drag, returning `true` if a drag was active.
    pub fn end_scrollbar_drag(&mut self) -> bool {
        let outer = self.scrollbar_drag_grab_y.take().is_some();
        let inner = self.wifi_list_drag_grab_y.take().is_some();
        let modal = self.modal_body_drag_grab_y.take().is_some();
        let dropdown = self.dropdown_drag_grab_y.take().is_some();
        outer || inner || modal || dropdown
    }

    /// Return `true` while the user is actively dragging a scrollbar thumb.
    pub fn is_dragging_scrollbar(&self) -> bool {
        self.scrollbar_drag_grab_y.is_some()
            || self.wifi_list_drag_grab_y.is_some()
            || self.modal_body_drag_grab_y.is_some()
            || self.dropdown_drag_grab_y.is_some()
    }

    /// Update the hovered control from physical coordinates `(phys_x, phys_y)`,
    /// returning `true` if hover state changed.
    pub fn set_hovered(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next = self.hover_target_at(phys_x, phys_y);
        if self.hovered == next {
            return false;
        }
        self.hovered = next;
        self.layout_valid = false;
        true
    }

    /// Clear any active hover highlight, returning `true` if one was set.
    pub fn clear_hover(&mut self) -> bool {
        if self.hovered.is_none() {
            return false;
        }
        self.hovered = None;
        self.layout_valid = false;
        true
    }

    /// Hit-test interactive controls at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<SettingsAction> {
        if self.modal.is_some() {
            if let Some(clip) = self.modal_body_rect {
                if rect_contains(clip, phys_x, phys_y) {
                    if let Some(id) = self.modal_body_layout.hit_test(phys_x, phys_y) {
                        return self.modal_body_hits.get(&id).cloned();
                    }
                }
            }
            let id = self.modal_layout.hit_test(phys_x, phys_y)?;
            return self.modal_hits.get(&id).cloned();
        }
        if self.open_dropdown.is_some() {
            if let Some(clip) = self.dropdown_list_rect {
                if rect_contains(clip, phys_x, phys_y) {
                    if let Some(id) = self.dropdown_list_layout.hit_test(phys_x, phys_y) {
                        return self.dropdown_list_hits.get(&id).cloned();
                    }
                }
            }
            let id = self.dropdown_layout.hit_test(phys_x, phys_y)?;
            return self.dropdown_hits.get(&id).cloned();
        }
        if let Some(clip) = self.wifi_list_visible_clip() {
            if rect_contains(clip, phys_x, phys_y) {
                let id = self.wifi_list_layout.hit_test(phys_x, phys_y)?;
                return self.wifi_list_hits.get(&id).cloned();
            }
        }
        if rect_contains(self.content_rect, phys_x, phys_y) {
            let id = self.content_layout.hit_test(phys_x, phys_y)?;
            if let Some(slider) = SettingsSlider::from_hit_id(id) {
                return self.slider_value_for_x(slider, phys_x);
            }
            return self.content_hits.get(&id).cloned();
        }
        if let Some(clip) = self.sidebar_nav_rect {
            if rect_contains(clip, phys_x, phys_y) {
                if let Some(id) = self.sidebar_nav_layout.hit_test(phys_x, phys_y) {
                    return self.sidebar_nav_hits.get(&id).cloned();
                }
            }
        }
        let id = self.chrome_layout.hit_test(phys_x, phys_y)?;
        self.chrome_hits.get(&id).cloned()
    }

    /// Identify which slider track contains `(phys_x, phys_y)` inside the visible content pane
    /// and compute its corresponding value action.
    pub fn slider_at(&self, phys_x: f32, phys_y: f32) -> Option<(SettingsSlider, SettingsAction)> {
        if self.modal.is_some() || self.open_dropdown.is_some() {
            return None;
        }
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
        slider_value_from_ratio(slider, ratio, &self.ddc_connectors)
    }

    /// Compute the split chrome + scrollable content layouts for `(phys_w, phys_h)` at `scale`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        text: &mut TextEngine,
        config: &ShellConfig,
        compositor: &CompositorUiData,
        dbus: &DbusSnapshot,
        audio: &AudioState,
        about: &SystemAboutInfo,
        desktop: &DesktopUiData,
        status: &SettingsStatus,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        for _attempt in 0..4 {
            let gen_before = text.atlas().generation();
            self.chrome_hits.clear();
            self.content_hits.clear();
            self.slider_rects.clear();
            self.sidebar_nav_rect = None;
            self.sidebar_nav_layout = LayoutOutput::default();
            self.sidebar_nav_hits.clear();
            self.sidebar_max_scroll = 0.0;
            self.modal_hits.clear();
            self.modal_input_rects.clear();
            self.modal_layout = LayoutOutput::default();
            self.modal_body_rect = None;
            self.modal_body_layout = LayoutOutput::default();
            self.modal_body_hits.clear();
            self.modal_max_scroll = 0.0;
            self.dropdown_layout = LayoutOutput::default();
            self.dropdown_hits.clear();
            self.dropdown_list_rect = None;
            self.dropdown_list_layout = LayoutOutput::default();
            self.dropdown_list_hits.clear();
            self.dropdown_max_scroll = 0.0;
            self.content_icon_slots.clear();
            self.dropdown_icon_slots.clear();
            self.autostart_info_rect = None;
            self.tooltip_layout = LayoutOutput::default();
            self.wifi_list_rect = None;
            self.wifi_list_max_scroll = 0.0;
            self.wifi_list_content_height = 0.0;
            self.wifi_list_layout = LayoutOutput::default();
            self.wifi_list_hits.clear();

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
            let chrome_root = chrome::build_chrome_tree(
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
            if let Some(pos) = self
                .chrome_layout
                .hit_rects
                .iter()
                .position(|hr| hr.id == HIT_SIDEBAR_NAV_SLOT)
            {
                let slot = self.chrome_layout.hit_rects.remove(pos).rect;
                let nav_tree = chrome::build_sidebar_nav_tree(
                    &config.theme,
                    self.active_page,
                    self.hovered.as_ref(),
                    sidebar_w,
                    s,
                    border_w,
                    &mut self.sidebar_nav_hits,
                );
                let mut nav_layout = compute_layout(
                    &nav_tree,
                    slot.width.max(1.0),
                    CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s,
                    text,
                );
                let natural_h = measure_layout_bottom(&nav_layout) + 8.0 * s;
                self.sidebar_max_scroll = (natural_h - slot.height).max(0.0);
                self.sidebar_scroll = self.sidebar_scroll.clamp(0.0, self.sidebar_max_scroll);
                offset_layout(&mut nav_layout, slot.x, slot.y - self.sidebar_scroll);
                self.sidebar_nav_rect = Some(slot);
                self.sidebar_nav_layout = nav_layout;
            }

            let pad = CONTENT_PADDING_LOGICAL * s;
            let mut pending_wifi_layout: Option<(LayoutOutput, f32)> = None;
            let wifi_list_height_px = if self.active_page == SettingsPage::Wifi
                && dbus.wifi.available
                && dbus.wifi.enabled
                && !dbus.wifi.hardware_blocked
                && !dbus.wifi.access_points.is_empty()
            {
                let inner_w = ((content_rect.width - 2.0 * pad).min(700.0 * s) - 2.0 * border_w)
                    .max(64.0 * s);
                let mut next_wifi_hit = FIRST_WIFI_LIST_HIT_ID;
                let wifi_list_node = wifi::build_wifi_ap_list_node(
                    &config.theme,
                    &dbus.wifi,
                    self.hovered.as_ref(),
                    self.spinner_frame,
                    s,
                    border_w,
                    &mut next_wifi_hit,
                    &mut self.wifi_list_hits,
                );
                let layout = compute_layout(
                    &wifi_list_node,
                    inner_w,
                    CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s,
                    text,
                );
                let natural_h = (measure_layout_bottom(&layout) + 11.0 * s).max(1.0);
                let slot_h = natural_h.min(WIFI_LIST_MAX_HEIGHT_LOGICAL * s);
                pending_wifi_layout = Some((layout, natural_h));
                Some(slot_h)
            } else {
                None
            };

            let mut dropdown_registry: DropdownRegistry = HashMap::new();
            let content_children = pages::build_page_content_with_options(
                self.active_page,
                config,
                compositor,
                dbus,
                &self.ddc,
                audio,
                about,
                desktop,
                self.hovered.as_ref(),
                s,
                border_w,
                wifi_list_height_px,
                self.spinner_frame,
                self.confirming_remove_printer.as_deref(),
                self.confirm_remove_vpn.as_deref(),
                self.tailscale_peers_expanded,
                &self.selected_enroll_finger,
                self.selected_firewall_zone.as_deref(),
                self.open_dropdown,
                &mut dropdown_registry,
                &mut self.content_hits,
            );
            let content_column = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    max_size: Size {
                        width: LengthPercentageAuto::length(700.0 * s),
                        height: LengthPercentageAuto::auto(),
                    },
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(14.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(content_children),
            };
            let content_root = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    align_items: AlignItems::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::length(content_rect.width),
                        height: Dimension::auto(),
                    },
                    padding: uniform_padding(pad),
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![content_column]),
            };

            let mut content_layout = compute_layout(
                &content_root,
                content_rect.width,
                CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s,
                text,
            );

            let max_bottom = measure_layout_bottom(&content_layout);
            let content_h = (max_bottom + pad).max(content_rect.height);
            self.last_scale = s;
            self.content_height = content_h;
            self.max_scroll = (content_h - content_rect.height).max(0.0);
            self.scroll_offset = self.scroll_offset.clamp(0.0, self.max_scroll);
            self.scroll_target = self.scroll_target.clamp(0.0, self.max_scroll);
            if self.max_scroll <= 0.0 {
                self.scrollbar_drag_grab_y = None;
            }

            offset_layout(&mut content_layout, content_rect.x, content_rect.y - self.scroll_offset);
            if let Some((mut wifi_layout, natural_h)) = pending_wifi_layout {
                if let Some(pos) = content_layout
                    .hit_rects
                    .iter()
                    .position(|hr| hr.id == HIT_WIFI_LIST_SLOT)
                {
                    let slot_rect = content_layout.hit_rects.remove(pos).rect;
                    self.wifi_list_rect = Some(slot_rect);
                    self.wifi_list_content_height = natural_h;
                    self.wifi_list_max_scroll = (natural_h - slot_rect.height).max(0.0);
                    self.wifi_list_scroll =
                        self.wifi_list_scroll.clamp(0.0, self.wifi_list_max_scroll);
                    offset_layout(
                        &mut wifi_layout,
                        slot_rect.x,
                        slot_rect.y - self.wifi_list_scroll,
                    );
                    self.wifi_list_layout = wifi_layout;
                }
            }
            if self.active_page == SettingsPage::StartupApps {
                let eligible: Vec<&AutostartEntry> = desktop
                    .autostart_entries
                    .iter()
                    .filter(|entry| entry.matches_desktop && entry.try_exec_ok)
                    .collect();
                let mut extracted = Vec::new();
                content_layout.hit_rects.retain(|hr| {
                    if hr.id == HIT_AUTOSTART_INFO {
                        self.autostart_info_rect = Some(hr.rect);
                        return false;
                    }
                    if hr.id.0 >= FIRST_CONTENT_ICON_HIT_ID && hr.id.0 < FIRST_DROPDOWN_ICON_HIT_ID
                    {
                        let idx = (hr.id.0 - FIRST_CONTENT_ICON_HIT_ID) as usize;
                        if let Some(entry) = eligible.get(idx) {
                            let resolved_icon = entry.icon.clone().or_else(|| {
                                let stem = entry.filename.trim_end_matches(".desktop");
                                desktop
                                    .installed_apps
                                    .iter()
                                    .find(|app| {
                                        app.id.eq_ignore_ascii_case(stem)
                                            || app.name.eq_ignore_ascii_case(&entry.name)
                                    })
                                    .and_then(|app| app.icon.clone())
                            });
                            extracted.push((hr.rect, resolved_icon, entry.name.clone()));
                        }
                        return false;
                    }
                    true
                });
                self.content_icon_slots = extracted;
            }
            for hr in &content_layout.hit_rects {
                if let Some(slider) = SettingsSlider::from_hit_id(hr.id) {
                    self.slider_rects.push((slider, hr.rect));
                }
            }
            self.content_layout = content_layout;

            if self.modal.is_none() {
                if let Some(open_id) = self.open_dropdown {
                    let trigger_rect = self.content_layout.hit_rects.iter().find_map(|hr| {
                        matches!(
                            self.content_hits.get(&hr.id),
                            Some(SettingsAction::ToggleDropdown(id)) if *id == open_id
                        )
                        .then_some(hr.rect)
                    });
                    let options = dropdown_registry.remove(&open_id);
                    match (trigger_rect, options) {
                        (Some(trigger_rect), Some(options)) if !options.is_empty() => {
                            let menu_w = trigger_rect
                                .width
                                .max(220.0 * s)
                                .min(360.0 * s)
                                .min((w - 24.0 * s).max(160.0 * s));
                            let menu_x = (trigger_rect.x + trigger_rect.width - menu_w)
                                .clamp(12.0 * s, (w - menu_w - 12.0 * s).max(12.0 * s));
                            let desired_h = (options
                                .iter()
                                .map(|o| if o.subtitle.is_some() { 44.0 * s } else { 34.0 * s })
                                .sum::<f32>()
                                + 12.0 * s
                                + 2.0 * border_w)
                                .min(280.0 * s);
                            let avail_below =
                                (h - (trigger_rect.y + trigger_rect.height + 6.0 * s) - 12.0 * s)
                                    .max(0.0);
                            let avail_above = (trigger_rect.y - 6.0 * s - 12.0 * s).max(0.0);
                            let place_below = avail_below >= desired_h.min(160.0 * s)
                                || avail_below >= avail_above;
                            let (menu_y, menu_h) = if place_below {
                                let mh = desired_h.min(avail_below).max(44.0 * s);
                                let my = (trigger_rect.y + trigger_rect.height + 6.0 * s)
                                    .min((h - mh - 12.0 * s).max(12.0 * s));
                                (my, mh)
                            } else {
                                let mh = desired_h.min(avail_above).max(44.0 * s);
                                let my = (trigger_rect.y - 6.0 * s - mh).max(12.0 * s);
                                (my, mh)
                            };

                            let dropdown_root = widgets::build_dropdown_popover_shell(
                                &config.theme,
                                menu_x,
                                menu_y,
                                menu_w,
                                menu_h,
                                w,
                                h,
                                s,
                                border_w,
                                &mut self.dropdown_hits,
                            );
                            self.dropdown_layout = compute_layout(&dropdown_root, w, h, text);
                            if let Some(pos) = self
                                .dropdown_layout
                                .hit_rects
                                .iter()
                                .position(|hr| hr.id == HIT_DROPDOWN_LIST_SLOT)
                            {
                                let list_rect = self.dropdown_layout.hit_rects.remove(pos).rect;
                                let list_node = widgets::build_dropdown_option_rows(
                                    &config.theme,
                                    &options,
                                    list_rect.width.max(1.0),
                                    self.hovered.as_ref(),
                                    s,
                                    border_w,
                                    &mut self.dropdown_list_hits,
                                );
                                let mut list_layout = compute_layout(
                                    &list_node,
                                    list_rect.width.max(1.0),
                                    CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s,
                                    text,
                                );
                                let natural_h = measure_layout_bottom(&list_layout);
                                self.dropdown_max_scroll = (natural_h - list_rect.height).max(0.0);
                                self.dropdown_scroll =
                                    self.dropdown_scroll.clamp(0.0, self.dropdown_max_scroll);
                                offset_layout(
                                    &mut list_layout,
                                    list_rect.x,
                                    list_rect.y - self.dropdown_scroll,
                                );
                                let mut dd_icons = Vec::new();
                                list_layout.hit_rects.retain(|hr| {
                                    if hr.id.0 >= FIRST_DROPDOWN_ICON_HIT_ID {
                                        let idx = (hr.id.0 - FIRST_DROPDOWN_ICON_HIT_ID) as usize;
                                        if let Some(opt) = options.get(idx) {
                                            if let SettingsAction::AddAutostartFromApp {
                                                icon,
                                                name,
                                                ..
                                            } = &opt.action
                                            {
                                                dd_icons.push((
                                                    hr.rect,
                                                    icon.clone(),
                                                    name.clone(),
                                                ));
                                            }
                                        }
                                        return false;
                                    }
                                    true
                                });
                                self.dropdown_icon_slots = dd_icons;
                                self.dropdown_list_rect = Some(list_rect);
                                self.dropdown_list_layout = list_layout;
                            }
                        }
                        _ => {
                            self.open_dropdown = None;
                            self.dropdown_scroll = 0.0;
                        }
                    }
                }
            }

            if let Some(modal) = &self.modal {
                let (modal_root, pending_modal_body): (UiNode, Option<UiNode>) = match modal {
                    SettingsModal::WifiPassword { ssid, input, show_password, error } => (
                        widgets::build_wifi_password_modal(
                            &config.theme,
                            ssid,
                            input,
                            *show_password,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                    SettingsModal::BluetoothPairing { prompt, input, error } => (
                        widgets::build_bluetooth_pairing_modal(
                            &config.theme,
                            prompt,
                            input,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                    SettingsModal::ShortcutCapture { old_combo, action_label, captured, error } => {
                        (
                            widgets::build_shortcut_capture_modal(
                                &config.theme,
                                old_combo,
                                action_label,
                                captured.as_deref(),
                                error.as_deref(),
                                self.hovered.as_ref(),
                                w,
                                h,
                                s,
                                border_w,
                                &mut self.modal_hits,
                            ),
                            None,
                        )
                    }
                    SettingsModal::AddPrinter {
                        uri,
                        name,
                        location,
                        ppd_search,
                        selected_ppd,
                        focused,
                        error,
                        ..
                    } => {
                        let (shell, body) = printers::build_add_printer_modal(
                            &config.theme,
                            &dbus.printers,
                            uri,
                            name,
                            location,
                            ppd_search,
                            selected_ppd.as_deref(),
                            *focused,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            self.spinner_frame,
                            &mut self.modal_hits,
                            &mut self.modal_body_hits,
                        );
                        (shell, Some(body))
                    }
                    SettingsModal::PrinterOptions { printer_name, pending, error } => {
                        let (shell, body) = printers::build_printer_options_modal(
                            &config.theme,
                            printer_name,
                            pending,
                            error.as_deref(),
                            &dbus.printers,
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            self.spinner_frame,
                            &mut self.modal_hits,
                            &mut self.modal_body_hits,
                        );
                        (shell, Some(body))
                    }
                    SettingsModal::PrinterDetails {
                        printer_name,
                        info,
                        location,
                        device_uri,
                        shared,
                        ppd_search,
                        selected_ppd,
                        focused,
                        error,
                    } => {
                        let (shell, body) = printers::build_printer_details_modal(
                            &config.theme,
                            &dbus.printers,
                            printer_name,
                            info,
                            location,
                            device_uri,
                            *shared,
                            ppd_search,
                            selected_ppd.as_deref(),
                            *focused,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            self.spinner_frame,
                            &mut self.modal_hits,
                            &mut self.modal_body_hits,
                        );
                        (shell, Some(body))
                    }
                    SettingsModal::AddNotificationApp { input, error } => (
                        widgets::build_add_notification_app_modal(
                            &config.theme,
                            input,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                    SettingsModal::SetNotificationSoundFile { input, error } => (
                        widgets::build_notification_sound_file_modal(
                            &config.theme,
                            input,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                    SettingsModal::ImportVpn { input, kind, error } => (
                        widgets::build_import_vpn_modal(
                            &config.theme,
                            input,
                            *kind,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                    SettingsModal::AddAutostart { name, command, active_field, error } => (
                        autostart::build_add_autostart_modal(
                            &config.theme,
                            name,
                            command,
                            *active_field,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                    SettingsModal::AddFirewallPort { zone, port, protocol, error } => (
                        firewall::build_add_firewall_port_modal(
                            zone,
                            port,
                            *protocol,
                            error.as_deref(),
                            w,
                            h,
                            &config.theme,
                            self.hovered.as_ref(),
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                    SettingsModal::WeatherLocation { query, results, searching, error } => (
                        datetime::build_weather_location_modal(
                            &config.theme,
                            query,
                            results,
                            *searching,
                            error.as_deref(),
                            self.hovered.as_ref(),
                            w,
                            h,
                            s,
                            border_w,
                            &mut self.modal_hits,
                        ),
                        None,
                    ),
                };
                self.modal_layout = compute_layout(&modal_root, w, h, text);
                self.modal_layout.hit_rects.retain(|hr| {
                    if hr.id == HIT_MODAL_TEXT_INPUT {
                        self.modal_input_rects.push(hr.rect);
                        false
                    } else {
                        true
                    }
                });
                if let Some(pos) = self
                    .modal_layout
                    .hit_rects
                    .iter()
                    .position(|hr| hr.id == HIT_MODAL_BODY_SLOT)
                {
                    let slot = self.modal_layout.hit_rects.remove(pos).rect;
                    if let Some(body_node) = pending_modal_body {
                        let mut body_layout = compute_layout(
                            &body_node,
                            slot.width.max(1.0),
                            CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s,
                            text,
                        );
                        let natural_h = measure_layout_bottom(&body_layout) + 8.0 * s;
                        self.modal_max_scroll = (natural_h - slot.height).max(0.0);
                        self.modal_scroll = self.modal_scroll.clamp(0.0, self.modal_max_scroll);
                        offset_layout(&mut body_layout, slot.x, slot.y - self.modal_scroll);
                        self.modal_body_rect = Some(slot);
                        self.modal_body_layout = body_layout;
                    }
                }
            }

            if self.modal.is_none()
                && self.open_dropdown.is_none()
                && matches!(self.hovered, Some(HoverTarget::AutostartInfo))
            {
                if let Some(anchor) = self.autostart_info_rect {
                    let tip_w = (330.0 * s).min((w - 24.0 * s).max(160.0 * s));
                    let tip_node = build_autostart_info_tooltip(&config.theme, tip_w, s, border_w);
                    let mut tip_layout = compute_layout(
                        &tip_node,
                        tip_w,
                        CONTENT_UNBOUNDED_HEIGHT_LOGICAL * s,
                        text,
                    );
                    let tip_h = measure_layout_bottom(&tip_layout);
                    let tip_x =
                        (anchor.x - 12.0 * s).clamp(12.0 * s, (w - tip_w - 12.0 * s).max(12.0 * s));
                    let below_y = anchor.y + anchor.height + 6.0 * s;
                    let tip_y = if below_y + tip_h + 12.0 * s <= h {
                        below_y
                    } else {
                        (anchor.y - tip_h - 6.0 * s).max(12.0 * s)
                    };
                    offset_layout(&mut tip_layout, tip_x, tip_y);
                    self.tooltip_layout = tip_layout;
                }
            }

            for (rect, _, app_name) in self
                .content_icon_slots
                .iter()
                .chain(self.dropdown_icon_slots.iter())
            {
                let initial: String = app_name
                    .trim()
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_else(|| "?".to_string());
                let font_px = (rect.height * 0.48).max(10.0 * s);
                let _ = text.shape_line(&initial, widgets::UI_FONT_FAMILY, font_px, true, None);
            }
            if text.atlas().generation() == gen_before {
                break;
            }
        }

        self.layout_valid = true;
        self.laid_out_size = (phys_w, phys_h, scale.to_bits());
        self.laid_out_atlas_gen = text.atlas().generation();
        self.laid_out_scroll_offset = self.scroll_offset;
        self.laid_out_wifi_scroll = self.wifi_list_scroll;
        self.laid_out_sidebar_scroll = self.sidebar_scroll;
        self.laid_out_modal_scroll = self.modal_scroll;
        self.laid_out_dropdown_scroll = self.dropdown_scroll;
    }

    fn sync_cached_scroll_offsets(&mut self) {
        let dy_outer = -(self.scroll_offset - self.laid_out_scroll_offset);
        if dy_outer.abs() > 1e-4 {
            offset_layout(&mut self.content_layout, 0.0, dy_outer);
            for (_, r) in &mut self.slider_rects {
                r.y += dy_outer;
            }
            for (r, _, _) in &mut self.content_icon_slots {
                r.y += dy_outer;
            }
            if let Some(ir) = &mut self.autostart_info_rect {
                ir.y += dy_outer;
            }
            if let Some(wr) = &mut self.wifi_list_rect {
                wr.y += dy_outer;
            }
            offset_layout(&mut self.wifi_list_layout, 0.0, dy_outer);
            self.laid_out_scroll_offset = self.scroll_offset;
        }
        let dy_wifi = -(self.wifi_list_scroll - self.laid_out_wifi_scroll);
        if dy_wifi.abs() > 1e-4 {
            offset_layout(&mut self.wifi_list_layout, 0.0, dy_wifi);
            self.laid_out_wifi_scroll = self.wifi_list_scroll;
        }
        let dy_sidebar = -(self.sidebar_scroll - self.laid_out_sidebar_scroll);
        if dy_sidebar.abs() > 1e-4 {
            offset_layout(&mut self.sidebar_nav_layout, 0.0, dy_sidebar);
            self.laid_out_sidebar_scroll = self.sidebar_scroll;
        }
        let dy_modal = -(self.modal_scroll - self.laid_out_modal_scroll);
        if dy_modal.abs() > 1e-4 {
            offset_layout(&mut self.modal_body_layout, 0.0, dy_modal);
            self.laid_out_modal_scroll = self.modal_scroll;
        }
        if self.open_dropdown.is_some() {
            let dy_dropdown = -(self.dropdown_scroll - self.laid_out_dropdown_scroll);
            if dy_dropdown.abs() > 1e-4 {
                offset_layout(&mut self.dropdown_list_layout, 0.0, dy_dropdown);
                for (r, _, _) in &mut self.dropdown_icon_slots {
                    r.y += dy_dropdown;
                }
                self.laid_out_dropdown_scroll = self.dropdown_scroll;
            }
        }
    }

    /// Recompute layout and paint chrome, clipped scrollable content, and scrollbar thumb.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
        compositor: &CompositorUiData,
        dbus: &DbusSnapshot,
        audio: &AudioState,
        about: &SystemAboutInfo,
        desktop: &DesktopUiData,
        status: &SettingsStatus,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        self.layout(
            text, config, compositor, dbus, audio, about, desktop, status, phys_w, phys_h, scale,
        );
        self.paint_laid_out(renderer, text, config);
    }

    /// Paint using the cached layout if valid for `(phys_w, phys_h, scale)` and the current
    /// glyph atlas generation, shifting `content_layout`, `slider_rects`, `wifi_list_rect`,
    /// and `wifi_list_layout` in place to match `scroll_offset` and `wifi_list_scroll`.
    /// Returns `true` if painted from cache, or `false` if the caller must run full `paint(...)`.
    pub fn paint_scroll_only(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) -> bool {
        if !self.layout_valid
            || self.laid_out_size != (phys_w, phys_h, scale.to_bits())
            || self.laid_out_atlas_gen != text.atlas().generation()
        {
            return false;
        }
        self.sync_cached_scroll_offsets();
        self.paint_laid_out(renderer, text, config);
        true
    }

    fn paint_laid_out(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        config: &ShellConfig,
    ) {
        let s = if self.last_scale.is_finite() { self.last_scale.max(0.5) } else { 1.0 };
        self.chrome_layout.paint(renderer, text);

        if let Some(clip) = self.sidebar_nav_rect {
            renderer.set_clip(Some(clip));
            self.sidebar_nav_layout.paint(renderer, text);
            renderer.set_clip(None);
        }

        renderer.set_clip(Some(self.content_rect));
        self.content_layout.paint(renderer, text);
        paint_app_icon_slots(
            renderer,
            text,
            &mut self.icon_cache,
            &self.content_icon_slots,
            self.content_rect,
            &config.theme,
            s,
        );
        renderer.set_clip(None);

        if let Some(clip) = self.wifi_list_visible_clip() {
            renderer.set_clip(Some(clip));
            self.wifi_list_layout.paint(renderer, text);
            if let Some((_, thumb_rect, _, _)) = self.wifi_list_scrollbar_geometry() {
                let thumb_color = if self.wifi_list_drag_grab_y.is_some() {
                    fade_rgba(config.theme.highlight, 0.85)
                } else if matches!(self.hovered, Some(HoverTarget::WifiListScrollbar)) {
                    fade_rgba(config.theme.secondary_text, 0.78)
                } else {
                    fade_rgba(config.theme.muted, 0.55)
                };
                renderer.draw_rounded_rect(
                    thumb_rect,
                    rounded_style(thumb_color, thumb_rect.width * 0.5, 0.0, Rgba::new(0, 0, 0, 0)),
                );
            }
            renderer.set_clip(None);
        }

        if let Some((_, thumb_rect, _, _)) = self.scrollbar_geometry() {
            let thumb_color = if self.scrollbar_drag_grab_y.is_some() {
                fade_rgba(config.theme.highlight, 0.85)
            } else if matches!(self.hovered, Some(HoverTarget::Scrollbar)) {
                fade_rgba(config.theme.secondary_text, 0.78)
            } else {
                fade_rgba(config.theme.muted, 0.55)
            };
            renderer.draw_rounded_rect(
                thumb_rect,
                rounded_style(thumb_color, thumb_rect.width * 0.5, 0.0, Rgba::new(0, 0, 0, 0)),
            );
        }

        if self.modal.is_some() {
            self.modal_layout.paint(renderer, text);
            if let Some(clip) = self.modal_body_rect {
                renderer.set_clip(Some(clip));
                self.modal_body_layout.paint(renderer, text);
                if let Some((_, thumb_rect, _, _)) = self.modal_body_scrollbar_geometry() {
                    let thumb_color = if self.modal_body_drag_grab_y.is_some() {
                        fade_rgba(config.theme.highlight, 0.85)
                    } else if matches!(self.hovered, Some(HoverTarget::ModalBodyScrollbar)) {
                        fade_rgba(config.theme.secondary_text, 0.78)
                    } else {
                        fade_rgba(config.theme.muted, 0.55)
                    };
                    renderer.draw_rounded_rect(
                        thumb_rect,
                        rounded_style(
                            thumb_color,
                            thumb_rect.width * 0.5,
                            0.0,
                            Rgba::new(0, 0, 0, 0),
                        ),
                    );
                }
                renderer.set_clip(None);
            }
        } else if self.open_dropdown.is_some() {
            self.dropdown_layout.paint(renderer, text);
            if let Some(clip) = self.dropdown_list_rect {
                renderer.set_clip(Some(clip));
                self.dropdown_list_layout.paint(renderer, text);
                paint_app_icon_slots(
                    renderer,
                    text,
                    &mut self.icon_cache,
                    &self.dropdown_icon_slots,
                    clip,
                    &config.theme,
                    s,
                );
                if let Some((_, thumb_rect, _, _)) = self.dropdown_scrollbar_geometry() {
                    let thumb_color = if self.dropdown_drag_grab_y.is_some() {
                        fade_rgba(config.theme.highlight, 0.85)
                    } else if matches!(self.hovered, Some(HoverTarget::DropdownScrollbar)) {
                        fade_rgba(config.theme.secondary_text, 0.78)
                    } else {
                        fade_rgba(config.theme.muted, 0.55)
                    };
                    renderer.draw_rounded_rect(
                        thumb_rect,
                        rounded_style(
                            thumb_color,
                            thumb_rect.width * 0.5,
                            0.0,
                            Rgba::new(0, 0, 0, 0),
                        ),
                    );
                }
                renderer.set_clip(None);
            }
        } else if !self.tooltip_layout.draw_ops.is_empty() {
            self.tooltip_layout.paint(renderer, text);
        }
    }

    /// Return `true` when `(phys_x, phys_y)` lies inside an open modal's text input box.
    pub fn is_over_text_input(&self, phys_x: f32, phys_y: f32) -> bool {
        if self.modal.is_none() {
            return false;
        }
        if self
            .modal_input_rects
            .iter()
            .any(|r| rect_contains(*r, phys_x, phys_y))
        {
            return true;
        }
        matches!(
            self.hover_target_at(phys_x, phys_y),
            Some(HoverTarget::Action(
                SettingsAction::FocusAddAutostartField(_)
                    | SettingsAction::FocusAddPrinterField(_)
                    | SettingsAction::FocusPrinterDetailsField(_)
            ))
        )
    }

    /// Return `true` when `(phys_x, phys_y)` lies over an interactive control (excluding backdrops).
    pub fn is_over_interactive(&self, phys_x: f32, phys_y: f32) -> bool {
        self.hover_target_at(phys_x, phys_y).is_some()
    }

    fn hover_target_at(&self, phys_x: f32, phys_y: f32) -> Option<HoverTarget> {
        if self.modal.is_some() {
            if let Some(clip) = self.modal_body_rect {
                if rect_contains(clip, phys_x, phys_y) {
                    if let Some((hit_rect, _, _, _)) = self.modal_body_scrollbar_geometry() {
                        if rect_contains(hit_rect, phys_x, phys_y) {
                            return Some(HoverTarget::ModalBodyScrollbar);
                        }
                    }
                    if let Some(id) = self.modal_body_layout.hit_test(phys_x, phys_y) {
                        return self
                            .modal_body_hits
                            .get(&id)
                            .cloned()
                            .map(HoverTarget::Action);
                    }
                }
            }
            let id = self.modal_layout.hit_test(phys_x, phys_y)?;
            if id == HIT_MODAL_BACKDROP || id == HIT_MODAL_CARD {
                return None;
            }
            return self.modal_hits.get(&id).cloned().map(HoverTarget::Action);
        }
        if self.open_dropdown.is_some() {
            if let Some(clip) = self.dropdown_list_rect {
                if rect_contains(clip, phys_x, phys_y) {
                    if let Some((hit_rect, _, _, _)) = self.dropdown_scrollbar_geometry() {
                        if rect_contains(hit_rect, phys_x, phys_y) {
                            return Some(HoverTarget::DropdownScrollbar);
                        }
                    }
                    if let Some(id) = self.dropdown_list_layout.hit_test(phys_x, phys_y) {
                        return self
                            .dropdown_list_hits
                            .get(&id)
                            .cloned()
                            .map(HoverTarget::Action);
                    }
                }
            }
            return None;
        }
        if let Some((hit_rect, _, _, _)) = self.scrollbar_geometry() {
            if rect_contains(hit_rect, phys_x, phys_y) {
                return Some(HoverTarget::Scrollbar);
            }
        }
        if self.active_page == SettingsPage::StartupApps {
            if let Some(info_rect) = self.autostart_info_rect {
                if rect_contains(self.content_rect, phys_x, phys_y)
                    && rect_contains(info_rect, phys_x, phys_y)
                {
                    return Some(HoverTarget::AutostartInfo);
                }
            }
        }
        if let Some(clip) = self.wifi_list_visible_clip() {
            if rect_contains(clip, phys_x, phys_y) {
                if let Some((hit_rect, _, _, _)) = self.wifi_list_scrollbar_geometry() {
                    if rect_contains(hit_rect, phys_x, phys_y) {
                        return Some(HoverTarget::WifiListScrollbar);
                    }
                }
                let id = self.wifi_list_layout.hit_test(phys_x, phys_y)?;
                return self
                    .wifi_list_hits
                    .get(&id)
                    .cloned()
                    .map(HoverTarget::Action);
            }
        }
        if rect_contains(self.content_rect, phys_x, phys_y) {
            let id = self.content_layout.hit_test(phys_x, phys_y)?;
            if let Some(slider) = SettingsSlider::from_hit_id(id) {
                return Some(HoverTarget::Slider(slider));
            }
            return self.content_hits.get(&id).cloned().map(HoverTarget::Action);
        }
        if let Some(clip) = self.sidebar_nav_rect {
            if rect_contains(clip, phys_x, phys_y) {
                if let Some(id) = self.sidebar_nav_layout.hit_test(phys_x, phys_y) {
                    return self
                        .sidebar_nav_hits
                        .get(&id)
                        .cloned()
                        .map(HoverTarget::Action);
                }
            }
        }
        let id = self.chrome_layout.hit_test(phys_x, phys_y)?;
        let action = self.chrome_hits.get(&id)?;
        if matches!(action, SettingsAction::DragWindow) {
            return None;
        }
        Some(HoverTarget::Action(action.clone()))
    }
}

/// Format a captured `(keysym, modifiers)` pair into a canonical `tema` shortcut string
/// (`Super+Ctrl+Alt+Shift+<Key>`), returning `None` for bare modifier keys or `KEY_NoSymbol`.
pub fn format_captured_shortcut(keysym: u32, modifiers: KeyModifiers) -> Option<String> {
    use xkbcommon::xkb::{self, keysyms};

    if matches!(
        keysym,
        keysyms::KEY_NoSymbol
            | keysyms::KEY_Shift_L
            | keysyms::KEY_Shift_R
            | keysyms::KEY_Control_L
            | keysyms::KEY_Control_R
            | keysyms::KEY_Alt_L
            | keysyms::KEY_Alt_R
            | keysyms::KEY_Super_L
            | keysyms::KEY_Super_R
            | keysyms::KEY_Meta_L
            | keysyms::KEY_Meta_R
            | keysyms::KEY_ISO_Level3_Shift
            | keysyms::KEY_Caps_Lock
    ) {
        return None;
    }

    let normalized_keysym =
        if keysym == keysyms::KEY_ISO_Left_Tab { keysyms::KEY_Tab } else { keysym };
    let key_name = xkb::keysym_get_name(xkb::Keysym::new(normalized_keysym));
    if key_name.is_empty() || key_name == "NoSymbol" {
        return None;
    }

    let mut parts = Vec::with_capacity(5);
    if modifiers.logo {
        parts.push("Super".to_string());
    }
    if modifiers.ctrl {
        parts.push("Ctrl".to_string());
    }
    if modifiers.alt {
        parts.push("Alt".to_string());
    }
    if modifiers.shift {
        parts.push("Shift".to_string());
    }
    parts.push(key_name);
    Some(parts.join("+"))
}

fn slider_value_from_ratio(
    slider: SettingsSlider,
    ratio: f32,
    ddc_connectors: &[String],
) -> Option<SettingsAction> {
    let r = if ratio.is_finite() { ratio.clamp(0.0, 1.0) } else { 0.0 };
    let action = match slider {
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
        SettingsSlider::OutputVolume => {
            let val = (r * 150.0).round() as u8;
            SettingsAction::SetOutputVolume(val.min(150))
        }
        SettingsSlider::InputVolume => {
            let val = (r * 150.0).round() as u8;
            SettingsAction::SetInputVolume(val.min(150))
        }
        SettingsSlider::TouchpadAccelSpeed => {
            SettingsAction::SetTouchpadAccelSpeed(accel_speed_from_ratio(r))
        }
        SettingsSlider::MouseAccelSpeed => {
            SettingsAction::SetMouseAccelSpeed(accel_speed_from_ratio(r))
        }
        SettingsSlider::Brightness => {
            let val = (5.0 + r * 95.0).round() as u8;
            SettingsAction::SetBrightnessPct(val.clamp(5, 100))
        }
        SettingsSlider::DdcBrightness(idx) => {
            let connector = ddc_connectors.get(idx)?.clone();
            let percent = (r * 100.0).round().clamp(0.0, 100.0) as u8;
            SettingsAction::SetDdcBrightnessPct { connector, percent }
        }
    };
    Some(action)
}

fn accel_speed_from_ratio(r: f32) -> f32 {
    let v = ((r.clamp(0.0, 1.0) * 2.0 - 1.0) * 20.0).round() / 20.0;
    if v == 0.0 {
        0.0
    } else {
        v.clamp(-1.0, 1.0)
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn measure_layout_bottom(layout: &LayoutOutput) -> f32 {
    let mut max_y = 0.0_f32;
    for op in &layout.draw_ops {
        let bottom = match op {
            DrawOp::RoundedRect { rect, .. }
            | DrawOp::Gradient { rect, .. }
            | DrawOp::SvgIcon { rect, .. } => rect.y + rect.height,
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
            DrawOp::RoundedRect { rect, .. }
            | DrawOp::Gradient { rect, .. }
            | DrawOp::SvgIcon { rect, .. } => {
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

fn paint_app_icon_slots(
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
    icon_cache: &mut LauncherIconCache,
    slots: &[(RectF, Option<String>, String)],
    clip: RectF,
    theme: &crate::config::ThemeConfig,
    s: f32,
) {
    let clip_bottom = clip.y + clip.height;
    for (rect, icon_name, app_name) in slots {
        if rect.y + rect.height < clip.y || rect.y > clip_bottom {
            continue;
        }
        let radius = (rect.width * 0.24).clamp(4.0 * s, 8.0 * s);
        if let Some(name) = icon_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            if let Some(tex) = icon_cache.get_or_load(renderer, name) {
                renderer.draw_texture(*rect, 0.0, tex, Rgba::new(255, 255, 255, 255));
                continue;
            }
        }
        renderer.draw_rounded_rect(
            *rect,
            rounded_style(
                fade_rgba(theme.accent, 0.45),
                radius,
                (1.0 * s).max(1.0),
                fade_rgba(theme.text, 0.14),
            ),
        );
        let initial: String = app_name
            .trim()
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string());
        let font_px = (rect.height * 0.48).max(10.0 * s);
        let shaped = text.shape_line(&initial, widgets::UI_FONT_FAMILY, font_px, true, None);
        let tx = rect.x + (rect.width - shaped.width) * 0.5;
        let ty = rect.y + (rect.height - shaped.height) * 0.5;
        renderer.sync_text_atlas(text);
        renderer.draw_text(tx, ty, &shaped, theme.text);
    }
}

fn build_autostart_info_tooltip(
    theme: &crate::config::ThemeConfig,
    width: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let inner_w = (width - 24.0 * s).max(120.0 * s);
    let make_line = |txt: &str, size: f32, bold: bool, color: Rgba| {
        let mut node = widgets::text_node(txt, theme, size, bold, color);
        node.style.max_size = Size {
            width: LengthPercentageAuto::length(inner_w),
            height: LengthPercentageAuto::auto(),
        };
        node
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::length(width), height: Dimension::auto() },
            padding: uniform_padding(12.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(5.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(crate::render::RoundedRectStyle {
            fill: theme.surface,
            radius: 10.0 * s,
            border_width: border_w,
            border_color: fade_rgba(theme.highlight, 0.45),
            shadow_radius: 16.0 * s,
            shadow_offset_y: 6.0 * s,
            shadow_color: fade_rgba(Rgba::rgb(0x00, 0x00, 0x00), 0.42),
        }),
        hit_id: None,
        content: UiContent::Container(vec![
            make_line("Where do these come from?", 12.0 * s, true, theme.text),
            make_line(
                "• User: ~/.config/autostart/*.desktop",
                11.0 * s,
                false,
                theme.secondary_text,
            ),
            make_line(
                "• System: /etc/xdg/autostart/*.desktop",
                11.0 * s,
                false,
                theme.secondary_text,
            ),
            make_line(
                "Toggling a System entry saves a per-user override in",
                10.5 * s,
                false,
                theme.muted,
            ),
            make_line(
                "~/.config/autostart/ without modifying system files.",
                10.5 * s,
                false,
                theme.muted,
            ),
        ]),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, std::sync::Arc};

    use crate::{
        audio::AudioDevice,
        battery::{BatteryState, BatteryStatus},
        bluetooth::{BluetoothBusyOp, BluetoothDevice, BluetoothPowerState, BluetoothState},
        config::{BarConfig, BarModule},
        network::{WifiAccessPoint, WifiState},
        settings::default_apps::{DefaultAppCandidate, DefaultAppsState},
        system::{
            BrightnessState, DateTimeState, PowerCapabilities, PowerProfileState, UpowerRootState,
        },
    };

    fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
        match &node.content {
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
            UiContent::SvgIcon { .. } => {}
            UiContent::Container(children) => {
                for child in children {
                    collect_texts(child, out);
                }
            }
        }
    }

    fn hit_center(view: &SettingsView, target: &SettingsAction) -> Option<(f32, f32)> {
        let hit_id = view
            .chrome_hits
            .iter()
            .chain(view.sidebar_nav_hits.iter())
            .chain(view.content_hits.iter())
            .chain(view.wifi_list_hits.iter())
            .chain(view.modal_body_hits.iter())
            .chain(view.dropdown_list_hits.iter())
            .chain(view.dropdown_hits.iter())
            .find_map(|(id, act)| (act == target).then_some(*id))?;
        let hr = view
            .chrome_layout
            .hit_rects
            .iter()
            .chain(view.sidebar_nav_layout.hit_rects.iter())
            .chain(view.content_layout.hit_rects.iter())
            .chain(view.wifi_list_layout.hit_rects.iter())
            .chain(view.modal_body_layout.hit_rects.iter())
            .chain(view.dropdown_list_layout.hit_rects.iter())
            .chain(view.dropdown_layout.hit_rects.iter())
            .find(|hr| hr.id == hit_id)?;
        Some((hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5))
    }

    #[allow(clippy::too_many_arguments)]
    fn open_dropdown_and_hit_option(
        view: &mut SettingsView,
        text: &mut TextEngine,
        config: &ShellConfig,
        compositor: &CompositorUiData,
        dbus: &DbusSnapshot,
        audio: &AudioState,
        desktop: &DesktopUiData,
        status: &SettingsStatus,
        width: u32,
        height: u32,
        dropdown_id: DropdownId,
        target: &SettingsAction,
    ) {
        if view.open_dropdown_id() != Some(dropdown_id) {
            if view.close_dropdown() {
                view.layout(
                    text,
                    config,
                    compositor,
                    dbus,
                    audio,
                    &SystemAboutInfo::default(),
                    desktop,
                    status,
                    width,
                    height,
                    1.0,
                );
            }
            let trigger = SettingsAction::ToggleDropdown(dropdown_id);
            let (tx, ty) = hit_center(view, &trigger)
                .unwrap_or_else(|| panic!("missing trigger hit rect for {dropdown_id:?}"));
            assert!(tx >= 0.0 && tx < width as f32, "trigger x out of bounds for {dropdown_id:?}");
            assert!(ty >= 0.0 && ty < height as f32, "trigger y out of bounds for {dropdown_id:?}");
            assert_eq!(view.hit_test(tx, ty), Some(trigger));
            assert!(view.toggle_dropdown(dropdown_id));
            view.layout(
                text,
                config,
                compositor,
                dbus,
                audio,
                &SystemAboutInfo::default(),
                desktop,
                status,
                width,
                height,
                1.0,
            );
        }

        let (mut cx, mut cy) = hit_center(view, target)
            .unwrap_or_else(|| panic!("missing dropdown option hit rect for {target:?}"));
        if let Some(clip) = view.dropdown_list_rect {
            for _ in 0..64 {
                if cy >= clip.y + 1.0 && cy < clip.y + clip.height - 1.0 {
                    break;
                }
                let list_cx = clip.x + clip.width * 0.5;
                let list_cy = clip.y + clip.height * 0.5;
                let step = if cy >= clip.y + clip.height - 1.0 { 5.0 } else { -5.0 };
                if !view.scroll_axis_smooth(step, 1.0, Some((list_cx, list_cy))) {
                    break;
                }
                (cx, cy) = hit_center(view, target).unwrap_or_else(|| {
                    panic!("missing scrolled dropdown option hit rect for {target:?}")
                });
            }
        }
        assert!(cx >= 0.0 && cx < width as f32, "x out of bounds for {target:?}: {cx}");
        assert!(cy >= 0.0 && cy < height as f32, "y out of bounds for {target:?}: {cy}");
        assert_eq!(view.hit_test(cx, cy), Some(target.clone()));
    }

    #[test]
    fn appearance_page_exposes_all_three_theme_presets_and_nav_hits() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::SetThemePreset(ThemePreset::ClearNavy),
            SettingsAction::SetThemePreset(ThemePreset::GraphiteIce),
            SettingsAction::SetThemePreset(ThemePreset::TokyoNight),
            SettingsAction::SelectPage(SettingsPage::Wifi),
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
    fn bar_page_emits_workspaces_position_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bar);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::SetBarWorkspacesPosition(BarWorkspacesPosition::Left),
            SettingsAction::SetBarWorkspacesPosition(BarWorkspacesPosition::Center),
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
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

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
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::SetLauncherLayout(LauncherLayout::Palette),
            SettingsAction::SetLauncherLayout(LauncherLayout::Split),
            SettingsAction::SetLauncherLayout(LauncherLayout::Bento),
            SettingsAction::SetLauncherLayout(LauncherLayout::Minimal),
            SettingsAction::SetLauncherShowActions(!config.launcher.show_actions),
            SettingsAction::ToggleDropdown(DropdownId::LauncherTerminal),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        for terminal in [
            None,
            Some("alacritty -e".to_string()),
            Some("kitty".to_string()),
            Some("foot".to_string()),
            Some("wezterm start --".to_string()),
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &audio,
                &DesktopUiData::default(),
                &status,
                920,
                640,
                DropdownId::LauncherTerminal,
                &SettingsAction::SetLauncherTerminal(terminal),
            );
        }
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CloseDropdown));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);

        let mut custom_config = config.clone();
        custom_config.launcher.terminal = Some("ghostty -e".to_string());
        view.layout(
            &mut text,
            &custom_config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        open_dropdown_and_hit_option(
            &mut view,
            &mut text,
            &custom_config,
            &compositor,
            &dbus,
            &audio,
            &DesktopUiData::default(),
            &status,
            920,
            640,
            DropdownId::LauncherTerminal,
            &SettingsAction::SetLauncherTerminal(Some("ghostty -e".to_string())),
        );
        assert!(view.close_dropdown());
    }

    #[test]
    fn scrolled_content_clips_hits_and_sliders_at_content_rect() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bar);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        // Small height forces scrolling so sliders can scroll above header.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            260,
            1.0,
        );
        assert!(view.max_scroll > 0.0);
        assert!(view.scroll_by(view.max_scroll));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            260,
            1.0,
        );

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
    fn displays_page_emits_mode_position_enable_revert_and_night_light_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Displays);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        // Empty outputs renders gracefully while still exposing VRR and Night Light controls.
        let empty_comp = CompositorUiData::default();
        view.layout(
            &mut text,
            &config,
            &empty_comp,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1000,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::AlignOutputsSideBySide).is_none());
        assert!(hit_center(&view, &SettingsAction::SetVrr(VrrMode::Auto)).is_some());
        assert!(hit_center(&view, &SettingsAction::SetNightLightEnabled(true)).is_some());

        let mut compositor = CompositorUiData {
            ipc_connected: true,
            display_revert_secs_left: Some(12),
            outputs: vec![
                tema_ipc::Output {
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
                    modes: vec![
                        tema_ipc::OutputModeInfo {
                            width: 2560,
                            height: 1600,
                            refresh_mhz: 120_000,
                            preferred: true,
                        },
                        tema_ipc::OutputModeInfo {
                            width: 1920,
                            height: 1200,
                            refresh_mhz: 60_000,
                            preferred: false,
                        },
                    ],
                    mirror_of: None,
                    supersample: None,
                },
                tema_ipc::Output {
                    name: "HDMI-A-1".to_string(),
                    make: "Dell".to_string(),
                    model: "U2723QE".to_string(),
                    description: "External monitor".to_string(),
                    enabled: true,
                    x: 1707,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60_000,
                    scale: 1.0,
                    active_workspace: None,
                    powered: true,
                    modes: vec![tema_ipc::OutputModeInfo {
                        width: 1920,
                        height: 1080,
                        refresh_mhz: 60_000,
                        preferred: true,
                    }],
                    mirror_of: None,
                    supersample: None,
                },
            ],
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );

        for target in [
            SettingsAction::KeepDisplayChanges,
            SettingsAction::RevertDisplayChanges,
            SettingsAction::SelectDisplayOutput("eDP-1".to_string()),
            SettingsAction::SelectDisplayOutput("HDMI-A-1".to_string()),
            SettingsAction::SetOutputPosition("eDP-1".to_string(), -100, 0),
            SettingsAction::SetOutputPosition("eDP-1".to_string(), 100, 0),
            SettingsAction::SetOutputPosition("eDP-1".to_string(), 0, -100),
            SettingsAction::SetOutputPosition("eDP-1".to_string(), 0, 100),
            SettingsAction::AlignOutputsSideBySide,
            SettingsAction::SetOutputEnabled("eDP-1".to_string(), false),
            SettingsAction::ToggleDropdown(DropdownId::DisplayResolution),
            SettingsAction::ToggleDropdown(DropdownId::DisplayRefreshRate),
            SettingsAction::SetOutputScale("eDP-1".to_string(), OutputScaleSetting::Auto),
            SettingsAction::SetOutputScale("eDP-1".to_string(), OutputScaleSetting::Factor(1.5)),
            SettingsAction::SetVrr(VrrMode::Auto),
            SettingsAction::SetNightLightEnabled(!compositor.settings.night_light_enabled),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 1200.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        for (dropdown_id, mode) in [
            (DropdownId::DisplayResolution, "2560x1600@120"),
            (DropdownId::DisplayResolution, "1920x1200@60"),
            (DropdownId::DisplayRefreshRate, "2560x1600@120"),
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &audio,
                &DesktopUiData::default(),
                &status,
                920,
                1200,
                dropdown_id,
                &SettingsAction::SetOutputMode("eDP-1".to_string(), mode.to_string()),
            );
        }
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CloseDropdown));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );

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

        // Selecting HDMI-A-1 updates the Selected Output card controls to target HDMI-A-1.
        compositor.selected_output = Some("HDMI-A-1".to_string());
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );
        for target in [
            SettingsAction::SetOutputEnabled("HDMI-A-1".to_string(), false),
            SettingsAction::ToggleDropdown(DropdownId::DisplayResolution),
            SettingsAction::ToggleDropdown(DropdownId::DisplayRefreshRate),
            SettingsAction::SetOutputPosition("HDMI-A-1".to_string(), 1807, 0),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
        open_dropdown_and_hit_option(
            &mut view,
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            DropdownId::DisplayResolution,
            &SettingsAction::SetOutputMode("HDMI-A-1".to_string(), "1920x1080@60".to_string()),
        );
        open_dropdown_and_hit_option(
            &mut view,
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            DropdownId::DisplayRefreshRate,
            &SettingsAction::SetOutputMode("HDMI-A-1".to_string(), "1920x1080@60".to_string()),
        );
    }

    #[test]
    fn tiling_gaps_page_emits_gap_sliders() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::TilingGaps);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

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
    fn mouse_touchpad_page_emits_touchpad_and_mouse_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::MouseTouchpad);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );

        for target in [
            SettingsAction::SetTouchpadTap(!compositor.settings.touchpad_tap),
            SettingsAction::SetTouchpadNaturalScroll(!compositor.settings.touchpad_natural_scroll),
            SettingsAction::SetTouchpadDwt(!compositor.settings.touchpad_dwt),
            SettingsAction::SetTouchpadLeftHanded(!compositor.settings.touchpad_left_handed),
            SettingsAction::SetTouchpadScrollMethod(ScrollMethod::TwoFinger),
            SettingsAction::SetTouchpadScrollMethod(ScrollMethod::Edge),
            SettingsAction::SetTouchpadScrollMethod(ScrollMethod::NoScroll),
            SettingsAction::SetTouchpadAccelProfile(AccelProfile::Adaptive),
            SettingsAction::SetTouchpadAccelProfile(AccelProfile::Flat),
            SettingsAction::SetMouseNaturalScroll(!compositor.settings.mouse_natural_scroll),
            SettingsAction::SetMouseLeftHanded(!compositor.settings.mouse_left_handed),
            SettingsAction::SetMouseAccelProfile(AccelProfile::Adaptive),
            SettingsAction::SetMouseAccelProfile(AccelProfile::Flat),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 1200.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        for (slider, expected_min, expected_mid, expected_max) in [
            (
                SettingsSlider::TouchpadAccelSpeed,
                SettingsAction::SetTouchpadAccelSpeed(-1.0),
                SettingsAction::SetTouchpadAccelSpeed(0.0),
                SettingsAction::SetTouchpadAccelSpeed(1.0),
            ),
            (
                SettingsSlider::MouseAccelSpeed,
                SettingsAction::SetMouseAccelSpeed(-1.0),
                SettingsAction::SetMouseAccelSpeed(0.0),
                SettingsAction::SetMouseAccelSpeed(1.0),
            ),
        ] {
            let rect = view
                .slider_rects
                .iter()
                .find_map(|(s, r)| (*s == slider).then_some(*r))
                .unwrap_or_else(|| panic!("missing {slider:?} slider rect"));
            let cy = rect.y + rect.height * 0.5;
            assert_eq!(view.slider_at(rect.x, cy), Some((slider, expected_min)));
            assert_eq!(view.slider_at(rect.x + rect.width * 0.5, cy), Some((slider, expected_mid)));
            assert_eq!(view.slider_at(rect.x + rect.width - 0.1, cy), Some((slider, expected_max)));
        }
    }

    #[test]
    fn window_switcher_page_emits_set_switcher_animation_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::WindowSwitcher);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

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

    #[test]
    fn modal_key_routing_consumes_text_enter_and_escape() {
        let mut view = SettingsView::new();
        let no_mods = KeyModifiers::default();

        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", no_mods),
            SettingsKeyOutcome::Unhandled
        );
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_a, "a", no_mods),
            SettingsKeyOutcome::Unhandled
        );

        view.open_wifi_password_modal("CafeNet".to_string());
        assert!(view.modal().is_some());
        view.set_modal_error(Some("Previous error".to_string()));

        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_p, "p", no_mods),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.handle_key(0x00e9, "é", no_mods), SettingsKeyOutcome::Redraw);
        assert_eq!(view.handle_key(0x1f680, "🚀", no_mods), SettingsKeyOutcome::Redraw);
        assert_eq!(
            view.wifi_password_credentials(),
            Some(("CafeNet".to_string(), "pé🚀".to_string()))
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::WifiPassword { error: None, show_password: false, .. })
        ));

        view.toggle_modal_show_password();
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::WifiPassword { show_password: true, .. })
        ));

        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitWifiPassword)
        );
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_KP_Enter, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitWifiPassword)
        );

        // Escape closes the modal cleanly and subsequent keys are Unhandled again.
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", no_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(view.modal().is_none());
        assert_eq!(view.wifi_password_credentials(), None);
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", no_mods),
            SettingsKeyOutcome::Unhandled
        );
    }

    #[test]
    fn sidebar_groups_include_wifi_hardware_and_tema() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let mut nav_hits = HashMap::new();
        let nav_tree = chrome::build_sidebar_nav_tree(
            &config.theme,
            view.active_page(),
            None,
            SIDEBAR_WIDTH_LOGICAL,
            1.0,
            1.0,
            &mut nav_hits,
        );
        let mut labels = Vec::new();
        collect_texts(&nav_tree, &mut labels);
        assert!(labels.iter().any(|t| t == "SYSTEM"), "missing SYSTEM section label: {labels:?}");
        assert!(
            labels.iter().any(|t| t == "HARDWARE"),
            "missing HARDWARE section label: {labels:?}"
        );
        assert!(labels.iter().any(|t| t == "DESKTOP"), "missing DESKTOP section label: {labels:?}");
        assert!(labels.iter().any(|t| t == "TEMA"), "missing TEMA section label: {labels:?}");
        assert!(
            labels.iter().any(|t| t == "Wi-Fi & Network"),
            "missing Wi-Fi & Network nav pill: {labels:?}"
        );
        assert!(labels.iter().any(|t| t == "Bluetooth"), "missing Bluetooth nav pill: {labels:?}");
        assert!(labels.iter().any(|t| t == "Sound"), "missing Sound nav pill: {labels:?}");
        assert!(labels.iter().any(|t| t == "Power"), "missing Power nav pill: {labels:?}");
        assert!(labels.iter().any(|t| t == "Displays"), "missing Displays nav pill: {labels:?}");
        assert!(
            labels.iter().any(|t| t == "Tiling & Gaps"),
            "missing Tiling & Gaps nav pill: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Mouse & Touchpad"),
            "missing Mouse & Touchpad nav pill: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Keyboard & Shortcuts"),
            "missing Keyboard & Shortcuts nav pill: {labels:?}"
        );
        assert!(labels.iter().any(|t| t == "Printers"), "missing Printers nav pill: {labels:?}");
        assert!(labels.iter().any(|t| t == "Devices"), "missing Devices nav pill: {labels:?}");
        assert!(labels.iter().any(|t| t == "Firmware"), "missing Firmware nav pill: {labels:?}");
        assert!(
            labels.iter().any(|t| t == "Notifications"),
            "missing Notifications nav pill: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Default Applications"),
            "missing Default Applications nav pill: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Startup Applications"),
            "missing Startup Applications nav pill: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Date & Time"),
            "missing Date & Time nav pill: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Users & About"),
            "missing Users & About nav pill: {labels:?}"
        );

        let nav_rect = view.sidebar_nav_rect.expect("missing sidebar_nav_rect");
        let nav_center = (nav_rect.x + nav_rect.width * 0.5, nav_rect.y + nav_rect.height * 0.5);

        for page in [
            SettingsPage::Wifi,
            SettingsPage::Bluetooth,
            SettingsPage::Sound,
            SettingsPage::Power,
            SettingsPage::Displays,
            SettingsPage::MouseTouchpad,
            SettingsPage::Keyboard,
            SettingsPage::Printers,
            SettingsPage::Devices,
            SettingsPage::Firmware,
            SettingsPage::Notifications,
            SettingsPage::DefaultApps,
            SettingsPage::StartupApps,
            SettingsPage::DateTime,
            SettingsPage::Sharing,
            SettingsPage::UsersAbout,
            SettingsPage::Appearance,
            SettingsPage::Bar,
            SettingsPage::Launcher,
            SettingsPage::WindowSwitcher,
            SettingsPage::TilingGaps,
        ] {
            let target = SettingsAction::SelectPage(page);
            loop {
                let (cx, cy) = hit_center(&view, &target)
                    .unwrap_or_else(|| panic!("missing sidebar hit rect for {page:?}"));
                if cy < 640.0 {
                    assert!(
                        (nav_rect.y..640.0).contains(&cy),
                        "nav pill {page:?} outside visible sidebar slot: cy={cy}"
                    );
                    assert_eq!(view.hit_test(cx, cy), Some(target));
                    break;
                }
                assert!(
                    view.scroll_axis_smooth(15.0, 1.0, Some(nav_center)),
                    "failed to scroll sidebar down to reach {page:?} (cy={cy})"
                );
            }
        }
    }

    #[test]
    fn sidebar_scrolls_to_reach_all_pages_at_min_height() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();

        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            720,
            480,
            1.0,
        );
        assert!(view.sidebar_max_scroll > 0.0, "sidebar must overflow at 720x480");

        let nav_rect = view.sidebar_nav_rect.expect("missing sidebar_nav_rect");
        let nav_center = (nav_rect.x + nav_rect.width * 0.5, nav_rect.y + nav_rect.height * 0.5);

        for page in [SettingsPage::Printers, SettingsPage::TilingGaps] {
            let target = SettingsAction::SelectPage(page);
            loop {
                let (cx, cy) = hit_center(&view, &target)
                    .unwrap_or_else(|| panic!("missing sidebar hit rect for {page:?}"));
                if (nav_rect.y..480.0).contains(&cy) {
                    assert_eq!(view.hit_test(cx, cy), Some(target));
                    break;
                }
                let delta = if cy >= 480.0 { 15.0 } else { -15.0 };
                assert!(
                    view.scroll_axis_smooth(delta, 1.0, Some(nav_center)),
                    "failed to scroll sidebar to reach {page:?} (cy={cy})"
                );
            }
        }

        // Scroll to the very bottom and confirm boundary returns false without scrolling content.
        while view.scroll_axis_smooth(15.0, 1.0, Some(nav_center)) {}
        assert!(!view.scroll_axis_smooth(15.0, 1.0, Some(nav_center)));
        assert_eq!(view.scroll_offset, 0.0);
        assert_eq!(view.scroll_target, 0.0);
    }

    #[test]
    fn select_printers_page_sets_active_page_and_title() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();

        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            640,
            1.0,
        );

        let target = SettingsAction::SelectPage(SettingsPage::Printers);
        let (cx, cy) = hit_center(&view, &target).expect("missing Printers sidebar hit rect");
        assert_eq!(view.hit_test(cx, cy), Some(target));

        view.set_active_page(SettingsPage::Printers);
        assert_eq!(view.active_page(), SettingsPage::Printers);
        assert_eq!(SettingsPage::Printers.title(), "Printers");

        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            640,
            1.0,
        );
    }

    #[test]
    fn wifi_page_emits_toggle_scan_connect_disconnect_and_forget_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let wifi = WifiState {
            available: true,
            enabled: true,
            device_path: Some("/org/freedesktop/NetworkManager/Devices/1".to_string()),
            active_ssid: Some("HomeNet".to_string()),
            saved_ssids: vec!["Cafe".to_string(), "HomeNet".to_string()],
            access_points: vec![
                WifiAccessPoint {
                    ssid: "HomeNet".to_string(),
                    strength: 92,
                    secured: true,
                    active: true,
                    saved: true,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "Cafe".to_string(),
                    strength: 75,
                    secured: true,
                    active: false,
                    saved: true,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "CorpNet".to_string(),
                    strength: 55,
                    secured: true,
                    active: false,
                    saved: false,
                    ..Default::default()
                },
            ],
            last_error: Some("Previous auth warning".to_string()),
            ..Default::default()
        };
        let dbus = DbusSnapshot { wifi: Arc::new(wifi), ..Default::default() };
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::ToggleWifi(false),
            SettingsAction::ScanWifi,
            SettingsAction::DisconnectWifi,
            SettingsAction::ForgetWifi("HomeNet".to_string()),
            SettingsAction::ConnectWifi { ssid: "Cafe".to_string(), secured: true, saved: true },
            SettingsAction::ForgetWifi("Cafe".to_string()),
            SettingsAction::ConnectWifi {
                ssid: "CorpNet".to_string(),
                secured: true,
                saved: false,
            },
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }

    #[test]
    fn wifi_page_allows_switching_aps_and_cancelling_while_connecting() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let wifi = WifiState {
            available: true,
            enabled: true,
            device_path: Some("/org/freedesktop/NetworkManager/Devices/1".to_string()),
            active_ssid: Some("HomeNet".to_string()),
            connecting_ssid: Some("Cafe".to_string()),
            connecting_stage: Some(crate::network::WifiConnectionStage::Authenticating),
            saved_ssids: vec!["Cafe".to_string(), "HomeNet".to_string()],
            access_points: vec![
                WifiAccessPoint {
                    ssid: "HomeNet".to_string(),
                    strength: 92,
                    secured: true,
                    active: true,
                    saved: true,
                    security: crate::network::WifiSecurity::Wpa3Sae,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "Cafe".to_string(),
                    strength: 75,
                    secured: true,
                    active: false,
                    saved: true,
                    security: crate::network::WifiSecurity::WpaPsk,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "CorpNet".to_string(),
                    strength: 55,
                    secured: true,
                    active: false,
                    saved: false,
                    security: crate::network::WifiSecurity::WpaPsk,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mut direct_hits = HashMap::new();
        let mut next_hit_id = 1;
        let nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &crate::vpn::VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut direct_hits,
        );
        let mut labels = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut labels);
        }
        for expected in [
            "Cafe — Authenticating…",
            "Authenticating…",
            "Cancel",
            "92% · WPA3 · Saved",
            "75% · WPA2 · Saved",
            "55% · WPA2",
        ] {
            assert!(labels.iter().any(|t| t == expected), "missing label {expected:?}: {labels:?}");
        }
        assert_eq!(
            labels.iter().filter(|t| t.as_str() == "Forget").count(),
            1,
            "Forget should be hidden on the connecting AP: {labels:?}"
        );

        let dbus = DbusSnapshot { wifi: Arc::new(wifi), ..Default::default() };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::CancelWifiConnect,
            SettingsAction::DisconnectWifi,
            SettingsAction::ForgetWifi("HomeNet".to_string()),
            SettingsAction::ConnectWifi {
                ssid: "CorpNet".to_string(),
                secured: true,
                saved: false,
            },
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
        assert!(
            hit_center(&view, &SettingsAction::ForgetWifi("Cafe".to_string())).is_none(),
            "Forget hit target must not be emitted while connecting to Cafe"
        );
    }

    #[test]
    fn wifi_page_shows_hardware_rfkill_and_dismissible_error() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let wifi = WifiState {
            available: true,
            enabled: true,
            hardware_blocked: true,
            last_error: Some("Authentication failed for \"Cafe\"".to_string()),
            access_points: vec![WifiAccessPoint {
                ssid: "HomeNet".to_string(),
                strength: 80,
                secured: true,
                active: false,
                saved: true,
                security: crate::network::WifiSecurity::WpaPsk,
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut direct_hits = HashMap::new();
        let mut next_hit_id = 1;
        let nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &crate::vpn::VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut direct_hits,
        );
        let mut labels = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut labels);
        }
        for expected in [
            "Wi-Fi disabled by hardware switch (rfkill)",
            "HW Off",
            "Network Error",
            "Dismiss",
            "Authentication failed for \"Cafe\"",
        ] {
            assert!(labels.iter().any(|t| t == expected), "missing label {expected:?}: {labels:?}");
        }
        assert!(!labels.iter().any(|t| t == "Available Networks"));
        assert!(!labels.iter().any(|t| t == "HomeNet"));

        let dbus = DbusSnapshot { wifi: Arc::new(wifi), ..Default::default() };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            640,
            1.0,
        );
        assert!(view.wifi_list_rect.is_none(), "rfkill must hide Wi-Fi list slot");
        assert!(
            hit_center(&view, &SettingsAction::ToggleWifi(false)).is_none(),
            "toggle switch must be replaced by HW Off pill under rfkill"
        );
        let (dx, dy) = hit_center(&view, &SettingsAction::DismissWifiError)
            .expect("missing DismissWifiError hit rect");
        assert_eq!(view.hit_test(dx, dy), Some(SettingsAction::DismissWifiError));

        // Verify unmanaged, unavailable, and disconnecting subtitles.
        for (state_override, stage_override, expected_sub) in [
            (
                crate::network::NM_DEVICE_STATE_UNMANAGED,
                None,
                "Adapter unmanaged by NetworkManager",
            ),
            (crate::network::NM_DEVICE_STATE_UNAVAILABLE, None, "Wi-Fi adapter unavailable"),
            (
                crate::network::NM_DEVICE_STATE_DEACTIVATING,
                Some(crate::network::WifiConnectionStage::Disconnecting),
                "Disconnecting…",
            ),
        ] {
            let st_wifi = WifiState {
                available: true,
                enabled: true,
                device_state: state_override,
                connecting_stage: stage_override,
                ..Default::default()
            };
            let mut st_hits = HashMap::new();
            let mut st_next = 1;
            let st_nodes = wifi::build_wifi_page(
                &config.theme,
                &st_wifi,
                &crate::vpn::VpnServicesState::default(),
                None,
                1.0,
                1.0,
                None,
                0,
                None,
                false,
                &mut st_next,
                &mut st_hits,
            );
            let mut st_labels = Vec::new();
            for node in &st_nodes {
                collect_texts(node, &mut st_labels);
            }
            assert!(
                st_labels.iter().any(|t| t == expected_sub),
                "missing subtitle {expected_sub:?}: {st_labels:?}"
            );
        }
    }

    #[test]
    fn wifi_page_shows_active_details_wired_and_vpn_actions() {
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        // Wired-only / no-Wi-Fi desktop with error, active details, wired interface, and VPNs.
        let wifi = WifiState {
            available: false,
            enabled: false,
            last_error: Some("VPN gateway unreachable".to_string()),
            active_details: Some(crate::network::ActiveNetworkDetails {
                ipv4: Some("10.0.0.42/24".to_string()),
                gateway: Some("10.0.0.1".to_string()),
                dns: vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()],
                mac: Some("AA:BB:CC:DD:EE:FF".to_string()),
            }),
            wired: crate::network::WiredState {
                available: true,
                connected: true,
                state: crate::network::WiredDeviceState::Connected,
                device_name: Some("enp3s0".to_string()),
                ipv4: Some("10.0.0.42/24".to_string()),
                mac: Some("11:22:33:44:55:66".to_string()),
                ..Default::default()
            },
            vpns: vec![
                crate::network::VpnConnection {
                    name: "Work VPN".to_string(),
                    uuid: "uuid-work".to_string(),
                    active: true,
                    state: crate::network::VpnConnectionState::Activated,
                    connection_path: "/org/freedesktop/NetworkManager/Settings/10".to_string(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/99".to_string(),
                    ),
                    vpn_type: "OpenVPN".to_string(),
                    autoconnect: true,
                    ipv4: Some("10.8.0.2/24".to_string()),
                },
                crate::network::VpnConnection {
                    name: "Home WireGuard".to_string(),
                    uuid: "uuid-home".to_string(),
                    active: false,
                    connection_path: "/org/freedesktop/NetworkManager/Settings/11".to_string(),
                    active_path: None,
                    vpn_type: "WireGuard".to_string(),
                    autoconnect: false,
                    ipv4: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mut direct_hits = HashMap::new();
        let mut next_hit_id = 1;
        let nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &crate::vpn::VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut direct_hits,
        );
        let mut labels = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut labels);
        }
        for expected in [
            "Wi-Fi Unavailable",
            "Network Error",
            "VPN gateway unreachable",
            "Active Connection Details",
            "10.0.0.42/24",
            "10.0.0.1",
            "1.1.1.1, 8.8.8.8",
            "AA:BB:CC:DD:EE:FF",
            "Wired Ethernet",
            "enp3s0",
            "11:22:33:44:55:66",
            "VPN Connections",
            "+ Import",
            "Work VPN",
            "OpenVPN · Connected (10.8.0.2/24)",
            "Home WireGuard",
            "WireGuard · Disconnected",
        ] {
            assert!(labels.iter().any(|t| t == expected), "missing label {expected:?}: {labels:?}");
        }

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        let dbus = DbusSnapshot { wifi: Arc::new(wifi), ..Default::default() };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            900,
            1.0,
        );

        for target in [
            SettingsAction::OpenImportVpnModal,
            SettingsAction::DisconnectVpn(
                "/org/freedesktop/NetworkManager/ActiveConnection/99".to_string(),
            ),
            SettingsAction::SetVpnAutoconnect { uuid: "uuid-work".to_string(), autoconnect: false },
            SettingsAction::RequestRemoveVpn(
                "/org/freedesktop/NetworkManager/Settings/10".to_string(),
            ),
            SettingsAction::ConnectVpn("/org/freedesktop/NetworkManager/Settings/11".to_string()),
            SettingsAction::SetVpnAutoconnect { uuid: "uuid-home".to_string(), autoconnect: true },
            SettingsAction::RequestRemoveVpn(
                "/org/freedesktop/NetworkManager/Settings/11".to_string(),
            ),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 900.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }

    #[test]
    fn wifi_page_vpn_import_modal_autoconnect_and_two_step_remove() {
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();
        let no_mods = KeyModifiers { ctrl: false, alt: false, shift: false, logo: false };

        // 1. When nm_available is false and vpns is empty, VPN Connections is hidden.
        let hidden_wifi = WifiState { available: false, nm_available: false, ..Default::default() };
        let mut dummy_hits = HashMap::new();
        let mut next_hit_id = 1;
        let hidden_nodes = wifi::build_wifi_page(
            &config.theme,
            &hidden_wifi,
            &crate::vpn::VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut dummy_hits,
        );
        let mut hidden_labels = Vec::new();
        for node in &hidden_nodes {
            collect_texts(node, &mut hidden_labels);
        }
        assert!(
            !hidden_labels.iter().any(|t| t == "VPN Connections"),
            "unexpected VPN Connections when NM unavailable: {hidden_labels:?}"
        );

        // 2. When nm_available is true and available is false, empty VPN Connections card renders.
        let empty_nm_wifi =
            WifiState { available: false, nm_available: true, ..Default::default() };
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { wifi: Arc::new(empty_nm_wifi), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        let (import_x, import_y) = hit_center(&view, &SettingsAction::OpenImportVpnModal)
            .expect("missing + Import button when nm_available = true");
        assert_eq!(view.hit_test(import_x, import_y), Some(SettingsAction::OpenImportVpnModal));

        let mut empty_hits = HashMap::new();
        let mut next_hit_id = 1;
        let empty_nodes = wifi::build_wifi_page(
            &config.theme,
            &WifiState { available: false, nm_available: true, ..Default::default() },
            &crate::vpn::VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut empty_hits,
        );
        let mut empty_labels = Vec::new();
        for node in &empty_nodes {
            collect_texts(node, &mut empty_labels);
        }
        assert!(empty_labels.iter().any(|t| t == "VPN Connections"));
        assert!(empty_labels.iter().any(|t| t == "+ Import"));
        assert!(empty_labels
            .iter()
            .any(|t| t.contains("No VPN profiles configured")));

        // 3. Populated VPNs: type/IP subtitle, Auto pill, and inline two-step Remove confirmation.
        let conn_wg = "/org/freedesktop/NetworkManager/Settings/21".to_string();
        let conn_ovpn = "/org/freedesktop/NetworkManager/Settings/22".to_string();
        let wifi = WifiState {
            available: false,
            nm_available: true,
            vpns: vec![
                crate::network::VpnConnection {
                    name: "Corp WG".to_string(),
                    uuid: "uuid-corp".to_string(),
                    active: true,
                    state: crate::network::VpnConnectionState::Activated,
                    connection_path: conn_wg.clone(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/5".to_string(),
                    ),
                    vpn_type: "WireGuard".to_string(),
                    autoconnect: true,
                    ipv4: Some("10.20.0.2/24".to_string()),
                },
                crate::network::VpnConnection {
                    name: "Lab OpenVPN".to_string(),
                    uuid: "uuid-lab".to_string(),
                    active: false,
                    connection_path: conn_ovpn.clone(),
                    active_path: None,
                    vpn_type: "OpenVPN".to_string(),
                    autoconnect: false,
                    ipv4: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let dbus = DbusSnapshot { wifi: Arc::new(wifi), ..Default::default() };

        view.set_confirm_remove_vpn(Some(conn_wg.clone()));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        for expected in [
            SettingsAction::SetVpnAutoconnect { uuid: "uuid-corp".to_string(), autoconnect: false },
            SettingsAction::ConfirmRemoveVpn(conn_wg.clone()),
            SettingsAction::CancelRemoveVpn,
            SettingsAction::SetVpnAutoconnect { uuid: "uuid-lab".to_string(), autoconnect: true },
            SettingsAction::RequestRemoveVpn(conn_ovpn.clone()),
        ] {
            let (cx, cy) = hit_center(&view, &expected)
                .unwrap_or_else(|| panic!("missing hit rect for {expected:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(expected));
        }
        assert!(
            hit_center(&view, &SettingsAction::RequestRemoveVpn(conn_wg.clone())).is_none(),
            "RequestRemoveVpn should be replaced by Confirm/Cancel while confirming"
        );

        // Switching pages clears confirm_remove_vpn.
        view.set_active_page(SettingsPage::Wifi);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::RequestRemoveVpn(conn_wg)).is_some());
        assert!(hit_center(&view, &SettingsAction::CancelRemoveVpn).is_none());

        // 4. Import VPN modal: auto-detect .ovpn, submit on Enter, segmented pills, Escape close.
        view.open_import_vpn_modal();
        assert_eq!(view.import_vpn_submission(), Some((String::new(), VpnImportKind::WireGuard)));

        for ch in "/tmp/office.ovpn".chars() {
            let mut s = [0u8; 4];
            let s = ch.encode_utf8(&mut s);
            assert_eq!(view.handle_key(ch as u32, s, no_mods), SettingsKeyOutcome::Redraw);
        }
        assert_eq!(
            view.import_vpn_submission(),
            Some(("/tmp/office.ovpn".to_string(), VpnImportKind::OpenVpn))
        );
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitImportVpn)
        );

        view.set_modal_error(Some("Configuration file does not exist".into()));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        for modal_target in [
            SettingsAction::SetImportVpnKind(VpnImportKind::WireGuard),
            SettingsAction::SetImportVpnKind(VpnImportKind::OpenVpn),
            SettingsAction::SubmitImportVpn,
        ] {
            let hit_id = view
                .modal_hits
                .iter()
                .find_map(|(id, act)| {
                    (*id != HIT_MODAL_BACKDROP && *act == modal_target).then_some(*id)
                })
                .unwrap_or_else(|| panic!("missing modal hit for {modal_target:?}"));
            let rect = view
                .modal_layout
                .hit_rects
                .iter()
                .find(|hr| hr.id == hit_id)
                .unwrap_or_else(|| panic!("missing modal rect for {modal_target:?}"))
                .rect;
            assert_eq!(
                view.hit_test(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5),
                Some(modal_target)
            );
        }
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CancelModal));

        view.set_import_vpn_kind(VpnImportKind::WireGuard);
        assert_eq!(
            view.import_vpn_submission(),
            Some(("/tmp/office.ovpn".to_string(), VpnImportKind::WireGuard))
        );

        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", no_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(view.modal().is_none());
        assert_eq!(view.import_vpn_submission(), None);
    }

    #[test]
    fn wifi_password_modal_blocks_background_hits_and_emits_modal_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bar);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        // Lay out at small height first so Bar page has active sliders and positive max_scroll.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            260,
            1.0,
        );
        assert!(view.max_scroll > 0.0);
        let (sidebar_cx, sidebar_cy) =
            hit_center(&view, &SettingsAction::SelectPage(SettingsPage::Wifi))
                .expect("missing sidebar Wifi hit rect");
        let slider_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::BarHeight).then_some(*r))
            .expect("missing BarHeight slider rect");
        let slider_cx = slider_rect.x + slider_rect.width * 0.5;
        let slider_cy = slider_rect.y + slider_rect.height * 0.5;

        // Open modal and verify UTF-8 typing + masked/shown cursor state.
        view.open_wifi_password_modal("CorpNet".to_string());
        let no_mods = KeyModifiers::default();
        view.handle_key(0x00e9, "é", no_mods);
        view.handle_key(0x1f680, "🚀", no_mods);
        view.handle_key(0xff51, "", no_mods); // Left arrow
        view.set_modal_error(Some("Incorrect passphrase".to_string()));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        // Background sidebar hits, sliders, and scrolling are completely blocked.
        assert_eq!(view.slider_at(slider_cx, slider_cy), None);
        assert!(!view.scroll_by(24.0));
        // Even at the sidebar position, hit_test hits the modal backdrop (CancelModal), not SelectPage.
        assert_eq!(view.hit_test(sidebar_cx, sidebar_cy), Some(SettingsAction::CancelModal));

        // Clicking inside the dialog card outside buttons swallows the click (returns None).
        let card_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_MODAL_CARD)
            .expect("missing HIT_MODAL_CARD")
            .rect;
        assert_eq!(view.hit_test(card_rect.x + 10.0, card_rect.y + 10.0), None);

        // Hovering the dimmed backdrop or card interior does NOT highlight Cancel or any control.
        assert!(!view.set_hovered(10.0, 10.0));
        assert!(view.hovered.is_none());
        assert!(!view.set_hovered(card_rect.x + 10.0, card_rect.y + 10.0));
        assert!(view.hovered.is_none());

        // Clicking Cancel, Show, Connect, and dimmed backdrop emits expected modal actions.
        fn modal_btn_center(view: &SettingsView, action: &SettingsAction) -> (f32, f32) {
            let hit_id = view
                .modal_hits
                .iter()
                .find_map(|(id, act)| (*id != HIT_MODAL_BACKDROP && act == action).then_some(*id))
                .unwrap_or_else(|| panic!("missing modal button hit for {action:?}"));
            let hr = view
                .modal_layout
                .hit_rects
                .iter()
                .find(|hr| hr.id == hit_id)
                .expect("missing modal hit rect");
            (hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5)
        }

        for action in [
            SettingsAction::CancelModal,
            SettingsAction::ToggleShowPassword,
            SettingsAction::SubmitWifiPassword,
        ] {
            let (cx, cy) = modal_btn_center(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action.clone()));
            assert!(view.set_hovered(cx, cy), "expected hover for modal button {action:?}");
            assert!(view.clear_hover());
        }

        // Dimmed backdrop outside card emits CancelModal.
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CancelModal));
    }

    #[test]
    fn bluetooth_page_emits_toggle_scan_connect_pair_trust_and_remove_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bluetooth);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let bt = BluetoothState {
            available: true,
            powered: true,
            discovering: false,
            adapter_path: Some("/org/bluez/hci0".to_string()),
            devices: vec![
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_11_22_33_44_55_66".to_string(),
                    address: "11:22:33:44:55:66".to_string(),
                    name: "WH-1000XM5".to_string(),
                    icon: Some("audio-headphones".to_string()),
                    paired: true,
                    trusted: true,
                    connected: true,
                    battery_pct: Some(85),
                    ..Default::default()
                },
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".to_string(),
                    address: "AA:BB:CC:DD:EE:FF".to_string(),
                    name: "Keychron K3".to_string(),
                    icon: Some("input-keyboard".to_string()),
                    paired: true,
                    trusted: false,
                    connected: false,
                    battery_pct: None,
                    ..Default::default()
                },
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_00_11_22_33_44_55".to_string(),
                    address: "00:11:22:33:44:55".to_string(),
                    name: "Nearby Speaker".to_string(),
                    icon: None,
                    paired: false,
                    trusted: false,
                    connected: false,
                    has_name: true,
                    battery_pct: None,
                    ..Default::default()
                },
            ],
            last_error: Some("Pairing warning".to_string()),
            ..Default::default()
        };
        let dbus = DbusSnapshot { bluetooth: Arc::new(bt), ..Default::default() };
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::ToggleBluetooth(false),
            SettingsAction::SetBluetoothDiscoverable(true),
            SettingsAction::ClearBluetoothError,
            SettingsAction::ToggleBluetoothScan,
            SettingsAction::DisconnectBluetooth(
                "/org/bluez/hci0/dev_11_22_33_44_55_66".to_string(),
            ),
            SettingsAction::SetBluetoothTrusted {
                path: "/org/bluez/hci0/dev_11_22_33_44_55_66".to_string(),
                trusted: false,
            },
            SettingsAction::RemoveBluetooth("/org/bluez/hci0/dev_11_22_33_44_55_66".to_string()),
            SettingsAction::ConnectBluetooth("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".to_string()),
            SettingsAction::SetBluetoothTrusted {
                path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".to_string(),
                trusted: true,
            },
            SettingsAction::RemoveBluetooth("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".to_string()),
            SettingsAction::PairBluetooth("/org/bluez/hci0/dev_00_11_22_33_44_55".to_string()),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }

    #[test]
    fn bluetooth_page_shows_spinner_and_disables_actions_while_device_busy() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bluetooth);
        view.set_spinner_frame(2);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let busy_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".to_string();
        let bt = BluetoothState {
            available: true,
            powered: true,
            discovering: false,
            adapter_path: Some("/org/bluez/hci0".to_string()),
            devices: vec![
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_11_22_33_44_55_66".to_string(),
                    address: "11:22:33:44:55:66".to_string(),
                    name: "WH-1000XM5".to_string(),
                    icon: Some("audio-headphones".to_string()),
                    paired: true,
                    trusted: true,
                    connected: true,
                    battery_pct: Some(85),
                    ..Default::default()
                },
                BluetoothDevice {
                    object_path: busy_path.clone(),
                    address: "AA:BB:CC:DD:EE:FF".to_string(),
                    name: "Keychron K3".to_string(),
                    icon: Some("input-keyboard".to_string()),
                    paired: true,
                    trusted: false,
                    connected: false,
                    battery_pct: None,
                    ..Default::default()
                },
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_00_11_22_33_44_55".to_string(),
                    address: "00:11:22:33:44:55".to_string(),
                    name: "Nearby Speaker".to_string(),
                    icon: None,
                    paired: false,
                    trusted: false,
                    connected: false,
                    has_name: true,
                    battery_pct: None,
                    ..Default::default()
                },
            ],
            busy_device: Some((busy_path.clone(), BluetoothBusyOp::Connecting)),
            ..Default::default()
        };

        let mut direct_hits = HashMap::new();
        let mut next_hit_id = 1;
        let nodes = bluetooth::build_bluetooth_page(
            &config.theme,
            &bt,
            None,
            1.0,
            1.0,
            2,
            &mut next_hit_id,
            &mut direct_hits,
        );
        let mut labels = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut labels);
        }
        assert!(labels.iter().any(|t| t == "Connecting…"), "missing spinner label: {labels:?}");
        assert!(labels.iter().any(|t| t == "⠹"), "missing spinner glyph: {labels:?}");

        let dbus = DbusSnapshot { bluetooth: Arc::new(bt), ..Default::default() };
        let status = SettingsStatus::default();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        for action in direct_hits.values().chain(view.content_hits.values()) {
            assert!(
                !matches!(
                    action,
                    SettingsAction::ConnectBluetooth(_)
                        | SettingsAction::DisconnectBluetooth(_)
                        | SettingsAction::PairBluetooth(_)
                        | SettingsAction::SetBluetoothTrusted { .. }
                        | SettingsAction::RemoveBluetooth(_)
                ),
                "unexpected device action while busy: {action:?}"
            );
        }
        assert!(hit_center(&view, &SettingsAction::CancelBluetoothOp(busy_path)).is_some());
        assert!(hit_center(&view, &SettingsAction::ToggleBluetooth(false)).is_some());
        assert!(hit_center(&view, &SettingsAction::ToggleBluetoothScan).is_some());
    }

    #[test]
    fn bluetooth_page_shows_rfkill_cancel_dismiss_and_filters_unnamed_beacons() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bluetooth);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        // 1. Hardware rfkill blocks the power toggle and displays rfkill status.
        let bt_rfkill = BluetoothState {
            available: true,
            powered: false,
            power_state: BluetoothPowerState::Blocked,
            ..Default::default()
        };
        let mut dummy_hits = HashMap::new();
        let mut dummy_id = 1;
        let rfkill_nodes = bluetooth::build_bluetooth_page(
            &config.theme,
            &bt_rfkill,
            None,
            1.0,
            1.0,
            0,
            &mut dummy_id,
            &mut dummy_hits,
        );
        let mut rfkill_texts = Vec::new();
        for n in &rfkill_nodes {
            collect_texts(n, &mut rfkill_texts);
        }
        assert!(
            rfkill_texts
                .iter()
                .any(|t| t == "Blocked by hardware switch (rfkill)"),
            "expected rfkill subtitle in {rfkill_texts:?}"
        );
        assert!(
            !dummy_hits
                .values()
                .any(|a| matches!(a, SettingsAction::ToggleBluetooth(_))),
            "power toggle should be disabled under rfkill"
        );

        // 2. Transitioning power_busy disables power & discoverable toggles.
        let bt_turning_on = BluetoothState {
            available: true,
            powered: false,
            power_state: BluetoothPowerState::Enabling,
            power_busy: true,
            ..Default::default()
        };
        dummy_hits.clear();
        let enabling_nodes = bluetooth::build_bluetooth_page(
            &config.theme,
            &bt_turning_on,
            None,
            1.0,
            1.0,
            0,
            &mut dummy_id,
            &mut dummy_hits,
        );
        let mut enabling_texts = Vec::new();
        for n in &enabling_nodes {
            collect_texts(n, &mut enabling_texts);
        }
        assert!(enabling_texts.iter().any(|t| t == "Turning on…"));
        assert!(!dummy_hits
            .values()
            .any(|a| matches!(a, SettingsAction::ToggleBluetooth(_))));

        // 3. Powered adapter: unnamed BLE beacon filtered, non-owned discovery disables Stop Scan,
        //    Dismiss error, Discoverable toggle, Blocked/Unblock, connected-unpaired Trust/Remove,
        //    and Cancel button on Pairing busy device.
        let pairing_path = "/org/bluez/hci0/dev_11_11_11_11_11_11".to_string();
        let blocked_path = "/org/bluez/hci0/dev_22_22_22_22_22_22".to_string();
        let connected_unpaired_path = "/org/bluez/hci0/dev_33_33_33_33_33_33".to_string();
        let bt = BluetoothState {
            available: true,
            powered: true,
            power_state: BluetoothPowerState::On,
            discovering: true,
            discovery_owned: false,
            discoverable: false,
            last_error: Some("Adapter busy".to_string()),
            busy_device: Some((pairing_path.clone(), BluetoothBusyOp::Pairing)),
            devices: vec![
                BluetoothDevice {
                    object_path: "/org/bluez/hci0/dev_FF_EE_DD_CC_BB_AA".to_string(),
                    address: "FF:EE:DD:CC:BB:AA".to_string(),
                    name: "FF-EE-DD-CC-BB-AA".to_string(),
                    paired: false,
                    connected: false,
                    has_name: false,
                    ..Default::default()
                },
                BluetoothDevice {
                    object_path: pairing_path.clone(),
                    address: "11:11:11:11:11:11".to_string(),
                    name: "Mouse".to_string(),
                    paired: false,
                    connected: false,
                    has_name: true,
                    ..Default::default()
                },
                BluetoothDevice {
                    object_path: blocked_path.clone(),
                    address: "22:22:22:22:22:22".to_string(),
                    name: "Blocked Earbuds".to_string(),
                    paired: true,
                    blocked: true,
                    has_name: true,
                    ..Default::default()
                },
                BluetoothDevice {
                    object_path: connected_unpaired_path.clone(),
                    address: "33:33:33:33:33:33".to_string(),
                    name: "Temp Speaker".to_string(),
                    paired: false,
                    connected: true,
                    has_name: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mut direct_hits = HashMap::new();
        let mut next_id = 1;
        let nodes = bluetooth::build_bluetooth_page(
            &config.theme,
            &bt,
            None,
            1.0,
            1.0,
            1,
            &mut next_id,
            &mut direct_hits,
        );
        let mut texts = Vec::new();
        for n in &nodes {
            collect_texts(n, &mut texts);
        }
        assert!(
            !texts
                .iter()
                .any(|t| t == "FF:EE:DD:CC:BB:AA" || t == "FF-EE-DD-CC-BB-AA"),
            "unnamed BLE beacon should be filtered out: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Blocked"));
        assert!(texts.iter().any(|t| t == "Pairing…"));

        let dbus = DbusSnapshot { bluetooth: Arc::new(bt), ..Default::default() };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        assert!(hit_center(&view, &SettingsAction::ClearBluetoothError).is_some());
        assert!(hit_center(&view, &SettingsAction::SetBluetoothDiscoverable(true)).is_some());
        assert!(hit_center(&view, &SettingsAction::CancelBluetoothOp(pairing_path)).is_some());
        assert!(
            !view
                .content_hits
                .values()
                .any(|a| matches!(a, SettingsAction::ToggleBluetoothScan)),
            "Stop Scan should be disabled when another client owns discovery"
        );
        assert!(
            !view
                .content_hits
                .values()
                .any(|a| matches!(a, SettingsAction::SetBluetoothBlocked { .. })),
            "Unblock should be disabled while another device is busy"
        );

        // Once no device is busy, blocked device emits Unblock and connected-unpaired emits Trust/Remove.
        let mut bt_idle = (*dbus.bluetooth).clone();
        bt_idle.busy_device = None;
        let dbus_idle = DbusSnapshot { bluetooth: Arc::new(bt_idle), ..Default::default() };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus_idle,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(hit_center(
            &view,
            &SettingsAction::SetBluetoothBlocked { path: blocked_path, blocked: false }
        )
        .is_some());
        assert!(hit_center(
            &view,
            &SettingsAction::SetBluetoothTrusted {
                path: connected_unpaired_path.clone(),
                trusted: true
            }
        )
        .is_some());
        assert!(
            hit_center(&view, &SettingsAction::RemoveBluetooth(connected_unpaired_path)).is_some()
        );
    }

    #[test]
    fn sound_page_emits_device_volume_mute_and_stream_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Sound);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        // Unavailable state renders gracefully without panicking or exposing device actions.
        let unavailable = AudioState::default();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &unavailable,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(view.slider_rects.is_empty());

        let audio = AudioState {
            available: true,
            default_sink_name: Some("alsa_output.speakers".to_string()),
            default_source_name: Some("alsa_input.mic".to_string()),
            sinks: vec![
                AudioDevice {
                    id: 10,
                    name: "alsa_output.speakers".to_string(),
                    description: "Built-in Speakers".to_string(),
                    is_sink: true,
                    volume_pct: 75,
                    muted: false,
                    channels: 2,
                    ..Default::default()
                },
                AudioDevice {
                    id: 11,
                    name: "alsa_output.hdmi".to_string(),
                    description: "HDMI Audio".to_string(),
                    is_sink: true,
                    volume_pct: 100,
                    muted: false,
                    channels: 2,
                    ..Default::default()
                },
            ],
            sources: vec![AudioDevice {
                id: 20,
                name: "alsa_input.mic".to_string(),
                description: "Internal Microphone".to_string(),
                is_sink: false,
                volume_pct: 80,
                muted: true,
                channels: 1,
                ..Default::default()
            }],
            streams: vec![AudioDevice {
                id: 30,
                name: "firefox".to_string(),
                description: "Firefox".to_string(),
                is_sink: false,
                volume_pct: 60,
                muted: false,
                channels: 2,
                ..Default::default()
            }],
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::ToggleDropdown(DropdownId::SoundOutput),
            SettingsAction::ToggleDropdown(DropdownId::SoundInput),
            SettingsAction::SetAudioNodeMute { node_id: 10, muted: true },
            SettingsAction::SetAudioNodeMute { node_id: 20, muted: false },
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        for (dropdown_id, target) in [
            (
                DropdownId::SoundOutput,
                SettingsAction::SetDefaultAudioSink("alsa_output.speakers".to_string()),
            ),
            (
                DropdownId::SoundOutput,
                SettingsAction::SetDefaultAudioSink("alsa_output.hdmi".to_string()),
            ),
            (
                DropdownId::SoundInput,
                SettingsAction::SetDefaultAudioSource("alsa_input.mic".to_string()),
            ),
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &audio,
                &DesktopUiData::default(),
                &status,
                920,
                640,
                dropdown_id,
                &target,
            );
        }
        assert!(view.close_dropdown());
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let out_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::OutputVolume).then_some(*r))
            .expect("missing OutputVolume slider rect");
        let out_cy = out_rect.y + out_rect.height * 0.5;
        assert_eq!(
            view.slider_at(out_rect.x, out_cy),
            Some((SettingsSlider::OutputVolume, SettingsAction::SetOutputVolume(0)))
        );
        assert_eq!(
            view.slider_at(out_rect.x + out_rect.width - 0.1, out_cy),
            Some((SettingsSlider::OutputVolume, SettingsAction::SetOutputVolume(150)))
        );

        let in_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::InputVolume).then_some(*r))
            .expect("missing InputVolume slider rect");
        let in_cy = in_rect.y + in_rect.height * 0.5;
        assert_eq!(
            view.slider_at(in_rect.x, in_cy),
            Some((SettingsSlider::InputVolume, SettingsAction::SetInputVolume(0)))
        );
        assert_eq!(
            view.slider_at(in_rect.x + in_rect.width - 0.1, in_cy),
            Some((SettingsSlider::InputVolume, SettingsAction::SetInputVolume(150)))
        );

        // Scroll to the Applications card and verify stream actions are hittable within 920x640.
        if view.max_scroll > 0.0 {
            assert!(view.scroll_by(view.max_scroll));
            view.layout(
                &mut text,
                &config,
                &compositor,
                &dbus,
                &audio,
                &SystemAboutInfo::default(),
                &DesktopUiData::default(),
                &status,
                920,
                640,
                1.0,
            );
        }

        for target in [
            SettingsAction::SetAudioNodeVolume { node_id: 30, volume_pct: 50 },
            SettingsAction::SetAudioNodeVolume { node_id: 30, volume_pct: 70 },
            SettingsAction::SetAudioNodeMute { node_id: 30, muted: true },
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }

    #[test]
    fn users_about_page_renders_user_and_system_info() {
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let mut dbus = DbusSnapshot::default();
        dbus.firmware.available = true;
        let audio = AudioState::default();
        let about = SystemAboutInfo {
            username: "alice".to_string(),
            display_name: "Alice Example".to_string(),
            hostname: "tema-workstation".to_string(),
            os_name: "Arch Linux".to_string(),
            kernel: "6.12.4-arch1-1".to_string(),
            cpu_model: "AMD Ryzen 7 7840U".to_string(),
            memory_total: "31.2 GiB".to_string(),
            shell_version: "0.1.0".to_string(),
        };
        let desktop = DesktopUiData::default();

        let mut hits = HashMap::new();
        let nodes = pages::build_page_content(
            SettingsPage::UsersAbout,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            &mut hits,
        );
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::CopyToClipboard("tema-workstation".to_string())));
        assert!(hits.values().any(|a| {
            matches!(a, SettingsAction::CopyToClipboard(s) if s.contains("Hostname: tema-workstation") && s.contains('\n'))
        }));

        let mut texts = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut texts);
        }
        for expected in [
            "A",
            "Alice Example",
            "@alice",
            "Hostname",
            "tema-workstation",
            "Operating System",
            "Arch Linux",
            "Kernel",
            "6.12.4-arch1-1",
            "Processor",
            "AMD Ryzen 7 7840U",
            "Memory",
            "31.2 GiB",
            "Tema Shell",
            "0.1.0",
        ] {
            assert!(texts.iter().any(|t| t == expected), "missing {expected:?} in {texts:?}");
        }
        assert!(
            !texts.iter().any(|t| t == "Firmware Updates"),
            "Users & About should not render Firmware Updates: {texts:?}"
        );

        // Verify fallback monogram when display_name is blank and when both names are empty.
        let blank_display = SystemAboutInfo {
            username: "bob".to_string(),
            display_name: "   ".to_string(),
            ..Default::default()
        };
        let mut fallback_texts = Vec::new();
        let mut next_hit_id = 1_u64;
        let mut hits = HashMap::new();
        for node in &about::build_about_page(
            &config.theme,
            &blank_display,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        ) {
            collect_texts(node, &mut fallback_texts);
        }
        assert!(
            fallback_texts.iter().any(|t| t == "B"),
            "missing fallback B in {fallback_texts:?}"
        );

        let mut empty_texts = Vec::new();
        for node in &about::build_about_page(
            &config.theme,
            &SystemAboutInfo::default(),
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        ) {
            collect_texts(node, &mut empty_texts);
        }
        assert!(empty_texts.iter().any(|t| t == "?"), "missing fallback ? in {empty_texts:?}");

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::UsersAbout);
        let mut text = TextEngine::new();
        let status = SettingsStatus::default();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            &status,
            920,
            640,
            1.0,
        );
        assert!(view
            .content_layout
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { .. })));
    }

    #[test]
    fn power_page_emits_brightness_slider_and_power_profile_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Power);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData {
            outputs: vec![tema_ipc::Output {
                name: "eDP-1".to_string(),
                make: "BOE".to_string(),
                model: "Built-in".to_string(),
                description: String::new(),
                enabled: true,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                scale: 1.0,
                active_workspace: None,
                powered: true,
                modes: Vec::new(),
                mirror_of: None,
                supersample: None,
            }],
            selected_output: Some("eDP-1".to_string()),
            ..Default::default()
        };
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        // Empty/unavailable state renders fallback card cleanly with no sliders or hits.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(view.slider_rects.is_empty());
        assert!(!view
            .content_hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetPowerProfile(_))));

        let dbus = DbusSnapshot {
            battery: BatteryState {
                is_present: true,
                percentage: 72.4,
                status: BatteryStatus::Discharging,
                time_to_empty_secs: 5400,
                time_to_full_secs: 0,
                energy_rate_watts: None,
            },
            brightness: BrightnessState {
                device: Some("intel_backlight".to_string()),
                current: 500,
                max: 1000,
            },
            power_profile: PowerProfileState {
                available: true,
                active: "balanced".to_string(),
                profiles: vec![
                    "power-saver".to_string(),
                    "balanced".to_string(),
                    "performance".to_string(),
                ],
                performance_degraded: None,
            },
            ..Default::default()
        };

        // Power page no longer renders brightness sliders, only power profile / battery controls.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(
            view.slider_rects.is_empty(),
            "unexpected sliders on Power page: {:?}",
            view.slider_rects
        );

        for target in [
            SettingsAction::SetPowerProfile("power-saver".to_string()),
            SettingsAction::SetPowerProfile("balanced".to_string()),
            SettingsAction::SetPowerProfile("performance".to_string()),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        // Displays page renders the internal backlight slider when an internal output is selected.
        view.set_active_page(SettingsPage::Displays);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            900,
            1.0,
        );

        let brightness_rect = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::Brightness).then_some(*r))
            .expect("missing Brightness slider rect on Displays page");
        let brightness_cy = brightness_rect.y + brightness_rect.height * 0.5;
        assert_eq!(
            view.slider_at(brightness_rect.x, brightness_cy),
            Some((SettingsSlider::Brightness, SettingsAction::SetBrightnessPct(5)))
        );
        assert_eq!(
            view.slider_at(brightness_rect.x + brightness_rect.width - 0.1, brightness_cy),
            Some((SettingsSlider::Brightness, SettingsAction::SetBrightnessPct(100)))
        );
        assert_eq!(
            view.slider_value_for_x(
                SettingsSlider::Brightness,
                brightness_rect.x + brightness_rect.width * 0.5
            ),
            Some(SettingsAction::SetBrightnessPct(53))
        );
    }

    #[test]
    fn power_and_displays_pages_render_ddc_sliders_and_permission_hint() {
        use crate::ddc::{DdcDisplay, DDC_PERMISSION_HINT};

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Power);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();
        let dbus = DbusSnapshot {
            brightness: BrightnessState {
                device: Some("intel_backlight".to_string()),
                current: 500,
                max: 1000,
            },
            ..Default::default()
        };

        let ddc = DdcSnapshot {
            displays: vec![
                DdcDisplay {
                    connector: "DP-1".to_string(),
                    label: "LG UltraGear".to_string(),
                    i2c_bus: 4,
                    current: 60,
                    max_value: 100,
                    percent: 60,
                },
                DdcDisplay {
                    connector: "HDMI-A-1".to_string(),
                    label: "Dell U2723QE".to_string(),
                    i2c_bus: 5,
                    current: 128,
                    max_value: 255,
                    percent: 50,
                },
            ],
            permission_denied: true,
            permission_hint: Some(DDC_PERMISSION_HINT.to_string()),
        };
        view.set_ddc(ddc.clone());

        let compositor = CompositorUiData {
            outputs: vec![
                tema_ipc::Output {
                    name: "DP-1".to_string(),
                    make: "LG".to_string(),
                    model: "LG UltraGear".to_string(),
                    description: String::new(),
                    enabled: true,
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    refresh_mhz: 144_000,
                    scale: 1.0,
                    active_workspace: None,
                    powered: true,
                    modes: Vec::new(),
                    mirror_of: None,
                    supersample: None,
                },
                tema_ipc::Output {
                    name: "HDMI-A-1".to_string(),
                    make: "Dell".to_string(),
                    model: "Dell U2723QE".to_string(),
                    description: String::new(),
                    enabled: true,
                    x: 2560,
                    y: 0,
                    width: 3840,
                    height: 2160,
                    refresh_mhz: 60_000,
                    scale: 1.0,
                    active_workspace: None,
                    powered: true,
                    modes: Vec::new(),
                    mirror_of: None,
                    supersample: None,
                },
                tema_ipc::Output {
                    name: "eDP-1".to_string(),
                    make: "BOE".to_string(),
                    model: "Built-in".to_string(),
                    description: String::new(),
                    enabled: true,
                    x: 6400,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60_000,
                    scale: 1.0,
                    active_workspace: None,
                    powered: true,
                    modes: Vec::new(),
                    mirror_of: None,
                    supersample: None,
                },
                tema_ipc::Output {
                    name: "DP-2".to_string(),
                    make: "BenQ".to_string(),
                    model: "PD2705U".to_string(),
                    description: String::new(),
                    enabled: true,
                    x: 8320,
                    y: 0,
                    width: 3840,
                    height: 2160,
                    refresh_mhz: 60_000,
                    scale: 1.0,
                    active_workspace: None,
                    powered: true,
                    modes: Vec::new(),
                    mirror_of: None,
                    supersample: None,
                },
            ],
            selected_output: Some("DP-1".to_string()),
            ..Default::default()
        };

        // Power page renders neither DDC sliders, internal backlight, nor permission hint.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            800,
            1.0,
        );
        assert!(
            view.slider_rects.is_empty(),
            "unexpected sliders on Power page: {:?}",
            view.slider_rects
        );

        let mut power_hits = HashMap::new();
        let mut power_dropdowns = HashMap::new();
        let mut next_hit_id = 1;
        let power_nodes = power::build_power_page(
            &config.theme,
            &dbus.battery,
            &dbus.power_profile,
            &compositor.settings,
            &config.power,
            &dbus.upower_root,
            dbus.power_capabilities,
            None,
            1.0,
            1.0,
            None,
            &mut power_dropdowns,
            &mut next_hit_id,
            &mut power_hits,
        );
        let mut power_texts = Vec::new();
        for node in &power_nodes {
            collect_texts(node, &mut power_texts);
        }
        for absent in ["LG UltraGear", "Dell U2723QE", DDC_PERMISSION_HINT] {
            assert!(
                !power_texts.iter().any(|t| t == absent),
                "unexpected {absent:?} on Power page: {power_texts:?}"
            );
        }

        // Displays page: matching external output DP-1 renders DdcBrightness(0) slider, not Brightness.
        view.set_active_page(SettingsPage::Displays);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            900,
            1.0,
        );
        assert!(
            !view
                .slider_rects
                .iter()
                .any(|(s, _)| *s == SettingsSlider::Brightness),
            "unexpected internal Brightness slider for external DP-1"
        );
        let disp_ddc0 = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::DdcBrightness(0)).then_some(*r))
            .expect("missing DdcBrightness(0) slider rect on Displays page for DP-1");
        assert_eq!(
            view.slider_at(disp_ddc0.x, disp_ddc0.y + disp_ddc0.height * 0.5),
            Some((
                SettingsSlider::DdcBrightness(0),
                SettingsAction::SetDdcBrightnessPct { connector: "DP-1".to_string(), percent: 0 },
            ))
        );
        assert_eq!(
            view.slider_value_for_x(
                SettingsSlider::DdcBrightness(0),
                disp_ddc0.x + disp_ddc0.width * 0.5
            ),
            Some(SettingsAction::SetDdcBrightnessPct {
                connector: "DP-1".to_string(),
                percent: 50,
            })
        );
        assert_eq!(
            view.slider_value_for_x(
                SettingsSlider::DdcBrightness(0),
                disp_ddc0.x + disp_ddc0.width * 0.75
            ),
            Some(SettingsAction::SetDdcBrightnessPct {
                connector: "DP-1".to_string(),
                percent: 75,
            })
        );

        // Displays page: matching external output HDMI-A-1 renders DdcBrightness(1) slider.
        let mut hdmi_comp = compositor.clone();
        hdmi_comp.selected_output = Some("HDMI-A-1".to_string());
        view.layout(
            &mut text,
            &config,
            &hdmi_comp,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            900,
            1.0,
        );
        let disp_ddc1 = view
            .slider_rects
            .iter()
            .find_map(|(s, r)| (*s == SettingsSlider::DdcBrightness(1)).then_some(*r))
            .expect("missing DdcBrightness(1) slider rect on Displays page for HDMI-A-1");
        assert_eq!(
            view.slider_at(
                disp_ddc1.x + disp_ddc1.width - 0.1,
                disp_ddc1.y + disp_ddc1.height * 0.5
            ),
            Some((
                SettingsSlider::DdcBrightness(1),
                SettingsAction::SetDdcBrightnessPct {
                    connector: "HDMI-A-1".to_string(),
                    percent: 100,
                },
            ))
        );
        assert_eq!(
            slider_value_from_ratio(SettingsSlider::DdcBrightness(5), 0.5, &["DP-1".into()]),
            None
        );

        // Displays page: external output DP-2 without DDC match shows EACCES permission hint.
        let denied_only = DdcSnapshot {
            displays: Vec::new(),
            permission_denied: true,
            permission_hint: None,
        };
        let mut ext_comp = compositor.clone();
        ext_comp.selected_output = Some("DP-2".to_string());
        let mut ext_hits = HashMap::new();
        let mut ext_dropdowns = HashMap::new();
        let mut next_hit_id = 1;
        let ext_nodes = displays::build_displays_page(
            &config.theme,
            &ext_comp,
            &dbus.brightness,
            &denied_only,
            None,
            1.0,
            1.0,
            None,
            &mut ext_dropdowns,
            &mut next_hit_id,
            &mut ext_hits,
        );
        let mut ext_texts = Vec::new();
        for node in &ext_nodes {
            collect_texts(node, &mut ext_texts);
        }
        assert!(
            ext_texts.iter().any(|t| t == DDC_PERMISSION_HINT),
            "expected EACCES permission hint for external DP-2: {ext_texts:?}"
        );

        // Displays page: internal output eDP-1 never shows the DDC permission hint,
        // and shows internal Backlight slider when brightness.device is present.
        let mut edp_comp = compositor;
        edp_comp.selected_output = Some("eDP-1".to_string());
        let mut edp_hits = HashMap::new();
        let mut edp_dropdowns = HashMap::new();
        let mut next_hit_id = 1;
        let edp_nodes = displays::build_displays_page(
            &config.theme,
            &edp_comp,
            &dbus.brightness,
            &denied_only,
            None,
            1.0,
            1.0,
            None,
            &mut edp_dropdowns,
            &mut next_hit_id,
            &mut edp_hits,
        );
        let mut edp_texts = Vec::new();
        for node in &edp_nodes {
            collect_texts(node, &mut edp_texts);
        }
        assert!(
            !edp_texts.iter().any(|t| t == DDC_PERMISSION_HINT),
            "unexpected DDC permission hint for internal eDP-1: {edp_texts:?}"
        );
        assert!(
            edp_texts
                .iter()
                .any(|t| t == "Backlight: intel_backlight (5%–100%)"),
            "missing internal backlight subtitle for eDP-1: {edp_texts:?}"
        );
    }

    #[test]
    fn notifications_page_emits_dnd_action_and_degrades_gracefully_offline() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Notifications);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        // Offline DND renders gracefully without SetDnd hits.
        let offline = DesktopUiData {
            dnd: None,
            default_apps: DefaultAppsState::default(),
            notification_apps: Vec::new(),
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &offline,
            &status,
            920,
            640,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::SetDnd(true)).is_none());
        assert!(hit_center(&view, &SettingsAction::SetDnd(false)).is_none());

        let online = DesktopUiData {
            dnd: Some(false),
            default_apps: DefaultAppsState::default(),
            notification_apps: Vec::new(),
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &online,
            &status,
            920,
            640,
            1.0,
        );
        let (cx, cy) = hit_center(&view, &SettingsAction::SetDnd(true))
            .expect("missing hit rect for SetDnd(true)");
        assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for SetDnd(true): {cx}");
        assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for SetDnd(true): {cy}");
        assert_eq!(view.hit_test(cx, cy), Some(SettingsAction::SetDnd(true)));
    }

    #[test]
    fn notifications_page_exposes_all_controls_online_and_keeps_persistent_controls_offline() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Notifications);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        let persistent_targets = vec![
            SettingsAction::SetNotificationsEnabled(false),
            SettingsAction::SetNotificationsSilenceInFullscreen(true),
            SettingsAction::SetNotificationsCriticalBypassDnd(false),
            SettingsAction::ToggleDropdown(DropdownId::NotificationPosition),
            SettingsAction::SetNotificationsMonitor(NotificationMonitor::Primary),
            SettingsAction::SetNotificationsMonitor(NotificationMonitor::Focused),
            SettingsAction::SetNotificationsWidth(300),
            SettingsAction::SetNotificationsWidth(360),
            SettingsAction::SetNotificationsWidth(420),
            SettingsAction::SetNotificationsMaxVisible(2),
            SettingsAction::SetNotificationsMaxVisible(4),
            SettingsAction::SetNotificationsMaxVisible(6),
            SettingsAction::SetNotificationsMaxVisible(8),
            SettingsAction::SetNotificationsShowCountdown(false),
            SettingsAction::SetNotificationsHideBody(true),
            SettingsAction::SetNotificationsLockScreen(LockScreenNotificationMode::Off),
            SettingsAction::SetNotificationsLockScreen(LockScreenNotificationMode::Private),
            SettingsAction::SetNotificationsLockScreen(LockScreenNotificationMode::Full),
            SettingsAction::ToggleDropdown(DropdownId::NotificationLowTimeout),
            SettingsAction::ToggleDropdown(DropdownId::NotificationNormalTimeout),
            SettingsAction::SetNotificationsPauseOnHover(false),
            SettingsAction::SetNotificationsHistoryLimit(0),
            SettingsAction::SetNotificationsHistoryLimit(20),
            SettingsAction::SetNotificationsHistoryLimit(50),
            SettingsAction::SetNotificationsHistoryLimit(100),
        ];

        let dropdown_targets = [
            (
                DropdownId::NotificationPosition,
                SettingsAction::SetNotificationsPosition(NotificationPosition::Auto),
            ),
            (
                DropdownId::NotificationPosition,
                SettingsAction::SetNotificationsPosition(NotificationPosition::TopRight),
            ),
            (
                DropdownId::NotificationPosition,
                SettingsAction::SetNotificationsPosition(NotificationPosition::TopLeft),
            ),
            (
                DropdownId::NotificationPosition,
                SettingsAction::SetNotificationsPosition(NotificationPosition::TopCenter),
            ),
            (
                DropdownId::NotificationPosition,
                SettingsAction::SetNotificationsPosition(NotificationPosition::BottomRight),
            ),
            (
                DropdownId::NotificationPosition,
                SettingsAction::SetNotificationsPosition(NotificationPosition::BottomLeft),
            ),
            (
                DropdownId::NotificationPosition,
                SettingsAction::SetNotificationsPosition(NotificationPosition::BottomCenter),
            ),
            (
                DropdownId::NotificationLowTimeout,
                SettingsAction::SetNotificationsTimeoutLowMs(2_000),
            ),
            (
                DropdownId::NotificationLowTimeout,
                SettingsAction::SetNotificationsTimeoutLowMs(4_000),
            ),
            (
                DropdownId::NotificationLowTimeout,
                SettingsAction::SetNotificationsTimeoutLowMs(6_000),
            ),
            (
                DropdownId::NotificationLowTimeout,
                SettingsAction::SetNotificationsTimeoutLowMs(10_000),
            ),
            (DropdownId::NotificationLowTimeout, SettingsAction::SetNotificationsTimeoutLowMs(0)),
            (
                DropdownId::NotificationNormalTimeout,
                SettingsAction::SetNotificationsTimeoutNormalMs(3_000),
            ),
            (
                DropdownId::NotificationNormalTimeout,
                SettingsAction::SetNotificationsTimeoutNormalMs(5_000),
            ),
            (
                DropdownId::NotificationNormalTimeout,
                SettingsAction::SetNotificationsTimeoutNormalMs(8_000),
            ),
            (
                DropdownId::NotificationNormalTimeout,
                SettingsAction::SetNotificationsTimeoutNormalMs(10_000),
            ),
            (
                DropdownId::NotificationNormalTimeout,
                SettingsAction::SetNotificationsTimeoutNormalMs(0),
            ),
        ];

        // Offline: DND and SendTestNotification have no hits, while all 13 persistent controls do.
        let offline = DesktopUiData {
            dnd: None,
            default_apps: DefaultAppsState::default(),
            notification_apps: Vec::new(),
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &offline,
            &status,
            920,
            1600,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::SetDnd(true)).is_none());
        assert!(hit_center(&view, &SettingsAction::SetDnd(false)).is_none());
        assert!(hit_center(&view, &SettingsAction::SendTestNotification).is_none());
        for target in &persistent_targets {
            let (cx, cy) = hit_center(&view, target)
                .unwrap_or_else(|| panic!("offline: missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 1600.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target.clone()));
        }
        for (dropdown_id, target) in &dropdown_targets {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &AudioState::default(),
                &offline,
                &status,
                920,
                1600,
                *dropdown_id,
                target,
            );
        }
        assert!(view.close_dropdown());

        // Online: SetDnd(true), SendTestNotification, and all 13 persistent controls have valid hits.
        let online = DesktopUiData {
            dnd: Some(false),
            default_apps: DefaultAppsState::default(),
            notification_apps: Vec::new(),
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &online,
            &status,
            920,
            1600,
            1.0,
        );
        for target in [SettingsAction::SetDnd(true), SettingsAction::SendTestNotification]
            .into_iter()
            .chain(persistent_targets)
        {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("online: missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 1600.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
        for (dropdown_id, target) in &dropdown_targets {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &AudioState::default(),
                &online,
                &status,
                920,
                1600,
                *dropdown_id,
                target,
            );
        }
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CloseDropdown));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);
    }

    #[test]
    fn notifications_page_per_app_rules_and_add_app_modal() {
        use {crate::config::NotificationAppMode, xkbcommon::xkb::keysyms};

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Notifications);
        let mut text = TextEngine::new();
        let mut config = ShellConfig::default();
        config.notifications.app_rules = vec![
            NotificationAppRule {
                app_name: "Firefox".into(),
                mode: NotificationAppMode::Default,
                bypass_dnd: true,
                sound: None,
            },
            NotificationAppRule {
                app_name: "Slack".into(),
                mode: NotificationAppMode::Silent,
                bypass_dnd: false,
                sound: None,
            },
        ];
        let desktop = DesktopUiData {
            dnd: Some(false),
            default_apps: DefaultAppsState::default(),
            notification_apps: vec![
                "firefox".into(), // case-insensitive duplicate of configured "Firefox"
                "Signal".into(),
            ],
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &SettingsStatus::default(),
            920,
            2400,
            1.0,
        );

        let expected_hits = [
            SettingsAction::OpenAddNotificationAppModal,
            // Configured "Firefox" (Default, bypass_dnd = true) -> mode pills, Bypass DND toggle, Reset
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Firefox".into(),
                mode: NotificationAppMode::Silent,
                bypass_dnd: true,
                sound: None,
            }),
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Firefox".into(),
                mode: NotificationAppMode::Blocked,
                bypass_dnd: true,
                sound: None,
            }),
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Firefox".into(),
                mode: NotificationAppMode::Default,
                bypass_dnd: false,
                sound: None,
            }),
            SettingsAction::RemoveNotificationAppRule("Firefox".into()),
            // Seen-only "Signal" (unconfigured Default, bypass_dnd = false) -> mode pills + Bypass DND, no Reset
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Signal".into(),
                mode: NotificationAppMode::Blocked,
                bypass_dnd: false,
                sound: None,
            }),
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Signal".into(),
                mode: NotificationAppMode::Default,
                bypass_dnd: true,
                sound: None,
            }),
            // Configured "Slack" (Silent) -> Reset exists, Bypass DND hidden
            SettingsAction::RemoveNotificationAppRule("Slack".into()),
        ];

        for target in expected_hits {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 2400.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        // Unconfigured seen app "Signal" does not emit Reset; Silent "Slack" hides Bypass DND.
        assert!(hit_center(&view, &SettingsAction::RemoveNotificationAppRule("Signal".into()))
            .is_none());
        assert!(hit_center(
            &view,
            &SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Slack".into(),
                mode: NotificationAppMode::Silent,
                bypass_dnd: true,
                sound: None,
            }),
        )
        .is_none());
        // Case-insensitive duplicate "firefox" did not create a second entry.
        assert!(hit_center(&view, &SettingsAction::RemoveNotificationAppRule("firefox".into()))
            .is_none());

        // Add App modal keyboard flow + layout hits.
        let no_mods = KeyModifiers::default();
        view.open_add_notification_app_modal();
        assert_eq!(view.add_notification_app_input(), Some(""));
        for ch in "Firefox".chars() {
            let s = ch.to_string();
            assert_eq!(view.handle_key(ch as u32, &s, no_mods), SettingsKeyOutcome::Redraw);
        }
        assert_eq!(view.add_notification_app_input(), Some("Firefox"));
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitAddNotificationApp)
        );

        view.set_modal_error(Some("Enter an application name".into()));
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &SettingsStatus::default(),
            920,
            640,
            1.0,
        );
        let add_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| {
                (*id != HIT_MODAL_BACKDROP && *act == SettingsAction::SubmitAddNotificationApp)
                    .then_some(*id)
            })
            .expect("missing Add button hit in AddNotificationApp modal");
        let add_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == add_id)
            .expect("missing Add hit rect")
            .rect;
        assert_eq!(
            view.hit_test(add_rect.x + add_rect.width * 0.5, add_rect.y + add_rect.height * 0.5),
            Some(SettingsAction::SubmitAddNotificationApp)
        );
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CancelModal));

        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
        assert_eq!(view.add_notification_app_input(), None);
    }

    #[test]
    fn notifications_page_sound_controls_and_custom_file_modal() {
        use {
            crate::config::{NotificationAppMode, NotificationSoundPreset},
            std::path::PathBuf,
            xkbcommon::xkb::keysyms,
        };

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Notifications);
        let mut text = TextEngine::new();
        let mut config = ShellConfig::default();
        config.notifications.app_rules = vec![NotificationAppRule {
            app_name: "Firefox".into(),
            mode: NotificationAppMode::Default,
            bypass_dnd: false,
            sound: None,
        }];
        let status = SettingsStatus::default();

        let persistent_sound_targets = [
            SettingsAction::SetNotificationsSoundEnabled(false),
            SettingsAction::SetNotificationsSoundPreset(NotificationSoundPreset::Subtle),
            SettingsAction::SetNotificationsSoundPreset(NotificationSoundPreset::Chime),
            SettingsAction::SetNotificationsSoundPreset(NotificationSoundPreset::Pop),
            SettingsAction::SetNotificationsSoundPreset(NotificationSoundPreset::Custom),
            SettingsAction::SetNotificationsSoundVolume(25),
            SettingsAction::SetNotificationsSoundVolume(50),
            SettingsAction::SetNotificationsSoundVolume(70),
            SettingsAction::SetNotificationsSoundVolume(100),
            // Per-app Sound pill toggles sound: Some(false) when currently None.
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Firefox".into(),
                mode: NotificationAppMode::Default,
                bypass_dnd: false,
                sound: Some(false),
            }),
        ];

        // Offline: Preview Sound has no hit, persistent sound controls and per-app Sound toggle do.
        let offline = DesktopUiData {
            dnd: None,
            default_apps: DefaultAppsState::default(),
            notification_apps: Vec::new(),
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &offline,
            &status,
            920,
            2400,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::PreviewNotificationSound).is_none());
        assert!(hit_center(&view, &SettingsAction::OpenNotificationSoundFileModal).is_none());
        for target in &persistent_sound_targets {
            let (cx, cy) = hit_center(&view, target)
                .unwrap_or_else(|| panic!("offline: missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 2400.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target.clone()));
        }

        // Online + Custom preset without file: Preview Sound + Set Path visible, Clear hidden.
        let online = DesktopUiData {
            dnd: Some(false),
            default_apps: DefaultAppsState::default(),
            notification_apps: Vec::new(),
            ..Default::default()
        };
        config.notifications.sound_preset = NotificationSoundPreset::Custom;
        config.notifications.app_rules[0].sound = Some(false);
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &online,
            &status,
            920,
            2400,
            1.0,
        );
        for target in [
            SettingsAction::PreviewNotificationSound,
            SettingsAction::OpenNotificationSoundFileModal,
            // Per-app Sound pill toggles back to None when currently Some(false).
            SettingsAction::SetNotificationAppRule(NotificationAppRule {
                app_name: "Firefox".into(),
                mode: NotificationAppMode::Default,
                bypass_dnd: false,
                sound: None,
            }),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("online custom: missing hit rect for {target:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
        assert!(hit_center(&view, &SettingsAction::SetNotificationsSoundFile(None)).is_none());

        // Custom preset with file set exposes Clear button.
        config.notifications.sound_file = Some(PathBuf::from("/tmp/chime.ogg"));
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &online,
            &status,
            920,
            2400,
            1.0,
        );
        let (clear_x, clear_y) =
            hit_center(&view, &SettingsAction::SetNotificationsSoundFile(None))
                .expect("missing Clear hit rect when sound_file is set");
        assert_eq!(
            view.hit_test(clear_x, clear_y),
            Some(SettingsAction::SetNotificationsSoundFile(None))
        );

        // Custom file modal open / type / submit / error / escape flow.
        let no_mods = KeyModifiers::default();
        view.open_notification_sound_file_modal(Some("/tmp/chime.ogg"));
        assert_eq!(view.notification_sound_file_input(), Some("/tmp/chime.ogg"));
        view.open_notification_sound_file_modal(None);
        assert_eq!(view.notification_sound_file_input(), Some(""));
        for ch in "/tmp/pop.wav".chars() {
            let s = ch.to_string();
            assert_eq!(view.handle_key(ch as u32, &s, no_mods), SettingsKeyOutcome::Redraw);
        }
        assert_eq!(view.notification_sound_file_input(), Some("/tmp/pop.wav"));
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitNotificationSoundFile)
        );

        view.set_modal_error(Some("Enter an audio file path".into()));
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &online,
            &status,
            920,
            640,
            1.0,
        );
        let save_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| {
                (*id != HIT_MODAL_BACKDROP && *act == SettingsAction::SubmitNotificationSoundFile)
                    .then_some(*id)
            })
            .expect("missing Save button hit in SetNotificationSoundFile modal");
        let save_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == save_id)
            .expect("missing Save hit rect")
            .rect;
        assert_eq!(
            view.hit_test(
                save_rect.x + save_rect.width * 0.5,
                save_rect.y + save_rect.height * 0.5
            ),
            Some(SettingsAction::SubmitNotificationSoundFile)
        );
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CancelModal));

        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
        assert_eq!(view.notification_sound_file_input(), None);
    }

    #[test]
    fn default_apps_page_emits_default_app_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::DefaultApps);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        // Empty candidate list renders gracefully without SetDefaultApp hits.
        let empty = DesktopUiData {
            dnd: None,
            default_apps: DefaultAppsState {
                categories: vec![(DefaultAppCategory::FileManager, None, Vec::new())],
            },
            notification_apps: Vec::new(),
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &empty,
            &status,
            920,
            640,
            1.0,
        );
        assert!(view.content_hits.is_empty());

        let desktop = DesktopUiData {
            dnd: Some(false),
            default_apps: DefaultAppsState {
                categories: vec![
                    (
                        DefaultAppCategory::WebBrowser,
                        Some("firefox.desktop".to_string()),
                        vec![
                            DefaultAppCandidate {
                                desktop_id: "chromium.desktop".to_string(),
                                name: "Chromium".to_string(),
                            },
                            DefaultAppCandidate {
                                desktop_id: "firefox.desktop".to_string(),
                                name: "Firefox".to_string(),
                            },
                        ],
                    ),
                    (
                        DefaultAppCategory::TextEditor,
                        None,
                        vec![DefaultAppCandidate {
                            desktop_id: "helix.desktop".to_string(),
                            name: "Helix".to_string(),
                        }],
                    ),
                ],
            },
            notification_apps: Vec::new(),
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &status,
            920,
            640,
            1.0,
        );

        for target in [
            SettingsAction::ToggleDropdown(DropdownId::DefaultApp(DefaultAppCategory::WebBrowser)),
            SettingsAction::ToggleDropdown(DropdownId::DefaultApp(DefaultAppCategory::TextEditor)),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing trigger hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        for (category, desktop_id) in [
            (DefaultAppCategory::WebBrowser, "chromium.desktop"),
            (DefaultAppCategory::WebBrowser, "firefox.desktop"),
            (DefaultAppCategory::TextEditor, "helix.desktop"),
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &AudioState::default(),
                &desktop,
                &status,
                920,
                640,
                DropdownId::DefaultApp(category),
                &SettingsAction::SetDefaultApp { category, desktop_id: desktop_id.to_string() },
            );
        }
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CloseDropdown));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);
    }

    #[test]
    fn datetime_page_emits_ntp_timezone_and_clock_format_actions() {
        // Recursive clock format lookup handles left/center/right and nested pills.
        let empty_bar = BarConfig {
            left: vec![],
            center: vec![],
            right: vec![],
            ..Default::default()
        };
        assert_eq!(find_bar_clock_format(&empty_bar), None);

        let nested_bar = BarConfig {
            left: vec![BarModule::Tray],
            center: vec![BarModule::Pill {
                spacing: 8,
                children: vec![BarModule::Clock { format: "%a %H:%M".to_string() }],
            }],
            right: vec![BarModule::Clock { format: "%I:%M %p".to_string() }],
            ..Default::default()
        };
        assert_eq!(find_bar_clock_format(&nested_bar), Some("%a %H:%M"));

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::DateTime);
        let mut text = TextEngine::new();
        let mut config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        // Unavailable timedate1 renders gracefully without NTP or timezone hits, while clock format remains available.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::SetNtp(true)).is_none());
        assert!(hit_center(&view, &SettingsAction::SetNtp(false)).is_none());
        assert!(hit_center(&view, &SettingsAction::ToggleDropdown(DropdownId::Timezone)).is_none());
        assert!(hit_center(&view, &SettingsAction::SetTimezone("UTC".to_string())).is_none());
        for fmt in ["%H:%M", "%I:%M %p"] {
            let target = SettingsAction::SetBarClockFormat(fmt.to_string());
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing clock format hit rect for {fmt}"));
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        // Custom clock format renders a muted Custom subtitle.
        config.bar = nested_bar;
        let mut custom_hits = HashMap::new();
        let custom_nodes = pages::build_page_content(
            SettingsPage::DateTime,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut custom_hits,
        );
        let mut custom_texts = Vec::new();
        for node in &custom_nodes {
            collect_texts(node, &mut custom_texts);
        }
        assert!(
            custom_texts.iter().any(|t| t == "Custom: %a %H:%M"),
            "missing custom clock subtitle in {custom_texts:?}"
        );

        // Available timedate1 exposes NTP toggle, error banner, clock formats, and timezone pills (including non-common active tz).
        config.bar = BarConfig::default();
        let dbus = DbusSnapshot {
            datetime: DateTimeState {
                available: true,
                ntp: false,
                timezone: "Australia/Sydney".to_string(),
                last_error: Some("Polkit authorization dismissed".to_string()),
            },
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let mut available_texts = Vec::new();
        let mut available_hits = HashMap::new();
        for node in &pages::build_page_content(
            SettingsPage::DateTime,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut available_hits,
        ) {
            collect_texts(node, &mut available_texts);
        }
        assert!(
            available_texts
                .iter()
                .any(|t| t == "Polkit authorization dismissed"),
            "missing datetime error text in {available_texts:?}"
        );
        assert!(
            available_texts.iter().any(|t| t == "Australia/Sydney"),
            "missing current timezone text in {available_texts:?}"
        );

        for target in [
            SettingsAction::SetNtp(true),
            SettingsAction::SetBarClockFormat("%H:%M".to_string()),
            SettingsAction::SetBarClockFormat("%I:%M %p".to_string()),
            SettingsAction::ToggleDropdown(DropdownId::Timezone),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        for tz in [
            "UTC",
            "Europe/Paris",
            "Europe/London",
            "America/New_York",
            "America/Los_Angeles",
            "Asia/Tokyo",
            "Australia/Sydney",
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &AudioState::default(),
                &DesktopUiData::default(),
                &status,
                920,
                640,
                DropdownId::Timezone,
                &SettingsAction::SetTimezone(tz.to_string()),
            );
        }
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CloseDropdown));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);
    }

    #[test]
    fn power_page_emits_idle_timeout_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Power);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut compositor = CompositorUiData::default();
        compositor.settings.idle_screen_blank_secs = Some(45);
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let mut texts = Vec::new();
        let mut dummy_hits = HashMap::new();
        for node in &pages::build_page_content(
            SettingsPage::Power,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut dummy_hits,
        ) {
            collect_texts(node, &mut texts);
        }
        assert!(
            texts
                .iter()
                .any(|t| t == "No battery or power profile controls detected."),
            "missing hardware-detection notice in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Idle & Sleep"),
            "missing Idle & Sleep header in {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Custom: 45s"), "missing custom subtitle in {texts:?}");

        for target in [
            SettingsAction::SetIdleScreenBlank(None),
            SettingsAction::SetIdleScreenBlank(Some(120)),
            SettingsAction::SetIdleScreenBlank(Some(300)),
            SettingsAction::SetIdleScreenBlank(Some(600)),
            SettingsAction::SetIdleScreenBlank(Some(900)),
            SettingsAction::SetIdleLock(None),
            SettingsAction::SetIdleLock(Some(300)),
            SettingsAction::SetIdleLock(Some(600)),
            SettingsAction::SetIdleLock(Some(900)),
            SettingsAction::SetIdleLock(Some(1800)),
            SettingsAction::SetIdleSuspend(None),
            SettingsAction::SetIdleSuspend(Some(900)),
            SettingsAction::SetIdleSuspend(Some(1800)),
            SettingsAction::SetIdleSuspend(Some(3600)),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 640.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }
    }

    #[test]
    fn keyboard_page_emits_layout_variant_options_and_repeat_actions() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Keyboard);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut compositor = CompositorUiData::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );

        for target in [
            SettingsAction::ToggleDropdown(DropdownId::KeyboardLayout),
            SettingsAction::ToggleDropdown(DropdownId::KeyboardVariant),
            SettingsAction::SetKeyboardOptions(String::new()),
            SettingsAction::SetKeyboardOptions("ctrl:nocaps".to_string()),
            SettingsAction::SetKeyboardOptions("caps:escape".to_string()),
            SettingsAction::SetKeyboardOptions("ctrl:swapcaps".to_string()),
            SettingsAction::SetKeyboardRepeatRate(15),
            SettingsAction::SetKeyboardRepeatRate(25),
            SettingsAction::SetKeyboardRepeatRate(35),
            SettingsAction::SetKeyboardRepeatRate(50),
            SettingsAction::SetKeyboardRepeatDelay(150),
            SettingsAction::SetKeyboardRepeatDelay(250),
            SettingsAction::SetKeyboardRepeatDelay(400),
            SettingsAction::SetKeyboardRepeatDelay(600),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert!(cx >= 0.0 && cx < 920.0, "x out of bounds for {target:?}: {cx}");
            assert!(cy >= 0.0 && cy < 1200.0, "y out of bounds for {target:?}: {cy}");
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        for (dropdown_id, target) in [
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("us".to_string())),
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("fr".to_string())),
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("gb".to_string())),
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("de".to_string())),
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("es".to_string())),
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("it".to_string())),
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("ch".to_string())),
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("ca".to_string())),
            (DropdownId::KeyboardVariant, SettingsAction::SetKeyboardVariant(String::new())),
            (DropdownId::KeyboardVariant, SettingsAction::SetKeyboardVariant("intl".to_string())),
            (
                DropdownId::KeyboardVariant,
                SettingsAction::SetKeyboardVariant("nodeadkeys".to_string()),
            ),
            (DropdownId::KeyboardVariant, SettingsAction::SetKeyboardVariant("dvorak".to_string())),
            (
                DropdownId::KeyboardVariant,
                SettingsAction::SetKeyboardVariant("colemak".to_string()),
            ),
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &DbusSnapshot::default(),
                &AudioState::default(),
                &DesktopUiData::default(),
                &status,
                920,
                1200,
                dropdown_id,
                &target,
            );
        }
        assert!(view.close_dropdown());

        // Custom layout, variant, options, and repeat values render custom options/subtitles.
        compositor.settings.keyboard_layout = "jp".to_string();
        compositor.settings.keyboard_variant = "kana".to_string();
        compositor.settings.keyboard_options = "compose:ralt".to_string();
        compositor.settings.keyboard_repeat_rate = 40;
        compositor.settings.keyboard_repeat_delay = 300;
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );

        for (dropdown_id, target) in [
            (DropdownId::KeyboardLayout, SettingsAction::SetKeyboardLayout("jp".to_string())),
            (DropdownId::KeyboardVariant, SettingsAction::SetKeyboardVariant("kana".to_string())),
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &DbusSnapshot::default(),
                &AudioState::default(),
                &DesktopUiData::default(),
                &status,
                920,
                1200,
                dropdown_id,
                &target,
            );
        }
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CloseDropdown));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);

        let mut custom_hits = HashMap::new();
        let custom_nodes = pages::build_page_content(
            SettingsPage::Keyboard,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut custom_hits,
        );
        let mut custom_texts = Vec::new();
        for node in &custom_nodes {
            collect_texts(node, &mut custom_texts);
        }
        for expected in ["jp", "kana", "Custom: compose:ralt", "Custom: 40/s", "Custom: 300 ms"] {
            assert!(
                custom_texts.iter().any(|t| t == expected),
                "missing custom keyboard text {expected:?} in {custom_texts:?}"
            );
        }
    }

    #[test]
    fn bluetooth_pairing_modal_renders_passkey_and_handles_confirm_cancel_keys() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();
        let no_mods = KeyModifiers::default();

        fn modal_btn_center(view: &SettingsView, action: &SettingsAction) -> (f32, f32) {
            let hit_id = view
                .modal_hits
                .iter()
                .find_map(|(id, act)| (*id != HIT_MODAL_BACKDROP && act == action).then_some(*id))
                .unwrap_or_else(|| panic!("missing modal button hit for {action:?}"));
            let hr = view
                .modal_layout
                .hit_rects
                .iter()
                .find(|hr| hr.id == hit_id)
                .expect("missing modal hit rect");
            (hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5)
        }

        // 1. ConfirmPasskey renders 6-digit passkey and handles Confirm/Cancel/Escape/Enter.
        let confirm_prompt = BluetoothPairingPrompt {
            request_id: 11,
            device_path: "/org/bluez/hci0/dev_11_22_33_44_55_66".to_string(),
            device_name: "Keychron K2".to_string(),
            kind: BluetoothPairingKind::ConfirmPasskey(42),
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&confirm_prompt)));
        // Same request_id is a no-op.
        assert!(!view.sync_bluetooth_pairing_modal(Some(&confirm_prompt)));

        let dbus_confirm = DbusSnapshot {
            bluetooth: Arc::new(BluetoothState {
                pending_pairing: Some(confirm_prompt.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus_confirm,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let modal_tree = widgets::build_bluetooth_pairing_modal(
            &config.theme,
            &confirm_prompt,
            &TextInput::new(32),
            None,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            &mut HashMap::new(),
        );
        let mut texts = Vec::new();
        collect_texts(&modal_tree, &mut texts);
        for expected in [
            "Bluetooth Pairing",
            "Keychron K2",
            "000042",
            "Does this code match the device?",
            "Cancel",
            "Confirm",
        ] {
            assert!(texts.iter().any(|t| t == expected), "missing {expected:?} in {texts:?}");
        }

        // Backdrop and buttons route to CancelBluetoothPairing / ConfirmBluetoothPairing.
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CancelBluetoothPairing(11)));
        for action in [
            SettingsAction::CancelBluetoothPairing(11),
            SettingsAction::ConfirmBluetoothPairing { request_id: 11, pin: None },
        ] {
            let (cx, cy) = modal_btn_center(&view, &action);
            assert_eq!(view.hit_test(cx, cy), Some(action));
        }

        // Enter confirms and closes modal.
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::ConfirmBluetoothPairing {
                request_id: 11,
                pin: None,
            })
        );
        assert!(view.modal().is_none());

        // Reopen and press Escape -> CancelBluetoothPairing and closes modal.
        assert!(view.sync_bluetooth_pairing_modal(Some(&confirm_prompt)));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::CancelBluetoothPairing(11))
        );
        assert!(view.modal().is_none());

        // 2. DisplayPasskey dismisses on Enter and sync(None) closes open pairing modal.
        let display_prompt = BluetoothPairingPrompt {
            request_id: 12,
            device_path: "/org/bluez/hci0/dev_AA".to_string(),
            device_name: "MX Keys".to_string(),
            kind: BluetoothPairingKind::DisplayPasskey { passkey: 7, entered: 0 },
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&display_prompt)));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_KP_Enter, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::CancelBluetoothPairing(12))
        );
        assert!(view.modal().is_none());

        assert!(view.sync_bluetooth_pairing_modal(Some(&display_prompt)));
        assert!(view.sync_bluetooth_pairing_modal(None));
        assert!(view.modal().is_none());
        assert!(!view.sync_bluetooth_pairing_modal(None));

        // 3. RequestPasskey validates numeric 6-digit input and enables Pair button.
        let passkey_prompt = BluetoothPairingPrompt {
            request_id: 13,
            device_path: "/org/bluez/hci0/dev_BB".to_string(),
            device_name: "Apple Keyboard".to_string(),
            kind: BluetoothPairingKind::RequestPasskey,
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&passkey_prompt)));
        // Empty Enter sets validation error and keeps modal open.
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::BluetoothPairing { error: Some(_), .. })
        ));
        for ch in ["1", "2", "3", "4", "5", "6"] {
            let sym = ch.chars().next().unwrap() as u32;
            assert_eq!(view.handle_key(sym, ch, no_mods), SettingsKeyOutcome::Redraw);
        }
        assert!(matches!(view.modal(), Some(SettingsModal::BluetoothPairing { error: None, .. })));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus_confirm,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        let pair_action = SettingsAction::ConfirmBluetoothPairing {
            request_id: 13,
            pin: Some("123456".to_string()),
        };
        let (cx, cy) = modal_btn_center(&view, &pair_action);
        assert_eq!(view.hit_test(cx, cy), Some(pair_action.clone()));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(pair_action)
        );
        assert!(view.modal().is_none());

        // 4. RequestPinCode rejects empty and submits non-empty PIN.
        let pin_prompt = BluetoothPairingPrompt {
            request_id: 14,
            device_path: "/org/bluez/hci0/dev_CC".to_string(),
            device_name: "Legacy Mouse".to_string(),
            kind: BluetoothPairingKind::RequestPinCode,
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&pin_prompt)));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::BluetoothPairing { error: Some(_), .. })
        ));
        for ch in ["0", "0", "0", "0"] {
            let sym = ch.chars().next().unwrap() as u32;
            view.handle_key(sym, ch, no_mods);
        }
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::ConfirmBluetoothPairing {
                request_id: 14,
                pin: Some("0000".to_string()),
            })
        );
    }

    #[test]
    fn sync_bluetooth_pairing_modal_updates_display_passkey_in_place_and_does_not_clobber_other_modals(
    ) {
        let mut view = SettingsView::new();
        let config = ShellConfig::default();
        let no_mods = KeyModifiers::default();

        // 1. DisplayPasskey updates `entered` in place when request_id matches.
        let initial = BluetoothPairingPrompt {
            request_id: 21,
            device_path: "/org/bluez/hci0/dev_AA".to_string(),
            device_name: "MX Keys".to_string(),
            kind: BluetoothPairingKind::DisplayPasskey { passkey: 123456, entered: 0 },
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&initial)));
        assert!(!view.sync_bluetooth_pairing_modal(Some(&initial)));

        let updated = BluetoothPairingPrompt {
            kind: BluetoothPairingKind::DisplayPasskey { passkey: 123456, entered: 2 },
            ..initial.clone()
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&updated)));
        assert!(!view.sync_bluetooth_pairing_modal(Some(&updated)));
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::BluetoothPairing {
                prompt: BluetoothPairingPrompt {
                    request_id: 21,
                    kind: BluetoothPairingKind::DisplayPasskey { passkey: 123456, entered: 2 },
                    ..
                },
                ..
            })
        ));

        let modal_tree = widgets::build_bluetooth_pairing_modal(
            &config.theme,
            &updated,
            &TextInput::new(32),
            None,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            &mut HashMap::new(),
        );
        let mut texts = Vec::new();
        collect_texts(&modal_tree, &mut texts);
        assert!(texts.iter().any(|t| t == "123456"), "missing passkey in {texts:?}");
        assert!(
            texts.iter().any(|t| t == "2 of 6 digits entered"),
            "missing progress line in {texts:?}"
        );

        // 2. DisplayPinCode renders PIN and dismisses on Enter.
        let pin_display = BluetoothPairingPrompt {
            request_id: 22,
            device_path: "/org/bluez/hci0/dev_BB".to_string(),
            device_name: "Legacy Keyboard".to_string(),
            kind: BluetoothPairingKind::DisplayPinCode("9876".to_string()),
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&pin_display)));
        let pin_tree = widgets::build_bluetooth_pairing_modal(
            &config.theme,
            &pin_display,
            &TextInput::new(32),
            None,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            &mut HashMap::new(),
        );
        let mut pin_texts = Vec::new();
        collect_texts(&pin_tree, &mut pin_texts);
        assert!(pin_texts.iter().any(|t| t == "9876"), "missing PIN in {pin_texts:?}");
        assert!(
            pin_texts
                .iter()
                .any(|t| t == "Enter this PIN on the device"),
            "missing PIN prompt in {pin_texts:?}"
        );
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::CancelBluetoothPairing(22))
        );

        // 3. AuthorizeService renders readable service label and confirms on Enter.
        let service_prompt = BluetoothPairingPrompt {
            request_id: 23,
            device_path: "/org/bluez/hci0/dev_CC".to_string(),
            device_name: "WH-1000XM5".to_string(),
            kind: BluetoothPairingKind::AuthorizeService {
                uuid: "0000110b-0000-1000-8000-00805f9b34fb".to_string(),
            },
        };
        assert!(view.sync_bluetooth_pairing_modal(Some(&service_prompt)));
        let svc_tree = widgets::build_bluetooth_pairing_modal(
            &config.theme,
            &service_prompt,
            &TextInput::new(32),
            None,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            &mut HashMap::new(),
        );
        let mut svc_texts = Vec::new();
        collect_texts(&svc_tree, &mut svc_texts);
        assert!(
            svc_texts
                .iter()
                .any(|t| t == "Allow this device to use Audio Sink (A2DP)?"),
            "missing service prompt in {svc_texts:?}"
        );
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::ConfirmBluetoothPairing {
                request_id: 23,
                pin: None,
            })
        );

        // 4. Non-Bluetooth modal is never clobbered by a pending Bluetooth prompt.
        view.open_wifi_password_modal("OfficeNet".to_string());
        assert!(!view.sync_bluetooth_pairing_modal(Some(&service_prompt)));
        assert!(matches!(view.modal(), Some(SettingsModal::WifiPassword { .. })));

        // Closing the non-Bluetooth modal lets the next sync open BluetoothPairing.
        view.close_modal();
        assert!(view.sync_bluetooth_pairing_modal(Some(&service_prompt)));
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::BluetoothPairing {
                prompt: BluetoothPairingPrompt { request_id: 23, .. },
                ..
            })
        ));
    }

    #[test]
    fn shortcut_capture_modal_formats_keys_and_emits_rebind_action() {
        use xkbcommon::xkb::keysyms;

        let no_mods = KeyModifiers::default();
        let super_mods = KeyModifiers { logo: true, ..Default::default() };
        let all_mods = KeyModifiers { logo: true, ctrl: true, alt: true, shift: true };

        // Bare modifiers and NoSymbol return None.
        for sym in [
            keysyms::KEY_NoSymbol,
            keysyms::KEY_Shift_L,
            keysyms::KEY_Shift_R,
            keysyms::KEY_Control_L,
            keysyms::KEY_Control_R,
            keysyms::KEY_Alt_L,
            keysyms::KEY_Alt_R,
            keysyms::KEY_Super_L,
            keysyms::KEY_Super_R,
            keysyms::KEY_Meta_L,
            keysyms::KEY_Meta_R,
            keysyms::KEY_ISO_Level3_Shift,
            keysyms::KEY_Caps_Lock,
        ] {
            assert_eq!(format_captured_shortcut(sym, all_mods), None);
        }

        // Canonical modifier order and ISO_Left_Tab -> Tab normalization.
        assert_eq!(
            format_captured_shortcut(keysyms::KEY_q, all_mods),
            Some("Super+Ctrl+Alt+Shift+q".to_string())
        );
        assert_eq!(
            format_captured_shortcut(
                keysyms::KEY_ISO_Left_Tab,
                KeyModifiers { logo: true, shift: true, ..Default::default() }
            ),
            Some("Super+Shift+Tab".to_string())
        );

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Keyboard);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut compositor = CompositorUiData::default();
        compositor.settings.bindings = vec![crate::settings::kdl_edit::KeyBindingEntry {
            combo: "Super+Return".to_string(),
            action: "spawn \"alacritty\"".to_string(),
        }];
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );

        let open_action = SettingsAction::OpenShortcutCapture {
            old_combo: "Super+Return".to_string(),
            action_label: "spawn \"alacritty\"".to_string(),
        };
        let (cx, cy) =
            hit_center(&view, &open_action).expect("missing Change button hit rect for binding");
        assert_eq!(view.hit_test(cx, cy), Some(open_action));

        // Open capture modal.
        view.open_shortcut_capture_modal(
            "Super+Return".to_string(),
            "spawn \"alacritty\"".to_string(),
        );

        // Unmodified Return before capturing sets an inline error and keeps modal open.
        assert_eq!(view.handle_key(keysyms::KEY_Return, "\r", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::ShortcutCapture { captured: None, error: Some(_), .. })
        ));

        // Bare modifier press does not clear or populate captured combo.
        assert_eq!(
            view.handle_key(keysyms::KEY_Super_L, "", super_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::ShortcutCapture { captured: None, .. })
        ));

        // Super+Return is captured as "Super+Return" rather than submitting the modal.
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", super_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::ShortcutCapture {
                captured: Some(ref combo),
                error: None,
                ..
            }) if combo == "Super+Return"
        ));

        // Capture Super+Shift+Return then confirm with unmodified Return (keeps modal open until
        // caller applies/closes, so conflict errors can render inside the modal).
        let super_shift = KeyModifiers { logo: true, shift: true, ..Default::default() };
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", super_shift),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::RebindShortcut {
                old_combo: "Super+Return".to_string(),
                new_combo: "Super+Shift+Return".to_string(),
            })
        );
        assert!(view.modal().is_some());

        // Modal layout exposes Save/Cancel/backdrop hits and renders error messages.
        view.set_modal_error(Some("shortcut `Super+Shift+Return` is already bound".to_string()));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        let save_action = SettingsAction::RebindShortcut {
            old_combo: "Super+Return".to_string(),
            new_combo: "Super+Shift+Return".to_string(),
        };
        let save_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| (*id != HIT_MODAL_BACKDROP && *act == save_action).then_some(*id))
            .expect("missing Save hit in ShortcutCapture modal");
        let save_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == save_id)
            .expect("missing Save hit rect")
            .rect;
        assert_eq!(
            view.hit_test(
                save_rect.x + save_rect.width * 0.5,
                save_rect.y + save_rect.height * 0.5
            ),
            Some(save_action)
        );
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CancelModal));

        // Escape closes the capture modal cleanly.
        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
    }

    #[test]
    fn content_column_centers_and_clamps_width_on_wide_viewport() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();

        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            1200,
            640,
            1.0,
        );

        let first_card = view
            .content_layout
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("expected at least one RoundedRect card in content_layout");
        assert!(
            first_card.width <= 700.0 + 1.0,
            "expected card width <= 700.0 + 1.0, got {}",
            first_card.width
        );
        let card_center_x = first_card.x + first_card.width * 0.5;
        let content_center_x = view.content_rect.x + view.content_rect.width * 0.5;
        assert!(
            (card_center_x - content_center_x).abs() <= 1.0,
            "expected card centered at {content_center_x}, got {card_center_x}"
        );
    }

    #[test]
    fn grouped_card_inserts_hairline_dividers_between_rows() {
        let theme = ShellConfig::default().theme;
        let rows = vec![
            widgets::card_row(
                vec![widgets::text_node("One", &theme, 12.0, false, theme.text)],
                1.0,
            ),
            widgets::card_row(
                vec![widgets::text_node("Two", &theme, 12.0, false, theme.text)],
                1.0,
            ),
            widgets::card_row(
                vec![widgets::text_node("Three", &theme, 12.0, false, theme.text)],
                1.0,
            ),
        ];
        let card = widgets::grouped_card(&theme, rows, 1.0, 1.0);
        match &card.content {
            UiContent::Container(children) => assert_eq!(children.len(), 5),
            other => panic!("expected container, got {other:?}"),
        }
    }

    #[test]
    fn displays_modes_split_into_resolution_and_refresh_rate_without_duplication() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Displays);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let status = SettingsStatus::default();

        let mode = |width, height, refresh_mhz| tema_ipc::OutputModeInfo {
            width,
            height,
            refresh_mhz,
            preferred: false,
        };
        let compositor = CompositorUiData {
            outputs: vec![tema_ipc::Output {
                name: "DP-1".to_string(),
                make: "LG".to_string(),
                model: "UltraGear".to_string(),
                description: "Primary monitor".to_string(),
                enabled: true,
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                refresh_mhz: 240_000,
                scale: 1.0,
                active_workspace: None,
                powered: true,
                modes: vec![
                    mode(3840, 2160, 240_000),
                    mode(3840, 2160, 120_000),
                    mode(3840, 2160, 60_000),
                    mode(3840, 2160, 60_000),
                    mode(2560, 1440, 144_000),
                    mode(2560, 1440, 60_000),
                    mode(1920, 1080, 144_000),
                    mode(1920, 1080, 60_000),
                    mode(1600, 900, 60_000),
                    mode(1280, 1024, 60_000),
                    mode(1280, 720, 60_000),
                    mode(1024, 768, 60_000),
                    mode(800, 600, 60_000),
                ],
                mirror_of: None,
                supersample: None,
            }],
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );

        let mut direct_hits = HashMap::new();
        let nodes = pages::build_page_content(
            SettingsPage::Displays,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut direct_hits,
        );
        let mut texts = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut texts);
        }

        // Trigger buttons show the active resolution and refresh rate.
        assert_eq!(texts.iter().filter(|t| t.as_str() == "3840x2160").count(), 2);
        assert_eq!(texts.iter().filter(|t| t.as_str() == "240 Hz").count(), 1);
        assert!(hit_center(&view, &SettingsAction::ToggleDropdown(DropdownId::DisplayResolution))
            .is_some());
        assert!(hit_center(&view, &SettingsAction::ToggleDropdown(DropdownId::DisplayRefreshRate))
            .is_some());

        // Opening Resolution lists ALL 8 unique resolutions without .take(6) truncation and without duplication.
        assert!(view.toggle_dropdown(DropdownId::DisplayResolution));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );
        assert!(view.dropdown_max_scroll > 0.0, "8 resolutions should overflow max_menu_h");

        let expected_res_modes = [
            "3840x2160@240",
            "2560x1440@144",
            "1920x1080@144",
            "1600x900@60",
            "1280x1024@60",
            "1280x720@60",
            "1024x768@60",
            "800x600@60",
        ];
        assert_eq!(view.dropdown_list_hits.len(), expected_res_modes.len());
        for mode_spec in expected_res_modes {
            let target = SettingsAction::SetOutputMode("DP-1".into(), mode_spec.into());
            assert_eq!(
                view.dropdown_list_hits
                    .values()
                    .filter(|a| *a == &target)
                    .count(),
                1,
                "expected {mode_spec:?} once in resolution dropdown"
            );
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &DbusSnapshot::default(),
                &AudioState::default(),
                &DesktopUiData::default(),
                &status,
                920,
                1200,
                DropdownId::DisplayResolution,
                &target,
            );
        }
        let clip = view.dropdown_list_rect.expect("missing dropdown_list_rect");
        assert!(view.scroll_axis_smooth(
            10.0,
            1.0,
            Some((clip.x + clip.width * 0.5, clip.y + clip.height * 0.5)),
        ));
        assert!(
            view.dropdown_scroll > 0.0,
            "scrolling over dropdown_list_rect must advance scroll"
        );
        open_dropdown_and_hit_option(
            &mut view,
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            DropdownId::DisplayResolution,
            &SettingsAction::SetOutputMode("DP-1".into(), "800x600@60".into()),
        );

        // Non-best rate for inactive 2560x1440 is NOT emitted in the resolution dropdown.
        assert!(
            !view
                .dropdown_list_hits
                .values()
                .any(|a| *a == SettingsAction::SetOutputMode("DP-1".into(), "2560x1440@60".into())),
            "unexpected non-best refresh rate for inactive 2560x1440 in resolution dropdown"
        );

        // Opening Refresh Rate lists all unique rates for active 3840x2160 without duplication.
        assert!(view.close_dropdown());
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1200,
            1.0,
        );
        for mode_spec in ["3840x2160@240", "3840x2160@120", "3840x2160@60"] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &DbusSnapshot::default(),
                &AudioState::default(),
                &DesktopUiData::default(),
                &status,
                920,
                1200,
                DropdownId::DisplayRefreshRate,
                &SettingsAction::SetOutputMode("DP-1".into(), mode_spec.into()),
            );
        }
        assert_eq!(view.dropdown_list_hits.len(), 3);
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CloseDropdown));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);
    }

    #[test]
    fn scrollbar_drag_and_adaptive_smooth_scroll_work() {
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Bar);
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            260,
            1.0,
        );
        assert!(view.max_scroll > 20.0, "Bar page at 260px height must overflow");

        // Adaptive wheel notch (>= 8.0) targets 4.0x, smooth glide converges via tick_scroll_animation.
        assert!(view.scroll_axis_smooth(15.0, 1.0, None));
        assert!(view.is_scroll_animating());
        let target = view.scroll_target;
        assert!((target - (60.0_f32).min(view.max_scroll)).abs() < 1e-2);
        for _ in 0..40 {
            view.tick_scroll_animation(0.016);
        }
        assert!(!view.is_scroll_animating());
        assert!((view.scroll_offset - target).abs() < 0.5);

        // Hover & drag scrollbar thumb to bottom.
        let (hit_rect, thumb_rect, _, _) = view.scrollbar_geometry().expect("scrollbar geometry");
        let mid_x = hit_rect.x + hit_rect.width * 0.5;
        assert!(view.set_hovered(mid_x, thumb_rect.y + 4.0));
        assert!(view.begin_scrollbar_drag(mid_x, thumb_rect.y + 4.0));
        assert!(view.is_dragging_scrollbar());
        assert!(view.drag_scrollbar_to(view.content_rect.y + view.content_rect.height));
        assert!((view.scroll_offset - view.max_scroll).abs() < 1e-2);
        assert!(view.end_scrollbar_drag());
        assert!(!view.is_dragging_scrollbar());

        // Clicking top of track jumps back toward 0.
        assert!(view.begin_scrollbar_drag(mid_x, view.content_rect.y + 2.0));
        assert!(view.scroll_offset < 1.0);
        assert!(view.end_scrollbar_drag());
    }

    #[test]
    fn wifi_list_caps_height_and_scrolls_independently_when_hovered() {
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut dbus = DbusSnapshot::default();
        {
            let wifi = dbus.wifi_mut();
            wifi.available = true;
            wifi.enabled = true;
            wifi.access_points = (0..18)
                .map(|i| crate::network::WifiAccessPoint {
                    ssid: format!("Network_{i:02}"),
                    strength: (95 - i * 3) as u8,
                    secured: true,
                    active: i == 0,
                    saved: i == 0,
                    ..Default::default()
                })
                .collect();
        }

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            640,
            1.0,
        );

        let wr = view.wifi_list_rect.expect("wifi list slot rect");
        assert!(
            wr.height <= WIFI_LIST_MAX_HEIGHT_LOGICAL + 1.0,
            "wifi list should cap at ~260px, got {}",
            wr.height
        );
        assert!(view.wifi_list_max_scroll > 100.0, "18 APs must overflow inner 260px box");

        let center = (wr.x + wr.width * 0.5, wr.y + wr.height * 0.5);
        assert!(view.scroll_axis_smooth(15.0, 1.0, Some(center)));
        assert!(view.wifi_list_scroll > 0.0, "scrolling over wifi box scrolls inner list");
        assert_eq!(
            view.scroll_offset, 0.0,
            "outer page should stay stationary while inner scrolls"
        );

        let (sb_hit, sb_thumb, _, _) = view
            .wifi_list_scrollbar_geometry()
            .expect("wifi list scrollbar geometry");
        let sb_x = sb_hit.x + sb_hit.width * 0.5;
        assert!(view.set_hovered(sb_x, sb_thumb.y + 4.0));
        assert!(view.begin_scrollbar_drag(sb_x, sb_thumb.y + 4.0));
        assert!(view.is_dragging_scrollbar());
        assert!(view.drag_scrollbar_to(wr.y + wr.height));
        assert!((view.wifi_list_scroll - view.wifi_list_max_scroll).abs() < 1e-2);
        assert!(view.end_scrollbar_drag());
        assert!(view.begin_scrollbar_drag(sb_x, wr.y + 2.0));
        assert!(view.wifi_list_scroll < 1.0);
        assert!(view.end_scrollbar_drag());
    }

    #[test]
    fn scroll_only_sync_updates_content_and_wifi_rects_without_relayout() {
        fn assert_rect_close(a: RectF, b: RectF, ctx: &str) {
            assert!(
                (a.x - b.x).abs() < 1e-3
                    && (a.y - b.y).abs() < 1e-3
                    && (a.width - b.width).abs() < 1e-3
                    && (a.height - b.height).abs() < 1e-3,
                "{ctx}: rect mismatch: left={a:?}, right={b:?}"
            );
        }

        fn assert_layouts_match(actual: &LayoutOutput, expected: &LayoutOutput, label: &str) {
            assert_eq!(actual.draw_ops.len(), expected.draw_ops.len(), "{label}: draw_ops len");
            for (i, (a, e)) in actual
                .draw_ops
                .iter()
                .zip(expected.draw_ops.iter())
                .enumerate()
            {
                match (a, e) {
                    (
                        DrawOp::RoundedRect { rect: ra, .. },
                        DrawOp::RoundedRect { rect: re, .. },
                    )
                    | (DrawOp::Gradient { rect: ra, .. }, DrawOp::Gradient { rect: re, .. }) => {
                        assert_rect_close(*ra, *re, &format!("{label} draw_op[{i}]"));
                    }
                    (DrawOp::Text { x: xa, y: ya, .. }, DrawOp::Text { x: xe, y: ye, .. }) => {
                        assert!(
                            (*xa - *xe).abs() < 1e-3 && (*ya - *ye).abs() < 1e-3,
                            "{label} draw_op[{i}] text pos mismatch: ({xa}, {ya}) vs ({xe}, {ye})"
                        );
                    }
                    _ => panic!("{label} draw_op[{i}] variant mismatch"),
                }
            }
            assert_eq!(actual.hit_rects.len(), expected.hit_rects.len(), "{label}: hit_rects len");
            for (i, (a, e)) in actual
                .hit_rects
                .iter()
                .zip(expected.hit_rects.iter())
                .enumerate()
            {
                assert_eq!(a.id, e.id, "{label} hit_rect[{i}] id mismatch");
                assert_rect_close(a.rect, e.rect, &format!("{label} hit_rect[{i}]"));
            }
        }

        let mut text = TextEngine::new();
        let config = ShellConfig::default();

        // 1. Bar page at 920x260: verify sync_cached_scroll_offsets shifts content_layout & slider_rects identically to full relayout.
        let mut cached = SettingsView::new();
        cached.set_active_page(SettingsPage::Bar);
        cached.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            260,
            1.0,
        );
        assert!(cached.layout_valid);
        assert!(cached.max_scroll > 20.0);
        assert!(!cached.slider_rects.is_empty());
        assert!(cached.scroll_by(37.5));

        let mut relaid = SettingsView::new();
        relaid.set_active_page(SettingsPage::Bar);
        assert!(relaid.scroll_by(0.0) == false);
        relaid.scroll_offset = cached.scroll_offset;
        relaid.scroll_target = cached.scroll_target;
        relaid.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &DbusSnapshot::default(),
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            260,
            1.0,
        );
        assert_layouts_match(&cached.content_layout, &relaid.content_layout, "Bar scroll_by");
        assert_eq!(cached.slider_rects.len(), relaid.slider_rects.len());
        for (i, ((sa, ra), (se, re))) in cached
            .slider_rects
            .iter()
            .zip(relaid.slider_rects.iter())
            .enumerate()
        {
            assert_eq!(sa, se, "Bar slider[{i}] id");
            assert_rect_close(*ra, *re, &format!("Bar slider[{i}]"));
        }

        // Hover change invalidates layout_valid (defense-in-depth).
        let (sb_hit, sb_thumb, _, _) = cached.scrollbar_geometry().expect("Bar scrollbar");
        assert!(cached.set_hovered(sb_hit.x + sb_hit.width * 0.5, sb_thumb.y + 4.0));
        assert!(!cached.layout_valid);

        // 2. Wifi page with 1 AP: verify wifi_list_rect.height includes symmetric 11px bottom padding.
        let mut dbus_one = DbusSnapshot::default();
        {
            let wifi = dbus_one.wifi_mut();
            wifi.available = true;
            wifi.enabled = true;
            wifi.access_points = vec![WifiAccessPoint {
                ssid: "S21".into(),
                strength: 92,
                secured: true,
                active: false,
                saved: false,
                ..Default::default()
            }];
        }
        let mut wifi_one = SettingsView::new();
        wifi_one.set_active_page(SettingsPage::Wifi);
        wifi_one.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &dbus_one,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            640,
            1.0,
        );
        let one_wr = wifi_one.wifi_list_rect.expect("1-AP wifi_list_rect");
        let inner_w = ((wifi_one.content_rect.width - 2.0 * CONTENT_PADDING_LOGICAL).min(700.0)
            - 2.0)
            .max(64.0);
        let mut one_hits = HashMap::new();
        let mut next_hit = FIRST_WIFI_LIST_HIT_ID;
        let one_node = wifi::build_wifi_ap_list_node(
            &config.theme,
            &dbus_one.wifi,
            None,
            0,
            1.0,
            1.0,
            &mut next_hit,
            &mut one_hits,
        );
        let one_raw_layout =
            compute_layout(&one_node, inner_w, CONTENT_UNBOUNDED_HEIGHT_LOGICAL, &mut text);
        let expected_one_h = (measure_layout_bottom(&one_raw_layout) + 11.0).max(1.0);
        assert!(
            (wifi_one.wifi_list_content_height - expected_one_h).abs() < 1e-3,
            "1-AP wifi_list_content_height={} expected={expected_one_h}",
            wifi_one.wifi_list_content_height
        );
        assert!(
            (one_wr.height - expected_one_h.round()).abs() < 1e-3,
            "1-AP wifi_list_rect.height={} expected={}",
            one_wr.height,
            expected_one_h.round()
        );

        // 3. Wifi page with 18 APs: verify outer scroll and inner Wi-Fi scroll shift wifi_list_rect & wifi_list_layout identically to full relayout.
        let mut dbus_many = DbusSnapshot::default();
        {
            let wifi = dbus_many.wifi_mut();
            wifi.available = true;
            wifi.enabled = true;
            wifi.access_points = (0..18)
                .map(|i| WifiAccessPoint {
                    ssid: format!("Network_{i:02}"),
                    strength: (95 - i * 3) as u8,
                    secured: true,
                    active: i == 0,
                    saved: i == 0,
                    ..Default::default()
                })
                .collect();
        }

        let mut wifi_cached = SettingsView::new();
        wifi_cached.set_active_page(SettingsPage::Wifi);
        wifi_cached.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &dbus_many,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            400,
            1.0,
        );
        assert!(wifi_cached.max_scroll > 20.0);
        assert!(wifi_cached.wifi_list_max_scroll > 100.0);

        // Outer scroll first, then inner Wi-Fi scroll over the shifted wifi_list_rect.
        assert!(wifi_cached.scroll_by(24.0));
        let shifted_wr = wifi_cached.wifi_list_rect.expect("shifted wifi_list_rect");
        let center =
            (shifted_wr.x + shifted_wr.width * 0.5, shifted_wr.y + shifted_wr.height * 0.5);
        assert!(wifi_cached.scroll_axis_smooth(15.0, 1.0, Some(center)));
        assert!(wifi_cached.wifi_list_scroll > 0.0);

        let mut wifi_relaid = SettingsView::new();
        wifi_relaid.set_active_page(SettingsPage::Wifi);
        wifi_relaid.scroll_offset = wifi_cached.scroll_offset;
        wifi_relaid.scroll_target = wifi_cached.scroll_target;
        wifi_relaid.wifi_list_scroll = wifi_cached.wifi_list_scroll;
        wifi_relaid.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &dbus_many,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            920,
            400,
            1.0,
        );
        assert_rect_close(
            wifi_cached.wifi_list_rect.expect("cached wifi_list_rect"),
            wifi_relaid.wifi_list_rect.expect("relaid wifi_list_rect"),
            "18-AP wifi_list_rect after outer + inner scroll",
        );
        assert_layouts_match(
            &wifi_cached.wifi_list_layout,
            &wifi_relaid.wifi_list_layout,
            "18-AP wifi_list_layout after outer + inner scroll",
        );
    }

    #[test]
    fn add_printer_modal_cycles_focus_with_tab_and_shift_tab() {
        use xkbcommon::xkb::keysyms;

        let mut view = SettingsView::new();
        view.open_add_printer_modal();
        let no_mods = KeyModifiers::default();
        let shift_mods = KeyModifiers { shift: true, ..Default::default() };

        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::Uri, .. })
        ));

        view.handle_key(keysyms::KEY_a, "a", no_mods);
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::Name, .. })
        ));

        view.handle_key(keysyms::KEY_b, "b", no_mods);
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::Location, .. })
        ));

        view.handle_key(keysyms::KEY_c, "c", no_mods);
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::PpdSearch, .. })
        ));

        view.handle_key(keysyms::KEY_d, "d", no_mods);
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::Uri, .. })
        ));

        // Shift+Tab via KEY_ISO_Left_Tab and KEY_Tab+shift reverses the cycle.
        assert_eq!(
            view.handle_key(keysyms::KEY_ISO_Left_Tab, "", shift_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::PpdSearch, .. })
        ));
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", shift_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::Location, .. })
        ));
        assert_eq!(
            view.handle_key(keysyms::KEY_ISO_Left_Tab, "", no_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::Name, .. })
        ));
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", shift_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { focused: AddPrinterField::Uri, .. })
        ));

        match view.modal() {
            Some(SettingsModal::AddPrinter {
                uri,
                name,
                location,
                ppd_search,
                name_auto_filled,
                ..
            }) => {
                assert_eq!(uri.text(), "a");
                assert_eq!(name.text(), "b");
                assert_eq!(location.text(), "c");
                assert_eq!(ppd_search.text(), "d");
                assert!(!*name_auto_filled);
            }
            other => panic!("expected AddPrinter modal, got {other:?}"),
        }

        // Enter emits SubmitAddPrinter without closing; Escape closes and resets modal_scroll.
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitAddPrinter)
        );
        assert!(view.modal().is_some());
        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
    }

    #[test]
    fn add_printer_modal_select_discovered_autofills_and_validates() {
        let mut view = SettingsView::new();
        view.open_add_printer_modal();

        // Invalid URI fails and populates error + invalidates layout.
        view.layout_valid = true;
        let err = view
            .take_add_printer_submission()
            .expect_err("empty URI should fail");
        assert!(err.contains("ipp://"));
        assert!(!view.layout_valid);
        assert!(matches!(view.modal(), Some(SettingsModal::AddPrinter { error: Some(_), .. })));

        view.set_modal_error(Some("Custom error".into()));
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::AddPrinter { error: Some(e), .. }) if e == "Custom error"
        ));

        // Selecting a discovered printer fills fields, clears error and selected_ppd, focuses Name.
        view.select_add_printer_ppd(Some("drv:///sample.drv/old.ppd".into()));
        view.select_discovered_printer(
            "ipp://192.168.1.50/ipp/print",
            "Brother HL-L2350DW",
            "Home Office",
        );
        match view.modal() {
            Some(SettingsModal::AddPrinter {
                uri,
                name,
                location,
                selected_ppd,
                focused,
                error,
                name_auto_filled,
                ..
            }) => {
                assert_eq!(uri.text(), "ipp://192.168.1.50/ipp/print");
                assert_eq!(name.text(), "Brother_HL-L2350DW");
                assert_eq!(location.text(), "Home Office");
                assert!(selected_ppd.is_none());
                assert_eq!(*focused, AddPrinterField::Name);
                assert!(error.is_none());
                assert!(*name_auto_filled);
            }
            other => panic!("expected AddPrinter modal, got {other:?}"),
        }

        // Invalid queue name fails validation and keeps modal open.
        if let Some(SettingsModal::AddPrinter { name, .. }) = &mut view.modal {
            name.set_text("bad name/1");
        }
        view.layout_valid = true;
        assert!(view.take_add_printer_submission().is_err());
        assert!(!view.layout_valid);
        assert!(view.modal().is_some());

        // Valid queue name succeeds with default "everywhere" PPD and closes modal.
        if let Some(SettingsModal::AddPrinter { name, .. }) = &mut view.modal {
            name.set_text("Office_Brother");
        }
        let res = view
            .take_add_printer_submission()
            .expect("valid submission should succeed");
        assert_eq!(
            res,
            (
                "Office_Brother".to_string(),
                "ipp://192.168.1.50/ipp/print".to_string(),
                "everywhere".to_string(),
                "Brother HL-L2350DW".to_string(),
                "Home Office".to_string(),
            )
        );
        assert!(view.modal().is_none());
    }

    #[test]
    fn add_printer_modal_non_ipp_requires_ppd_and_accepts_selected_ppd() {
        let mut view = SettingsView::new();
        view.open_add_printer_modal();
        view.select_discovered_printer(
            "socket://192.168.1.50:9100",
            "Legacy JetDirect",
            "Basement",
        );

        view.layout_valid = true;
        let err = view
            .take_add_printer_submission()
            .expect_err("non-IPP URI without PPD must fail");
        assert!(err.contains("driver/PPD"));
        assert!(!view.layout_valid);
        assert!(matches!(view.modal(), Some(SettingsModal::AddPrinter { error: Some(_), .. })));

        view.select_add_printer_ppd(Some("drv:///sample.drv/generic.ppd".into()));
        let res = view
            .take_add_printer_submission()
            .expect("non-IPP URI with selected PPD should succeed");
        assert_eq!(
            res,
            (
                "Legacy_JetDirect".to_string(),
                "socket://192.168.1.50:9100".to_string(),
                "drv:///sample.drv/generic.ppd".to_string(),
                "Legacy JetDirect".to_string(),
                "Basement".to_string(),
            )
        );
        assert!(view.modal().is_none());
    }

    #[test]
    fn add_printer_modal_ipp_defaults_to_everywhere_or_uses_override() {
        let mut view = SettingsView::new();
        view.open_add_printer_modal();
        view.select_discovered_printer("ipp://192.168.1.50/ipp/print", "Office IPP", "Study");
        let default_res = view
            .take_add_printer_submission()
            .expect("IPP URI without explicit PPD defaults to everywhere");
        assert_eq!(default_res.2, "everywhere");

        view.open_add_printer_modal();
        view.select_discovered_printer("ipp://192.168.1.50/ipp/print", "Office IPP", "Study");
        view.select_add_printer_ppd(Some("drv:///sample.drv/custom.ppd".into()));
        let override_res = view
            .take_add_printer_submission()
            .expect("IPP URI with explicit PPD uses override");
        assert_eq!(override_res.2, "drv:///sample.drv/custom.ppd");
    }

    #[test]
    fn add_printer_modal_body_scrolls_at_min_height() {
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut dbus = DbusSnapshot::default();
        dbus.printers_mut().discovered = (0..12)
            .map(|i| crate::printers::DiscoveredDevice {
                uri: format!("ipp://192.168.1.{}/ipp/print", 10 + i),
                info: format!("Printer {i:02}"),
                make_and_model: format!("Model {i:02}"),
                location: format!("Room {i:02}"),
                ..Default::default()
            })
            .collect();

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Printers);
        view.open_add_printer_modal();
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            720,
            480,
            1.0,
        );

        let body_clip = view.modal_body_rect.expect("missing modal_body_rect");
        assert!(
            view.modal_max_scroll > 0.0,
            "12 discovered printers at 720x480 must overflow modal body, got {}",
            view.modal_max_scroll
        );
        assert!(view.scroll_by(32.0));
        assert!((view.modal_scroll - 32.0_f32.min(view.modal_max_scroll)).abs() < 1e-3);

        // Scroll to the bottom so the bottom-most PpdSearch field moves into the visible clip and is hit-testable.
        let (_, cy_before) =
            hit_center(&view, &SettingsAction::FocusAddPrinterField(AddPrinterField::PpdSearch))
                .expect("missing PpdSearch field hit rect");
        let remaining = view.modal_max_scroll - view.modal_scroll;
        if remaining > 0.0 {
            assert!(view.scroll_by(remaining));
        }
        let (ppd_cx, ppd_cy) =
            hit_center(&view, &SettingsAction::FocusAddPrinterField(AddPrinterField::PpdSearch))
                .expect("missing PpdSearch field hit rect after scroll");
        assert!(ppd_cy < cy_before || remaining <= 0.0);
        assert!(rect_contains(body_clip, ppd_cx, ppd_cy));
        assert_eq!(
            view.hit_test(ppd_cx, ppd_cy),
            Some(SettingsAction::FocusAddPrinterField(AddPrinterField::PpdSearch))
        );

        // Modal body scrollbar is draggable back to the top and back to the bottom.
        let (hit_rect, thumb_rect, _, _) = view
            .modal_body_scrollbar_geometry()
            .expect("modal body scrollbar geometry present");
        let sb_x = hit_rect.x + hit_rect.width * 0.5;
        assert!(view.begin_scrollbar_drag(sb_x, thumb_rect.y + 4.0));
        assert!(view.is_dragging_scrollbar());
        assert!(view.drag_scrollbar_to(body_clip.y));
        assert!(view.modal_scroll < 1.0);
        assert!(view.end_scrollbar_drag());
        assert!(!view.is_dragging_scrollbar());
    }

    #[test]
    fn printer_options_modal_selects_and_diffs_changed_options() {
        use {std::collections::BTreeMap, xkbcommon::xkb::keysyms};

        let mut loaded = BTreeMap::new();
        loaded.insert(
            "Office_Laser".to_string(),
            crate::printers::PrinterOptions {
                printer_name: "Office_Laser".into(),
                media_supported: vec!["iso_a4_210x297mm".into(), "na_letter_8.5x11in".into()],
                media_default: Some("iso_a4_210x297mm".into()),
                sides_supported: vec!["one-sided".into(), "two-sided-long-edge".into()],
                sides_default: Some("one-sided".into()),
                color_mode_supported: vec!["color".into(), "monochrome".into()],
                color_mode_default: Some("color".into()),
                ..Default::default()
            },
        );

        let mut view = SettingsView::new();
        view.open_printer_options_modal("Office_Laser".into());
        view.set_modal_error(Some("Previous save failed".into()));
        assert!(matches!(view.modal(), Some(SettingsModal::PrinterOptions { error: Some(_), .. })));

        // Selecting an option clears error and records pending value.
        view.select_printer_option("media".into(), "iso_a4_210x297mm".into()); // unchanged
        view.select_printer_option("sides".into(), "two-sided-long-edge".into()); // changed
        view.select_printer_option("print-color-mode".into(), "monochrome".into()); // changed
        assert!(matches!(view.modal(), Some(SettingsModal::PrinterOptions { error: None, .. })));

        // Enter emits SubmitPrinterOptions without closing modal.
        let no_mods = KeyModifiers::default();
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitPrinterOptions)
        );
        assert!(view.modal().is_some());

        let (name, changes) = view
            .take_printer_options_submission(&loaded)
            .expect("changed options should be submitted");
        assert_eq!(name, "Office_Laser");
        assert_eq!(changes.len(), 2);
        assert_eq!(changes.get("sides"), Some(&Some("two-sided-long-edge".to_string())));
        assert_eq!(changes.get("print-color-mode"), Some(&Some("monochrome".to_string())));
        assert!(!changes.contains_key("media"));
        assert!(view.modal().is_none());

        // Submitting only unchanged options returns None and closes the modal.
        view.open_printer_options_modal("Office_Laser".into());
        view.select_printer_option("media".into(), "iso_a4_210x297mm".into());
        assert_eq!(view.take_printer_options_submission(&loaded), None);
        assert!(view.modal().is_none());

        // Escape closes Printing Options modal.
        view.open_printer_options_modal("Office_Laser".into());
        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
    }

    #[test]
    fn printer_options_modal_scrolls_at_min_height() {
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let mut dbus = DbusSnapshot::default();
        dbus.printers_mut().loaded_options.insert(
            "Office_Laser".to_string(),
            crate::printers::PrinterOptions {
                printer_name: "Office_Laser".into(),
                media_supported: (0..25)
                    .map(|i| format!("custom_size_{i:02}_100x200mm"))
                    .collect(),
                media_default: Some("custom_size_00_100x200mm".into()),
                sides_supported: vec![
                    "one-sided".into(),
                    "two-sided-long-edge".into(),
                    "two-sided-short-edge".into(),
                ],
                sides_default: Some("one-sided".into()),
                color_mode_supported: vec!["color".into(), "monochrome".into(), "auto".into()],
                color_mode_default: Some("color".into()),
                orientation_supported: vec!["3".into(), "4".into(), "5".into(), "6".into()],
                orientation_default: Some("3".into()),
                quality_supported: vec!["3".into(), "4".into(), "5".into()],
                quality_default: Some("4".into()),
                resolution_supported: vec!["300dpi".into(), "600dpi".into(), "1200dpi".into()],
                resolution_default: Some("600dpi".into()),
            },
        );

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Printers);
        view.open_printer_options_modal("Office_Laser".into());
        view.layout(
            &mut text,
            &config,
            &CompositorUiData::default(),
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &SettingsStatus::default(),
            720,
            480,
            1.0,
        );

        assert!(view.modal_body_rect.is_some());
        assert!(
            view.modal_max_scroll > 0.0,
            "25 media sizes + 6 option groups at 720x480 must overflow modal body, got {}",
            view.modal_max_scroll
        );
        assert!(view.scroll_by(32.0));
        assert!((view.modal_scroll - 32.0_f32.min(view.modal_max_scroll)).abs() < 1e-3);
    }

    #[test]
    fn printer_details_modal_cycles_focus_toggles_shared_and_validates_uri() {
        use xkbcommon::xkb::keysyms;

        let printer = crate::printers::PrinterInfo {
            name: "Office_Laser".into(),
            info: "Front Desk".into(),
            location: "Room 101".into(),
            device_uri: "ipp://192.168.1.50/ipp/print".into(),
            is_shared: false,
            ..Default::default()
        };

        let mut view = SettingsView::new();
        view.open_printer_details_modal(&printer);
        let no_mods = KeyModifiers::default();
        let shift_mods = KeyModifiers { shift: true, ..Default::default() };

        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails {
                focused: PrinterDetailsField::Info,
                shared: false,
                selected_ppd: None,
                ..
            })
        ));

        // Tab cycles Info -> Location -> DeviceUri -> PpdSearch -> Info.
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::Location, .. })
        ));
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::DeviceUri, .. })
        ));
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::PpdSearch, .. })
        ));
        view.handle_key(keysyms::KEY_a, "a", no_mods);
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::Info, .. })
        ));

        // Shift+Tab cycles Info -> PpdSearch -> DeviceUri -> Location -> Info.
        assert_eq!(
            view.handle_key(keysyms::KEY_ISO_Left_Tab, "", shift_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::PpdSearch, .. })
        ));
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", shift_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::DeviceUri, .. })
        ));
        assert_eq!(
            view.handle_key(keysyms::KEY_ISO_Left_Tab, "", no_mods),
            SettingsKeyOutcome::Redraw
        );
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::Location, .. })
        ));
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", shift_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails { focused: PrinterDetailsField::Info, .. })
        ));

        // Toggle shared and select/clear PPD.
        view.toggle_printer_details_shared();
        view.select_printer_details_ppd(Some("drv:///sample.drv/generic.ppd".into()));
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::PrinterDetails {
                shared: true,
                selected_ppd: Some(ref p),
                ..
            }) if p == "drv:///sample.drv/generic.ppd"
        ));

        // Invalid URI fails validation, sets error, invalidates layout, keeps modal open.
        view.focus_printer_details_field(PrinterDetailsField::DeviceUri);
        if let Some(SettingsModal::PrinterDetails { device_uri, info, location, .. }) =
            &mut view.modal
        {
            device_uri.set_text("not-a-uri");
            info.set_text("  Updated Info  ");
            location.set_text("  Room 202  ");
        }
        view.layout_valid = true;
        assert!(view.take_printer_details_submission().is_err());
        assert!(!view.layout_valid);
        assert!(matches!(view.modal(), Some(SettingsModal::PrinterDetails { error: Some(_), .. })));

        // Typing clears error; Enter emits SubmitPrinterDetails without closing modal.
        view.handle_key(keysyms::KEY_x, "x", no_mods);
        assert!(matches!(view.modal(), Some(SettingsModal::PrinterDetails { error: None, .. })));
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitPrinterDetails)
        );
        assert!(view.modal().is_some());

        // Valid URI succeeds, trims info/location/device_uri, and closes modal.
        if let Some(SettingsModal::PrinterDetails { device_uri, ppd_search, .. }) = &mut view.modal
        {
            assert_eq!(ppd_search.text(), "a");
            device_uri.set_text("  socket://192.168.1.99:9100  ");
        }
        let submitted = view
            .take_printer_details_submission()
            .expect("valid Printer Details submission should succeed");
        assert_eq!(
            submitted,
            (
                "Office_Laser".to_string(),
                "Updated Info".to_string(),
                "Room 202".to_string(),
                "socket://192.168.1.99:9100".to_string(),
                true,
                Some("drv:///sample.drv/generic.ppd".to_string()),
            )
        );
        assert!(view.modal().is_none());

        // Escape closes Printer Details modal.
        view.open_printer_details_modal(&printer);
        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
    }

    #[test]
    fn devices_page_renders_toggles_and_rules_summary() {
        use crate::config::{DeviceRule, DeviceRuleCategory, DeviceRuleEvent};

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Devices);
        let mut text = TextEngine::new();
        let mut config = ShellConfig::default();
        config.devices.rules.push(DeviceRule {
            on: DeviceRuleEvent::Mount,
            category: Some(DeviceRuleCategory::Storage),
            vid_pid: None,
            label: Some("BACKUP_*".to_string()),
            uuid: None,
            run: vec!["/usr/local/bin/backup.sh".to_string(), "--fast".to_string()],
            allow_when_locked: false,
            cooldown_ms: 1500,
        });

        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let mut hits = HashMap::new();
        let nodes = pages::build_page_content(
            SettingsPage::Devices,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut hits,
        );
        let mut labels = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut labels);
        }

        assert!(
            labels.iter().any(|t| t == "Removable Storage"),
            "missing Removable Storage section: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Hotplug Notifications"),
            "missing Hotplug Notifications section: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Custom Device Rules"),
            "missing Custom Device Rules section: {labels:?}"
        );
        assert!(labels.iter().any(|t| t == "1 rule"), "missing rule count label: {labels:?}");
        assert!(
            labels.iter().any(|t| t == "mount · storage label:BACKUP_*"),
            "missing rule matcher summary: {labels:?}"
        );
        assert!(
            labels
                .iter()
                .any(|t| t == "/usr/local/bin/backup.sh --fast"),
            "missing rule command summary: {labels:?}"
        );

        let (cx, cy) = hit_center(&view, &SettingsAction::SetDevicesAutoMount(true))
            .expect("missing SetDevicesAutoMount toggle hit rect");
        assert_eq!(view.hit_test(cx, cy), Some(SettingsAction::SetDevicesAutoMount(true)));

        for expected in [
            SettingsAction::SetDevicesAutoMount(true),
            SettingsAction::SetDevicesAutoOpen(true),
            SettingsAction::SetDevicesNotifyStorage(false),
            SettingsAction::SetDevicesNotifyMonitors(false),
            SettingsAction::SetDevicesNotifyUsbAudio(false),
            SettingsAction::SetDevicesAutoSwitchUsbAudio(true),
            SettingsAction::SetDevicesNotifyMtp(false),
            SettingsAction::SetDevicesNotifyGamepads(false),
        ] {
            assert!(
                hits.values().any(|a| *a == expected),
                "missing expected toggle action {expected:?}"
            );
        }

        // Empty rules state displays hint row.
        let empty_config = ShellConfig::default();
        let mut empty_hits = HashMap::new();
        let empty_nodes = pages::build_page_content(
            SettingsPage::Devices,
            &empty_config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut empty_hits,
        );
        let mut empty_labels = Vec::new();
        for node in &empty_nodes {
            collect_texts(node, &mut empty_labels);
        }
        assert!(
            empty_labels
                .iter()
                .any(|t| t == "Edit shell { devices { rule { ... } } } in config.kdl"),
            "missing empty-state hint: {empty_labels:?}"
        );
    }

    #[test]
    fn wifi_page_tailscale_card_hidden_when_unavailable_and_renders_states() {
        use crate::vpn::{TailscaleBackendState, TailscaleState, VpnServicesState};

        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();
        let wifi = WifiState::default();

        // 1. Hidden when tailscale.available is false.
        let mut hidden_hits = HashMap::new();
        let mut next_hit_id = 1;
        let hidden_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut hidden_hits,
        );
        let mut hidden_labels = Vec::new();
        for node in &hidden_nodes {
            collect_texts(node, &mut hidden_labels);
        }
        assert!(
            !hidden_labels.iter().any(|t| t == "Tailscale"),
            "unexpected Tailscale card when unavailable: {hidden_labels:?}"
        );

        // 2. Running state: shows Connected pill, tailnet/account subtitle, IPs, MagicDNS, and disconnect toggle.
        let running_vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::Running,
                want_running: true,
                self_ipv4: Some("100.64.0.12".to_string()),
                self_ipv6: Some("fd7a:115c:a1e0::12".to_string()),
                dns_name: Some("workstation.tailnet.ts.net".to_string()),
                tailnet_name: Some("example.ts.net".to_string()),
                account_name: Some("alice@example.com".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { vpn: Arc::new(running_vpn.clone()), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            800,
            1.0,
        );
        let mut running_hits = HashMap::new();
        let mut next_hit_id = 1;
        let running_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &running_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut running_hits,
        );
        let mut running_labels = Vec::new();
        for node in &running_nodes {
            collect_texts(node, &mut running_labels);
        }
        for expected in [
            "Tailscale",
            "example.ts.net · alice@example.com",
            "Connected",
            "Tailscale IPv4",
            "100.64.0.12",
            "Tailscale IPv6",
            "fd7a:115c:a1e0::12",
            "MagicDNS",
            "workstation.tailnet.ts.net",
        ] {
            assert!(
                running_labels.iter().any(|t| t == expected),
                "missing running label {expected:?}: {running_labels:?}"
            );
        }
        let (toggle_x, toggle_y) = hit_center(&view, &SettingsAction::TailscaleSetRunning(false))
            .expect("missing TailscaleSetRunning(false) toggle hit rect");
        assert_eq!(
            view.hit_test(toggle_x, toggle_y),
            Some(SettingsAction::TailscaleSetRunning(false))
        );

        // 3. NeedsLogin + operator_required + auth_url: shows Sign In (OpenTailscaleAuthUrl) & operator hint.
        let auth_url = "https://login.tailscale.com/a/deadbeef".to_string();
        let login_vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::NeedsLogin,
                auth_url: Some(auth_url.clone()),
                operator_required: true,
                last_error: Some(
                    "Tailscale operator permission required. Run: sudo tailscale set --operator=$USER"
                        .to_string(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { vpn: Arc::new(login_vpn.clone()), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            800,
            1.0,
        );
        let mut login_hits = HashMap::new();
        let mut next_hit_id = 1;
        let login_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &login_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut login_hits,
        );
        let mut login_labels = Vec::new();
        for node in &login_nodes {
            collect_texts(node, &mut login_labels);
        }
        for expected in ["Needs Login", "Run: sudo tailscale set --operator=$USER", "Sign In"] {
            assert!(
                login_labels.iter().any(|t| t == expected),
                "missing NeedsLogin label {expected:?}: {login_labels:?}"
            );
        }
        assert!(
            hit_center(&view, &SettingsAction::TailscaleSetRunning(true)).is_none(),
            "TailscaleSetRunning toggle should be locked when operator_required is true"
        );
        let (signin_x, signin_y) =
            hit_center(&view, &SettingsAction::OpenTailscaleAuthUrl(auth_url.clone()))
                .expect("missing OpenTailscaleAuthUrl Sign In hit rect");
        assert_eq!(
            view.hit_test(signin_x, signin_y),
            Some(SettingsAction::OpenTailscaleAuthUrl(auth_url))
        );

        // 4. NeedsLogin without auth_url falls back to TailscaleLogin; non-operator error renders.
        let login_no_url_vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::NeedsLogin,
                last_error: Some("control plane timeout".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut no_url_hits = HashMap::new();
        let mut next_hit_id = 1;
        let no_url_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &login_no_url_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut no_url_hits,
        );
        let mut no_url_labels = Vec::new();
        for node in &no_url_nodes {
            collect_texts(node, &mut no_url_labels);
        }
        assert!(no_url_labels.iter().any(|t| t == "control plane timeout"));
        assert!(no_url_hits
            .values()
            .any(|a| *a == SettingsAction::TailscaleLogin));
    }

    #[test]
    fn wifi_page_tailscale_advanced_controls_and_collapsible_peers() {
        use crate::vpn::{
            TailscaleBackendState, TailscaleExitNode, TailscalePeer, TailscaleProfile,
            TailscaleState, VpnServicesState,
        };

        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();
        let wifi = WifiState::default();

        let vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::Running,
                want_running: true,
                exit_node_id: Some("nExit1".to_string()),
                exit_node_allow_lan: true,
                corp_dns: true,
                route_all: false,
                shields_up: true,
                exit_nodes: vec![
                    TailscaleExitNode {
                        id: "nExit1".to_string(),
                        host_name: "us-sea-exit".to_string(),
                        location: Some("Seattle, US".to_string()),
                        online: true,
                    },
                    TailscaleExitNode {
                        id: "nExit2".to_string(),
                        host_name: "nl-ams-exit".to_string(),
                        location: None,
                        online: true,
                    },
                ],
                peers: vec![
                    TailscalePeer {
                        id: "p1".to_string(),
                        host_name: "peer-alpha".to_string(),
                        dns_name: "peer-alpha.tailnet.ts.net".to_string(),
                        ipv4: Some("100.64.0.21".to_string()),
                        online: true,
                        is_exit_node_option: false,
                    },
                    TailscalePeer {
                        id: "p2".to_string(),
                        host_name: String::new(),
                        dns_name: "peer-beta.tailnet.ts.net".to_string(),
                        ipv4: None,
                        online: false,
                        is_exit_node_option: false,
                    },
                ],
                profiles: vec![
                    TailscaleProfile {
                        id: "prof-1".to_string(),
                        name: "Work".to_string(),
                        login_name: "work@example.com".to_string(),
                    },
                    TailscaleProfile {
                        id: "prof-2".to_string(),
                        name: String::new(),
                        login_name: "personal@example.com".to_string(),
                    },
                ],
                current_profile_id: Some("prof-1".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { vpn: Arc::new(vpn.clone()), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            2400,
            1.0,
        );

        let mut collapsed_hits = HashMap::new();
        let mut next_hit_id = 1;
        let collapsed_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut collapsed_hits,
        );
        let mut collapsed_labels = Vec::new();
        for node in &collapsed_nodes {
            collect_texts(node, &mut collapsed_labels);
        }
        for expected in [
            "Exit Node",
            "None",
            "us-sea-exit (Seattle, US)",
            "nl-ams-exit",
            "Allow LAN Access",
            "Accept DNS (MagicDNS)",
            "Accept Subnet Routes",
            "Shields Up",
            "Account",
            "Work",
            "personal@example.com",
            "Peers",
            "Show Peers (2)",
        ] {
            assert!(
                collapsed_labels.iter().any(|t| t == expected),
                "missing collapsed label {expected:?}: {collapsed_labels:?}"
            );
        }
        for hidden in ["peer-alpha", "100.64.0.21", "peer-beta.tailnet.ts.net", "Hide Peers (2)"] {
            assert!(
                !collapsed_labels.iter().any(|t| t == hidden),
                "unexpected collapsed peer label {hidden:?}: {collapsed_labels:?}"
            );
        }

        for expected_action in [
            SettingsAction::TailscaleSetExitNode(None),
            SettingsAction::TailscaleSetExitNode(Some("nExit1".to_string())),
            SettingsAction::TailscaleSetExitNode(Some("nExit2".to_string())),
            SettingsAction::TailscaleSetExitNodeAllowLan(false),
            SettingsAction::TailscaleSetCorpDns(false),
            SettingsAction::TailscaleSetRouteAll(true),
            SettingsAction::TailscaleSetShieldsUp(false),
            SettingsAction::TailscaleSwitchProfile("prof-1".to_string()),
            SettingsAction::TailscaleSwitchProfile("prof-2".to_string()),
            SettingsAction::ToggleTailscalePeers,
        ] {
            let (cx, cy) = hit_center(&view, &expected_action)
                .unwrap_or_else(|| panic!("missing hit rect for {expected_action:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(expected_action));
        }
        assert!(
            hit_center(&view, &SettingsAction::CopyToClipboard("100.64.0.21".to_string()))
                .is_none(),
            "CopyToClipboard hit rect should not exist while peers are collapsed"
        );

        // Expand peers via toggle_tailscale_peers_expanded and re-layout.
        view.toggle_tailscale_peers_expanded();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { vpn: Arc::new(vpn.clone()), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            2400,
            1.0,
        );
        let mut expanded_hits = HashMap::new();
        let mut next_hit_id = 1;
        let expanded_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            true,
            &mut next_hit_id,
            &mut expanded_hits,
        );
        let mut expanded_labels = Vec::new();
        for node in &expanded_nodes {
            collect_texts(node, &mut expanded_labels);
        }
        for expected in [
            "Hide Peers (2)",
            "peer-alpha",
            "Online",
            "100.64.0.21",
            "peer-beta.tailnet.ts.net",
            "Offline",
        ] {
            assert!(
                expanded_labels.iter().any(|t| t == expected),
                "missing expanded label {expected:?}: {expanded_labels:?}"
            );
        }
        let (copy_x, copy_y) =
            hit_center(&view, &SettingsAction::CopyToClipboard("100.64.0.21".to_string()))
                .expect("missing CopyToClipboard hit rect when peers expanded");
        assert_eq!(
            view.hit_test(copy_x, copy_y),
            Some(SettingsAction::CopyToClipboard("100.64.0.21".to_string()))
        );
        // Peer short hostnames (both direct host_name and MagicDNS fallback) are copyable.
        assert!(
            hit_center(&view, &SettingsAction::CopyToClipboard("peer-alpha".to_string())).is_some()
        );
        assert!(
            hit_center(&view, &SettingsAction::CopyToClipboard("peer-beta".to_string())).is_some()
        );

        // Without an active exit node or multiple profiles, Allow LAN Access and Account are hidden.
        let minimal_vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::Running,
                want_running: true,
                exit_node_id: None,
                exit_nodes: vpn.tailscale.exit_nodes.clone(),
                profiles: vec![vpn.tailscale.profiles[0].clone()],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut minimal_hits = HashMap::new();
        let mut next_hit_id = 1;
        let minimal_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &minimal_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut minimal_hits,
        );
        let mut minimal_labels = Vec::new();
        for node in &minimal_nodes {
            collect_texts(node, &mut minimal_labels);
        }
        assert!(!minimal_labels.iter().any(|t| t == "Allow LAN Access"));
        assert!(!minimal_labels.iter().any(|t| t == "Account"));
        assert!(minimal_labels.iter().any(|t| t == "Exit Node"));
    }

    #[test]
    fn wifi_page_mullvad_card_hidden_when_uninstalled_and_renders_controls() {
        use crate::vpn::{
            MullvadConnectionState, MullvadCountry, MullvadQuantumMode, MullvadState,
            VpnServicesState,
        };

        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();
        let wifi = WifiState::default();

        // 1. Hidden when mullvad.installed is false.
        let mut hidden_hits = HashMap::new();
        let mut next_hit_id = 1;
        let hidden_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut hidden_hits,
        );
        let mut hidden_labels = Vec::new();
        for node in &hidden_nodes {
            collect_texts(node, &mut hidden_labels);
        }
        assert!(
            !hidden_labels.iter().any(|t| t == "Mullvad VPN"),
            "unexpected Mullvad VPN card when uninstalled: {hidden_labels:?}"
        );

        // 2. Installed + Connected with >24 countries where selected_country is past index 23.
        let mut countries: Vec<MullvadCountry> = (0..25)
            .map(|i| {
                let code = format!("c{i:02}");
                let name = format!("Country {i:02}");
                MullvadCountry { code, name }
            })
            .collect();
        countries.push(MullvadCountry { code: "se".to_string(), name: "Sweden".to_string() });

        let connected_vpn = VpnServicesState {
            mullvad: MullvadState {
                installed: true,
                state: MullvadConnectionState::Connected,
                relay_location: Some("Stockholm, Sweden (se-sto-wg-001)".to_string()),
                selected_country: Some("se".to_string()),
                countries,
                lockdown_mode: true,
                quantum_resistant: MullvadQuantumMode::On,
                last_error: Some("relay refresh warning".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { vpn: Arc::new(connected_vpn.clone()), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1000,
            1.0,
        );

        let mut connected_hits = HashMap::new();
        let mut next_hit_id = 1;
        let connected_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &connected_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut connected_hits,
        );
        let mut connected_labels = Vec::new();
        for node in &connected_nodes {
            collect_texts(node, &mut connected_labels);
        }
        for expected in [
            "Mullvad VPN",
            "Stockholm, Sweden (se-sto-wg-001)",
            "Connected",
            "Relay Location",
            "Sweden",
            "Lockdown Mode",
            "Quantum-Resistant Tunnel",
            "Auto",
            "On",
            "Off",
            "relay refresh warning",
        ] {
            assert!(
                connected_labels.iter().any(|t| t == expected),
                "missing connected Mullvad label {expected:?}: {connected_labels:?}"
            );
        }

        let country_hits: Vec<&String> = connected_hits
            .values()
            .filter_map(|act| match act {
                SettingsAction::MullvadSetCountry(code) => Some(code),
                _ => None,
            })
            .collect();
        assert_eq!(country_hits.len(), 24, "expected 24 capped country pills: {country_hits:?}");
        assert!(
            country_hits.iter().any(|c| *c == "se"),
            "selected country 'se' must be included even past index 23: {country_hits:?}"
        );

        let (disc_x, disc_y) = hit_center(&view, &SettingsAction::MullvadDisconnect)
            .expect("missing MullvadDisconnect toggle hit rect");
        assert_eq!(view.hit_test(disc_x, disc_y), Some(SettingsAction::MullvadDisconnect));

        let (country_x, country_y) =
            hit_center(&view, &SettingsAction::MullvadSetCountry("se".to_string()))
                .expect("missing MullvadSetCountry('se') hit rect");
        assert_eq!(
            view.hit_test(country_x, country_y),
            Some(SettingsAction::MullvadSetCountry("se".to_string()))
        );

        let (lock_x, lock_y) = hit_center(&view, &SettingsAction::MullvadSetLockdown(false))
            .expect("missing MullvadSetLockdown(false) hit rect");
        assert_eq!(view.hit_test(lock_x, lock_y), Some(SettingsAction::MullvadSetLockdown(false)));

        let (q_auto_x, q_auto_y) =
            hit_center(&view, &SettingsAction::MullvadSetQuantum(MullvadQuantumMode::Auto))
                .expect("missing MullvadSetQuantum(Auto) hit rect");
        assert_eq!(
            view.hit_test(q_auto_x, q_auto_y),
            Some(SettingsAction::MullvadSetQuantum(MullvadQuantumMode::Auto))
        );

        // 3. Disconnected state emits MullvadConnect and MullvadSetLockdown(true).
        let disconnected_vpn = VpnServicesState {
            mullvad: MullvadState {
                installed: true,
                state: MullvadConnectionState::Disconnected,
                lockdown_mode: false,
                quantum_resistant: MullvadQuantumMode::Auto,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut disc_hits = HashMap::new();
        let mut next_hit_id = 1;
        let disc_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &disconnected_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut disc_hits,
        );
        let mut disc_labels = Vec::new();
        for node in &disc_nodes {
            collect_texts(node, &mut disc_labels);
        }
        assert!(disc_labels.iter().any(|t| t == "Disconnected"));
        assert!(disc_hits
            .values()
            .any(|a| *a == SettingsAction::MullvadConnect));
        assert!(disc_hits
            .values()
            .any(|a| *a == SettingsAction::MullvadSetLockdown(true)));
    }

    #[test]
    fn wifi_page_warp_card_hidden_when_uninstalled_and_renders_controls() {
        use crate::vpn::{VpnServicesState, WarpConnectionState, WarpMode, WarpState};

        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();
        let wifi = WifiState::default();

        // 1. Hidden when warp.installed is false.
        let mut hidden_hits = HashMap::new();
        let mut next_hit_id = 1;
        let hidden_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut hidden_hits,
        );
        let mut hidden_labels = Vec::new();
        for node in &hidden_nodes {
            collect_texts(node, &mut hidden_labels);
        }
        assert!(
            !hidden_labels.iter().any(|t| t == "Cloudflare WARP"),
            "unexpected Cloudflare WARP card when uninstalled: {hidden_labels:?}"
        );

        // 2. Connected state: renders status pill, disconnect toggle, and mode segmented pills.
        let connected_vpn = VpnServicesState {
            warp: WarpState {
                installed: true,
                state: WarpConnectionState::Connected,
                mode: WarpMode::WarpWithDoh,
                status_detail: None,
                last_error: None,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Wifi);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { vpn: Arc::new(connected_vpn.clone()), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            800,
            1.0,
        );
        let mut connected_hits = HashMap::new();
        let mut next_hit_id = 1;
        let connected_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &connected_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut connected_hits,
        );
        let mut connected_labels = Vec::new();
        for node in &connected_nodes {
            collect_texts(node, &mut connected_labels);
        }
        for expected in ["Cloudflare WARP", "Connected", "Mode", "WARP", "DoH", "WARP + DoH"] {
            assert!(
                connected_labels.iter().any(|t| t == expected),
                "missing connected WARP label {expected:?}: {connected_labels:?}"
            );
        }
        let (disc_x, disc_y) = hit_center(&view, &SettingsAction::WarpDisconnect)
            .expect("missing WarpDisconnect toggle hit rect");
        assert_eq!(view.hit_test(disc_x, disc_y), Some(SettingsAction::WarpDisconnect));
        for mode in [WarpMode::Warp, WarpMode::Doh, WarpMode::WarpWithDoh] {
            let act = SettingsAction::WarpSetMode(mode);
            let (mx, my) =
                hit_center(&view, &act).unwrap_or_else(|| panic!("missing hit rect for {act:?}"));
            assert_eq!(view.hit_test(mx, my), Some(act));
        }

        // 3. Error + detail state: renders detail subtitle, error row, and WarpConnect toggle.
        let error_vpn = VpnServicesState {
            warp: WarpState {
                installed: true,
                state: WarpConnectionState::Error,
                mode: WarpMode::Doh,
                status_detail: Some("Registration Missing".to_string()),
                last_error: Some("warp-cli mode failed".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot { vpn: Arc::new(error_vpn.clone()), ..Default::default() },
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            800,
            1.0,
        );
        let mut error_hits = HashMap::new();
        let mut next_hit_id = 1;
        let error_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &error_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut error_hits,
        );
        let mut error_labels = Vec::new();
        for node in &error_nodes {
            collect_texts(node, &mut error_labels);
        }
        for expected in ["Cloudflare WARP", "Error", "Registration Missing", "warp-cli mode failed"]
        {
            assert!(
                error_labels.iter().any(|t| t == expected),
                "missing error WARP label {expected:?}: {error_labels:?}"
            );
        }
        let (conn_x, conn_y) = hit_center(&view, &SettingsAction::WarpConnect)
            .expect("missing WarpConnect toggle hit rect");
        assert_eq!(view.hit_test(conn_x, conn_y), Some(SettingsAction::WarpConnect));

        // 4. Connecting state: toggle emits WarpDisconnect.
        let connecting_vpn = VpnServicesState {
            warp: WarpState {
                installed: true,
                state: WarpConnectionState::Connecting,
                mode: WarpMode::Warp,
                status_detail: None,
                last_error: None,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut connecting_hits = HashMap::new();
        let mut next_hit_id = 1;
        let connecting_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &connecting_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut connecting_hits,
        );
        let mut connecting_labels = Vec::new();
        for node in &connecting_nodes {
            collect_texts(node, &mut connecting_labels);
        }
        assert!(connecting_labels.iter().any(|t| t == "Connecting"));
        assert!(connecting_hits
            .values()
            .any(|a| *a == SettingsAction::WarpDisconnect));
    }

    #[test]
    fn third_party_vpn_cards_lock_when_busy_or_operator_required_and_emit_dismiss() {
        use crate::{
            network::VpnBusyOp,
            vpn::{
                MullvadConnectionState, MullvadCountry, MullvadState, TailscaleBackendState,
                TailscaleExitNode, TailscaleProfile, TailscaleState, VpnServicesState,
                WarpConnectionState, WarpMode, WarpState,
            },
        };

        let config = ShellConfig::default();
        let wifi = WifiState::default();

        // 1. Tailscale operator_required locks all mutation controls, while NeedsLogin without auth_url
        //    also locks TailscaleLogin, NeedsMachineAuth renders guidance, and last_error emits Dismiss.
        let ts_operator_vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::NeedsLogin,
                operator_required: true,
                exit_node_id: Some("n1".to_string()),
                exit_nodes: vec![TailscaleExitNode {
                    id: "n1".to_string(),
                    host_name: "us-exit".to_string(),
                    location: None,
                    online: true,
                }],
                profiles: vec![
                    TailscaleProfile {
                        id: "p1".to_string(),
                        name: "Work".to_string(),
                        login_name: "work@example.com".to_string(),
                    },
                    TailscaleProfile {
                        id: "p2".to_string(),
                        name: "Home".to_string(),
                        login_name: "home@example.com".to_string(),
                    },
                ],
                current_profile_id: Some("p1".to_string()),
                last_error: Some("control plane unreachable".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut op_hits = HashMap::new();
        let mut next_hit_id = 1;
        let op_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &ts_operator_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut op_hits,
        );
        let mut op_labels = Vec::new();
        for node in &op_nodes {
            collect_texts(node, &mut op_labels);
        }
        assert!(op_labels.iter().any(|t| t == "control plane unreachable"));
        assert!(op_labels.iter().any(|t| t == "Dismiss"));
        assert!(op_hits
            .values()
            .any(|a| *a == SettingsAction::ClearTailscaleError));
        for forbidden in [
            SettingsAction::TailscaleSetRunning(true),
            SettingsAction::TailscaleLogin,
            SettingsAction::TailscaleSetExitNode(None),
            SettingsAction::TailscaleSetExitNode(Some("n1".to_string())),
            SettingsAction::TailscaleSetExitNodeAllowLan(true),
            SettingsAction::TailscaleSetCorpDns(true),
            SettingsAction::TailscaleSetRouteAll(true),
            SettingsAction::TailscaleSetShieldsUp(true),
            SettingsAction::TailscaleSwitchProfile("p1".to_string()),
            SettingsAction::TailscaleSwitchProfile("p2".to_string()),
        ] {
            assert!(
                !op_hits.values().any(|a| *a == forbidden),
                "Tailscale control {forbidden:?} should be locked when operator_required=true"
            );
        }

        // 2. Tailscale busy_op locks mutations but keeps OpenTailscaleAuthUrl clickable;
        //    NeedsMachineAuth renders approval guidance; Mullvad & WARP lock while busy and show Dismiss.
        let auth_url = "https://login.tailscale.com/a/busy".to_string();
        let busy_vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::NeedsMachineAuth,
                busy_op: Some(VpnBusyOp::Connecting),
                ..Default::default()
            },
            mullvad: MullvadState {
                installed: true,
                state: MullvadConnectionState::Blocked,
                blocked_reason: Some("Firewall blocking traffic".to_string()),
                countries: vec![MullvadCountry {
                    code: "se".to_string(),
                    name: "Sweden".to_string(),
                }],
                busy_op: Some(VpnBusyOp::Connecting),
                last_error: Some("mullvad timeout".to_string()),
                ..Default::default()
            },
            warp: WarpState {
                installed: true,
                state: WarpConnectionState::Disconnecting,
                mode: WarpMode::Warp,
                busy_op: Some(VpnBusyOp::Disconnecting),
                last_error: Some("warp daemon failed".to_string()),
                ..Default::default()
            },
        };
        let mut busy_hits = HashMap::new();
        let mut next_hit_id = 1;
        let busy_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &busy_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut busy_hits,
        );
        let mut busy_labels = Vec::new();
        for node in &busy_nodes {
            collect_texts(node, &mut busy_labels);
        }
        for expected in [
            "Machine approval required",
            "Approve this device in your Tailscale admin console",
            "Firewall blocking traffic",
            "Connecting…",
            "Disconnecting…",
            "mullvad timeout",
            "warp daemon failed",
        ] {
            assert!(
                busy_labels.iter().any(|t| t == expected),
                "missing expected label {expected:?}: {busy_labels:?}"
            );
        }
        assert!(busy_hits
            .values()
            .any(|a| *a == SettingsAction::ClearMullvadError));
        assert!(busy_hits
            .values()
            .any(|a| *a == SettingsAction::ClearWarpError));
        for forbidden in [
            SettingsAction::TailscaleSetRunning(true),
            SettingsAction::TailscaleSetCorpDns(true),
            SettingsAction::MullvadConnect,
            SettingsAction::MullvadDisconnect,
            SettingsAction::MullvadSetCountry("se".to_string()),
            SettingsAction::MullvadSetLockdown(true),
            SettingsAction::WarpConnect,
            SettingsAction::WarpDisconnect,
        ] {
            assert!(
                !busy_hits.values().any(|a| *a == forbidden),
                "control {forbidden:?} should be locked while busy_op is set"
            );
        }

        // 3. Tailscale NeedsLogin with auth_url keeps OpenTailscaleAuthUrl clickable even when busy,
        //    and WARP Disconnecting (not busy) renders Disconnecting spinner pill and WarpConnect toggle.
        let auth_and_warp_vpn = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::NeedsLogin,
                auth_url: Some(auth_url.clone()),
                busy_op: Some(VpnBusyOp::Connecting),
                ..Default::default()
            },
            warp: WarpState {
                installed: true,
                state: WarpConnectionState::Disconnecting,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut auth_hits = HashMap::new();
        let mut next_hit_id = 1;
        let auth_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi,
            &auth_and_warp_vpn,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut auth_hits,
        );
        let mut auth_labels = Vec::new();
        for node in &auth_nodes {
            collect_texts(node, &mut auth_labels);
        }
        assert!(auth_labels.iter().any(|t| t == "Disconnecting"));
        assert!(auth_hits
            .values()
            .any(|a| *a == SettingsAction::OpenTailscaleAuthUrl(auth_url.clone())));
        assert!(auth_hits
            .values()
            .any(|a| *a == SettingsAction::WarpConnect));
        assert!(!auth_hits
            .values()
            .any(|a| *a == SettingsAction::TailscaleSetRunning(true)));
    }

    #[test]
    fn wifi_page_vpn_and_tunnel_progress_spinners_and_disables_competing_actions() {
        use crate::{
            network::{VpnBusyOp, VpnConnection, VpnConnectionState},
            vpn::{
                MullvadConnectionState, MullvadState, TailscaleBackendState, TailscaleState,
                VpnServicesState, WarpConnectionState, WarpState,
            },
        };

        let config = ShellConfig::default();

        // 1. NM VPN busy_vpn renders spinner pill and disables competing Connect/Disconnect actions.
        let wifi_busy = WifiState {
            nm_available: true,
            vpns: vec![
                VpnConnection {
                    name: "Work VPN".to_string(),
                    uuid: "uuid-work".to_string(),
                    active: false,
                    connection_path: "/org/freedesktop/NetworkManager/Settings/10".to_string(),
                    active_path: None,
                    vpn_type: "OpenVPN".to_string(),
                    autoconnect: false,
                    ipv4: None,
                    ..Default::default()
                },
                VpnConnection {
                    name: "Backup VPN".to_string(),
                    uuid: "uuid-backup".to_string(),
                    active: true,
                    state: VpnConnectionState::Activated,
                    connection_path: "/org/freedesktop/NetworkManager/Settings/11".to_string(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/55".to_string(),
                    ),
                    vpn_type: "WireGuard".to_string(),
                    autoconnect: true,
                    ipv4: Some("10.9.0.2/24".to_string()),
                },
            ],
            busy_vpn: Some((
                "/org/freedesktop/NetworkManager/Settings/10".to_string(),
                VpnBusyOp::Connecting,
            )),
            ..Default::default()
        };
        let vpn_busy = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::Starting,
                want_running: true,
                busy_op: Some(VpnBusyOp::Connecting),
                ..Default::default()
            },
            mullvad: MullvadState {
                installed: true,
                state: MullvadConnectionState::Connecting,
                ..Default::default()
            },
            warp: WarpState {
                installed: true,
                state: WarpConnectionState::Connecting,
                ..Default::default()
            },
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1;
        let nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi_busy,
            &vpn_busy,
            None,
            1.0,
            1.0,
            None,
            1, // frame 1 => "⠙"
            None,
            false,
            &mut next_hit_id,
            &mut hits,
        );
        let mut labels = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut labels);
        }
        assert!(labels.iter().any(|t| t == "⠙"), "expected animated spinner glyph: {labels:?}");
        assert!(
            labels.iter().any(|t| t == "Connecting…"),
            "expected NM VPN / Tailscale Connecting… spinner label: {labels:?}"
        );
        assert!(
            labels.iter().any(|t| t == "Connecting"),
            "expected Mullvad / WARP Connecting spinner label: {labels:?}"
        );
        assert!(
            !hits.values().any(|a| matches!(
                a,
                SettingsAction::ConnectVpn(_) | SettingsAction::DisconnectVpn(_)
            )),
            "competing NM VPN Connect/Disconnect actions must be disabled while busy_vpn is set: {hits:?}"
        );

        // 2. NM VPN Disconnecting + Tailscale Disconnecting + Mullvad Disconnecting render spinner pills.
        let wifi_disconnecting = WifiState {
            nm_available: true,
            vpns: vec![VpnConnection {
                name: "Backup VPN".to_string(),
                uuid: "uuid-backup".to_string(),
                active: true,
                state: VpnConnectionState::Activated,
                connection_path: "/org/freedesktop/NetworkManager/Settings/11".to_string(),
                active_path: Some(
                    "/org/freedesktop/NetworkManager/ActiveConnection/55".to_string(),
                ),
                vpn_type: "WireGuard".to_string(),
                autoconnect: true,
                ipv4: Some("10.9.0.2/24".to_string()),
            }],
            busy_vpn: Some((
                "/org/freedesktop/NetworkManager/Settings/11".to_string(),
                VpnBusyOp::Disconnecting,
            )),
            ..Default::default()
        };
        let vpn_disconnecting = VpnServicesState {
            tailscale: TailscaleState {
                available: true,
                backend_state: TailscaleBackendState::Running,
                want_running: false,
                busy_op: Some(VpnBusyOp::Disconnecting),
                ..Default::default()
            },
            mullvad: MullvadState {
                installed: true,
                state: MullvadConnectionState::Disconnecting,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut disc_hits = HashMap::new();
        let mut next_hit_id = 1;
        let disc_nodes = wifi::build_wifi_page(
            &config.theme,
            &wifi_disconnecting,
            &vpn_disconnecting,
            None,
            1.0,
            1.0,
            None,
            2, // frame 2 => "⠹"
            None,
            false,
            &mut next_hit_id,
            &mut disc_hits,
        );
        let mut disc_labels = Vec::new();
        for node in &disc_nodes {
            collect_texts(node, &mut disc_labels);
        }
        assert!(disc_labels.iter().any(|t| t == "⠹"), "expected spinner glyph: {disc_labels:?}");
        assert!(
            disc_labels.iter().any(|t| t == "Disconnecting…"),
            "expected Disconnecting… spinner label: {disc_labels:?}"
        );
        assert!(
            disc_labels.iter().any(|t| t == "Disconnecting"),
            "expected Mullvad Disconnecting spinner label: {disc_labels:?}"
        );
        assert!(
            !disc_hits
                .values()
                .any(|a| matches!(a, SettingsAction::DisconnectVpn(_))),
            "DisconnectVpn should be replaced by spinner_pill while disconnecting: {disc_hits:?}"
        );
    }

    #[test]
    fn nm_vpn_shows_connecting_stage_cancel_and_vpn_error_dismiss() {
        use crate::network::{VpnConnection, VpnConnectionState};

        let config = ShellConfig::default();
        let conn_path = "/org/freedesktop/NetworkManager/Settings/42".to_string();

        for (stage, expected_label, expected_sub) in [
            (VpnConnectionState::Prepare, "Preparing…", "OpenVPN · Preparing…"),
            (VpnConnectionState::NeedAuth, "Authenticating…", "OpenVPN · Authenticating…"),
            (VpnConnectionState::Connect, "Connecting…", "OpenVPN · Connecting…"),
            (VpnConnectionState::IpConfigGet, "Getting IP…", "OpenVPN · Getting IP…"),
        ] {
            let wifi = WifiState {
                nm_available: true,
                vpns: vec![VpnConnection {
                    name: "Corp VPN".to_string(),
                    uuid: "uuid-corp".to_string(),
                    active: false,
                    state: stage,
                    connection_path: conn_path.clone(),
                    active_path: Some(
                        "/org/freedesktop/NetworkManager/ActiveConnection/7".to_string(),
                    ),
                    vpn_type: "OpenVPN".to_string(),
                    autoconnect: false,
                    ipv4: None,
                }],
                vpn_last_error: Some("VPN credentials required (no secrets)".to_string()),
                ..Default::default()
            };

            let mut hits = HashMap::new();
            let mut next_hit_id = 1;
            let nodes = wifi::build_wifi_page(
                &config.theme,
                &wifi,
                &crate::vpn::VpnServicesState::default(),
                None,
                1.0,
                1.0,
                None,
                0,
                None,
                false,
                &mut next_hit_id,
                &mut hits,
            );
            let mut labels = Vec::new();
            for node in &nodes {
                collect_texts(node, &mut labels);
            }
            assert!(
                labels.iter().any(|t| t == expected_label),
                "missing stage pill {expected_label:?}: {labels:?}"
            );
            assert!(
                labels.iter().any(|t| t == expected_sub),
                "missing stage subtitle {expected_sub:?}: {labels:?}"
            );
            assert!(
                labels.iter().any(|t| t == "Cancel"),
                "missing Cancel button for connecting stage {stage:?}: {labels:?}"
            );
            assert!(
                labels
                    .iter()
                    .any(|t| t == "VPN credentials required (no secrets)"),
                "missing vpn_last_error text: {labels:?}"
            );
            assert!(labels.iter().any(|t| t == "Dismiss"), "missing Dismiss button: {labels:?}");
            assert!(
                hits.values()
                    .any(|a| *a == SettingsAction::CancelVpnConnect(conn_path.clone())),
                "missing CancelVpnConnect hit: {hits:?}"
            );
            assert!(
                hits.values().any(|a| *a == SettingsAction::ClearVpnError),
                "missing ClearVpnError hit: {hits:?}"
            );
            assert!(
                !hits.values().any(|a| matches!(
                    a,
                    SettingsAction::ConnectVpn(_) | SettingsAction::DisconnectVpn(_)
                )),
                "Connect/Disconnect must not appear while connecting: {hits:?}"
            );
        }

        // Deactivating state (without busy_vpn) renders Disconnecting… spinner and no Cancel button.
        let deactivating_wifi = WifiState {
            nm_available: true,
            vpns: vec![VpnConnection {
                name: "Corp VPN".to_string(),
                uuid: "uuid-corp".to_string(),
                active: false,
                state: VpnConnectionState::Deactivating,
                connection_path: conn_path.clone(),
                active_path: Some("/org/freedesktop/NetworkManager/ActiveConnection/7".to_string()),
                vpn_type: "OpenVPN".to_string(),
                autoconnect: false,
                ipv4: None,
            }],
            ..Default::default()
        };
        let mut deact_hits = HashMap::new();
        let mut next_hit_id = 1;
        let deact_nodes = wifi::build_wifi_page(
            &config.theme,
            &deactivating_wifi,
            &crate::vpn::VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut deact_hits,
        );
        let mut deact_labels = Vec::new();
        for node in &deact_nodes {
            collect_texts(node, &mut deact_labels);
        }
        assert!(deact_labels.iter().any(|t| t == "Disconnecting…"), "{deact_labels:?}");
        assert!(deact_labels.iter().any(|t| t == "OpenVPN · Disconnecting…"), "{deact_labels:?}");
        assert!(
            !deact_hits.values().any(|a| matches!(
                a,
                SettingsAction::CancelVpnConnect(_)
                    | SettingsAction::ConnectVpn(_)
                    | SettingsAction::DisconnectVpn(_)
            )),
            "{deact_hits:?}"
        );

        // Failed state renders Failed subtitle and Connect button.
        let failed_wifi = WifiState {
            nm_available: true,
            vpns: vec![VpnConnection {
                name: "Corp VPN".to_string(),
                uuid: "uuid-corp".to_string(),
                active: false,
                state: VpnConnectionState::Failed,
                connection_path: conn_path.clone(),
                active_path: None,
                vpn_type: "OpenVPN".to_string(),
                autoconnect: false,
                ipv4: None,
            }],
            ..Default::default()
        };
        let mut fail_hits = HashMap::new();
        let mut next_hit_id = 1;
        let fail_nodes = wifi::build_wifi_page(
            &config.theme,
            &failed_wifi,
            &crate::vpn::VpnServicesState::default(),
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            false,
            &mut next_hit_id,
            &mut fail_hits,
        );
        let mut fail_labels = Vec::new();
        for node in &fail_nodes {
            collect_texts(node, &mut fail_labels);
        }
        assert!(fail_labels.iter().any(|t| t == "OpenVPN · Failed"), "{fail_labels:?}");
        assert!(
            fail_hits
                .values()
                .any(|a| *a == SettingsAction::ConnectVpn(conn_path.clone())),
            "{fail_hits:?}"
        );
    }

    #[test]
    fn wired_card_renders_no_cable_and_connecting_states() {
        use crate::network::{WiredDeviceState, WiredState};

        let config = ShellConfig::default();
        for (state, expected_label) in [
            (WiredDeviceState::Unavailable, "No Cable"),
            (WiredDeviceState::Connecting, "Connecting…"),
            (WiredDeviceState::Connected, "Connected"),
            (WiredDeviceState::Failed, "Failed"),
            (WiredDeviceState::Disconnected, "Disconnected"),
            (WiredDeviceState::Unmanaged, "Unmanaged"),
        ] {
            let wifi = WifiState {
                wired: WiredState {
                    available: true,
                    connected: state == WiredDeviceState::Connected,
                    state,
                    device_name: Some("enp4s0".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut hits = HashMap::new();
            let mut next_hit_id = 1;
            let nodes = wifi::build_wifi_page(
                &config.theme,
                &wifi,
                &crate::vpn::VpnServicesState::default(),
                None,
                1.0,
                1.0,
                None,
                0,
                None,
                false,
                &mut next_hit_id,
                &mut hits,
            );
            let mut labels = Vec::new();
            for node in &nodes {
                collect_texts(node, &mut labels);
            }
            assert!(
                labels.iter().any(|t| t == "Wired Ethernet"),
                "missing Wired Ethernet header for {state:?}: {labels:?}"
            );
            assert!(
                labels.iter().any(|t| t == expected_label),
                "missing status pill {expected_label:?} for {state:?}: {labels:?}"
            );
        }
    }

    #[test]
    fn dropdown_popover_toggles_selects_option_and_dismisses_on_escape_or_outside_click() {
        let mut view = SettingsView::new();
        assert_eq!(view.open_dropdown_id(), None);

        // Toggle open & closed.
        assert!(view.toggle_dropdown(DropdownId::Timezone));
        assert_eq!(view.open_dropdown_id(), Some(DropdownId::Timezone));
        assert!(!view.toggle_dropdown(DropdownId::Timezone));
        assert_eq!(view.open_dropdown_id(), None);

        // Opening another dropdown replaces any open state; Escape dismisses and requests redraw.
        assert!(view.toggle_dropdown(DropdownId::DisplayResolution));
        assert_eq!(view.open_dropdown_id(), Some(DropdownId::DisplayResolution));
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Redraw
        );
        assert_eq!(view.open_dropdown_id(), None);
        assert_eq!(
            view.handle_key(xkbcommon::xkb::keysyms::KEY_Escape, "", KeyModifiers::default()),
            SettingsKeyOutcome::Unhandled
        );

        // Switching pages closes an open dropdown.
        assert!(view.toggle_dropdown(DropdownId::SoundOutput));
        assert_eq!(view.open_dropdown_id(), Some(DropdownId::SoundOutput));
        view.set_active_page(SettingsPage::Sound);
        assert_eq!(view.open_dropdown_id(), None);

        // Opening a modal closes an open dropdown.
        assert!(view.toggle_dropdown(DropdownId::LauncherTerminal));
        assert_eq!(view.open_dropdown_id(), Some(DropdownId::LauncherTerminal));
        view.open_add_notification_app_modal();
        assert_eq!(view.open_dropdown_id(), None);
        view.close_modal();

        // Popover shell + option rows lay out, hit-test options, swallow card padding,
        // and return CloseDropdown on outside backdrop click.
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let options = vec![
            DropdownOption {
                label: "1920x1080".to_string(),
                subtitle: None,
                selected: true,
                action: SettingsAction::SetOutputMode(
                    "DP-1".to_string(),
                    "1920x1080@60".to_string(),
                ),
            },
            DropdownOption {
                label: "2560x1440".to_string(),
                subtitle: Some("Recommended".to_string()),
                selected: false,
                action: SettingsAction::SetOutputMode(
                    "DP-1".to_string(),
                    "2560x1440@60".to_string(),
                ),
            },
        ];
        let mut hits = HashMap::new();
        let shell = widgets::build_dropdown_popover_shell(
            &config.theme,
            300.0,
            200.0,
            240.0,
            120.0,
            920.0,
            640.0,
            1.0,
            1.0,
            &mut hits,
        );
        let shell_layout = compute_layout(&shell, 920.0, 640.0, &mut text);
        let slot_hr = shell_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_DROPDOWN_LIST_SLOT)
            .expect("missing HIT_DROPDOWN_LIST_SLOT");
        let mut list_hits = HashMap::new();
        let rows = widgets::build_dropdown_option_rows(
            &config.theme,
            &options,
            slot_hr.rect.width,
            None,
            1.0,
            1.0,
            &mut list_hits,
        );
        let mut list_layout = compute_layout(&rows, slot_hr.rect.width, 1024.0, &mut text);
        offset_layout(&mut list_layout, slot_hr.rect.x, slot_hr.rect.y);

        // Backdrop outside the card returns CloseDropdown.
        let outside_id = shell_layout
            .hit_test(40.0, 40.0)
            .expect("outside backdrop hit");
        assert_eq!(hits.get(&outside_id), Some(&SettingsAction::CloseDropdown));

        // Card padding inside (300..540, 200..320) hits HIT_DROPDOWN_CARD (not CloseDropdown).
        let card_pad_id = shell_layout
            .hit_test(302.0, 202.0)
            .expect("card padding hit");
        assert_eq!(card_pad_id, HIT_DROPDOWN_CARD);
        assert_eq!(hits.get(&card_pad_id), None);

        // Option rows map to their expected actions.
        let opt2_id = list_layout
            .hit_test(slot_hr.rect.x + 20.0, slot_hr.rect.y + 42.0)
            .expect("option 2 hit");
        assert_eq!(
            list_hits.get(&opt2_id),
            Some(&SettingsAction::SetOutputMode("DP-1".to_string(), "2560x1440@60".to_string()))
        );

        // close_dropdown returns true when open and false when already closed.
        assert!(view.toggle_dropdown(DropdownId::KeyboardLayout));
        assert!(view.close_dropdown());
        assert!(!view.close_dropdown());
    }

    #[test]
    fn fingerprint_section_hidden_when_unavailable() {
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let about = SystemAboutInfo::default();
        let desktop = DesktopUiData::default();
        let status = SettingsStatus::default();

        let mut hits = HashMap::new();
        let mut dropdowns = HashMap::new();
        let mut next_hit_id = FIRST_CONTENT_HIT_ID;
        assert!(fingerprint::build_fingerprint_section(
            &dbus.fingerprint,
            "right-index-finger",
            &config.theme,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        )
        .is_none());

        let nodes = pages::build_page_content_with_options(
            SettingsPage::UsersAbout,
            &config,
            &compositor,
            &dbus,
            &DdcSnapshot::default(),
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            None,
            false,
            "right-index-finger",
            None,
            None,
            &mut dropdowns,
            &mut hits,
        );
        let mut texts = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut texts);
        }
        assert!(
            !texts.iter().any(|t| t.contains("Fingerprint")),
            "unexpected fingerprint texts when unavailable: {texts:?}"
        );

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::UsersAbout);
        let mut text = TextEngine::new();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            &status,
            920,
            640,
            1.0,
        );
        assert!(!view.content_hits.values().any(|act| matches!(
            act,
            SettingsAction::ToggleDropdown(DropdownId::FingerprintFinger)
                | SettingsAction::StartFingerprintEnroll(_)
                | SettingsAction::CancelFingerprintEnroll
                | SettingsAction::DeleteAllFingerprints
                | SettingsAction::SelectFingerprintFinger(_)
        )));
    }

    #[test]
    fn fingerprint_section_emits_enroll_cancel_and_delete_actions() {
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let about = SystemAboutInfo::default();
        let desktop = DesktopUiData::default();
        let status = SettingsStatus::default();
        let mut text = TextEngine::new();

        // 1. Sensor available with 0 enrolled fingers: shows "No fingerprints enrolled",
        //    Enroll button, and omits Delete All Fingerprints.
        let mut dbus = DbusSnapshot::default();
        dbus.fingerprint.probed = true;
        dbus.fingerprint.available = true;
        dbus.fingerprint.scan_type = "press".to_string();

        let mut dropdowns = HashMap::new();
        let mut hits = HashMap::new();
        let nodes = pages::build_page_content_with_options(
            SettingsPage::UsersAbout,
            &config,
            &compositor,
            &dbus,
            &DdcSnapshot::default(),
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            None,
            false,
            "right-index-finger",
            None,
            None,
            &mut dropdowns,
            &mut hits,
        );
        let mut empty_texts = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut empty_texts);
        }
        assert!(empty_texts
            .iter()
            .any(|t| t == "Fingerprint Authentication"));
        assert!(empty_texts
            .iter()
            .any(|t| t.contains("No fingerprints enrolled")));
        assert!(empty_texts.iter().any(|t| t.contains("press")));

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::UsersAbout);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            &status,
            920,
            900,
            1.0,
        );
        assert!(
            hit_center(&view, &SettingsAction::DeleteAllFingerprints).is_none(),
            "Delete All Fingerprints should be hidden when no fingers are enrolled"
        );
        let enroll_default =
            SettingsAction::StartFingerprintEnroll("right-index-finger".to_string());
        let (ex, ey) = hit_center(&view, &enroll_default).expect("missing enroll hit");
        assert_eq!(view.hit_test(ex, ey), Some(enroll_default));

        // 2. Sensor with 1 enrolled finger: dropdown selects a different finger,
        //    Enroll emits the selected finger, and Delete All Fingerprints is clickable.
        dbus.fingerprint.enrolled_fingers = vec!["right-index-finger".to_string()];
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            &status,
            920,
            900,
            1.0,
        );
        open_dropdown_and_hit_option(
            &mut view,
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &desktop,
            &status,
            920,
            900,
            DropdownId::FingerprintFinger,
            &SettingsAction::SelectFingerprintFinger("left-thumb".to_string()),
        );
        view.close_dropdown();
        view.set_selected_enroll_finger("left-thumb".to_string());
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            &status,
            920,
            900,
            1.0,
        );

        let enroll_thumb = SettingsAction::StartFingerprintEnroll("left-thumb".to_string());
        let (ex, ey) = hit_center(&view, &enroll_thumb).expect("missing enroll hit for left-thumb");
        assert_eq!(view.hit_test(ex, ey), Some(enroll_thumb));

        let (dx, dy) = hit_center(&view, &SettingsAction::DeleteAllFingerprints)
            .expect("missing delete all fingerprints hit");
        assert_eq!(view.hit_test(dx, dy), Some(SettingsAction::DeleteAllFingerprints));

        // 3. During enrollment: Cancel button emits CancelFingerprintEnroll.
        dbus.fingerprint.enroll = crate::dbus::FingerprintEnrollPhase::Enrolling {
            finger: "left-thumb".to_string(),
            completed_stages: 1,
            total_stages: 5,
            status_message: "Touch the sensor...".to_string(),
        };
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            &status,
            920,
            900,
            1.0,
        );
        let (cx, cy) = hit_center(&view, &SettingsAction::CancelFingerprintEnroll)
            .expect("missing cancel hit");
        assert_eq!(view.hit_test(cx, cy), Some(SettingsAction::CancelFingerprintEnroll));
    }

    #[test]
    fn fingerprint_section_renders_progress_during_enrollment() {
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let about = SystemAboutInfo::default();
        let desktop = DesktopUiData::default();
        let status = SettingsStatus::default();

        let mut dbus = DbusSnapshot::default();
        dbus.fingerprint.probed = true;
        dbus.fingerprint.available = true;
        dbus.fingerprint.scan_type = "swipe".to_string();
        dbus.fingerprint.num_enroll_stages = 5;
        dbus.fingerprint.enrolled_fingers = vec!["right-index-finger".to_string()];
        dbus.fingerprint.enroll = crate::dbus::FingerprintEnrollPhase::Enrolling {
            finger: "left-index-finger".to_string(),
            completed_stages: 2,
            total_stages: 5,
            status_message: "Scan accepted — lift and touch again".to_string(),
        };

        let mut dropdowns = HashMap::new();
        let mut hits = HashMap::new();
        let nodes = pages::build_page_content_with_options(
            SettingsPage::UsersAbout,
            &config,
            &compositor,
            &dbus,
            &DdcSnapshot::default(),
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            None,
            0,
            None,
            None,
            false,
            "right-index-finger",
            None,
            None,
            &mut dropdowns,
            &mut hits,
        );
        let mut texts = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut texts);
        }

        assert!(texts.iter().any(|t| t == "Fingerprint Authentication"));
        assert!(texts.iter().any(|t| t.contains("1 enrolled")));
        assert!(texts.iter().any(|t| t.contains("swipe")));
        assert!(texts.iter().any(|t| t == "Right Index Finger"));
        assert!(texts.iter().any(|t| t.contains("Left Index Finger")));
        assert!(texts.iter().any(|t| t == "2 / 5"));
        assert!(texts
            .iter()
            .any(|t| t == "Scan accepted — lift and touch again"));
        assert!(texts.iter().any(|t| t == "Cancel"));

        assert!(hits
            .values()
            .any(|a| matches!(a, SettingsAction::CancelFingerprintEnroll)));
        assert!(!hits.values().any(|a| matches!(
            a,
            SettingsAction::StartFingerprintEnroll(_) | SettingsAction::DeleteAllFingerprints
        )));

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::UsersAbout);
        let mut text = TextEngine::new();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            &status,
            920,
            900,
            1.0,
        );
        assert!(view
            .content_hits
            .values()
            .any(|a| matches!(a, SettingsAction::CancelFingerprintEnroll)));
    }

    #[test]
    fn power_page_renders_lid_and_battery_policy_controls() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::Power);
        let mut text = TextEngine::new();
        let mut config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let status = SettingsStatus::default();

        // Desktop without lid or battery: keeps Lock screen before suspend, hides lid/battery controls.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &DbusSnapshot::default(),
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1600,
            1.0,
        );
        let lock_toggle_pos = hit_center(&view, &SettingsAction::SetPowerLockBeforeSuspend(false))
            .expect("missing SetPowerLockBeforeSuspend(false) hit");
        assert_eq!(
            view.hit_test(lock_toggle_pos.0, lock_toggle_pos.1),
            Some(SettingsAction::SetPowerLockBeforeSuspend(false))
        );
        assert!(hit_center(&view, &SettingsAction::ToggleDropdown(DropdownId::PowerLidCloseAc))
            .is_none());
        assert!(hit_center(
            &view,
            &SettingsAction::ToggleDropdown(DropdownId::PowerLidCloseBattery)
        )
        .is_none());
        assert!(hit_center(&view, &SettingsAction::SetPowerIgnoreLidWhenDocked(false)).is_none());
        assert!(hit_center(&view, &SettingsAction::SetPowerLowBatteryPct(20)).is_none());
        assert!(hit_center(
            &view,
            &SettingsAction::ToggleDropdown(DropdownId::PowerCriticalBatteryAction),
        )
        .is_none());

        // Laptop with lid + battery + custom thresholds + hibernate capability (no hybrid sleep).
        config.power.low_battery_percent = 18;
        config.power.critical_battery_percent = 10;
        config.power.critical_action_percent = 4;
        let dbus = DbusSnapshot {
            battery: BatteryState {
                is_present: true,
                percentage: 68.0,
                status: BatteryStatus::Discharging,
                time_to_empty_secs: 3600,
                time_to_full_secs: 0,
                energy_rate_watts: None,
            },
            upower_root: UpowerRootState {
                synced: true,
                lid_is_present: true,
                lid_is_closed: false,
                on_battery: true,
            },
            power_capabilities: PowerCapabilities {
                can_suspend: true,
                can_hibernate: true,
                can_hybrid_sleep: false,
            },
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1600,
            1.0,
        );

        let mut texts = Vec::new();
        let mut dummy_hits = HashMap::new();
        for node in &pages::build_page_content(
            SettingsPage::Power,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut dummy_hits,
        ) {
            collect_texts(node, &mut texts);
        }
        assert!(texts.iter().any(|t| t == "Lid & Suspend"));
        assert!(texts.iter().any(|t| t == "Battery Alerts"));
        assert!(texts.iter().any(|t| t == "Custom: 18%"));
        assert!(texts.iter().any(|t| t == "Custom: 4%"));

        // Direct hits: docked toggle, lock toggle, and filtered battery threshold pills.
        for target in [
            SettingsAction::SetPowerIgnoreLidWhenDocked(false),
            SettingsAction::SetPowerLockBeforeSuspend(false),
            SettingsAction::SetPowerLowBatteryPct(15),
            SettingsAction::SetPowerLowBatteryPct(20),
            SettingsAction::SetPowerLowBatteryPct(25),
            SettingsAction::SetPowerLowBatteryPct(30),
            SettingsAction::SetPowerCriticalBatteryPct(8),
            SettingsAction::SetPowerCriticalBatteryPct(10),
            SettingsAction::SetPowerCriticalBatteryPct(12),
            SettingsAction::SetPowerCriticalBatteryPct(15),
            SettingsAction::SetPowerCriticalActionPct(3),
            SettingsAction::SetPowerCriticalActionPct(5),
            SettingsAction::SetPowerCriticalActionPct(7),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        // Ordering filter hides invalid thresholds (low=15, critical=10, action=8 -> critical 8/15 filtered out).
        config.power.low_battery_percent = 15;
        config.power.critical_battery_percent = 10;
        config.power.critical_action_percent = 8;
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1600,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::SetPowerCriticalBatteryPct(8)).is_none());
        assert!(hit_center(&view, &SettingsAction::SetPowerCriticalBatteryPct(15)).is_none());
        assert!(hit_center(&view, &SettingsAction::SetPowerCriticalBatteryPct(12)).is_some());
        assert!(hit_center(&view, &SettingsAction::SetPowerLowBatteryPct(15)).is_some());
        assert!(hit_center(&view, &SettingsAction::SetPowerCriticalActionPct(3)).is_some());

        // Dropdowns: AC excludes Hibernate/HybridSleep; Battery & Critical Action include Hibernate, exclude HybridSleep.
        for (dropdown_id, target) in [
            (
                DropdownId::PowerLidCloseAc,
                SettingsAction::SetPowerLidCloseAc(LidCloseAction::Ignore),
            ),
            (DropdownId::PowerLidCloseAc, SettingsAction::SetPowerLidCloseAc(LidCloseAction::Lock)),
            (
                DropdownId::PowerLidCloseAc,
                SettingsAction::SetPowerLidCloseAc(LidCloseAction::PowerOffOutputs),
            ),
            (
                DropdownId::PowerLidCloseAc,
                SettingsAction::SetPowerLidCloseAc(LidCloseAction::Suspend),
            ),
            (
                DropdownId::PowerLidCloseBattery,
                SettingsAction::SetPowerLidCloseBattery(LidCloseAction::Ignore),
            ),
            (
                DropdownId::PowerLidCloseBattery,
                SettingsAction::SetPowerLidCloseBattery(LidCloseAction::Lock),
            ),
            (
                DropdownId::PowerLidCloseBattery,
                SettingsAction::SetPowerLidCloseBattery(LidCloseAction::PowerOffOutputs),
            ),
            (
                DropdownId::PowerLidCloseBattery,
                SettingsAction::SetPowerLidCloseBattery(LidCloseAction::Suspend),
            ),
            (
                DropdownId::PowerLidCloseBattery,
                SettingsAction::SetPowerLidCloseBattery(LidCloseAction::Hibernate),
            ),
            (
                DropdownId::PowerCriticalBatteryAction,
                SettingsAction::SetPowerCriticalBatteryAction(CriticalBatteryAction::Ignore),
            ),
            (
                DropdownId::PowerCriticalBatteryAction,
                SettingsAction::SetPowerCriticalBatteryAction(CriticalBatteryAction::Suspend),
            ),
            (
                DropdownId::PowerCriticalBatteryAction,
                SettingsAction::SetPowerCriticalBatteryAction(CriticalBatteryAction::Hibernate),
            ),
            (
                DropdownId::PowerCriticalBatteryAction,
                SettingsAction::SetPowerCriticalBatteryAction(CriticalBatteryAction::PowerOff),
            ),
        ] {
            open_dropdown_and_hit_option(
                &mut view,
                &mut text,
                &config,
                &compositor,
                &dbus,
                &audio,
                &DesktopUiData::default(),
                &status,
                920,
                1600,
                dropdown_id,
                &target,
            );
        }

        // Verify AC dropdown does not expose Hibernate, and HybridSleep is omitted when unsupported.
        assert!(view.close_dropdown());
        view.toggle_dropdown(DropdownId::PowerLidCloseAc);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1600,
            1.0,
        );
        assert!(hit_center(&view, &SettingsAction::SetPowerLidCloseAc(LidCloseAction::Hibernate))
            .is_none());
        assert!(view.close_dropdown());
        view.toggle_dropdown(DropdownId::PowerLidCloseBattery);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &audio,
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1600,
            1.0,
        );
        assert!(hit_center(
            &view,
            &SettingsAction::SetPowerLidCloseBattery(LidCloseAction::HybridSleep)
        )
        .is_none());
    }

    #[test]
    fn datetime_page_renders_weather_controls_and_location_modal() {
        assert_eq!(SettingsPage::from_cli_name("weather"), Some(SettingsPage::DateTime));
        assert_eq!(SettingsPage::from_cli_name("calendar"), Some(SettingsPage::DateTime));

        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::DateTime);
        let mut text = TextEngine::new();
        let mut config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        // Scroll down far enough if needed, or check full page tree + layout hit-tests.
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1000,
            1.0,
        );

        let mut texts = Vec::new();
        let mut page_hits = HashMap::new();
        for node in &pages::build_page_content(
            SettingsPage::DateTime,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            None,
            1.0,
            1.0,
            &mut page_hits,
        ) {
            collect_texts(node, &mut texts);
        }
        assert!(texts.iter().any(|t| t == "Weather"), "missing Weather header in {texts:?}");
        assert!(texts.iter().any(|t| t == "Not set"), "missing Not set location in {texts:?}");
        assert!(
            texts.iter().any(|t| t == "Choose City..."),
            "missing Choose City... button in {texts:?}"
        );

        for target in [
            SettingsAction::SetWeatherEnabled(true),
            SettingsAction::SetWeatherShowInBar(true),
            SettingsAction::SetWeatherAutoLocation(true),
            SettingsAction::OpenWeatherLocationModal,
            SettingsAction::SetWeatherTempUnit(TemperatureUnit::Celsius),
            SettingsAction::SetWeatherTempUnit(TemperatureUnit::Fahrenheit),
            SettingsAction::SetWeatherWindUnit(WindSpeedUnit::Kmh),
            SettingsAction::SetWeatherWindUnit(WindSpeedUnit::Mph),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing hit rect for {target:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        // Configured weather state updates location display and toggle target values.
        config.weather.enabled = true;
        config.weather.show_in_bar = true;
        config.weather.auto_location = true;
        config.weather.location_name = Some("Paris, France".to_string());
        config.weather.temperature_unit = TemperatureUnit::Fahrenheit;
        config.weather.wind_unit = WindSpeedUnit::Mph;
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            1000,
            1.0,
        );
        for target in [
            SettingsAction::SetWeatherEnabled(false),
            SettingsAction::SetWeatherShowInBar(false),
            SettingsAction::SetWeatherAutoLocation(false),
        ] {
            let (cx, cy) = hit_center(&view, &target)
                .unwrap_or_else(|| panic!("missing flipped toggle hit rect for {target:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(target));
        }

        // Weather location modal: query typing, Enter -> SearchWeatherLocation, results, error, Escape.
        use xkbcommon::xkb::keysyms;
        let no_mods = KeyModifiers::default();
        view.open_weather_location_modal();
        assert_eq!(view.weather_location_query(), Some(""));
        for ch in "Paris".chars() {
            let s = ch.to_string();
            assert_eq!(view.handle_key(ch as u32, &s, no_mods), SettingsKeyOutcome::Redraw);
        }
        assert_eq!(view.weather_location_query(), Some("Paris"));
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SearchWeatherLocation)
        );

        view.set_weather_searching(true);
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        let mut searching_texts = Vec::new();
        let mut modal_hits = HashMap::new();
        let searching_node = datetime::build_weather_location_modal(
            &config.theme,
            &TextInput::default(),
            &[],
            true,
            None,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            &mut modal_hits,
        );
        collect_texts(&searching_node, &mut searching_texts);
        assert!(
            searching_texts
                .iter()
                .any(|t| t == "Searching Open-Meteo..."),
            "missing searching indicator in {searching_texts:?}"
        );

        view.set_weather_search_results(Ok(vec![GeoSearchResult {
            name: "Paris".to_string(),
            admin1: Some("Île-de-France".to_string()),
            country: Some("France".to_string()),
            latitude: 48.8566,
            longitude: 2.3522,
        }]));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        let expected_select = SettingsAction::SelectWeatherLocation {
            name: "Paris, France".to_string(),
            lat_e4: 488_566,
            lon_e4: 23_522,
        };
        let select_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| (*act == expected_select).then_some(*id))
            .expect("missing result row hit in WeatherLocation modal");
        let select_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == select_id)
            .expect("missing result row hit rect")
            .rect;
        assert_eq!(
            view.hit_test(
                select_rect.x + select_rect.width * 0.5,
                select_rect.y + select_rect.height * 0.5,
            ),
            Some(expected_select)
        );

        let search_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| (*act == SettingsAction::SearchWeatherLocation).then_some(*id))
            .expect("missing Search button hit in WeatherLocation modal");
        let search_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == search_id)
            .expect("missing Search button hit rect")
            .rect;
        assert_eq!(
            view.hit_test(
                search_rect.x + search_rect.width * 0.5,
                search_rect.y + search_rect.height * 0.5,
            ),
            Some(SettingsAction::SearchWeatherLocation)
        );

        let cancel_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| {
                (*id != HIT_MODAL_BACKDROP && *act == SettingsAction::CancelModal).then_some(*id)
            })
            .expect("missing Cancel button hit in WeatherLocation modal");
        let cancel_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == cancel_id)
            .expect("missing Cancel button hit rect")
            .rect;
        assert_eq!(
            view.hit_test(
                cancel_rect.x + cancel_rect.width * 0.5,
                cancel_rect.y + cancel_rect.height * 0.5,
            ),
            Some(SettingsAction::CancelModal)
        );
        // Backdrop outside card also cancels modal.
        assert_eq!(view.hit_test(10.0, 10.0), Some(SettingsAction::CancelModal));

        // Error state renders error text.
        view.set_weather_search_results(Err("network offline".to_string()));
        assert!(matches!(
            view.modal(),
            Some(SettingsModal::WeatherLocation { error: Some(e), .. }) if e == "network offline"
        ));

        // Escape closes modal.
        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
    }

    #[test]
    fn modal_text_input_hit_rect_is_ibeam_only_and_excluded_from_hit_test() {
        let mut view = SettingsView::new();
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        // WeatherLocation single-field modal uses HIT_MODAL_TEXT_INPUT.
        view.open_weather_location_modal();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );

        assert_eq!(view.modal_input_rects.len(), 1);
        assert!(
            !view
                .modal_layout
                .hit_rects
                .iter()
                .any(|hr| hr.id == HIT_MODAL_TEXT_INPUT),
            "HIT_MODAL_TEXT_INPUT must be extracted from modal_layout.hit_rects"
        );

        let input_rect = view.modal_input_rects[0];
        let ix = input_rect.x + input_rect.width * 0.5;
        let iy = input_rect.y + input_rect.height * 0.5;
        assert!(view.is_over_text_input(ix, iy));
        assert!(!view.is_over_interactive(ix, iy));

        // Backdrop is neither text input nor interactive.
        assert!(!view.is_over_text_input(10.0, 10.0));
        assert!(!view.is_over_interactive(10.0, 10.0));

        // Cancel button is interactive, not a text input.
        let cancel_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| {
                (*id != HIT_MODAL_BACKDROP && *act == SettingsAction::CancelModal).then_some(*id)
            })
            .expect("missing Cancel button hit");
        let cancel_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == cancel_id)
            .expect("missing Cancel button rect")
            .rect;
        let cx = cancel_rect.x + cancel_rect.width * 0.5;
        let cy = cancel_rect.y + cancel_rect.height * 0.5;
        assert!(!view.is_over_text_input(cx, cy));
        assert!(view.is_over_interactive(cx, cy));

        // Closing modal clears modal_input_rects and returns false.
        view.close_modal();
        assert!(view.modal_input_rects.is_empty());
        assert!(!view.is_over_text_input(ix, iy));

        // Multi-field AddAutostart modal routes via FocusAddAutostartField(_).
        view.open_add_autostart_modal();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(view.modal_input_rects.is_empty());
        let field_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| {
                (*act == SettingsAction::FocusAddAutostartField(1)).then_some(*id)
            })
            .expect("missing FocusAddAutostartField(1) hit");
        let field_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == field_id)
            .expect("missing FocusAddAutostartField(1) rect")
            .rect;
        let fx = field_rect.x + field_rect.width * 0.5;
        let fy = field_rect.y + field_rect.height * 0.5;
        assert!(view.is_over_text_input(fx, fy));
        assert!(view.is_over_interactive(fx, fy));

        // Multi-field scrollable AddPrinter modal routes via modal_body_layout and FocusAddPrinterField(_).
        view.open_add_printer_modal();
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &DesktopUiData::default(),
            &status,
            920,
            640,
            1.0,
        );
        assert!(view.modal_input_rects.is_empty());
        let uri_id = view
            .modal_body_hits
            .iter()
            .find_map(|(id, act)| {
                (*act == SettingsAction::FocusAddPrinterField(AddPrinterField::Uri)).then_some(*id)
            })
            .expect("missing FocusAddPrinterField(Uri) hit");
        let uri_rect = view
            .modal_body_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == uri_id)
            .expect("missing FocusAddPrinterField(Uri) rect")
            .rect;
        let ux = uri_rect.x + uri_rect.width * 0.5;
        let uy = uri_rect.y + uri_rect.height * 0.5;
        assert!(view.is_over_text_input(ux, uy));
        assert!(view.is_over_interactive(ux, uy));
    }
}
