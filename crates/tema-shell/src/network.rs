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

/// Live connection progress stage reported by NetworkManager for a Wi-Fi device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WifiConnectionStage {
    Connecting,
    Preparing,
    Configuring,
    Authenticating,
    ObtainingIp,
    CheckingIp,
}

impl WifiConnectionStage {
    /// Map a NetworkManager `NMDeviceState` value to an in-progress connection stage.
    pub fn from_nm_device_state(state: u32) -> Option<Self> {
        match state {
            NM_DEVICE_STATE_PREPARE => Some(Self::Preparing),
            NM_DEVICE_STATE_CONFIG => Some(Self::Configuring),
            NM_DEVICE_STATE_NEED_AUTH => Some(Self::Authenticating),
            NM_DEVICE_STATE_IP_CONFIG => Some(Self::ObtainingIp),
            NM_DEVICE_STATE_IP_CHECK => Some(Self::CheckingIp),
            NM_DEVICE_STATE_SECONDARIES => Some(Self::Connecting),
            _ => None,
        }
    }

    /// Human-readable status label for UI progress pills and subtitles.
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Preparing => "Preparing…",
            Self::Configuring => "Configuring…",
            Self::Authenticating => "Authenticating…",
            Self::ObtainingIp => "Obtaining IP…",
            Self::CheckingIp => "Checking IP…",
        }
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
    pub device_name: Option<String>,
    pub ipv4: Option<String>,
    pub mac: Option<String>,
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
/// and killing + reaping on timeout.
pub fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<(bool, String, String), String> {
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
    Ok((status.success(), out, err))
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
}

/// Snapshot of NetworkManager Wi-Fi adapter and access point state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WifiState {
    pub nm_available: bool,
    pub available: bool,
    pub enabled: bool,
    pub device_path: Option<String>,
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
}

/// Wi-Fi command dispatched to the background D-Bus runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetworkCommand {
    Refresh,
    SetWifiEnabled(bool),
    Scan,
    ConnectSsid(String),
    ConnectWithPassword { ssid: String, password: String },
    ForgetSsid(String),
    Disconnect,
    ConnectVpn(String),
    DisconnectVpn(String),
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
            },
            WifiAccessPoint {
                ssid: "Alpha".to_string(),
                strength: 60,
                secured: false,
                active: false,
                saved: false,
            },
            WifiAccessPoint {
                ssid: "Office".to_string(),
                strength: 95,
                secured: true,
                active: false,
                saved: false,
            },
            // Active AP must win over stronger duplicate inactive AP with same SSID.
            WifiAccessPoint {
                ssid: "Office".to_string(),
                strength: 40,
                secured: true,
                active: true,
                saved: false,
            },
            WifiAccessPoint {
                ssid: "Strongest".to_string(),
                strength: 75,
                secured: true,
                active: false,
                saved: false,
            },
            WifiAccessPoint {
                ssid: "Strongest".to_string(),
                strength: 88,
                secured: true,
                active: false,
                saved: false,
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
                },
                WifiAccessPoint {
                    ssid: "Strongest".to_string(),
                    strength: 88,
                    secured: true,
                    active: false,
                    saved: false,
                },
                WifiAccessPoint {
                    ssid: "Alpha".to_string(),
                    strength: 60,
                    secured: false,
                    active: false,
                    saved: false,
                },
                WifiAccessPoint {
                    ssid: "Bravo".to_string(),
                    strength: 60,
                    secured: true,
                    active: false,
                    saved: false,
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
            },
            WifiAccessPoint {
                ssid: "MeshA".to_string(),
                strength: 90,
                secured: true,
                active: true,
                saved: false,
            },
            WifiAccessPoint {
                ssid: "MeshB".to_string(),
                strength: 80,
                secured: true,
                active: false,
                saved: true,
            },
            WifiAccessPoint {
                ssid: "MeshB".to_string(),
                strength: 40,
                secured: true,
                active: false,
                saved: false,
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
                },
                WifiAccessPoint {
                    ssid: "MeshB".to_string(),
                    strength: 80,
                    secured: true,
                    active: false,
                    saved: true,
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
            }
        );
        assert!(state.vpns.is_empty());
        assert_eq!(state.busy_vpn, None);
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
            }
        );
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
}
