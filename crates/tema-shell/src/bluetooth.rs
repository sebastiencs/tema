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

/// Snapshot of BlueZ adapter and known device state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothState {
    pub available: bool,
    pub powered: bool,
    pub discovering: bool,
    pub adapter_path: Option<String>,
    pub devices: Vec<BluetoothDevice>,
    pub last_error: Option<String>,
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
}
