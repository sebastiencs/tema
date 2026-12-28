/// BlueZ well-known D-Bus service name.
pub const BLUEZ_DEST: &str = "org.bluez";

/// BlueZ ObjectManager root object path.
pub const BLUEZ_ROOT_PATH: &str = "/";

/// BlueZ Adapter1 D-Bus interface name.
pub const BLUEZ_ADAPTER_IFACE: &str = "org.bluez.Adapter1";

/// BlueZ Device1 D-Bus interface name.
pub const BLUEZ_DEVICE_IFACE: &str = "org.bluez.Device1";

/// BlueZ Battery1 D-Bus interface name.
pub const BLUEZ_BATTERY_IFACE: &str = "org.bluez.Battery1";

/// BlueZ AgentManager1 D-Bus object path.
pub const BLUEZ_AGENT_MANAGER_PATH: &str = "/org/bluez";

/// BlueZ AgentManager1 D-Bus interface name.
pub const BLUEZ_AGENT_MANAGER_IFACE: &str = "org.bluez.AgentManager1";

/// Object path where `tema-settings` exports `org.bluez.Agent1`.
pub const BLUEZ_AGENT_PATH: &str = "/org/tema/BluezAgent";

/// Kind of interactive pairing prompt requested by BlueZ `Agent1`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BluetoothPairingKind {
    ConfirmPasskey(u32),
    DisplayPasskey { passkey: u32, entered: u16 },
    DisplayPinCode(String),
    RequestPinCode,
    RequestPasskey,
    Authorize,
    AuthorizeService { uuid: String },
}

/// Active BlueZ `Agent1` pairing prompt awaiting user confirmation or input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BluetoothPairingPrompt {
    pub request_id: u64,
    pub device_path: String,
    pub device_name: String,
    pub kind: BluetoothPairingKind,
}

/// Format a numeric BlueZ passkey as a zero-padded 6-digit string.
pub fn format_passkey(passkey: u32) -> String {
    format!("{:06}", passkey % 1_000_000)
}

/// Map common Bluetooth SIG 16-bit/128-bit profile UUIDs to a human-readable label,
/// falling back to the raw UUID string.
pub fn format_bluetooth_service_uuid(uuid: &str) -> &str {
    let lower = uuid.to_ascii_lowercase();
    let code = lower
        .strip_suffix("-0000-1000-8000-00805f9b34fb")
        .unwrap_or(&lower);
    match code {
        "0000110b" => "Audio Sink (A2DP)",
        "0000110a" => "Audio Source (A2DP)",
        "0000111e" | "0000111f" => "Hands-Free Audio (HFP)",
        "00001108" | "00001112" => "Headset Audio (HSP)",
        "00001124" | "00001812" => "Human Interface Device (HID)",
        "00001105" | "00001106" => "File Transfer (OBEX)",
        "00001115" | "00001116" => "Network Access (PAN)",
        "0000110e" | "0000110c" => "Remote Control (AVRCP)",
        _ => uuid,
    }
}

/// BlueZ `org.bluez.Adapter1.PowerState` normalized state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BluetoothPowerState {
    #[default]
    Off,
    On,
    Enabling,
    Disabling,
    Blocked,
}

impl BluetoothPowerState {
    /// Parse BlueZ `Adapter1.PowerState` string, falling back to `Powered` boolean.
    pub fn from_bluez(raw: Option<&str>, powered: bool) -> Self {
        match raw {
            Some("on") => Self::On,
            Some("off") => Self::Off,
            Some("off-enabling") => Self::Enabling,
            Some("on-disabling") => Self::Disabling,
            Some("off-blocked") => Self::Blocked,
            _ => {
                if powered {
                    Self::On
                } else {
                    Self::Off
                }
            }
        }
    }

    pub fn is_blocked(self) -> bool {
        matches!(self, Self::Blocked)
    }

    pub fn is_transitioning(self) -> bool {
        matches!(self, Self::Enabling | Self::Disabling)
    }
}

/// Snapshot of a BlueZ Bluetooth device from `org.bluez.Device1`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothDevice {
    pub object_path: String,
    pub address: String,
    pub name: String,
    pub icon: Option<String>,
    pub paired: bool,
    pub bonded: bool,
    pub trusted: bool,
    pub blocked: bool,
    pub connected: bool,
    pub services_resolved: bool,
    pub has_name: bool,
    pub battery_pct: Option<u8>,
}

/// In-flight BlueZ device operation for UI progress feedback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BluetoothBusyOp {
    Connecting,
    Pairing,
    Disconnecting,
    Removing,
}

impl BluetoothBusyOp {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Pairing => "Pairing…",
            Self::Disconnecting => "Disconnecting…",
            Self::Removing => "Removing…",
        }
    }
}

/// Snapshot of BlueZ adapter and known device state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothState {
    pub available: bool,
    pub powered: bool,
    pub power_state: BluetoothPowerState,
    pub power_busy: bool,
    pub discovering: bool,
    pub discovery_owned: bool,
    pub discoverable: bool,
    pub pairable: bool,
    pub adapter_path: Option<String>,
    pub devices: Vec<BluetoothDevice>,
    pub last_error: Option<String>,
    pub pending_pairing: Option<BluetoothPairingPrompt>,
    pub busy_device: Option<(String, BluetoothBusyOp)>,
}

/// Bluetooth command dispatched to the background D-Bus runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BluetoothCommand {
    Refresh,
    SetPowered(bool),
    ToggleDiscovery,
    StopDiscovery,
    SetDiscoverable(bool),
    Connect(String),
    Disconnect(String),
    Pair(String),
    CancelOp(String),
    SetTrusted { path: String, trusted: bool },
    SetBlocked { path: String, blocked: bool },
    Remove(String),
    ClearError,
    RespondPairing { request_id: u64, accepted: bool, pin: Option<String> },
}

/// Sort Bluetooth devices with `connected` first, then `paired`, then lexicographically by `name`.
pub fn sort_bt_devices(devices: &mut [BluetoothDevice]) {
    devices.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.paired.cmp(&a.paired))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.object_path.cmp(&b.object_path))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_sorts_connected_and_paired_devices_first() {
        let mut devices = vec![
            BluetoothDevice {
                object_path: "/org/bluez/hci0/dev_4".to_string(),
                address: "00:00:00:00:00:04".to_string(),
                name: "Alpha Discovered".to_string(),
                icon: None,
                paired: false,
                trusted: false,
                connected: false,
                battery_pct: None,
                ..Default::default()
            },
            BluetoothDevice {
                object_path: "/org/bluez/hci0/dev_3".to_string(),
                address: "00:00:00:00:00:03".to_string(),
                name: "Zebra Paired".to_string(),
                icon: None,
                paired: true,
                trusted: false,
                connected: false,
                battery_pct: None,
                ..Default::default()
            },
            BluetoothDevice {
                object_path: "/org/bluez/hci0/dev_2".to_string(),
                address: "00:00:00:00:00:02".to_string(),
                name: "Beta Paired".to_string(),
                icon: None,
                paired: true,
                trusted: false,
                connected: false,
                battery_pct: None,
                ..Default::default()
            },
            BluetoothDevice {
                object_path: "/org/bluez/hci0/dev_1".to_string(),
                address: "00:00:00:00:00:01".to_string(),
                name: "Headphones".to_string(),
                icon: None,
                paired: true,
                trusted: false,
                connected: true,
                battery_pct: None,
                ..Default::default()
            },
            BluetoothDevice {
                object_path: "/org/bluez/hci0/dev_0".to_string(),
                address: "00:00:00:00:00:00".to_string(),
                name: "Earbuds".to_string(),
                icon: None,
                paired: true,
                trusted: false,
                connected: true,
                battery_pct: None,
                ..Default::default()
            },
        ];

        sort_bt_devices(&mut devices);

        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Earbuds", "Headphones", "Beta Paired", "Zebra Paired", "Alpha Discovered",]
        );
    }

    #[test]
    fn bluetooth_pairing_prompt_formats_passkey_six_digits() {
        assert_eq!(format_passkey(0), "000000");
        assert_eq!(format_passkey(42), "000042");
        assert_eq!(format_passkey(123_456), "123456");
        assert_eq!(format_passkey(1_234_567), "234567");

        let prompt = BluetoothPairingPrompt {
            request_id: 7,
            device_path: "/org/bluez/hci0/dev_11_22".to_string(),
            device_name: "Keychron K2".to_string(),
            kind: BluetoothPairingKind::ConfirmPasskey(42),
        };
        assert_eq!(prompt.kind, BluetoothPairingKind::ConfirmPasskey(42));
    }

    #[test]
    fn bluetooth_power_state_parses_all_bluez_values_and_fallback() {
        assert_eq!(BluetoothPowerState::from_bluez(Some("on"), false), BluetoothPowerState::On);
        assert_eq!(BluetoothPowerState::from_bluez(Some("off"), true), BluetoothPowerState::Off);
        assert_eq!(
            BluetoothPowerState::from_bluez(Some("off-enabling"), false),
            BluetoothPowerState::Enabling
        );
        assert_eq!(
            BluetoothPowerState::from_bluez(Some("on-disabling"), true),
            BluetoothPowerState::Disabling
        );
        assert_eq!(
            BluetoothPowerState::from_bluez(Some("off-blocked"), false),
            BluetoothPowerState::Blocked
        );
        assert_eq!(BluetoothPowerState::from_bluez(None, true), BluetoothPowerState::On);
        assert_eq!(BluetoothPowerState::from_bluez(None, false), BluetoothPowerState::Off);
        assert_eq!(
            BluetoothPowerState::from_bluez(Some("unexpected"), true),
            BluetoothPowerState::On
        );
        assert_eq!(
            BluetoothPowerState::from_bluez(Some("unexpected"), false),
            BluetoothPowerState::Off
        );

        assert!(BluetoothPowerState::Blocked.is_blocked());
        assert!(!BluetoothPowerState::Off.is_blocked());
        assert!(BluetoothPowerState::Enabling.is_transitioning());
        assert!(BluetoothPowerState::Disabling.is_transitioning());
        assert!(!BluetoothPowerState::On.is_transitioning());
    }

    #[test]
    fn format_bluetooth_service_uuid_maps_known_profiles_and_fallback() {
        assert_eq!(
            format_bluetooth_service_uuid("0000110b-0000-1000-8000-00805f9b34fb"),
            "Audio Sink (A2DP)"
        );
        assert_eq!(
            format_bluetooth_service_uuid("0000110A-0000-1000-8000-00805f9b34fb"),
            "Audio Source (A2DP)"
        );
        assert_eq!(format_bluetooth_service_uuid("0000111e"), "Hands-Free Audio (HFP)");
        assert_eq!(
            format_bluetooth_service_uuid("0000111f-0000-1000-8000-00805f9b34fb"),
            "Hands-Free Audio (HFP)"
        );
        assert_eq!(format_bluetooth_service_uuid("00001108"), "Headset Audio (HSP)");
        assert_eq!(format_bluetooth_service_uuid("00001112"), "Headset Audio (HSP)");
        assert_eq!(
            format_bluetooth_service_uuid("00001124-0000-1000-8000-00805f9b34fb"),
            "Human Interface Device (HID)"
        );
        assert_eq!(format_bluetooth_service_uuid("00001812"), "Human Interface Device (HID)");
        assert_eq!(format_bluetooth_service_uuid("00001105"), "File Transfer (OBEX)");
        assert_eq!(format_bluetooth_service_uuid("00001106"), "File Transfer (OBEX)");
        assert_eq!(format_bluetooth_service_uuid("00001115"), "Network Access (PAN)");
        assert_eq!(format_bluetooth_service_uuid("00001116"), "Network Access (PAN)");
        assert_eq!(format_bluetooth_service_uuid("0000110e"), "Remote Control (AVRCP)");
        assert_eq!(format_bluetooth_service_uuid("0000110c"), "Remote Control (AVRCP)");

        let custom = "12345678-1234-5678-9abc-def012345678";
        assert_eq!(format_bluetooth_service_uuid(custom), custom);
    }
}
