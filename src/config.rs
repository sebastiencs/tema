use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env,
    ffi::OsString,
    fmt, fs,
    io::ErrorKind,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

use {
    anyhow::{anyhow, bail, Context},
    inotify::{EventMask, Inotify, WatchDescriptor, WatchMask},
    xkbcommon::xkb,
};

use crate::{
    animation_config::{compile as compile_animations, AnimationsConfig, AnimationsConfigFile},
    clients::{ClientManagerAction, Resolved},
    drm::{
        kick_visual_animation_pump, request_cursor_outputs_for_points, request_outputs,
        request_outputs_for_points,
    },
    io_uring::{
        model::IoUringAction,
        ring::{PollCompleted, RingId},
    },
    process::{ChildExit, ProcessEvent, ProcessManager, ProcessManagerAction, SpawnRequest},
    protocol_generated::WlSurfaceId,
    runner::{Dispatcher, Model, ModelAction, Redispatcher, ShutdownReason},
    seats::SeatId,
    state::{FractionalScale, ManagedWindowMode, State, WorkspaceGroupId, WorkspaceId},
    window::WindowId,
    window_rules::{WindowRule, WindowRuleFile},
    xkb::{KeyboardState, Xkb},
};

const CONFIG_DIR_NAME: &str = "tema";
const CONFIG_FILE_NAME: &str = "config.kdl";
const DEFAULT_CURSOR_THEME: &str = "tema";
const DEFAULT_CURSOR_SIZE: u32 = 24;
const INOTIFY_BUFFER_SIZE: usize = 4096;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// `general.vrr` and `[output.vrr]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VrrMode {
    /// Never variable.
    Off,
    /// Variable whenever the output supports it (the behavior before this setting).
    On,
    /// Variable only while the output's fullscreen window has content type video or game.
    Auto,
}

/// `general.drr` and per-output `drr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrrMode {
    /// Never step down refresh rate on idle.
    Off,
    /// Step down on idle only while running on battery power.
    Battery,
    /// Step down on idle regardless of power source.
    Auto,
}

/// `general.supersample-2x` and per-output `supersample-2x`.
///
/// Controls Retina-style 2× supersampling for fractional scales strictly between
/// `1.0` and `2.0` (inactive at integer scales such as `1.0`, `2.0`, `3.0`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SupersampleMode {
    /// Disable 2× supersampling and use native fractional scaling directly.
    Off,
    /// Enable 2× supersampling automatically: uses hardware KMS plane scaling
    /// on Apple Silicon DCP, or two-pass linear-light FP16 GPU downsampling on
    /// renderers that support it, falling back to native fractional scaling.
    #[default]
    Auto,
}

impl fmt::Display for SupersampleMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "off",
            Self::Auto => "auto",
        })
    }
}

/// `general.supersample-filter`.
///
/// Separable two-pass linear-light downsampling kernel used by `gpu-2pass`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SupersampleFilter {
    /// Catmull-Rom cubic (`B=0, C=0.5`): balanced sharpness and ringing.
    #[default]
    Catmull,
    /// 2-lobe Lanczos windowed sinc: sharpest detail with slight high-contrast ringing.
    Lanczos2,
    /// Mitchell-Netravali cubic (`B=1/3, C=1/3`): smoothest anti-aliasing, minimal ringing.
    Mitchell,
}

impl fmt::Display for SupersampleFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Catmull => "catmull",
            Self::Lanczos2 => "lanczos2",
            Self::Mitchell => "mitchell",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputScaleSetting {
    Auto,
    Fixed(FractionalScale),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputModeConfig {
    pub width: i32,
    pub height: i32,
    /// Optional refresh rate in millihertz (`None` = keep current mode if already at
    /// `width × height`, otherwise pick the highest available refresh for `width × height`).
    pub refresh_mhz: Option<i32>,
}

/// `srgb` is the IEC 61966-2-1 piecewise transfer, `compound_power_2_4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputColorTransfer {
    Gamma22,
    Srgb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputColorPrimaries {
    Srgb,
    Edid,
}

/// Per-connector color description. SDR minimum luminance stays 0.2 cd/m².
#[derive(Clone, Copy, Debug)]
pub struct OutputColorConfig {
    pub tf: OutputColorTransfer,
    pub primaries: OutputColorPrimaries,
    /// `hdr` asks for a PQ BT.2020 output. It stays SDR unless the EDID and the
    /// connector both allow it.
    pub mode: OutputColorMode,
    /// Reference white, in cd/m². An omitted value is 203 while HDR is active
    /// and 80 otherwise.
    pub sdr_white: f64,
    /// `false` when the file omitted `sdr_white`, so a rejected HDR request
    /// keeps the SDR default of 80.
    pub sdr_white_explicit: bool,
    /// `8` keeps `XRGB8888`. `10` prefers `XRGB2101010`, then `XBGR2101010`.
    /// An active HDR mode prefers those 10-bit formats too.
    pub bitdepth: u8,
    /// Replaces the EDID minimum luminance when set.
    pub min_luminance: Option<f64>,
    /// Replaces the EDID maximum luminance when set.
    pub max_luminance: Option<f64>,
    /// Replaces the EDID maximum frame-average luminance when set.
    pub max_fall: Option<f64>,
}

/// `mode` in `[output.color]`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OutputColorMode {
    Sdr,
    Hdr,
}

impl OutputColorConfig {
    pub const DEFAULT: Self = Self {
        tf: OutputColorTransfer::Gamma22,
        primaries: OutputColorPrimaries::Srgb,
        mode: OutputColorMode::Sdr,
        sdr_white: 80.0,
        sdr_white_explicit: false,
        bitdepth: 8,
        min_luminance: None,
        max_luminance: None,
        max_fall: None,
    };

    /// Reference white actually used. A rejected HDR request does not inherit
    /// the implicit 203 cd/m² default.
    pub fn reference_white(self, hdr_active: bool) -> f64 {
        if hdr_active || self.mode == OutputColorMode::Sdr || self.sdr_white_explicit {
            self.sdr_white
        } else {
            80.0
        }
    }
}

/// A 10-bit scanout buffer is requested by `bitdepth = 10` or by an active HDR mode.
///
/// `hdr_active` is true only after the EDID and connector checks pass.
pub fn ten_bit_scanout(color: &OutputColorConfig, hdr_active: bool) -> bool {
    hdr_active || color.bitdepth == 10
}

impl PartialEq for OutputColorConfig {
    fn eq(&self, other: &Self) -> bool {
        self.tf == other.tf
            && self.primaries == other.primaries
            && self.mode == other.mode
            && self.sdr_white.to_bits() == other.sdr_white.to_bits()
            && self.sdr_white_explicit == other.sdr_white_explicit
            && self.bitdepth == other.bitdepth
            && optional_bits(self.min_luminance) == optional_bits(other.min_luminance)
            && optional_bits(self.max_luminance) == optional_bits(other.max_luminance)
            && optional_bits(self.max_fall) == optional_bits(other.max_fall)
    }
}

impl Eq for OutputColorConfig {}

fn optional_bits(value: Option<f64>) -> Option<u64> {
    value.map(f64::to_bits)
}

#[derive(Clone, Debug)]
pub struct VirtualOutputConfig {
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub refresh_millihz: i32,
    pub scale: Option<f64>,
    pub position: Option<(i32, i32)>,
    pub mirror: Option<String>,
}

impl PartialEq for VirtualOutputConfig {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.width == other.width
            && self.height == other.height
            && self.refresh_millihz == other.refresh_millihz
            && optional_bits(self.scale) == optional_bits(other.scale)
            && self.position == other.position
            && self.mirror == other.mirror
    }
}

impl Eq for VirtualOutputConfig {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    path: PathBuf,
    included_paths: Vec<PathBuf>,
    pub general: GeneralConfig,
    pub xwayland: XwaylandConfig,
    pub session_management: SessionManagementConfig,
    pub tiling: TilingConfig,
    pub decorations: DecorationsConfig,
    pub effects: EffectsConfig,
    pub animations: AnimationsConfig,
    pub bindings: Vec<Binding>,
    pub mouse_bindings: Vec<MouseBinding>,
    pub gesture_bindings: Vec<GestureBinding>,
    output_modes: BTreeMap<String, OutputModeConfig>,
    output_positions: BTreeMap<String, (i32, i32)>,
    output_enabled: BTreeMap<String, bool>,
    output_scales: BTreeMap<String, OutputScaleSetting>,
    output_tearing: BTreeMap<String, bool>,
    output_vrr: BTreeMap<String, VrrMode>,
    output_drr: BTreeMap<String, DrrMode>,
    output_supersample_2x: BTreeMap<String, SupersampleMode>,
    output_workspaces: BTreeMap<String, usize>,
    output_color: BTreeMap<String, OutputColorConfig>,
    output_mirrors: BTreeMap<String, String>,
    pub color_management: ColorManagementConfig,
    pub night_light: crate::night_light::NightLightConfig,
    pub idle: IdleConfig,
    pub input: InputConfig,
    pub seats: Vec<SeatConfig>,
    pub window_rules: Vec<WindowRule>,
    pub virtual_outputs: Vec<VirtualOutputConfig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapButtonMapConfig {
    Lrm,
    Lmr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickMethodConfig {
    ButtonAreas,
    Clickfinger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollMethodConfig {
    NoScroll,
    TwoFinger,
    Edge,
    OnButtonDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccelProfileConfig {
    Adaptive,
    Flat,
}

pub const MIN_SCROLL_FACTOR: f64 = 0.05;
pub const MAX_SCROLL_FACTOR: f64 = 20.0;
pub const DEFAULT_SCROLL_FACTOR: f64 = 1.0;

#[derive(Clone, Debug, Default)]
pub struct PointerDeviceConfig {
    pub tap: Option<bool>,
    pub tap_button_map: Option<TapButtonMapConfig>,
    pub tap_and_drag: Option<bool>,
    pub drag_lock: Option<bool>,
    pub natural_scroll: Option<bool>,
    pub dwt: Option<bool>,
    pub dwtp: Option<bool>,
    pub click_method: Option<ClickMethodConfig>,
    pub scroll_method: Option<ScrollMethodConfig>,
    pub scroll_button: Option<u32>,
    pub scroll_button_lock: Option<bool>,
    pub scroll_factor: Option<f64>,
    pub smooth_scroll: Option<bool>,
    pub accel_speed: Option<f64>,
    pub accel_profile: Option<AccelProfileConfig>,
    pub left_handed: Option<bool>,
    pub middle_emulation: Option<bool>,
}

impl PointerDeviceConfig {
    pub fn overlay(&self, overrides: &Self) -> Self {
        Self {
            tap: overrides.tap.or(self.tap),
            tap_button_map: overrides.tap_button_map.or(self.tap_button_map),
            tap_and_drag: overrides.tap_and_drag.or(self.tap_and_drag),
            drag_lock: overrides.drag_lock.or(self.drag_lock),
            natural_scroll: overrides.natural_scroll.or(self.natural_scroll),
            dwt: overrides.dwt.or(self.dwt),
            dwtp: overrides.dwtp.or(self.dwtp),
            click_method: overrides.click_method.or(self.click_method),
            scroll_method: overrides.scroll_method.or(self.scroll_method),
            scroll_button: overrides.scroll_button.or(self.scroll_button),
            scroll_button_lock: overrides.scroll_button_lock.or(self.scroll_button_lock),
            scroll_factor: overrides.scroll_factor.or(self.scroll_factor),
            smooth_scroll: overrides.smooth_scroll.or(self.smooth_scroll),
            accel_speed: overrides.accel_speed.or(self.accel_speed),
            accel_profile: overrides.accel_profile.or(self.accel_profile),
            left_handed: overrides.left_handed.or(self.left_handed),
            middle_emulation: overrides.middle_emulation.or(self.middle_emulation),
        }
    }
}

impl PartialEq for PointerDeviceConfig {
    fn eq(&self, other: &Self) -> bool {
        self.tap == other.tap
            && self.tap_button_map == other.tap_button_map
            && self.tap_and_drag == other.tap_and_drag
            && self.drag_lock == other.drag_lock
            && self.natural_scroll == other.natural_scroll
            && self.dwt == other.dwt
            && self.dwtp == other.dwtp
            && self.click_method == other.click_method
            && self.scroll_method == other.scroll_method
            && self.scroll_button == other.scroll_button
            && self.scroll_button_lock == other.scroll_button_lock
            && optional_bits(self.scroll_factor) == optional_bits(other.scroll_factor)
            && self.smooth_scroll == other.smooth_scroll
            && optional_bits(self.accel_speed) == optional_bits(other.accel_speed)
            && self.accel_profile == other.accel_profile
            && self.left_handed == other.left_handed
            && self.middle_emulation == other.middle_emulation
    }
}

impl Eq for PointerDeviceConfig {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputDeviceConfig {
    pub match_rule: DeviceMatch,
    pub settings: PointerDeviceConfig,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardConfig {
    pub layout: String,
    pub variant: String,
    pub options: String,
    pub repeat_rate: i32,
    pub repeat_delay: i32,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        Self {
            layout: "us".to_string(),
            variant: String::new(),
            options: String::new(),
            repeat_rate: 25,
            repeat_delay: 250,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputConfig {
    pub keyboard: KeyboardConfig,
    pub touchpad: PointerDeviceConfig,
    pub mouse: PointerDeviceConfig,
    pub devices: Vec<InputDeviceConfig>,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            keyboard: KeyboardConfig::default(),
            touchpad: PointerDeviceConfig { tap: Some(true), ..PointerDeviceConfig::default() },
            mouse: PointerDeviceConfig::default(),
            devices: Vec::new(),
        }
    }
}

impl InputConfig {
    pub fn resolve_for_device(
        &self,
        info: &InputDeviceInfo,
        is_touchpad: bool,
    ) -> PointerDeviceConfig {
        let mut resolved = if is_touchpad { self.touchpad.clone() } else { self.mouse.clone() };
        for device in &self.devices {
            if device.match_rule.matches(info) {
                resolved = resolved.overlay(&device.settings);
            }
        }
        resolved
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdleConfig {
    pub before_sleep: Option<CompositorAction>,
    pub after_sleep: Option<CompositorAction>,
    pub on_lock: Option<CompositorAction>,
    pub on_unlock: Option<CompositorAction>,
    pub timeouts: Vec<IdleTimeoutConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleTimeoutConfig {
    pub timeout_secs: u64,
    pub on_timeout: CompositorAction,
    pub on_resume: Option<CompositorAction>,
    pub ignore_inhibitors: bool,
}

/// Identity of one input device, used to match `[[seat]]` rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputDeviceInfo {
    /// libinput device name, for example "Logitech USB Receiver".
    pub name: String,
    /// Kernel node name, for example "event7".
    pub sysname: String,
    /// udev `ID_PATH`, absent for virtual devices.
    pub id_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatConfig {
    pub name: String,
    pub devices: Vec<DeviceMatch>,
}

/// Every field that is set must equal the device's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceMatch {
    pub name: Option<String>,
    pub sysname: Option<String>,
    pub id_path: Option<String>,
}

impl DeviceMatch {
    pub fn matches(&self, info: &InputDeviceInfo) -> bool {
        self.name.as_ref().is_none_or(|name| *name == info.name)
            && self
                .sysname
                .as_ref()
                .is_none_or(|sysname| *sysname == info.sysname)
            && self
                .id_path
                .as_ref()
                .is_none_or(|id_path| info.id_path.as_ref() == Some(id_path))
    }
}

#[derive(Debug)]
pub(crate) struct SeatConfigFile {
    pub(crate) name: String,
    pub(crate) devices: Vec<DeviceMatchFile>,
}

#[derive(Debug, Default)]
pub(crate) struct DeviceMatchFile {
    pub(crate) name: Option<String>,
    pub(crate) sysname: Option<String>,
    pub(crate) id_path: Option<String>,
}

/// `wp_color_manager_v1` is advertised when `enabled` is true.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorManagementConfig {
    pub enabled: bool,
}

impl Default for ColorManagementConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RendererSelection {
    OpenGl,
    Auto,
    Vulkan,
    AmdGpu,
}

impl fmt::Display for RendererSelection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::OpenGl => "opengl",
            Self::Auto => "auto",
            Self::Vulkan => "vulkan",
            Self::AmdGpu => "amdgpu",
        })
    }
}

impl Default for RendererSelection {
    fn default() -> Self {
        Self::Auto
    }
}

/// How Xwayland windows are rendered on HiDPI outputs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum XwaylandScalingMode {
    /// X apps render at logical resolution and the compositor upscales them.
    #[default]
    Default,
    /// X apps render at the full output resolution and the compositor downscales them.
    Downscaled,
}

impl fmt::Display for XwaylandScalingMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Default => "default",
            Self::Downscaled => "downscaled",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XwaylandConfig {
    pub enabled: bool,
    pub scaling_mode: XwaylandScalingMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionManagementConfig {
    pub enabled: bool,
}

pub const DEFAULT_WORKSPACES_PER_OUTPUT: usize = 10;
pub const MIN_WORKSPACES_PER_OUTPUT: usize = 1;
pub const MAX_WORKSPACES_PER_OUTPUT: usize = 32;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ShellThemePreset {
    #[default]
    ClearNavy,
    GraphiteIce,
    TokyoNight,
}

impl ShellThemePreset {
    pub const fn to_cursor_palette(self) -> crate::svg_cursor::CursorPalette {
        match self {
            Self::ClearNavy => crate::svg_cursor::CursorPalette::ClearNavy,
            Self::GraphiteIce => crate::svg_cursor::CursorPalette::GraphiteIce,
            Self::TokyoNight => crate::svg_cursor::CursorPalette::TokyoNight,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneralConfig {
    pub cursor_theme: String,
    pub cursor_size: u32,
    pub shell_theme_preset: ShellThemePreset,
    pub outer_gap: i32,
    pub inner_gap: i32,
    pub renderer: RendererSelection,
    pub import_environment: bool,
    pub allow_tearing: bool,
    pub send_content_type: bool,
    pub fullscreen_hides_top_layer: bool,
    pub vrr: VrrMode,
    pub drr: DrrMode,
    pub drr_idle_ms: u32,
    pub supersample_2x: SupersampleMode,
    pub supersample_filter: SupersampleFilter,
    pub workspaces: usize,
    pub exec_once: Vec<String>,
    pub anr_timeout_ms: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TilingConfig {
    pub drag: TilingDragConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TilingDragConfig {
    /// Logical pixels the pointer must move before a tiled window is picked up.
    /// Zero picks the window up on the first motion, matching Hyprland's default.
    pub threshold: i32,
    /// A wide or tall destination tile chooses the split axis when this is false.
    /// The pointer quadrant chooses left, right, top, or bottom when this is true.
    pub precise_mouse_move: bool,
    /// Hyprland dwindle ratio. `1.0` is an even split, clamped to `0.1..=1.9`.
    pub split_ratio: SplitRatio,
    /// Visual scale of a picked-up tiled window, clamped to 0.1..=1.0. 1.0 keeps full size.
    pub preview_scale: PreviewScale,
}

#[derive(Clone, Copy, Debug, PartialOrd)]
pub struct SplitRatio(f32);

impl SplitRatio {
    pub const DEFAULT: Self = Self(1.0);
    pub const MIN: f32 = 0.1;
    pub const MAX: f32 = 1.9;

    pub fn sanitize(raw: f32) -> Self {
        if raw.is_finite() {
            Self(raw.clamp(Self::MIN, Self::MAX))
        } else {
            Self::DEFAULT
        }
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

impl Default for SplitRatio {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl PartialEq for SplitRatio {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for SplitRatio {}

#[derive(Clone, Copy, Debug, PartialOrd)]
pub struct PreviewScale(f32);

impl PreviewScale {
    pub const DEFAULT: Self = Self(0.85);
    pub const MIN: f32 = 0.1;
    pub const MAX: f32 = 1.0;

    pub fn sanitize(raw: f32) -> Self {
        if raw.is_finite() {
            Self(raw.clamp(Self::MIN, Self::MAX))
        } else {
            Self::DEFAULT
        }
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

impl Default for PreviewScale {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl PartialEq for PreviewScale {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for PreviewScale {}

/// Default `decorations.resize_grab_extent`, in logical pixels.
pub const RESIZE_GRAB_EXTENT_DEFAULT: i32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecorationsConfig {
    pub rounding: i32,
    pub rounding_power: RoundingPower,
    /// Logical pixels of resize grab outside a floating frame. Tiled handles use it as
    /// their minimum span. Read at use time so a reload applies on the next pick.
    pub resize_grab_extent: i32,
    pub border: BorderDecorationConfig,
    pub shadow: ShadowDecorationConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorderDecorationConfig {
    /// Logical pixels reserved on every edge, and the width of the drawn border.
    /// Zero reserves nothing and draws no border.
    pub size: i32,
    pub active_start_color: RgbaColor,
    pub active_end_color: RgbaColor,
    pub inactive_start_color: RgbaColor,
    pub inactive_end_color: RgbaColor,
    pub gradient_angle_degrees: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShadowDecorationConfig {
    pub radius: i32,
    pub offset_x: i32,
    pub offset_y: i32,
    pub color: RgbaColor,
    pub power: ShadowPower,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectsConfig {
    pub blur: BlurConfig,
    pub opacity: OpacityConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlurConfig {
    pub enabled: bool,
    pub radius: i32,
    pub passes: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpacityConfig {
    pub active_alpha: u8,
    pub inactive_alpha: u8,
    pub inactive_dim: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecorationInsets {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

#[derive(Clone, Copy, Debug, PartialOrd)]
pub struct RoundingPower(f32);

#[derive(Clone, Copy, Debug, PartialOrd)]
pub struct ShadowPower(f32);

impl RoundingPower {
    pub const DEFAULT: Self = Self(2.0);

    pub fn sanitize(raw: f32) -> Self {
        if raw.is_finite() && raw > 0.0 {
            Self(raw)
        } else {
            Self::DEFAULT
        }
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

impl Default for RoundingPower {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl PartialEq for RoundingPower {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for RoundingPower {}

impl ShadowPower {
    pub const DEFAULT: Self = Self(2.0);

    pub fn sanitize(raw: f32) -> Self {
        if raw.is_finite() && raw > 0.0 {
            Self(raw)
        } else {
            Self::DEFAULT
        }
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

impl Default for ShadowPower {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl PartialEq for ShadowPower {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for ShadowPower {}

impl RgbaColor {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn to_rgba_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }

    pub fn to_premultiplied_rgba_bytes(self) -> [u8; 4] {
        let alpha = self.a as u16;
        let premultiply = |channel: u8| -> u8 { (((channel as u16) * alpha + 127) / 255) as u8 };
        [premultiply(self.r), premultiply(self.g), premultiply(self.b), self.a]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub trigger: KeyBinding,
    pub action: CompositorAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MouseBinding {
    pub trigger: MouseBindingTrigger,
    pub action: MouseBindingAction,
}

/// Swipe direction of a `[gestures]` binding. `Up` is toward the top of the touchpad.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SwipeDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GestureBinding {
    /// The key as written in the config, e.g. `swipe:3:left`.
    pub description: String,
    pub fingers: u32,
    pub direction: SwipeDirection,
    pub action: CompositorAction,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct KeyBinding {
    pub description: String,
    pub keysym: xkb::Keysym,
    pub modifiers: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MouseBindingTrigger {
    pub description: String,
    pub button: u32,
    pub modifiers: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompositorAction {
    Spawn {
        command: String,
    },
    Quit,
    ReloadConfig,
    WorkspaceNext,
    WorkspacePrevious,
    Close,
    FocusNext,
    FocusPrevious,
    ToggleFloating,
    ToggleFullscreen,
    ToggleMaximize,
    ToggleMonocle,
    /// Flip the keyboard-shortcuts inhibitor of the focused surface. Never inhibited.
    ToggleShortcutsInhibit,
    /// Turn every enabled output off (DPMS). A press or pointer motion turns them back on.
    PowerOffOutputs,
    /// Turn every enabled output back on.
    PowerOnOutputs,
    ToggleNightLight,
    Dim {
        brightness: crate::night_light::NightBrightness,
    },
    Undim,
    /// One-based workspace on the active output's group.
    WorkspaceIndex {
        index: u32,
    },
    /// One-based destination workspace on the active output's group.
    MoveToWorkspace {
        index: u32,
    },
    WindowSwitcherNext,
    WindowSwitcherPrev,
}

/// Intermediate action representation populated by `kdl_config::parse_action_block` (KDL shape
/// `{ <action> [arg]; }`). Kept as a flat struct for compilation into `CompositorAction`.
#[derive(Debug)]
pub(crate) struct ActionFile {
    pub(crate) action: String,
    pub(crate) command: Option<String>,
    pub(crate) index: Option<u32>,
    pub(crate) brightness: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseBindingAction {
    MoveWindow,
    ResizeWindow,
}

#[derive(Debug)]
pub struct ConfigWatcher {
    inotify: Inotify,
    event_buffer: Box<[u8]>,
    poll_op_id: Option<RingId>,
    watches: HashMap<WatchDescriptor, ConfigWatchSlot>,
    stopped: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ConfigWatchSlot {
    /// Direct file watch (root or included file, logical or symlink target).
    File,
    /// Directory watch; reloads when an event matches any tracked filename
    /// (or when the directory itself is deleted/moved/unmounted).
    Directory { file_names: BTreeSet<OsString> },
}

#[derive(Debug)]
pub enum ConfigWatcherAction {
    Start,
    Event,
    Resync,
    Failed { error: std::io::Error },
    Stop,
}

impl ModelAction for ConfigWatcherAction {}

#[derive(Debug, Default)]
pub(crate) struct ConfigFile {
    pub(crate) general: GeneralConfigFile,
    pub(crate) xwayland: XwaylandConfigFile,
    pub(crate) session_management: SessionManagementConfigFile,
    pub(crate) tiling: TilingConfigFile,
    pub(crate) decorations: DecorationsConfigFile,
    pub(crate) effects: EffectsConfigFile,
    pub(crate) animations: AnimationsConfigFile,
    pub(crate) bindings: BTreeMap<String, ActionFile>,
    pub(crate) mouse_bindings: BTreeMap<String, MouseBindingAction>,
    pub(crate) gestures: BTreeMap<String, ActionFile>,
    pub(crate) output: OutputConfigFile,
    pub(crate) color_management: ColorManagementConfigFile,
    pub(crate) night_light: NightLightConfigFile,
    pub(crate) idle: IdleConfigFile,
    pub(crate) input: InputConfigFile,
    pub(crate) seat: Vec<SeatConfigFile>,
    pub(crate) window_rules: Vec<WindowRuleFile>,
    pub(crate) virtual_outputs: Vec<VirtualOutputConfigFile>,
}

#[derive(Debug)]
pub(crate) struct VirtualOutputConfigFile {
    pub(crate) name: String,
    pub(crate) mode: Option<String>,
    pub(crate) scale: Option<f64>,
    pub(crate) position: Option<(i32, i32)>,
    pub(crate) mirror: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct KeyboardConfigFile {
    pub(crate) layout: Option<String>,
    pub(crate) variant: Option<String>,
    pub(crate) options: Option<String>,
    pub(crate) repeat_rate: Option<i32>,
    pub(crate) repeat_delay: Option<i32>,
}

#[derive(Debug, Default)]
pub(crate) struct InputConfigFile {
    pub(crate) keyboard: KeyboardConfigFile,
    pub(crate) touchpad: PointerDeviceConfigFile,
    pub(crate) mouse: PointerDeviceConfigFile,
    pub(crate) devices: Vec<InputDeviceConfigFile>,
}

#[derive(Debug, Default)]
pub(crate) struct PointerDeviceConfigFile {
    pub(crate) tap: Option<bool>,
    pub(crate) tap_button_map: Option<TapButtonMapConfig>,
    pub(crate) tap_and_drag: Option<bool>,
    pub(crate) drag_lock: Option<bool>,
    pub(crate) natural_scroll: Option<bool>,
    pub(crate) dwt: Option<bool>,
    pub(crate) dwtp: Option<bool>,
    pub(crate) click_method: Option<ClickMethodConfig>,
    pub(crate) scroll_method: Option<ScrollMethodConfig>,
    pub(crate) scroll_button: Option<u32>,
    pub(crate) scroll_button_lock: Option<bool>,
    pub(crate) scroll_factor: Option<f64>,
    pub(crate) smooth_scroll: Option<bool>,
    pub(crate) accel_speed: Option<f64>,
    pub(crate) accel_profile: Option<AccelProfileConfig>,
    pub(crate) left_handed: Option<bool>,
    pub(crate) middle_emulation: Option<bool>,
}

#[derive(Debug, Default)]
pub(crate) struct InputDeviceConfigFile {
    pub(crate) name: Option<String>,
    pub(crate) sysname: Option<String>,
    pub(crate) id_path: Option<String>,
    pub(crate) settings: PointerDeviceConfigFile,
}

#[derive(Debug, Default)]
pub(crate) struct IdleConfigFile {
    pub(crate) before_sleep: Option<ActionFile>,
    pub(crate) after_sleep: Option<ActionFile>,
    pub(crate) on_lock: Option<ActionFile>,
    pub(crate) on_unlock: Option<ActionFile>,
    pub(crate) timeouts: Vec<IdleTimeoutFile>,
}

#[derive(Debug)]
pub(crate) struct IdleTimeoutFile {
    pub(crate) timeout: u64,
    pub(crate) on_timeout: ActionFile,
    pub(crate) on_resume: Option<ActionFile>,
    pub(crate) ignore_inhibitors: bool,
}

#[derive(Debug, Default)]
pub(crate) struct NightLightConfigFile {
    pub(crate) enabled: Option<bool>,
    pub(crate) temperature: Option<u32>,
    pub(crate) night_brightness: Option<f32>,
}

#[derive(Debug)]
pub(crate) struct ColorManagementConfigFile {
    pub(crate) enabled: bool,
}

impl Default for ColorManagementConfigFile {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Default)]
pub(crate) struct TilingConfigFile {
    pub(crate) drag: TilingDragConfigFile,
}

#[derive(Debug)]
pub(crate) struct TilingDragConfigFile {
    pub(crate) threshold: i32,
    pub(crate) precise_mouse_move: bool,
    pub(crate) split_ratio: f32,
    pub(crate) preview_scale: f32,
}

#[derive(Debug)]
pub(crate) struct DecorationsConfigFile {
    pub(crate) rounding: i32,
    pub(crate) rounding_power: f32,
    pub(crate) resize_grab_extent: i32,
    pub(crate) border: BorderDecorationConfigFile,
    pub(crate) shadow: ShadowDecorationConfigFile,
}

#[derive(Debug)]
pub(crate) struct BorderDecorationConfigFile {
    pub(crate) size: i32,
    pub(crate) active_start_color: String,
    pub(crate) active_end_color: String,
    pub(crate) inactive_start_color: String,
    pub(crate) inactive_end_color: String,
    pub(crate) gradient_angle_degrees: i32,
}

#[derive(Debug)]
pub(crate) struct ShadowDecorationConfigFile {
    pub(crate) radius: i32,
    pub(crate) offset_x: i32,
    pub(crate) offset_y: i32,
    pub(crate) color: String,
    pub(crate) power: f32,
}

#[derive(Debug, Default)]
pub(crate) struct EffectsConfigFile {
    pub(crate) blur: BlurConfigFile,
    pub(crate) opacity: OpacityConfigFile,
}

#[derive(Debug)]
pub(crate) struct BlurConfigFile {
    pub(crate) enabled: bool,
    pub(crate) radius: i32,
    pub(crate) passes: u8,
}

#[derive(Debug)]
pub(crate) struct OpacityConfigFile {
    pub(crate) active_alpha: u8,
    pub(crate) inactive_alpha: u8,
    pub(crate) inactive_dim: u8,
}

#[derive(Debug, Default)]
pub(crate) struct OutputConfigFile {
    pub(crate) modes: BTreeMap<String, String>,
    pub(crate) positions: BTreeMap<String, (i32, i32)>,
    pub(crate) enabled: BTreeMap<String, bool>,
    pub(crate) scales: BTreeMap<String, OutputScaleSettingFile>,
    pub(crate) tearing: BTreeMap<String, bool>,
    pub(crate) vrr: BTreeMap<String, String>,
    pub(crate) drr: BTreeMap<String, String>,
    pub(crate) supersample_2x: BTreeMap<String, String>,
    pub(crate) workspaces: BTreeMap<String, usize>,
    pub(crate) color: BTreeMap<String, OutputColorFile>,
    pub(crate) mirrors: BTreeMap<String, String>,
}

#[derive(Debug)]
pub(crate) struct OutputColorFile {
    pub(crate) tf: String,
    pub(crate) primaries: String,
    pub(crate) mode: String,
    pub(crate) sdr_white: Option<f64>,
    pub(crate) bitdepth: u8,
    pub(crate) min_luminance: Option<f64>,
    pub(crate) max_luminance: Option<f64>,
    pub(crate) max_fall: Option<f64>,
}

fn default_output_bitdepth() -> u8 {
    8
}

impl Default for OutputColorFile {
    fn default() -> Self {
        Self {
            tf: "gamma22".to_string(),
            primaries: "srgb".to_string(),
            mode: "sdr".to_string(),
            sdr_white: None,
            bitdepth: default_output_bitdepth(),
            min_luminance: None,
            max_luminance: None,
            max_fall: None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum OutputScaleSettingFile {
    Text(String),
    Number(f64),
}

fn validate_luminance_override(
    name: &str,
    key: &str,
    value: Option<f64>,
    allow_zero: bool,
) -> anyhow::Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let ok = value.is_finite() && if allow_zero { value >= 0.0 } else { value > 0.0 };
    if ok {
        Ok(())
    } else {
        bail!("invalid output color {key} for `{name}`")
    }
}

fn output_color_from_file(name: &str, value: OutputColorFile) -> anyhow::Result<OutputColorConfig> {
    let tf = match value.tf.as_str() {
        "gamma22" => OutputColorTransfer::Gamma22,
        "srgb" => OutputColorTransfer::Srgb,
        _ => bail!("invalid output color tf for `{name}`; expected \"gamma22\" or \"srgb\""),
    };
    let primaries = match value.primaries.as_str() {
        "srgb" => OutputColorPrimaries::Srgb,
        "edid" => OutputColorPrimaries::Edid,
        _ => {
            bail!("invalid output color primaries for `{name}`; expected \"srgb\" or \"edid\"")
        }
    };
    let mode = match value.mode.as_str() {
        "sdr" => OutputColorMode::Sdr,
        "hdr" => OutputColorMode::Hdr,
        _ => bail!("invalid output color mode for `{name}`; expected \"sdr\" or \"hdr\""),
    };
    let (sdr_white, sdr_white_explicit) = match value.sdr_white {
        Some(white) => {
            if !white.is_finite() || white <= 0.2 {
                bail!(
                    "invalid output color sdr_white for `{name}`; expected a value greater than 0.2"
                );
            }
            (white, true)
        }
        None if mode == OutputColorMode::Hdr => (crate::color::hdr::REFERENCE_WHITE, false),
        None => (80.0, false),
    };
    if value.bitdepth != 8 && value.bitdepth != 10 {
        bail!("invalid output color bitdepth for `{name}`; expected 8 or 10");
    }
    validate_luminance_override(name, "min_luminance", value.min_luminance, true)?;
    validate_luminance_override(name, "max_luminance", value.max_luminance, false)?;
    validate_luminance_override(name, "max_fall", value.max_fall, false)?;
    if let (Some(min), Some(max)) = (value.min_luminance, value.max_luminance) {
        if max <= min {
            bail!(
                "invalid output color luminance for `{name}`; max_luminance must exceed min_luminance"
            );
        }
    }
    if let (Some(max), Some(fall)) = (value.max_luminance, value.max_fall) {
        if fall > max {
            bail!("invalid output color max_fall for `{name}`; it must not exceed max_luminance");
        }
    }
    Ok(OutputColorConfig {
        tf,
        primaries,
        mode,
        sdr_white,
        sdr_white_explicit,
        bitdepth: value.bitdepth,
        min_luminance: value.min_luminance,
        max_luminance: value.max_luminance,
        max_fall: value.max_fall,
    })
}

fn output_colors_from_file(
    parsed: BTreeMap<String, OutputColorFile>,
) -> anyhow::Result<BTreeMap<String, OutputColorConfig>> {
    let mut output_color = BTreeMap::new();
    for (name, value) in parsed {
        let color = output_color_from_file(&name, value)?;
        output_color.insert(name, color);
    }
    Ok(output_color)
}

fn output_scale_setting_from_file(
    value: OutputScaleSettingFile,
) -> anyhow::Result<OutputScaleSetting> {
    match value {
        OutputScaleSettingFile::Text(s) => {
            if s.eq_ignore_ascii_case("auto") {
                Ok(OutputScaleSetting::Auto)
            } else {
                let f: f64 = s
                    .parse()
                    .with_context(|| format!("invalid output scale `{s}`"))?;
                output_scale_setting_from_f64(f)
            }
        }
        OutputScaleSettingFile::Number(n) => output_scale_setting_from_f64(n),
    }
}

fn output_scale_setting_from_f64(scale: f64) -> anyhow::Result<OutputScaleSetting> {
    let Some(scale) = FractionalScale::try_from_f64(scale) else {
        bail!("output scale must be finite and positive");
    };
    Ok(OutputScaleSetting::Fixed(scale))
}

/// Parses an output mode string (`"<W>x<H>"` or `"<W>x<H>@<Hz>"`).
pub fn parse_output_mode_str(raw: &str) -> anyhow::Result<OutputModeConfig> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("output mode must not be empty");
    }
    let (dims, refresh_str) = match trimmed.split_once('@') {
        Some((dims, hz)) => (dims, Some(hz)),
        None => (trimmed, None),
    };
    let Some((width_str, height_str)) = dims.split_once(['x', 'X']) else {
        bail!("invalid output mode `{raw}`; expected `<width>x<height>[@<hz>]`");
    };
    let width: i32 = width_str
        .parse()
        .with_context(|| format!("invalid width `{width_str}` in output mode `{raw}`"))?;
    let height: i32 = height_str
        .parse()
        .with_context(|| format!("invalid height `{height_str}` in output mode `{raw}`"))?;
    if width <= 0 || height <= 0 {
        bail!("output mode `{raw}` dimensions must be positive");
    }
    let refresh_mhz = match refresh_str {
        Some(hz_str) => {
            let hz: f64 = hz_str.parse().with_context(|| {
                format!("invalid refresh rate `{hz_str}` in output mode `{raw}`")
            })?;
            if !hz.is_finite() || hz <= 0.0 || hz > 1000.0 {
                bail!(
                    "invalid refresh rate `{hz_str}` in output mode `{raw}`; expected a finite value in (0, 1000] Hz"
                );
            }
            let mhz = (hz * 1000.0).round() as i32;
            if mhz <= 0 {
                bail!("refresh rate `{hz_str}` in output mode `{raw}` rounds to 0 mHz");
            }
            Some(mhz)
        }
        None => None,
    };
    Ok(OutputModeConfig { width, height, refresh_mhz })
}

fn compile_virtual_output(entry: VirtualOutputConfigFile) -> anyhow::Result<VirtualOutputConfig> {
    if entry.name.trim().is_empty() {
        bail!("virtual-output name must not be empty");
    }
    let mode_str = entry.mode.as_deref().unwrap_or("1920x1080@60");
    let mode = parse_output_mode_str(mode_str)
        .with_context(|| format!("invalid virtual-output mode for `{}`", entry.name))?;
    if mode.width > 16384 || mode.height > 16384 {
        bail!(
            "invalid virtual-output mode for `{}`: dimensions {}x{} exceed 16384",
            entry.name,
            mode.width,
            mode.height
        );
    }
    if let Some(scale) = entry.scale {
        if FractionalScale::try_from_f64(scale).is_none() {
            bail!("invalid virtual-output scale for `{}`: must be finite and positive", entry.name);
        }
    }
    Ok(VirtualOutputConfig {
        name: entry.name,
        width: mode.width,
        height: mode.height,
        refresh_millihz: mode.refresh_mhz.unwrap_or(60_000),
        scale: entry.scale,
        position: entry.position,
        mirror: entry.mirror,
    })
}

/// Validates that logical output mirror edges contain no empty names,
/// self-mirrors, cycles, or chains.
pub fn validate_output_mirrors(mirrors: &BTreeMap<String, String>) -> Result<(), String> {
    for (target, source) in mirrors {
        if target.trim().is_empty() {
            return Err("mirror target output name must not be empty".to_string());
        }
        if source.trim().is_empty() {
            return Err(format!("mirror source for output `{target}` must not be empty"));
        }
        if target == source {
            return Err(format!("output `{target}` cannot mirror itself"));
        }
        if let Some(upstream) = mirrors.get(source) {
            if upstream == target {
                return Err(format!(
                    "mirror cycle between `{target}` and `{source}` is not allowed"
                ));
            }
            return Err(format!(
                "chained mirror `{target}` -> `{source}` -> `{upstream}` is not allowed"
            ));
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct XwaylandConfigFile {
    pub(crate) enabled: bool,
    pub(crate) scaling_mode: String,
}

#[derive(Debug)]
pub(crate) struct SessionManagementConfigFile {
    pub(crate) enabled: bool,
}

#[derive(Debug)]
pub(crate) struct GeneralConfigFile {
    pub(crate) cursor_theme: String,
    pub(crate) cursor_size: u32,
    pub(crate) shell_theme_preset: ShellThemePreset,
    pub(crate) outer_gap: i32,
    pub(crate) inner_gap: i32,
    pub(crate) renderer: String,
    pub(crate) import_environment: bool,
    pub(crate) allow_tearing: bool,
    pub(crate) send_content_type: bool,
    pub(crate) fullscreen_hides_top_layer: bool,
    pub(crate) vrr: String,
    pub(crate) drr: String,
    pub(crate) drr_idle_ms: u32,
    pub(crate) supersample_2x: String,
    pub(crate) supersample_filter: String,
    pub(crate) workspaces: usize,
    pub(crate) exec_once: Vec<String>,
    pub(crate) anr_timeout_ms: u32,
}

impl RuntimeConfig {
    pub fn load_initial(xkb: &Xkb) -> Self {
        Self::load_initial_with_errors(xkb).0
    }

    /// Load startup config with snapshot fallback, returning `(config, errors)`.
    pub fn load_initial_with_errors(xkb: &Xkb) -> (Self, Vec<String>) {
        Self::load_initial_from_paths(
            &default_config_path(),
            last_good_snapshot_path().as_deref(),
            xkb,
        )
    }

    fn load_snapshot_or_defaults(
        path: &Path,
        snapshot_path: Option<&Path>,
        xkb: &Xkb,
        primary_err: anyhow::Error,
    ) -> (Self, Vec<String>) {
        let mut errors = vec![format!("{primary_err:#}")];
        if let Some(snap) = snapshot_path {
            if let Ok(snap_contents) = fs::read_to_string(snap) {
                let snap_result =
                    crate::kdl_config::parse_config_file_with_base(path, &snap_contents)
                        .with_context(|| format!("failed to parse {}", snap.display()))
                        .and_then(|(parsed, included_paths)| {
                            let mut cfg = Self::compile(path.to_path_buf(), parsed, xkb)?;
                            cfg.included_paths = included_paths;
                            Ok(cfg)
                        });
                match snap_result {
                    Ok(cfg) => {
                        log::warn!(
                            "failed to load config from {}: {primary_err:#}. Loaded last-known-good snapshot from {}",
                            path.display(),
                            snap.display()
                        );
                        return (cfg, errors);
                    }
                    Err(snap_err) => {
                        errors.push(format!("last-good snapshot also failed: {snap_err:#}"));
                    }
                }
            }
        }
        log::warn!(
            "failed to load config from {}: {primary_err:#}. Using defaults.",
            path.display()
        );
        (Self::defaults_with_path(path.to_path_buf()), errors)
    }

    /// Testable core of `load_initial_with_errors` with explicit primary and snapshot paths.
    pub(crate) fn load_initial_from_paths(
        path: &Path,
        snapshot_path: Option<&Path>,
        xkb: &Xkb,
    ) -> (Self, Vec<String>) {
        let file = match fs::read_to_string(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                log::info!("config file {} does not exist, using defaults", path.display());
                return (Self::defaults_with_path(path.to_path_buf()), Vec::new());
            }
            Err(error) => {
                let read_err = anyhow::Error::new(error)
                    .context(format!("failed to read config file {}", path.display()));
                return Self::load_snapshot_or_defaults(path, snapshot_path, xkb, read_err);
            }
        };

        match crate::kdl_config::parse_config_file_with_base_permissive(path, &file) {
            Ok((parsed, included_paths, mut errors)) => {
                let (mut config, compile_errors) =
                    Self::compile_permissive(path.to_path_buf(), parsed, xkb);
                config.included_paths = included_paths;
                errors.extend(compile_errors);
                if errors.is_empty() {
                    if let Some(snap) = snapshot_path {
                        if let Err(err) = save_last_good_snapshot(snap, &file) {
                            log::warn!(
                                "failed to save last-good config snapshot {}: {err}",
                                snap.display()
                            );
                        }
                    }
                } else {
                    for err in &errors {
                        log::warn!("config error in {}: {err}", path.display());
                    }
                }
                (config, errors)
            }
            Err(syntax_err) => Self::load_snapshot_or_defaults(
                path,
                snapshot_path,
                xkb,
                syntax_err.context(format!("failed to parse {}", path.display())),
            ),
        }
    }

    pub(crate) fn load_from_path(path: &Path, xkb: &Xkb) -> anyhow::Result<Self> {
        let file = match fs::read_to_string(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                log::info!("config file {} does not exist, using defaults", path.display());
                return Ok(Self::defaults_with_path(path.to_path_buf()));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read config file {}", path.display()));
            }
        };

        let (parsed, included_paths) = crate::kdl_config::parse_config_file_from_path(path, &file)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        let mut config = Self::compile(path.to_path_buf(), parsed, xkb)?;
        config.included_paths = included_paths;
        Ok(config)
    }

    /// Strict loader for hot-reload: missing or momentarily empty/truncated files
    /// fail so the running compositor keeps its last good config and keybindings.
    fn reload_from_path(path: &Path, xkb: &Xkb) -> anyhow::Result<Self> {
        let file = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        if file.trim().is_empty() {
            anyhow::bail!("config file {} is empty; keeping previous config", path.display());
        }

        let (parsed, included_paths) = crate::kdl_config::parse_config_file_from_path(path, &file)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        let mut config = Self::compile(path.to_path_buf(), parsed, xkb)?;
        config.included_paths = included_paths;
        Ok(config)
    }

    pub(crate) fn compile(path: PathBuf, parsed: ConfigFile, xkb: &Xkb) -> anyhow::Result<Self> {
        let mut bindings = Vec::with_capacity(parsed.bindings.len());
        let mut seen = BTreeSet::new();
        for (description, action) in parsed.bindings {
            let trigger = parse_binding(&description, xkb.keymap())
                .with_context(|| format!("invalid binding `{description}`"))?;
            if !seen.insert((trigger.keysym, trigger.modifiers)) {
                bail!("duplicate binding for `{description}`");
            }
            let action = compositor_action_from_file(&description, action)?;
            bindings.push(Binding { trigger, action });
        }

        let mut mouse_bindings = Vec::with_capacity(parsed.mouse_bindings.len());
        let mut seen_mouse = BTreeSet::new();
        for (description, action) in parsed.mouse_bindings {
            let trigger = parse_mouse_binding(&description, xkb.keymap())
                .with_context(|| format!("invalid mouse binding `{description}`"))?;
            if !seen_mouse.insert((trigger.button, trigger.modifiers)) {
                bail!("duplicate mouse binding for `{description}`");
            }
            mouse_bindings.push(MouseBinding { trigger, action });
        }

        let mut gesture_bindings = Vec::with_capacity(parsed.gestures.len());
        let mut seen_gestures = BTreeSet::new();
        for (description, action) in parsed.gestures {
            let (fingers, direction) = parse_gesture_binding(&description)?;
            if !seen_gestures.insert((fingers, direction)) {
                bail!("duplicate gesture binding for `{description}`");
            }
            let action = compositor_action_from_file(&description, action)?;
            gesture_bindings.push(GestureBinding { description, fingers, direction, action });
        }

        let mut output_modes = BTreeMap::new();
        for (name, value) in parsed.output.modes {
            let mode = parse_output_mode_str(&value)
                .with_context(|| format!("invalid output mode for `{name}`"))?;
            output_modes.insert(name, mode);
        }

        let mut output_scales = BTreeMap::new();
        for (name, value) in parsed.output.scales {
            let setting = output_scale_setting_from_file(value)
                .with_context(|| format!("invalid output scale for `{name}`"))?;
            output_scales.insert(name, setting);
        }

        let mut output_vrr = BTreeMap::new();
        for (name, value) in parsed.output.vrr {
            let mode = parse_vrr_mode(&value, &format!("output.vrr value for `{name}`"))?;
            output_vrr.insert(name, mode);
        }

        let mut output_drr = BTreeMap::new();
        for (name, value) in parsed.output.drr {
            let mode = parse_drr_mode(&value, &format!("output.drr value for `{name}`"))?;
            output_drr.insert(name, mode);
        }

        let mut output_supersample_2x = BTreeMap::new();
        for (name, value) in parsed.output.supersample_2x {
            let mode = parse_supersample_mode(
                &value,
                &format!("output.supersample_2x value for `{name}`"),
            )?;
            output_supersample_2x.insert(name, mode);
        }

        let general_workspaces =
            parse_workspace_count(parsed.general.workspaces, "general.workspaces")?;
        let mut output_workspaces = BTreeMap::new();
        for (name, count) in parsed.output.workspaces {
            let validated = parse_workspace_count(count, &format!("output.{name}.workspaces"))?;
            output_workspaces.insert(name, validated);
        }

        let border = BorderDecorationConfig {
            size: sanitize_non_negative_i32(parsed.decorations.border.size),
            active_start_color: parse_rgba_color(&parsed.decorations.border.active_start_color)
                .with_context(|| "invalid decorations.border.active_start_color")?,
            active_end_color: parse_rgba_color(&parsed.decorations.border.active_end_color)
                .with_context(|| "invalid decorations.border.active_end_color")?,
            inactive_start_color: parse_rgba_color(&parsed.decorations.border.inactive_start_color)
                .with_context(|| "invalid decorations.border.inactive_start_color")?,
            inactive_end_color: parse_rgba_color(&parsed.decorations.border.inactive_end_color)
                .with_context(|| "invalid decorations.border.inactive_end_color")?,
            gradient_angle_degrees: parsed.decorations.border.gradient_angle_degrees,
        };
        let shadow = ShadowDecorationConfig {
            radius: sanitize_non_negative_i32(parsed.decorations.shadow.radius),
            offset_x: parsed.decorations.shadow.offset_x,
            offset_y: parsed.decorations.shadow.offset_y,
            color: parse_rgba_color(&parsed.decorations.shadow.color)
                .with_context(|| "invalid decorations.shadow.color")?,
            power: ShadowPower::sanitize(parsed.decorations.shadow.power),
        };
        let effects = EffectsConfig {
            blur: BlurConfig {
                enabled: parsed.effects.blur.enabled,
                radius: sanitize_non_negative_i32(parsed.effects.blur.radius),
                passes: parsed.effects.blur.passes.max(1),
            },
            opacity: OpacityConfig {
                active_alpha: parsed.effects.opacity.active_alpha,
                inactive_alpha: parsed.effects.opacity.inactive_alpha,
                inactive_dim: parsed.effects.opacity.inactive_dim,
            },
        };
        let animations = compile_animations(parsed.animations)?;
        let night_light = crate::night_light::NightLightConfig {
            enabled: parsed.night_light.enabled.unwrap_or(false),
            temperature: parsed
                .night_light
                .temperature
                .map(crate::night_light::validate_temperature)
                .transpose()
                .map_err(|error| anyhow!(error))?
                .unwrap_or(crate::night_light::DEFAULT_NIGHT_TEMPERATURE_KELVIN),
            night_brightness: parsed
                .night_light
                .night_brightness
                .map(crate::night_light::NightBrightness::from_f32)
                .transpose()
                .map_err(|error| anyhow!(error))?
                .unwrap_or_default(),
        };
        let idle = parse_idle_config(parsed.idle)?;
        let input = parse_input_config(parsed.input)?;
        let mut seats = Vec::with_capacity(parsed.seat.len());
        let mut seen_seats = BTreeSet::new();
        for seat in parsed.seat {
            if !crate::seats::validate_seat_name(&seat.name) {
                bail!(
                    "invalid seat name `{}`: use 1 to 32 characters from A-Z a-z 0-9 _ -",
                    seat.name
                );
            }
            if crate::seats::is_reserved_seat_name(&seat.name) {
                bail!("seat name `{}` is reserved for transient seats", seat.name);
            }
            if !seen_seats.insert(seat.name.clone()) {
                bail!("duplicate [[seat]] `{}`", seat.name);
            }
            let mut devices = Vec::with_capacity(seat.devices.len());
            for device in seat.devices {
                if device.name.is_none() && device.sysname.is_none() && device.id_path.is_none() {
                    bail!(
                        "a device rule of seat `{}` names no name, sysname or id_path",
                        seat.name
                    );
                }
                devices.push(DeviceMatch {
                    name: device.name,
                    sysname: device.sysname,
                    id_path: device.id_path,
                });
            }
            seats.push(SeatConfig { name: seat.name, devices });
        }
        let mut window_rules = Vec::with_capacity(parsed.window_rules.len());
        for rule in parsed.window_rules {
            window_rules.push(compile_window_rule(rule)?);
        }
        let mut virtual_outputs = Vec::with_capacity(parsed.virtual_outputs.len());
        let mut seen_virtual_outputs = BTreeSet::new();
        for entry in parsed.virtual_outputs {
            if !seen_virtual_outputs.insert(entry.name.clone()) {
                bail!("duplicate virtual-output `{}`", entry.name);
            }
            virtual_outputs.push(compile_virtual_output(entry)?);
        }

        let mut output_mirrors = parsed.output.mirrors;
        for vo in &virtual_outputs {
            if let Some(mirror) = &vo.mirror {
                if let Some(existing) = output_mirrors.get(&vo.name) {
                    if existing != mirror {
                        bail!(
                            "conflicting mirror configuration for `{}` (`{existing}` vs `{mirror}`)",
                            vo.name
                        );
                    }
                } else {
                    output_mirrors.insert(vo.name.clone(), mirror.clone());
                }
            }
        }
        validate_output_mirrors(&output_mirrors).map_err(|err| anyhow!(err))?;

        Ok(Self {
            path,
            included_paths: Vec::new(),
            general: GeneralConfig {
                cursor_theme: sanitize_cursor_theme(parsed.general.cursor_theme),
                cursor_size: sanitize_cursor_size(parsed.general.cursor_size),
                shell_theme_preset: parsed.general.shell_theme_preset,
                outer_gap: sanitize_non_negative_i32(parsed.general.outer_gap),
                inner_gap: sanitize_non_negative_i32(parsed.general.inner_gap),
                renderer: parse_renderer(&parsed.general.renderer)?,
                import_environment: parsed.general.import_environment,
                allow_tearing: parsed.general.allow_tearing,
                send_content_type: parsed.general.send_content_type,
                fullscreen_hides_top_layer: parsed.general.fullscreen_hides_top_layer,
                vrr: parse_vrr_mode(&parsed.general.vrr, "general.vrr")?,
                drr: parse_drr_mode(&parsed.general.drr, "general.drr")?,
                drr_idle_ms: parse_drr_idle_ms(parsed.general.drr_idle_ms, "general.drr_idle_ms")?,
                supersample_2x: parse_supersample_mode(
                    &parsed.general.supersample_2x,
                    "general.supersample_2x",
                )?,
                supersample_filter: parse_supersample_filter(
                    &parsed.general.supersample_filter,
                    "general.supersample_filter",
                )?,
                workspaces: general_workspaces,
                exec_once: parse_exec_once(parsed.general.exec_once)?,
                anr_timeout_ms: parsed.general.anr_timeout_ms,
            },
            xwayland: XwaylandConfig {
                enabled: parsed.xwayland.enabled,
                scaling_mode: parse_xwayland_scaling_mode(&parsed.xwayland.scaling_mode)?,
            },
            session_management: SessionManagementConfig {
                enabled: parsed.session_management.enabled,
            },
            tiling: TilingConfig {
                drag: TilingDragConfig {
                    threshold: sanitize_non_negative_i32(parsed.tiling.drag.threshold),
                    precise_mouse_move: parsed.tiling.drag.precise_mouse_move,
                    split_ratio: SplitRatio::sanitize(parsed.tiling.drag.split_ratio),
                    preview_scale: PreviewScale::sanitize(parsed.tiling.drag.preview_scale),
                },
            },
            decorations: DecorationsConfig {
                rounding: sanitize_non_negative_i32(parsed.decorations.rounding),
                rounding_power: RoundingPower::sanitize(parsed.decorations.rounding_power),
                resize_grab_extent: sanitize_non_negative_i32(
                    parsed.decorations.resize_grab_extent,
                ),
                border,
                shadow,
            },
            effects,
            animations,
            bindings,
            mouse_bindings,
            gesture_bindings,
            output_modes,
            output_positions: parsed.output.positions,
            output_enabled: parsed.output.enabled,
            output_scales,
            output_tearing: parsed.output.tearing,
            output_vrr,
            output_drr,
            output_supersample_2x,
            output_workspaces,
            output_color: output_colors_from_file(parsed.output.color)?,
            output_mirrors,
            color_management: ColorManagementConfig { enabled: parsed.color_management.enabled },
            night_light,
            idle,
            input,
            seats,
            window_rules,
            virtual_outputs,
        })
    }

    /// Permissively compile a `ConfigFile`, skipping invalid/duplicate bindings and
    /// falling back individual invalid fields to defaults while collecting all errors.
    pub(crate) fn compile_permissive(
        path: PathBuf,
        parsed: ConfigFile,
        xkb: &Xkb,
    ) -> (Self, Vec<String>) {
        fn ok_or_push<T>(res: anyhow::Result<T>, default: T, errors: &mut Vec<String>) -> T {
            match res {
                Ok(value) => value,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    default
                }
            }
        }

        fn parse_color_or_default(
            raw: &str,
            ctx: &str,
            default: RgbaColor,
            errors: &mut Vec<String>,
        ) -> RgbaColor {
            ok_or_push(
                parse_rgba_color(raw).with_context(|| format!("invalid {ctx}")),
                default,
                errors,
            )
        }

        fn compile_idle_hook(
            hook: Option<ActionFile>,
            ctx: &str,
            errors: &mut Vec<String>,
        ) -> Option<CompositorAction> {
            hook.and_then(|action| match compositor_action_from_file(ctx, action) {
                Ok(compiled) => Some(compiled),
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    None
                }
            })
        }

        let defaults = Self::defaults_with_path(path.clone());
        let mut errors = Vec::new();

        let mut bindings = Vec::with_capacity(parsed.bindings.len());
        let mut seen = BTreeSet::new();
        for (description, action) in parsed.bindings {
            let trigger = match parse_binding(&description, xkb.keymap())
                .with_context(|| format!("invalid binding `{description}`"))
            {
                Ok(trigger) => trigger,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    continue;
                }
            };
            let key = (trigger.keysym, trigger.modifiers);
            if seen.contains(&key) {
                errors.push(format!("duplicate binding for `{description}`"));
                continue;
            }
            let action = match compositor_action_from_file(&description, action) {
                Ok(action) => action,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    continue;
                }
            };
            seen.insert(key);
            bindings.push(Binding { trigger, action });
        }

        let mut mouse_bindings = Vec::with_capacity(parsed.mouse_bindings.len());
        let mut seen_mouse = BTreeSet::new();
        for (description, action) in parsed.mouse_bindings {
            let trigger = match parse_mouse_binding(&description, xkb.keymap())
                .with_context(|| format!("invalid mouse binding `{description}`"))
            {
                Ok(trigger) => trigger,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    continue;
                }
            };
            if !seen_mouse.insert((trigger.button, trigger.modifiers)) {
                errors.push(format!("duplicate mouse binding for `{description}`"));
                continue;
            }
            mouse_bindings.push(MouseBinding { trigger, action });
        }

        let mut gesture_bindings = Vec::with_capacity(parsed.gestures.len());
        let mut seen_gestures = BTreeSet::new();
        for (description, action) in parsed.gestures {
            let (fingers, direction) = match parse_gesture_binding(&description) {
                Ok(parsed_gesture) => parsed_gesture,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    continue;
                }
            };
            let key = (fingers, direction);
            if seen_gestures.contains(&key) {
                errors.push(format!("duplicate gesture binding for `{description}`"));
                continue;
            }
            let action = match compositor_action_from_file(&description, action) {
                Ok(action) => action,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    continue;
                }
            };
            seen_gestures.insert(key);
            gesture_bindings.push(GestureBinding { description, fingers, direction, action });
        }

        let mut output_modes = BTreeMap::new();
        for (name, value) in parsed.output.modes {
            match parse_output_mode_str(&value)
                .with_context(|| format!("invalid output mode for `{name}`"))
            {
                Ok(mode) => {
                    output_modes.insert(name, mode);
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let mut output_scales = BTreeMap::new();
        for (name, value) in parsed.output.scales {
            match output_scale_setting_from_file(value)
                .with_context(|| format!("invalid output scale for `{name}`"))
            {
                Ok(setting) => {
                    output_scales.insert(name, setting);
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let mut output_vrr = BTreeMap::new();
        for (name, value) in parsed.output.vrr {
            match parse_vrr_mode(&value, &format!("output.vrr value for `{name}`")) {
                Ok(mode) => {
                    output_vrr.insert(name, mode);
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let mut output_drr = BTreeMap::new();
        for (name, value) in parsed.output.drr {
            match parse_drr_mode(&value, &format!("output.drr value for `{name}`")) {
                Ok(mode) => {
                    output_drr.insert(name, mode);
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let mut output_supersample_2x = BTreeMap::new();
        for (name, value) in parsed.output.supersample_2x {
            match parse_supersample_mode(
                &value,
                &format!("output.supersample_2x value for `{name}`"),
            ) {
                Ok(mode) => {
                    output_supersample_2x.insert(name, mode);
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let general_workspaces = ok_or_push(
            parse_workspace_count(parsed.general.workspaces, "general.workspaces"),
            defaults.general.workspaces,
            &mut errors,
        );
        let mut output_workspaces = BTreeMap::new();
        for (name, count) in parsed.output.workspaces {
            match parse_workspace_count(count, &format!("output.{name}.workspaces")) {
                Ok(validated) => {
                    output_workspaces.insert(name, validated);
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let mut output_color = BTreeMap::new();
        for (name, value) in parsed.output.color {
            match output_color_from_file(&name, value) {
                Ok(color) => {
                    output_color.insert(name, color);
                }
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let border = BorderDecorationConfig {
            size: sanitize_non_negative_i32(parsed.decorations.border.size),
            active_start_color: parse_color_or_default(
                &parsed.decorations.border.active_start_color,
                "decorations.border.active_start_color",
                defaults.decorations.border.active_start_color,
                &mut errors,
            ),
            active_end_color: parse_color_or_default(
                &parsed.decorations.border.active_end_color,
                "decorations.border.active_end_color",
                defaults.decorations.border.active_end_color,
                &mut errors,
            ),
            inactive_start_color: parse_color_or_default(
                &parsed.decorations.border.inactive_start_color,
                "decorations.border.inactive_start_color",
                defaults.decorations.border.inactive_start_color,
                &mut errors,
            ),
            inactive_end_color: parse_color_or_default(
                &parsed.decorations.border.inactive_end_color,
                "decorations.border.inactive_end_color",
                defaults.decorations.border.inactive_end_color,
                &mut errors,
            ),
            gradient_angle_degrees: parsed.decorations.border.gradient_angle_degrees,
        };
        let shadow = ShadowDecorationConfig {
            radius: sanitize_non_negative_i32(parsed.decorations.shadow.radius),
            offset_x: parsed.decorations.shadow.offset_x,
            offset_y: parsed.decorations.shadow.offset_y,
            color: parse_color_or_default(
                &parsed.decorations.shadow.color,
                "decorations.shadow.color",
                defaults.decorations.shadow.color,
                &mut errors,
            ),
            power: ShadowPower::sanitize(parsed.decorations.shadow.power),
        };
        let effects = EffectsConfig {
            blur: BlurConfig {
                enabled: parsed.effects.blur.enabled,
                radius: sanitize_non_negative_i32(parsed.effects.blur.radius),
                passes: parsed.effects.blur.passes.max(1),
            },
            opacity: OpacityConfig {
                active_alpha: parsed.effects.opacity.active_alpha,
                inactive_alpha: parsed.effects.opacity.inactive_alpha,
                inactive_dim: parsed.effects.opacity.inactive_dim,
            },
        };
        let animations =
            ok_or_push(compile_animations(parsed.animations), defaults.animations, &mut errors);
        let night_light = crate::night_light::NightLightConfig {
            enabled: parsed
                .night_light
                .enabled
                .unwrap_or(defaults.night_light.enabled),
            temperature: ok_or_push(
                parsed
                    .night_light
                    .temperature
                    .map(crate::night_light::validate_temperature)
                    .transpose()
                    .map_err(|error| anyhow!(error))
                    .map(|opt| opt.unwrap_or(defaults.night_light.temperature)),
                defaults.night_light.temperature,
                &mut errors,
            ),
            night_brightness: ok_or_push(
                parsed
                    .night_light
                    .night_brightness
                    .map(crate::night_light::NightBrightness::from_f32)
                    .transpose()
                    .map_err(|error| anyhow!(error))
                    .map(|opt| opt.unwrap_or(defaults.night_light.night_brightness)),
                defaults.night_light.night_brightness,
                &mut errors,
            ),
        };

        let before_sleep =
            compile_idle_hook(parsed.idle.before_sleep, "idle.before_sleep", &mut errors);
        let after_sleep =
            compile_idle_hook(parsed.idle.after_sleep, "idle.after_sleep", &mut errors);
        let on_lock = compile_idle_hook(parsed.idle.on_lock, "idle.on_lock", &mut errors);
        let on_unlock = compile_idle_hook(parsed.idle.on_unlock, "idle.on_unlock", &mut errors);
        let mut timeouts = Vec::with_capacity(parsed.idle.timeouts.len());
        for (idx, timeout) in parsed.idle.timeouts.into_iter().enumerate() {
            if timeout.timeout == 0 {
                errors.push(format!("idle.timeouts[{idx}].timeout must be greater than 0"));
                continue;
            }
            let on_timeout = match compositor_action_from_file(
                &format!("idle.timeouts[{idx}].on_timeout"),
                timeout.on_timeout,
            ) {
                Ok(action) => action,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    continue;
                }
            };
            let on_resume = match timeout
                .on_resume
                .map(|action| {
                    compositor_action_from_file(&format!("idle.timeouts[{idx}].on_resume"), action)
                })
                .transpose()
            {
                Ok(action) => action,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    continue;
                }
            };
            timeouts.push(IdleTimeoutConfig {
                timeout_secs: timeout.timeout,
                on_timeout,
                on_resume,
                ignore_inhibitors: timeout.ignore_inhibitors,
            });
        }
        let idle = IdleConfig { before_sleep, after_sleep, on_lock, on_unlock, timeouts };

        let keyboard = ok_or_push(
            parse_keyboard_config(&parsed.input.keyboard),
            KeyboardConfig::default(),
            &mut errors,
        );
        let mut touchpad = ok_or_push(
            parse_pointer_device_config("input.touchpad", parsed.input.touchpad),
            PointerDeviceConfig::default(),
            &mut errors,
        );
        if touchpad.tap.is_none() {
            touchpad.tap = Some(true);
        }
        let mouse = ok_or_push(
            parse_pointer_device_config("input.mouse", parsed.input.mouse),
            PointerDeviceConfig::default(),
            &mut errors,
        );
        let mut input_devices = Vec::with_capacity(parsed.input.devices.len());
        for (idx, device) in parsed.input.devices.into_iter().enumerate() {
            if device.name.is_none() && device.sysname.is_none() && device.id_path.is_none() {
                errors.push(format!(
                    "input.device[{idx}] must set at least one of `name`, `sysname`, or `id_path`"
                ));
                continue;
            }
            let settings =
                match parse_pointer_device_config(&format!("input.device[{idx}]"), device.settings)
                {
                    Ok(settings) => settings,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
            input_devices.push(InputDeviceConfig {
                match_rule: DeviceMatch {
                    name: device.name,
                    sysname: device.sysname,
                    id_path: device.id_path,
                },
                settings,
            });
        }
        let input = InputConfig { keyboard, touchpad, mouse, devices: input_devices };

        let mut seats = Vec::with_capacity(parsed.seat.len());
        let mut seen_seats = BTreeSet::new();
        for seat in parsed.seat {
            if !crate::seats::validate_seat_name(&seat.name) {
                errors.push(format!(
                    "invalid seat name `{}`: use 1 to 32 characters from A-Z a-z 0-9 _ -",
                    seat.name
                ));
                continue;
            }
            if crate::seats::is_reserved_seat_name(&seat.name) {
                errors.push(format!("seat name `{}` is reserved for transient seats", seat.name));
                continue;
            }
            if !seen_seats.insert(seat.name.clone()) {
                errors.push(format!("duplicate [[seat]] `{}`", seat.name));
                continue;
            }
            let mut devices = Vec::with_capacity(seat.devices.len());
            for device in seat.devices {
                if device.name.is_none() && device.sysname.is_none() && device.id_path.is_none() {
                    errors.push(format!(
                        "a device rule of seat `{}` names no name, sysname or id_path",
                        seat.name
                    ));
                    continue;
                }
                devices.push(DeviceMatch {
                    name: device.name,
                    sysname: device.sysname,
                    id_path: device.id_path,
                });
            }
            seats.push(SeatConfig { name: seat.name, devices });
        }
        let mut window_rules = Vec::with_capacity(parsed.window_rules.len());
        for rule in parsed.window_rules {
            match compile_window_rule(rule) {
                Ok(compiled) => window_rules.push(compiled),
                Err(err) => errors.push(format!("{err:#}")),
            }
        }
        let mut virtual_outputs = Vec::with_capacity(parsed.virtual_outputs.len());
        let mut seen_virtual_outputs = BTreeSet::new();
        for entry in parsed.virtual_outputs {
            if !seen_virtual_outputs.insert(entry.name.clone()) {
                errors.push(format!("duplicate virtual-output `{}`", entry.name));
                continue;
            }
            match compile_virtual_output(entry) {
                Ok(compiled) => virtual_outputs.push(compiled),
                Err(err) => errors.push(format!("{err:#}")),
            }
        }

        let mut output_mirrors = parsed.output.mirrors;
        for vo in &virtual_outputs {
            if let Some(mirror) = &vo.mirror {
                if let Some(existing) = output_mirrors.get(&vo.name) {
                    if existing != mirror {
                        errors.push(format!(
                            "conflicting mirror configuration for `{}` (`{existing}` vs `{mirror}`)",
                            vo.name
                        ));
                    }
                } else {
                    output_mirrors.insert(vo.name.clone(), mirror.clone());
                }
            }
        }
        if let Err(err) = validate_output_mirrors(&output_mirrors) {
            errors.push(err);
            output_mirrors.clear();
        }

        let mut exec_once = Vec::with_capacity(parsed.general.exec_once.len());
        for command in parsed.general.exec_once {
            if command.trim().is_empty() {
                errors.push("general.exec_once entries must not be empty".to_string());
            } else {
                exec_once.push(command);
            }
        }

        let renderer = ok_or_push(
            parse_renderer(&parsed.general.renderer),
            defaults.general.renderer,
            &mut errors,
        );
        let vrr = ok_or_push(
            parse_vrr_mode(&parsed.general.vrr, "general.vrr"),
            defaults.general.vrr,
            &mut errors,
        );
        let drr = ok_or_push(
            parse_drr_mode(&parsed.general.drr, "general.drr"),
            defaults.general.drr,
            &mut errors,
        );
        let drr_idle_ms = ok_or_push(
            parse_drr_idle_ms(parsed.general.drr_idle_ms, "general.drr_idle_ms"),
            defaults.general.drr_idle_ms,
            &mut errors,
        );
        let supersample_2x = ok_or_push(
            parse_supersample_mode(&parsed.general.supersample_2x, "general.supersample_2x"),
            defaults.general.supersample_2x,
            &mut errors,
        );
        let supersample_filter = ok_or_push(
            parse_supersample_filter(
                &parsed.general.supersample_filter,
                "general.supersample_filter",
            ),
            defaults.general.supersample_filter,
            &mut errors,
        );
        let scaling_mode = ok_or_push(
            parse_xwayland_scaling_mode(&parsed.xwayland.scaling_mode),
            defaults.xwayland.scaling_mode,
            &mut errors,
        );

        let config = Self {
            path,
            included_paths: Vec::new(),
            general: GeneralConfig {
                cursor_theme: sanitize_cursor_theme(parsed.general.cursor_theme),
                cursor_size: sanitize_cursor_size(parsed.general.cursor_size),
                shell_theme_preset: parsed.general.shell_theme_preset,
                outer_gap: sanitize_non_negative_i32(parsed.general.outer_gap),
                inner_gap: sanitize_non_negative_i32(parsed.general.inner_gap),
                renderer,
                import_environment: parsed.general.import_environment,
                allow_tearing: parsed.general.allow_tearing,
                send_content_type: parsed.general.send_content_type,
                fullscreen_hides_top_layer: parsed.general.fullscreen_hides_top_layer,
                vrr,
                drr,
                drr_idle_ms,
                supersample_2x,
                supersample_filter,
                workspaces: general_workspaces,
                exec_once,
                anr_timeout_ms: parsed.general.anr_timeout_ms,
            },
            xwayland: XwaylandConfig { enabled: parsed.xwayland.enabled, scaling_mode },
            session_management: SessionManagementConfig {
                enabled: parsed.session_management.enabled,
            },
            tiling: TilingConfig {
                drag: TilingDragConfig {
                    threshold: sanitize_non_negative_i32(parsed.tiling.drag.threshold),
                    precise_mouse_move: parsed.tiling.drag.precise_mouse_move,
                    split_ratio: SplitRatio::sanitize(parsed.tiling.drag.split_ratio),
                    preview_scale: PreviewScale::sanitize(parsed.tiling.drag.preview_scale),
                },
            },
            decorations: DecorationsConfig {
                rounding: sanitize_non_negative_i32(parsed.decorations.rounding),
                rounding_power: RoundingPower::sanitize(parsed.decorations.rounding_power),
                resize_grab_extent: sanitize_non_negative_i32(
                    parsed.decorations.resize_grab_extent,
                ),
                border,
                shadow,
            },
            effects,
            animations,
            bindings,
            mouse_bindings,
            gesture_bindings,
            output_modes,
            output_positions: parsed.output.positions,
            output_enabled: parsed.output.enabled,
            output_scales,
            output_tearing: parsed.output.tearing,
            output_vrr,
            output_drr,
            output_supersample_2x,
            output_workspaces,
            output_color,
            output_mirrors,
            color_management: ColorManagementConfig { enabled: parsed.color_management.enabled },
            night_light,
            idle,
            input,
            seats,
            window_rules,
            virtual_outputs,
        };
        (config, errors)
    }

    fn defaults_with_path(path: PathBuf) -> Self {
        Self {
            path,
            included_paths: Vec::new(),
            general: GeneralConfig {
                cursor_theme: DEFAULT_CURSOR_THEME.to_string(),
                cursor_size: DEFAULT_CURSOR_SIZE,
                shell_theme_preset: ShellThemePreset::default(),
                outer_gap: 0,
                inner_gap: 0,
                renderer: RendererSelection::default(),
                import_environment: GeneralConfig::default_import_environment(),
                allow_tearing: true,
                send_content_type: GeneralConfig::default_send_content_type(),
                fullscreen_hides_top_layer: GeneralConfig::default_fullscreen_hides_top_layer(),
                vrr: GeneralConfig::default_vrr(),
                drr: GeneralConfig::default_drr(),
                drr_idle_ms: GeneralConfig::default_drr_idle_ms(),
                supersample_2x: GeneralConfig::default_supersample_2x(),
                supersample_filter: GeneralConfig::default_supersample_filter(),
                workspaces: GeneralConfig::default_workspaces(),
                exec_once: Vec::new(),
                anr_timeout_ms: GeneralConfig::default_anr_timeout_ms(),
            },
            xwayland: XwaylandConfig::default(),
            session_management: SessionManagementConfig::default(),
            tiling: TilingConfig::default(),
            decorations: DecorationsConfig::default(),
            effects: EffectsConfig::default(),
            animations: AnimationsConfig::default(),
            bindings: Vec::new(),
            mouse_bindings: Vec::new(),
            gesture_bindings: Vec::new(),
            output_modes: BTreeMap::new(),
            output_positions: BTreeMap::new(),
            output_enabled: BTreeMap::new(),
            output_scales: BTreeMap::new(),
            output_tearing: BTreeMap::new(),
            output_vrr: BTreeMap::new(),
            output_drr: BTreeMap::new(),
            output_supersample_2x: BTreeMap::new(),
            output_workspaces: BTreeMap::new(),
            output_color: BTreeMap::new(),
            output_mirrors: BTreeMap::new(),
            color_management: ColorManagementConfig::default(),
            night_light: crate::night_light::NightLightConfig::default(),
            idle: IdleConfig::default(),
            input: InputConfig::default(),
            seats: Vec::new(),
            window_rules: Vec::new(),
            virtual_outputs: Vec::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn included_paths(&self) -> &[PathBuf] {
        &self.included_paths
    }

    pub fn output_mode(&self, output_name: &str) -> Option<OutputModeConfig> {
        self.output_modes.get(output_name).copied()
    }

    pub fn output_position(&self, output_name: &str) -> Option<(i32, i32)> {
        self.output_positions.get(output_name).copied()
    }

    pub fn output_enabled(&self, output_name: &str) -> Option<bool> {
        self.output_enabled.get(output_name).copied()
    }

    pub fn output_scale(&self, output_name: &str) -> Option<OutputScaleSetting> {
        self.output_scales.get(output_name).copied()
    }

    /// Per-output override when present, otherwise `general.allow_tearing`.
    /// `output_name` is the connector name, the same key `[output.scales]` uses.
    pub fn output_allows_tearing(&self, output_name: &str) -> bool {
        self.output_tearing
            .get(output_name)
            .copied()
            .unwrap_or(self.general.allow_tearing)
    }

    /// Per-output override when present, otherwise `general.vrr`.
    /// `output_name` is the connector name, the same key `[output.tearing]` uses.
    pub fn output_vrr(&self, output_name: &str) -> VrrMode {
        self.output_vrr
            .get(output_name)
            .copied()
            .unwrap_or(self.general.vrr)
    }

    /// Per-connector SDR description. A missing connector uses [`OutputColorConfig::DEFAULT`].
    /// Connector names are case-sensitive.
    pub fn output_color(&self, output_name: &str) -> OutputColorConfig {
        self.output_color
            .get(output_name)
            .copied()
            .unwrap_or(OutputColorConfig::DEFAULT)
    }

    /// Configured mirror source for `output_name`, if any.
    pub fn output_mirror(&self, output_name: &str) -> Option<&str> {
        self.output_mirrors.get(output_name).map(String::as_str)
    }

    /// The `[output.vrr]` entry for this connector, without the `general.vrr` fallback.
    pub fn output_vrr_entry(&self, output_name: &str) -> Option<VrrMode> {
        self.output_vrr.get(output_name).copied()
    }

    /// Per-output override when present, otherwise `general.drr`.
    pub fn output_drr(&self, output_name: &str) -> DrrMode {
        self.output_drr
            .get(output_name)
            .copied()
            .unwrap_or(self.general.drr)
    }

    /// The per-output `drr` entry for this connector, without the `general.drr` fallback.
    pub fn output_drr_entry(&self, output_name: &str) -> Option<DrrMode> {
        self.output_drr.get(output_name).copied()
    }

    /// Per-output override when present, otherwise `general.supersample_2x`.
    pub fn output_supersample_2x(&self, output_name: &str) -> SupersampleMode {
        self.output_supersample_2x
            .get(output_name)
            .copied()
            .unwrap_or(self.general.supersample_2x)
    }

    /// The per-output `supersample-2x` entry for this connector, without the `general.supersample_2x` fallback.
    pub fn output_supersample_2x_entry(&self, output_name: &str) -> Option<SupersampleMode> {
        self.output_supersample_2x.get(output_name).copied()
    }

    /// Per-output workspace count override when present, otherwise `general.workspaces`.
    pub fn output_workspaces(&self, output_name: &str) -> usize {
        self.output_workspaces
            .get(output_name)
            .copied()
            .unwrap_or(self.general.workspaces)
    }

    /// The per-output `workspaces` entry for this connector, without the `general.workspaces` fallback.
    pub fn output_workspaces_entry(&self, output_name: &str) -> Option<usize> {
        self.output_workspaces.get(output_name).copied()
    }

    pub fn binding_match_for_key(
        &self,
        keyboard: &KeyboardState,
        key: u32,
    ) -> Option<(CompositorAction, u32)> {
        let keysym = normalize_binding_keysym(keyboard.key_get_one_sym(key));
        if keysym.raw() == xkb::keysyms::KEY_NoSymbol {
            return None;
        }
        let modifiers = keyboard.effective_modifiers();
        self.bindings
            .iter()
            .find(|binding| binding.trigger.matches(keysym, modifiers))
            .map(|binding| (binding.action.clone(), binding.trigger.modifiers))
    }

    pub fn binding_for_key(&self, keyboard: &KeyboardState, key: u32) -> Option<CompositorAction> {
        self.binding_match_for_key(keyboard, key)
            .map(|(action, _)| action)
    }

    pub fn binding_for_pointer_button(
        &self,
        keyboard: &KeyboardState,
        button: u32,
    ) -> Option<MouseBindingAction> {
        let modifiers = keyboard.effective_modifiers();
        self.mouse_bindings
            .iter()
            .find(|binding| binding.trigger.matches(button, modifiers))
            .map(|binding| binding.action)
    }

    /// A swipe with this many fingers is reserved by tema.
    pub fn swipe_fingers_bound(&self, fingers: u32) -> bool {
        self.gesture_bindings
            .iter()
            .any(|binding| binding.fingers == fingers)
    }

    pub fn binding_for_swipe(
        &self,
        fingers: u32,
        direction: SwipeDirection,
    ) -> Option<CompositorAction> {
        self.gesture_bindings
            .iter()
            .find(|binding| binding.fingers == fingers && binding.direction == direction)
            .map(|binding| binding.action.clone())
    }

    pub(crate) fn parse_from_str(
        path: PathBuf,
        included_paths: Vec<PathBuf>,
        input: &str,
        xkb: &Xkb,
    ) -> anyhow::Result<Self> {
        let parsed: ConfigFile = crate::kdl_config::parse_config_file(input)?;
        let mut config = Self::compile(path, parsed, xkb)?;
        config.included_paths = included_paths;
        Ok(config)
    }

    #[cfg(test)]
    pub(crate) fn parse_for_test(input: &str, xkb: &Xkb) -> anyhow::Result<Self> {
        let parsed: ConfigFile = crate::kdl_config::parse_config_file(input)?;
        Self::compile(PathBuf::from("config.kdl"), parsed, xkb)
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self::defaults_with_path(default_config_path())
    }
}

impl RuntimeConfig {
    /// First `[[seat]]` (file order) with a matching rule, else seat0.
    pub fn seat_name_for_device(&self, info: &InputDeviceInfo) -> &str {
        self.seats
            .iter()
            .find(|seat| seat.devices.iter().any(|rule| rule.matches(info)))
            .map(|seat| seat.name.as_str())
            .unwrap_or(crate::seats::SEAT0_NAME)
    }

    /// Seat names the config asks for, without seat0.
    pub fn configured_seat_names(&self) -> Vec<String> {
        self.seats
            .iter()
            .map(|seat| seat.name.clone())
            .filter(|name| name != crate::seats::SEAT0_NAME)
            .collect()
    }
}

impl Default for TilingConfig {
    fn default() -> Self {
        Self { drag: TilingDragConfig::default() }
    }
}

impl Default for TilingDragConfig {
    fn default() -> Self {
        Self {
            threshold: 0,
            precise_mouse_move: false,
            split_ratio: SplitRatio::DEFAULT,
            preview_scale: PreviewScale::DEFAULT,
        }
    }
}

impl Default for TilingDragConfigFile {
    fn default() -> Self {
        let defaults = TilingDragConfig::default();
        Self {
            threshold: defaults.threshold,
            precise_mouse_move: defaults.precise_mouse_move,
            split_ratio: defaults.split_ratio.get(),
            preview_scale: defaults.preview_scale.get(),
        }
    }
}

impl GeneralConfig {
    pub fn default_cursor_theme() -> String {
        DEFAULT_CURSOR_THEME.to_string()
    }

    pub fn default_cursor_size() -> u32 {
        DEFAULT_CURSOR_SIZE
    }

    pub fn default_outer_gap() -> i32 {
        0
    }

    pub fn default_inner_gap() -> i32 {
        0
    }

    pub fn default_import_environment() -> bool {
        true
    }

    pub fn default_allow_tearing() -> bool {
        true
    }

    pub fn default_send_content_type() -> bool {
        true
    }

    pub fn default_fullscreen_hides_top_layer() -> bool {
        true
    }

    pub fn default_vrr() -> VrrMode {
        VrrMode::Auto
    }

    pub fn default_drr() -> DrrMode {
        DrrMode::Battery
    }

    pub fn default_drr_idle_ms() -> u32 {
        3000
    }

    pub fn default_supersample_2x() -> SupersampleMode {
        SupersampleMode::Auto
    }

    pub fn default_supersample_filter() -> SupersampleFilter {
        SupersampleFilter::Catmull
    }

    pub fn default_workspaces() -> usize {
        DEFAULT_WORKSPACES_PER_OUTPUT
    }

    pub fn default_anr_timeout_ms() -> u32 {
        5000
    }
}

impl Default for DecorationsConfig {
    fn default() -> Self {
        Self {
            rounding: 0,
            rounding_power: RoundingPower::DEFAULT,
            resize_grab_extent: RESIZE_GRAB_EXTENT_DEFAULT,
            border: BorderDecorationConfig::default(),
            shadow: ShadowDecorationConfig::default(),
        }
    }
}

impl Default for BorderDecorationConfig {
    fn default() -> Self {
        Self {
            size: 1,
            active_start_color: RgbaColor::new(0x50, 0x78, 0xc8, 0xff),
            active_end_color: RgbaColor::new(0x6b, 0x9d, 0xf6, 0xff),
            inactive_start_color: RgbaColor::new(0x33, 0x38, 0x44, 0xff),
            inactive_end_color: RgbaColor::new(0x43, 0x48, 0x54, 0xff),
            gradient_angle_degrees: 0,
        }
    }
}

impl Default for ShadowDecorationConfig {
    fn default() -> Self {
        Self {
            radius: 0,
            offset_x: 0,
            offset_y: 8,
            color: RgbaColor::new(0, 0, 0, 0x90),
            power: ShadowPower::DEFAULT,
        }
    }
}

impl Default for EffectsConfig {
    fn default() -> Self {
        Self {
            blur: BlurConfig::default(),
            opacity: OpacityConfig::default(),
        }
    }
}

impl Default for BlurConfig {
    fn default() -> Self {
        Self { enabled: false, radius: 12, passes: 2 }
    }
}

impl Default for OpacityConfig {
    fn default() -> Self {
        Self { active_alpha: u8::MAX, inactive_alpha: 230, inactive_dim: 24 }
    }
}

impl KeyBinding {
    fn matches(&self, keysym: xkb::Keysym, modifiers: u32) -> bool {
        self.keysym == keysym && self.modifiers == modifiers
    }
}

impl MouseBindingTrigger {
    fn matches(&self, button: u32, modifiers: u32) -> bool {
        self.button == button && self.modifiers == modifiers
    }
}

impl Default for XwaylandConfig {
    fn default() -> Self {
        Self { enabled: true, scaling_mode: XwaylandScalingMode::default() }
    }
}

impl Default for XwaylandConfigFile {
    fn default() -> Self {
        let defaults = XwaylandConfig::default();
        Self {
            enabled: defaults.enabled,
            scaling_mode: defaults.scaling_mode.to_string(),
        }
    }
}

impl Default for SessionManagementConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl Default for SessionManagementConfigFile {
    fn default() -> Self {
        let defaults = SessionManagementConfig::default();
        Self { enabled: defaults.enabled }
    }
}

fn parse_xwayland_scaling_mode(raw: &str) -> anyhow::Result<XwaylandScalingMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "default" => Ok(XwaylandScalingMode::Default),
        "downscaled" => Ok(XwaylandScalingMode::Downscaled),
        _ => {
            bail!("invalid xwayland.scaling_mode `{raw}`; expected \"default\" or \"downscaled\"")
        }
    }
}

impl Default for GeneralConfigFile {
    fn default() -> Self {
        Self {
            cursor_theme: GeneralConfig::default_cursor_theme(),
            cursor_size: GeneralConfig::default_cursor_size(),
            shell_theme_preset: ShellThemePreset::default(),
            outer_gap: GeneralConfig::default_outer_gap(),
            inner_gap: GeneralConfig::default_inner_gap(),
            renderer: RendererSelection::default().to_string(),
            import_environment: GeneralConfig::default_import_environment(),
            allow_tearing: GeneralConfig::default_allow_tearing(),
            send_content_type: GeneralConfig::default_send_content_type(),
            fullscreen_hides_top_layer: GeneralConfig::default_fullscreen_hides_top_layer(),
            vrr: "auto".to_string(),
            drr: "battery".to_string(),
            drr_idle_ms: GeneralConfig::default_drr_idle_ms(),
            supersample_2x: GeneralConfig::default_supersample_2x().to_string(),
            supersample_filter: GeneralConfig::default_supersample_filter().to_string(),
            workspaces: GeneralConfig::default_workspaces(),
            exec_once: Vec::new(),
            anr_timeout_ms: GeneralConfig::default_anr_timeout_ms(),
        }
    }
}

fn parse_workspace_count(raw: usize, key: &str) -> anyhow::Result<usize> {
    if !(MIN_WORKSPACES_PER_OUTPUT..=MAX_WORKSPACES_PER_OUTPUT).contains(&raw) {
        bail!(
            "invalid {key} `{raw}`; expected an integer in {MIN_WORKSPACES_PER_OUTPUT}..={MAX_WORKSPACES_PER_OUTPUT}"
        );
    }
    Ok(raw)
}

fn parse_exec_once(raw: Vec<String>) -> anyhow::Result<Vec<String>> {
    for command in &raw {
        if command.trim().is_empty() {
            bail!("general.exec_once entries must not be empty");
        }
    }
    Ok(raw)
}

fn parse_vrr_mode(raw: &str, key: &str) -> anyhow::Result<VrrMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(VrrMode::Off),
        "on" => Ok(VrrMode::On),
        "auto" => Ok(VrrMode::Auto),
        _ => bail!("invalid {key} `{raw}`; expected \"on\", \"off\", or \"auto\""),
    }
}

fn parse_drr_mode(raw: &str, key: &str) -> anyhow::Result<DrrMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(DrrMode::Off),
        "battery" => Ok(DrrMode::Battery),
        "auto" => Ok(DrrMode::Auto),
        _ => bail!("invalid {key} `{raw}`; expected \"off\", \"battery\", or \"auto\""),
    }
}

fn parse_drr_idle_ms(raw: u32, key: &str) -> anyhow::Result<u32> {
    if raw < 250 {
        bail!("invalid {key} `{raw}`; expected at least 250");
    }
    Ok(raw)
}

fn parse_supersample_mode(raw: &str, key: &str) -> anyhow::Result<SupersampleMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(SupersampleMode::Off),
        "auto" => Ok(SupersampleMode::Auto),
        _ => bail!("invalid {key} `{raw}`; expected \"off\" or \"auto\""),
    }
}

fn parse_supersample_filter(raw: &str, key: &str) -> anyhow::Result<SupersampleFilter> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "catmull" => Ok(SupersampleFilter::Catmull),
        "lanczos2" => Ok(SupersampleFilter::Lanczos2),
        "mitchell" => Ok(SupersampleFilter::Mitchell),
        _ => {
            bail!("invalid {key} `{raw}`; expected \"catmull\", \"lanczos2\", or \"mitchell\"")
        }
    }
}

fn parse_renderer(raw: &str) -> anyhow::Result<RendererSelection> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "opengl" => Ok(RendererSelection::OpenGl),
        "auto" => Ok(RendererSelection::Auto),
        "vulkan" => Ok(RendererSelection::Vulkan),
        "amdgpu" => Ok(RendererSelection::AmdGpu),
        _ => {
            bail!(
                "invalid general.renderer `{raw}`; expected \"opengl\", \"auto\", \"vulkan\", or \"amdgpu\""
            )
        }
    }
}

impl Default for DecorationsConfigFile {
    fn default() -> Self {
        let defaults = DecorationsConfig::default();
        Self {
            rounding: defaults.rounding,
            rounding_power: defaults.rounding_power.get(),
            resize_grab_extent: defaults.resize_grab_extent,
            border: BorderDecorationConfigFile::default(),
            shadow: ShadowDecorationConfigFile::default(),
        }
    }
}

impl Default for BorderDecorationConfigFile {
    fn default() -> Self {
        let defaults = BorderDecorationConfig::default();
        Self {
            size: defaults.size,
            active_start_color: "#5078c8ff".to_string(),
            active_end_color: "#6b9df6ff".to_string(),
            inactive_start_color: "#333844ff".to_string(),
            inactive_end_color: "#434854ff".to_string(),
            gradient_angle_degrees: defaults.gradient_angle_degrees,
        }
    }
}

impl Default for ShadowDecorationConfigFile {
    fn default() -> Self {
        let defaults = ShadowDecorationConfig::default();
        Self {
            radius: defaults.radius,
            offset_x: defaults.offset_x,
            offset_y: defaults.offset_y,
            color: "#00000090".to_string(),
            power: defaults.power.get(),
        }
    }
}

impl Default for BlurConfigFile {
    fn default() -> Self {
        let defaults = BlurConfig::default();
        Self {
            enabled: defaults.enabled,
            radius: defaults.radius,
            passes: defaults.passes,
        }
    }
}

impl Default for OpacityConfigFile {
    fn default() -> Self {
        let defaults = OpacityConfig::default();
        Self {
            active_alpha: defaults.active_alpha,
            inactive_alpha: defaults.inactive_alpha,
            inactive_dim: defaults.inactive_dim,
        }
    }
}

impl ConfigWatcher {
    pub fn try_new(initial_state: &RuntimeConfig) -> std::io::Result<Self> {
        let inotify = Inotify::init()?;
        let mut watcher = Self {
            inotify,
            event_buffer: vec![0; INOTIFY_BUFFER_SIZE].into_boxed_slice(),
            poll_op_id: None,
            watches: HashMap::new(),
            stopped: false,
        };
        watcher.sync_watches(initial_state.path(), initial_state.included_paths())?;
        Ok(watcher)
    }

    pub fn new(initial_state: &RuntimeConfig) -> Self {
        Self::try_new(initial_state).expect("failed to initialize config inotify watcher")
    }

    fn dispatch_poll(&mut self, dispatcher: &mut Dispatcher) {
        if self.stopped || self.poll_op_id.is_some() {
            return;
        }
        let poll_op_id = RingId::fresh();
        self.poll_op_id = Some(poll_op_id);
        dispatcher.dispatch(IoUringAction::Poll {
            id: Some(poll_op_id),
            fd: self.inotify.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Self>(|result: std::io::Result<PollCompleted>| {
                match result {
                    Ok(_) => ConfigWatcherAction::Event,
                    Err(error) => ConfigWatcherAction::Failed { error },
                }
            }),
        });
    }

    /// Drop every watch and subscribe again from `config_path` (logical path)
    /// and `included_paths`.
    fn sync_watches(
        &mut self,
        config_path: &Path,
        included_paths: &[PathBuf],
    ) -> std::io::Result<()> {
        for descriptor in self.watches.keys().cloned().collect::<Vec<_>>() {
            let _ = self.inotify.watches().remove(descriptor);
        }
        self.watches.clear();

        let parent_mask = WatchMask::CREATE
            | WatchMask::DELETE
            | WatchMask::CLOSE_WRITE
            | WatchMask::MOVED_FROM
            | WatchMask::MOVED_TO
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF
            | WatchMask::ATTRIB;

        let mut dir_watches: BTreeMap<PathBuf, (bool, BTreeSet<OsString>)> = BTreeMap::new();
        let mut record_dir = |path: &Path, is_root: bool| {
            if let Some((dir, name)) = nearest_existing_directory_and_entry(path) {
                let entry = dir_watches
                    .entry(dir)
                    .or_insert_with(|| (false, BTreeSet::new()));
                entry.0 |= is_root;
                entry.1.insert(name);
            }
        };

        let watched_paths = std::iter::once((config_path, true))
            .chain(included_paths.iter().map(|path| (path.as_path(), false)));

        for (path, is_root) in watched_paths.clone() {
            record_dir(path, is_root);
            if let Ok(meta) = fs::symlink_metadata(path) {
                if meta.file_type().is_symlink() {
                    if let Some(target_path) = symlink_target_path(path) {
                        record_dir(&target_path, is_root);
                    }
                }
            }
        }

        for (dir, (is_root, file_names)) in dir_watches {
            match self.inotify.watches().add(&dir, parent_mask) {
                Ok(descriptor) => match self.watches.get_mut(&descriptor) {
                    Some(ConfigWatchSlot::Directory { file_names: existing }) => {
                        existing.extend(file_names);
                    }
                    _ => {
                        self.watches
                            .insert(descriptor, ConfigWatchSlot::Directory { file_names });
                    }
                },
                Err(error) => {
                    if is_root {
                        return Err(error);
                    }
                    log::warn!(
                        "failed to watch directory {} for included config: {:?}",
                        dir.display(),
                        error
                    );
                }
            }
        }

        let logical_mask = WatchMask::MODIFY
            | WatchMask::CLOSE_WRITE
            | WatchMask::ATTRIB
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF
            | WatchMask::DONT_FOLLOW;
        let target_mask = WatchMask::MODIFY
            | WatchMask::CLOSE_WRITE
            | WatchMask::ATTRIB
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF;

        for (path, is_root) in watched_paths {
            let Ok(meta) = fs::symlink_metadata(path) else {
                continue;
            };
            match self.inotify.watches().add(path, logical_mask) {
                Ok(descriptor) => {
                    self.watches
                        .entry(descriptor)
                        .or_insert(ConfigWatchSlot::File);
                }
                Err(error) => {
                    if is_root {
                        return Err(error);
                    }
                    log::warn!("failed to watch included config {}: {:?}", path.display(), error);
                }
            }

            if meta.file_type().is_symlink() {
                if let Ok(canonical) = fs::canonicalize(path) {
                    if canonical != path {
                        match self.inotify.watches().add(&canonical, target_mask) {
                            Ok(descriptor) => {
                                self.watches
                                    .entry(descriptor)
                                    .or_insert(ConfigWatchSlot::File);
                            }
                            Err(error) => {
                                if is_root {
                                    return Err(error);
                                }
                                log::warn!(
                                    "failed to watch included config target {}: {:?}",
                                    canonical.display(),
                                    error
                                );
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn on_event(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let mut should_reload = false;
        let mut should_resync = false;

        loop {
            match self.inotify.read_events(self.event_buffer.as_mut()) {
                Ok(events) => {
                    for event in events {
                        if event.mask.contains(EventMask::Q_OVERFLOW) {
                            should_reload = true;
                            should_resync = true;
                            continue;
                        }

                        if event.mask.contains(EventMask::IGNORED) {
                            if !self.watches.contains_key(&event.wd) {
                                continue;
                            }
                            should_resync = true;
                            continue;
                        }

                        let Some(slot) = self.watches.get(&event.wd) else {
                            continue;
                        };

                        match slot {
                            ConfigWatchSlot::File => {
                                if event.mask.intersects(
                                    EventMask::MODIFY
                                        | EventMask::CLOSE_WRITE
                                        | EventMask::ATTRIB
                                        | EventMask::DELETE_SELF
                                        | EventMask::MOVE_SELF,
                                ) {
                                    should_reload = true;
                                }
                                if event
                                    .mask
                                    .intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF)
                                {
                                    should_resync = true;
                                }
                            }
                            ConfigWatchSlot::Directory { file_names } => {
                                if event
                                    .mask
                                    .intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF)
                                {
                                    should_resync = true;
                                }
                                if event.name.is_none() && event.mask.contains(EventMask::ATTRIB) {
                                    should_reload = true;
                                    should_resync = true;
                                } else if event.name.is_some_and(|name| file_names.contains(name))
                                    && event.mask.intersects(
                                        EventMask::CREATE
                                            | EventMask::DELETE
                                            | EventMask::MODIFY
                                            | EventMask::CLOSE_WRITE
                                            | EventMask::MOVED_FROM
                                            | EventMask::MOVED_TO
                                            | EventMask::ATTRIB,
                                    )
                                {
                                    should_reload = true;
                                    should_resync = true;
                                }
                            }
                        }
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => {
                    log::warn!("failed to read config watcher events: {:?}", error);
                    break;
                }
            }
        }

        if should_reload {
            let prev_included = state.config.included_paths().to_vec();
            match reload_from_disk(state, dispatcher, ReloadTrigger::AutomaticWatch) {
                Ok(_) => {
                    if state.config.included_paths() != prev_included {
                        should_resync = true;
                    }
                }
                Err(error) => {
                    log::warn!("failed to reload config after inotify event: {:#}", error);
                }
            }
        }

        if should_resync {
            if let Err(error) =
                self.sync_watches(state.config.path(), state.config.included_paths())
            {
                log::warn!("failed to resync config watcher: {:?}", error);
            }
        }
    }
}

#[cfg(test)]
impl ConfigWatcher {
    fn watch_slot_count(&self) -> usize {
        self.watches.len()
    }
}

impl Model for ConfigWatcher {
    type State = State;
    type Action = ConfigWatcherAction;
    const START: Option<Self::Action> = Some(ConfigWatcherAction::Start);
    const STOP: Option<Self::Action> = Some(ConfigWatcherAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            ConfigWatcherAction::Start if !self.stopped => {
                self.dispatch_poll(dispatcher);
            }
            ConfigWatcherAction::Event if !self.stopped => {
                self.on_event(state, dispatcher);
            }
            ConfigWatcherAction::Resync if !self.stopped => {
                if let Err(error) =
                    self.sync_watches(state.config.path(), state.config.included_paths())
                {
                    log::warn!("failed to resync config watcher: {:?}", error);
                }
            }
            ConfigWatcherAction::Failed { error } if !self.stopped => {
                self.poll_op_id = None;
                log::warn!("config watcher poll failed: {:?}", error);
                self.dispatch_poll(dispatcher);
            }
            ConfigWatcherAction::Stop => {
                self.stopped = true;
                if let Some(poll_op_id) = self.poll_op_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: poll_op_id });
                }
                for descriptor in self.watches.keys().cloned().collect::<Vec<_>>() {
                    let _ = self.inotify.watches().remove(descriptor);
                }
                self.watches.clear();
            }
            ConfigWatcherAction::Start
            | ConfigWatcherAction::Event
            | ConfigWatcherAction::Resync
            | ConfigWatcherAction::Failed { .. } => {}
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ReloadTrigger {
    ManualBinding,
    AutomaticWatch,
    IpcOverride,
}

fn collect_reload_errors(path: &Path, xkb: &Xkb, strict_err: &anyhow::Error) -> Vec<String> {
    if let Ok(file) = fs::read_to_string(path) {
        if let Ok((parsed, _included, mut errors)) =
            crate::kdl_config::parse_config_file_with_base_permissive(path, &file)
        {
            let (_cfg, compile_errors) =
                RuntimeConfig::compile_permissive(path.to_path_buf(), parsed, xkb);
            errors.extend(compile_errors);
            if !errors.is_empty() {
                return errors;
            }
        }
    }
    vec![format!("{strict_err:#}")]
}

pub fn reload_from_disk(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    trigger: ReloadTrigger,
) -> anyhow::Result<bool> {
    let path = state.config.path().to_path_buf();
    let next = match RuntimeConfig::reload_from_path(&path, &state.xkb) {
        Ok(next) => next,
        Err(err) => {
            state.config_errors = collect_reload_errors(&path, &state.xkb, &err);
            crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::CONFIG_ERRORS);
            return Err(err);
        }
    };
    if !state.config_errors.is_empty() {
        state.config_errors.clear();
        crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::CONFIG_ERRORS);
    }
    if path == default_config_path() {
        if let Some(snap) = last_good_snapshot_path() {
            match fs::read_to_string(&path) {
                Ok(contents) => {
                    if let Err(err) = save_last_good_snapshot(&snap, &contents) {
                        log::warn!(
                            "failed to save last-good config snapshot {}: {err}",
                            snap.display()
                        );
                    }
                }
                Err(err) => {
                    log::warn!("failed to re-read {} for snapshot: {err}", path.display());
                }
            }
        }
    }
    let changed = apply_runtime_config(state, dispatcher, next, trigger);
    if state.ipc_enabled {
        dispatcher.dispatch(crate::ipc::IpcServerAction::ClearConfigOverride);
    }
    Ok(changed)
}

pub(crate) fn apply_runtime_config(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    mut next: RuntimeConfig,
    trigger: ReloadTrigger,
) -> bool {
    let path = next.path().to_path_buf();
    if next.general.renderer != state.config.general.renderer {
        log::warn!(
            "general.renderer is {requested} in {path} and the running renderer is {running}; restart the compositor to change it",
            requested = next.general.renderer,
            path = path.display(),
            running = state.config.general.renderer,
        );
        next.general.renderer = state.config.general.renderer;
    }
    if next.color_management.enabled != state.config.color_management.enabled {
        log::warn!(
            "color_management.enabled is {requested} in {path}; restart the compositor to change it",
            requested = next.color_management.enabled,
            path = path.display(),
        );
        next.color_management.enabled = state.config.color_management.enabled;
    }
    let enabled_changed = next.xwayland.enabled != state.config.xwayland.enabled;
    let scaling_mode_changed = next.xwayland.scaling_mode != state.config.xwayland.scaling_mode;
    let import_changed = next.general.import_environment != state.config.general.import_environment;
    let session_management_changed = next.session_management != state.config.session_management;
    let fullscreen_layer_changed =
        next.general.fullscreen_hides_top_layer != state.config.general.fullscreen_hides_top_layer;
    // Settings read at render time only: the next frame must commit even without damage.
    let output_policy_changed = next.general.send_content_type
        != state.config.general.send_content_type
        || next.general.vrr != state.config.general.vrr
        || next.output_vrr != state.config.output_vrr
        || next.general.drr != state.config.general.drr
        || next.general.drr_idle_ms != state.config.general.drr_idle_ms
        || next.output_drr != state.config.output_drr
        || next.general.supersample_2x != state.config.general.supersample_2x
        || next.general.supersample_filter != state.config.general.supersample_filter
        || next.output_supersample_2x != state.config.output_supersample_2x
        || fullscreen_layer_changed;
    let previous_blur = state.config.effects.blur;
    let night_light_changed = next.night_light != state.config.night_light;
    let idle_timeouts_changed = state.config.idle.timeouts != next.idle.timeouts;
    let before_sleep_presence_changed =
        state.config.idle.before_sleep.is_some() != next.idle.before_sleep.is_some();
    let input_changed = state.config.input != next.input;
    let workspaces_changed = next.general.workspaces != state.config.general.workspaces
        || next.output_workspaces != state.config.output_workspaces;
    let changed = state.config != next;
    let previous_config = state.config.clone();
    state.config = next;
    if matches!(trigger, ReloadTrigger::ManualBinding)
        && previous_config.included_paths != state.config.included_paths
    {
        dispatcher.dispatch(ConfigWatcherAction::Resync);
    }
    let _ = crate::output_management::forget_config_overrides(state, dispatcher, &previous_config);
    if import_changed {
        let import_environment = state.config.general.import_environment;
        log::info!("general.import_environment changed to {import_environment}");
        dispatcher
            .dispatch(crate::process::ProcessManagerAction::SetExportEnabled(import_environment));
    }
    if enabled_changed {
        let enabled = state.config.xwayland.enabled;
        log::info!("xwayland.enabled changed to {enabled}");
        dispatcher.dispatch(crate::xwayland::XwaylandAction::SetEnabled(enabled));
    }
    if scaling_mode_changed {
        // Ahead of `apply_output_settings`, so `SetWireScale` is queued before
        // the output broadcasts that function may add.
        dispatcher.dispatch(crate::clients::ClientManagerAction::XwaylandWireScaleChanged);
    }
    apply_general_settings(state, dispatcher);
    if session_management_changed {
        crate::session::sync_session_manager_global(state, dispatcher);
    }
    let output_requests =
        build_output_head_requests_from_config(state, &previous_config, &state.config);
    if !output_requests.is_empty() {
        if let Err(err) = crate::output_management::apply_configuration(
            state,
            dispatcher,
            &output_requests,
            crate::output_management::ApplyKind::Apply,
        ) {
            log::warn!("failed to apply configured output layout: {err:?}");
        }
    }
    apply_output_settings(state, dispatcher);
    if workspaces_changed {
        let changed_groups = state.sync_output_workspaces_with_config();
        for group_id in changed_groups {
            publish_workspace_group(state, dispatcher, group_id);
        }
    }
    if night_light_changed {
        state.apply_night_light_config(state.config.night_light, dispatcher);
    }
    if idle_timeouts_changed {
        crate::idle_policy::sync_config(state, dispatcher, std::time::Instant::now());
    }
    if before_sleep_presence_changed {
        dispatcher.dispatch(crate::dbus::DbusAction::SyncSleepInhibitor);
    }
    crate::seats::apply_seat_config(state, dispatcher, previous_config.seats != state.config.seats);
    if input_changed {
        crate::libinput::apply_input_config(state);
    }
    if previous_config.input.keyboard.layout != state.config.input.keyboard.layout
        || previous_config.input.keyboard.variant != state.config.input.keyboard.variant
        || previous_config.input.keyboard.options != state.config.input.keyboard.options
    {
        match state.xkb.reload_names(
            &state.config.input.keyboard.layout,
            &state.config.input.keyboard.variant,
            Some(&state.config.input.keyboard.options),
        ) {
            Ok(()) => {
                for seat_id in state.seats.ids() {
                    state.seats[seat_id].keyboard = state.xkb.create_keyboard_state();
                }
                crate::ipc::mark_dirty_topics(
                    state,
                    dispatcher,
                    crate::ipc::TopicMask::KEYBOARD_STATE,
                );
            }
            Err(err) => {
                log::warn!(
                    "failed to apply configured keyboard layout: {err}; keeping previous keymap"
                );
            }
        }
    }
    if fullscreen_layer_changed {
        for seat in state.seats.ids() {
            crate::input::focus::refresh_pointer_focus_only(state, dispatcher, seat);
            crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
        }
    }
    if output_policy_changed {
        let output_ids: Vec<_> = state
            .outputs
            .iter()
            .map(|(output_id, _)| output_id)
            .collect();
        for output_id in output_ids {
            state.force_output_redraw(output_id);
            if matches!(
                state.outputs.try_get(output_id).map(|o| o.backend),
                Some(crate::state::OutputBackend::Drm { .. })
            ) {
                dispatcher.dispatch_to(
                    crate::scheduler::output_scheduler_id(output_id),
                    crate::scheduler::OutputSchedulerAction::DrrPolicyChanged,
                );
            }
        }
    }
    if changed {
        dispatcher.dispatch(ClientManagerAction::OutputHeadsChanged);
        state.mark_all_workspaces_dirty();
        state.schedule_workspace_reconcile(dispatcher);
        dispatcher.dispatch(ClientManagerAction::BackgroundEffectCapabilitiesChanged);
        if state.config.effects.blur != previous_blur {
            let rects = state
                .outputs
                .iter()
                .filter_map(|(output_id, _)| state.output_bounds(output_id))
                .collect::<Vec<_>>();
            crate::drm::queue_global_damage(state, &rects);
        }
        request_outputs(state, state.outputs.iter().map(|(output_id, _)| output_id), dispatcher);
        kick_visual_animation_pump(dispatcher);
    }
    let trigger = match trigger {
        ReloadTrigger::ManualBinding => "manual binding",
        ReloadTrigger::AutomaticWatch => "file watch",
        ReloadTrigger::IpcOverride => "ipc override",
    };
    log::info!("reloaded config from {} via {}", path.display(), trigger);
    changed
}

pub fn dispatch_cursor_environment(general: &GeneralConfig, dispatcher: &mut Dispatcher) {
    let size = general.cursor_size.max(1).to_string();
    let theme = general.cursor_theme.trim();
    let mut export = vec![("XCURSOR_SIZE".to_string(), size.clone())];
    dispatcher.dispatch(ProcessManagerAction::SetEnv {
        key: "XCURSOR_SIZE".to_string(),
        value: Some(size),
    });
    if !theme.is_empty() && !theme.eq_ignore_ascii_case("tema") {
        let theme = theme.to_string();
        dispatcher.dispatch(ProcessManagerAction::SetEnv {
            key: "XCURSOR_THEME".to_string(),
            value: Some(theme.clone()),
        });
        export.push(("XCURSOR_THEME".to_string(), theme));
    }
    dispatcher.dispatch(ProcessManagerAction::ExportEnv { vars: export });
}

pub fn apply_general_settings(state: &mut State, dispatcher: &mut Dispatcher) {
    let general = state.config.general.clone();
    let palette = general.shell_theme_preset.to_cursor_palette();
    let mut changed_seat0 = false;
    for seat in state.seats.ids() {
        let changed = state.seats[seat].set_cursor_theme_with_palette(
            general.cursor_theme.clone(),
            general.cursor_size,
            palette,
        );
        if seat == SeatId::SEAT0 {
            changed_seat0 = changed;
        }
        if changed && state.seats[seat].cursor_is_visible() {
            let position = state.seats[seat].pointer_position();
            if seat == SeatId::SEAT0 {
                request_cursor_outputs_for_points(state, [position], dispatcher);
            } else {
                request_outputs_for_points(state, [position], dispatcher);
            }
        }
    }
    if changed_seat0 {
        dispatch_cursor_environment(&general, dispatcher);
        dispatcher.dispatch(crate::xwayland::XwaylandAction::RefreshHints);
    }
}

fn build_output_head_requests_from_config(
    state: &State,
    prev: &RuntimeConfig,
    next: &RuntimeConfig,
) -> Vec<crate::output_management::HeadRequest> {
    let any_changed = state.outputs.iter().any(|(_, o)| {
        next.output_mode(&o.name) != prev.output_mode(&o.name)
            || next.output_position(&o.name) != prev.output_position(&o.name)
            || next.output_enabled(&o.name) != prev.output_enabled(&o.name)
    });
    if !any_changed {
        return Vec::new();
    }

    state
        .outputs
        .iter()
        .map(|(output_id, o)| {
            let enabled = if next.output_enabled(&o.name) != prev.output_enabled(&o.name) {
                let wanted = next.output_enabled(&o.name).unwrap_or(o.enabled);
                if wanted && !o.enabled && !o.management.disabled {
                    false
                } else {
                    wanted
                }
            } else {
                o.enabled
            };
            let mode = if enabled && next.output_mode(&o.name) != prev.output_mode(&o.name) {
                next.output_mode(&o.name)
                    .map(|m| crate::output_management::ModeRequest::Custom {
                        width: m.width,
                        height: m.height,
                        refresh_millihz: m.refresh_mhz.unwrap_or(0),
                    })
            } else {
                None
            };
            let position =
                if enabled && next.output_position(&o.name) != prev.output_position(&o.name) {
                    next.output_position(&o.name)
                } else {
                    None
                };
            crate::output_management::HeadRequest {
                output_id,
                enabled,
                settings: crate::output_management::HeadSettings {
                    mode,
                    position,
                    transform: None,
                    scale: None,
                    adaptive_sync: None,
                },
            }
        })
        .collect()
}

pub fn apply_output_settings(state: &mut State, dispatcher: &mut Dispatcher) {
    state.refresh_output_colors();
    crate::drm::request_output_color_redraws(state, dispatcher);
    let changed_outputs = state.apply_output_scales_from_config();
    if !changed_outputs.is_empty() {
        request_outputs(state, changed_outputs.iter().copied(), dispatcher);
        for output_id in changed_outputs {
            dispatcher.dispatch(ClientManagerAction::OutputStateChanged { output_id });
        }
    }

    let mut to_unmirror = Vec::new();
    let mut to_mirror = Vec::new();
    for (_, output) in state.outputs.iter() {
        let desired = state.config.output_mirror(&output.name).map(str::to_string);
        if output.mirror_of == desired {
            continue;
        }
        match desired {
            None => to_unmirror.push(output.name.clone()),
            Some(source) => to_mirror.push((output.name.clone(), source)),
        }
    }
    for name in to_unmirror {
        if let Err(err) = state.set_output_mirror(&name, None, dispatcher) {
            log::warn!("failed to clear mirror on output `{name}`: {err}");
        }
    }
    for (name, source) in to_mirror {
        if let Err(err) = state.set_output_mirror(&name, Some(&source), dispatcher) {
            log::warn!("failed to set mirror on output `{name}` -> `{source}`: {err}");
        }
    }
}

fn log_spawn(command: &str, event: &ProcessEvent) {
    match event {
        ProcessEvent::Failed { error } => log::warn!("failed to spawn `{command}`: {error}"),
        ProcessEvent::Exited { exit: ChildExit::Code(0) } | ProcessEvent::Spawned { .. } => {}
        ProcessEvent::Exited { exit } => log::debug!("spawn `{command}` exited {exit:?}"),
        // The forker's own death is already logged. One line per child adds nothing.
        ProcessEvent::Lost => {}
    }
}

static NEXT_SPAWN_SCOPE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn escape_spawn_scope_component(command: &str) -> String {
    let token = command.split_whitespace().next().unwrap_or("");
    let basename = token.rsplit('/').next().unwrap_or(token);
    let mut sanitized = String::with_capacity(basename.len());
    let mut prev_underscore = false;
    for ch in basename.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '_' };
        if mapped == '_' {
            if !prev_underscore {
                sanitized.push('_');
                prev_underscore = true;
            }
        } else {
            sanitized.push(mapped);
            prev_underscore = false;
        }
    }
    let trimmed = sanitized.trim_matches(['_', '-']);
    let mut out = trimmed.to_string();
    if out.len() > 48 {
        out.truncate(48);
    }
    let out = out.trim_end_matches(['_', '-']);
    if out.is_empty() {
        "cmd".to_string()
    } else {
        out.to_string()
    }
}

fn systemd_run_scope_available() -> bool {
    Path::new("/run/systemd/system").exists()
        && env::var_os("XDG_RUNTIME_DIR")
            .filter(|d| !d.is_empty())
            .is_some_and(|dir| PathBuf::from(dir).join("systemd/private").exists())
        && env::var_os("PATH").is_some_and(|paths| {
            env::split_paths(&paths)
                .filter(|dir| !dir.as_os_str().is_empty())
                .any(|dir| dir.join("systemd-run").is_file())
        })
}

fn build_shell_spawn_argv(command: String, use_systemd_scope: bool) -> (String, Vec<String>) {
    if !use_systemd_scope {
        return ("sh".to_string(), vec!["-lc".to_string(), command]);
    }
    let slug = escape_spawn_scope_component(&command);
    let seq = NEXT_SPAWN_SCOPE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let unit = format!("app-tema-{slug}-{}-{seq}.scope", std::process::id());
    (
        "systemd-run".to_string(),
        vec![
            "--user".to_string(),
            "--scope".to_string(),
            "--quiet".to_string(),
            "--slice=app.slice".to_string(),
            format!("--unit={unit}"),
            "--collect".to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-lc".to_string(),
            command,
        ],
    )
}

fn spawn_shell_command(command: String, dispatcher: &mut Dispatcher) {
    let logged = command.clone();
    let (program, args) = build_shell_spawn_argv(command, systemd_run_scope_available());
    dispatcher.dispatch(ProcessManagerAction::Spawn(SpawnRequest {
        program,
        args,
        env: Vec::new(),
        fds: Vec::new(),
        notify: Some(Redispatcher::to::<ProcessManager>(move |event| {
            log_spawn(&logged, &event);
            ProcessManagerAction::Logged
        })),
    }));
}

pub fn dispatch_exec_once(commands: &[String], dispatcher: &mut Dispatcher) {
    for command in commands {
        spawn_shell_command(command.clone(), dispatcher);
    }
}

pub fn execute_action(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    action: CompositorAction,
) {
    execute_action_with_mods(state, dispatcher, seat, action, 0);
}

pub fn execute_action_with_mods(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    action: CompositorAction,
    trigger_mods: u32,
) {
    match action {
        CompositorAction::Spawn { command } => {
            spawn_shell_command(command, dispatcher);
        }
        CompositorAction::Quit => {
            log::info!("quitting compositor from keybinding");
            dispatcher.request_shutdown(ShutdownReason::Quit);
        }
        CompositorAction::ReloadConfig => {
            // A reload may remove the seat whose key triggered it. Safe: remove_seat
            // retires the state and handle_keyboard_key keeps indexing the retired seat
            // until PurgeRetiredSeats runs from the queue.
            if let Err(error) = reload_from_disk(state, dispatcher, ReloadTrigger::ManualBinding) {
                log::warn!("failed to reload config: {:#}", error);
            }
        }
        CompositorAction::WorkspaceNext => {
            activate_adjacent_workspace(
                state,
                dispatcher,
                seat,
                crate::visual_animation::WorkspaceTransitionDirection::Next,
            );
        }
        CompositorAction::WorkspacePrevious => {
            activate_adjacent_workspace(
                state,
                dispatcher,
                seat,
                crate::visual_animation::WorkspaceTransitionDirection::Previous,
            );
        }
        CompositorAction::Close => {
            let Some(window) = require_focused_window(state, seat, "close") else {
                return;
            };
            if !state.request_window_close(window, dispatcher) {
                log::info!("close ignored; focused window has no toplevel");
            }
        }
        CompositorAction::FocusNext => {
            cycle_focused_workspace(state, dispatcher, seat, FocusCycle::Next);
        }
        CompositorAction::FocusPrevious => {
            cycle_focused_workspace(state, dispatcher, seat, FocusCycle::Previous);
        }
        CompositorAction::ToggleFloating => {
            let Some(window) = require_focused_window(state, seat, "toggle-floating") else {
                return;
            };
            let floating = state
                .managed_window_state(window)
                .is_some_and(|managed| managed.mode == ManagedWindowMode::Floating);
            if state.set_window_floating(window, !floating) {
                if let Some(workspace_id) =
                    state.managed_window_state(window).map(|m| m.workspace_id)
                {
                    if state
                        .workspaces
                        .try_get(workspace_id)
                        .is_some_and(|ws| ws.layout.monocle)
                    {
                        if floating {
                            let monocle_root = state.monocle_root_for_window(workspace_id, window);
                            if let Some(ws) = state.workspaces.try_get_mut(workspace_id) {
                                if ws.layout.is_tiled_window(monocle_root) {
                                    ws.layout.set_monocle_window(Some(monocle_root));
                                }
                            }
                        }
                        crate::ipc::mark_dirty_topics(
                            state,
                            dispatcher,
                            crate::ipc::TopicMask::WORKSPACES
                                | crate::ipc::TopicMask::WINDOWS
                                | crate::ipc::TopicMask::FOCUSED_WINDOW,
                        );
                    }
                }
                if let Some(root) = state.window_root_surface(window) {
                    finish_root_mode_change(state, dispatcher, seat, root);
                }
            }
        }
        CompositorAction::ToggleFullscreen => {
            let Some(window) = require_focused_window(state, seat, "toggle-fullscreen") else {
                return;
            };
            let fullscreen = state
                .managed_window_state(window)
                .is_some_and(|managed| managed.fullscreen);
            if state.set_window_fullscreen(window, !fullscreen) {
                if let Some(root) = state.window_root_surface(window) {
                    finish_root_mode_change(state, dispatcher, seat, root);
                }
            }
        }
        CompositorAction::ToggleMaximize => {
            let Some(window) = require_focused_window(state, seat, "toggle-maximize") else {
                return;
            };
            let maximized = state
                .managed_window_state(window)
                .is_some_and(|managed| managed.maximized);
            if state.set_window_maximized(window, !maximized) {
                if let Some(root) = state.window_root_surface(window) {
                    finish_root_mode_change(state, dispatcher, seat, root);
                }
            }
        }
        CompositorAction::ToggleMonocle => {
            if let Some(workspace_id) = active_workspace_for_seat(state, seat) {
                toggle_monocle_workspace(state, dispatcher, seat, workspace_id);
            }
        }
        CompositorAction::ToggleShortcutsInhibit => {
            crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::toggle_focused(
                state, dispatcher, seat,
            );
            crate::wayland_objects::zwp_xwayland_keyboard_grab_v1::toggle_focused(state, seat);
        }
        CompositorAction::PowerOffOutputs => {
            crate::output_power::set_all_outputs_power(state, dispatcher, false);
        }
        CompositorAction::PowerOnOutputs => {
            crate::output_power::set_all_outputs_power(state, dispatcher, true);
        }
        CompositorAction::ToggleNightLight => {
            let enabled = state.toggle_night_light(dispatcher);
            log::info!("night-light toggled: enabled={enabled}");
        }
        CompositorAction::Dim { brightness } => {
            state.set_dim_brightness(Some(brightness), dispatcher);
        }
        CompositorAction::Undim => {
            state.set_dim_brightness(None, dispatcher);
        }
        CompositorAction::WorkspaceIndex { index } => {
            select_workspace_index(state, dispatcher, seat, index);
        }
        CompositorAction::MoveToWorkspace { index } => {
            move_focused_window_to_workspace(state, dispatcher, seat, index);
        }
        CompositorAction::WindowSwitcherNext => {
            crate::window_switcher::open_or_step(state, dispatcher, seat, 1, trigger_mods);
        }
        CompositorAction::WindowSwitcherPrev => {
            crate::window_switcher::open_or_step(state, dispatcher, seat, -1, trigger_mods);
        }
    }
}

fn compositor_action_from_file(
    description: &str,
    file: ActionFile,
) -> anyhow::Result<CompositorAction> {
    let ActionFile { action, command, index, brightness } = file;
    match action.as_str() {
        "spawn" => {
            reject_index(description, &action, index)?;
            reject_brightness(description, &action, brightness)?;
            let Some(command) = command.filter(|command| !command.is_empty()) else {
                bail!("binding `{description}` action `spawn` requires `command`");
            };
            Ok(CompositorAction::Spawn { command })
        }
        "quit" => {
            unit_action(description, &action, command, index, brightness, CompositorAction::Quit)
        }
        "reload-config" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::ReloadConfig,
        ),
        "workspace-next" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::WorkspaceNext,
        ),
        "workspace-previous" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::WorkspacePrevious,
        ),
        "close" => {
            unit_action(description, &action, command, index, brightness, CompositorAction::Close)
        }
        "focus-next" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::FocusNext,
        ),
        "focus-previous" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::FocusPrevious,
        ),
        "toggle-floating" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::ToggleFloating,
        ),
        "toggle-fullscreen" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::ToggleFullscreen,
        ),
        "toggle-maximize" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::ToggleMaximize,
        ),
        "toggle-monocle" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::ToggleMonocle,
        ),
        "toggle-shortcuts-inhibit" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::ToggleShortcutsInhibit,
        ),
        "power-off-outputs" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::PowerOffOutputs,
        ),
        "power-on-outputs" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::PowerOnOutputs,
        ),
        "toggle-night-light" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::ToggleNightLight,
        ),
        "dim" => {
            reject_command(description, &action, command)?;
            reject_index(description, &action, index)?;
            let brightness = match brightness {
                Some(v) => crate::night_light::NightBrightness::from_f32(v).map_err(|_| {
                    anyhow!("binding `{description}` action `dim` brightness must be in 0.1..=1.0")
                })?,
                None => crate::night_light::DEFAULT_DIM_BRIGHTNESS,
            };
            Ok(CompositorAction::Dim { brightness })
        }
        "undim" => {
            unit_action(description, &action, command, index, brightness, CompositorAction::Undim)
        }
        "workspace-index" => {
            indexed_action(description, &action, command, index, brightness, |index| {
                CompositorAction::WorkspaceIndex { index }
            })
        }
        "move-to-workspace" => {
            indexed_action(description, &action, command, index, brightness, |index| {
                CompositorAction::MoveToWorkspace { index }
            })
        }
        "window-switcher-next" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::WindowSwitcherNext,
        ),
        "window-switcher-prev" => unit_action(
            description,
            &action,
            command,
            index,
            brightness,
            CompositorAction::WindowSwitcherPrev,
        ),
        other => bail!("binding `{description}` has unknown action `{other}`"),
    }
}

fn compile_window_rule(file: WindowRuleFile) -> anyhow::Result<WindowRule> {
    if file.app_id.as_deref().is_some_and(str::is_empty) {
        bail!("`window-rule.match.app-id` must not be empty");
    }
    if file.title.as_deref().is_some_and(str::is_empty) {
        bail!("`window-rule.match.title` must not be empty");
    }
    if file.app_id.is_none() && file.title.is_none() {
        bail!("`window-rule.match` requires at least one of `app-id` or `title`");
    }
    if let Some((w, h)) = file.size {
        if w <= 0 || h <= 0 {
            bail!("`window-rule.size` dimensions must be greater than 0, got {w}x{h}");
        }
    }
    if let Some(ws) = file.workspace {
        if ws.index < 1 {
            bail!("`window-rule.workspace` must be >= 1, got {}", ws.index);
        }
    }
    if file.mode.is_none()
        && file.center.is_none()
        && file.size.is_none()
        && file.workspace.is_none()
        && file.workspace_layout.is_none()
    {
        bail!(
            "`window-rule` must specify at least one action (`mode`, `center`, `size`, `workspace`, `workspace-layout`)"
        );
    }
    Ok(WindowRule {
        app_id: file.app_id,
        title: file.title,
        mode: file.mode,
        center: file.center,
        size: file.size,
        workspace: file.workspace,
        workspace_layout: file.workspace_layout,
    })
}

fn parse_idle_config(file: IdleConfigFile) -> anyhow::Result<IdleConfig> {
    let before_sleep = file
        .before_sleep
        .map(|action| compositor_action_from_file("idle.before_sleep", action))
        .transpose()?;
    let after_sleep = file
        .after_sleep
        .map(|action| compositor_action_from_file("idle.after_sleep", action))
        .transpose()?;
    let on_lock = file
        .on_lock
        .map(|action| compositor_action_from_file("idle.on_lock", action))
        .transpose()?;
    let on_unlock = file
        .on_unlock
        .map(|action| compositor_action_from_file("idle.on_unlock", action))
        .transpose()?;
    let mut timeouts = Vec::with_capacity(file.timeouts.len());
    for (idx, timeout) in file.timeouts.into_iter().enumerate() {
        if timeout.timeout == 0 {
            bail!("idle.timeouts[{idx}].timeout must be greater than 0");
        }
        let on_timeout = compositor_action_from_file(
            &format!("idle.timeouts[{idx}].on_timeout"),
            timeout.on_timeout,
        )?;
        let on_resume = timeout
            .on_resume
            .map(|action| {
                compositor_action_from_file(&format!("idle.timeouts[{idx}].on_resume"), action)
            })
            .transpose()?;
        timeouts.push(IdleTimeoutConfig {
            timeout_secs: timeout.timeout,
            on_timeout,
            on_resume,
            ignore_inhibitors: timeout.ignore_inhibitors,
        });
    }
    Ok(IdleConfig { before_sleep, after_sleep, on_lock, on_unlock, timeouts })
}

fn parse_pointer_device_config(
    section: &str,
    file: PointerDeviceConfigFile,
) -> anyhow::Result<PointerDeviceConfig> {
    if let Some(speed) = file.accel_speed {
        if !speed.is_finite() || !(-1.0..=1.0).contains(&speed) {
            bail!("{section}.accel_speed must be a finite number in -1.0..=1.0, got {speed}");
        }
    }
    if let Some(factor) = file.scroll_factor {
        if !factor.is_finite() || !(MIN_SCROLL_FACTOR..=MAX_SCROLL_FACTOR).contains(&factor) {
            bail!(
                "{section}.scroll_factor must be a finite number in {MIN_SCROLL_FACTOR}..={MAX_SCROLL_FACTOR}, got {factor}"
            );
        }
    }
    Ok(PointerDeviceConfig {
        tap: file.tap,
        tap_button_map: file.tap_button_map,
        tap_and_drag: file.tap_and_drag,
        drag_lock: file.drag_lock,
        natural_scroll: file.natural_scroll,
        dwt: file.dwt,
        dwtp: file.dwtp,
        click_method: file.click_method,
        scroll_method: file.scroll_method,
        scroll_button: file.scroll_button,
        scroll_button_lock: file.scroll_button_lock,
        scroll_factor: file.scroll_factor,
        smooth_scroll: file.smooth_scroll,
        accel_speed: file.accel_speed,
        accel_profile: file.accel_profile,
        left_handed: file.left_handed,
        middle_emulation: file.middle_emulation,
    })
}

fn sanitize_keyboard_str(
    field: &str,
    raw: Option<&String>,
    default: String,
) -> anyhow::Result<String> {
    match raw {
        Some(value) => {
            let trimmed = value.trim().to_string();
            if trimmed.contains('\0') {
                bail!("input.keyboard.{field} must not contain NUL bytes");
            }
            Ok(trimmed)
        }
        None => Ok(default),
    }
}

fn parse_keyboard_config(file: &KeyboardConfigFile) -> anyhow::Result<KeyboardConfig> {
    let defaults = KeyboardConfig::default();
    let layout = sanitize_keyboard_str("layout", file.layout.as_ref(), defaults.layout)?;
    if layout.is_empty() {
        bail!("input.keyboard.layout must not be empty");
    }
    let variant = sanitize_keyboard_str("variant", file.variant.as_ref(), defaults.variant)?;
    let options = sanitize_keyboard_str("options", file.options.as_ref(), defaults.options)?;
    let repeat_rate = file.repeat_rate.unwrap_or(defaults.repeat_rate);
    if !(1..=200).contains(&repeat_rate) {
        bail!("input.keyboard.repeat-rate must be in 1..=200, got {repeat_rate}");
    }
    let repeat_delay = file.repeat_delay.unwrap_or(defaults.repeat_delay);
    if !(50..=5000).contains(&repeat_delay) {
        bail!("input.keyboard.repeat-delay must be in 50..=5000, got {repeat_delay}");
    }
    Ok(KeyboardConfig { layout, variant, options, repeat_rate, repeat_delay })
}

fn parse_input_config(file: InputConfigFile) -> anyhow::Result<InputConfig> {
    let keyboard = parse_keyboard_config(&file.keyboard)?;
    let mut touchpad = parse_pointer_device_config("input.touchpad", file.touchpad)?;
    if touchpad.tap.is_none() {
        touchpad.tap = Some(true);
    }
    let mouse = parse_pointer_device_config("input.mouse", file.mouse)?;
    let mut devices = Vec::with_capacity(file.devices.len());
    for (idx, device) in file.devices.into_iter().enumerate() {
        if device.name.is_none() && device.sysname.is_none() && device.id_path.is_none() {
            bail!("input.device[{idx}] must set at least one of `name`, `sysname`, or `id_path`");
        }
        let settings =
            parse_pointer_device_config(&format!("input.device[{idx}]"), device.settings)?;
        devices.push(InputDeviceConfig {
            match_rule: DeviceMatch {
                name: device.name,
                sysname: device.sysname,
                id_path: device.id_path,
            },
            settings,
        });
    }
    Ok(InputConfig { keyboard, touchpad, mouse, devices })
}

fn unit_action(
    description: &str,
    action: &str,
    command: Option<String>,
    index: Option<u32>,
    brightness: Option<f32>,
    value: CompositorAction,
) -> anyhow::Result<CompositorAction> {
    reject_command(description, action, command)?;
    reject_index(description, action, index)?;
    reject_brightness(description, action, brightness)?;
    Ok(value)
}

fn indexed_action(
    description: &str,
    action: &str,
    command: Option<String>,
    index: Option<u32>,
    brightness: Option<f32>,
    build: impl FnOnce(u32) -> CompositorAction,
) -> anyhow::Result<CompositorAction> {
    reject_command(description, action, command)?;
    reject_brightness(description, action, brightness)?;
    let Some(index) = index else {
        bail!("binding `{description}` action `{action}` requires `index`");
    };
    if index == 0 {
        bail!("binding `{description}` uses workspace index 0; indices are one-based");
    }
    Ok(build(index))
}

fn reject_command(description: &str, action: &str, command: Option<String>) -> anyhow::Result<()> {
    if command.is_some() {
        bail!("binding `{description}` action `{action}` does not take `command`");
    }
    Ok(())
}

fn reject_index(description: &str, action: &str, index: Option<u32>) -> anyhow::Result<()> {
    if index.is_some() {
        bail!("binding `{description}` action `{action}` does not take `index`");
    }
    Ok(())
}

fn reject_brightness(
    description: &str,
    action: &str,
    brightness: Option<f32>,
) -> anyhow::Result<()> {
    if brightness.is_some() {
        bail!("binding `{description}` action `{action}` does not take `brightness`");
    }
    Ok(())
}

/// The active output's workspace group. Output choice follows [`State::active_output_id`]:
/// the pointer output, then the keyboard focus, then the fallback output.
pub(crate) struct ActiveWorkspaceGroup {
    pub group_id: WorkspaceGroupId,
    pub workspace_id: WorkspaceId,
}

pub(crate) fn active_workspace_group(
    state: &State,
    seat: crate::seats::SeatId,
) -> Option<ActiveWorkspaceGroup> {
    let output_id = state.active_output_id_for_seat(seat)?;
    let group_id = state.workspace_group_for_output(output_id)?;
    let workspace_id = state.active_workspace_for_group(group_id)?;
    Some(ActiveWorkspaceGroup { group_id, workspace_id })
}

/// Window for the keyboard focus, walked up to a workspace-managed root.
///
/// Sway commands use the seat's focused container. A popup or subsurface here resolves to
/// its managed toplevel. Layer-shell focus and a missing focus have no window.
pub(crate) fn focused_managed_root(state: &State, seat: crate::seats::SeatId) -> Option<WindowId> {
    let focus = state.seats[seat].keyboard_focus()?;
    let root = state.root_surface_for_surface(focus.surface)?;
    let window = state.window_for_root(root)?;
    state
        .managed_window_state(window)
        .is_some()
        .then_some(window)
}

/// One-based index into the active output's workspace list.
///
/// Sway creates a workspace when a binding names one that does not exist. This compositor
/// keeps the output's existing list, so index 0 and an index past that list are absent.
pub(crate) fn workspace_at_index(
    state: &State,
    seat: crate::seats::SeatId,
    index: u32,
) -> Option<WorkspaceId> {
    let active = active_workspace_group(state, seat)?;
    let zero_based = usize::try_from(index.checked_sub(1)?).ok()?;
    state
        .workspace_groups
        .try_get(active.group_id)?
        .workspaces
        .get(zero_based)
        .copied()
}

pub(crate) fn require_focused_window(
    state: &State,
    seat: crate::seats::SeatId,
    action: &str,
) -> Option<WindowId> {
    let window = focused_managed_root(state, seat);
    if window.is_none() {
        log::info!("{action} ignored; no focused window");
    }
    window
}

pub(crate) fn require_workspace_index(
    state: &State,
    seat: crate::seats::SeatId,
    action: &str,
    index: u32,
) -> Option<WorkspaceId> {
    let workspace_id = workspace_at_index(state, seat, index);
    if workspace_id.is_none() {
        log::info!("{action} ignored; workspace index {index} is unavailable");
    }
    workspace_id
}

pub(crate) fn active_workspace_for_seat(
    state: &State,
    seat: crate::seats::SeatId,
) -> Option<WorkspaceId> {
    let output_id = state.active_output_id_for_seat(seat)?;
    state.active_workspace_for_output(output_id)
}

/// Toggle monocle layout on `workspace_id`, seeding `monocle_window` from the
/// seat's focused mapped window on that workspace when enabling.
pub(crate) fn toggle_monocle_workspace(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    workspace_id: WorkspaceId,
) {
    let Some(current) = state
        .workspaces
        .try_get(workspace_id)
        .map(|ws| ws.layout.monocle)
    else {
        return;
    };
    let enabled = !current;
    let initial = if enabled {
        focused_managed_root(state, seat)
            .filter(|&window| {
                state
                    .managed_window_state(window)
                    .is_some_and(|managed| managed.workspace_id == workspace_id && managed.mapped)
            })
            .map(|window| state.monocle_root_for_window(workspace_id, window))
            .filter(|&root| {
                state
                    .workspaces
                    .try_get(workspace_id)
                    .is_some_and(|ws| ws.layout.is_tiled_window(root))
            })
            .or_else(|| state.active_monocle_root(workspace_id))
    } else {
        None
    };
    if let Some(workspace) = state.workspaces.try_get_mut(workspace_id) {
        workspace.layout.monocle_rule_windows.clear();
        workspace.layout.set_monocle(enabled);
        if enabled {
            workspace.layout.set_monocle_window(initial);
        }
    }
    let outputs = state.workspace_output_ids(workspace_id);
    if !outputs.is_empty() {
        request_outputs(state, outputs, dispatcher);
    }
    crate::input::focus::refresh_pointer_focus_only(state, dispatcher, seat);
    state.schedule_workspace_reconcile(dispatcher);
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::WORKSPACES
            | crate::ipc::TopicMask::WINDOWS
            | crate::ipc::TopicMask::FOCUSED_WINDOW,
    );
}

/// Step `monocle_window` forward or backward around `workspace_id`'s stable
/// monocle ring without permuting tiled split slots or floating z-order.
pub(crate) fn cycle_monocle_workspace(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    workspace_id: WorkspaceId,
    reverse: bool,
) {
    let Some(workspace) = state.workspaces.try_get(workspace_id) else {
        return;
    };
    if !workspace.layout.monocle
        || workspace.layout.fullscreen.is_some()
        || workspace.layout.maximized.is_some()
    {
        return;
    }
    let ring = state.workspace_monocle_ring(workspace_id);
    if ring.len() < 2 {
        return;
    }
    let cur_idx = state
        .active_monocle_root(workspace_id)
        .and_then(|active| ring.iter().position(|&w| w == active))
        .unwrap_or(0);
    let next_idx =
        if reverse { (cur_idx + ring.len() - 1) % ring.len() } else { (cur_idx + 1) % ring.len() };
    let target = ring[next_idx];
    if let Some(workspace) = state.workspaces.try_get_mut(workspace_id) {
        workspace.layout.set_monocle_window(Some(target));
    }
    let Some(target_root) = state.window_root_surface(target) else {
        return;
    };
    if state.seats[seat]
        .keyboard_focus()
        .map(|focus| focus.surface)
        != Some(target_root)
    {
        crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    }
    let outputs = state.workspace_output_ids(workspace_id);
    if !outputs.is_empty() {
        request_outputs(state, outputs, dispatcher);
    }
    state.schedule_workspace_reconcile(dispatcher);
    crate::input::set_keyboard_focus(
        state,
        dispatcher,
        seat,
        Some(crate::input::SurfaceFocus::new(target_root)),
    );
    crate::input::focus::refresh_pointer_focus_only(state, dispatcher, seat);
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::WORKSPACES
            | crate::ipc::TopicMask::WINDOWS
            | crate::ipc::TopicMask::FOCUSED_WINDOW,
    );
}

enum FocusCycle {
    Next,
    Previous,
}

/// Rotate one stacking band of the focused window's workspace.
///
/// Paint order is tiled windows, back to front, then floating windows. Next moves the
/// backmost window to the front of its band, so repeated next walks tiled windows when
/// any exist and otherwise walks the floating stack. Previous moves the frontmost window
/// to the back of its band, so repeated previous walks floating windows when any exist.
/// A floating raise-to-top would bounce between the top two windows, so the whole band
/// rotates. Tiled windows keep their split slots and move through them.
fn cycle_focused_workspace(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    cycle: FocusCycle,
) {
    let action = match cycle {
        FocusCycle::Next => "focus-next",
        FocusCycle::Previous => "focus-previous",
    };
    let Some(focused) = require_focused_window(state, seat, action) else {
        return;
    };
    let Some(workspace_id) = state
        .managed_window_state(focused)
        .map(|managed| managed.workspace_id)
    else {
        log::info!("{action} ignored; focused window has no workspace");
        return;
    };
    let Some(workspace) = state.workspaces.try_get(workspace_id) else {
        return;
    };
    if workspace.layout.fullscreen.is_some() || workspace.layout.maximized.is_some() {
        return;
    }
    if workspace.layout.monocle {
        cycle_monocle_workspace(
            state,
            dispatcher,
            seat,
            workspace_id,
            matches!(cycle, FocusCycle::Previous),
        );
        return;
    }
    let mut tiled = workspace.layout.tiled_windows();
    let mut floating = workspace.layout.floating_windows();
    if tiled.is_empty() && floating.is_empty() {
        log::info!("{action} ignored; no workspace window");
        return;
    }

    let target = match cycle {
        FocusCycle::Next => {
            if !tiled.is_empty() {
                rotate_back_to_front(&mut tiled);
                tiled[tiled.len() - 1]
            } else {
                rotate_back_to_front(&mut floating);
                floating[floating.len() - 1]
            }
        }
        FocusCycle::Previous => {
            if !floating.is_empty() {
                rotate_front_to_back(&mut floating);
                floating[floating.len() - 1]
            } else {
                rotate_front_to_back(&mut tiled);
                tiled[tiled.len() - 1]
            }
        }
    };

    {
        let Some(workspace) = state.workspaces.try_get_mut(workspace_id) else {
            return;
        };
        if !workspace.layout.reorder_tiled_windows(&tiled)
            || !workspace.layout.set_floating_windows(floating)
        {
            return;
        }
        workspace.layout.focus_window(target);
    }
    let Some(target_root) = state.window_root_surface(target) else {
        return;
    };
    if state.seats[seat]
        .keyboard_focus()
        .map(|focus| focus.surface)
        != Some(target_root)
    {
        crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    }
    let outputs = state.workspace_output_ids(workspace_id);
    if !outputs.is_empty() {
        request_outputs(state, outputs, dispatcher);
    }
    state.schedule_workspace_reconcile(dispatcher);
    crate::input::set_keyboard_focus(
        state,
        dispatcher,
        seat,
        Some(crate::input::SurfaceFocus::new(target_root)),
    );
}

fn rotate_back_to_front<T>(order: &mut Vec<T>) {
    if order.len() < 2 {
        return;
    }
    let backmost = order.remove(0);
    order.push(backmost);
}

fn rotate_front_to_back<T>(order: &mut Vec<T>) {
    if order.len() < 2 {
        return;
    }
    let Some(frontmost) = order.pop() else {
        return;
    };
    order.insert(0, frontmost);
}

fn finish_root_mode_change(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    root: Resolved<WlSurfaceId>,
) {
    let outputs = state
        .root_surface_workspace(root)
        .map(|workspace_id| state.workspace_output_ids(workspace_id))
        .unwrap_or_default();
    if !outputs.is_empty() {
        request_outputs(state, outputs, dispatcher);
    }
    // A keybinding keeps the focused window. `refresh_scene_focus` would replace keyboard
    // focus with whatever is under the pointer.
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    state.schedule_workspace_reconcile(dispatcher);
    crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher, seat);
}

fn publish_workspace_group(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    group_id: WorkspaceGroupId,
) {
    let outputs = state.workspace_group_output_ids(group_id);
    publish_workspace_outputs(state, dispatcher, outputs);
}

fn publish_workspace_outputs(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    outputs: impl IntoIterator<Item = crate::state::OutputId>,
) {
    state.schedule_workspace_publish(dispatcher, outputs);
    kick_visual_animation_pump(dispatcher);
}

pub(crate) fn select_workspace_index(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    index: u32,
) {
    let Some(workspace_id) = require_workspace_index(state, seat, "workspace-index", index) else {
        return;
    };
    let Some(group_id) = state
        .workspaces
        .try_get(workspace_id)
        .and_then(|workspace| workspace.group)
    else {
        return;
    };
    // `activate_workspace` is false when the index is already showing. That skips the slide.
    if !state.activate_workspace(workspace_id) {
        return;
    }
    log::info!("workspace index {index} on group {group_id:?}");
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    publish_workspace_group(state, dispatcher, group_id);
}

fn move_focused_window_to_workspace(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    index: u32,
) {
    let Some(window) = require_focused_window(state, seat, "move-to-workspace") else {
        return;
    };
    let Some(workspace_id) = require_workspace_index(state, seat, "move-to-workspace", index)
    else {
        return;
    };
    let source_workspace = state
        .managed_window_state(window)
        .map(|managed| managed.workspace_id);
    let already_there = source_workspace == Some(workspace_id);
    if !already_there && !state.assign_window_to_workspace(window, workspace_id) {
        log::info!("move-to-workspace ignored; could not move the focused window");
        return;
    }
    let activated = state.activate_workspace(workspace_id);
    if already_there && !activated {
        return;
    }
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    // Sway's `move container to workspace` can leave the seat on the source workspace.
    // This binding follows the window and sets keyboard focus before Phase::Layout
    // runs `ReconcileLayout`, so `keep_or_restore_keyboard_focus` preserves focus on
    // the moved window and `recheck_pointer_capture` runs against the settled layout.
    log::info!("move window to workspace index {index}");
    let mut outputs = Vec::new();
    if let Some(source_workspace) = source_workspace {
        outputs.extend(state.workspace_output_ids(source_workspace));
    }
    outputs.extend(state.workspace_output_ids(workspace_id));
    publish_workspace_outputs(state, dispatcher, outputs);
    let Some(root) = state.window_root_surface(window) else {
        return;
    };
    crate::input::set_keyboard_focus(
        state,
        dispatcher,
        seat,
        Some(crate::input::SurfaceFocus::new(root)),
    );
}

fn activate_adjacent_workspace(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    direction: crate::visual_animation::WorkspaceTransitionDirection,
) {
    let Some(group_id) = state.activate_adjacent_workspace(seat, direction) else {
        log::info!("workspace {direction:?} ignored; this output has only one workspace");
        return;
    };
    log::info!("workspace {direction:?} on group {group_id:?}");
    finish_workspace_activation(state, dispatcher, seat, group_id);
}

/// What a workspace switch by binding does after `active_workspace` changed.
pub(crate) fn finish_workspace_activation(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    group_id: WorkspaceGroupId,
) {
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    publish_workspace_group(state, dispatcher, group_id);
}

pub fn default_config_path() -> PathBuf {
    if let Ok(xdg_config_home) = env::var("XDG_CONFIG_HOME") {
        if !xdg_config_home.is_empty() {
            return PathBuf::from(xdg_config_home)
                .join(CONFIG_DIR_NAME)
                .join(CONFIG_FILE_NAME);
        }
    }
    if let Ok(home) = env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join(CONFIG_DIR_NAME)
                .join(CONFIG_FILE_NAME);
        }
    }
    PathBuf::from(CONFIG_FILE_NAME)
}

/// Resolve `$XDG_STATE_HOME/tema/last-good-config.kdl` (fallback `$HOME/.local/state/tema/last-good-config.kdl`).
pub(crate) fn last_good_snapshot_path() -> Option<PathBuf> {
    if let Some(xdg_state_home) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(xdg_state_home)
                .join(CONFIG_DIR_NAME)
                .join("last-good-config.kdl"),
        );
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join(CONFIG_DIR_NAME)
                .join("last-good-config.kdl"),
        );
    }
    None
}

/// Atomically copy `contents` to `snapshot_path` (create parent dirs, write `.tmp`, rename).
fn save_last_good_snapshot(snapshot_path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = snapshot_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = snapshot_path.with_extension("kdl.tmp");
    fs::write(&tmp_path, contents)?;
    fs::rename(&tmp_path, snapshot_path)
}

fn parse_gesture_binding(description: &str) -> anyhow::Result<(u32, SwipeDirection)> {
    let parts: Vec<&str> = description.split(':').map(str::trim).collect();
    let [kind, fingers, direction] = parts.as_slice() else {
        bail!("gesture binding `{description}` must look like swipe:<fingers>:<direction>");
    };
    if kind.eq_ignore_ascii_case("pinch") || kind.eq_ignore_ascii_case("hold") {
        bail!("gesture binding `{description}`: only swipe gestures can be bound");
    }
    if !kind.eq_ignore_ascii_case("swipe") {
        bail!("gesture binding `{description}` must look like swipe:<fingers>:<direction>");
    }
    let fingers = fingers
        .parse::<u32>()
        .ok()
        .filter(|fingers| (3..=5).contains(fingers))
        .ok_or_else(|| {
            anyhow::anyhow!("gesture binding `{description}`: finger count must be 3, 4 or 5")
        })?;
    let direction = match direction.to_ascii_lowercase().as_str() {
        "left" => SwipeDirection::Left,
        "right" => SwipeDirection::Right,
        "up" => SwipeDirection::Up,
        "down" => SwipeDirection::Down,
        _ => bail!("gesture binding `{description}`: direction must be left, right, up or down"),
    };
    Ok((fingers, direction))
}

fn parse_binding(description: &str, keymap: &xkb::Keymap) -> anyhow::Result<KeyBinding> {
    let parts: Vec<_> = description
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("binding is empty");
    }
    let (key_name, modifier_names) = parts.split_last().unwrap();
    let keysym_name = normalize_keysym_name(key_name);
    let keysym = xkb::keysym_from_name(&keysym_name, xkb::KEYSYM_CASE_INSENSITIVE);
    if keysym.raw() == xkb::keysyms::KEY_NoSymbol {
        bail!("unknown keysym `{}`", key_name);
    }
    let modifiers = parse_modifier_mask(modifier_names, keymap)?;
    if binding_shadowed_by_vt_switch(keysym, modifier_names) {
        log::warn!(
            "binding `{description}` is shadowed by VT switching; Ctrl+Alt+F1..F12 is built in"
        );
    }
    Ok(KeyBinding { description: description.to_string(), keysym, modifiers })
}

fn binding_shadowed_by_vt_switch(keysym: xkb::Keysym, modifier_names: &[&str]) -> bool {
    if crate::xkb::vt_for_keysym(keysym).is_some() {
        return true;
    }
    let raw = keysym.raw();
    (xkb::keysyms::KEY_F1..=xkb::keysyms::KEY_F12).contains(&raw)
        && modifiers_are_exactly_ctrl_alt(modifier_names)
}

fn modifiers_are_exactly_ctrl_alt(modifier_names: &[&str]) -> bool {
    if modifier_names.len() != 2 {
        return false;
    }
    let mut ctrl = false;
    let mut alt = false;
    for name in modifier_names {
        match normalize_modifier_name(name) {
            Some(name) if name == xkb::MOD_NAME_CTRL && !ctrl => ctrl = true,
            Some(name) if name == xkb::MOD_NAME_ALT && !alt => alt = true,
            _ => return false,
        }
    }
    ctrl && alt
}

fn parse_mouse_binding(
    description: &str,
    keymap: &xkb::Keymap,
) -> anyhow::Result<MouseBindingTrigger> {
    let parts: Vec<_> = description
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("binding is empty");
    }
    let (button_name, modifier_names) = parts.split_last().unwrap();
    let Some(button_name) = button_name.strip_prefix("mouse:") else {
        bail!("mouse binding must end with `mouse:<button>`");
    };
    let button = parse_mouse_button(button_name)?;
    let modifiers = parse_modifier_mask(modifier_names, keymap)?;
    Ok(MouseBindingTrigger { description: description.to_string(), button, modifiers })
}

fn parse_modifier_mask(modifier_names: &[&str], keymap: &xkb::Keymap) -> anyhow::Result<u32> {
    let mut modifiers = 0u32;
    for modifier_name in modifier_names {
        let canonical = normalize_modifier_name(modifier_name)
            .ok_or_else(|| anyhow!("unknown modifier `{}`", modifier_name))?;
        let index = keymap.mod_get_index(&canonical);
        if index == xkb::MOD_INVALID {
            bail!("modifier `{}` is not present in the current keymap", modifier_name);
        }
        if index >= u32::BITS {
            bail!("modifier `{}` index {} exceeds supported mask size", modifier_name, index);
        }
        modifiers |= 1u32 << index;
    }
    Ok(modifiers)
}

fn parse_mouse_button(name: &str) -> anyhow::Result<u32> {
    match name.to_ascii_lowercase().as_str() {
        "left" => Ok(BTN_LEFT),
        "right" => Ok(BTN_RIGHT),
        "middle" => Ok(BTN_MIDDLE),
        other => other
            .parse()
            .with_context(|| format!("unknown mouse button `{name}`")),
    }
}

fn normalize_binding_keysym(keysym: xkb::Keysym) -> xkb::Keysym {
    if keysym.raw() == xkb::keysyms::KEY_ISO_Left_Tab {
        xkb::Keysym::from(xkb::keysyms::KEY_Tab)
    } else {
        keysym
    }
}

fn normalize_modifier_name(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "shift" => Some(xkb::MOD_NAME_SHIFT),
        "ctrl" | "control" => Some(xkb::MOD_NAME_CTRL),
        "alt" => Some(xkb::MOD_NAME_ALT),
        "super" | "logo" | "mod4" => Some(xkb::MOD_NAME_LOGO),
        _ => None,
    }
}

fn normalize_keysym_name(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "enter" => "Return".to_string(),
        "esc" => "Escape".to_string(),
        "del" => "Delete".to_string(),
        "pgup" => "Page_Up".to_string(),
        "pgdown" => "Page_Down".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        other if other.len() == 1 => other.to_string(),
        _ => name.replace('-', "_"),
    }
}

fn sanitize_cursor_theme(theme: String) -> String {
    let trimmed = theme.trim();
    if trimmed.is_empty() {
        DEFAULT_CURSOR_THEME.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_cursor_size(size: u32) -> u32 {
    size.max(1)
}

fn sanitize_non_negative_i32(value: i32) -> i32 {
    value.max(0)
}

fn parse_rgba_color(raw: &str) -> anyhow::Result<RgbaColor> {
    fn parse_hex_byte(component: &str, raw: &str) -> anyhow::Result<u8> {
        u8::from_str_radix(component, 16)
            .with_context(|| format!("`{raw}` contains an invalid hex component"))
    }

    fn parse_hex_color(hex: &str, raw: &str) -> anyhow::Result<RgbaColor> {
        match hex.len() {
            6 => Ok(RgbaColor::new(
                parse_hex_byte(&hex[0..2], raw)?,
                parse_hex_byte(&hex[2..4], raw)?,
                parse_hex_byte(&hex[4..6], raw)?,
                0xff,
            )),
            8 => Ok(RgbaColor::new(
                parse_hex_byte(&hex[0..2], raw)?,
                parse_hex_byte(&hex[2..4], raw)?,
                parse_hex_byte(&hex[4..6], raw)?,
                parse_hex_byte(&hex[6..8], raw)?,
            )),
            _ => bail!(
                "expected 6 or 8 hex digits in `{raw}` (supported forms: #RRGGBB, #RRGGBBAA, rgb(...), rgba(...), 0xRRGGBB, 0xRRGGBBAA)"
            ),
        }
    }

    let raw = raw.trim();
    let hex = raw
        .strip_prefix('#')
        .or_else(|| raw.strip_prefix("0x"))
        .or_else(|| raw.strip_prefix("0X"))
        .or_else(|| {
            raw.strip_prefix("rgba(")
                .and_then(|value| value.strip_suffix(')'))
        })
        .or_else(|| {
            raw.strip_prefix("rgb(")
                .and_then(|value| value.strip_suffix(')'))
        })
        .unwrap_or(raw)
        .trim();
    if hex.is_empty() {
        bail!("color must not be empty");
    }
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("`{raw}` is not a valid hex color");
    }
    parse_hex_color(hex, raw)
}

impl fmt::Display for RgbaColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
    }
}

/// Resolve the immediate target path of a symlink (works even if the target is
/// momentarily missing/unlinked).
fn symlink_target_path(path: &Path) -> Option<PathBuf> {
    let target = fs::read_link(path).ok()?;
    if target.is_absolute() {
        Some(target)
    } else {
        Some(path.parent()?.join(target))
    }
}

fn nearest_existing_directory_and_entry(path: &Path) -> Option<(PathBuf, OsString)> {
    let mut entry = path;
    while let Some(raw_parent) = entry.parent() {
        let parent = if raw_parent.as_os_str().is_empty() { Path::new(".") } else { raw_parent };
        if parent.is_dir() {
            let dir = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            let name = entry.file_name()?.to_os_string();
            return Some((dir, name));
        }
        if parent == Path::new(".") {
            break;
        }
        entry = parent;
    }
    None
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::ClientId,
            input::SurfaceFocus,
            protocol_generated::WlSurfaceId,
            runner::Dispatcher,
            state::{BackendOutputRef, DrmId, OutputId},
            test_support::{
                insert_window, state_for_tests, state_for_tests_with_config, test_output,
                test_output_with_crtc_name,
            },
            wayland_objects::wl_surface::WlSurface,
            window_rules::{WindowRuleMode, WindowRuleWorkspace},
        },
    };

    #[test]
    fn parses_kdl_binding_with_aliases() {
        let xkb = Xkb::new();
        let parsed: ConfigFile = crate::kdl_config::parse_config_file(
            r##"
            general {
                cursor-theme "Adwaita"
                cursor-size 32
                outer-gap 12
                inner-gap 6
            }

            decorations {
                rounding 7
                rounding-power 3.5

                border {
                    size 4
                    active-start-color "#11223344"
                    active-end-color "#22334455"
                    inactive-start-color "rgba(55667788)"
                    inactive-end-color "#66778899"
                    gradient-angle-degrees 15
                }

                shadow {
                    radius 18
                    offset-x 2
                    offset-y 9
                    color "#01020380"
                    power 2.5
                }
            }

            binds {
                "Super+Enter" { spawn "alacritty"; }
                "Ctrl+Shift+Esc" { reload-config; }
            }
            "##,
        )
        .unwrap();

        let config = RuntimeConfig::compile(PathBuf::from("config.kdl"), parsed, &xkb).unwrap();
        assert_eq!(config.general.cursor_theme, "Adwaita");
        assert_eq!(config.general.cursor_size, 32);
        assert_eq!(config.general.outer_gap, 12);
        assert_eq!(config.general.inner_gap, 6);
        assert_eq!(config.decorations.rounding, 7);
        assert_eq!(config.decorations.rounding_power, RoundingPower::sanitize(3.5));
        assert_eq!(
            config.decorations.border,
            BorderDecorationConfig {
                size: 4,
                active_start_color: RgbaColor::new(0x11, 0x22, 0x33, 0x44),
                active_end_color: RgbaColor::new(0x22, 0x33, 0x44, 0x55),
                inactive_start_color: RgbaColor::new(0x55, 0x66, 0x77, 0x88),
                inactive_end_color: RgbaColor::new(0x66, 0x77, 0x88, 0x99),
                gradient_angle_degrees: 15,
            }
        );
        assert_eq!(
            config.decorations.shadow,
            ShadowDecorationConfig {
                radius: 18,
                offset_x: 2,
                offset_y: 9,
                color: RgbaColor::new(0x01, 0x02, 0x03, 0x80),
                power: ShadowPower::sanitize(2.5),
            }
        );
        assert_eq!(config.bindings.len(), 2);
        let enter = config
            .bindings
            .iter()
            .find(|binding| binding.trigger.description == "Super+Enter")
            .unwrap();
        let escape = config
            .bindings
            .iter()
            .find(|binding| binding.trigger.description == "Ctrl+Shift+Esc")
            .unwrap();
        assert_eq!(enter.trigger.keysym, xkb::keysym_from_name("Return", 0));
        assert_eq!(escape.trigger.keysym, xkb::keysym_from_name("Escape", 0));
    }

    #[test]
    fn negative_gap_border_and_rounding_values_are_clamped_to_zero() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            general {
                outer-gap -5
                inner-gap -7
            }

            decorations {
                rounding -5
                rounding-power 0.0
                resize-grab-extent -4

                border {
                    size -9
                }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(config.general.outer_gap, 0);
        assert_eq!(config.general.inner_gap, 0);
        assert_eq!(config.decorations.border.size, 0);
        assert_eq!(config.decorations.rounding, 0);
        assert_eq!(config.decorations.resize_grab_extent, 0);
        assert_eq!(config.decorations.rounding_power, RoundingPower::DEFAULT);
        assert_eq!(config.decorations.shadow.power, ShadowPower::DEFAULT);
    }

    #[test]
    fn decoration_defaults_reserve_a_one_pixel_border() {
        let config = RuntimeConfig::default();
        let parsed = RuntimeConfig::parse_for_test("", &Xkb::new()).unwrap();

        assert_eq!(config.decorations.border.size, 1);
        assert_eq!(parsed.decorations.border.size, 1);
        assert_eq!(
            config.decorations.border.active_start_color,
            RgbaColor::new(0x50, 0x78, 0xc8, 0xff)
        );
        assert_eq!(
            config.decorations.border.inactive_start_color,
            RgbaColor::new(0x33, 0x38, 0x44, 0xff)
        );
        assert_eq!(config.decorations.rounding, 0);
        assert_eq!(config.decorations.resize_grab_extent, RESIZE_GRAB_EXTENT_DEFAULT);
        assert_eq!(parsed.decorations.resize_grab_extent, RESIZE_GRAB_EXTENT_DEFAULT);
        assert_eq!(config.decorations.rounding_power, RoundingPower::DEFAULT);
    }

    #[test]
    fn rejects_removed_decoration_config_keys() {
        let xkb = Xkb::new();
        for source in [
            "decorations {\n    xdg {\n        no-protocol \"client\"\n    }\n}\n",
            "decorations {\n    border {\n        thickness 2\n    }\n}\n",
            "general {\n    decoration-insets {\n        top 5\n    }\n}\n",
            "decorations {\n    border {\n        rounding 8\n    }\n}\n",
        ] {
            let error = RuntimeConfig::parse_for_test(source, &xkb).unwrap_err();
            assert!(
                error.to_string().contains("unknown node"),
                "expected `{source}` to be rejected, got {error:#}"
            );
        }
    }

    #[test]
    fn parses_supported_color_formats() {
        assert_eq!(parse_rgba_color("#5078c8").unwrap(), RgbaColor::new(0x50, 0x78, 0xc8, 0xff));
        assert_eq!(parse_rgba_color("0x333844ff").unwrap(), RgbaColor::new(0x33, 0x38, 0x44, 0xff));
        assert_eq!(
            parse_rgba_color("rgba(11223344)").unwrap(),
            RgbaColor::new(0x11, 0x22, 0x33, 0x44)
        );
    }

    #[test]
    fn invalid_border_rounding_power_falls_back_to_default() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            decorations {
                rounding 8
                rounding-power -1.0
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(config.decorations.rounding, 8);
        assert_eq!(config.decorations.rounding_power, RoundingPower::DEFAULT);
    }

    #[test]
    fn invalid_shadow_power_falls_back_to_default() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            decorations {
                shadow {
                    power 0.0
                }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(config.decorations.shadow.power, ShadowPower::DEFAULT);
    }

    #[test]
    fn rejects_duplicate_compiled_bindings() {
        let xkb = Xkb::new();
        let parsed: ConfigFile = crate::kdl_config::parse_config_file(
            r#"
            binds {
                "Super+Enter" { reload-config; }
                "Mod4+Return" { spawn "alacritty"; }
            }
            "#,
        )
        .unwrap();

        let error = RuntimeConfig::compile(PathBuf::from("config.kdl"), parsed, &xkb).unwrap_err();
        assert!(error.to_string().contains("duplicate binding"));
    }

    #[test]
    fn seat_rules_reject_reserved_transient_names() {
        let xkb = Xkb::new();
        let parsed: ConfigFile = crate::kdl_config::parse_config_file(
            r#"
            seat "transient-1" {
                device sysname="event7"
            }
            "#,
        )
        .unwrap();

        let error = RuntimeConfig::compile(PathBuf::from("config.kdl"), parsed, &xkb).unwrap_err();
        assert!(error.to_string().contains("reserved for transient seats"), "{error}");
    }

    #[test]
    fn vt_switch_bindings_still_load() {
        assert!(binding_shadowed_by_vt_switch(
            xkb::Keysym::from(xkb::keysyms::KEY_XF86Switch_VT_1),
            &[],
        ));
        assert!(binding_shadowed_by_vt_switch(
            xkb::Keysym::from(xkb::keysyms::KEY_XF86Switch_VT_12),
            &["Super"],
        ));
        assert!(binding_shadowed_by_vt_switch(
            xkb::Keysym::from(xkb::keysyms::KEY_F1),
            &["Ctrl", "Alt"]
        ));
        assert!(binding_shadowed_by_vt_switch(
            xkb::Keysym::from(xkb::keysyms::KEY_F12),
            &["Alt", "control"]
        ));
        assert!(!binding_shadowed_by_vt_switch(
            xkb::Keysym::from(xkb::keysyms::KEY_F1),
            &["Super"]
        ));
        assert!(!binding_shadowed_by_vt_switch(
            xkb::Keysym::from(xkb::keysyms::KEY_F1),
            &["Ctrl", "Alt", "Shift"]
        ));
        assert!(!binding_shadowed_by_vt_switch(xkb::Keysym::from(xkb::keysyms::KEY_F1), &[]));

        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Ctrl+Alt+F1" { quit; }
                "Ctrl+Alt+XF86Switch_VT_2" { close; }
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(config.bindings.len(), 2);
    }

    #[test]
    fn parses_mouse_bindings_with_aliases() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
                "Alt+mouse:273" { resize-window; }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(config.mouse_bindings.len(), 2);
        let move_binding = config
            .mouse_bindings
            .iter()
            .find(|binding| binding.trigger.description == "Super+mouse:left")
            .unwrap();
        let resize_binding = config
            .mouse_bindings
            .iter()
            .find(|binding| binding.trigger.description == "Alt+mouse:273")
            .unwrap();
        assert_eq!(move_binding.trigger.button, BTN_LEFT);
        assert_eq!(move_binding.action, MouseBindingAction::MoveWindow);
        assert_eq!(resize_binding.trigger.button, BTN_RIGHT);
        assert_eq!(resize_binding.action, MouseBindingAction::ResizeWindow);
    }

    #[test]
    fn matches_mouse_binding_for_pressed_modifiers() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &xkb,
        )
        .unwrap();
        let mut keyboard = xkb.create_keyboard_state();

        assert_eq!(config.binding_for_pointer_button(&keyboard, BTN_LEFT), None);
        keyboard.update_key(125, true);
        assert_eq!(
            config.binding_for_pointer_button(&keyboard, BTN_LEFT),
            Some(MouseBindingAction::MoveWindow)
        );
    }

    #[test]
    fn rejects_duplicate_mouse_bindings() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
                "Mod4+mouse:272" { resize-window; }
            }
            "#,
            &xkb,
        );

        let error = config.unwrap_err();
        assert!(error.to_string().contains("duplicate mouse binding"));
    }

    #[test]
    fn parses_swipe_gesture_bindings() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            gestures {
                "swipe:3:left" { workspace-next; }
                " Swipe : 4 : UP " { spawn "foo"; }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(config.gesture_bindings.len(), 2);
        assert!(config.gesture_bindings.iter().any(|binding| {
            binding.fingers == 3
                && binding.direction == SwipeDirection::Left
                && binding.action == CompositorAction::WorkspaceNext
        }));
        assert!(config.gesture_bindings.iter().any(|binding| {
            binding.fingers == 4
                && binding.direction == SwipeDirection::Up
                && binding.action == CompositorAction::Spawn { command: "foo".to_string() }
        }));
    }

    #[test]
    fn rejects_pinch_and_hold_gesture_bindings() {
        let xkb = Xkb::new();
        for key in ["pinch:3:in", "hold:3:left"] {
            let input = format!("gestures {{\n    \"{key}\" {{ quit; }}\n}}\n");
            let error = RuntimeConfig::parse_for_test(&input, &xkb).unwrap_err();
            assert!(format!("{error:#}").contains("only swipe gestures can be bound"), "{key}");
        }
    }

    #[test]
    fn rejects_bad_gesture_binding_keys() {
        let xkb = Xkb::new();
        let cases = [
            ("swipe:2:left", "finger count must be 3, 4 or 5"),
            ("swipe:6:left", "finger count must be 3, 4 or 5"),
            ("swipe:x:left", "finger count must be 3, 4 or 5"),
            ("swipe:3:diagonal", "direction must be left, right, up or down"),
            ("swipe:3", "must look like swipe:<fingers>:<direction>"),
            ("swipe:3:left:extra", "must look like swipe:<fingers>:<direction>"),
        ];
        for (key, message) in cases {
            let input = format!("gestures {{\n    \"{key}\" {{ quit; }}\n}}\n");
            let error = RuntimeConfig::parse_for_test(&input, &xkb).unwrap_err();
            assert!(format!("{error:#}").contains(message), "{key}: {error:#}");
        }
    }

    #[test]
    fn rejects_duplicate_gesture_bindings() {
        let xkb = Xkb::new();
        let error = RuntimeConfig::parse_for_test(
            r#"
            gestures {
                "swipe:3:left" { quit; }
                "swipe:3:LEFT" { close; }
            }
            "#,
            &xkb,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("duplicate gesture binding"));
    }

    #[test]
    fn example_config_ships_three_finger_workspace_swipes() {
        let xkb = Xkb::new();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config.kdl.example");
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let gestures: Vec<_> = config
            .gesture_bindings
            .iter()
            .map(|binding| (binding.description.as_str(), binding.action.clone()))
            .collect();
        assert_eq!(
            gestures,
            vec![
                ("swipe:3:left", CompositorAction::WorkspaceNext),
                ("swipe:3:right", CompositorAction::WorkspacePrevious),
            ]
        );
    }

    #[test]
    fn seat_rules_parse_and_match_in_file_order() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            seat "seat1" {
                device sysname="event7"
            }

            seat "seat2" {
                device name="Kbd"
            }
            "#,
            &xkb,
        )
        .unwrap();
        let info = |name: &str, sysname: &str| InputDeviceInfo {
            name: name.into(),
            sysname: sysname.into(),
            id_path: None,
        };
        assert_eq!(config.seat_name_for_device(&info("Kbd", "event7")), "seat1");
        assert_eq!(config.seat_name_for_device(&info("Kbd", "event9")), "seat2");
        assert_eq!(config.seat_name_for_device(&info("Mouse", "event3")), "seat0");
        assert_eq!(config.configured_seat_names(), vec!["seat1", "seat2"]);
    }

    #[test]
    fn a_rule_naming_several_fields_needs_all_of_them() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            seat "seat1" {
                device name="Kbd" sysname="event7"
            }
            "#,
            &xkb,
        )
        .unwrap();
        let info = |name: &str, sysname: &str| InputDeviceInfo {
            name: name.into(),
            sysname: sysname.into(),
            id_path: None,
        };
        assert_eq!(config.seat_name_for_device(&info("Kbd", "event7")), "seat1");
        assert_eq!(config.seat_name_for_device(&info("Kbd", "event9")), "seat0");
        assert_eq!(config.seat_name_for_device(&info("Mouse", "event7")), "seat0");
    }

    #[test]
    fn id_path_rule_needs_an_id_path() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            seat "seat1" {
                device id-path="x"
            }
            "#,
            &xkb,
        )
        .unwrap();
        let without =
            InputDeviceInfo { name: "Kbd".into(), sysname: "event7".into(), id_path: None };
        let with = InputDeviceInfo { id_path: Some("x".into()), ..without.clone() };
        assert_eq!(config.seat_name_for_device(&without), "seat0");
        assert_eq!(config.seat_name_for_device(&with), "seat1");
    }

    #[test]
    fn seat_rules_reject_bad_names_empty_rules_and_duplicates() {
        let xkb = Xkb::new();
        for (source, message) in [
            ("seat \"a b\" {}\n", "invalid seat name"),
            ("seat \"seat1\" {\n    device\n}\n", "names no name, sysname or id_path"),
            ("seat \"seat1\"\nseat \"seat1\"\n", "duplicate [[seat]] `seat1`"),
        ] {
            let error = RuntimeConfig::parse_for_test(source, &xkb).unwrap_err();
            assert!(format!("{error:#}").contains(message), "{source}: {error:#}");
        }
    }

    #[test]
    fn gesture_binding_lookups() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            gestures {
                "swipe:3:left" { workspace-next; }
                "swipe:3:right" { workspace-previous; }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert!(config.swipe_fingers_bound(3));
        assert!(!config.swipe_fingers_bound(4));
        assert_eq!(
            config.binding_for_swipe(3, SwipeDirection::Right),
            Some(CompositorAction::WorkspacePrevious)
        );
        assert_eq!(config.binding_for_swipe(3, SwipeDirection::Up), None);
    }

    #[test]
    fn renderer_defaults_to_auto_and_accepts_all_selections() {
        assert_eq!(RuntimeConfig::default().general.renderer, RendererSelection::Auto);
        let xkb = Xkb::new();
        let omitted =
            RuntimeConfig::parse_for_test("general {\n    cursor-size 24\n}\n", &xkb).unwrap();
        assert_eq!(omitted.general.renderer, RendererSelection::Auto);

        let opengl =
            RuntimeConfig::parse_for_test("general {\n    renderer \"opengl\"\n}\n", &xkb).unwrap();
        assert_eq!(opengl.general.renderer, RendererSelection::OpenGl);

        let auto =
            RuntimeConfig::parse_for_test("general {\n    renderer \"AuTo\"\n}\n", &xkb).unwrap();
        assert_eq!(auto.general.renderer, RendererSelection::Auto);

        let vulkan =
            RuntimeConfig::parse_for_test("general {\n    renderer \"vulkan\"\n}\n", &xkb).unwrap();
        assert_eq!(vulkan.general.renderer, RendererSelection::Vulkan);

        let amdgpu =
            RuntimeConfig::parse_for_test("general {\n    renderer \"amdgpu\"\n}\n", &xkb).unwrap();
        assert_eq!(amdgpu.general.renderer, RendererSelection::AmdGpu);

        let amdgpu_mixed =
            RuntimeConfig::parse_for_test("general {\n    renderer \"AmDgPu\"\n}\n", &xkb).unwrap();
        assert_eq!(amdgpu_mixed.general.renderer, RendererSelection::AmdGpu);

        let error = RuntimeConfig::parse_for_test("general {\n    renderer \"metal\"\n}\n", &xkb)
            .unwrap_err();
        assert!(error.to_string().contains("general.renderer"));
    }

    #[test]
    fn reload_keeps_running_renderer_and_applies_other_settings() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                renderer "opengl"
                outer-gap 4
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            r#"
            general {
                renderer "vulkan"
                outer-gap 16
            }
            "#,
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert_eq!(state.config.general.renderer, RendererSelection::OpenGl);
        assert_eq!(state.config.general.outer_gap, 16);
    }

    #[test]
    fn reload_ignores_a_renderer_only_change() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    renderer \"auto\"\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "general {\n    renderer \"vulkan\"\n}\n").unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(!changed);
        assert_eq!(state.config.general.renderer, RendererSelection::Auto);
    }

    #[test]
    fn import_environment_defaults_to_true_and_parses_false() {
        let xkb = Xkb::new();
        assert!(RuntimeConfig::default().general.import_environment);
        assert!(
            RuntimeConfig::parse_for_test("", &xkb)
                .unwrap()
                .general
                .import_environment
        );
        assert!(
            RuntimeConfig::parse_for_test("general {\n    import-environment #true\n}\n", &xkb)
                .unwrap()
                .general
                .import_environment
        );
        let disabled =
            RuntimeConfig::parse_for_test("general {\n    import-environment #false\n}\n", &xkb)
                .unwrap();
        assert!(!disabled.general.import_environment);

        let error =
            RuntimeConfig::parse_for_test("general {\n    import-environment \"yes\"\n}\n", &xkb)
                .unwrap_err();
        assert!(error.to_string().contains("import-environment"), "{error:#}");
    }

    #[test]
    fn exec_once_defaults_to_empty_and_parses_commands() {
        let xkb = Xkb::new();
        assert!(RuntimeConfig::default().general.exec_once.is_empty());
        assert!(RuntimeConfig::parse_for_test("", &xkb)
            .unwrap()
            .general
            .exec_once
            .is_empty());
        let parsed = RuntimeConfig::parse_for_test(
            "general {\n    exec-once \"quickshell\" \"wl-paste --watch cliphist store\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(
            parsed.general.exec_once,
            vec!["quickshell".to_string(), "wl-paste --watch cliphist store".to_string()]
        );

        let err = RuntimeConfig::parse_for_test("general {\n    exec-once \"  \"\n}\n", &xkb)
            .unwrap_err();
        assert!(err.to_string().contains("general.exec_once"), "{err:#}");
    }

    fn spawn_request_shell_command(request: &SpawnRequest) -> Option<&str> {
        if request.program == "sh" {
            let [flag, cmd] = request.args.as_slice() else {
                return None;
            };
            return (flag == "-lc").then_some(cmd.as_str());
        }
        if request.program == "systemd-run" {
            let [user, scope, quiet, slice, unit, collect, dash_dash, sh, flag, cmd] =
                request.args.as_slice()
            else {
                return None;
            };
            let valid = user == "--user"
                && scope == "--scope"
                && quiet == "--quiet"
                && slice == "--slice=app.slice"
                && unit.starts_with("--unit=app-tema-")
                && unit.ends_with(".scope")
                && collect == "--collect"
                && dash_dash == "--"
                && sh == "sh"
                && flag == "-lc";
            return valid.then_some(cmd.as_str());
        }
        None
    }

    #[test]
    fn escape_spawn_scope_component_sanitizes_paths_and_symbols() {
        assert_eq!(escape_spawn_scope_component("/usr/bin/alacritty --flag"), "alacritty");
        assert_eq!(
            escape_spawn_scope_component("org.mozilla.firefox --new-window"),
            "org_mozilla_firefox"
        );
        assert_eq!(escape_spawn_scope_component("   "), "cmd");
        assert_eq!(escape_spawn_scope_component("---"), "cmd");
        let long = format!("{} --flag", "a".repeat(60));
        let escaped = escape_spawn_scope_component(&long);
        assert_eq!(escaped.len(), 48);
        assert!(!escaped.ends_with(['_', '-']));
    }

    #[test]
    fn build_shell_spawn_argv_wraps_with_systemd_run_when_enabled() {
        let (program, args) = build_shell_spawn_argv("alacritty -e fish".to_string(), true);
        assert_eq!(program, "systemd-run");
        assert_eq!(args.len(), 10);
        assert_eq!(&args[..4], ["--user", "--scope", "--quiet", "--slice=app.slice"]);
        assert!(
            args[4].starts_with("--unit=app-tema-alacritty-") && args[4].ends_with(".scope"),
            "unexpected unit flag: {}",
            args[4]
        );
        assert_eq!(&args[5..], ["--collect", "--", "sh", "-lc", "alacritty -e fish"]);
    }

    #[test]
    fn build_shell_spawn_argv_uses_direct_sh_when_disabled() {
        let (program, args) = build_shell_spawn_argv("alacritty -e fish".to_string(), false);
        assert_eq!(program, "sh");
        assert_eq!(args, ["-lc", "alacritty -e fish"]);
    }

    #[test]
    fn dispatch_exec_once_queues_shell_commands_in_order() {
        let commands = vec!["quickshell".to_string(), "mako".to_string()];
        let mut dispatcher = Dispatcher::default();
        dispatch_exec_once(&commands, &mut dispatcher);

        assert_eq!(dispatcher.test_count_queued_action::<ProcessManagerAction>(|_| true), 2);
        for expected in &commands {
            assert!(dispatcher.test_has_queued_action::<ProcessManagerAction>(|action| {
                let ProcessManagerAction::Spawn(request) = action else {
                    return false;
                };
                spawn_request_shell_command(request) == Some(expected.as_str())
                    && request.env.is_empty()
                    && request.fds.is_empty()
                    && request.notify.is_some()
            }));
        }
    }

    #[test]
    fn reload_applies_a_changed_import_environment() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    import-environment #true\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "general {\n    import-environment #false\n}\n").unwrap();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(!state.config.general.import_environment);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::process::ProcessManagerAction>(|action| {
                matches!(action, crate::process::ProcessManagerAction::SetExportEnabled(false))
            }),
            1
        );
    }

    #[test]
    fn reload_enables_import_environment() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    import-environment #false\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "general {\n    import-environment #true\n}\n").unwrap();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(state.config.general.import_environment);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::process::ProcessManagerAction>(|action| {
                matches!(action, crate::process::ProcessManagerAction::SetExportEnabled(true))
            }),
            1
        );
    }

    #[test]
    fn reload_leaves_an_unchanged_import_environment_alone() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    import-environment #true\n    outer-gap 4\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "general {\n    import-environment #true\n    outer-gap 16\n}\n").unwrap();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(state.config.general.import_environment);
        assert_eq!(state.config.general.outer_gap, 16);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::process::ProcessManagerAction>(|action| {
                matches!(action, crate::process::ProcessManagerAction::SetExportEnabled(_))
            }),
            0
        );
    }

    #[test]
    fn reload_dispatches_import_environment_before_xwayland_enabled() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            "general {\n    import-environment #true\n}\n\nxwayland {\n    enabled #true\n}\n",
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            "general {\n    import-environment #false\n}\n\nxwayland {\n    enabled #false\n}\n",
        )
        .unwrap();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        let import_at =
            dispatcher.test_queued_positions::<crate::process::ProcessManagerAction>(|action| {
                matches!(action, crate::process::ProcessManagerAction::SetExportEnabled(false))
            });
        let enabled_at =
            dispatcher.test_queued_positions::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::SetEnabled(false))
            });
        assert_eq!(import_at.len(), 1);
        assert_eq!(enabled_at.len(), 1);
        assert!(import_at[0] < enabled_at[0]);
    }

    #[test]
    fn xwayland_is_enabled_by_default_and_can_be_turned_off() {
        let xkb = Xkb::new();
        assert!(RuntimeConfig::default().xwayland.enabled);
        assert!(
            RuntimeConfig::parse_for_test("", &xkb)
                .unwrap()
                .xwayland
                .enabled
        );
        assert!(
            RuntimeConfig::parse_for_test("xwayland {\n    enabled #true\n}\n", &xkb)
                .unwrap()
                .xwayland
                .enabled
        );

        let disabled =
            RuntimeConfig::parse_for_test("xwayland {\n    enabled #false\n}\n", &xkb).unwrap();
        assert!(!disabled.xwayland.enabled);
    }

    #[test]
    fn xwayland_scaling_mode_defaults_to_default_and_parses_known_values() {
        let xkb = Xkb::new();
        assert_eq!(XwaylandScalingMode::default(), XwaylandScalingMode::Default);
        assert_eq!(RuntimeConfig::default().xwayland.scaling_mode, XwaylandScalingMode::Default,);
        assert_eq!(
            RuntimeConfig::parse_for_test("", &xkb)
                .unwrap()
                .xwayland
                .scaling_mode,
            XwaylandScalingMode::Default,
        );
        assert_eq!(
            RuntimeConfig::parse_for_test("xwayland {\n    scaling-mode \"default\"\n}\n", &xkb)
                .unwrap()
                .xwayland
                .scaling_mode,
            XwaylandScalingMode::Default,
        );
        assert_eq!(
            RuntimeConfig::parse_for_test("xwayland {\n    scaling-mode \"downscaled\"\n}\n", &xkb)
                .unwrap()
                .xwayland
                .scaling_mode,
            XwaylandScalingMode::Downscaled,
        );
        assert_eq!(
            RuntimeConfig::parse_for_test("xwayland {\n    scaling-mode \"Downscaled\"\n}\n", &xkb)
                .unwrap()
                .xwayland
                .scaling_mode,
            XwaylandScalingMode::Downscaled,
        );
        assert_eq!(XwaylandScalingMode::Downscaled.to_string(), "downscaled");
    }

    #[test]
    fn rejects_an_unknown_xwayland_scaling_mode() {
        let error = RuntimeConfig::parse_for_test(
            "xwayland {\n    scaling-mode \"blurry\"\n}\n",
            &Xkb::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("invalid xwayland.scaling_mode"), "{error:#}");
    }

    #[test]
    fn rejects_unknown_xwayland_keys() {
        let error =
            RuntimeConfig::parse_for_test("xwayland {\n    bogus 1\n}\n", &Xkb::new()).unwrap_err();
        assert!(error.to_string().contains("unknown node"), "{error:#}");
    }

    #[test]
    fn session_management_defaults_to_enabled_and_rejects_unknown_keys() {
        let xkb = Xkb::new();
        assert!(RuntimeConfig::default().session_management.enabled);
        assert!(
            RuntimeConfig::parse_for_test("", &xkb)
                .unwrap()
                .session_management
                .enabled
        );
        assert!(
            RuntimeConfig::parse_for_test("session-management {\n    enabled #true\n}\n", &xkb)
                .unwrap()
                .session_management
                .enabled
        );
        assert!(
            !RuntimeConfig::parse_for_test("session-management {\n    enabled #false\n}\n", &xkb)
                .unwrap()
                .session_management
                .enabled
        );
        let error = RuntimeConfig::parse_for_test("session-management {\n    bogus 1\n}\n", &xkb)
            .unwrap_err();
        assert!(error.to_string().contains("unknown node"), "{error:#}");
    }

    #[test]
    fn reload_toggles_the_session_manager_global() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "session-management {\n    enabled #true\n}\n").unwrap();
        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        state.session_store = Some(crate::session_store::SessionStore::load(
            temp_dir.to_path_buf().join("sessions.json"),
        ));
        let mut dispatcher = Dispatcher::default();
        crate::session::sync_session_manager_global(&mut state, &mut dispatcher);
        let name = state.session_manager_global.unwrap();

        fs::write(&path, "session-management {\n    enabled #false\n}\n").unwrap();
        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert!(state.session_manager_global.is_none());
        assert!(dispatcher.test_has_queued_action(
            |action: &crate::clients::ClientManagerAction| {
                matches!(
                    action,
                    crate::clients::ClientManagerAction::RegistryGlobalRemoved { name: removed }
                        if *removed == name.as_u32()
                )
            }
        ));

        fs::write(&path, "session-management {\n    enabled #true\n}\n").unwrap();
        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        let added = state.session_manager_global.unwrap();
        assert!(dispatcher.test_has_queued_action(
            |action: &crate::clients::ClientManagerAction| {
                matches!(
                    action,
                    crate::clients::ClientManagerAction::RegistryGlobalAdded {
                        name: queued,
                        interface,
                        version: 1,
                    } if *queued == added.as_u32()
                        && interface == "xdg_session_manager_v1"
                )
            }
        ));
    }

    #[test]
    fn reload_applies_a_changed_xwayland_enabled() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                outer-gap 4
            }

            xwayland {
                enabled #true
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            r#"
            general {
                outer-gap 16
            }

            xwayland {
                enabled #false
            }
            "#,
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(!state.config.xwayland.enabled);
        assert_eq!(state.config.general.outer_gap, 16);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::SetEnabled(false))
            }),
            1
        );
    }

    #[test]
    fn reload_applies_a_changed_scaling_mode_and_enabled() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "xwayland {\n    enabled #false\n    scaling-mode \"default\"\n}\n")
            .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "xwayland {\n    enabled #true\n    scaling-mode \"downscaled\"\n}\n")
            .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert_eq!(state.config.xwayland.scaling_mode, XwaylandScalingMode::Downscaled);
        assert!(state.config.xwayland.enabled);
        let enabled_at =
            dispatcher.test_queued_positions::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::SetEnabled(true))
            });
        let scale_at = dispatcher.test_queued_positions::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::XwaylandWireScaleChanged)
        });
        assert_eq!(enabled_at.len(), 1);
        assert_eq!(scale_at.len(), 1);
        assert!(enabled_at[0] < scale_at[0]);
    }

    #[test]
    fn reload_to_downscaled_on_a_2x_output_queues_set_wire_scale_first() {
        use {
            crate::{
                clients::{ClientId, ClientManager, ClientManagerAction, ClientOrigin},
                runner::Model,
                state::FractionalScale,
                test_support::test_output_drm0_wh,
                wire_scale::WireScale,
            },
            std::os::unix::net::UnixStream,
        };

        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "xwayland {\n    scaling-mode \"default\"\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        state.insert_output(test_output_drm0_wh(800, 600));

        let socket_dir = crate::test_support::Temp::new_dir().unwrap();
        let mut manager =
            ClientManager::bind(&socket_dir.to_path_buf().join("wayland-test")).unwrap();
        let mut dispatcher = Dispatcher::default();
        let (socket, _peer) = UnixStream::pair().unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::AdoptClient {
                    fd: socket.into(),
                    origin: ClientOrigin { xwayland: true, pid: None },
                    adopted: crate::runner::Redispatcher::None,
                    closed: crate::runner::Redispatcher::None,
                },
                &mut dispatcher,
            )
            .unwrap();
        let _ = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();

        fs::write(
            &path,
            "output \"test-output\" {\n    scale 2\n}\n\nxwayland {\n    scaling-mode \"downscaled\"\n}\n",
        )
        .unwrap();
        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert_eq!(state.outputs.iter().next().unwrap().1.scale, FractionalScale::TWO);

        let manager_actions = dispatcher.test_take_queued_actions::<ClientManagerAction>();
        assert!(manager_actions
            .iter()
            .any(|action| matches!(action, ClientManagerAction::XwaylandWireScaleChanged)));
        for action in manager_actions {
            manager
                .process(&mut state, action, &mut dispatcher)
                .unwrap();
        }

        assert_eq!(state.xwayland_wire_scale, WireScale::new(2));
        let mut marks = Vec::new();
        dispatcher.test_matching_actions_for::<crate::clients::ClientAction, ClientId>(
            ClientId::from_raw(0),
            |action| {
                marks.push(match action {
                    crate::clients::ClientAction::SetWireScale { scale } => scale.get(),
                    crate::clients::ClientAction::OutputStateChanged { .. } => 0,
                    _ => 99,
                });
            },
        );
        let scale_at = marks
            .iter()
            .position(|mark| *mark == 2)
            .expect("set wire scale");
        if let Some(output_at) = marks.iter().position(|mark| *mark == 0) {
            assert!(scale_at < output_at);
        }
    }

    #[test]
    fn reload_applies_an_xwayland_only_change() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "xwayland {\n    enabled #false\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "xwayland {\n    enabled #true\n}\n").unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(state.config.xwayland.enabled);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::SetEnabled(true))
            }),
            1
        );
    }

    #[test]
    fn reload_leaves_an_unchanged_xwayland_enabled_alone() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                outer-gap 4
            }

            xwayland {
                enabled #true
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            r#"
            general {
                outer-gap 16
            }

            xwayland {
                enabled #true
            }
            "#,
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(state.config.xwayland.enabled);
        assert_eq!(state.config.general.outer_gap, 16);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::SetEnabled(_))
            }),
            0
        );
    }

    #[test]
    fn reload_keeps_last_good_config_when_new_file_is_invalid() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                cursor-theme "Adwaita"
            }

            binds {
                "Super+Return" { reload-config; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config.clone());
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "binds {\n").unwrap();

        let error = reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding)
            .unwrap_err();
        assert!(error.to_string().contains("failed to parse"));
        assert_eq!(state.config, config);
    }

    #[test]
    fn setting_the_config_scale_clears_the_override() {
        use crate::{
            output_management::{commit_layout, HeadTarget},
            state::{BackendOutputRef, DrmId, FractionalScale},
            test_support::test_output,
        };
        let xkb = Xkb::new();
        let mut state = state_for_tests_with_config(
            RuntimeConfig::parse_for_test("output \"DP-1\" {\n    scale 1.0\n}\n", &xkb).unwrap(),
        );
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        state.outputs[output_id].management.scale_override = Some(FractionalScale::TWO);
        state.outputs[output_id].scale = FractionalScale::TWO;
        let target = HeadTarget {
            output_id,
            enabled: true,
            mode: state.outputs[output_id].current_mode.clone(),
            x: 0,
            y: 0,
            scale: FractionalScale::ONE,
            scale_override: Some(FractionalScale::ONE),
            adaptive_sync: None,
        };
        commit_layout(&mut state, &[target]);
        assert_eq!(state.outputs[output_id].management.scale_override, None);
        assert_eq!(state.outputs[output_id].scale, FractionalScale::ONE);
    }

    #[test]
    fn reload_drops_the_scale_override_only_for_a_changed_section() {
        use crate::{
            state::{BackendOutputRef, DrmId, FractionalScale},
            test_support::test_output,
        };
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            "output \"DP-1\" {\n    scale 1.0\n}\noutput \"HDMI-A-1\" {\n    scale 1.0\n}\n",
        )
        .unwrap();
        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let dp = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let hdmi = state.insert_output(test_output(backend, 2, 1920, 0, 2560, 1440, "HDMI-A-1"));
        for output_id in [dp, hdmi] {
            state.outputs[output_id].management.scale_override = Some(FractionalScale::TWO);
            state.outputs[output_id].scale = FractionalScale::TWO;
        }
        fs::write(
            &path,
            "output \"DP-1\" {\n    scale 1.5\n}\noutput \"HDMI-A-1\" {\n    scale 1.0\n}\n",
        )
        .unwrap();
        let mut dispatcher = Dispatcher::default();

        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert_eq!(state.outputs[dp].management.scale_override, None);
        assert_eq!(state.outputs[dp].scale, FractionalScale::ONE_POINT_FIVE);
        assert_eq!(state.outputs[hdmi].management.scale_override, Some(FractionalScale::TWO));
        assert_eq!(state.outputs[hdmi].scale, FractionalScale::TWO);
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputHeadsChanged)
        }));
    }

    #[test]
    fn tearing_defaults_on_and_a_per_output_value_wins() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert!(defaults.general.allow_tearing);
        assert!(defaults.output_allows_tearing("DP-1"));
        assert_eq!(defaults.output_color("DP-1"), OutputColorConfig::DEFAULT);

        let config = RuntimeConfig::parse_for_test(
            r#"
            general {
                allow-tearing #false
            }

            output "DP-1" {
                tearing #true
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert!(!config.general.allow_tearing);
        assert!(config.output_allows_tearing("DP-1"));
        assert!(!config.output_allows_tearing("eDP-1"));
        assert!(!config.output_allows_tearing("dp-1"));
    }

    #[test]
    fn output_color_defaults_and_a_per_connector_value_wins() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.output_color("DP-1"), OutputColorConfig::DEFAULT);
        assert_eq!(defaults.output_color("DP-1").tf, OutputColorTransfer::Gamma22);
        assert_eq!(defaults.output_color("DP-1").primaries, OutputColorPrimaries::Srgb);
        assert_eq!(defaults.output_color("DP-1").sdr_white, 80.0);
        assert_eq!(defaults.output_color("DP-1").bitdepth, 8);
        assert!(!ten_bit_scanout(&defaults.output_color("DP-1"), false));
        assert!(ten_bit_scanout(&defaults.output_color("DP-1"), true));

        let config = RuntimeConfig::parse_for_test(
            r#"
            output "DP-1" {
                color {
                    tf "srgb"
                    primaries "edid"
                    sdr-white 100
                }
            }
            output "DP-2" {
                color {
                    tf "gamma22"
                }
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(
            config.output_color("DP-1"),
            OutputColorConfig {
                tf: OutputColorTransfer::Srgb,
                primaries: OutputColorPrimaries::Edid,
                mode: OutputColorMode::Sdr,
                sdr_white: 100.0,
                sdr_white_explicit: true,
                bitdepth: 8,
                min_luminance: None,
                max_luminance: None,
                max_fall: None,
            }
        );
        assert_eq!(
            config.output_color("DP-2"),
            OutputColorConfig {
                tf: OutputColorTransfer::Gamma22,
                primaries: OutputColorPrimaries::Srgb,
                mode: OutputColorMode::Sdr,
                sdr_white: 80.0,
                sdr_white_explicit: false,
                bitdepth: 8,
                min_luminance: None,
                max_luminance: None,
                max_fall: None,
            }
        );
        assert_eq!(config.output_color("dp-1"), OutputColorConfig::DEFAULT);
        assert_eq!(config.output_color("eDP-1"), OutputColorConfig::DEFAULT);

        let ten_bit = RuntimeConfig::parse_for_test(
            r#"
            output "DP-1" {
                color {
                    bitdepth 10
                }
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(ten_bit.output_color("DP-1").bitdepth, 10);
        assert_eq!(ten_bit.output_color("DP-1").tf, OutputColorTransfer::Gamma22);
        assert!(ten_bit_scanout(&ten_bit.output_color("DP-1"), false));
        assert!(!ten_bit_scanout(&ten_bit.output_color("DP-2"), false));

        let hdr = RuntimeConfig::parse_for_test(
            r#"
            output "DP-1" {
                color {
                    mode "hdr"
                }
            }
            output "DP-2" {
                color {
                    mode "hdr"
                    sdr-white 120
                    min-luminance 0.01
                    max-luminance 600
                    max-fall 200
                }
            }
            "#,
            &xkb,
        )
        .unwrap();
        let requested = hdr.output_color("DP-1");
        assert_eq!(requested.mode, OutputColorMode::Hdr);
        assert_eq!(requested.sdr_white, 203.0);
        assert!(!requested.sdr_white_explicit);
        assert_eq!(requested.reference_white(false), 80.0);
        assert_eq!(requested.reference_white(true), 203.0);
        let overridden = hdr.output_color("DP-2");
        assert!(overridden.sdr_white_explicit);
        assert_eq!(overridden.sdr_white, 120.0);
        assert_eq!(overridden.min_luminance, Some(0.01));
        assert_eq!(overridden.max_luminance, Some(600.0));
        assert_eq!(overridden.max_fall, Some(200.0));

        let xkb = Xkb::new();
        for source in [
            r#"output "DP-1" { color { tf "pq"; }; }"#,
            r#"output "DP-1" { color { primaries "bt2020"; }; }"#,
            r#"output "DP-1" { color { sdr-white 0.2; }; }"#,
            r#"output "DP-1" { color { hdr #true; }; }"#,
            r#"output "DP-1" { color { mode "pq"; }; }"#,
            r#"output "DP-1" { color { bitdepth 12; }; }"#,
            r#"output "DP-1" { color { mode "hdr"; max-luminance 10; max-fall 20; }; }"#,
        ] {
            assert!(RuntimeConfig::parse_for_test(source, &xkb).is_err(), "{source}");
        }
    }

    #[test]
    fn color_management_defaults_to_enabled_and_rejects_an_unknown_key() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert!(defaults.color_management.enabled);

        let disabled =
            RuntimeConfig::parse_for_test("color-management {\n    enabled #false\n}\n", &xkb)
                .unwrap();
        assert!(!disabled.color_management.enabled);

        let error = RuntimeConfig::parse_for_test("color-management {\n    icc #true\n}\n", &xkb)
            .unwrap_err();
        assert!(error.to_string().contains("icc"), "{error}");
    }

    #[test]
    fn reload_keeps_the_running_color_management_switch() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            "color-management {\n    enabled #true\n}\ngeneral {\n    outer-gap 4\n}\n",
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            "color-management {\n    enabled #false\n}\ngeneral {\n    outer-gap 4\n}\n",
        )
        .unwrap();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert!(!changed);
        assert!(state.config.color_management.enabled);

        fs::write(
            &path,
            "color-management {\n    enabled #false\n}\ngeneral {\n    outer-gap 12\n}\n",
        )
        .unwrap();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert!(changed);
        assert!(state.config.color_management.enabled);
        assert_eq!(state.config.general.outer_gap, 12);
    }

    #[test]
    fn reload_keeps_last_good_config_when_tearing_value_has_the_wrong_type() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                allow-tearing #false
            }

            output "DP-1" {
                tearing #true
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config.clone());
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "output \"DP-1\" {\n    tearing \"yes\"\n}\n").unwrap();

        let error = reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding)
            .unwrap_err();
        assert!(error.to_string().contains("failed to parse"));
        assert_eq!(state.config, config);
        assert!(state.config.output_allows_tearing("DP-1"));
    }

    #[test]
    fn reload_requests_a_frame_when_tearing_changes() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    allow-tearing #true\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            "general {\n    allow-tearing #true\n}\n\noutput \"DP-1\" {\n    tearing #false\n}\n",
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(!state.config.output_allows_tearing("DP-1"));
        assert!(output_frame_requested(&dispatcher, output_id));
    }

    #[test]
    fn send_content_type_defaults_on_and_parses_off() {
        let xkb = Xkb::new();
        assert!(
            RuntimeConfig::parse_for_test("", &xkb)
                .unwrap()
                .general
                .send_content_type
        );
        assert!(
            !RuntimeConfig::parse_for_test("general {\n    send-content-type #false\n}\n", &xkb)
                .unwrap()
                .general
                .send_content_type
        );
    }

    #[test]
    fn reload_requests_a_frame_when_send_content_type_changes() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    send-content-type #true\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "general {\n    send-content-type #false\n}\n").unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(!state.config.general.send_content_type);
        assert!(output_frame_requested(&dispatcher, output_id));
    }

    #[test]
    fn fullscreen_hides_top_layer_defaults_to_true_and_parses_false() {
        let xkb = Xkb::new();
        assert!(
            RuntimeConfig::parse_for_test("", &xkb)
                .unwrap()
                .general
                .fullscreen_hides_top_layer
        );
        assert!(
            !RuntimeConfig::parse_for_test(
                "general {\n    fullscreen-hides-top-layer #false\n}\n",
                &xkb,
            )
            .unwrap()
            .general
            .fullscreen_hides_top_layer
        );
        assert!(
            RuntimeConfig::parse_for_test(
                "general {\n    fullscreen-hides-top-layer #true\n}\n",
                &xkb,
            )
            .unwrap()
            .general
            .fullscreen_hides_top_layer
        );

        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    fullscreen-hides-top-layer #true\n}\n").unwrap();

        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "general {\n    fullscreen-hides-top-layer #false\n}\n").unwrap();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(!state.config.general.fullscreen_hides_top_layer);
        assert!(output_frame_requested(&dispatcher, output_id));
    }

    #[test]
    fn anr_timeout_ms_defaults_to_5000_and_parses_override() {
        let xkb = Xkb::new();
        assert_eq!(
            RuntimeConfig::parse_for_test("", &xkb)
                .unwrap()
                .general
                .anr_timeout_ms,
            5000
        );
        assert_eq!(
            RuntimeConfig::parse_for_test("general {\n    anr-timeout-ms 0\n}\n", &xkb)
                .unwrap()
                .general
                .anr_timeout_ms,
            0
        );
        assert_eq!(
            RuntimeConfig::parse_for_test("general {\n    anr-timeout-ms 2500\n}\n", &xkb)
                .unwrap()
                .general
                .anr_timeout_ms,
            2500
        );
    }

    #[test]
    fn vrr_defaults_auto_and_a_per_output_value_wins() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.general.vrr, VrrMode::Auto);
        assert_eq!(defaults.output_vrr("DP-1"), VrrMode::Auto);

        let config = RuntimeConfig::parse_for_test(
            "general {\n    vrr \"on\"\n}\n\noutput \"DP-1\" {\n    vrr \"OFF\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(config.general.vrr, VrrMode::On);
        assert_eq!(config.output_vrr("DP-1"), VrrMode::Off);
        assert_eq!(config.output_vrr("eDP-1"), VrrMode::On);
        assert_eq!(config.output_vrr("dp-1"), VrrMode::On);
    }

    #[test]
    fn an_unknown_vrr_value_is_an_error() {
        let xkb = Xkb::new();
        let error = RuntimeConfig::parse_for_test("general {\n    vrr \"maybe\"\n}\n", &xkb)
            .err()
            .expect("unknown general.vrr");
        assert!(format!("{error:#}").contains("invalid general.vrr `maybe`"));

        let error = RuntimeConfig::parse_for_test("output \"DP-1\" {\n    vrr \"fast\"\n}\n", &xkb)
            .err()
            .expect("unknown output.vrr");
        assert!(format!("{error:#}").contains("`DP-1`"));
    }

    #[test]
    fn reload_requests_a_frame_when_vrr_changes() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    vrr \"on\"\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            "general {\n    vrr \"on\"\n}\n\noutput \"DP-1\" {\n    vrr \"auto\"\n}\n",
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert_eq!(state.config.output_vrr("DP-1"), VrrMode::Auto);
        assert!(output_frame_requested(&dispatcher, output_id));
    }

    #[test]
    fn reload_requests_a_frame_when_general_vrr_changes_alone() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    vrr \"on\"\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let mut dispatcher = Dispatcher::default();

        fs::write(&path, "general {\n    vrr \"auto\"\n}\n").unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert_eq!(state.config.general.vrr, VrrMode::Auto);
        assert!(output_frame_requested(&dispatcher, output_id));
    }

    #[test]
    fn reload_with_unchanged_vrr_requests_no_frame() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    vrr \"auto\"\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        apply_general_settings(&mut state, &mut Dispatcher::default());
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let mut dispatcher = Dispatcher::default();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(!changed);
        assert!(!output_frame_requested(&dispatcher, output_id));
    }

    #[test]
    fn drr_defaults_battery_and_per_output_override_wins() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.general.drr, DrrMode::Battery);
        assert_eq!(defaults.general.drr_idle_ms, 3000);
        assert_eq!(defaults.output_drr("eDP-1"), DrrMode::Battery);
        assert_eq!(defaults.output_drr_entry("eDP-1"), None);

        let config = RuntimeConfig::parse_for_test(
            "general {\n    drr \"auto\"\n    drr-idle-ms 1500\n}\n\noutput \"eDP-1\" {\n    drr \"OFF\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(config.general.drr, DrrMode::Auto);
        assert_eq!(config.general.drr_idle_ms, 1500);
        assert_eq!(config.output_drr("eDP-1"), DrrMode::Off);
        assert_eq!(config.output_drr_entry("eDP-1"), Some(DrrMode::Off));
        assert_eq!(config.output_drr("DP-1"), DrrMode::Auto);
        assert_eq!(config.output_drr_entry("DP-1"), None);
    }

    #[test]
    fn drr_rejects_invalid_mode_and_idle_ms_below_250() {
        let xkb = Xkb::new();
        let error = RuntimeConfig::parse_for_test("general {\n    drr \"fast\"\n}\n", &xkb)
            .err()
            .expect("unknown general.drr");
        assert!(format!("{error:#}").contains("invalid general.drr `fast`"));

        let error = RuntimeConfig::parse_for_test("output \"eDP-1\" {\n    drr \"on\"\n}\n", &xkb)
            .err()
            .expect("unknown output.drr");
        assert!(format!("{error:#}").contains("`eDP-1`"));

        let error = RuntimeConfig::parse_for_test("general {\n    drr-idle-ms 249\n}\n", &xkb)
            .err()
            .expect("drr_idle_ms below 250");
        assert!(format!("{error:#}").contains("general.drr_idle_ms"));

        let min_ok = RuntimeConfig::parse_for_test("general {\n    drr-idle-ms 250\n}\n", &xkb)
            .expect("drr_idle_ms 250 should be valid");
        assert_eq!(min_ok.general.drr_idle_ms, 250);

        let parsed = crate::kdl_config::parse_config_file(
            "general {\n    drr \"bogus\"\n    drr-idle-ms 100\n}\noutput \"eDP-1\" {\n    drr \"invalid\"\n}\n",
        )
        .unwrap();
        let (permissive, errors) =
            RuntimeConfig::compile_permissive(PathBuf::from("test.kdl"), parsed, &xkb);
        assert_eq!(errors.len(), 3);
        assert_eq!(permissive.general.drr, DrrMode::Battery);
        assert_eq!(permissive.general.drr_idle_ms, 3000);
        assert_eq!(permissive.output_drr_entry("eDP-1"), None);
    }

    #[test]
    fn drr_reload_requests_frame_on_policy_change() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    drr \"battery\"\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "eDP-1"));
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            "general {\n    drr \"battery\"\n    drr-idle-ms 2000\n}\n\noutput \"eDP-1\" {\n    drr \"auto\"\n}\n",
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert_eq!(state.config.general.drr_idle_ms, 2000);
        assert_eq!(state.config.output_drr("eDP-1"), DrrMode::Auto);
        assert!(output_frame_requested(&dispatcher, output_id));
        assert!(dispatcher
            .test_has_queued_action_for::<crate::scheduler::OutputSchedulerAction, _>(
                crate::scheduler::output_scheduler_id(output_id),
                |action| matches!(
                    action,
                    crate::scheduler::OutputSchedulerAction::DrrPolicyChanged
                ),
            ));
    }

    #[test]
    fn supersample_defaults_and_parses_all_modes_and_filters() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.general.supersample_2x, SupersampleMode::Auto);
        assert_eq!(defaults.general.supersample_filter, SupersampleFilter::Catmull);
        assert_eq!(defaults.output_supersample_2x("DP-1"), SupersampleMode::Auto);
        assert_eq!(defaults.output_supersample_2x_entry("DP-1"), None);
        assert_eq!(SupersampleMode::Off.to_string(), "off");
        assert_eq!(SupersampleMode::Auto.to_string(), "auto");
        assert_eq!(SupersampleFilter::Catmull.to_string(), "catmull");
        assert_eq!(SupersampleFilter::Lanczos2.to_string(), "lanczos2");
        assert_eq!(SupersampleFilter::Mitchell.to_string(), "mitchell");

        let config = RuntimeConfig::parse_for_test(
            "general {\n    supersample-2x \" Auto \"\n    supersample-filter \"LANCZOS2\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(config.general.supersample_2x, SupersampleMode::Auto);
        assert_eq!(config.general.supersample_filter, SupersampleFilter::Lanczos2);

        let auto_mitchell = RuntimeConfig::parse_for_test(
            "general {\n    supersample-2x \"auto\"\n    supersample-filter \"mitchell\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(auto_mitchell.general.supersample_2x, SupersampleMode::Auto);
        assert_eq!(auto_mitchell.general.supersample_filter, SupersampleFilter::Mitchell);

        let off_catmull = RuntimeConfig::parse_for_test(
            "general {\n    supersample-2x \"off\"\n    supersample-filter \"catmull\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(off_catmull.general.supersample_2x, SupersampleMode::Off);
        assert_eq!(off_catmull.general.supersample_filter, SupersampleFilter::Catmull);
    }

    #[test]
    fn supersample_per_output_override_beats_general() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            "general {\n    supersample-2x \"auto\"\n}\n\noutput \"DP-1\" {\n    supersample-2x \"OFF\"\n}\n\noutput \"eDP-1\" {\n    supersample-2x \"auto\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(config.general.supersample_2x, SupersampleMode::Auto);
        assert_eq!(config.output_supersample_2x("DP-1"), SupersampleMode::Off);
        assert_eq!(config.output_supersample_2x_entry("DP-1"), Some(SupersampleMode::Off));
        assert_eq!(config.output_supersample_2x("eDP-1"), SupersampleMode::Auto);
        assert_eq!(config.output_supersample_2x_entry("eDP-1"), Some(SupersampleMode::Auto));
        assert_eq!(config.output_supersample_2x("HDMI-A-1"), SupersampleMode::Auto);
        assert_eq!(config.output_supersample_2x_entry("HDMI-A-1"), None);
        assert_eq!(config.output_supersample_2x("dp-1"), SupersampleMode::Auto);
    }

    #[test]
    fn supersample_rejects_invalid_mode_and_filter() {
        let xkb = Xkb::new();
        let error =
            RuntimeConfig::parse_for_test("general {\n    supersample-2x \"maybe\"\n}\n", &xkb)
                .err()
                .expect("unknown general.supersample_2x");
        assert!(format!("{error:#}").contains("invalid general.supersample_2x `maybe`"));

        let error = RuntimeConfig::parse_for_test(
            "output \"DP-1\" {\n    supersample-2x \"fast\"\n}\n",
            &xkb,
        )
        .err()
        .expect("unknown output.supersample_2x");
        assert!(format!("{error:#}").contains("`DP-1`"));

        let error = RuntimeConfig::parse_for_test(
            "general {\n    supersample-filter \"bicubic\"\n}\n",
            &xkb,
        )
        .err()
        .expect("unknown general.supersample_filter");
        assert!(format!("{error:#}").contains("invalid general.supersample_filter `bicubic`"));

        let (lenient, errors) = RuntimeConfig::compile_permissive(
            PathBuf::from("config.kdl"),
            crate::kdl_config::parse_config_file(
                "general {\n    supersample-2x \"bad\"\n    supersample-filter \"bad\"\n}\noutput \"DP-1\" {\n    supersample-2x \"bad\"\n}\n",
            )
            .unwrap(),
            &xkb,
        );
        assert_eq!(lenient.general.supersample_2x, SupersampleMode::Auto);
        assert_eq!(lenient.general.supersample_filter, SupersampleFilter::Catmull);
        assert_eq!(lenient.output_supersample_2x_entry("DP-1"), None);
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn supersample_reload_requests_frame_when_policy_changes() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    supersample-2x \"off\"\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 100, 100, "DP-1"));
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            "general {\n    supersample-2x \"off\"\n}\n\noutput \"DP-1\" {\n    supersample-2x \"auto\"\n}\n",
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert_eq!(state.config.output_supersample_2x("DP-1"), SupersampleMode::Auto);
        assert!(output_frame_requested(&dispatcher, output_id));
    }

    #[test]
    fn reload_dispatches_workspace_state_changed_when_config_changes() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                cursor-theme "Adwaita"
                outer-gap 4
            }

            binds {
                "Super+Return" { reload-config; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            r#"
            general {
                cursor-theme "Adwaita"
                outer-gap 16
            }

            binds {
                "Super+Return" { reload-config; }
            }
            "#,
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(state.pending_layout.workspace);
        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| matches!(
            action,
            ClientManagerAction::ReconcileLayout
        )));
    }

    #[test]
    fn reload_marks_all_workspaces_dirty_when_config_changes() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                cursor-theme "Adwaita"
                outer-gap 4
            }

            binds {
                "Super+Return" { reload-config; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let first_workspace = state.create_workspace(None, Some("first".to_string()));
        let second_workspace = state.create_workspace(None, Some("second".to_string()));
        state
            .workspaces
            .try_get_mut(first_workspace)
            .unwrap()
            .layout
            .dirty = false;
        state
            .workspaces
            .try_get_mut(second_workspace)
            .unwrap()
            .layout
            .dirty = false;
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            r#"
            general {
                cursor-theme "Adwaita"
                outer-gap 16
            }

            binds {
                "Super+Return" { reload-config; }
            }
            "#,
        )
        .unwrap();

        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();

        assert!(changed);
        assert!(
            state
                .workspaces
                .try_get(first_workspace)
                .unwrap()
                .layout
                .dirty
        );
        assert!(
            state
                .workspaces
                .try_get(second_workspace)
                .unwrap()
                .layout
                .dirty
        );
    }

    #[test]
    fn config_watcher_missing_file_installs_parent_watch_only() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("missing.kdl");
        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let watcher = ConfigWatcher::new(&config);
        assert_eq!(watcher.watch_slot_count(), 1);
    }

    #[test]
    fn config_watcher_stop_drops_watches_and_ignores_later_events() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("missing.kdl");
        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut watcher = ConfigWatcher::new(&config);
        let mut state = crate::test_support::state_for_tests();
        let mut dispatcher = Dispatcher::default();
        watcher
            .process(&mut state, ConfigWatcherAction::Start, &mut dispatcher)
            .unwrap();
        watcher
            .process(&mut state, ConfigWatcherAction::Stop, &mut dispatcher)
            .unwrap();
        assert_eq!(watcher.watch_slot_count(), 0);
        assert!(dispatcher.test_has_queued_action(|action: &IoUringAction| {
            matches!(action, IoUringAction::PollRemove { .. })
        }));
        watcher
            .process(&mut state, ConfigWatcherAction::Event, &mut dispatcher)
            .unwrap();
        assert_eq!(watcher.watch_slot_count(), 0);
    }

    #[test]
    fn config_watcher_regular_file_installs_parent_and_logical_watches() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                cursor-theme "Adwaita"
            }

            binds {
                "Super+Return" { reload-config; }
            }
            "#,
        )
        .unwrap();
        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let watcher = ConfigWatcher::new(&config);
        assert_eq!(watcher.watch_slot_count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn config_watcher_symlink_installs_parent_logical_and_resolved_watches() {
        use std::os::unix::fs::symlink;
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let real = temp_dir.to_path_buf().join("real.kdl");
        let logical = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &real,
            r#"
            general {
                cursor-theme "Adwaita"
            }

            binds {
                "Super+Return" { reload-config; }
            }
            "#,
        )
        .unwrap();
        symlink(&real, &logical).unwrap();
        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&logical, &xkb).unwrap();
        let watcher = ConfigWatcher::new(&config);
        assert_eq!(watcher.watch_slot_count(), 3);
    }

    #[test]
    fn reload_keeps_last_good_config_when_file_is_missing_or_empty() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                outer-gap 12
            }

            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        let mut dispatcher = Dispatcher::default();

        // Momentarily truncated/empty file must keep the last good config.
        fs::write(&path, "   \n").unwrap();
        assert!(
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::AutomaticWatch).is_err()
        );
        assert_eq!(state.config.general.outer_gap, 12);
        assert_eq!(state.config.bindings.len(), 1);

        // Unlinked/missing file must also keep the last good config.
        fs::remove_file(&path).unwrap();
        assert!(
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::AutomaticWatch).is_err()
        );
        assert!(
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).is_err()
        );
        assert_eq!(state.config.general.outer_gap, 12);
        assert_eq!(state.config.bindings.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn config_watcher_symlink_in_another_directory_watches_target_parent_across_unlink() {
        use std::os::unix::fs::symlink;
        let link_dir = crate::test_support::Temp::new_dir().unwrap();
        let target_dir = crate::test_support::Temp::new_dir().unwrap();
        let real = target_dir.to_path_buf().join("config.kdl.example");
        let logical = link_dir.to_path_buf().join("config.kdl");
        fs::write(
            &real,
            r#"
            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();
        symlink(&real, &logical).unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&logical, &xkb).unwrap();
        let mut watcher = ConfigWatcher::new(&config);
        // ParentDirectory + LogicalFile + TargetParentDirectory + ResolvedTarget
        assert_eq!(watcher.watch_slot_count(), 4);

        // Even while the symlink target is unlinked, TargetParentDirectory stays watched.
        fs::remove_file(&real).unwrap();
        watcher.sync_watches(&logical, &[]).unwrap();
        assert_eq!(watcher.watch_slot_count(), 3);
    }

    #[test]
    fn config_watcher_watches_included_file_and_reloads_on_save() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let base_path = temp_dir.to_path_buf().join("base.kdl");
        let root_path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &base_path,
            r#"
            general {
                outer-gap 8
            }
            "#,
        )
        .unwrap();
        fs::write(
            &root_path,
            r#"
            include "base.kdl"
            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&root_path, &xkb).unwrap();
        assert_eq!(config.general.outer_gap, 8);
        assert_eq!(config.included_paths(), &[base_path.clone()]);

        let mut watcher = ConfigWatcher::new(&config);
        let mut state = state_for_tests_with_config(config);
        let mut dispatcher = Dispatcher::default();
        watcher
            .process(&mut state, ConfigWatcherAction::Start, &mut dispatcher)
            .unwrap();

        fs::write(
            &base_path,
            r#"
            general {
                outer-gap 24
            }
            "#,
        )
        .unwrap();
        watcher
            .process(&mut state, ConfigWatcherAction::Event, &mut dispatcher)
            .unwrap();

        assert_eq!(state.config.general.outer_gap, 24);
    }

    #[test]
    fn config_watcher_resyncs_when_included_files_change_and_optional_subdir_appears() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let root_path = temp_dir.to_path_buf().join("config.kdl");
        let sub_dir = temp_dir.to_path_buf().join("sub");
        let extra_path = sub_dir.join("extra.kdl");

        fs::write(
            &root_path,
            r#"
            general {
                outer-gap 5
            }
            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&root_path, &xkb).unwrap();
        let mut watcher = ConfigWatcher::new(&config);
        let mut state = state_for_tests_with_config(config);
        let mut dispatcher = Dispatcher::default();
        watcher
            .process(&mut state, ConfigWatcherAction::Start, &mut dispatcher)
            .unwrap();

        // Adding an optional include in a not-yet-existing subdirectory must
        // reload and resync watches onto the existing parent directory for "sub".
        fs::write(
            &root_path,
            r#"
            general {
                outer-gap 5
            }
            include optional=#true "sub/extra.kdl"
            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();
        watcher
            .process(&mut state, ConfigWatcherAction::Event, &mut dispatcher)
            .unwrap();
        assert_eq!(state.config.included_paths(), &[extra_path.clone()]);
        assert_eq!(state.config.general.outer_gap, 5);

        // Creating `sub/` triggers a resync onto `sub/`, then creating `sub/extra.kdl`
        // triggers a reload applying its settings.
        fs::create_dir(&sub_dir).unwrap();
        watcher
            .process(&mut state, ConfigWatcherAction::Event, &mut dispatcher)
            .unwrap();
        assert_eq!(state.config.general.outer_gap, 5);

        fs::write(
            &extra_path,
            r#"
            general {
                outer-gap 32
            }
            "#,
        )
        .unwrap();
        watcher
            .process(&mut state, ConfigWatcherAction::Event, &mut dispatcher)
            .unwrap();
        assert_eq!(state.config.general.outer_gap, 32);

        // Manual reload that changes `included_paths` must dispatch `ConfigWatcherAction::Resync`,
        // and processing `Resync` updates the watcher's slots.
        let second_path = temp_dir.to_path_buf().join("second.kdl");
        fs::write(&second_path, "general { inner-gap 14; }\n").unwrap();
        fs::write(
            &root_path,
            r#"
            general {
                outer-gap 5
            }
            include optional=#true "sub/extra.kdl"
            include "second.kdl"
            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();
        let mut manual_dispatcher = Dispatcher::default();
        reload_from_disk(&mut state, &mut manual_dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert!(manual_dispatcher.test_has_queued_action(|action: &ConfigWatcherAction| {
            matches!(action, ConfigWatcherAction::Resync)
        }));
        watcher
            .process(&mut state, ConfigWatcherAction::Resync, &mut manual_dispatcher)
            .unwrap();
        assert_eq!(state.config.general.inner_gap, 14);
    }

    #[test]
    fn animation_tree_parses_through_runtime_config() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.animations.focus().duration_msec(), 303);
        assert_eq!(defaults.animations.opening().duration_msec(), 410);
        assert_eq!(defaults.animations.closing().duration_msec(), 149);
        assert_eq!(defaults.animations.workspace().duration_msec(), 194);
        assert!(defaults.animations.workspace().fades());

        let configured = RuntimeConfig::parse_for_test(
            r#"
            animations {
                windows-in enabled=#false
                windows-out enabled=#false
                workspaces enabled=#false style="slide"
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert!(configured.animations.opening().duration().is_zero());
        assert!(configured.animations.closing().duration().is_zero());
        assert!(configured.animations.workspace().duration().is_zero());
        assert!(!configured.animations.workspace().fades());
    }

    #[test]
    fn example_config_keeps_the_daily_bindings() {
        let xkb = Xkb::new();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config.kdl.example");
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut actions: Vec<_> = config
            .bindings
            .iter()
            .map(|binding| (binding.trigger.description.as_str(), binding.action.clone()))
            .collect();
        actions.sort_by_key(|(description, _)| *description);
        assert_eq!(
            actions,
            vec![
                ("Super+1", CompositorAction::WorkspaceIndex { index: 1 }),
                ("Super+2", CompositorAction::WorkspaceIndex { index: 2 }),
                ("Super+3", CompositorAction::WorkspaceIndex { index: 3 }),
                ("Super+4", CompositorAction::WorkspaceIndex { index: 4 }),
                ("Super+Escape", CompositorAction::Quit),
                ("Super+F", CompositorAction::ToggleFullscreen),
                ("Super+Left", CompositorAction::FocusPrevious),
                ("Super+Page_Down", CompositorAction::WorkspacePrevious),
                ("Super+Page_Up", CompositorAction::WorkspaceNext),
                ("Super+Q", CompositorAction::Close),
                ("Super+Return", CompositorAction::Spawn { command: "alacritty".to_string() }),
                ("Super+Right", CompositorAction::FocusNext),
                ("Super+Shift+1", CompositorAction::MoveToWorkspace { index: 1 }),
                ("Super+Shift+2", CompositorAction::MoveToWorkspace { index: 2 }),
                ("Super+Shift+3", CompositorAction::MoveToWorkspace { index: 3 }),
                ("Super+Shift+4", CompositorAction::MoveToWorkspace { index: 4 }),
                ("Super+Shift+C", CompositorAction::ReloadConfig),
                ("Super+Shift+Escape", CompositorAction::ToggleShortcutsInhibit),
                ("Super+Space", CompositorAction::ToggleFloating),
            ]
        );
        let mouse: Vec<_> = config
            .mouse_bindings
            .iter()
            .map(|binding| (binding.trigger.description.as_str(), binding.action))
            .collect();
        assert_eq!(
            mouse,
            vec![
                ("Ctrl+mouse:left", MouseBindingAction::MoveWindow),
                ("Ctrl+mouse:right", MouseBindingAction::ResizeWindow),
            ]
        );
        assert_eq!(config.tiling.drag, TilingDragConfig::default());
    }

    #[test]
    fn omitted_tiling_drag_uses_hyprland_defaults() {
        let xkb = Xkb::new();
        let config =
            RuntimeConfig::parse_for_test("general {\n    cursor-theme \"default\"\n}\n", &xkb)
                .unwrap();
        assert_eq!(config.tiling.drag, TilingDragConfig::default());
        assert_eq!(config.tiling.drag.threshold, 0);
        assert!(!config.tiling.drag.precise_mouse_move);
        assert_eq!(config.tiling.drag.split_ratio.get(), 1.0);
        assert_eq!(config.tiling.drag.preview_scale, PreviewScale::DEFAULT);
        assert_eq!(config.tiling.drag.preview_scale.get(), 0.85);
    }

    #[test]
    fn tiling_drag_settings_reload_and_out_of_range_values_clamp() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            tiling {
                drag {
                    threshold 12
                    precise-mouse-move #true
                    split-ratio 1.4
                    preview-scale 0.6
                }
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(config.tiling.drag.threshold, 12);
        assert!(config.tiling.drag.precise_mouse_move);
        assert_eq!(config.tiling.drag.split_ratio.get(), 1.4);
        assert_eq!(config.tiling.drag.preview_scale.get(), 0.6);

        let clamped = RuntimeConfig::parse_for_test(
            r#"
            tiling {
                drag {
                    threshold -4
                    split-ratio 4.0
                    preview-scale 2.5
                }
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(clamped.tiling.drag.threshold, 0);
        assert!(!clamped.tiling.drag.precise_mouse_move);
        assert_eq!(clamped.tiling.drag.split_ratio.get(), SplitRatio::MAX);
        assert_eq!(clamped.tiling.drag.preview_scale.get(), PreviewScale::MAX);

        let low_ratio = RuntimeConfig::parse_for_test(
            "tiling {\n    drag {\n        split-ratio 0.0\n        preview-scale 0.0\n    }\n}\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(low_ratio.tiling.drag.split_ratio.get(), SplitRatio::MIN);
        assert_eq!(low_ratio.tiling.drag.preview_scale.get(), PreviewScale::MIN);
    }

    #[test]
    fn preview_scale_sanitizes_bounds_and_non_finite_values() {
        assert_eq!(PreviewScale::default(), PreviewScale::DEFAULT);
        assert_eq!(PreviewScale::DEFAULT.get(), 0.85);
        assert_eq!(PreviewScale::sanitize(0.6).get(), 0.6);
        assert_eq!(PreviewScale::sanitize(0.0).get(), PreviewScale::MIN);
        assert_eq!(PreviewScale::sanitize(2.5).get(), PreviewScale::MAX);
        assert_eq!(PreviewScale::sanitize(f32::NAN), PreviewScale::DEFAULT);
        assert_eq!(PreviewScale::sanitize(f32::INFINITY), PreviewScale::DEFAULT);
        assert_eq!(PreviewScale::sanitize(f32::NEG_INFINITY), PreviewScale::DEFAULT);
    }

    #[test]
    fn parses_window_and_indexed_workspace_actions() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Q" { close; }
                "Super+Left" { focus-previous; }
                "Super+Right" { focus-next; }
                "Super+Space" { toggle-floating; }
                "Super+F" { toggle-fullscreen; }
                "Super+1" { workspace-index 1; }
                "Super+Shift+1" { move-to-workspace 4; }
            }
            "#,
            &xkb,
        )
        .unwrap();

        let actions: Vec<_> = config
            .bindings
            .into_iter()
            .map(|binding| binding.action)
            .collect();
        assert_eq!(
            actions,
            vec![
                CompositorAction::WorkspaceIndex { index: 1 },
                CompositorAction::ToggleFullscreen,
                CompositorAction::FocusPrevious,
                CompositorAction::Close,
                CompositorAction::FocusNext,
                CompositorAction::MoveToWorkspace { index: 4 },
                CompositorAction::ToggleFloating,
            ]
        );
    }

    #[test]
    fn toggle_shortcuts_inhibit_parses() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+X" { toggle-shortcuts-inhibit; }
            }
            "#,
            &xkb,
        )
        .unwrap();
        let actions: Vec<_> = config
            .bindings
            .into_iter()
            .map(|binding| binding.action)
            .collect();
        assert_eq!(actions, vec![CompositorAction::ToggleShortcutsInhibit]);

        for extra in ["command=\"x\"", "index=1"] {
            let error = RuntimeConfig::parse_for_test(
                &format!(
                    r#"
                    binds {{
                        "Super+X" {{ toggle-shortcuts-inhibit {extra}; }}
                    }}
                    "#
                ),
                &xkb,
            );
            assert!(error.is_err(), "toggle-shortcuts-inhibit accepted `{extra}`");
        }
    }

    #[test]
    fn power_off_outputs_parses() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+P" { power-off-outputs; }
            }
            "#,
            &xkb,
        )
        .unwrap();
        let actions: Vec<_> = config
            .bindings
            .into_iter()
            .map(|binding| binding.action)
            .collect();
        assert_eq!(actions, vec![CompositorAction::PowerOffOutputs]);

        for extra in ["command=\"x\"", "index=1"] {
            let error = RuntimeConfig::parse_for_test(
                &format!(
                    r#"
                    binds {{
                        "Super+P" {{ power-off-outputs {extra}; }}
                    }}
                    "#
                ),
                &xkb,
            );
            assert!(error.is_err(), "power-off-outputs accepted `{extra}`");
        }
    }

    #[test]
    fn power_on_outputs_parses() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+P" { power-on-outputs; }
            }
            "#,
            &xkb,
        )
        .unwrap();
        let actions: Vec<_> = config
            .bindings
            .into_iter()
            .map(|binding| binding.action)
            .collect();
        assert_eq!(actions, vec![CompositorAction::PowerOnOutputs]);

        for extra in ["command=\"x\"", "index=1"] {
            let error = RuntimeConfig::parse_for_test(
                &format!(
                    r#"
                    binds {{
                        "Super+P" {{ power-on-outputs {extra}; }}
                    }}
                    "#
                ),
                &xkb,
            );
            assert!(error.is_err(), "power-on-outputs accepted `{extra}`");
        }
    }

    #[test]
    fn rejects_a_zero_workspace_index_at_load() {
        let xkb = Xkb::new();
        for action in ["workspace-index", "move-to-workspace"] {
            let error = RuntimeConfig::parse_for_test(
                &format!(
                    r#"
                    binds {{
                        "Super+1" {{ {action} 0; }}
                    }}
                    "#
                ),
                &xkb,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("one-based"),
                "{action} accepted index 0: {error:#}"
            );
        }
    }

    #[test]
    fn rejects_fields_that_do_not_belong_to_the_action() {
        let xkb = Xkb::new();
        let wrong_index = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Q" { close index=1; }
            }
            "#,
            &xkb,
        )
        .unwrap_err();
        assert!(wrong_index
            .to_string()
            .contains("unexpected property `index`"));

        let unknown = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Q" { close extra="x"; }
            }
            "#,
            &xkb,
        )
        .unwrap_err();
        assert!(unknown.to_string().contains("unexpected property `extra`"));
    }

    fn insert_managed_root(state: &mut State) -> (OutputId, Resolved<WlSurfaceId>) {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(41u32), ClientId::from_raw(1), 6));
        let surface = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(41u32), object_id);
        state.register_root_surface(surface);
        insert_window(state, surface);
        assert!(state.managed_root_surface_state(surface).is_some());
        (output, surface)
    }

    #[test]
    fn focused_window_actions_need_a_managed_root() {
        let mut state = state_for_tests();
        assert!(focused_managed_root(&state, crate::seats::SeatId::SEAT0).is_none());

        let (_output, surface) = insert_managed_root(&mut state);
        assert!(focused_managed_root(&state, crate::seats::SeatId::SEAT0).is_none());

        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(surface));
        assert_eq!(
            focused_managed_root(&state, crate::seats::SeatId::SEAT0),
            state.window_for_root(surface)
        );

        state.remove_managed_window(surface);
        assert!(focused_managed_root(&state, crate::seats::SeatId::SEAT0).is_none());
    }

    #[test]
    fn spawn_queues_a_shell_command() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::Spawn { command: "foo".into() },
        );
        assert!(dispatcher.test_has_queued_action::<ProcessManagerAction>(|action| {
            let ProcessManagerAction::Spawn(request) = action else {
                return false;
            };
            spawn_request_shell_command(request) == Some("foo")
                && request.env.is_empty()
                && request.fds.is_empty()
                && request.notify.is_some()
        }));
        assert_eq!(dispatcher.test_count_queued_action::<ProcessManagerAction>(|_| true), 1);
    }

    #[test]
    fn workspace_index_uses_the_active_output_and_ignores_invalid_slots() {
        let mut state = state_for_tests();
        assert!(workspace_at_index(&state, crate::seats::SeatId::SEAT0, 1).is_none());

        let (output, _surface) = insert_managed_root(&mut state);
        let group_id = state.workspace_group_for_output(output).unwrap();
        let workspaces = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .workspaces
            .clone();
        assert_eq!(workspaces.len(), DEFAULT_WORKSPACES_PER_OUTPUT);
        assert_eq!(workspace_at_index(&state, crate::seats::SeatId::SEAT0, 1), Some(workspaces[0]));
        assert_eq!(
            workspace_at_index(
                &state,
                crate::seats::SeatId::SEAT0,
                DEFAULT_WORKSPACES_PER_OUTPUT as u32
            ),
            Some(workspaces[DEFAULT_WORKSPACES_PER_OUTPUT - 1])
        );
        assert!(workspace_at_index(&state, crate::seats::SeatId::SEAT0, 0).is_none());
        let out_of_bounds = (DEFAULT_WORKSPACES_PER_OUTPUT + 1) as u32;
        assert!(workspace_at_index(&state, crate::seats::SeatId::SEAT0, out_of_bounds).is_none());

        let before = state.active_workspace_for_output(output);
        execute_action(
            &mut state,
            &mut Dispatcher::default(),
            crate::seats::SeatId::SEAT0,
            CompositorAction::WorkspaceIndex { index: out_of_bounds },
        );
        assert_eq!(state.active_workspace_for_output(output), before);
    }

    fn focus_managed_root(state: &mut State) -> Resolved<WlSurfaceId> {
        let (_output, surface) = insert_managed_root(state);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(surface));
        surface
    }

    #[test]
    fn close_without_a_toplevel_is_a_no_op() {
        let mut state = state_for_tests();
        let surface = focus_managed_root(&mut state);
        let mut dispatcher = Dispatcher::default();
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::Close,
        );
        assert!(!dispatcher.test_has_queued_action::<crate::clients::ClientAction>(|action| {
            matches!(action, crate::clients::ClientAction::RequestToplevelClose { .. })
        }));
        assert!(state.managed_root_surface_state(surface).is_some());
    }

    #[test]
    fn toggle_floating_and_fullscreen_flip_and_restore() {
        let mut state = state_for_tests();
        let surface = focus_managed_root(&mut state);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleFloating,
        );
        assert_eq!(
            state.managed_root_surface_state(surface).unwrap().mode,
            crate::state::ManagedWindowMode::Floating
        );
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleFloating,
        );
        assert_eq!(
            state.managed_root_surface_state(surface).unwrap().mode,
            crate::state::ManagedWindowMode::Tiled
        );

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleFullscreen,
        );
        assert!(
            state
                .managed_root_surface_state(surface)
                .unwrap()
                .fullscreen
        );
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleFullscreen,
        );
        assert!(
            !state
                .managed_root_surface_state(surface)
                .unwrap()
                .fullscreen
        );
    }

    #[test]
    fn toggle_maximize_flips_and_restores() {
        let mut state = state_for_tests();
        let surface = focus_managed_root(&mut state);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMaximize,
        );
        assert!(state.managed_root_surface_state(surface).unwrap().maximized);
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMaximize,
        );
        assert!(!state.managed_root_surface_state(surface).unwrap().maximized);
    }

    fn add_root(state: &mut State, raw: u32) -> Resolved<WlSurfaceId> {
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), object_id);
        state.register_root_surface(surface);
        insert_window(state, surface);
        surface
    }

    fn layout_mut<'a>(
        state: &'a mut State,
        surface: Resolved<WlSurfaceId>,
    ) -> &'a mut crate::tiling::WorkspaceLayout {
        let workspace_id = state.root_surface_workspace(surface).unwrap();
        &mut state.workspaces.try_get_mut(workspace_id).unwrap().layout
    }

    fn place_tiled(state: &mut State, surface: Resolved<WlSurfaceId>) {
        let window = state.window_for_root(surface).unwrap();
        let layout = layout_mut(state, surface);
        if !layout.is_tiled_window(window) {
            assert!(layout.insert_tiled(window));
        }
    }

    fn place_floating(state: &mut State, surface: Resolved<WlSurfaceId>) {
        let window = state.window_for_root(surface).unwrap();
        {
            let layout = layout_mut(state, surface);
            if !layout.contains_window(window) {
                assert!(layout.insert_tiled(window));
            }
            if !layout.is_floating_window(window) {
                assert!(layout.set_floating(window, true));
            }
        }
        state.managed_window_mut(surface).unwrap().mode = crate::state::ManagedWindowMode::Floating;
    }

    fn scene_orders(
        state: &State,
        surface: Resolved<WlSurfaceId>,
    ) -> (Vec<Resolved<WlSurfaceId>>, Vec<Resolved<WlSurfaceId>>) {
        let workspace_id = state.root_surface_workspace(surface).unwrap();
        let layout = &state.workspaces.try_get(workspace_id).unwrap().layout;
        (
            crate::tiling::tiled_scene_order(state, layout),
            crate::tiling::floating_scene_order(state, layout),
        )
    }

    fn keyboard_surface(state: &State) -> Option<Resolved<WlSurfaceId>> {
        state.seats.seat0.keyboard_focus.map(|focus| focus.surface)
    }

    #[test]
    fn focus_cycle_on_one_window_stays_put() {
        let mut state = state_for_tests();
        let surface = focus_managed_root(&mut state);
        place_tiled(&mut state, surface);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(keyboard_surface(&state), Some(surface));
        assert_eq!(scene_orders(&state, surface).0, vec![surface]);

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(keyboard_surface(&state), Some(surface));
        assert_eq!(scene_orders(&state, surface).0, vec![surface]);
    }

    #[test]
    fn focus_cycle_rotates_floating_windows_without_bouncing() {
        let mut state = state_for_tests();
        let first = focus_managed_root(&mut state);
        let second = add_root(&mut state, 42);
        let third = add_root(&mut state, 43);
        let fourth = add_root(&mut state, 44);
        for surface in [first, second, third, fourth] {
            place_floating(&mut state, surface);
        }
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(scene_orders(&state, first).1, vec![second, third, fourth, first]);
        assert_eq!(keyboard_surface(&state), Some(first));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(scene_orders(&state, first).1, vec![third, fourth, first, second]);
        assert_eq!(keyboard_surface(&state), Some(second));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(scene_orders(&state, first).1, vec![fourth, first, second, third]);
        assert_eq!(keyboard_surface(&state), Some(third));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(scene_orders(&state, first).1, vec![first, second, third, fourth]);
        assert_eq!(keyboard_surface(&state), Some(fourth));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(scene_orders(&state, first).1, vec![fourth, first, second, third]);
        assert_eq!(keyboard_surface(&state), Some(third));
    }

    #[test]
    fn focus_cycle_two_windows_swaps_in_either_direction() {
        let mut state = state_for_tests();
        let back = focus_managed_root(&mut state);
        let front = add_root(&mut state, 42);
        place_floating(&mut state, back);
        place_floating(&mut state, front);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(scene_orders(&state, back).1, vec![front, back]);
        assert_eq!(keyboard_surface(&state), Some(back));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(scene_orders(&state, back).1, vec![back, front]);
        assert_eq!(keyboard_surface(&state), Some(front));
    }

    #[test]
    fn focus_cycle_keeps_tiled_and_floating_in_separate_bands() {
        let mut state = state_for_tests();
        let tiled_back = focus_managed_root(&mut state);
        let tiled_front = add_root(&mut state, 42);
        let floating_back = add_root(&mut state, 43);
        let floating_front = add_root(&mut state, 44);
        place_tiled(&mut state, tiled_back);
        place_tiled(&mut state, tiled_front);
        place_floating(&mut state, floating_back);
        place_floating(&mut state, floating_front);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(scene_orders(&state, tiled_back).0, vec![tiled_front, tiled_back]);
        assert_eq!(scene_orders(&state, tiled_back).1, vec![floating_back, floating_front]);
        assert_eq!(keyboard_surface(&state), Some(tiled_back));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusNext,
        );
        assert_eq!(scene_orders(&state, tiled_back).0, vec![tiled_back, tiled_front]);
        assert_eq!(keyboard_surface(&state), Some(tiled_front));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(scene_orders(&state, tiled_back).0, vec![tiled_back, tiled_front]);
        assert_eq!(scene_orders(&state, tiled_back).1, vec![floating_front, floating_back]);
        assert_eq!(keyboard_surface(&state), Some(floating_back));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(scene_orders(&state, tiled_back).1, vec![floating_back, floating_front]);
        assert_eq!(keyboard_surface(&state), Some(floating_front));
    }

    #[test]
    fn focus_cycle_rotates_tiled_windows_when_nothing_floats() {
        let mut state = state_for_tests();
        let first = focus_managed_root(&mut state);
        let second = add_root(&mut state, 42);
        let third = add_root(&mut state, 43);
        place_tiled(&mut state, first);
        place_tiled(&mut state, second);
        place_tiled(&mut state, third);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(scene_orders(&state, first).0, vec![third, first, second]);
        assert_eq!(keyboard_surface(&state), Some(second));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(scene_orders(&state, first).0, vec![second, third, first]);
        assert_eq!(keyboard_surface(&state), Some(first));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::FocusPrevious,
        );
        assert_eq!(scene_orders(&state, first).0, vec![first, second, third]);
        assert_eq!(keyboard_surface(&state), Some(third));
    }

    #[test]
    fn toggle_monocle_parses_and_toggles_empty_and_populated_workspace() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+M" { toggle-monocle; }
            }
            "#,
            &xkb,
        )
        .unwrap();
        let actions: Vec<_> = config
            .bindings
            .into_iter()
            .map(|binding| binding.action)
            .collect();
        assert_eq!(actions, vec![CompositorAction::ToggleMonocle]);
        assert!(RuntimeConfig::parse_for_test(
            r#"
                binds {
                    "Super+M" { toggle-monocle "extra"; }
                }
                "#,
            &xkb,
        )
        .is_err());

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = active_workspace_for_seat(&state, crate::seats::SeatId::SEAT0).unwrap();
        let mut dispatcher = Dispatcher::default();

        assert!(
            !state
                .workspaces
                .try_get(workspace_id)
                .unwrap()
                .layout
                .monocle
        );
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        {
            let layout = &state.workspaces.try_get(workspace_id).unwrap().layout;
            assert!(layout.monocle);
            assert_eq!(layout.monocle_window, None);
        }
        assert!(output_frame_requested(&dispatcher, output));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        assert!(
            !state
                .workspaces
                .try_get(workspace_id)
                .unwrap()
                .layout
                .monocle
        );

        let s1 = add_root(&mut state, 41);
        let s2 = add_root(&mut state, 42);
        for surface in [s1, s2] {
            place_tiled(&mut state, surface);
            state.managed_window_mut(surface).unwrap().mapped = true;
        }
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(s2));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        {
            let layout = &state.workspaces.try_get(workspace_id).unwrap().layout;
            assert!(layout.monocle);
            assert_eq!(layout.monocle_window, state.window_for_root(s2));
        }

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        assert!(
            !state
                .workspaces
                .try_get(workspace_id)
                .unwrap()
                .layout
                .monocle
        );
    }

    #[test]
    fn focus_cycle_in_monocle_walks_tiled_only_without_permuting_splits() {
        let mut state = state_for_tests();
        let t1 = focus_managed_root(&mut state);
        let t2 = add_root(&mut state, 42);
        let f1 = add_root(&mut state, 43);
        let f2 = add_root(&mut state, 44);
        for surface in [t1, t2] {
            place_tiled(&mut state, surface);
            state.managed_window_mut(surface).unwrap().mapped = true;
        }
        for surface in [f1, f2] {
            place_floating(&mut state, surface);
            state.managed_window_mut(surface).unwrap().mapped = true;
        }
        let workspace_id = state.root_surface_workspace(t1).unwrap();
        let initial_tiled = scene_orders(&state, t1).0;
        let initial_floating = scene_orders(&state, t1).1;
        assert_eq!(initial_tiled, vec![t1, t2]);
        assert_eq!(initial_floating, vec![f1, f2]);

        let mut dispatcher = Dispatcher::default();
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        assert_eq!(
            state
                .workspaces
                .try_get(workspace_id)
                .unwrap()
                .layout
                .monocle_window,
            state.window_for_root(t1)
        );

        for expected in [t2, t1] {
            execute_action(
                &mut state,
                &mut dispatcher,
                crate::seats::SeatId::SEAT0,
                CompositorAction::FocusNext,
            );
            assert_eq!(keyboard_surface(&state), Some(expected));
            assert_eq!(
                state
                    .workspaces
                    .try_get(workspace_id)
                    .unwrap()
                    .layout
                    .monocle_window,
                state.window_for_root(expected)
            );
            assert_eq!(scene_orders(&state, t1).0, initial_tiled);
            assert_eq!(scene_orders(&state, t1).1, initial_floating);
        }

        for expected in [t2, t1] {
            execute_action(
                &mut state,
                &mut dispatcher,
                crate::seats::SeatId::SEAT0,
                CompositorAction::FocusPrevious,
            );
            assert_eq!(keyboard_surface(&state), Some(expected));
            assert_eq!(
                state
                    .workspaces
                    .try_get(workspace_id)
                    .unwrap()
                    .layout
                    .monocle_window,
                state.window_for_root(expected)
            );
            assert_eq!(scene_orders(&state, t1).0, initial_tiled);
            assert_eq!(scene_orders(&state, t1).1, initial_floating);
        }
    }

    #[test]
    fn toggle_monocle_while_floating_focused_seeds_tiled_monocle_window() {
        use crate::{
            protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            state::ObjectId,
            wayland_objects::{
                wl_surface::Role,
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
            },
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(34);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let mut insert_mapped = |base_id: u32| {
            let (surface, _) = client.insert_object(
                &mut state,
                WlSurface::new(WlSurfaceId::from(base_id), client.client_id(), 6),
            );
            let object_id = surface.object_id();
            {
                let wl = state
                    .objects
                    .try_ref_object_mut::<WlSurface>(object_id)
                    .unwrap();
                assert!(wl
                    .set_role(Role::XdgSurface, &mut client_dispatcher)
                    .is_ok());
                wl.test_map(ObjectId::from(1usize), 0, 0, 200, 150);
            }
            state.register_root_surface(surface);
            let (xdg, _) = client.insert_object(
                &mut state,
                XdgSurface::new(
                    XdgSurfaceId::from(base_id + 1),
                    Resolved::new(
                        client.client_id(),
                        XdgWmBaseId::from(1u32),
                        ObjectId::from(1usize),
                    ),
                    surface,
                    7,
                ),
            );
            state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap()
                .set_xdg_surface_impl(xdg);
            let window = state.allocate_window_id();
            let (toplevel, _) = client.insert_object(
                &mut state,
                XdgToplevel::new(XdgToplevelId::from(base_id + 2), xdg, 7, window),
            );
            state.insert_window(window, surface, toplevel.object_id());
            state.assign_root_surface_to_workspace(surface, workspace_id);
            state.confirm_window_mapped(window);
            state.relayout_dirty_workspaces();
            (surface, window)
        };

        let (_t1, _win_t1) = insert_mapped(410);
        let (_t2, win_t2) = insert_mapped(420);
        let (f1, win_f1) = insert_mapped(430);
        assert!(state.set_window_floating(win_f1, true));
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(f1));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );

        let layout = &state.workspaces.try_get(workspace_id).unwrap().layout;
        assert!(layout.monocle);
        assert_eq!(layout.monocle_window, Some(win_t2));
        assert_ne!(layout.monocle_window, Some(win_f1));
    }

    #[test]
    fn toggle_floating_in_monocle_updates_active_tiled_window() {
        use crate::{
            protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            state::ObjectId,
            wayland_objects::{
                wl_surface::Role,
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
            },
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(35);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let mut insert_mapped = |base_id: u32| {
            let (surface, _) = client.insert_object(
                &mut state,
                WlSurface::new(WlSurfaceId::from(base_id), client.client_id(), 6),
            );
            let object_id = surface.object_id();
            {
                let wl = state
                    .objects
                    .try_ref_object_mut::<WlSurface>(object_id)
                    .unwrap();
                assert!(wl
                    .set_role(Role::XdgSurface, &mut client_dispatcher)
                    .is_ok());
                wl.test_map(ObjectId::from(1usize), 0, 0, 200, 150);
            }
            state.register_root_surface(surface);
            let (xdg, _) = client.insert_object(
                &mut state,
                XdgSurface::new(
                    XdgSurfaceId::from(base_id + 1),
                    Resolved::new(
                        client.client_id(),
                        XdgWmBaseId::from(1u32),
                        ObjectId::from(1usize),
                    ),
                    surface,
                    7,
                ),
            );
            state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap()
                .set_xdg_surface_impl(xdg);
            let window = state.allocate_window_id();
            let (toplevel, _) = client.insert_object(
                &mut state,
                XdgToplevel::new(XdgToplevelId::from(base_id + 2), xdg, 7, window),
            );
            state.insert_window(window, surface, toplevel.object_id());
            state.assign_root_surface_to_workspace(surface, workspace_id);
            state.confirm_window_mapped(window);
            state.relayout_dirty_workspaces();
            (surface, window)
        };

        let (t1, win_t1) = insert_mapped(510);
        let (_t2, win_t2) = insert_mapped(520);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(t1));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        assert_eq!(
            state
                .workspaces
                .try_get(workspace_id)
                .unwrap()
                .layout
                .monocle_window,
            Some(win_t1)
        );

        // Tiled -> floating clears monocle_window so the remaining tiled window becomes active underneath.
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleFloating,
        );
        assert_eq!(state.managed_window_state(win_t1).unwrap().mode, ManagedWindowMode::Floating);
        assert_eq!(
            state
                .workspaces
                .try_get(workspace_id)
                .unwrap()
                .layout
                .monocle_window,
            None
        );
        assert_eq!(state.active_monocle_root(workspace_id), Some(win_t2));
        assert!(state.workspace_monocle_allows_window(workspace_id, win_t1));
        assert!(state.workspace_monocle_allows_window(workspace_id, win_t2));

        // Floating -> tiled promotes the newly tiled window to monocle_window so it stays visible.
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleFloating,
        );
        assert_eq!(state.managed_window_state(win_t1).unwrap().mode, ManagedWindowMode::Tiled);
        assert_eq!(
            state
                .workspaces
                .try_get(workspace_id)
                .unwrap()
                .layout
                .monocle_window,
            Some(win_t1)
        );
        assert!(state.workspace_monocle_allows_window(workspace_id, win_t1));
        assert!(!state.workspace_monocle_allows_window(workspace_id, win_t2));
    }

    fn group_workspaces(state: &State, output: OutputId) -> Vec<crate::state::WorkspaceId> {
        let group_id = state.workspace_group_for_output(output).unwrap();
        state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .workspaces
            .clone()
    }

    fn group_transition(
        state: &State,
        output: OutputId,
    ) -> Option<crate::visual_animation::WorkspaceGroupTransition> {
        let group_id = state.workspace_group_for_output(output).unwrap();
        state.workspace_groups.try_get(group_id).unwrap().transition
    }

    fn output_frame_requested(dispatcher: &Dispatcher, output: OutputId) -> bool {
        dispatcher.test_has_queued_action_for(
            crate::scheduler::output_scheduler::output_scheduler_id(output),
            |action: &crate::scheduler::output_scheduler::OutputSchedulerAction| {
                matches!(
                    action,
                    crate::scheduler::output_scheduler::OutputSchedulerAction::RequestFrame { .. }
                )
            },
        )
    }

    #[test]
    fn workspace_index_slides_within_the_active_output_group() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(250);
        let (left, _surface) = insert_managed_root(&mut state);
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let workspaces = group_workspaces(&state, left);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::WorkspaceIndex { index: 1 },
        );
        assert_eq!(state.active_workspace_for_output(left), Some(workspaces[0]));
        assert!(group_transition(&state, left).is_none());
        assert!(!output_frame_requested(&dispatcher, left));

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::WorkspaceIndex { index: 0 },
        );
        assert_eq!(state.active_workspace_for_output(left), Some(workspaces[0]));

        for index in 2..=4 {
            execute_action(
                &mut state,
                &mut dispatcher,
                crate::seats::SeatId::SEAT0,
                CompositorAction::WorkspaceIndex { index },
            );
            let slot = (index - 1) as usize;
            assert_eq!(state.active_workspace_for_output(left), Some(workspaces[slot]));
            let transition = group_transition(&state, left).unwrap();
            assert_eq!(
                transition.direction(),
                crate::visual_animation::WorkspaceTransitionDirection::Next
            );
            assert_eq!(transition.to_workspace(), workspaces[slot]);
        }
        let stayed = group_transition(&state, left).unwrap();
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::WorkspaceIndex { index: 4 },
        );
        let still = group_transition(&state, left).unwrap();
        assert_eq!(still.from_workspace(), stayed.from_workspace());
        assert_eq!(still.to_workspace(), stayed.to_workspace());
        assert_eq!(still.direction(), stayed.direction());

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::WorkspaceIndex { index: 1 },
        );
        crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher);
        let back = group_transition(&state, left).unwrap();
        assert_eq!(
            back.direction(),
            crate::visual_animation::WorkspaceTransitionDirection::Previous
        );
        assert_eq!(back.from_workspace(), workspaces[3]);
        assert_eq!(back.to_workspace(), workspaces[0]);
        assert!(output_frame_requested(&dispatcher, left));
        assert!(!output_frame_requested(&dispatcher, right));
    }

    #[test]
    fn move_to_workspace_follows_the_window_and_keeps_its_mode() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(250);
        let surface = focus_managed_root(&mut state);
        assert!(state.set_root_surface_floating(surface, true));
        assert!(state.set_root_surface_fullscreen(surface, true));
        let source = state.root_surface_workspace(surface).unwrap();
        let window = state.window_for_root(surface).unwrap();
        state
            .workspaces
            .try_get_mut(source)
            .unwrap()
            .layout
            .set_fullscreen(Some(window));
        let output = state.workspace_output_id(source).unwrap();
        let workspaces = group_workspaces(&state, output);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::MoveToWorkspace { index: 4 },
        );
        assert_eq!(state.root_surface_workspace(surface), Some(workspaces[3]));
        assert_eq!(state.active_workspace_for_output(output), Some(workspaces[3]));
        assert_eq!(keyboard_surface(&state), Some(surface));
        let managed = state.managed_root_surface_state(surface).unwrap();
        assert_eq!(managed.mode, crate::state::ManagedWindowMode::Floating);
        assert!(managed.fullscreen);
        assert!(state
            .workspaces
            .try_get(source)
            .unwrap()
            .layout
            .fullscreen
            .is_none());
        let transition = group_transition(&state, output).unwrap();
        assert_eq!(
            transition.direction(),
            crate::visual_animation::WorkspaceTransitionDirection::Next
        );
        assert_eq!(transition.from_workspace(), workspaces[0]);
        assert_eq!(transition.to_workspace(), workspaces[3]);

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::MoveToWorkspace { index: 4 },
        );
        assert_eq!(state.root_surface_workspace(surface), Some(workspaces[3]));
        assert_eq!(state.active_workspace_for_output(output), Some(workspaces[3]));
        assert_eq!(keyboard_surface(&state), Some(surface));
        let again = group_transition(&state, output).unwrap();
        assert_eq!(again.from_workspace(), transition.from_workspace());
        assert_eq!(again.to_workspace(), transition.to_workspace());
    }

    #[test]
    fn move_to_workspace_publishes_the_source_and_destination_outputs() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(51u32), ClientId::from_raw(1), 6));
        let surface = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(51u32), object_id);
        state.register_root_surface(surface);
        insert_window(&mut state, surface);
        surface
            .ref_mut(&mut state)
            .test_map(crate::state::ObjectId::from(100usize), 0, 0, 80, 60);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(surface));
        let source = state.root_surface_workspace(surface).unwrap();
        state.seats.seat0.pointer_pos = (150.0, 10.0);
        let right_workspaces = group_workspaces(&state, right);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::MoveToWorkspace { index: 1 },
        );
        crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher);
        assert_eq!(state.root_surface_workspace(surface), Some(right_workspaces[0]));
        assert_eq!(state.active_workspace_for_output(left), Some(source));
        assert_eq!(state.active_workspace_for_output(right), Some(right_workspaces[0]));
        assert_eq!(keyboard_surface(&state), Some(surface));
        assert!(output_frame_requested(&dispatcher, left));
        assert!(output_frame_requested(&dispatcher, right));
    }

    #[test]
    fn move_focused_window_to_workspace_keeps_focus_after_reconcile_layout() {
        let mut state = state_for_tests();
        let (output, surface) = insert_managed_root(&mut state);
        surface
            .ref_mut(&mut state)
            .test_map(crate::state::ObjectId::from(100usize), 0, 0, 80, 60);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(surface));
        state.seats.seat0.pointer_pos = (10.0, 10.0);
        let workspaces = group_workspaces(&state, output);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::MoveToWorkspace { index: 2 },
        );
        assert!(state.pending_layout.refresh_focus);

        crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher);

        assert_eq!(state.root_surface_workspace(surface), Some(workspaces[1]));
        assert_eq!(state.active_workspace_for_output(output), Some(workspaces[1]));
        assert_eq!(keyboard_surface(&state), Some(surface));
        assert!(state.pending_layout.is_empty());
        assert!(output_frame_requested(&dispatcher, output));
    }

    #[test]
    fn workspace_index_uses_the_triggering_seats_output() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let seat1 = state.seats.insert_test_seat("seat1");
        state.seats.seat0.pointer_pos = (10.0, 10.0);
        state.seats[seat1].pointer_pos = (150.0, 10.0);
        let right_workspaces = group_workspaces(&state, right);
        let left_before = state.active_workspace_for_output(left);
        let mut dispatcher = Dispatcher::default();

        execute_action(
            &mut state,
            &mut dispatcher,
            seat1,
            CompositorAction::WorkspaceIndex { index: 2 },
        );
        assert_eq!(state.active_workspace_for_output(right), Some(right_workspaces[1]));
        assert_eq!(state.active_workspace_for_output(left), left_before);
    }

    #[test]
    fn a_cursor_size_change_asks_the_xwm_to_refresh_hints() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        state.config.general.cursor_size = 32;
        state.config.general.cursor_theme = "Bibata".to_string();
        apply_general_settings(&mut state, &mut dispatcher);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::RefreshHints)
            }),
            1
        );
        let process_actions = dispatcher.test_take_queued_actions::<ProcessManagerAction>();
        assert!(process_actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::SetEnv { key, value: Some(v) }
                if key == "XCURSOR_SIZE" && v == "32"
        )));
        assert!(process_actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::SetEnv { key, value: Some(v) }
                if key == "XCURSOR_THEME" && v == "Bibata"
        )));
        assert!(process_actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::ExportEnv { vars }
                if vars.iter().any(|(k, v)| k == "XCURSOR_SIZE" && v == "32")
                    && vars.iter().any(|(k, v)| k == "XCURSOR_THEME" && v == "Bibata")
        )));
        let _ = dispatcher.test_take_queued_actions::<crate::xwayland::XwaylandAction>();
        apply_general_settings(&mut state, &mut dispatcher);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::RefreshHints)
            }),
            0
        );
        assert!(dispatcher
            .test_take_queued_actions::<ProcessManagerAction>()
            .is_empty());
    }

    #[test]
    fn night_light_config_parses_defaults_and_rejects_invalid_values() {
        let xkb = Xkb::new();

        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert!(!defaults.night_light.enabled);
        assert_eq!(
            defaults.night_light.temperature,
            crate::night_light::DEFAULT_NIGHT_TEMPERATURE_KELVIN
        );
        assert_eq!(defaults.night_light.night_brightness.as_per_mille(), 1000);

        let custom = RuntimeConfig::parse_for_test(
            r#"
            night-light {
                enabled #true
                temperature 4200
                night-brightness 0.75
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert!(custom.night_light.enabled);
        assert_eq!(custom.night_light.temperature, 4200);
        assert_eq!(custom.night_light.night_brightness.as_per_mille(), 750);

        for bad_temp in [500, 15000] {
            let kdl = format!("night-light {{\n    temperature {bad_temp}\n}}\n");
            let err = RuntimeConfig::parse_for_test(&kdl, &xkb).unwrap_err();
            assert!(err.to_string().contains("temperature"), "{err:#}");
        }

        for bad_brightness in [0.0, 1.5] {
            let kdl = format!("night-light {{\n    night-brightness {bad_brightness}\n}}\n");
            let err = RuntimeConfig::parse_for_test(&kdl, &xkb).unwrap_err();
            assert!(err.to_string().contains("night_brightness"), "{err:#}");
        }
    }

    #[test]
    fn toggle_night_light_binding_parses_and_toggles_state() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+N" { toggle-night-light; }
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(config.bindings.len(), 1);
        assert_eq!(config.bindings[0].action, CompositorAction::ToggleNightLight);

        let mut state = state_for_tests_with_config(config);
        state.ipc_enabled = true;
        let output = state.insert_output(crate::test_support::test_output_drm1(0, 0, 1280, 720));
        let mut dispatcher = Dispatcher::default();

        assert!(!state.night_light.enabled);
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleNightLight,
        );
        assert!(state.night_light.enabled);
        assert!(output_frame_requested(&dispatcher, output));
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::ipc::IpcServerAction>(|action| {
                matches!(action, crate::ipc::IpcServerAction::Refresh)
            }),
            1
        );
    }

    #[test]
    fn reload_applies_night_light_changes_and_preserves_runtime_toggle_when_unchanged() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                outer-gap 4
            }

            night-light {
                enabled #false
                temperature 3500
                night-brightness 1.0
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        state.ipc_enabled = true;
        let output = state.insert_output(crate::test_support::test_output_drm1(0, 0, 1280, 720));
        let mut dispatcher = Dispatcher::default();

        assert!(!state.night_light.enabled);

        // Runtime toggle via keybind/IPC.
        assert!(state.toggle_night_light(&mut dispatcher));
        assert!(state.night_light.enabled);

        // Reloading an unrelated config key preserves the runtime toggle.
        fs::write(
            &path,
            r#"
            general {
                outer-gap 12
            }

            night-light {
                enabled #false
                temperature 3500
                night-brightness 1.0
            }
            "#,
        )
        .unwrap();
        let _ = dispatcher.test_take_queued_actions::<crate::ipc::IpcServerAction>();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert!(changed);
        assert_eq!(state.config.general.outer_gap, 12);
        assert!(state.night_light.enabled);

        // Reloading `[night_light]` itself updates `state.night_light` and notifies outputs/IPC.
        fs::write(
            &path,
            r#"
            general {
                outer-gap 12
            }

            night-light {
                enabled #true
                temperature 3000
                night-brightness 0.7
            }
            "#,
        )
        .unwrap();
        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();
        let mut dispatcher = Dispatcher::default();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert!(changed);
        assert!(state.night_light.enabled);
        assert_eq!(state.night_light.temperature, 3000);
        assert_eq!(state.night_light.brightness.as_per_mille(), 700);
        assert!(output_frame_requested(&dispatcher, output));
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::ipc::IpcServerAction>(|action| {
                matches!(action, crate::ipc::IpcServerAction::Refresh)
            }),
            1
        );
    }

    #[test]
    fn idle_config_defaults_and_parses_timeouts_and_hooks() {
        let xkb = Xkb::new();

        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.idle, IdleConfig::default());

        let parsed = RuntimeConfig::parse_for_test(
            r#"
            idle {
                before-sleep { spawn "swaylock -f"; }
                after-sleep { power-on-outputs; }
                on-lock { dim 0.25; }
                on-unlock { undim; }

                timeout 180 {
                    on-timeout { dim; }
                    on-resume { undim; }
                }

                timeout 300 ignore-inhibitors=#true {
                    on-timeout { power-off-outputs; }
                    on-resume { power-on-outputs; }
                }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(
            parsed.idle.before_sleep,
            Some(CompositorAction::Spawn { command: "swaylock -f".to_string() })
        );
        assert_eq!(parsed.idle.after_sleep, Some(CompositorAction::PowerOnOutputs));
        assert_eq!(
            parsed.idle.on_lock,
            Some(CompositorAction::Dim {
                brightness: crate::night_light::NightBrightness::from_f32(0.25).unwrap(),
            })
        );
        assert_eq!(parsed.idle.on_unlock, Some(CompositorAction::Undim));
        assert_eq!(parsed.idle.timeouts.len(), 2);
        assert_eq!(
            parsed.idle.timeouts[0],
            IdleTimeoutConfig {
                timeout_secs: 180,
                on_timeout: CompositorAction::Dim {
                    brightness: crate::night_light::DEFAULT_DIM_BRIGHTNESS,
                },
                on_resume: Some(CompositorAction::Undim),
                ignore_inhibitors: false,
            }
        );
        assert_eq!(
            parsed.idle.timeouts[1],
            IdleTimeoutConfig {
                timeout_secs: 300,
                on_timeout: CompositorAction::PowerOffOutputs,
                on_resume: Some(CompositorAction::PowerOnOutputs),
                ignore_inhibitors: true,
            }
        );
    }

    #[test]
    fn idle_config_rejects_zero_timeout_and_invalid_dim_brightness() {
        let xkb = Xkb::new();

        let zero_timeout = r#"
            idle {
                timeout 0 {
                    on-timeout { dim; }
                }
            }
        "#;
        let err = RuntimeConfig::parse_for_test(zero_timeout, &xkb).unwrap_err();
        assert!(err.to_string().contains("idle.timeouts[0].timeout"), "{err:#}");

        for bad_brightness in [0.05, 1.5] {
            let kdl = format!(
                r#"
                idle {{
                    timeout 60 {{
                        on-timeout {{ dim {bad_brightness}; }}
                    }}
                }}
                "#
            );
            let err = RuntimeConfig::parse_for_test(&kdl, &xkb).unwrap_err();
            assert!(err.to_string().contains("brightness"), "{err:#}");
        }

        let unknown_idle_field = r#"
            idle {
                bogus #true
            }
        "#;
        assert!(RuntimeConfig::parse_for_test(unknown_idle_field, &xkb).is_err());

        let unknown_timeout_field = r#"
            idle {
                timeout 60 {
                    on-timeout { dim; }
                    bogus #true
                }
            }
        "#;
        assert!(RuntimeConfig::parse_for_test(unknown_timeout_field, &xkb).is_err());

        for non_dim in [
            r#"binds { "Super+A" { undim brightness=0.5; } }"#,
            r#"binds { "Super+B" { spawn "true" brightness=0.5; } }"#,
            r#"binds { "Super+C" { workspace-index 1 brightness=0.5; } }"#,
        ] {
            let err = RuntimeConfig::parse_for_test(non_dim, &xkb).unwrap_err();
            assert!(err.to_string().contains("brightness"), "{err:#}");
        }
    }

    #[test]
    fn idle_config_reload_dispatches_sync_sleep_inhibitor_on_presence_change() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(&path, "general {\n    outer-gap 4\n}\n").unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.config.path = path.clone();
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            r#"
            idle {
                before-sleep { spawn "swaylock -f"; }
            }
            "#,
        )
        .unwrap();
        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::dbus::DbusAction>(|action| {
                matches!(action, crate::dbus::DbusAction::SyncSleepInhibitor)
            }),
            1
        );

        let _ = dispatcher.test_take_queued_actions::<crate::dbus::DbusAction>();
        fs::write(
            &path,
            r#"
            idle {
                before-sleep { power-off-outputs; }
            }
            "#,
        )
        .unwrap();
        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::dbus::DbusAction>(|action| {
                matches!(action, crate::dbus::DbusAction::SyncSleepInhibitor)
            }),
            0
        );

        let _ = dispatcher.test_take_queued_actions::<crate::dbus::DbusAction>();
        fs::write(&path, "idle {}\n").unwrap();
        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::dbus::DbusAction>(|action| {
                matches!(action, crate::dbus::DbusAction::SyncSleepInhibitor)
            }),
            1
        );
    }

    #[test]
    fn input_config_defaults_and_device_override_resolution() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.input, InputConfig::default());
        assert_eq!(defaults.input.touchpad.tap, Some(true));
        assert_eq!(defaults.input.mouse.tap, None);

        let parsed = RuntimeConfig::parse_for_test(
            r#"
            input {
                touchpad {
                    tap #false
                    tap-button-map "lmr"
                    tap-and-drag #true
                    drag-lock #true
                    natural-scroll #true
                    dwt #true
                    dwtp #false
                    click-method "clickfinger"
                    scroll-method "two-finger"
                    accel-speed 0.25
                    accel-profile "adaptive"
                    middle-emulation #false
                }

                mouse {
                    natural-scroll #false
                    accel-speed -0.5
                    accel-profile "flat"
                    left-handed #true
                    scroll-method "on-button-down"
                    scroll-button 274
                    scroll-button-lock #true
                }

                device name="SynPS/2 Synaptics TouchPad" {
                    tap #true
                    accel-speed 0.5
                }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(parsed.input.touchpad.tap, Some(false));
        assert_eq!(parsed.input.touchpad.tap_button_map, Some(TapButtonMapConfig::Lmr));
        assert_eq!(parsed.input.touchpad.click_method, Some(ClickMethodConfig::Clickfinger));
        assert_eq!(parsed.input.touchpad.scroll_method, Some(ScrollMethodConfig::TwoFinger));
        assert_eq!(parsed.input.mouse.accel_profile, Some(AccelProfileConfig::Flat));
        assert_eq!(parsed.input.mouse.scroll_button, Some(274));
        assert_eq!(parsed.input.mouse.scroll_button_lock, Some(true));

        let touchpad_info = InputDeviceInfo {
            name: "SynPS/2 Synaptics TouchPad".into(),
            sysname: "event7".into(),
            id_path: None,
        };
        let resolved_tp = parsed.input.resolve_for_device(&touchpad_info, true);
        assert_eq!(resolved_tp.tap, Some(true));
        assert_eq!(resolved_tp.accel_speed, Some(0.5));
        assert_eq!(resolved_tp.natural_scroll, Some(true));
        assert_eq!(resolved_tp.tap_button_map, Some(TapButtonMapConfig::Lmr));

        let mouse_info = InputDeviceInfo {
            name: "Logitech G Pro".into(),
            sysname: "event4".into(),
            id_path: None,
        };
        let resolved_mouse = parsed.input.resolve_for_device(&mouse_info, false);
        assert_eq!(resolved_mouse.accel_speed, Some(-0.5));
        assert_eq!(resolved_mouse.accel_profile, Some(AccelProfileConfig::Flat));
        assert_eq!(resolved_mouse.left_handed, Some(true));
        assert_eq!(resolved_mouse.tap, None);
    }

    #[test]
    fn input_config_rejects_invalid_accel_speed_and_empty_device_match() {
        let xkb = Xkb::new();
        let err = RuntimeConfig::parse_for_test(
            "input {\n    touchpad {\n        accel-speed 1.5\n    }\n}\n",
            &xkb,
        )
        .unwrap_err();
        assert!(err.to_string().contains("accel_speed"), "{err:#}");

        let err = RuntimeConfig::parse_for_test(
            "input {\n    device {\n        tap #false\n    }\n}\n",
            &xkb,
        )
        .unwrap_err();
        assert!(err.to_string().contains("input.device[0]"), "{err:#}");
    }

    #[test]
    fn pointer_device_config_scroll_factor_and_smooth_scroll_overlay_and_eq() {
        let xkb = Xkb::new();
        let parsed = RuntimeConfig::parse_for_test(
            r#"
            input {
                mouse {
                    scroll-factor 0.5
                    smooth-scroll #true
                }
                device name="Override Mouse" {
                    scroll-factor 2.5
                    smooth-scroll #false
                }
                device name="Partial Override Mouse" {
                    accel-speed -0.25
                }
            }
            "#,
            &xkb,
        )
        .unwrap();

        assert_eq!(parsed.input.mouse.scroll_factor, Some(0.5));
        assert_eq!(parsed.input.mouse.smooth_scroll, Some(true));

        let override_info = InputDeviceInfo {
            name: "Override Mouse".into(),
            sysname: "event4".into(),
            id_path: None,
        };
        let resolved_override = parsed.input.resolve_for_device(&override_info, false);
        assert_eq!(resolved_override.scroll_factor, Some(2.5));
        assert_eq!(resolved_override.smooth_scroll, Some(false));

        let partial_info = InputDeviceInfo {
            name: "Partial Override Mouse".into(),
            sysname: "event5".into(),
            id_path: None,
        };
        let resolved_partial = parsed.input.resolve_for_device(&partial_info, false);
        assert_eq!(resolved_partial.scroll_factor, Some(0.5));
        assert_eq!(resolved_partial.smooth_scroll, Some(true));

        let base = PointerDeviceConfig {
            scroll_factor: Some(0.5),
            smooth_scroll: Some(true),
            ..PointerDeviceConfig::default()
        };
        let same = PointerDeviceConfig {
            scroll_factor: Some(0.5),
            smooth_scroll: Some(true),
            ..PointerDeviceConfig::default()
        };
        let diff_factor = PointerDeviceConfig {
            scroll_factor: Some(0.75),
            smooth_scroll: Some(true),
            ..PointerDeviceConfig::default()
        };
        let diff_smooth = PointerDeviceConfig {
            scroll_factor: Some(0.5),
            smooth_scroll: Some(false),
            ..PointerDeviceConfig::default()
        };
        assert_eq!(base, same);
        assert_ne!(base, diff_factor);
        assert_ne!(base, diff_smooth);

        let overlaid_none = base.overlay(&PointerDeviceConfig::default());
        assert_eq!(overlaid_none, base);

        let overlaid_both = base.overlay(&PointerDeviceConfig {
            scroll_factor: Some(1.5),
            smooth_scroll: Some(false),
            ..PointerDeviceConfig::default()
        });
        assert_eq!(overlaid_both.scroll_factor, Some(1.5));
        assert_eq!(overlaid_both.smooth_scroll, Some(false));

        for invalid in [0.0, -1.0, 25.0, f64::NAN, f64::INFINITY] {
            let file = PointerDeviceConfigFile {
                scroll_factor: Some(invalid),
                ..PointerDeviceConfigFile::default()
            };
            let err = parse_pointer_device_config("input.mouse", file).unwrap_err();
            assert!(err.to_string().contains("scroll_factor"), "{err:#}");
        }
    }

    #[test]
    fn input_keyboard_config_parses_valid_and_rejects_invalid() {
        let xkb = Xkb::new();

        // Defaults
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.input.keyboard, KeyboardConfig::default());
        assert_eq!(defaults.input.keyboard.layout, "us");
        assert_eq!(defaults.input.keyboard.variant, "");
        assert_eq!(defaults.input.keyboard.options, "");
        assert_eq!(defaults.input.keyboard.repeat_rate, 25);
        assert_eq!(defaults.input.keyboard.repeat_delay, 250);

        // Valid custom values (including trimming whitespace)
        let parsed = RuntimeConfig::parse_for_test(
            r#"
            input {
                keyboard {
                    layout " fr,us "
                    variant " oss, "
                    options " ctrl:nocaps,grp:alt_shift_toggle "
                    repeat-rate 40
                    repeat-delay 300
                }
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(parsed.input.keyboard.layout, "fr,us");
        assert_eq!(parsed.input.keyboard.variant, "oss,");
        assert_eq!(parsed.input.keyboard.options, "ctrl:nocaps,grp:alt_shift_toggle");
        assert_eq!(parsed.input.keyboard.repeat_rate, 40);
        assert_eq!(parsed.input.keyboard.repeat_delay, 300);

        // Strict rejections
        for (kdl, expected) in [
            ("input {\n    keyboard {\n        layout \"   \"\n    }\n}\n", "layout"),
            ("input {\n    keyboard {\n        layout \"us\\u{0}\"\n    }\n}\n", "NUL"),
            ("input {\n    keyboard {\n        variant \"alt\\u{0}\"\n    }\n}\n", "NUL"),
            ("input {\n    keyboard {\n        options \"ctrl:nocaps\\u{0}\"\n    }\n}\n", "NUL"),
            ("input {\n    keyboard {\n        repeat-rate 0\n    }\n}\n", "repeat-rate"),
            ("input {\n    keyboard {\n        repeat-rate 999\n    }\n}\n", "repeat-rate"),
            ("input {\n    keyboard {\n        repeat-delay 49\n    }\n}\n", "repeat-delay"),
            ("input {\n    keyboard {\n        repeat-delay 5001\n    }\n}\n", "repeat-delay"),
            ("input {\n    keyboard {\n        unknown \"x\"\n    }\n}\n", "unknown"),
            (
                "input {\n    keyboard {\n        layout \"us\"\n        layout \"fr\"\n    }\n}\n",
                "duplicate",
            ),
        ] {
            let err = RuntimeConfig::parse_for_test(kdl, &xkb).unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "expected `{expected}` in error for `{kdl}`: {err:#}"
            );
        }

        // Permissive loader: falls back to KeyboardConfig::default() and records error
        for invalid_kdl in [
            "input {\n    keyboard {\n        repeat-rate 0\n    }\n}\n",
            "input {\n    keyboard {\n        repeat-rate 999\n    }\n}\n",
            "input {\n    keyboard {\n        layout \"\"\n    }\n}\n",
        ] {
            let (parsed_file, _inc, parse_errors) =
                crate::kdl_config::parse_config_file_with_base_permissive(
                    Path::new("config.kdl"),
                    invalid_kdl,
                )
                .unwrap();
            assert!(parse_errors.is_empty(), "{parse_errors:?}");
            let (cfg, compile_errors) =
                RuntimeConfig::compile_permissive(PathBuf::from("config.kdl"), parsed_file, &xkb);
            assert_eq!(compile_errors.len(), 1, "{compile_errors:?}");
            assert_eq!(cfg.input.keyboard, KeyboardConfig::default());
        }
    }

    #[test]
    fn workspaces_config_defaults_overrides_validation_and_reload() {
        let xkb = Xkb::new();
        let defaults = RuntimeConfig::default();
        assert_eq!(defaults.general.workspaces, DEFAULT_WORKSPACES_PER_OUTPUT);
        assert_eq!(defaults.general.workspaces, 10);
        assert_eq!(defaults.output_workspaces("DP-1"), 10);
        assert_eq!(defaults.output_workspaces_entry("DP-1"), None);

        let parsed = RuntimeConfig::parse_for_test(
            r#"
            general {
                workspaces 6
            }
            output "DP-1" {
                workspaces 8
            }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(parsed.general.workspaces, 6);
        assert_eq!(parsed.output_workspaces("DP-1"), 8);
        assert_eq!(parsed.output_workspaces_entry("DP-1"), Some(8));
        assert_eq!(parsed.output_workspaces("eDP-1"), 6);

        assert!(RuntimeConfig::parse_for_test("general { workspaces 0; }\n", &xkb).is_err());
        assert!(RuntimeConfig::parse_for_test("general { workspaces 33; }\n", &xkb).is_err());
        assert!(RuntimeConfig::parse_for_test("output \"DP-1\" { workspaces 0; }\n", &xkb).is_err());

        let dir = std::env::temp_dir()
            .join(format!("tema-workspaces-reload-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.kdl");
        fs::write(&path, "general { workspaces 6; }\n").unwrap();

        let initial = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = crate::test_support::state_for_tests_with_config(initial);
        let output_id = state.insert_output(crate::test_support::test_output_with_crtc_name(
            crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
        ));
        // Default test output name is "HDMI-A-1", which inherits general.workspaces (6).
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        assert_eq!(state.workspace_groups[group_id].workspaces.len(), 6);

        // Reload to grow from 6 -> 9.
        let mut dispatcher = Dispatcher::default();
        fs::write(&path, "general { workspaces 9; }\n").unwrap();
        assert!(
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap()
        );
        assert_eq!(state.workspace_groups[group_id].workspaces.len(), 9);

        // Activate workspace 9 (empty), then shrink to 5: active trailing workspace switches
        // to workspace 5 and empty trailing workspaces 6..=9 are pruned.
        let ws9 = state.workspace_groups[group_id].workspaces[8];
        assert!(state.activate_workspace(ws9));
        fs::write(&path, "general { workspaces 5; }\n").unwrap();
        assert!(
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap()
        );
        assert_eq!(state.workspace_groups[group_id].workspaces.len(), 5);
        assert_eq!(
            state.workspace_groups[group_id].active_workspace,
            Some(state.workspace_groups[group_id].workspaces[4])
        );

        // Put a surface on workspace 4, then shrink to 2 via per-output override:
        // pruning stops at occupied workspace 4.
        let ws4 = state.workspace_groups[group_id].workspaces[3];
        let fake_surface = crate::clients::Resolved::new(
            crate::clients::ClientId::from_raw(1),
            crate::protocol_generated::WlSurfaceId::from(999u32),
            crate::state::ObjectId::from(0usize),
        );
        state.workspaces[ws4].root_surfaces.insert(fake_surface);
        let output_name = state.outputs[output_id].name.clone();
        fs::write(&path, format!("output \"{output_name}\" {{ workspaces 2; }}\n")).unwrap();
        assert!(
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap()
        );
        assert_eq!(state.workspace_groups[group_id].workspaces.len(), 4);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn alt_shift_tab_normalizes_iso_left_tab_and_returns_trigger_modifiers() {
        let xkb = Xkb::new();
        let config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Alt+Tab" { window-switcher-next; }
                "Alt+Shift+Tab" { window-switcher-prev; }
            }
            "#,
            &xkb,
        )
        .unwrap();

        let alt_mask = parse_modifier_mask(&["Alt"], xkb.keymap()).unwrap();
        let alt_shift_mask = parse_modifier_mask(&["Alt", "Shift"], xkb.keymap()).unwrap();

        assert_eq!(
            normalize_binding_keysym(xkb::Keysym::from(xkb::keysyms::KEY_ISO_Left_Tab)),
            xkb::Keysym::from(xkb::keysyms::KEY_Tab)
        );
        assert_eq!(
            normalize_binding_keysym(xkb::Keysym::from(xkb::keysyms::KEY_Return)),
            xkb::Keysym::from(xkb::keysyms::KEY_Return)
        );

        let mut keyboard = xkb.create_keyboard_state();
        // Press LeftAlt (evdev 56) + Tab (evdev 15).
        keyboard.update_key(56, true);
        assert_eq!(
            config.binding_match_for_key(&keyboard, 15),
            Some((CompositorAction::WindowSwitcherNext, alt_mask))
        );
        assert_eq!(
            config.binding_for_key(&keyboard, 15),
            Some(CompositorAction::WindowSwitcherNext)
        );

        // Also press LeftShift (evdev 42): xkb produces KEY_ISO_Left_Tab for Tab.
        keyboard.update_key(42, true);
        assert_eq!(keyboard.key_get_one_sym(15).raw(), xkb::keysyms::KEY_ISO_Left_Tab);
        assert_eq!(
            config.binding_match_for_key(&keyboard, 15),
            Some((CompositorAction::WindowSwitcherPrev, alt_shift_mask))
        );
        assert_eq!(
            config.binding_for_key(&keyboard, 15),
            Some(CompositorAction::WindowSwitcherPrev)
        );

        // Non-existent keycode returns KEY_NoSymbol -> None.
        assert_eq!(config.binding_match_for_key(&keyboard, u32::MAX - 16), None);
    }

    #[test]
    fn load_initial_saves_snapshot_and_falls_back_on_syntax_error() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        let snap = temp_dir
            .to_path_buf()
            .join("state/tema/last-good-config.kdl");
        fs::write(
            &path,
            r#"
            general {
                outer-gap 12
            }

            binds {
                "Super+Return" { spawn "alacritty"; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let (config, errors) = RuntimeConfig::load_initial_from_paths(&path, Some(&snap), &xkb);
        assert!(errors.is_empty(), "expected no errors on clean load, got {errors:?}");
        assert!(snap.exists(), "expected snapshot file to be created");
        assert_eq!(config.general.outer_gap, 12);
        assert_eq!(config.bindings.len(), 1);
        assert_eq!(config.path(), path);

        // Overwrite primary config with broken KDL syntax.
        fs::write(&path, "general { outer-gap 12\n").unwrap();
        let (fallback, errors) = RuntimeConfig::load_initial_from_paths(&path, Some(&snap), &xkb);
        assert!(!errors.is_empty(), "expected syntax error to be recorded");
        assert_eq!(fallback.general.outer_gap, 12);
        assert_eq!(fallback.bindings.len(), 1);
        assert_eq!(fallback.bindings[0].trigger.description, "Super+Return");
        assert_eq!(fallback.path(), path);
    }

    #[test]
    fn reload_failure_populates_state_config_errors_and_clean_reload_clears_them() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        let valid = r#"
            general {
                outer-gap 10
            }

            binds {
                "Super+Escape" { quit; }
            }
        "#;
        fs::write(&path, valid).unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        // Break config.kdl and reload: returns Err, populates config_errors, retains previous config.
        fs::write(&path, "general { outer-gap 99\n").unwrap();
        let err = reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding);
        assert!(err.is_err());
        assert!(!state.config_errors.is_empty());
        assert!(state
            .ipc_dirty_topics
            .contains(crate::ipc::TopicMask::CONFIG_ERRORS));
        assert_eq!(state.config.general.outer_gap, 10);
        assert_eq!(state.config.bindings.len(), 1);

        // Fix config.kdl and reload: returns Ok, clears config_errors, marks IPC dirty.
        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();
        fs::write(&path, "general { outer-gap 20; }\nbinds { \"Super+Escape\" { quit; } }\n")
            .unwrap();
        reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        assert!(state.config_errors.is_empty());
        assert!(state
            .ipc_dirty_topics
            .contains(crate::ipc::TopicMask::CONFIG_ERRORS));
        assert_eq!(state.config.general.outer_gap, 20);
    }

    #[test]
    fn permissive_startup_keeps_valid_bindings_and_settings_despite_errors() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        let snap = temp_dir
            .to_path_buf()
            .join("state/tema/last-good-config.kdl");
        fs::write(
            &path,
            r#"
            general {
                outer-gap 16
                bogus-key 999
            }

            binds {
                "Super+Return" { spawn "alacritty"; }
                "Super+BogusKey" { quit; }
            }

            mystery {
                foo 1
            }

            xwayland {
                scaling-mode "invalid"
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let (config, errors) = RuntimeConfig::load_initial_from_paths(&path, Some(&snap), &xkb);
        assert_eq!(config.general.outer_gap, 16);
        assert_eq!(config.bindings.len(), 1);
        assert_eq!(config.bindings[0].trigger.description, "Super+Return");
        assert!(
            errors.len() >= 4,
            "expected at least 4 collected errors, got {}: {errors:?}",
            errors.len()
        );
        assert!(!snap.exists(), "snapshot must not be written when errors exist");
    }

    #[test]
    fn permissive_startup_skips_broken_include_and_keeps_root() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        let broken_inc = temp_dir.to_path_buf().join("broken.kdl");
        fs::write(&broken_inc, "general { outer-gap 12\n").unwrap();
        fs::write(
            &path,
            r#"
            include "broken.kdl"
            general {
                inner-gap 8
            }
            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let (config, errors) = RuntimeConfig::load_initial_from_paths(&path, None, &xkb);
        assert_eq!(config.general.inner_gap, 8);
        assert_eq!(config.bindings.len(), 1);
        assert_eq!(config.bindings[0].trigger.description, "Super+Escape");
        assert!(config.included_paths().contains(&broken_inc));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("broken.kdl") || e.contains("failed to parse")),
            "expected include parse error in {errors:?}"
        );
    }

    #[test]
    fn strict_reload_collects_all_errors_without_applying_partial_config() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            general {
                outer-gap 10
            }
            binds {
                "Super+Escape" { quit; }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = state_for_tests_with_config(config);
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        fs::write(
            &path,
            r#"
            general {
                outer-gap 40
                bogus-setting 1
            }
            xwayland {
                scaling-mode "invalid"
            }
            "#,
        )
        .unwrap();

        let res = reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding);
        assert!(res.is_err());
        assert_eq!(state.config.general.outer_gap, 10);
        assert_eq!(state.config.bindings.len(), 1);
        assert!(
            state.config_errors.len() >= 2,
            "expected >= 2 reload errors, got {:?}",
            state.config_errors
        );
        assert!(state
            .ipc_dirty_topics
            .contains(crate::ipc::TopicMask::CONFIG_ERRORS));
    }

    #[test]
    fn compile_permissive_invalid_action_does_not_poison_alias_binding() {
        let xkb = Xkb::new();
        let input = r#"
            binds {
                "Super+Enter" { spawn ""; }
                "Super+Return" { quit; }
            }
            gestures {
                "swipe:3:left" { spawn ""; }
            }
        "#;
        let (parsed, _inc, parse_errors) =
            crate::kdl_config::parse_config_file_with_base_permissive(
                Path::new("config.kdl"),
                input,
            )
            .unwrap();
        assert!(parse_errors.is_empty());
        let (cfg, errors) =
            RuntimeConfig::compile_permissive(PathBuf::from("config.kdl"), parsed, &xkb);
        assert_eq!(cfg.bindings.len(), 1);
        assert_eq!(cfg.bindings[0].trigger.description, "Super+Return");
        assert!(cfg.gesture_bindings.is_empty());
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn compile_permissive_output_color_and_touchpad_tap_defaults() {
        let xkb = Xkb::new();
        let input = r#"
            output "DP-1" {
                color {
                    mode "invalid"
                }
            }
            output "HDMI-A-1" {
                color {
                    mode "hdr"
                    bitdepth 10
                }
            }
            input {
                touchpad {
                    accel-speed 5.0
                }
            }
        "#;
        let (parsed, _inc, parse_errors) =
            crate::kdl_config::parse_config_file_with_base_permissive(
                Path::new("config.kdl"),
                input,
            )
            .unwrap();
        assert!(parse_errors.is_empty());
        let (cfg, errors) =
            RuntimeConfig::compile_permissive(PathBuf::from("config.kdl"), parsed, &xkb);
        assert_eq!(errors.len(), 2);
        assert_eq!(cfg.output_color("DP-1"), OutputColorConfig::DEFAULT);
        assert_eq!(cfg.output_color("HDMI-A-1").mode, OutputColorMode::Hdr);
        assert_eq!(cfg.output_color("HDMI-A-1").bitdepth, 10);
        assert_eq!(cfg.input.touchpad.tap, Some(true));
    }

    #[test]
    fn permissive_startup_keeps_valid_window_rules_when_one_rule_is_invalid() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            window-rule {
                match app-id="tema-settings"
                mode "floating"
                center #true
                size 900 640
            }
            window-rule {
                match app-id="broken"
                size 0 100
            }
            window-rule {
                match title="*Picture-in-Picture*"
                mode "floating"
                workspace 3 follow=#true
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let (cfg, errors) = RuntimeConfig::load_initial_from_paths(&path, None, &xkb);
        assert_eq!(errors.len(), 1, "expected 1 error, got {errors:?}");
        assert_eq!(
            cfg.window_rules,
            vec![
                WindowRule {
                    app_id: Some("tema-settings".to_string()),
                    title: None,
                    mode: Some(WindowRuleMode::Floating),
                    center: Some(true),
                    size: Some((900, 640)),
                    workspace: None,
                    workspace_layout: None,
                },
                WindowRule {
                    app_id: None,
                    title: Some("*Picture-in-Picture*".to_string()),
                    mode: Some(WindowRuleMode::Floating),
                    center: None,
                    size: None,
                    workspace: Some(WindowRuleWorkspace { index: 3, follow: true }),
                    workspace_layout: None,
                },
            ]
        );
    }

    #[test]
    fn output_mode_position_and_enabled_parse_valid_and_reject_invalid() {
        let xkb = Xkb::new();

        // Direct mode string parser coverage.
        assert_eq!(
            parse_output_mode_str("2560x1440").unwrap(),
            OutputModeConfig { width: 2560, height: 1440, refresh_mhz: None }
        );
        assert_eq!(
            parse_output_mode_str(" 2560X1440@144 ").unwrap(),
            OutputModeConfig { width: 2560, height: 1440, refresh_mhz: Some(144_000) }
        );
        assert_eq!(
            parse_output_mode_str("2560x1440@143.998").unwrap(),
            OutputModeConfig { width: 2560, height: 1440, refresh_mhz: Some(143_998) }
        );
        for bad_mode in [
            "",
            "1920",
            "0x1080",
            "1920x0",
            "-1920x1080",
            "1920x1080@",
            "1920x1080@0",
            "1920x1080@-60",
            "1920x1080@1000.1",
            "1920x1080@abc",
            "1920x1080@NaN",
            "1920x1080@inf",
        ] {
            assert!(
                parse_output_mode_str(bad_mode).is_err(),
                "expected `{bad_mode}` to be rejected"
            );
        }

        // Strict compilation with named and positional coordinates, refresh rates, and enabled.
        let valid_kdl = r#"
            output "DP-1" {
                mode "2560x1440@143.998"
                position x=1920 y=0
                enabled #true
            }
            output "DP-2" {
                mode "2560x1440"
                position -1920 100
                enabled #false
            }
            output "HDMI-A-1" {
                mode "1920x1080@144"
                position 16777216 -16777216
            }
        "#;
        let cfg = RuntimeConfig::parse_for_test(valid_kdl, &xkb).expect("valid config");
        assert_eq!(
            cfg.output_mode("DP-1"),
            Some(OutputModeConfig { width: 2560, height: 1440, refresh_mhz: Some(143_998) })
        );
        assert_eq!(cfg.output_position("DP-1"), Some((1920, 0)));
        assert_eq!(cfg.output_enabled("DP-1"), Some(true));

        assert_eq!(
            cfg.output_mode("DP-2"),
            Some(OutputModeConfig { width: 2560, height: 1440, refresh_mhz: None })
        );
        assert_eq!(cfg.output_position("DP-2"), Some((-1920, 100)));
        assert_eq!(cfg.output_enabled("DP-2"), Some(false));

        assert_eq!(
            cfg.output_mode("HDMI-A-1"),
            Some(OutputModeConfig { width: 1920, height: 1080, refresh_mhz: Some(144_000) })
        );
        assert_eq!(cfg.output_position("HDMI-A-1"), Some((1 << 24, -(1 << 24))));
        assert_eq!(cfg.output_enabled("HDMI-A-1"), None);
        assert_eq!(cfg.output_mode("missing"), None);
        assert_eq!(cfg.output_position("missing"), None);
        assert_eq!(cfg.output_enabled("missing"), None);

        // Strict rejections for invalid mode / position / enabled.
        for bad_kdl in [
            r#"output "DP-1" { mode "1920"; }"#,
            r#"output "DP-1" { mode "0x1080"; }"#,
            r#"output "DP-1" { mode "1920x1080@0"; }"#,
            r#"output "DP-1" { mode "1920x1080@abc"; }"#,
            r#"output "DP-1" { mode 1920; }"#,
            r#"output "DP-1" { position; }"#,
            r#"output "DP-1" { position 0; }"#,
            r#"output "DP-1" { position 0 0 0; }"#,
            r#"output "DP-1" { position 0 y=0; }"#,
            r#"output "DP-1" { position x=0; }"#,
            r#"output "DP-1" { position y=0; }"#,
            r#"output "DP-1" { position x=0 x=1 y=0; }"#,
            r#"output "DP-1" { position x=0 y=0 z=1; }"#,
            r#"output "DP-1" { position x=0 y=0 { extra; }; }"#,
            r#"output "DP-1" { position 0 0 { extra; }; }"#,
            r#"output "DP-1" { position 16777217 0; }"#,
            r#"output "DP-1" { position 0 -16777217; }"#,
            r#"output "DP-1" { position x=16777217 y=0; }"#,
            r#"output "DP-1" { position "0" "0"; }"#,
            r#"output "DP-1" { enabled "false"; }"#,
            r#"output "DP-1" { enabled 0; }"#,
        ] {
            assert!(
                RuntimeConfig::parse_for_test(bad_kdl, &xkb).is_err(),
                "expected strict parse failure for: {bad_kdl}"
            );
        }

        // Permissive loader records errors without dropping valid sibling fields/outputs.
        let mixed_kdl = r#"
            output "DP-1" {
                mode "invalid-mode"
                position 0 0
                enabled #false
            }
            output "DP-2" {
                mode "2560x1440@144"
                position 0 y=0
                enabled #true
            }
            output "HDMI-A-1" {
                mode "2560x1440"
                position x=2560 y=0
                enabled "nope"
            }
        "#;
        let (parsed, _inc, mut errors) = crate::kdl_config::parse_config_file_with_base_permissive(
            Path::new("config.kdl"),
            mixed_kdl,
        )
        .expect("KDL syntax is valid");
        let (perm_cfg, compile_errors) =
            RuntimeConfig::compile_permissive(PathBuf::from("config.kdl"), parsed, &xkb);
        errors.extend(compile_errors);

        assert_eq!(errors.len(), 3, "expected 3 permissive errors, got {errors:?}");
        assert_eq!(perm_cfg.output_mode("DP-1"), None);
        assert_eq!(perm_cfg.output_position("DP-1"), Some((0, 0)));
        assert_eq!(perm_cfg.output_enabled("DP-1"), Some(false));

        assert_eq!(
            perm_cfg.output_mode("DP-2"),
            Some(OutputModeConfig { width: 2560, height: 1440, refresh_mhz: Some(144_000) })
        );
        assert_eq!(perm_cfg.output_position("DP-2"), None);
        assert_eq!(perm_cfg.output_enabled("DP-2"), Some(true));

        assert_eq!(
            perm_cfg.output_mode("HDMI-A-1"),
            Some(OutputModeConfig { width: 2560, height: 1440, refresh_mhz: None })
        );
        assert_eq!(perm_cfg.output_position("HDMI-A-1"), Some((2560, 0)));
        assert_eq!(perm_cfg.output_enabled("HDMI-A-1"), None);
    }

    #[test]
    fn build_output_head_requests_from_config_skips_unchanged_and_targets_changed_outputs() {
        use crate::{
            output_management::{HeadRequest, HeadSettings, ModeRequest},
            state::{BackendOutputRef, DrmId},
            test_support::test_output,
        };

        let xkb = Xkb::new();
        let initial_kdl = r#"
            output "DP-1" {
                mode "1920x1080@60"
                position 0 0
                enabled #true
            }
            output "HDMI-A-1" {
                mode "2560x1440@144"
                position 1920 0
                enabled #true
            }
        "#;
        let prev = RuntimeConfig::parse_for_test(initial_kdl, &xkb).unwrap();
        let mut state = state_for_tests_with_config(prev.clone());
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let dp = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let hdmi = state.insert_output(test_output(backend, 2, 1920, 0, 2560, 1440, "HDMI-A-1"));

        // 1. Unchanged config produces empty requests (preserving runtime overrides).
        let same_next = RuntimeConfig::parse_for_test(initial_kdl, &xkb).unwrap();
        assert!(build_output_head_requests_from_config(&state, &prev, &same_next).is_empty());

        // 2. Changing mode / position / enabled on DP-1 targets DP-1 with scale/VRR/transform = None,
        //    while unchanged HDMI-A-1 keeps mode: None, position: None, enabled: o.enabled.
        let changed_dp_kdl = r#"
            output "DP-1" {
                mode "2560x1440"
                position 2560 0
                enabled #true
            }
            output "HDMI-A-1" {
                mode "2560x1440@144"
                position 1920 0
                enabled #true
            }
        "#;
        let next = RuntimeConfig::parse_for_test(changed_dp_kdl, &xkb).unwrap();
        let requests = build_output_head_requests_from_config(&state, &prev, &next);
        assert_eq!(
            requests,
            vec![
                HeadRequest {
                    output_id: dp,
                    enabled: true,
                    settings: HeadSettings {
                        mode: Some(ModeRequest::Custom {
                            width: 2560,
                            height: 1440,
                            refresh_millihz: 0,
                        }),
                        position: Some((2560, 0)),
                        transform: None,
                        scale: None,
                        adaptive_sync: None,
                    },
                },
                HeadRequest {
                    output_id: hdmi,
                    enabled: true,
                    settings: HeadSettings {
                        mode: None,
                        position: None,
                        transform: None,
                        scale: None,
                        adaptive_sync: None,
                    },
                },
            ]
        );

        // Changing enabled to #false on DP-1 sets enabled: false and leaves mode/position as None.
        let disable_dp_kdl = r#"
            output "DP-1" {
                mode "1920x1080@60"
                position 0 0
                enabled #false
            }
            output "HDMI-A-1" {
                mode "2560x1440@144"
                position 1920 0
                enabled #true
            }
        "#;
        let disable_next = RuntimeConfig::parse_for_test(disable_dp_kdl, &xkb).unwrap();
        let disable_requests = build_output_head_requests_from_config(&state, &prev, &disable_next);
        assert_eq!(
            disable_requests[0],
            HeadRequest {
                output_id: dp,
                enabled: false,
                settings: HeadSettings {
                    mode: None,
                    position: None,
                    transform: None,
                    scale: None,
                    adaptive_sync: None,
                },
            }
        );

        // 3. Setting `enabled #true` on a disconnected output (`!enabled && !management.disabled`)
        //    keeps `enabled: false`.
        let dp3 = state.insert_output(test_output(backend, 3, 0, 0, 1920, 1080, "DP-3"));
        state.outputs[dp3].enabled = false;
        state.outputs[dp3].management.disabled = false;
        let enable_dp3_kdl = r#"
            output "DP-1" {
                mode "1920x1080@60"
                position 0 0
                enabled #true
            }
            output "HDMI-A-1" {
                mode "2560x1440@144"
                position 1920 0
                enabled #true
            }
            output "DP-3" {
                mode "1920x1080@60"
                position 0 0
                enabled #true
            }
        "#;
        let enable_dp3_next = RuntimeConfig::parse_for_test(enable_dp3_kdl, &xkb).unwrap();
        let dp3_requests = build_output_head_requests_from_config(&state, &prev, &enable_dp3_next);
        let dp3_req = dp3_requests
            .iter()
            .find(|r| r.output_id == dp3)
            .expect("DP-3 request");
        assert!(!dp3_req.enabled);
        assert_eq!(dp3_req.settings, HeadSettings::default());

        // Contrast: a client-disabled output (`!enabled && management.disabled`) can be re-enabled.
        state.outputs[dp3].management.disabled = true;
        let dp3_reenable_requests =
            build_output_head_requests_from_config(&state, &prev, &enable_dp3_next);
        let dp3_reenable_req = dp3_reenable_requests
            .iter()
            .find(|r| r.output_id == dp3)
            .expect("DP-3 request");
        assert!(dp3_reenable_req.enabled);
        assert_eq!(
            dp3_reenable_req.settings,
            HeadSettings {
                mode: Some(ModeRequest::Custom {
                    width: 1920,
                    height: 1080,
                    refresh_millihz: 60_000,
                }),
                position: Some((0, 0)),
                transform: None,
                scale: None,
                adaptive_sync: None,
            }
        );
    }

    #[test]
    fn default_cursor_theme_is_tema_and_omits_xcursor_theme_env() {
        assert_eq!(GeneralConfig::default_cursor_theme(), "tema");

        let xkb = Xkb::new();
        let defaults = RuntimeConfig::parse_for_test("", &xkb).unwrap();
        assert_eq!(defaults.general.cursor_theme, "tema");
        assert_eq!(defaults.general.shell_theme_preset, ShellThemePreset::ClearNavy);

        let mut dispatcher = Dispatcher::default();
        dispatch_cursor_environment(&defaults.general, &mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<ProcessManagerAction>();
        assert!(actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::SetEnv { key, value: Some(v) }
                if key == "XCURSOR_SIZE" && v == "24"
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::SetEnv { key, .. } if key == "XCURSOR_THEME"
        )));
        assert!(actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::ExportEnv { vars }
                if vars == &[("XCURSOR_SIZE".to_string(), "24".to_string())]
        )));

        let mut custom = defaults.general.clone();
        custom.cursor_theme = "Bibata".to_string();
        let mut custom_dispatcher = Dispatcher::default();
        dispatch_cursor_environment(&custom, &mut custom_dispatcher);
        let custom_actions = custom_dispatcher.test_take_queued_actions::<ProcessManagerAction>();
        assert!(custom_actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::SetEnv { key, value: Some(v) }
                if key == "XCURSOR_THEME" && v == "Bibata"
        )));
        assert!(custom_actions.iter().any(|action| matches!(
            action,
            ProcessManagerAction::ExportEnv { vars }
                if vars.iter().any(|(k, v)| k == "XCURSOR_SIZE" && v == "24")
                    && vars.iter().any(|(k, v)| k == "XCURSOR_THEME" && v == "Bibata")
        )));
    }

    #[test]
    fn manual_toggle_monocle_clears_rule_monocle_auto_revert() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = active_workspace_for_seat(&state, crate::seats::SeatId::SEAT0).unwrap();
        let mut dispatcher = Dispatcher::default();

        let s1 = add_root(&mut state, 41);
        place_tiled(&mut state, s1);
        state.managed_window_mut(s1).unwrap().mapped = true;
        let w1 = state.window_for_root(s1).unwrap();

        crate::window_rules::apply_workspace_layout_rule(
            &mut state,
            &mut dispatcher,
            w1,
            crate::window_rules::WorkspaceRuleLayout::Monocle,
        );
        {
            let layout = &state.workspaces.try_get(workspace_id).unwrap().layout;
            assert!(layout.monocle);
            assert!(layout.monocle_rule_windows.contains(&w1));
        }

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        {
            let layout = &state.workspaces.try_get(workspace_id).unwrap().layout;
            assert!(!layout.monocle);
            assert!(layout.monocle_rule_windows.is_empty());
        }

        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::ToggleMonocle,
        );
        {
            let layout = &mut state.workspaces.try_get_mut(workspace_id).unwrap().layout;
            assert!(layout.monocle);
            assert!(layout.monocle_rule_windows.is_empty());
            assert!(!layout.release_rule_monocle_window(w1));
            assert!(layout.monocle);
        }
    }
}
