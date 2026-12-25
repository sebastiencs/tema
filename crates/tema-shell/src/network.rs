use std::collections::HashMap;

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

/// NetworkManager `DeviceType` value for Wi-Fi devices (`NM_DEVICE_TYPE_WIFI`).
pub const NM_DEVICE_TYPE_WIFI: u32 = 2;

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
    pub available: bool,
    pub enabled: bool,
    pub device_path: Option<String>,
    pub active_ssid: Option<String>,
    pub saved_ssids: Vec<String>,
    pub access_points: Vec<WifiAccessPoint>,
    pub last_error: Option<String>,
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
}
