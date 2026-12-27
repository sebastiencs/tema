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
    DisplayPasskey(u32),
    RequestPinCode,
    RequestPasskey,
    Authorize,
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

/// Snapshot of a BlueZ Bluetooth device from `org.bluez.Device1`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothDevice {
    pub object_path: String,
    pub address: String,
    pub name: String,
    pub icon: Option<String>,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub battery_pct: Option<u8>,
}

/// In-flight BlueZ device operation for UI progress feedback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BluetoothBusyOp {
    Connecting,
    Pairing,
    Disconnecting,
}

impl BluetoothBusyOp {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Pairing => "Pairing…",
            Self::Disconnecting => "Disconnecting…",
        }
    }
}

/// Snapshot of BlueZ adapter and known device state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothState {
    pub available: bool,
    pub powered: bool,
    pub discovering: bool,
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
    Connect(String),
    Disconnect(String),
    Pair(String),
    SetTrusted { path: String, trusted: bool },
    Remove(String),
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
}
