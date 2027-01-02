//! Newline-delimited JSON shared by the compositor and `temactl`.
//!
//! One JSON object per line, UTF-8, `\n` terminated. `serde_json` escapes
//! newlines inside strings, so a line is always one message. Field order is
//! the order declared on each type.

use std::{env, path::PathBuf};

use serde::{Deserialize, Serialize};

/// Protocol version. Bump it only for a breaking change.
pub const PROTOCOL_VERSION: u32 = 1;

/// Environment variable that overrides [`socket_path`].
pub const SOCKET_ENV: &str = "TEMA_SOCK";

/// Wayland display this socket belongs to. Must stay equal to
/// `clients::WAYLAND_DISPLAY_NAME`; `ipc` tests check that.
pub const DISPLAY_NAME: &str = "tema-0";

/// Longest accepted line, not counting the `\n` or a single trailing `\r`.
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum Request {
    Version,
    Info,
    Outputs,
    Workspaces,
    Windows,
    FocusedWindow {
        /// Seat name. Absent or null is seat0.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seat: Option<String>,
    },
    SwitchWorkspace {
        index: u32,
    },
    FocusWindow {
        id: u64,
    },
    WaitWindow {
        id: u64,
    },
    KillWindow {
        id: u64,
    },
    Subscribe {
        events: Vec<Topic>,
    },
    WindowIcon {
        id: u64,
        #[serde(default = "default_icon_size")]
        size: u32,
        #[serde(default = "one")]
        scale: u32,
    },
    /// Turn outputs on or off (DPMS). `output` absent or null is every enabled output.
    SetOutputPower {
        #[serde(default)]
        output: Option<String>,
        on: bool,
    },
    Seats,
    /// Move input devices to a seat. `device` is a sysname ("event7"), else
    /// every device with that libinput name. An unknown seat is created.
    MoveDevice {
        device: String,
        seat: String,
    },
    GetNightLight,
    SetNightLight {
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        temperature: Option<u32>,
        #[serde(default)]
        brightness: Option<f32>,
    },
    ToggleNightLight,
    ConfigErrors,
    CreateVirtualOutput {
        #[serde(default)]
        name: Option<String>,
        width: i32,
        height: i32,
        #[serde(default)]
        refresh_mhz: Option<i32>,
        #[serde(default)]
        scale: Option<f64>,
    },
    RemoveVirtualOutput {
        name: String,
    },
    /// Mirror `output` from `source`, or stop mirroring when `source` is absent/null.
    SetOutputMirror {
        output: String,
        #[serde(default)]
        source: Option<String>,
    },
    /// Transiently enable or disable an output without modifying `config.kdl`.
    SetOutputEnabled {
        output: String,
        enabled: bool,
    },
    RegisterGlobalShortcuts {
        session_id: String,
        shortcuts: Vec<GlobalShortcutSpec>,
    },
    UnregisterGlobalShortcuts {
        session_id: String,
    },
    ToggleMonocle {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    CycleMonocle {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reverse: bool,
    },
    PresentationStats,
    ForceFullRedraw {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    FocusOutput {
        output: String,
    },
    SetConfigOverride {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kdl: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalShortcutSpec {
    pub id: String,
    pub trigger: String,
}

fn default_icon_size() -> u32 {
    32
}

fn powered_default() -> bool {
    true
}

fn one() -> u32 {
    1
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn default_content_type() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    FocusedWindow,
    Windows,
    Workspaces,
    Outputs,
    NightLight,
    ConfigErrors,
    Bell,
    WindowSwitcher,
    Anr,
    SessionLock,
    GlobalShortcuts,
    KeyboardState,
    PresentationStats,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Ok(Response),
    Error(String),
}

/// Externally tagged. The `Subscribed` unit variant is the JSON string
/// `"subscribed"`, so a reply is `{"ok":"subscribed"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    Version(Version),
    Info(SystemInfo),
    Outputs(Vec<Output>),
    Workspaces(Vec<Workspace>),
    Windows(Vec<Window>),
    FocusedWindow(Option<Window>),
    Seats(Vec<Seat>),
    WindowIcon(WindowIcon),
    NightLight(NightLightInfo),
    ConfigErrors(Vec<String>),
    Subscribed,
    /// `set_output_power` was accepted.
    Done,
    VirtualOutputCreated {
        name: String,
    },
    PresentationStats(PresentationStatsSnapshot),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    FocusedWindow { window: Option<Window> },
    Windows { windows: Vec<Window> },
    Workspaces { workspaces: Vec<Workspace> },
    Outputs { outputs: Vec<Output> },
    NightLight(NightLightInfo),
    ConfigErrors { errors: Vec<String> },
    Bell { window: Option<u64> },
    WindowSwitcher(WindowSwitcherState),
    Anr { windows: Vec<AnrWindow> },
    SessionLock { locked: bool },
    GlobalShortcutActivated { session_id: String, shortcut_id: String, timestamp_ms: u64 },
    GlobalShortcutDeactivated { session_id: String, shortcut_id: String, timestamp_ms: u64 },
    KeyboardState(KeyboardStateInfo),
    PresentationStats(PresentationStatsSnapshot),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentationMode {
    #[default]
    Idle,
    Direct,
    Underlay,
    Overlay,
    Composited,
    CursorOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnderlayFlipKind {
    UnderlayOnly,
    OverlayOnly,
    Combined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    Vsync,
    Drr,
    Vrr,
    Async,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePlaneInfo {
    pub role: String, // "primary" | "overlay" | "cursor"
    pub id: u32,
    pub format: String, // e.g. "AR24", "XR24", "NV12"
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputPresentationStats {
    pub output: String,
    pub mode: PresentationMode,
    pub underlay_flip: Option<UnderlayFlipKind>,
    pub fallback_reason: Option<String>,
    pub fps: f32,
    pub zero_copy_pct: u8,
    pub refresh_hz: f32,
    pub sync_mode: SyncMode,
    pub build_ms: f32,
    pub gpu_ms: f32,
    pub kms_ms: f32,
    pub last_damage_pct: f32,
    pub fb_damage_clips: bool,
    pub active_planes: Vec<ActivePlaneInfo>,
    pub frametimes_ms: Vec<f32>, // newest-last, up to 60 samples
    #[serde(default)]
    pub safety_margin_us: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PresentationStatsSnapshot {
    pub outputs: Vec<OutputPresentationStats>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardStateInfo {
    pub seat: String,
    pub layout_index: u32,
    pub layout_name: String,
    pub caps_lock: bool,
    pub num_lock: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnrWindow {
    pub window_id: u64,
    pub app_id: String,
    pub title: String,
    pub pid: Option<u32>,
    pub xwayland: bool,
    #[serde(default)]
    pub snoozed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSwitcherState {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_id: Option<u64>,
    #[serde(default)]
    pub window_ids: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// 1-based workspace index active on the triggering seat when the switcher opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_workspace_index: Option<u32>,
    /// True when all workspaces are unlocked for Tab cycling (false = current workspace only).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_other_workspaces: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NightLightInfo {
    pub enabled: bool,
    pub temperature: u32,
    pub brightness: f32,
}

impl Default for NightLightInfo {
    fn default() -> Self {
        Self { enabled: false, temperature: 3_500, brightness: 1.0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub compositor: String,
    pub protocol: u32,
}

/// Who made a seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatOrigin {
    /// seat0.
    #[default]
    Default,
    /// A `[[seat]]` config table.
    Config,
    /// IPC `move_device` named an unknown seat.
    Ipc,
    /// ext-transient-seat (remote desktop).
    Transient,
}

impl SeatOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Config => "config",
            Self::Ipc => "ipc",
            Self::Transient => "transient",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seat {
    pub name: String,
    /// Absent in replies of compositors older than this field: `default`.
    #[serde(default)]
    pub origin: SeatOrigin,
    /// `WindowId` of this seat's focused window.
    pub focused_window: Option<u64>,
    pub devices: Vec<InputDevice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputDevice {
    pub name: String,
    pub sysname: String,
    pub id_path: Option<String>,
    pub pointer: bool,
    pub keyboard: bool,
}

/// `id` is `WindowId` as `u64` and stays stable while the window lives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace: Option<String>,
    pub output: Option<String>,
    pub floating: bool,
    pub fullscreen: bool,
    /// True when the window is in compositor-driven maximized (monocle) mode.
    /// Omitted when false for wire compatibility with older clients.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub maximized: bool,
    /// Absent on older clients. An empty protocol string is stored as `None`.
    #[serde(default)]
    pub tag: Option<String>,
    /// Absent on older clients. An empty protocol string is stored as `None`.
    #[serde(default)]
    pub description: Option<String>,
    /// Absent on older clients.
    #[serde(default)]
    pub icon: Option<WindowIconInfo>,
    /// Modal xdg dialog (`xdg_dialog_v1.set_modal` with a live parent). Absent on older clients.
    #[serde(default)]
    pub modal: bool,
    /// Absent on older clients. `None` unless the window's client is sandboxed.
    #[serde(default)]
    pub sandbox: Option<WindowSandbox>,
    /// `wp_content_type_v1` of the window's surface: "none", "photo", "video" or "game".
    /// Absent on older clients.
    #[serde(default = "default_content_type")]
    pub content_type: String,
    /// 1-based workspace index on the window's output group, if managed on a grouped workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_index: Option<u32>,
    /// `ext_foreign_toplevel_list_v1` stable identifier for this mapped window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_toplevel_id: Option<String>,
    /// Output-local logical content rectangle `(x, y, width, height)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<WindowRect>,
    /// True when the window is backed by Xwayland rather than native Wayland. Absent on older servers.
    #[serde(default)]
    pub xwayland: bool,
}

/// Output-local logical rectangle of a mapped window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowSandbox {
    pub engine: Option<String>,
    pub app_id: Option<String>,
    pub instance_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowIconInfo {
    pub name: Option<String>,
    pub sizes: Vec<IconSize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IconSize {
    pub size: u32,
    pub scale: u32,
}

/// One icon image. `data` is standard base64 of little-endian premultiplied BGRA.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowIcon {
    pub id: u64,
    pub name: Option<String>,
    pub size: Option<u32>,
    pub scale: Option<u32>,
    pub format: String,
    pub data: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    /// 1-based position in the workspace's group.
    pub index: u32,
    pub coordinates: Vec<u32>,
    pub outputs: Vec<String>,
    pub active: bool,
    pub focused: bool,
    pub windows: u32,
    /// True when this workspace is in monocle layout mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub monocle: bool,
    /// 1-based position of the active monocle window in the workspace ring (0 when not monocle or empty).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub monocle_index: u32,
    /// Total top-level mapped windows in the monocle ring (0 when not monocle).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub monocle_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputModeInfo {
    pub width: i32,
    pub height: i32,
    /// Millihertz, the same unit as the DRM mode (`239960` is 239.960 Hz).
    pub refresh_mhz: i32,
    #[serde(default)]
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub name: String,
    pub make: String,
    pub model: String,
    pub description: String,
    pub enabled: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Millihertz, the same unit as the DRM mode (`239960` is 239.960 Hz).
    pub refresh_mhz: i32,
    pub scale: f64,
    pub active_workspace: Option<String>,
    /// `false` after a power off. Absent from older compositors, read as `true`.
    #[serde(default = "powered_default")]
    pub powered: bool,
    /// Advertised DRM modes for this output. Absent from older compositors, read as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<OutputModeInfo>,
    /// Source output name when this output logically mirrors another output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_of: Option<String>,
    /// Active Retina 2x supersampling summary (e.g. `"hw-kms (5760x3240 -> 3840x2160)"`),
    /// absent when supersampling is inactive or from older compositors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersample: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemInfo {
    pub compositor_version: String,
    pub drm_devices: Vec<DrmDeviceInfo>,
    pub skipped_drm_devices: Vec<SkippedDrmDevice>,
    pub outputs: Vec<OutputSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrmDeviceInfo {
    pub kms_node: String,
    pub kms_driver: String,
    pub render_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_driver: Option<String>,
    pub renderer: String,
    pub allocator_origin: String,
    pub atomic: bool,
    pub async_flip: bool,
    pub syncobj_timeline: bool,
    pub syncobj_eventfd: bool,
    pub color_pipeline: bool,
    pub cursor_hotspot: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedDrmDevice {
    pub devnode: String,
    pub driver: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputSummary {
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: i32,
    pub scale: f64,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersample: Option<String>,
    pub hw_cursor: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hw_cursor_disabled_reason: Option<String>,
    pub vrr_enabled: bool,
    #[serde(default)]
    pub vrr_capable: bool,
    #[serde(default)]
    pub has_underlay_overlay_plane: bool,
}

pub fn format_system_info(info: &SystemInfo) -> String {
    use std::fmt::Write as _;

    let yes_no = |flag: bool| if flag { "yes" } else { "no" };
    let mut out = String::new();
    let _ = writeln!(out, "Tema {}", info.compositor_version);

    if info.drm_devices.is_empty() {
        let _ = writeln!(out, "  DRM:      none");
    } else {
        for dev in &info.drm_devices {
            match dev.render_driver.as_deref() {
                Some(driver) => {
                    let _ = writeln!(
                        out,
                        "  DRM:      kms={} ({}), render={} ({driver})",
                        dev.kms_node, dev.kms_driver, dev.render_node
                    );
                }
                None => {
                    let _ = writeln!(
                        out,
                        "  DRM:      kms={} ({}), render={}",
                        dev.kms_node, dev.kms_driver, dev.render_node
                    );
                }
            }
            let _ = writeln!(out, "  Renderer: {} (GBM {})", dev.renderer, dev.allocator_origin);
            let _ = writeln!(
                out,
                "  DRM caps: atomic={}, async_flip={}, syncobj={}, color_pipeline={}, cursor_hotspot={}",
                yes_no(dev.atomic),
                yes_no(dev.async_flip),
                yes_no(dev.syncobj_timeline && dev.syncobj_eventfd),
                yes_no(dev.color_pipeline),
                yes_no(dev.cursor_hotspot),
            );
        }
    }

    for skip in &info.skipped_drm_devices {
        let _ = writeln!(out, "  Skipped:  {} ({}: {})", skip.devnode, skip.driver, skip.reason);
    }

    if info.outputs.is_empty() {
        let _ = writeln!(out, "  Outputs:  none");
    } else {
        for output in &info.outputs {
            let hz = f64::from(output.refresh_mhz) / 1000.0;
            let ss = output.supersample.as_deref().unwrap_or("off");
            let cursor = if output.hw_cursor {
                "yes".to_string()
            } else if let Some(reason) = output.hw_cursor_disabled_reason.as_deref() {
                format!("no ({reason})")
            } else {
                "no".to_string()
            };
            let vrr = if output.vrr_enabled { "on" } else { "off" };
            let disabled_suffix = if output.enabled { "" } else { " (disabled)" };
            let _ = writeln!(
                out,
                "  Output:   {} {}x{}@{hz:.2}Hz scale={:.2} supersample={ss} hw_cursor={cursor} vrr={vrr}{disabled_suffix}",
                output.name, output.width, output.height, output.scale
            );
        }
    }

    out
}

pub fn format_presentation_stats(snapshot: &PresentationStatsSnapshot) -> String {
    use std::fmt::Write as _;

    if snapshot.outputs.is_empty() {
        return "No active DRM outputs\n".to_string();
    }

    let mut out = String::new();
    for (idx, o) in snapshot.outputs.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mode_label = match (o.mode, o.underlay_flip) {
            (PresentationMode::Idle, _) => "IDLE",
            (PresentationMode::Direct, _) => "DIRECT",
            (PresentationMode::Underlay, Some(UnderlayFlipKind::UnderlayOnly)) => {
                "UNDERLAY (UL-ONLY)"
            }
            (PresentationMode::Underlay, Some(UnderlayFlipKind::OverlayOnly)) => {
                "UNDERLAY (OV-ONLY)"
            }
            (PresentationMode::Underlay, Some(UnderlayFlipKind::Combined)) => "UNDERLAY (COMBINED)",
            (PresentationMode::Underlay, None) => "UNDERLAY",
            (PresentationMode::Overlay, _) => "OVERLAY",
            (PresentationMode::Composited, _) => "COMPOSITED",
            (PresentationMode::CursorOnly, _) => "CURSOR",
        };
        let sync_label = match o.sync_mode {
            SyncMode::Vsync => "VSync",
            SyncMode::Drr => "DRR",
            SyncMode::Vrr => "VRR",
            SyncMode::Async => "Async",
        };
        let _ = write!(
            out,
            "{}: {}  {:.1} FPS  {}% ZC  {:.2} Hz {}",
            o.output, mode_label, o.fps, o.zero_copy_pct, o.refresh_hz, sync_label
        );
        if let Some(reason) = o.fallback_reason.as_deref() {
            let _ = write!(out, "  [fallback: {reason}]");
        }
        out.push('\n');

        let dc = if o.fb_damage_clips { " DC" } else { "" };
        let _ = writeln!(
            out,
            "  timings: build={:.2}ms gpu={:.2}ms kms={:.2}ms  damage={:.1}%{dc}",
            o.build_ms, o.gpu_ms, o.kms_ms, o.last_damage_pct
        );

        let planes = if o.active_planes.is_empty() {
            "none".to_string()
        } else {
            o.active_planes
                .iter()
                .map(|p| {
                    let prefix = match p.role.as_str() {
                        "primary" => "P",
                        "overlay" => "O",
                        "cursor" => "C",
                        other => other,
                    };
                    format!("{prefix}{} {}", p.id, p.format)
                })
                .collect::<Vec<_>>()
                .join(" + ")
        };
        let _ = writeln!(out, "  planes:  {planes}");

        if !o.frametimes_ms.is_empty() {
            let mut min = f32::INFINITY;
            let mut max = f32::NEG_INFINITY;
            let mut sum = 0.0f32;
            let mut count = 0usize;
            for &ft in &o.frametimes_ms {
                if ft.is_finite() {
                    min = min.min(ft);
                    max = max.max(ft);
                    sum += ft;
                    count += 1;
                }
            }
            if count > 0 {
                let avg = sum / count as f32;
                let _ = writeln!(
                    out,
                    "  frame:   min={min:.2}ms avg={avg:.2}ms max={max:.2}ms ({count} samples)"
                );
            }
        }
    }
    out
}

const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with `=` padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut chunks = bytes.chunks_exact(3);
    for chunk in chunks.by_ref() {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        push_base64(&mut out, value, 4);
    }
    match chunks.remainder() {
        [b0] => push_base64(&mut out, u32::from(*b0) << 16, 2),
        [b0, b1] => push_base64(&mut out, (u32::from(*b0) << 16) | (u32::from(*b1) << 8), 3),
        _ => {}
    }
    out
}

fn push_base64(out: &mut String, value: u32, chars: usize) {
    for shift in [18, 12, 6, 0].into_iter().take(chars) {
        out.push(BASE64[((value >> shift) & 0x3f) as usize] as char);
    }
    for _ in chars..4 {
        out.push('=');
    }
}

/// Standard base64 with `=` padding. Rejects a missing or misplaced pad.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, ()> {
    if text.len() % 4 != 0 {
        return Err(());
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let bytes = text.as_bytes();
    for chunk in bytes.chunks_exact(4) {
        let (a, b, c, d) = (chunk[0], chunk[1], chunk[2], chunk[3]);
        if a == b'=' || b == b'=' || (c == b'=' && d != b'=') {
            return Err(());
        }
        let pad = match (c, d) {
            (b'=', b'=') => 2,
            (_, b'=') => 1,
            _ => 0,
        };
        let value = (base64_value(a)? << 18)
            | (base64_value(b)? << 12)
            | (base64_value(if pad == 2 { b'A' } else { c })? << 6)
            | base64_value(if pad >= 1 { b'A' } else { d })?;
        out.push((value >> 16) as u8);
        if pad < 2 {
            out.push((value >> 8) as u8);
        }
        if pad < 1 {
            out.push(value as u8);
        }
    }
    Ok(out)
}

fn base64_value(byte: u8) -> Result<u32, ()> {
    match byte {
        b'A'..=b'Z' => Ok(u32::from(byte - b'A')),
        b'a'..=b'z' => Ok(u32::from(byte - b'a') + 26),
        b'0'..=b'9' => Ok(u32::from(byte - b'0') + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(()),
    }
}

pub fn encode_line<T: Serialize>(value: &T) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).expect("ipc value serializes");
    bytes.push(b'\n');
    bytes
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineError {
    TooLong,
    InvalidUtf8,
}

impl std::fmt::Display for LineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLong => write!(f, "ipc line longer than {MAX_LINE} bytes"),
            Self::InvalidUtf8 => write!(f, "ipc line is not utf-8"),
        }
    }
}

impl std::error::Error for LineError {}

/// Retain at most this many bytes of spare capacity in `LineBuffer` once drained empty.
const LINE_BUFFER_SHRINK_THRESHOLD: usize = 4 * 1024;

/// Bytes pushed from a stream socket, split into lines.
///
/// A `\r` immediately before `\n` is dropped. Unlike the Xwayland stderr
/// splitter, an overlong line and invalid UTF-8 are errors: the caller closes
/// the connection instead of guessing at a boundary.
#[derive(Debug, Default)]
pub struct LineBuffer {
    pending: Vec<u8>,
}

impl LineBuffer {
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    pub fn next_line(&mut self) -> Result<Option<String>, LineError> {
        let Some(newline) = self.pending.iter().position(|byte| *byte == b'\n') else {
            if pending_is_too_long(&self.pending) {
                return Err(LineError::TooLong);
            }
            return Ok(None);
        };

        let mut line: Vec<u8> = self.pending.drain(..=newline).collect();
        if self.pending.is_empty() && self.pending.capacity() > LINE_BUFFER_SHRINK_THRESHOLD {
            self.pending.shrink_to(LINE_BUFFER_SHRINK_THRESHOLD);
        }
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.len() > MAX_LINE {
            return Err(LineError::TooLong);
        }
        String::from_utf8(line)
            .map(Some)
            .map_err(|_| LineError::InvalidUtf8)
    }
}

/// A finished line may be [`MAX_LINE`] bytes plus one `\r` that CRLF will
/// strip. Anything past that cannot become a legal line.
fn pending_is_too_long(pending: &[u8]) -> bool {
    if pending.len() > MAX_LINE + 1 {
        return true;
    }
    pending.len() > MAX_LINE && pending.last() != Some(&b'\r')
}

/// `$TEMA_SOCK` when it is set and non-empty, otherwise [`default_socket_path`].
pub fn socket_path() -> PathBuf {
    match env::var(SOCKET_ENV) {
        Ok(path) if !path.is_empty() => PathBuf::from(path),
        _ => default_socket_path(),
    }
}

/// Socket the compositor binds. Ignores `TEMA_SOCK`: that variable is how a
/// client finds a compositor, not how the compositor chooses its own path.
pub fn default_socket_path() -> PathBuf {
    let runtime = env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(runtime).join(format!("{DISPLAY_NAME}.ipc.sock"))
}

/// Serializes tests that mutate `TEMA_SOCK` or `XDG_RUNTIME_DIR`.
pub fn lock_socket_env() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_json<T>(value: &T, json: &str)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_string(value).unwrap(), json);
        assert_eq!(&serde_json::from_str::<T>(json).unwrap(), value);
        let mut line = json.as_bytes().to_vec();
        line.push(b'\n');
        assert_eq!(encode_line(value), line);
    }

    fn window() -> Window {
        Window {
            id: 12,
            title: "nvim — ~/src".to_string(),
            app_id: "Alacritty".to_string(),
            workspace: Some("ws-1-2".to_string()),
            output: Some("DP-1".to_string()),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: None,
            foreign_toplevel_id: None,
            rect: None,
            xwayland: false,
        }
    }

    fn workspace() -> Workspace {
        Workspace {
            id: "ws-1-2".to_string(),
            name: "2".to_string(),
            index: 2,
            coordinates: vec![1],
            outputs: vec!["DP-1".to_string()],
            active: true,
            focused: true,
            windows: 3,
            monocle: false,
            monocle_index: 0,
            monocle_count: 0,
        }
    }

    #[test]
    fn set_output_power_requests_and_the_done_reply() {
        let named: Request =
            serde_json::from_str(r#"{"request":"set_output_power","output":"DP-1","on":false}"#)
                .unwrap();
        assert_eq!(named, Request::SetOutputPower { output: Some("DP-1".into()), on: false });
        let every: Request =
            serde_json::from_str(r#"{"request":"set_output_power","on":true}"#).unwrap();
        assert_eq!(every, Request::SetOutputPower { output: None, on: true });
        assert_eq!(serde_json::to_string(&Reply::Ok(Response::Done)).unwrap(), r#"{"ok":"done"}"#);
    }

    #[test]
    fn an_output_without_powered_reads_as_on() {
        let old: Output = serde_json::from_str(
            r#"{"name":"DP-1","make":"Dell","model":"U2723QE","description":"","enabled":true,"x":0,"y":0,"width":1,"height":1,"refresh_mhz":60000,"scale":1.0,"active_workspace":null}"#,
        )
        .unwrap();
        assert!(old.powered);
    }

    fn output() -> Output {
        Output {
            name: "DP-1".to_string(),
            make: "Dell".to_string(),
            model: "U2723QE".to_string(),
            description: "Dell Inc. U2723QE".to_string(),
            enabled: true,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_mhz: 239_960,
            scale: 1.25,
            active_workspace: Some("ws-1-2".to_string()),
            powered: true,
            modes: Vec::new(),
            mirror_of: None,
            supersample: None,
        }
    }

    #[test]
    fn output_deserializes_without_modes_field_and_roundtrips_modes() {
        let legacy: Output = serde_json::from_str(
            r#"{"name":"DP-1","make":"Dell","model":"U2723QE","description":"Dell Inc. U2723QE","enabled":true,"x":0,"y":0,"width":2560,"height":1440,"refresh_mhz":239960,"scale":1.25,"active_workspace":"ws-1-2","powered":true}"#,
        )
        .unwrap();
        assert!(legacy.modes.is_empty());

        let mut with_modes = output();
        with_modes.modes = vec![
            OutputModeInfo {
                width: 2560,
                height: 1440,
                refresh_mhz: 239_960,
                preferred: true,
            },
            OutputModeInfo {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                preferred: false,
            },
        ];
        let json = serde_json::to_string(&with_modes).unwrap();
        assert!(
            json.contains(r#""modes":[{"width":2560,"height":1440,"refresh_mhz":239960,"preferred":true},{"width":1920,"height":1080,"refresh_mhz":60000,"preferred":false}]"#),
            "{json}"
        );
        let round_tripped: Output = serde_json::from_str(&json).unwrap();
        assert_eq!(round_tripped, with_modes);
    }

    #[test]
    fn output_supersample_defaults_to_none_when_omitted_and_roundtrips_when_present() {
        let legacy: Output = serde_json::from_str(
            r#"{"name":"DP-1","make":"Dell","model":"U2723QE","description":"Dell Inc. U2723QE","enabled":true,"x":0,"y":0,"width":2560,"height":1440,"refresh_mhz":239960,"scale":1.25,"active_workspace":"ws-1-2","powered":true}"#,
        )
        .unwrap();
        assert_eq!(legacy.supersample, None);

        let without_ss = output();
        let json_without = serde_json::to_string(&without_ss).unwrap();
        assert!(!json_without.contains("supersample"), "{json_without}");

        let mut with_ss = output();
        with_ss.supersample = Some("hw-kms (5760x3240 -> 3840x2160)".to_string());
        let json_with = serde_json::to_string(&with_ss).unwrap();
        assert!(
            json_with.contains(r#""supersample":"hw-kms (5760x3240 -> 3840x2160)""#),
            "{json_with}"
        );
        let round_tripped: Output = serde_json::from_str(&json_with).unwrap();
        assert_eq!(round_tripped, with_ss);
    }

    #[test]
    fn requests_match_the_reference_json() {
        assert_json(&Request::Version, r#"{"request":"version"}"#);
        assert_json(&Request::Outputs, r#"{"request":"outputs"}"#);
        assert_json(&Request::Workspaces, r#"{"request":"workspaces"}"#);
        assert_json(&Request::Windows, r#"{"request":"windows"}"#);
        assert_json(
            &Request::SwitchWorkspace { index: 2 },
            r#"{"request":"switch_workspace","index":2}"#,
        );
        assert_json(&Request::FocusWindow { id: 12 }, r#"{"request":"focus_window","id":12}"#);
        assert_json(&Request::FocusedWindow { seat: None }, r#"{"request":"focused_window"}"#);
        assert_json(
            &Request::FocusedWindow { seat: Some("seat1".into()) },
            r#"{"request":"focused_window","seat":"seat1"}"#,
        );
        assert_json(&Request::Seats, r#"{"request":"seats"}"#);
        assert_json(
            &Request::MoveDevice { device: "event7".into(), seat: "seat1".into() },
            r#"{"request":"move_device","device":"event7","seat":"seat1"}"#,
        );
        assert_json(
            &Request::Subscribe {
                events: vec![Topic::FocusedWindow, Topic::Workspaces, Topic::Outputs],
            },
            r#"{"request":"subscribe","events":["focused_window","workspaces","outputs"]}"#,
        );
        assert_json(
            &Request::Subscribe { events: vec![] },
            r#"{"request":"subscribe","events":[]}"#,
        );
        assert_json(
            &Request::WindowIcon { id: 12, size: 32, scale: 1 },
            r#"{"request":"window_icon","id":12,"size":32,"scale":1}"#,
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"request":"window_icon","id":12}"#).unwrap(),
            Request::WindowIcon { id: 12, size: 32, scale: 1 },
        );
        assert_json(&Request::GetNightLight, r#"{"request":"get_night_light"}"#);
        assert_json(&Request::ToggleNightLight, r#"{"request":"toggle_night_light"}"#);
        assert_json(
            &Request::SetNightLight {
                enabled: Some(true),
                temperature: Some(3_200),
                brightness: Some(0.75),
            },
            r#"{"request":"set_night_light","enabled":true,"temperature":3200,"brightness":0.75}"#,
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"request":"set_night_light","temperature":4000}"#)
                .unwrap(),
            Request::SetNightLight { enabled: None, temperature: Some(4_000), brightness: None },
        );
        assert_json(&Request::ConfigErrors, r#"{"request":"config_errors"}"#);
        assert_json(&Request::WaitWindow { id: 12 }, r#"{"request":"wait_window","id":12}"#);
        assert_json(&Request::KillWindow { id: 12 }, r#"{"request":"kill_window","id":12}"#);
        assert_json(
            &Request::CreateVirtualOutput {
                name: Some("HEADLESS-1".into()),
                width: 1920,
                height: 1080,
                refresh_mhz: Some(60_000),
                scale: Some(1.5),
            },
            r#"{"request":"create_virtual_output","name":"HEADLESS-1","width":1920,"height":1080,"refresh_mhz":60000,"scale":1.5}"#,
        );
        assert_eq!(
            serde_json::from_str::<Request>(
                r#"{"request":"create_virtual_output","width":1280,"height":720}"#
            )
            .unwrap(),
            Request::CreateVirtualOutput {
                name: None,
                width: 1280,
                height: 720,
                refresh_mhz: None,
                scale: None,
            },
        );
        assert_json(
            &Request::RemoveVirtualOutput { name: "HEADLESS-1".into() },
            r#"{"request":"remove_virtual_output","name":"HEADLESS-1"}"#,
        );
        assert_json(
            &Reply::Ok(Response::VirtualOutputCreated { name: "HEADLESS-1".into() }),
            r#"{"ok":{"virtual_output_created":{"name":"HEADLESS-1"}}}"#,
        );
        assert_json(
            &Request::SetOutputMirror { output: "HDMI-A-1".into(), source: Some("DP-1".into()) },
            r#"{"request":"set_output_mirror","output":"HDMI-A-1","source":"DP-1"}"#,
        );
        assert_eq!(
            serde_json::from_str::<Request>(
                r#"{"request":"set_output_mirror","output":"HDMI-A-1"}"#
            )
            .unwrap(),
            Request::SetOutputMirror { output: "HDMI-A-1".into(), source: None },
        );
        assert_eq!(
            serde_json::from_str::<Request>(
                r#"{"request":"set_output_mirror","output":"HDMI-A-1","source":null}"#
            )
            .unwrap(),
            Request::SetOutputMirror { output: "HDMI-A-1".into(), source: None },
        );
        assert_json(
            &Request::SetOutputEnabled { output: "eDP-1".into(), enabled: false },
            r#"{"request":"set_output_enabled","output":"eDP-1","enabled":false}"#,
        );
        assert_json(
            &Request::SetOutputEnabled { output: "eDP-1".into(), enabled: true },
            r#"{"request":"set_output_enabled","output":"eDP-1","enabled":true}"#,
        );

        let mut mirror_out = output();
        mirror_out.mirror_of = Some("eDP-1".into());
        let encoded = serde_json::to_string(&mirror_out).unwrap();
        assert!(encoded.contains(r#""mirror_of":"eDP-1""#));
        assert_eq!(serde_json::from_str::<Output>(&encoded).unwrap(), mirror_out);
        let legacy: Output = serde_json::from_str(
            r#"{"name":"DP-1","make":"Dell","model":"U2723QE","description":"Dell Inc. U2723QE","enabled":true,"x":0,"y":0,"width":2560,"height":1440,"refresh_mhz":239960,"scale":1.25,"active_workspace":"ws-1-2","powered":true}"#,
        )
        .unwrap();
        assert_eq!(legacy.mirror_of, None);
    }

    #[test]
    fn replies_and_events_round_trip_in_field_order() {
        let version = Version { compositor: "0.1.0".to_string(), protocol: PROTOCOL_VERSION };
        assert_json(
            &Reply::Ok(Response::Version(version)),
            r#"{"ok":{"version":{"compositor":"0.1.0","protocol":1}}}"#,
        );
        assert_json(
            &Reply::Ok(Response::Outputs(vec![output()])),
            r#"{"ok":{"outputs":[{"name":"DP-1","make":"Dell","model":"U2723QE","description":"Dell Inc. U2723QE","enabled":true,"x":0,"y":0,"width":2560,"height":1440,"refresh_mhz":239960,"scale":1.25,"active_workspace":"ws-1-2","powered":true}]}}"#,
        );
        assert_json(
            &Reply::Ok(Response::Workspaces(vec![workspace()])),
            r#"{"ok":{"workspaces":[{"id":"ws-1-2","name":"2","index":2,"coordinates":[1],"outputs":["DP-1"],"active":true,"focused":true,"windows":3}]}}"#,
        );
        assert_json(
            &Reply::Ok(Response::Windows(vec![window()])),
            r#"{"ok":{"windows":[{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":"ws-1-2","output":"DP-1","floating":false,"fullscreen":false,"tag":null,"description":null,"icon":null,"modal":false,"sandbox":null,"content_type":"none","xwayland":false}]}}"#,
        );
        assert_json(
            &Reply::Ok(Response::FocusedWindow(Some(window()))),
            r#"{"ok":{"focused_window":{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":"ws-1-2","output":"DP-1","floating":false,"fullscreen":false,"tag":null,"description":null,"icon":null,"modal":false,"sandbox":null,"content_type":"none","xwayland":false}}}"#,
        );
        assert_json(&Reply::Ok(Response::FocusedWindow(None)), r#"{"ok":{"focused_window":null}}"#);
        assert_json(&Reply::Ok(Response::Subscribed), r#"{"ok":"subscribed"}"#);
        assert_json(
            &Reply::Ok(Response::WindowIcon(WindowIcon {
                id: 12,
                name: Some("firefox".to_string()),
                size: Some(32),
                scale: Some(1),
                format: "argb8888_premultiplied".to_string(),
                data: Some(base64_encode(&[1, 2, 3, 4])),
            })),
            r#"{"ok":{"window_icon":{"id":12,"name":"firefox","size":32,"scale":1,"format":"argb8888_premultiplied","data":"AQIDBA=="}}}"#,
        );
        assert_json(
            &Reply::Error("unknown request `foo`".to_string()),
            r#"{"error":"unknown request `foo`"}"#,
        );

        assert_json(
            &Event::FocusedWindow { window: Some(window()) },
            r#"{"event":"focused_window","window":{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":"ws-1-2","output":"DP-1","floating":false,"fullscreen":false,"tag":null,"description":null,"icon":null,"modal":false,"sandbox":null,"content_type":"none","xwayland":false}}"#,
        );
        assert_json(
            &Event::FocusedWindow { window: None },
            r#"{"event":"focused_window","window":null}"#,
        );
        assert_json(
            &Event::Windows { windows: vec![window()] },
            r#"{"event":"windows","windows":[{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":"ws-1-2","output":"DP-1","floating":false,"fullscreen":false,"tag":null,"description":null,"icon":null,"modal":false,"sandbox":null,"content_type":"none","xwayland":false}]}"#,
        );
        assert_eq!(serde_json::from_str::<Topic>(r#""windows""#).unwrap(), Topic::Windows);
        assert_json(
            &Event::Workspaces { workspaces: vec![workspace()] },
            r#"{"event":"workspaces","workspaces":[{"id":"ws-1-2","name":"2","index":2,"coordinates":[1],"outputs":["DP-1"],"active":true,"focused":true,"windows":3}]}"#,
        );
        assert_json(
            &Event::Outputs { outputs: vec![output()] },
            r#"{"event":"outputs","outputs":[{"name":"DP-1","make":"Dell","model":"U2723QE","description":"Dell Inc. U2723QE","enabled":true,"x":0,"y":0,"width":2560,"height":1440,"refresh_mhz":239960,"scale":1.25,"active_workspace":"ws-1-2","powered":true}]}"#,
        );
        assert_json(
            &Event::Workspaces { workspaces: vec![] },
            r#"{"event":"workspaces","workspaces":[]}"#,
        );
        assert_json(&Event::Outputs { outputs: vec![] }, r#"{"event":"outputs","outputs":[]}"#);
        assert_json(&Event::Bell { window: Some(12) }, r#"{"event":"bell","window":12}"#);
        assert_json(&Event::Bell { window: None }, r#"{"event":"bell","window":null}"#);
        assert_eq!(serde_json::from_str::<Topic>(r#""bell""#).unwrap(), Topic::Bell);
        assert_eq!(serde_json::from_str::<Topic>(r#""night_light""#).unwrap(), Topic::NightLight);
        let nl = NightLightInfo { enabled: true, temperature: 3_200, brightness: 0.75 };
        assert_json(
            &Reply::Ok(Response::NightLight(nl)),
            r#"{"ok":{"night_light":{"enabled":true,"temperature":3200,"brightness":0.75}}}"#,
        );
        assert_json(
            &Event::NightLight(NightLightInfo::default()),
            r#"{"event":"night_light","enabled":false,"temperature":3500,"brightness":1.0}"#,
        );
        assert_eq!(
            serde_json::from_str::<Topic>(r#""config_errors""#).unwrap(),
            Topic::ConfigErrors
        );
        assert_json(
            &Reply::Ok(Response::ConfigErrors(vec!["bad key".to_string()])),
            r#"{"ok":{"config_errors":["bad key"]}}"#,
        );
        assert_json(&Reply::Ok(Response::ConfigErrors(vec![])), r#"{"ok":{"config_errors":[]}}"#);
        assert_json(
            &Event::ConfigErrors { errors: vec!["bad key".to_string()] },
            r#"{"event":"config_errors","errors":["bad key"]}"#,
        );
        assert_json(
            &Event::ConfigErrors { errors: vec![] },
            r#"{"event":"config_errors","errors":[]}"#,
        );

        let mut nulls = window();
        nulls.workspace = None;
        nulls.output = None;
        assert_json(
            &nulls,
            r#"{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":null,"output":null,"floating":false,"fullscreen":false,"tag":null,"description":null,"icon":null,"modal":false,"sandbox":null,"content_type":"none","xwayland":false}"#,
        );
        let older = r#"{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":null,"output":null,"floating":false,"fullscreen":false}"#;
        assert_eq!(serde_json::from_str::<Window>(older).unwrap().sandbox, None);
        assert_eq!(serde_json::from_str::<Window>(older).unwrap().content_type, "none");
        assert!(!serde_json::from_str::<Window>(older).unwrap().xwayland);
        let mut disabled = output();
        disabled.active_workspace = None;
        assert_json(
            &Reply::Ok(Response::Outputs(vec![disabled])),
            r#"{"ok":{"outputs":[{"name":"DP-1","make":"Dell","model":"U2723QE","description":"Dell Inc. U2723QE","enabled":true,"x":0,"y":0,"width":2560,"height":1440,"refresh_mhz":239960,"scale":1.25,"active_workspace":null,"powered":true}]}}"#,
        );
    }

    #[test]
    fn base64_round_trips_short_inputs_and_a_known_vector() {
        for length in 0..=5 {
            let bytes: Vec<u8> = (0..length).map(|index| index * 17).collect();
            assert_eq!(base64_decode(&base64_encode(&bytes)), Ok(bytes));
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_decode("Zm9vYmFy"), Ok(b"foobar".to_vec()));
        assert!(base64_decode("Zm9vYmF").is_err());
        assert!(base64_decode("Zm9vYm=A").is_err());
    }

    #[test]
    fn a_title_newline_stays_inside_one_line() {
        let mut titled = window();
        titled.title = "a\nb".to_string();
        let line = encode_line(&titled);
        assert_eq!(line.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert!(line.ends_with(b"\n"));
    }

    #[test]
    fn unknown_fields_are_ignored_and_an_unknown_request_is_an_error() {
        let request: Request =
            serde_json::from_str(r#"{"request":"version","future":true}"#).unwrap();
        assert_eq!(request, Request::Version);

        let event: Event = serde_json::from_str(
            r#"{"event":"focused_window","window":null,"keyboard_layout":"us"}"#,
        )
        .unwrap();
        assert_eq!(event, Event::FocusedWindow { window: None });

        let window: Window = serde_json::from_str(
            r#"{"id":1,"title":"","app_id":"","workspace":null,"output":null,"floating":false,"fullscreen":false,"urgent":true}"#,
        )
        .unwrap();
        assert_eq!(window.id, 1);
        assert_eq!(window.tag, None);
        assert_eq!(window.description, None);
        assert_eq!(window.icon, None);
        assert!(!window.xwayland);

        let error = serde_json::from_str::<Request>(r#"{"request":"foo"}"#).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("foo"), "{message}");
        assert!(serde_json::from_str::<Event>(r#"{"event":"keyboard_layout"}"#).is_err());
        assert!(serde_json::from_str::<Request>(r#"{"request":"subscribe"}"#).is_err());
    }

    #[test]
    fn xwayland_defaults_to_false_and_round_trips_when_true() {
        let older = r#"{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":null,"output":null,"floating":false,"fullscreen":false}"#;
        let decoded: Window = serde_json::from_str(older).unwrap();
        assert!(!decoded.xwayland);

        let mut xw = window();
        xw.xwayland = true;
        assert_json(
            &xw,
            r#"{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":"ws-1-2","output":"DP-1","floating":false,"fullscreen":false,"tag":null,"description":null,"icon":null,"modal":false,"sandbox":null,"content_type":"none","xwayland":true}"#,
        );
    }

    #[test]
    fn window_maximized_round_trips_and_omits_when_false() {
        let default_json = serde_json::to_string(&window()).unwrap();
        assert!(!default_json.contains("maximized"));

        let older = r#"{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":null,"output":null,"floating":false,"fullscreen":false}"#;
        let decoded: Window = serde_json::from_str(older).unwrap();
        assert!(!decoded.maximized);

        let mut max_win = window();
        max_win.maximized = true;
        assert_json(
            &max_win,
            r#"{"id":12,"title":"nvim — ~/src","app_id":"Alacritty","workspace":"ws-1-2","output":"DP-1","floating":false,"fullscreen":false,"maximized":true,"tag":null,"description":null,"icon":null,"modal":false,"sandbox":null,"content_type":"none","xwayland":false}"#,
        );
    }

    #[test]
    fn lines_split_across_pushes_and_several_arrive_together() {
        let mut buffer = LineBuffer::default();
        buffer.push(b"hel");
        assert_eq!(buffer.next_line().unwrap(), None);
        buffer.push(b"lo\nwor");
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("hello"));
        assert_eq!(buffer.next_line().unwrap(), None);
        buffer.push(b"ld\n");
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("world"));
        assert_eq!(buffer.next_line().unwrap(), None);

        buffer.push(b"a\nb\nc\n");
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("a"));
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("b"));
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("c"));
        assert_eq!(buffer.next_line().unwrap(), None);
    }

    #[test]
    fn crlf_drops_one_trailing_cr() {
        let mut buffer = LineBuffer::default();
        buffer.push(b"a\r\nb\r\n");
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("a"));
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("b"));

        buffer.push(b"a\r");
        assert_eq!(buffer.next_line().unwrap(), None);
        buffer.push(b"\n");
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("a"));

        buffer.push(b"a\r\r\n");
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("a\r"));
    }

    #[test]
    fn a_line_at_the_limit_is_kept_and_past_it_is_too_long() {
        let mut exact = vec![b'x'; MAX_LINE];
        exact.push(b'\n');
        let mut buffer = LineBuffer::default();
        buffer.push(&exact);
        assert_eq!(buffer.next_line().unwrap().unwrap().len(), MAX_LINE);

        let mut exact_crlf = vec![b'y'; MAX_LINE];
        exact_crlf.push(b'\r');
        let mut buffer = LineBuffer::default();
        buffer.push(&exact_crlf);
        assert_eq!(buffer.next_line().unwrap(), None);
        buffer.push(b"\n");
        assert_eq!(buffer.next_line().unwrap().unwrap().len(), MAX_LINE);

        let mut over = vec![b'z'; MAX_LINE + 1];
        over.push(b'\n');
        let mut buffer = LineBuffer::default();
        buffer.push(&over);
        assert_eq!(buffer.next_line().unwrap_err(), LineError::TooLong);

        let mut buffer = LineBuffer::default();
        buffer.push(&vec![b'z'; MAX_LINE + 1]);
        assert_eq!(buffer.next_line().unwrap_err(), LineError::TooLong);
    }

    #[test]
    fn invalid_utf8_is_an_error_and_the_next_line_remains() {
        let mut buffer = LineBuffer::default();
        buffer.push(b"\xff\nok\n");
        assert_eq!(buffer.next_line().unwrap_err(), LineError::InvalidUtf8);
        assert_eq!(buffer.next_line().unwrap().as_deref(), Some("ok"));
    }

    #[test]
    fn line_buffer_shrinks_capacity_after_large_line() {
        let mut buffer = LineBuffer::default();
        let mut large = vec![b'x'; 16 * 1024];
        large.push(b'\n');
        buffer.push(&large);
        assert!(buffer.pending.capacity() > LINE_BUFFER_SHRINK_THRESHOLD);
        let line = buffer.next_line().unwrap().unwrap();
        assert_eq!(line.len(), 16 * 1024);
        assert!(buffer.pending.is_empty());
        assert!(buffer.pending.capacity() <= LINE_BUFFER_SHRINK_THRESHOLD);
    }

    struct EnvRestore {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvRestore {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let previous = env::var_os(key);
            unsafe {
                match value {
                    Some(value) => env::set_var(key, value),
                    None => env::remove_var(key),
                }
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(value) => env::set_var(self.key, value),
                    None => env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn seat_origin_is_reported_and_defaults_to_default() {
        let seat = Seat {
            name: "transient-1".into(),
            origin: SeatOrigin::Transient,
            focused_window: None,
            devices: Vec::new(),
        };
        let json = serde_json::to_value(&seat).unwrap();
        assert_eq!(json["origin"], "transient");
        assert_eq!(serde_json::from_value::<Seat>(json).unwrap(), seat);
        let old: Seat =
            serde_json::from_str(r#"{"name":"seat0","focused_window":null,"devices":[]}"#).unwrap();
        assert_eq!(old.origin, SeatOrigin::Default);
    }

    #[test]
    fn socket_path_prefers_tema_sock_and_otherwise_uses_the_runtime_dir() {
        let _lock = super::lock_socket_env();

        let _tema = EnvRestore::set(SOCKET_ENV, Some("/tmp/from-tema.sock"));
        let _runtime = EnvRestore::set("XDG_RUNTIME_DIR", Some("/run/user/7"));
        assert_eq!(socket_path(), PathBuf::from("/tmp/from-tema.sock"));
        drop(_tema);

        let _tema = EnvRestore::set(SOCKET_ENV, Some(""));
        assert_eq!(socket_path(), PathBuf::from("/run/user/7/tema-0.ipc.sock"));
        drop(_runtime);

        let _runtime = EnvRestore::set("XDG_RUNTIME_DIR", None);
        assert_eq!(socket_path(), PathBuf::from("/tmp/tema-0.ipc.sock"));
        assert_eq!(default_socket_path(), PathBuf::from("/tmp/tema-0.ipc.sock"));
    }

    #[test]
    fn window_rect_serializes_and_deserializes_cleanly() {
        let mut win = window();
        let rect = WindowRect { x: -12, y: 40, width: 1280, height: 720 };
        win.rect = Some(rect);

        let json = serde_json::to_string(&win).unwrap();
        assert!(json.contains(r#""rect":{"x":-12,"y":40,"width":1280,"height":720}"#), "{json}");
        let round_tripped: Window = serde_json::from_str(&json).unwrap();
        assert_eq!(round_tripped.rect, Some(rect));

        let without_rect: Window = serde_json::from_str(
            r#"{"id":1,"title":"","app_id":"","workspace":null,"output":null,"floating":false,"fullscreen":false}"#,
        )
        .unwrap();
        assert_eq!(without_rect.rect, None);
    }

    #[test]
    fn window_switcher_topic_and_event_round_trip() {
        assert_json(&Topic::WindowSwitcher, r#""window_switcher""#);
        assert_json(
            &Event::WindowSwitcher(WindowSwitcherState::default()),
            r#"{"event":"window_switcher","active":false,"window_ids":[]}"#,
        );
        let active = WindowSwitcherState {
            active: true,
            selected_id: Some(42),
            window_ids: vec![12, 42, 7],
            output: Some("DP-1".to_string()),
            current_workspace_index: None,
            include_other_workspaces: false,
        };
        assert_json(
            &Event::WindowSwitcher(active.clone()),
            r#"{"event":"window_switcher","active":true,"selected_id":42,"window_ids":[12,42,7],"output":"DP-1"}"#,
        );
        let minimal: WindowSwitcherState = serde_json::from_str(r#"{"active":false}"#).unwrap();
        assert_eq!(minimal, WindowSwitcherState::default());
        assert_eq!(
            serde_json::from_str::<WindowSwitcherState>(
                r#"{"active":true,"selected_id":42,"window_ids":[12,42,7],"output":"DP-1"}"#
            )
            .unwrap(),
            active
        );

        let scoped = WindowSwitcherState {
            active: true,
            selected_id: Some(42),
            window_ids: vec![12, 42, 7],
            output: Some("DP-1".to_string()),
            current_workspace_index: Some(2),
            include_other_workspaces: true,
        };
        assert_json(
            &Event::WindowSwitcher(scoped.clone()),
            r#"{"event":"window_switcher","active":true,"selected_id":42,"window_ids":[12,42,7],"output":"DP-1","current_workspace_index":2,"include_other_workspaces":true}"#,
        );
        assert_eq!(
            serde_json::from_str::<WindowSwitcherState>(
                r#"{"active":true,"selected_id":42,"window_ids":[12,42,7],"output":"DP-1","current_workspace_index":2,"include_other_workspaces":true}"#
            )
            .unwrap(),
            scoped
        );
    }

    #[test]
    fn anr_topic_and_event_round_trip() {
        assert_json(&Topic::Anr, r#""anr""#);
        assert_json(&Event::Anr { windows: Vec::new() }, r#"{"event":"anr","windows":[]}"#);
        let windows = vec![
            AnrWindow {
                window_id: 42,
                app_id: "org.example.App".to_string(),
                title: "Hung Window".to_string(),
                pid: Some(1234),
                xwayland: false,
                snoozed: false,
            },
            AnrWindow {
                window_id: 7,
                app_id: "xterm".to_string(),
                title: "XTerm".to_string(),
                pid: None,
                xwayland: true,
                snoozed: true,
            },
        ];
        assert_json(
            &Event::Anr { windows },
            r#"{"event":"anr","windows":[{"window_id":42,"app_id":"org.example.App","title":"Hung Window","pid":1234,"xwayland":false,"snoozed":false},{"window_id":7,"app_id":"xterm","title":"XTerm","pid":null,"xwayland":true,"snoozed":true}]}"#,
        );
    }

    #[test]
    fn session_lock_topic_and_event_round_trip() {
        assert_json(&Topic::SessionLock, r#""session_lock""#);
        assert_json(
            &Event::SessionLock { locked: true },
            r#"{"event":"session_lock","locked":true}"#,
        );
        assert_json(
            &Event::SessionLock { locked: false },
            r#"{"event":"session_lock","locked":false}"#,
        );
    }

    #[test]
    fn global_shortcuts_ipc_round_trips() {
        assert_json(&Topic::GlobalShortcuts, r#""global_shortcuts""#);
        let spec = GlobalShortcutSpec { id: "mute".to_string(), trigger: "CTRL+ALT+m".to_string() };
        assert_json(&spec, r#"{"id":"mute","trigger":"CTRL+ALT+m"}"#);
        assert_json(
            &Request::RegisterGlobalShortcuts {
                session_id: "/org/freedesktop/portal/desktop/session/app/1".to_string(),
                shortcuts: vec![spec],
            },
            r#"{"request":"register_global_shortcuts","session_id":"/org/freedesktop/portal/desktop/session/app/1","shortcuts":[{"id":"mute","trigger":"CTRL+ALT+m"}]}"#,
        );
        assert_json(
            &Request::UnregisterGlobalShortcuts {
                session_id: "/org/freedesktop/portal/desktop/session/app/1".to_string(),
            },
            r#"{"request":"unregister_global_shortcuts","session_id":"/org/freedesktop/portal/desktop/session/app/1"}"#,
        );
        assert_json(
            &Event::GlobalShortcutActivated {
                session_id: "/org/freedesktop/portal/desktop/session/app/1".to_string(),
                shortcut_id: "mute".to_string(),
                timestamp_ms: 123_456,
            },
            r#"{"event":"global_shortcut_activated","session_id":"/org/freedesktop/portal/desktop/session/app/1","shortcut_id":"mute","timestamp_ms":123456}"#,
        );
        assert_json(
            &Event::GlobalShortcutDeactivated {
                session_id: "/org/freedesktop/portal/desktop/session/app/1".to_string(),
                shortcut_id: "mute".to_string(),
                timestamp_ms: 123_789,
            },
            r#"{"event":"global_shortcut_deactivated","session_id":"/org/freedesktop/portal/desktop/session/app/1","shortcut_id":"mute","timestamp_ms":123789}"#,
        );
    }

    #[test]
    fn keyboard_state_topic_and_event_round_trip() {
        assert_json(&Topic::KeyboardState, r#""keyboard_state""#);
        assert_json(
            &Event::KeyboardState(KeyboardStateInfo::default()),
            r#"{"event":"keyboard_state","seat":"","layout_index":0,"layout_name":"","caps_lock":false,"num_lock":false}"#,
        );
        let info = KeyboardStateInfo {
            seat: "seat0".to_string(),
            layout_index: 1,
            layout_name: "French".to_string(),
            caps_lock: true,
            num_lock: false,
        };
        assert_json(
            &Event::KeyboardState(info),
            r#"{"event":"keyboard_state","seat":"seat0","layout_index":1,"layout_name":"French","caps_lock":true,"num_lock":false}"#,
        );
    }

    #[test]
    fn monocle_requests_and_workspace_fields_round_trip() {
        assert_json(&Request::ToggleMonocle { output: None }, r#"{"request":"toggle_monocle"}"#);
        assert_json(
            &Request::ToggleMonocle { output: Some("DP-1".into()) },
            r#"{"request":"toggle_monocle","output":"DP-1"}"#,
        );
        assert_json(
            &Request::CycleMonocle { output: None, reverse: false },
            r#"{"request":"cycle_monocle"}"#,
        );
        assert_json(
            &Request::CycleMonocle { output: Some("DP-1".into()), reverse: true },
            r#"{"request":"cycle_monocle","output":"DP-1","reverse":true}"#,
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"request":"cycle_monocle","reverse":true}"#)
                .unwrap(),
            Request::CycleMonocle { output: None, reverse: true }
        );

        let default_json = serde_json::to_string(&workspace()).unwrap();
        assert!(!default_json.contains("monocle"), "{default_json}");

        let legacy: Workspace = serde_json::from_str(
            r#"{"id":"ws-1-2","name":"2","index":2,"coordinates":[1],"outputs":["DP-1"],"active":true,"focused":true,"windows":3}"#,
        )
        .unwrap();
        assert!(!legacy.monocle);
        assert_eq!(legacy.monocle_index, 0);
        assert_eq!(legacy.monocle_count, 0);

        let mut mono = workspace();
        mono.monocle = true;
        mono.monocle_index = 2;
        mono.monocle_count = 3;
        assert_json(
            &mono,
            r#"{"id":"ws-1-2","name":"2","index":2,"coordinates":[1],"outputs":["DP-1"],"active":true,"focused":true,"windows":3,"monocle":true,"monocle_index":2,"monocle_count":3}"#,
        );
    }

    #[test]
    fn format_system_info_renders_split_drm_skipped_and_cursor_reason() {
        let split = SystemInfo {
            compositor_version: "0.1.0".to_string(),
            drm_devices: vec![DrmDeviceInfo {
                kms_node: "/dev/dri/card1".to_string(),
                kms_driver: "apple-drm".to_string(),
                render_node: "/dev/dri/renderD128".to_string(),
                render_driver: Some("drm_aurora".to_string()),
                renderer: "opengl".to_string(),
                allocator_origin: "PrimaryLease".to_string(),
                atomic: true,
                async_flip: false,
                syncobj_timeline: true,
                syncobj_eventfd: true,
                color_pipeline: false,
                cursor_hotspot: true,
            }],
            skipped_drm_devices: vec![SkippedDrmDevice {
                devnode: "/dev/dri/card0".to_string(),
                driver: "drm_aurora".to_string(),
                reason: "render-only, no KMS".to_string(),
            }],
            outputs: vec![
                OutputSummary {
                    name: "eDP-1".to_string(),
                    width: 3024,
                    height: 1964,
                    refresh_mhz: 120_000,
                    scale: 2.0,
                    enabled: true,
                    supersample: Some("hw-kms (5760x3240 -> 3840x2160)".to_string()),
                    hw_cursor: false,
                    hw_cursor_disabled_reason: Some("no ARGB8888 cursor plane".to_string()),
                    vrr_enabled: true,
                    vrr_capable: true,
                    has_underlay_overlay_plane: false,
                },
                OutputSummary {
                    name: "DP-1".to_string(),
                    width: 2560,
                    height: 1440,
                    refresh_mhz: 59_950,
                    scale: 1.0,
                    enabled: false,
                    supersample: None,
                    hw_cursor: false,
                    hw_cursor_disabled_reason: None,
                    vrr_enabled: false,
                    vrr_capable: false,
                    has_underlay_overlay_plane: false,
                },
            ],
        };
        assert_eq!(
            format_system_info(&split),
            concat!(
                "Tema 0.1.0\n",
                "  DRM:      kms=/dev/dri/card1 (apple-drm), render=/dev/dri/renderD128 (drm_aurora)\n",
                "  Renderer: opengl (GBM PrimaryLease)\n",
                "  DRM caps: atomic=yes, async_flip=no, syncobj=yes, color_pipeline=no, cursor_hotspot=yes\n",
                "  Skipped:  /dev/dri/card0 (drm_aurora: render-only, no KMS)\n",
                "  Output:   eDP-1 3024x1964@120.00Hz scale=2.00 supersample=hw-kms (5760x3240 -> 3840x2160) hw_cursor=no (no ARGB8888 cursor plane) vrr=on\n",
                "  Output:   DP-1 2560x1440@59.95Hz scale=1.00 supersample=off hw_cursor=no vrr=off (disabled)\n",
            )
        );

        let empty = SystemInfo {
            compositor_version: "0.1.0".to_string(),
            drm_devices: Vec::new(),
            skipped_drm_devices: Vec::new(),
            outputs: Vec::new(),
        };
        assert_eq!(format_system_info(&empty), "Tema 0.1.0\n  DRM:      none\n  Outputs:  none\n");
    }

    #[test]
    fn request_info_and_response_info_json_roundtrip() {
        assert_json(&Request::Info, r#"{"request":"info"}"#);

        let info = SystemInfo {
            compositor_version: "0.1.0".to_string(),
            drm_devices: vec![DrmDeviceInfo {
                kms_node: "/dev/dri/card1".to_string(),
                kms_driver: "apple-drm".to_string(),
                render_node: "/dev/dri/renderD128".to_string(),
                render_driver: Some("drm_aurora".to_string()),
                renderer: "opengl".to_string(),
                allocator_origin: "PrimaryLease".to_string(),
                atomic: true,
                async_flip: false,
                syncobj_timeline: true,
                syncobj_eventfd: true,
                color_pipeline: false,
                cursor_hotspot: true,
            }],
            skipped_drm_devices: vec![SkippedDrmDevice {
                devnode: "/dev/dri/card0".to_string(),
                driver: "drm_aurora".to_string(),
                reason: "render-only, no KMS".to_string(),
            }],
            outputs: vec![OutputSummary {
                name: "eDP-1".to_string(),
                width: 3024,
                height: 1964,
                refresh_mhz: 120_000,
                scale: 2.0,
                enabled: true,
                supersample: Some("hw-kms (5760x3240 -> 3840x2160)".to_string()),
                hw_cursor: false,
                hw_cursor_disabled_reason: Some("no ARGB8888 cursor plane".to_string()),
                vrr_enabled: true,
                vrr_capable: true,
                has_underlay_overlay_plane: false,
            }],
        };

        assert_json(
            &Reply::Ok(Response::Info(info)),
            concat!(
                r#"{"ok":{"info":{"compositor_version":"0.1.0","drm_devices":[{"#,
                r#""kms_node":"/dev/dri/card1","kms_driver":"apple-drm","#,
                r#""render_node":"/dev/dri/renderD128","render_driver":"drm_aurora","#,
                r#""renderer":"opengl","allocator_origin":"PrimaryLease","#,
                r#""atomic":true,"async_flip":false,"syncobj_timeline":true,"#,
                r#""syncobj_eventfd":true,"color_pipeline":false,"cursor_hotspot":true}],"#,
                r#""skipped_drm_devices":[{"devnode":"/dev/dri/card0","driver":"drm_aurora","reason":"render-only, no KMS"}],"#,
                r#""outputs":[{"name":"eDP-1","width":3024,"height":1964,"refresh_mhz":120000,"#,
                r#""scale":2.0,"enabled":true,"supersample":"hw-kms (5760x3240 -> 3840x2160)","#,
                r#""hw_cursor":false,"hw_cursor_disabled_reason":"no ARGB8888 cursor plane","vrr_enabled":true,"vrr_capable":true,"has_underlay_overlay_plane":false}]}}}"#,
            ),
        );
    }

    #[test]
    fn presentation_stats_protocol_and_formatter_round_trip() {
        assert_eq!(PresentationMode::default(), PresentationMode::Idle);
        assert_json(&Request::PresentationStats, r#"{"request":"presentation_stats"}"#);
        assert_json(&Topic::PresentationStats, r#""presentation_stats""#);

        let empty_snap = PresentationStatsSnapshot::default();
        assert_json(
            &Reply::Ok(Response::PresentationStats(empty_snap.clone())),
            r#"{"ok":{"presentation_stats":{"outputs":[]}}}"#,
        );
        assert_json(
            &Event::PresentationStats(empty_snap.clone()),
            r#"{"event":"presentation_stats","outputs":[]}"#,
        );
        assert_eq!(format_presentation_stats(&empty_snap), "No active DRM outputs\n");

        let snap = PresentationStatsSnapshot {
            outputs: vec![
                OutputPresentationStats {
                    output: "eDP-1".to_string(),
                    mode: PresentationMode::Underlay,
                    underlay_flip: Some(UnderlayFlipKind::UnderlayOnly),
                    fallback_reason: None,
                    fps: 60.0,
                    zero_copy_pct: 100,
                    refresh_hz: 120.0,
                    sync_mode: SyncMode::Drr,
                    build_ms: 0.15,
                    gpu_ms: 0.0,
                    kms_ms: 0.42,
                    last_damage_pct: 0.0,
                    fb_damage_clips: true,
                    active_planes: vec![
                        ActivePlaneInfo {
                            role: "primary".to_string(),
                            id: 35,
                            format: "AR24".to_string(),
                        },
                        ActivePlaneInfo {
                            role: "overlay".to_string(),
                            id: 41,
                            format: "AR24".to_string(),
                        },
                    ],
                    frametimes_ms: vec![16.5, 16.75],
                    safety_margin_us: 1000,
                },
                OutputPresentationStats {
                    output: "DP-1".to_string(),
                    mode: PresentationMode::Composited,
                    underlay_flip: None,
                    fallback_reason: Some("blur".to_string()),
                    fps: 119.5,
                    zero_copy_pct: 0,
                    refresh_hz: 120.0,
                    sync_mode: SyncMode::Vrr,
                    build_ms: 0.5,
                    gpu_ms: 1.25,
                    kms_ms: 0.35,
                    last_damage_pct: 42.5,
                    fb_damage_clips: false,
                    active_planes: Vec::new(),
                    frametimes_ms: Vec::new(),
                    safety_margin_us: 1500,
                },
            ],
        };

        let req_json =
            serde_json::to_string(&Reply::Ok(Response::PresentationStats(snap.clone()))).unwrap();
        assert_eq!(
            serde_json::from_str::<Reply>(&req_json).unwrap(),
            Reply::Ok(Response::PresentationStats(snap.clone()))
        );
        let ev_json = serde_json::to_string(&Event::PresentationStats(snap.clone())).unwrap();
        assert_eq!(
            serde_json::from_str::<Event>(&ev_json).unwrap(),
            Event::PresentationStats(snap.clone())
        );

        assert_eq!(
            format_presentation_stats(&snap),
            concat!(
                "eDP-1: UNDERLAY (UL-ONLY)  60.0 FPS  100% ZC  120.00 Hz DRR\n",
                "  timings: build=0.15ms gpu=0.00ms kms=0.42ms  damage=0.0% DC\n",
                "  planes:  P35 AR24 + O41 AR24\n",
                "  frame:   min=16.50ms avg=16.62ms max=16.75ms (2 samples)\n",
                "\n",
                "DP-1: COMPOSITED  119.5 FPS  0% ZC  120.00 Hz VRR  [fallback: blur]\n",
                "  timings: build=0.50ms gpu=1.25ms kms=0.35ms  damage=42.5%\n",
                "  planes:  none\n",
            )
        );
    }

    #[test]
    fn m0_testability_requests_and_fields_roundtrip() {
        assert_json(
            &Request::ForceFullRedraw { output: None },
            r#"{"request":"force_full_redraw"}"#,
        );
        assert_json(
            &Request::ForceFullRedraw { output: Some("DP-1".into()) },
            r#"{"request":"force_full_redraw","output":"DP-1"}"#,
        );
        assert_json(
            &Request::FocusOutput { output: "DP-1".into() },
            r#"{"request":"focus_output","output":"DP-1"}"#,
        );
        assert_json(
            &Request::SetConfigOverride { kdl: None },
            r#"{"request":"set_config_override"}"#,
        );
        assert_json(
            &Request::SetConfigOverride { kdl: Some("decorations { rounding 0 }".into()) },
            r#"{"request":"set_config_override","kdl":"decorations { rounding 0 }"}"#,
        );

        let summary = OutputSummary {
            name: "DP-1".to_string(),
            width: 2560,
            height: 1440,
            refresh_mhz: 120_000,
            scale: 1.0,
            enabled: true,
            supersample: None,
            hw_cursor: true,
            hw_cursor_disabled_reason: None,
            vrr_enabled: true,
            vrr_capable: true,
            has_underlay_overlay_plane: true,
        };
        assert_json(
            &summary,
            r#"{"name":"DP-1","width":2560,"height":1440,"refresh_mhz":120000,"scale":1.0,"enabled":true,"hw_cursor":true,"vrr_enabled":true,"vrr_capable":true,"has_underlay_overlay_plane":true}"#,
        );

        let legacy_summary: OutputSummary = serde_json::from_str(
            r#"{"name":"DP-1","width":2560,"height":1440,"refresh_mhz":120000,"scale":1.0,"enabled":true,"hw_cursor":true,"vrr_enabled":false}"#,
        )
        .unwrap();
        assert!(!legacy_summary.vrr_capable);
        assert!(!legacy_summary.has_underlay_overlay_plane);

        let stats = OutputPresentationStats {
            output: "DP-1".to_string(),
            mode: PresentationMode::Composited,
            underlay_flip: None,
            fallback_reason: None,
            fps: 120.0,
            zero_copy_pct: 0,
            refresh_hz: 120.0,
            sync_mode: SyncMode::Vsync,
            build_ms: 0.2,
            gpu_ms: 0.5,
            kms_ms: 0.3,
            last_damage_pct: 10.0,
            fb_damage_clips: false,
            active_planes: Vec::new(),
            frametimes_ms: Vec::new(),
            safety_margin_us: 1500,
        };
        let json = serde_json::to_string(&stats).unwrap();
        assert_eq!(serde_json::from_str::<OutputPresentationStats>(&json).unwrap(), stats);

        let legacy_stats: OutputPresentationStats = serde_json::from_str(
            r#"{"output":"DP-1","mode":"composited","underlay_flip":null,"fallback_reason":null,"fps":120.0,"zero_copy_pct":0,"refresh_hz":120.0,"sync_mode":"vsync","build_ms":0.2,"gpu_ms":0.5,"kms_ms":0.3,"last_damage_pct":10.0,"fb_damage_clips":false,"active_planes":[],"frametimes_ms":[]}"#,
        )
        .unwrap();
        assert_eq!(legacy_stats.safety_margin_us, 0);
    }
}
