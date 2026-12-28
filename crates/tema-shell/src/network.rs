use std::{
    collections::HashMap,
    io::Read,
    net::Ipv4Addr,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// NetworkManager well-known D-Bus service name.
pub const NM_DEST: &str = "org.freedesktop.NetworkManager";

/// NetworkManager root object path.
pub const NM_PATH: &str = "/org/freedesktop/NetworkManager";

/// NetworkManager root D-Bus interface name.
pub const NM_IFACE: &str = "org.freedesktop.NetworkManager";

/// NetworkManager Device D-Bus interface name.
pub const NM_DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";

/// NetworkManager Wireless Device D-Bus interface name.
pub const NM_WIRELESS_IFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";

/// NetworkManager AccessPoint D-Bus interface name.
pub const NM_AP_IFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";

/// NetworkManager Settings object path.
pub const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";

/// NetworkManager Settings D-Bus interface name.
pub const NM_SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";

/// NetworkManager Settings Connection D-Bus interface name.
pub const NM_SETTINGS_CONN_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";

/// NetworkManager `DeviceType` value for Ethernet devices (`NM_DEVICE_TYPE_ETHERNET`).
pub const NM_DEVICE_TYPE_ETHERNET: u32 = 1;

/// NetworkManager `DeviceType` value for Wi-Fi devices (`NM_DEVICE_TYPE_WIFI`).
pub const NM_DEVICE_TYPE_WIFI: u32 = 2;

/// NetworkManager `DeviceState` values (`NMDeviceState`).
pub const NM_DEVICE_STATE_UNKNOWN: u32 = 0;
pub const NM_DEVICE_STATE_UNMANAGED: u32 = 10;
pub const NM_DEVICE_STATE_UNAVAILABLE: u32 = 20;
pub const NM_DEVICE_STATE_DISCONNECTED: u32 = 30;
pub const NM_DEVICE_STATE_PREPARE: u32 = 40;
pub const NM_DEVICE_STATE_CONFIG: u32 = 50;
pub const NM_DEVICE_STATE_NEED_AUTH: u32 = 60;
pub const NM_DEVICE_STATE_IP_CONFIG: u32 = 70;
pub const NM_DEVICE_STATE_IP_CHECK: u32 = 80;
pub const NM_DEVICE_STATE_SECONDARIES: u32 = 90;
pub const NM_DEVICE_STATE_ACTIVATED: u32 = 100;
pub const NM_DEVICE_STATE_DEACTIVATING: u32 = 110;
pub const NM_DEVICE_STATE_FAILED: u32 = 120;

/// NetworkManager `DeviceStateReason` values (`NMDeviceStateReason`).
pub const NM_DEVICE_STATE_REASON_NONE: u32 = 0;
pub const NM_DEVICE_STATE_REASON_UNKNOWN: u32 = 1;
pub const NM_DEVICE_STATE_REASON_CONFIG_FAILED: u32 = 4;
pub const NM_DEVICE_STATE_REASON_IP_CONFIG_UNAVAILABLE: u32 = 5;
pub const NM_DEVICE_STATE_REASON_IP_CONFIG_EXPIRED: u32 = 6;
pub const NM_DEVICE_STATE_REASON_NO_SECRETS: u32 = 7;
pub const NM_DEVICE_STATE_REASON_SUPPLICANT_DISCONNECT: u32 = 8;
pub const NM_DEVICE_STATE_REASON_SUPPLICANT_CONFIG_FAILED: u32 = 9;
pub const NM_DEVICE_STATE_REASON_SUPPLICANT_FAILED: u32 = 10;
pub const NM_DEVICE_STATE_REASON_SUPPLICANT_TIMEOUT: u32 = 11;
pub const NM_DEVICE_STATE_REASON_DHCP_START_FAILED: u32 = 15;
pub const NM_DEVICE_STATE_REASON_DHCP_ERROR: u32 = 16;
pub const NM_DEVICE_STATE_REASON_DHCP_FAILED: u32 = 17;
pub const NM_DEVICE_STATE_REASON_USER_REQUESTED: u32 = 39;
pub const NM_DEVICE_STATE_REASON_SSID_NOT_FOUND: u32 = 53;
pub const NM_DEVICE_STATE_REASON_SECONDARY_CONNECTION_FAILED: u32 = 54;

/// Return `true` if `reason` indicates an authentication or wrong-password failure.
pub fn is_nm_auth_failure_reason(reason: u32) -> bool {
    matches!(
        reason,
        NM_DEVICE_STATE_REASON_NO_SECRETS
            | NM_DEVICE_STATE_REASON_SUPPLICANT_DISCONNECT
            | NM_DEVICE_STATE_REASON_SUPPLICANT_FAILED
            | NM_DEVICE_STATE_REASON_SUPPLICANT_TIMEOUT
    )
}

/// Format a human-readable error message for a NetworkManager Wi-Fi failure reason.
pub fn nm_failure_reason_message(ssid: &str, reason: u32) -> String {
    match reason {
        NM_DEVICE_STATE_REASON_NO_SECRETS
        | NM_DEVICE_STATE_REASON_SUPPLICANT_DISCONNECT
        | NM_DEVICE_STATE_REASON_SUPPLICANT_FAILED
        | NM_DEVICE_STATE_REASON_SUPPLICANT_TIMEOUT => {
            format!("Authentication failed for \"{ssid}\" (wrong password or rejected)")
        }
        NM_DEVICE_STATE_REASON_SSID_NOT_FOUND => {
            format!("Network \"{ssid}\" not found or out of range")
        }
        NM_DEVICE_STATE_REASON_IP_CONFIG_UNAVAILABLE
        | NM_DEVICE_STATE_REASON_IP_CONFIG_EXPIRED
        | NM_DEVICE_STATE_REASON_DHCP_START_FAILED
        | NM_DEVICE_STATE_REASON_DHCP_ERROR
        | NM_DEVICE_STATE_REASON_DHCP_FAILED => {
            format!("Could not obtain IP address for \"{ssid}\"")
        }
        NM_DEVICE_STATE_REASON_SECONDARY_CONNECTION_FAILED => {
            format!("Secondary connection (VPN) failed for \"{ssid}\"")
        }
        NM_DEVICE_STATE_REASON_CONFIG_FAILED | NM_DEVICE_STATE_REASON_SUPPLICANT_CONFIG_FAILED => {
            format!("Failed to configure connection for \"{ssid}\"")
        }
        _ => format!("Failed to connect to \"{ssid}\""),
    }
}

/// Live connection progress stage reported by NetworkManager for a Wi-Fi device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WifiConnectionStage {
    Connecting,
    Preparing,
    Authenticating,
    ObtainingIp,
    CheckingIp,
    Secondaries,
    Disconnecting,
}

impl WifiConnectionStage {
    /// Map a NetworkManager `NMDeviceState` value to an in-progress connection stage.
    pub fn from_nm_device_state(state: u32) -> Option<Self> {
        match state {
            NM_DEVICE_STATE_PREPARE => Some(Self::Preparing),
            NM_DEVICE_STATE_CONFIG | NM_DEVICE_STATE_NEED_AUTH => Some(Self::Authenticating),
            NM_DEVICE_STATE_IP_CONFIG => Some(Self::ObtainingIp),
            NM_DEVICE_STATE_IP_CHECK => Some(Self::CheckingIp),
            NM_DEVICE_STATE_SECONDARIES => Some(Self::Secondaries),
            NM_DEVICE_STATE_DEACTIVATING => Some(Self::Disconnecting),
            _ => None,
        }
    }

    /// Human-readable status label for UI progress pills and subtitles.
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Preparing => "Preparing…",
            Self::Authenticating => "Authenticating…",
            Self::ObtainingIp => "Obtaining IP…",
            Self::CheckingIp => "Checking IP…",
            Self::Secondaries => "Starting VPN…",
            Self::Disconnecting => "Disconnecting…",
        }
    }
}

/// Security protocol advertised by a Wi-Fi access point.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WifiSecurity {
    #[default]
    Open,
    Wep,
    WpaPsk,
    Wpa3Sae,
    Enterprise,
}

impl WifiSecurity {
    /// Human-readable security label for UI subtitles.
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Wep => "WEP",
            Self::WpaPsk => "WPA2",
            Self::Wpa3Sae => "WPA3",
            Self::Enterprise => "Enterprise",
        }
    }

    /// NetworkManager `802-11-wireless-security.key-mgmt` value for password-based connections.
    pub fn nm_key_mgmt(self) -> Option<&'static str> {
        match self {
            Self::WpaPsk => Some("wpa-psk"),
            Self::Wpa3Sae => Some("sae"),
            _ => None,
        }
    }
}

/// Classify a NetworkManager access point's security protocol from `Flags`, `WpaFlags`, and `RsnFlags`.
pub fn classify_ap_security(flags: u32, wpa_flags: u32, rsn_flags: u32) -> WifiSecurity {
    const NM_SEC_PSK: u32 = 0x0100;
    const NM_SEC_802_1X: u32 = 0x0200;
    const NM_SEC_SAE: u32 = 0x0400;
    const NM_SEC_SUITE_B_192: u32 = 0x2000;

    if (wpa_flags | rsn_flags) & (NM_SEC_802_1X | NM_SEC_SUITE_B_192) != 0 {
        WifiSecurity::Enterprise
    } else if (rsn_flags & NM_SEC_SAE) != 0 && ((wpa_flags | rsn_flags) & NM_SEC_PSK) == 0 {
        WifiSecurity::Wpa3Sae
    } else if ((wpa_flags | rsn_flags) & NM_SEC_PSK) != 0 {
        WifiSecurity::WpaPsk
    } else if (flags & 0x1) != 0 || wpa_flags != 0 || rsn_flags != 0 {
        WifiSecurity::Wep
    } else {
        WifiSecurity::Open
    }
}

/// Validate a WPA/WPA2/WPA3 passphrase (8..=63 printable ASCII bytes) or 64-hex-digit raw PSK.
pub fn validate_wpa_psk(password: &str) -> Result<(), &'static str> {
    let bytes = password.as_bytes();
    let is_passphrase = (8..=63).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii() && (0x20..=0x7E).contains(b));
    let is_hex_psk = bytes.len() == 64 && bytes.iter().all(|b| b.is_ascii_hexdigit());
    if is_passphrase || is_hex_psk {
        Ok(())
    } else {
        Err("Password must be 8–63 ASCII characters (or 64 hex digits)")
    }
}

/// NetworkManager IP4Config D-Bus interface name.
pub const NM_IP4CONFIG_IFACE: &str = "org.freedesktop.NetworkManager.IP4Config";

/// NetworkManager Active Connection D-Bus interface name.
pub const NM_ACTIVE_CONN_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";

/// Active IPv4 network details for the current connection.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActiveNetworkDetails {
    pub ipv4: Option<String>,
    pub gateway: Option<String>,
    pub dns: Vec<String>,
    pub mac: Option<String>,
}

/// Summary of the primary wired Ethernet interface reported by NetworkManager.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WiredState {
    pub available: bool,
    pub connected: bool,
    pub state: WiredDeviceState,
    pub device_path: Option<String>,
    pub device_name: Option<String>,
    pub ipv4: Option<String>,
    pub mac: Option<String>,
}

/// NetworkManager `NMVpnConnectionState` / `NMActiveConnectionState` unified VPN state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VpnConnectionState {
    #[default]
    Disconnected,
    Prepare,
    NeedAuth,
    Connect,
    IpConfigGet,
    Activated,
    Deactivating,
    Failed,
}

impl VpnConnectionState {
    pub fn from_nm(active_state: u32, vpn_state: Option<u32>) -> Self {
        // NMActiveConnectionState::Deactivating (3) overrides NMVpnConnectionState
        // because NM maps internal deactivating to VpnState::Activated (5).
        if active_state == 3 {
            return Self::Deactivating;
        }
        if let Some(vs) = vpn_state {
            return match vs {
                1 => Self::Prepare,
                2 => Self::NeedAuth,
                3 => Self::Connect,
                4 => Self::IpConfigGet,
                5 => Self::Activated,
                6 => Self::Failed,
                _ => Self::Disconnected,
            };
        }
        // WireGuard / non-VPN.Connection active connections use NMActiveConnectionState.
        match active_state {
            1 => Self::Connect,
            2 => Self::Activated,
            3 => Self::Deactivating,
            _ => Self::Disconnected,
        }
    }

    pub fn is_connecting(self) -> bool {
        matches!(self, Self::Prepare | Self::NeedAuth | Self::Connect | Self::IpConfigGet)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Prepare => "Preparing…",
            Self::NeedAuth => "Authenticating…",
            Self::Connect => "Connecting…",
            Self::IpConfigGet => "Getting IP…",
            Self::Activated => "Connected",
            Self::Deactivating => "Disconnecting…",
            Self::Failed => "Failed",
        }
    }
}

/// Map NetworkManager `NMVpnConnectionStateReason` to a concise user-facing error message.
pub fn format_nm_vpn_reason(reason: u32) -> &'static str {
    match reason {
        3 => "Base network connection disconnected",
        4 => "VPN service stopped",
        5 => "Invalid VPN IP configuration",
        6 => "VPN connection timed out",
        7 => "VPN service timed out",
        8 => "VPN service failed to start",
        9 => "VPN credentials required (no secrets)",
        10 => "VPN authentication failed",
        11 => "VPN connection removed",
        12 => "VPN dependency failed",
        13 => "VPN device failed to initialize",
        14 => "VPN device removed",
        _ => "VPN connection failed",
    }
}

/// Normalized NetworkManager wired Ethernet device state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WiredDeviceState {
    #[default]
    Disconnected,
    Unavailable,
    Connecting,
    Connected,
    Deactivating,
    Failed,
    Unmanaged,
}

impl WiredDeviceState {
    pub fn from_nm_device_state(state: u32) -> Self {
        match state {
            10 => Self::Unmanaged,
            20 => Self::Unavailable,
            40 | 50 | 60 | 70 | 80 | 90 => Self::Connecting,
            100 => Self::Connected,
            110 => Self::Deactivating,
            120 => Self::Failed,
            _ => Self::Disconnected,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "No Cable",
            Self::Disconnected => "Disconnected",
            Self::Connecting => "Connecting…",
            Self::Connected => "Connected",
            Self::Deactivating => "Disconnecting…",
            Self::Failed => "Failed",
            Self::Unmanaged => "Unmanaged",
        }
    }
}

/// Supported VPN configuration file formats for `nmcli connection import`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VpnImportKind {
    #[default]
    WireGuard,
    OpenVpn,
}

impl VpnImportKind {
    pub fn nmcli_type(self) -> &'static str {
        match self {
            Self::WireGuard => "wireguard",
            Self::OpenVpn => "openvpn",
        }
    }

    pub fn from_path(path: &str) -> Option<Self> {
        let lower = path.trim().to_ascii_lowercase();
        if lower.ends_with(".conf") {
            Some(Self::WireGuard)
        } else if lower.ends_with(".ovpn") {
            Some(Self::OpenVpn)
        } else {
            None
        }
    }
}

/// Human-readable label for a NetworkManager VPN connection type + optional `vpn.service-type`.
pub fn format_vpn_type(conn_type: Option<&str>, service_type: Option<&str>) -> String {
    if conn_type == Some("wireguard") {
        return "WireGuard".to_string();
    }
    if let Some(svc) = service_type {
        let lower = svc.to_ascii_lowercase();
        if lower.contains("openvpn") {
            return "OpenVPN".to_string();
        }
        if lower.contains("openconnect") {
            return "OpenConnect".to_string();
        }
        if lower.contains("l2tp") {
            return "L2TP".to_string();
        }
        if lower.contains("strongswan") || lower.contains("libreswan") || lower.contains("ipsec") {
            return "IPsec".to_string();
        }
        if lower.contains("wireguard") {
            return "WireGuard".to_string();
        }
    }
    "VPN".to_string()
}

/// Run a subprocess with bounded wall-clock timeout, draining stdout/stderr without deadlock
/// and killing + reaping on timeout, returning `(exit_code, stdout, stderr)`.
pub fn run_command_with_timeout_code(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<(Option<i32>, String, String), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to run {program}: {err}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut out) = stdout {
            let _ = out.read_to_string(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut err) = stderr {
            let _ = err.read_to_string(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(format!("{program} timed out after {}ms", timeout.as_millis()));
                }
                std::thread::sleep(Duration::from_millis(15).min(remaining));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("failed waiting for {program}: {err}"));
            }
        }
    };

    let out = stdout_handle.join().unwrap_or_default();
    let err = stderr_handle.join().unwrap_or_default();
    Ok((status.code(), out, err))
}

/// Run a subprocess with bounded wall-clock timeout, draining stdout/stderr without deadlock
/// and killing + reaping on timeout.
pub fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<(bool, String, String), String> {
    let (code, out, err) = run_command_with_timeout_code(program, args, timeout)?;
    Ok((code == Some(0), out, err))
}

/// In-flight VPN connect/disconnect operation for UI progress feedback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VpnBusyOp {
    Connecting,
    Disconnecting,
}

impl VpnBusyOp {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Disconnecting => "Disconnecting…",
        }
    }
}

/// Saved or active NetworkManager VPN / WireGuard profile.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VpnConnection {
    pub name: String,
    pub uuid: String,
    pub active: bool,
    pub state: VpnConnectionState,
    pub connection_path: String,
    pub active_path: Option<String>,
    pub vpn_type: String,
    pub autoconnect: bool,
    pub ipv4: Option<String>,
}

/// Summary of a visible Wi-Fi access point reported by NetworkManager.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WifiAccessPoint {
    pub ssid: String,
    pub strength: u8, // 0..=100
    pub secured: bool,
    pub active: bool,
    pub saved: bool,
    pub ap_path: String,
    pub security: WifiSecurity,
}

/// Snapshot of NetworkManager Wi-Fi adapter and access point state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WifiState {
    pub nm_available: bool,
    pub available: bool,
    pub enabled: bool,
    pub hardware_blocked: bool,
    pub device_path: Option<String>,
    pub device_state: u32,
    pub active_ssid: Option<String>,
    pub saved_ssids: Vec<String>,
    pub access_points: Vec<WifiAccessPoint>,
    pub scanning: bool,
    pub connecting_ssid: Option<String>,
    pub connecting_stage: Option<WifiConnectionStage>,
    pub last_error: Option<String>,
    pub active_details: Option<ActiveNetworkDetails>,
    pub wired: WiredState,
    pub vpns: Vec<VpnConnection>,
    pub busy_vpn: Option<(String, VpnBusyOp)>,
    pub vpn_last_error: Option<String>,
}

/// Grace window before clearing an in-flight `connecting_ssid` when NM has not yet entered a connect stage.
pub const WIFI_CONNECT_GRACE: Duration = Duration::from_secs(5);

/// Maximum wall-clock duration for a Wi-Fi connection attempt before reporting a timeout.
pub const WIFI_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How `reconcile_wifi_connection_state` instructs the caller to update `last_error`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WifiErrorUpdate {
    Keep,
    Clear,
    Set(String),
}

/// Pure input state for `reconcile_wifi_connection_state`.
#[derive(Clone, Debug)]
pub struct WifiReconcileInput<'a> {
    pub prev_connecting_ssid: Option<&'a str>,
    pub prev_connecting_stage: Option<WifiConnectionStage>,
    pub connecting_elapsed: Option<Duration>,
    pub next_available: bool,
    pub next_enabled: bool,
    pub next_hardware_blocked: bool,
    pub next_active_ssid: Option<&'a str>,
    pub nm_connecting_ssid: Option<&'a str>,
    pub wifi_dev_state: u32,
    pub last_failure_reason: Option<u32>,
    pub cmd_error: Option<String>,
}

/// Pure reconciled Wi-Fi connection state output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WifiReconcileOutput {
    pub connecting_ssid: Option<String>,
    pub connecting_stage: Option<WifiConnectionStage>,
    pub error: WifiErrorUpdate,
    pub clear_tracker: bool,
    pub auth_failed_ssid: Option<String>,
}

/// Reconcile previous in-flight connection tracking with the latest NetworkManager device state.
pub fn reconcile_wifi_connection_state(input: WifiReconcileInput<'_>) -> WifiReconcileOutput {
    if let Some(err) = input.cmd_error {
        return WifiReconcileOutput {
            connecting_ssid: None,
            connecting_stage: None,
            error: WifiErrorUpdate::Set(err),
            clear_tracker: true,
            auth_failed_ssid: None,
        };
    }

    if !input.next_available || !input.next_enabled || input.next_hardware_blocked {
        return WifiReconcileOutput {
            connecting_ssid: None,
            connecting_stage: None,
            error: WifiErrorUpdate::Keep,
            clear_tracker: true,
            auth_failed_ssid: None,
        };
    }

    if let Some(target) = input.prev_connecting_ssid {
        if input.next_active_ssid == Some(target)
            && input.wifi_dev_state == NM_DEVICE_STATE_ACTIVATED
        {
            return WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Clear,
                clear_tracker: true,
                auth_failed_ssid: None,
            };
        }

        if input.wifi_dev_state == NM_DEVICE_STATE_FAILED || input.last_failure_reason.is_some() {
            let reason = input
                .last_failure_reason
                .unwrap_or(NM_DEVICE_STATE_REASON_NONE);
            let error = if reason == NM_DEVICE_STATE_REASON_USER_REQUESTED {
                WifiErrorUpdate::Clear
            } else {
                WifiErrorUpdate::Set(nm_failure_reason_message(target, reason))
            };
            let auth_failed_ssid = is_nm_auth_failure_reason(reason).then(|| target.to_string());
            return WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error,
                clear_tracker: true,
                auth_failed_ssid,
            };
        }

        if input
            .connecting_elapsed
            .is_some_and(|e| e >= WIFI_CONNECT_TIMEOUT)
        {
            return WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Set(format!("Timed out connecting to \"{target}\"")),
                clear_tracker: true,
                auth_failed_ssid: None,
            };
        }

        if let Some(stage) = WifiConnectionStage::from_nm_device_state(input.wifi_dev_state) {
            return WifiReconcileOutput {
                connecting_ssid: Some(target.to_string()),
                connecting_stage: Some(stage),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            };
        }

        if input
            .connecting_elapsed
            .is_none_or(|e| e < WIFI_CONNECT_GRACE)
            && matches!(
                input.prev_connecting_stage,
                Some(WifiConnectionStage::Connecting | WifiConnectionStage::Disconnecting) | None
            )
        {
            return WifiReconcileOutput {
                connecting_ssid: Some(target.to_string()),
                connecting_stage: Some(WifiConnectionStage::Connecting),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            };
        }

        return WifiReconcileOutput {
            connecting_ssid: None,
            connecting_stage: None,
            error: WifiErrorUpdate::Set(format!("Failed to connect to \"{target}\"")),
            clear_tracker: true,
            auth_failed_ssid: None,
        };
    }

    if let Some(stage) = WifiConnectionStage::from_nm_device_state(input.wifi_dev_state) {
        if stage == WifiConnectionStage::Disconnecting {
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: Some(WifiConnectionStage::Disconnecting),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            }
        } else if let Some(nm_ssid) = input.nm_connecting_ssid {
            WifiReconcileOutput {
                connecting_ssid: Some(nm_ssid.to_string()),
                connecting_stage: Some(stage),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            }
        } else {
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: Some(stage),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            }
        }
    } else {
        WifiReconcileOutput {
            connecting_ssid: None,
            connecting_stage: None,
            error: WifiErrorUpdate::Keep,
            clear_tracker: false,
            auth_failed_ssid: None,
        }
    }
}

/// Wi-Fi command dispatched to the background D-Bus runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetworkCommand {
    Refresh,
    SetWifiEnabled(bool),
    Scan,
    ConnectSsid(String),
    ConnectWithPassword { ssid: String, password: String },
    CancelConnect,
    ForgetSsid(String),
    Disconnect,
    ClearError,
    ConnectVpn(String),
    DisconnectVpn(String),
    CancelVpnConnect(String),
    ClearVpnError,
    ImportVpn { path: String, kind: VpnImportKind },
    SetVpnAutoconnect { uuid: String, autoconnect: bool },
    DeleteVpn(String),
}

/// Format a NetworkManager IPv4 `Nameservers` `u32` (network byte order stored in host-endian
/// `u32`) as a dotted-quad string.
pub fn format_ipv4_nm_u32(addr: u32) -> String {
    Ipv4Addr::from(addr.to_ne_bytes()).to_string()
}

/// Decode raw NetworkManager SSID bytes as lossy UTF-8, trimming NULs and rejecting blank SSIDs.
pub fn decode_ssid(raw: &[u8]) -> Option<String> {
    let decoded = String::from_utf8_lossy(raw);
    let trimmed = decoded.trim_matches('\0');
    if trimmed.trim().is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Return `true` if a NetworkManager access point advertises privacy/WEP or WPA/RSN security.
pub fn ap_is_secured(flags: u32, wpa_flags: u32, rsn_flags: u32) -> bool {
    (flags & 0x1) != 0 || wpa_flags != 0 || rsn_flags != 0
}

/// Deduplicate access points by SSID (preferring `active`, then highest `strength`) and sort
/// active first, then descending `strength`, then ascending `ssid`.
pub fn dedup_and_sort_aps(raw: Vec<WifiAccessPoint>) -> Vec<WifiAccessPoint> {
    let mut by_ssid: HashMap<String, WifiAccessPoint> = HashMap::with_capacity(raw.len());
    for ap in raw {
        match by_ssid.get_mut(&ap.ssid) {
            Some(existing) => {
                let saved = existing.saved || ap.saved;
                if (ap.active, ap.strength) > (existing.active, existing.strength) {
                    *existing = ap;
                }
                existing.saved = saved;
            }
            None => {
                by_ssid.insert(ap.ssid.clone(), ap);
            }
        }
    }

    let mut aps: Vec<WifiAccessPoint> = by_ssid.into_values().collect();
    aps.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| b.strength.cmp(&a.strength))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
    aps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_decodes_ssids_checks_security_dedups_and_sorts_active_first() {
        assert_eq!(decode_ssid(b"HomeNet"), Some("HomeNet".to_string()));
        assert_eq!(decode_ssid(b"Cafe\0\0"), Some("Cafe".to_string()));
        assert_eq!(decode_ssid(b"\0\0"), None);
        assert_eq!(decode_ssid(b"   \t\0"), None);
        assert_eq!(decode_ssid(b""), None);
        assert_eq!(decode_ssid(&[0x41, 0xFF, 0x42]), Some("A\u{FFFD}B".to_string()));

        assert!(!ap_is_secured(0, 0, 0));
        assert!(!ap_is_secured(0x2, 0, 0));
        assert!(ap_is_secured(0x1, 0, 0));
        assert!(ap_is_secured(0, 0x1, 0));
        assert!(ap_is_secured(0, 0, 0x100));

        let raw = vec![
            WifiAccessPoint {
                ssid: "Bravo".to_string(),
                strength: 60,
                secured: true,
                active: false,
                saved: false,
                ..Default::default()
            },
            WifiAccessPoint {
                ssid: "Alpha".to_string(),
                strength: 60,
                secured: false,
                active: false,
                saved: false,
                ..Default::default()
            },
            WifiAccessPoint {
                ssid: "Office".to_string(),
                strength: 95,
                secured: true,
                active: false,
                saved: false,
                ..Default::default()
            },
            // Active AP must win over stronger duplicate inactive AP with same SSID.
            WifiAccessPoint {
                ssid: "Office".to_string(),
                strength: 40,
                secured: true,
                active: true,
                saved: false,
                ..Default::default()
            },
            WifiAccessPoint {
                ssid: "Strongest".to_string(),
                strength: 75,
                secured: true,
                active: false,
                saved: false,
                ..Default::default()
            },
            WifiAccessPoint {
                ssid: "Strongest".to_string(),
                strength: 88,
                secured: true,
                active: false,
                saved: false,
                ..Default::default()
            },
        ];

        let sorted = dedup_and_sort_aps(raw);
        assert_eq!(
            sorted,
            vec![
                WifiAccessPoint {
                    ssid: "Office".to_string(),
                    strength: 40,
                    secured: true,
                    active: true,
                    saved: false,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "Strongest".to_string(),
                    strength: 88,
                    secured: true,
                    active: false,
                    saved: false,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "Alpha".to_string(),
                    strength: 60,
                    secured: false,
                    active: false,
                    saved: false,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "Bravo".to_string(),
                    strength: 60,
                    secured: true,
                    active: false,
                    saved: false,
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn dedup_and_sort_aps_preserves_saved_flag_across_duplicate_bssids() {
        let raw = vec![
            WifiAccessPoint {
                ssid: "MeshA".to_string(),
                strength: 50,
                secured: true,
                active: false,
                saved: true,
                ..Default::default()
            },
            WifiAccessPoint {
                ssid: "MeshA".to_string(),
                strength: 90,
                secured: true,
                active: true,
                saved: false,
                ..Default::default()
            },
            WifiAccessPoint {
                ssid: "MeshB".to_string(),
                strength: 80,
                secured: true,
                active: false,
                saved: true,
                ..Default::default()
            },
            WifiAccessPoint {
                ssid: "MeshB".to_string(),
                strength: 40,
                secured: true,
                active: false,
                saved: false,
                ..Default::default()
            },
        ];

        let sorted = dedup_and_sort_aps(raw);
        assert_eq!(
            sorted,
            vec![
                WifiAccessPoint {
                    ssid: "MeshA".to_string(),
                    strength: 90,
                    secured: true,
                    active: true,
                    saved: true,
                    ..Default::default()
                },
                WifiAccessPoint {
                    ssid: "MeshB".to_string(),
                    strength: 80,
                    secured: true,
                    active: false,
                    saved: true,
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn network_formats_ipv4_and_defaults_wired_vpn() {
        assert_eq!(format_ipv4_nm_u32(u32::from_ne_bytes([192, 168, 1, 1])), "192.168.1.1");
        assert_eq!(format_ipv4_nm_u32(u32::from_ne_bytes([1, 0, 0, 1])), "1.0.0.1");
        assert_eq!(format_ipv4_nm_u32(0x0808_0808), "8.8.8.8");

        let state = WifiState::default();
        assert!(!state.nm_available);
        assert_eq!(state.active_details, None);
        assert_eq!(
            state.wired,
            WiredState {
                available: false,
                connected: false,
                device_name: None,
                ipv4: None,
                mac: None,
                ..Default::default()
            }
        );
        assert!(state.vpns.is_empty());
        assert_eq!(state.busy_vpn, None);
        assert_eq!(state.vpn_last_error, None);
        assert_eq!(VpnBusyOp::Connecting.label(), "Connecting…");
        assert_eq!(VpnBusyOp::Disconnecting.label(), "Disconnecting…");
        assert_eq!(
            ActiveNetworkDetails::default(),
            ActiveNetworkDetails { ipv4: None, gateway: None, dns: Vec::new(), mac: None }
        );
        assert_eq!(
            VpnConnection::default(),
            VpnConnection {
                name: String::new(),
                uuid: String::new(),
                active: false,
                connection_path: String::new(),
                active_path: None,
                vpn_type: String::new(),
                autoconnect: false,
                ipv4: None,
                ..Default::default()
            }
        );
    }

    #[test]
    fn vpn_connection_state_maps_nm_states_and_deactivating_override() {
        // NMActiveConnectionState::Deactivating (3) overrides NMVpnConnectionState::Activated (5).
        assert_eq!(VpnConnectionState::from_nm(3, Some(5)), VpnConnectionState::Deactivating);
        assert_eq!(VpnConnectionState::from_nm(3, Some(3)), VpnConnectionState::Deactivating);
        assert_eq!(VpnConnectionState::from_nm(3, None), VpnConnectionState::Deactivating);

        assert_eq!(VpnConnectionState::from_nm(1, Some(1)), VpnConnectionState::Prepare);
        assert_eq!(VpnConnectionState::from_nm(1, Some(2)), VpnConnectionState::NeedAuth);
        assert_eq!(VpnConnectionState::from_nm(1, Some(3)), VpnConnectionState::Connect);
        assert_eq!(VpnConnectionState::from_nm(1, Some(4)), VpnConnectionState::IpConfigGet);
        assert_eq!(VpnConnectionState::from_nm(2, Some(5)), VpnConnectionState::Activated);
        assert_eq!(VpnConnectionState::from_nm(4, Some(6)), VpnConnectionState::Failed);
        assert_eq!(VpnConnectionState::from_nm(4, Some(7)), VpnConnectionState::Disconnected);
        assert_eq!(VpnConnectionState::from_nm(0, Some(0)), VpnConnectionState::Disconnected);

        // WireGuard / non-VPN.Connection active connections use NMActiveConnectionState.
        assert_eq!(VpnConnectionState::from_nm(1, None), VpnConnectionState::Connect);
        assert_eq!(VpnConnectionState::from_nm(2, None), VpnConnectionState::Activated);
        assert_eq!(VpnConnectionState::from_nm(0, None), VpnConnectionState::Disconnected);
        assert_eq!(VpnConnectionState::from_nm(4, None), VpnConnectionState::Disconnected);

        assert!(VpnConnectionState::Prepare.is_connecting());
        assert!(VpnConnectionState::NeedAuth.is_connecting());
        assert!(VpnConnectionState::Connect.is_connecting());
        assert!(VpnConnectionState::IpConfigGet.is_connecting());
        assert!(!VpnConnectionState::Disconnected.is_connecting());
        assert!(!VpnConnectionState::Activated.is_connecting());
        assert!(!VpnConnectionState::Deactivating.is_connecting());
        assert!(!VpnConnectionState::Failed.is_connecting());

        assert_eq!(VpnConnectionState::Disconnected.label(), "Disconnected");
        assert_eq!(VpnConnectionState::Prepare.label(), "Preparing…");
        assert_eq!(VpnConnectionState::NeedAuth.label(), "Authenticating…");
        assert_eq!(VpnConnectionState::Connect.label(), "Connecting…");
        assert_eq!(VpnConnectionState::IpConfigGet.label(), "Getting IP…");
        assert_eq!(VpnConnectionState::Activated.label(), "Connected");
        assert_eq!(VpnConnectionState::Deactivating.label(), "Disconnecting…");
        assert_eq!(VpnConnectionState::Failed.label(), "Failed");

        assert_eq!(format_nm_vpn_reason(3), "Base network connection disconnected");
        assert_eq!(format_nm_vpn_reason(4), "VPN service stopped");
        assert_eq!(format_nm_vpn_reason(5), "Invalid VPN IP configuration");
        assert_eq!(format_nm_vpn_reason(6), "VPN connection timed out");
        assert_eq!(format_nm_vpn_reason(7), "VPN service timed out");
        assert_eq!(format_nm_vpn_reason(8), "VPN service failed to start");
        assert_eq!(format_nm_vpn_reason(9), "VPN credentials required (no secrets)");
        assert_eq!(format_nm_vpn_reason(10), "VPN authentication failed");
        assert_eq!(format_nm_vpn_reason(11), "VPN connection removed");
        assert_eq!(format_nm_vpn_reason(0), "VPN connection failed");
    }

    #[test]
    fn vpn_reason_maps_active_connection_codes_12_to_14() {
        assert_eq!(format_nm_vpn_reason(12), "VPN dependency failed");
        assert_eq!(format_nm_vpn_reason(13), "VPN device failed to initialize");
        assert_eq!(format_nm_vpn_reason(14), "VPN device removed");
    }

    #[test]
    fn wired_device_state_maps_nm_device_states() {
        assert_eq!(
            WiredDeviceState::from_nm_device_state(NM_DEVICE_STATE_UNMANAGED),
            WiredDeviceState::Unmanaged
        );
        assert_eq!(
            WiredDeviceState::from_nm_device_state(NM_DEVICE_STATE_UNAVAILABLE),
            WiredDeviceState::Unavailable
        );
        assert_eq!(
            WiredDeviceState::from_nm_device_state(NM_DEVICE_STATE_DISCONNECTED),
            WiredDeviceState::Disconnected
        );
        for s in [
            NM_DEVICE_STATE_PREPARE,
            NM_DEVICE_STATE_CONFIG,
            NM_DEVICE_STATE_NEED_AUTH,
            NM_DEVICE_STATE_IP_CONFIG,
            NM_DEVICE_STATE_IP_CHECK,
            NM_DEVICE_STATE_SECONDARIES,
        ] {
            assert_eq!(WiredDeviceState::from_nm_device_state(s), WiredDeviceState::Connecting);
        }
        assert_eq!(
            WiredDeviceState::from_nm_device_state(NM_DEVICE_STATE_ACTIVATED),
            WiredDeviceState::Connected
        );
        assert_eq!(
            WiredDeviceState::from_nm_device_state(NM_DEVICE_STATE_DEACTIVATING),
            WiredDeviceState::Deactivating
        );
        assert_eq!(
            WiredDeviceState::from_nm_device_state(NM_DEVICE_STATE_FAILED),
            WiredDeviceState::Failed
        );
        assert_eq!(
            WiredDeviceState::from_nm_device_state(NM_DEVICE_STATE_UNKNOWN),
            WiredDeviceState::Disconnected
        );

        assert_eq!(WiredDeviceState::Unavailable.label(), "No Cable");
        assert_eq!(WiredDeviceState::Disconnected.label(), "Disconnected");
        assert_eq!(WiredDeviceState::Connecting.label(), "Connecting…");
        assert_eq!(WiredDeviceState::Connected.label(), "Connected");
        assert_eq!(WiredDeviceState::Deactivating.label(), "Disconnecting…");
        assert_eq!(WiredDeviceState::Failed.label(), "Failed");
        assert_eq!(WiredDeviceState::Unmanaged.label(), "Unmanaged");
    }

    #[test]
    fn vpn_type_formatting_and_import_kind_detection() {
        assert_eq!(format_vpn_type(Some("wireguard"), None), "WireGuard");
        assert_eq!(
            format_vpn_type(Some("vpn"), Some("org.freedesktop.NetworkManager.openvpn")),
            "OpenVPN"
        );
        assert_eq!(
            format_vpn_type(Some("vpn"), Some("org.freedesktop.NetworkManager.openconnect")),
            "OpenConnect"
        );
        assert_eq!(
            format_vpn_type(Some("vpn"), Some("org.freedesktop.NetworkManager.strongswan")),
            "IPsec"
        );
        assert_eq!(
            format_vpn_type(Some("vpn"), Some("org.freedesktop.NetworkManager.libreswan")),
            "IPsec"
        );
        assert_eq!(
            format_vpn_type(Some("vpn"), Some("org.freedesktop.NetworkManager.ipsec")),
            "IPsec"
        );
        assert_eq!(
            format_vpn_type(Some("vpn"), Some("org.freedesktop.NetworkManager.l2tp")),
            "L2TP"
        );
        assert_eq!(format_vpn_type(Some("vpn"), Some("com.example.custom")), "VPN");
        assert_eq!(format_vpn_type(None, None), "VPN");

        assert_eq!(VpnImportKind::from_path(" /tmp/wg0.CONF "), Some(VpnImportKind::WireGuard));
        assert_eq!(VpnImportKind::from_path("client.ovpn"), Some(VpnImportKind::OpenVpn));
        assert_eq!(VpnImportKind::from_path("profile.txt"), None);
        assert_eq!(VpnImportKind::WireGuard.nmcli_type(), "wireguard");
        assert_eq!(VpnImportKind::OpenVpn.nmcli_type(), "openvpn");
    }

    #[test]
    fn run_command_with_timeout_handles_success_and_timeout() {
        let (ok, out, _err) =
            run_command_with_timeout("sh", &["-c", "printf hello"], Duration::from_secs(2))
                .expect("sh should succeed");
        assert!(ok);
        assert_eq!(out, "hello");

        let timed_out = run_command_with_timeout("sleep", &["10"], Duration::from_millis(50));
        assert!(timed_out.is_err(), "expected timeout error, got {timed_out:?}");
    }

    #[test]
    fn nm_device_state_maps_all_stages() {
        assert_eq!(WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_UNKNOWN), None);
        assert_eq!(WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_UNMANAGED), None);
        assert_eq!(WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_UNAVAILABLE), None);
        assert_eq!(WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_DISCONNECTED), None);
        assert_eq!(
            WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_PREPARE),
            Some(WifiConnectionStage::Preparing)
        );
        assert_eq!(
            WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_CONFIG),
            Some(WifiConnectionStage::Authenticating)
        );
        assert_eq!(
            WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_NEED_AUTH),
            Some(WifiConnectionStage::Authenticating)
        );
        assert_eq!(
            WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_IP_CONFIG),
            Some(WifiConnectionStage::ObtainingIp)
        );
        assert_eq!(
            WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_IP_CHECK),
            Some(WifiConnectionStage::CheckingIp)
        );
        assert_eq!(
            WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_SECONDARIES),
            Some(WifiConnectionStage::Secondaries)
        );
        assert_eq!(WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_ACTIVATED), None);
        assert_eq!(
            WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_DEACTIVATING),
            Some(WifiConnectionStage::Disconnecting)
        );
        assert_eq!(WifiConnectionStage::from_nm_device_state(NM_DEVICE_STATE_FAILED), None);

        assert_eq!(WifiConnectionStage::Connecting.label(), "Connecting…");
        assert_eq!(WifiConnectionStage::Preparing.label(), "Preparing…");
        assert_eq!(WifiConnectionStage::Authenticating.label(), "Authenticating…");
        assert_eq!(WifiConnectionStage::ObtainingIp.label(), "Obtaining IP…");
        assert_eq!(WifiConnectionStage::CheckingIp.label(), "Checking IP…");
        assert_eq!(WifiConnectionStage::Secondaries.label(), "Starting VPN…");
        assert_eq!(WifiConnectionStage::Disconnecting.label(), "Disconnecting…");
    }

    #[test]
    fn nm_failure_reason_messages_and_auth_classification() {
        for r in [
            NM_DEVICE_STATE_REASON_NO_SECRETS,
            NM_DEVICE_STATE_REASON_SUPPLICANT_DISCONNECT,
            NM_DEVICE_STATE_REASON_SUPPLICANT_FAILED,
            NM_DEVICE_STATE_REASON_SUPPLICANT_TIMEOUT,
        ] {
            assert!(is_nm_auth_failure_reason(r));
            assert_eq!(
                nm_failure_reason_message("CafeNet", r),
                "Authentication failed for \"CafeNet\" (wrong password or rejected)"
            );
        }

        assert!(!is_nm_auth_failure_reason(NM_DEVICE_STATE_REASON_SSID_NOT_FOUND));
        assert_eq!(
            nm_failure_reason_message("CafeNet", NM_DEVICE_STATE_REASON_SSID_NOT_FOUND),
            "Network \"CafeNet\" not found or out of range"
        );

        for r in [
            NM_DEVICE_STATE_REASON_IP_CONFIG_UNAVAILABLE,
            NM_DEVICE_STATE_REASON_IP_CONFIG_EXPIRED,
            NM_DEVICE_STATE_REASON_DHCP_START_FAILED,
            NM_DEVICE_STATE_REASON_DHCP_ERROR,
            NM_DEVICE_STATE_REASON_DHCP_FAILED,
        ] {
            assert!(!is_nm_auth_failure_reason(r));
            assert_eq!(
                nm_failure_reason_message("CafeNet", r),
                "Could not obtain IP address for \"CafeNet\""
            );
        }

        assert_eq!(
            nm_failure_reason_message(
                "CafeNet",
                NM_DEVICE_STATE_REASON_SECONDARY_CONNECTION_FAILED
            ),
            "Secondary connection (VPN) failed for \"CafeNet\""
        );
        for r in
            [NM_DEVICE_STATE_REASON_CONFIG_FAILED, NM_DEVICE_STATE_REASON_SUPPLICANT_CONFIG_FAILED]
        {
            assert_eq!(
                nm_failure_reason_message("CafeNet", r),
                "Failed to configure connection for \"CafeNet\""
            );
        }
        assert_eq!(
            nm_failure_reason_message("CafeNet", NM_DEVICE_STATE_REASON_UNKNOWN),
            "Failed to connect to \"CafeNet\""
        );
    }

    #[test]
    fn classify_ap_security_handles_open_wep_wpa2_wpa3_and_enterprise() {
        assert_eq!(classify_ap_security(0, 0, 0), WifiSecurity::Open);
        assert_eq!(classify_ap_security(0x1, 0, 0), WifiSecurity::Wep);
        assert_eq!(classify_ap_security(0, 0x0001, 0), WifiSecurity::Wep);
        assert_eq!(classify_ap_security(0x1, 0x0100, 0), WifiSecurity::WpaPsk);
        assert_eq!(classify_ap_security(0x1, 0, 0x0100), WifiSecurity::WpaPsk);
        // WPA2/WPA3 transition mode (PSK + SAE) -> WpaPsk
        assert_eq!(classify_ap_security(0x1, 0, 0x0100 | 0x0400), WifiSecurity::WpaPsk);
        // Pure WPA3-SAE (SAE without PSK) -> Wpa3Sae
        assert_eq!(classify_ap_security(0x1, 0, 0x0400), WifiSecurity::Wpa3Sae);
        // 802.1X or Suite-B-192 -> Enterprise
        assert_eq!(classify_ap_security(0x1, 0x0200, 0), WifiSecurity::Enterprise);
        assert_eq!(classify_ap_security(0x1, 0, 0x2000), WifiSecurity::Enterprise);
        assert_eq!(classify_ap_security(0x1, 0, 0x0400 | 0x0200), WifiSecurity::Enterprise);

        assert_eq!(WifiSecurity::Open.label(), "Open");
        assert_eq!(WifiSecurity::Wep.label(), "WEP");
        assert_eq!(WifiSecurity::WpaPsk.label(), "WPA2");
        assert_eq!(WifiSecurity::Wpa3Sae.label(), "WPA3");
        assert_eq!(WifiSecurity::Enterprise.label(), "Enterprise");

        assert_eq!(WifiSecurity::Open.nm_key_mgmt(), None);
        assert_eq!(WifiSecurity::Wep.nm_key_mgmt(), None);
        assert_eq!(WifiSecurity::WpaPsk.nm_key_mgmt(), Some("wpa-psk"));
        assert_eq!(WifiSecurity::Wpa3Sae.nm_key_mgmt(), Some("sae"));
        assert_eq!(WifiSecurity::Enterprise.nm_key_mgmt(), None);
    }

    #[test]
    fn validate_wpa_psk_bounds_and_hex() {
        assert!(validate_wpa_psk("1234567").is_err());
        assert!(validate_wpa_psk("12345678").is_ok());
        assert!(validate_wpa_psk(&"a".repeat(63)).is_ok());
        // 64 non-hex ASCII chars are invalid (passphrase max is 63; 64 must be hex)
        assert!(validate_wpa_psk(&"g".repeat(64)).is_err());
        assert!(validate_wpa_psk(&"aF09".repeat(16)).is_ok());
        assert!(validate_wpa_psk(&"a".repeat(65)).is_err());
        // Non-ASCII and control characters are rejected
        assert!(validate_wpa_psk("passw\u{00e9}rd").is_err());
        assert!(validate_wpa_psk("pass\nword").is_err());
        assert!(validate_wpa_psk("pass\x7fword").is_err());
        // Spaces (0x20) and '~' (0x7E) are valid printable ASCII
        assert!(validate_wpa_psk("pass word~").is_ok());
    }

    fn base_reconcile_input<'a>() -> WifiReconcileInput<'a> {
        WifiReconcileInput {
            prev_connecting_ssid: None,
            prev_connecting_stage: None,
            connecting_elapsed: None,
            next_available: true,
            next_enabled: true,
            next_hardware_blocked: false,
            next_active_ssid: None,
            nm_connecting_ssid: None,
            wifi_dev_state: NM_DEVICE_STATE_DISCONNECTED,
            last_failure_reason: None,
            cmd_error: None,
        }
    }

    #[test]
    fn reconcile_survives_deactivating_and_disconnected_during_ap_switch_grace() {
        // Switching from OldNet -> NewNet: NM enters DEACTIVATING while ActiveConnection still points to OldNet.
        let out_deact = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            prev_connecting_stage: Some(WifiConnectionStage::Connecting),
            connecting_elapsed: Some(Duration::from_millis(200)),
            next_active_ssid: None,
            nm_connecting_ssid: Some("OldNet"),
            wifi_dev_state: NM_DEVICE_STATE_DEACTIVATING,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_deact,
            WifiReconcileOutput {
                connecting_ssid: Some("NewNet".to_string()),
                connecting_stage: Some(WifiConnectionStage::Disconnecting),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            }
        );

        // Next NM briefly hits DISCONNECTED before PREPARE; grace window must preserve NewNet.
        let out_disc = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            prev_connecting_stage: Some(WifiConnectionStage::Disconnecting),
            connecting_elapsed: Some(Duration::from_secs(1)),
            wifi_dev_state: NM_DEVICE_STATE_DISCONNECTED,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_disc,
            WifiReconcileOutput {
                connecting_ssid: Some("NewNet".to_string()),
                connecting_stage: Some(WifiConnectionStage::Connecting),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            }
        );

        // Once ACTIVATED on NewNet, connecting clears and any prior error clears.
        let out_ok = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            prev_connecting_stage: Some(WifiConnectionStage::ObtainingIp),
            connecting_elapsed: Some(Duration::from_secs(4)),
            next_active_ssid: Some("NewNet"),
            nm_connecting_ssid: Some("NewNet"),
            wifi_dev_state: NM_DEVICE_STATE_ACTIVATED,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_ok,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Clear,
                clear_tracker: true,
                auth_failed_ssid: None,
            }
        );
    }

    #[test]
    fn reconcile_clears_stuck_connecting_on_fallback_after_grace_and_on_timeout() {
        // After grace window, if NM fell back to ACTIVATED on OldNet (or DISCONNECTED), clear and error.
        let out_fallback = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            prev_connecting_stage: Some(WifiConnectionStage::Connecting),
            connecting_elapsed: Some(WIFI_CONNECT_GRACE),
            next_active_ssid: Some("OldNet"),
            wifi_dev_state: NM_DEVICE_STATE_ACTIVATED,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_fallback,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Set("Failed to connect to \"NewNet\"".to_string()),
                clear_tracker: true,
                auth_failed_ssid: None,
            }
        );

        // Also if prev stage had already progressed (e.g. ObtainingIp) and dropped back to DISCONNECTED
        // even inside grace window, do not re-enter Connecting grace.
        let out_dropped = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            prev_connecting_stage: Some(WifiConnectionStage::ObtainingIp),
            connecting_elapsed: Some(Duration::from_secs(2)),
            wifi_dev_state: NM_DEVICE_STATE_DISCONNECTED,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_dropped,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Set("Failed to connect to \"NewNet\"".to_string()),
                clear_tracker: true,
                auth_failed_ssid: None,
            }
        );

        // Hard timeout even while NM is still in an active stage.
        let out_timeout = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            prev_connecting_stage: Some(WifiConnectionStage::ObtainingIp),
            connecting_elapsed: Some(WIFI_CONNECT_TIMEOUT),
            wifi_dev_state: NM_DEVICE_STATE_IP_CONFIG,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_timeout,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Set("Timed out connecting to \"NewNet\"".to_string()),
                clear_tracker: true,
                auth_failed_ssid: None,
            }
        );

        // Command error overrides immediately, and hardware_blocked clears tracker while keeping error.
        let out_cmd_err = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            cmd_error: Some("Invalid key".to_string()),
            ..base_reconcile_input()
        });
        assert_eq!(
            out_cmd_err,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Set("Invalid key".to_string()),
                clear_tracker: true,
                auth_failed_ssid: None,
            }
        );

        let out_hw_blocked = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("NewNet"),
            next_hardware_blocked: true,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_hw_blocked,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Keep,
                clear_tracker: true,
                auth_failed_ssid: None,
            }
        );
    }

    #[test]
    fn reconcile_surfaces_auth_failure_and_tracks_external_autoconnect() {
        // Auth failure surfaces human-readable error and auth_failed_ssid for profile cleanup.
        let out_auth = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("CorpWifi"),
            prev_connecting_stage: Some(WifiConnectionStage::Authenticating),
            connecting_elapsed: Some(Duration::from_secs(3)),
            wifi_dev_state: NM_DEVICE_STATE_FAILED,
            last_failure_reason: Some(NM_DEVICE_STATE_REASON_NO_SECRETS),
            ..base_reconcile_input()
        });
        assert_eq!(
            out_auth,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Set(
                    "Authentication failed for \"CorpWifi\" (wrong password or rejected)"
                        .to_string()
                ),
                clear_tracker: true,
                auth_failed_ssid: Some("CorpWifi".to_string()),
            }
        );

        // User-requested disconnect clears error instead of setting failure text.
        let out_cancel = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: Some("CorpWifi"),
            wifi_dev_state: NM_DEVICE_STATE_DISCONNECTED,
            last_failure_reason: Some(NM_DEVICE_STATE_REASON_USER_REQUESTED),
            ..base_reconcile_input()
        });
        assert_eq!(
            out_cancel,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: None,
                error: WifiErrorUpdate::Clear,
                clear_tracker: true,
                auth_failed_ssid: None,
            }
        );

        // External autoconnect (prev_connecting_ssid = None) tracks nm_connecting_ssid + stage.
        let out_ext = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: None,
            nm_connecting_ssid: Some("AutoHome"),
            wifi_dev_state: NM_DEVICE_STATE_IP_CONFIG,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_ext,
            WifiReconcileOutput {
                connecting_ssid: Some("AutoHome".to_string()),
                connecting_stage: Some(WifiConnectionStage::ObtainingIp),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            }
        );

        // External DEACTIVATING shows Disconnecting stage with connecting_ssid = None.
        let out_ext_disc = reconcile_wifi_connection_state(WifiReconcileInput {
            prev_connecting_ssid: None,
            nm_connecting_ssid: Some("AutoHome"),
            wifi_dev_state: NM_DEVICE_STATE_DEACTIVATING,
            ..base_reconcile_input()
        });
        assert_eq!(
            out_ext_disc,
            WifiReconcileOutput {
                connecting_ssid: None,
                connecting_stage: Some(WifiConnectionStage::Disconnecting),
                error: WifiErrorUpdate::Keep,
                clear_tracker: false,
                auth_failed_ssid: None,
            }
        );
    }
}
