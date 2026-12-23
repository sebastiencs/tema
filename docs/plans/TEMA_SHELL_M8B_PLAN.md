# `tema-shell` M8b Plan — Control Center Wi-Fi (NetworkManager) & Bluetooth (BlueZ)

Implement the NetworkManager Wi-Fi backend (`network.rs`: wireless toggle, scan, access-point list with SSID/signal/security, active connection & connect/disconnect) and BlueZ Bluetooth backend (`bluetooth.rs`: adapter power toggle, discovery toggle, paired/discovered devices, connect/disconnect) inside `DbusRuntime`, and integrate interactive Wi-Fi & Bluetooth panels into `ControlCenterView` and `tema-shell` — completing full Quickshell parity!

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D7, D8, and M8b).
- Base branch: `tema-shell` after M8a (`ControlCenterView` & `ControlCenterSurface`).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M8b)
- `crates/tema-shell/src/dbus.rs` (`DbusRuntime`, `DbusSnapshot`)
- `crates/tema-shell/src/ui/control_center.rs` (`ControlCenterView`, `ControlCenterAction`)
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M8b is done:**
- **NetworkManager Wi-Fi (`network.rs` + `dbus.rs`):**
  - Connects on the system bus to `org.freedesktop.NetworkManager` (`/org/freedesktop/NetworkManager`): reads `WirelessEnabled: bool`, discovers the first Wi-Fi device via `GetDevices() -> Vec<OwnedObjectPath>` where `DeviceType == 2` (`NM_DEVICE_TYPE_WIFI`), caches `device_path: Option<String>`, enumerates `GetAllAccessPoints() -> Vec<OwnedObjectPath>` (`Ssid: ay`, `Strength: u8`, `Flags: u32`, `WpaFlags: u32`, `RsnFlags: u32` with `secured = (flags & 0x1) != 0 || wpa_flags != 0 || rsn_flags != 0`), deduplicates by SSID keeping active/strongest, and tracks `ActiveAccessPoint: OwnedObjectPath` (`"/"` = none).
  - Commands (`NetworkCommand`): `Refresh`, `SetWifiEnabled(bool)`, `Scan` (`RequestScan(&HashMap::<&str, zbus::Variant<'_>>::new())`), `ConnectSsid(String)` (activates matching saved connection via `/org/freedesktop/NetworkManager/Settings` `ListConnections` + `GetSettings` → `ActivateConnection(ooo)` using `ObjectPath`), `Disconnect` (`Device::Disconnect`). All commands refresh and publish the updated snapshot via `update_snapshot`.
- **BlueZ Bluetooth (`bluetooth.rs` + `dbus.rs`):**
  - Connects on the system bus to `org.bluez` (`/`) via `zbus::fdo::ObjectManagerProxy::get_managed_objects()`: selects the lexicographically smallest `org.bluez.Adapter1` object path (`Powered: bool`, `Discovering: bool`) and collects `org.bluez.Device1` objects (`Address`, `Alias` → `Name` → `Address` fallback, `Paired: bool`, `Connected: bool`).
  - Commands (`BluetoothCommand`): `Refresh`, `SetPowered(bool)`, `ToggleDiscovery`, `Connect(object_path)`, `Disconnect(object_path)`. All commands refresh and publish via `update_snapshot`.
- **Control Center Wi-Fi & Bluetooth panels (`ui/control_center.rs` + `bin/tema-shell.rs`):**
  - Interactive **Wi-Fi** (`ToggleWifi(bool)` + `ScanWifi` + up to 3 AP rows with SSID, signal %, and `[*]` lock marker when `available && enabled`; clicking active AP sends `DisconnectWifi`, inactive AP sends `ConnectWifi(ssid)`) and **Bluetooth** (`ToggleBluetooth(bool)` + `ToggleBtDiscovery` + up to 3 paired/connected devices when `available && powered`; clicking connected device sends `DisconnectBluetooth(path)`, disconnected sends `ConnectBluetooth(path)`), with `CC_LOGICAL_H = 660` so all sections fit cleanly without overflow.
  - Refreshes Wi-Fi & Bluetooth snapshots whenever Control Center opens.

**What is out of scope:**
- Captive-portal / WPA-Enterprise passphrase entry dialog (connects to saved NetworkManager connections; new-network password entry can be added as a small follow-up reusing `PasswordInput`).

## Versions

No new crate dependencies. Reuses `zbus 6.8.0` (`OwnedVariant`, `Variant`, `ObjectPath`, `OwnedObjectPath`, `zbus::names::InterfaceName`, `zbus::fdo::{ObjectManagerProxy, PropertiesProxy}`).

## Dependency graph

- **Phase 1** (`network.rs` & `bluetooth.rs` state models + pure helpers + `dbus.rs` NetworkManager & BlueZ D-Bus integration)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/network.rs`, `crates/tema-shell/src/bluetooth.rs`, `crates/tema-shell/src/dbus.rs`
- **Phase 2** (`ui/control_center.rs` Wi-Fi & Bluetooth toggles/panels + `bin/tema-shell.rs` command dispatch & refresh-on-open) — depends on Phase 1
  - Touches: `crates/tema-shell/src/ui/control_center.rs`, `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: NetworkManager (`network.rs`) & BlueZ (`bluetooth.rs`) backends + `dbus.rs` wiring

- **Goal:** Implement `WifiState`/`NetworkCommand` (`network.rs`), `BluetoothState`/`BluetoothCommand` (`bluetooth.rs`), and wire NetworkManager + BlueZ D-Bus queries/commands into `DbusRuntime` (`dbus.rs`).
- **Edit:**
  - `crates/tema-shell/src/lib.rs` (export `pub mod bluetooth; pub mod network;`)
  - `crates/tema-shell/src/network.rs` (create)
  - `crates/tema-shell/src/bluetooth.rs` (create)
  - `crates/tema-shell/src/dbus.rs`

### Contracts

In `crates/tema-shell/src/network.rs`:
```rust
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WifiAccessPoint {
    pub ssid: String,
    pub strength: u8, // 0..=100
    pub secured: bool,
    pub active: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WifiState {
    pub available: bool,
    pub enabled: bool,
    pub device_path: Option<String>,
    pub active_ssid: Option<String>,
    pub access_points: Vec<WifiAccessPoint>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetworkCommand {
    Refresh,
    SetWifiEnabled(bool),
    Scan,
    ConnectSsid(String),
    Disconnect,
}
```
- `pub fn decode_ssid(raw: &[u8]) -> Option<String>`: converts UTF-8 lossy, trims NULs, returns `None` if empty or whitespace-only.
- `pub fn ap_is_secured(flags: u32, wpa_flags: u32, rsn_flags: u32) -> bool`: `(flags & 0x1) != 0 || wpa_flags != 0 || rsn_flags != 0`.
- `pub fn dedup_and_sort_aps(raw: Vec<WifiAccessPoint>) -> Vec<WifiAccessPoint>`: deduplicates by `ssid` (keeping `active == true` or highest `strength`), sorts active first then descending `strength` then `ssid`.

In `crates/tema-shell/src/bluetooth.rs`:
```rust
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothDevice {
    pub object_path: String,
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothState {
    pub available: bool,
    pub powered: bool,
    pub discovering: bool,
    pub adapter_path: Option<String>,
    pub devices: Vec<BluetoothDevice>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BluetoothCommand {
    Refresh,
    SetPowered(bool),
    ToggleDiscovery,
    Connect(String),
    Disconnect(String),
}
```
- `pub fn sort_bt_devices(devices: &mut [BluetoothDevice])`: sorts connected first, then paired, then lexicographically by `name`.

In `crates/tema-shell/src/dbus.rs`:
- Add `pub wifi: WifiState` and `pub bluetooth: BluetoothState` to `DbusSnapshot`, and `pub fn send_network(&self, cmd: NetworkCommand)` / `pub fn send_bluetooth(&self, cmd: BluetoothCommand)` to `DbusRuntime`.
- Query initial NetworkManager & BlueZ state at `run_dbus_loop` startup (gracefully leaving `available = false` if absent) and handle `RuntimeCommand::Network` & `RuntimeCommand::Bluetooth` in **both** `try_recv` and `LoopEvent::Cmd` dispatch sites, refreshing and publishing the updated snapshot via `update_snapshot` after every command.
- **Exact `zbus 6.8.0` NetworkManager D-Bus calls** (on system bus `org.freedesktop.NetworkManager`):
  - Discovery: read `org.freedesktop.NetworkManager` `WirelessEnabled: bool` and `GetDevices() -> Vec<zbus::OwnedObjectPath>` at `/org/freedesktop/NetworkManager`; check `org.freedesktop.NetworkManager.Device` `DeviceType: u32 == 2`; store `device_path`; read `org.freedesktop.NetworkManager.Device.Wireless` `GetAllAccessPoints() -> Vec<zbus::OwnedObjectPath>` and `ActiveAccessPoint: zbus::OwnedObjectPath` (`"/"` = none); for each AP read `org.freedesktop.NetworkManager.AccessPoint` properties `Ssid` (`Vec<u8>` via `v.try_clone()` → `Vec::<u8>::try_from(...)` or `Variant::Array`!), `Strength: u8`, `Flags: u32`, `WpaFlags: u32`, `RsnFlags: u32` using `ap_is_secured`.
  - `SetWifiEnabled(enabled)`: `PropertiesProxy::set(InterfaceName::from_static_str_unchecked("org.freedesktop.NetworkManager"), "WirelessEnabled", &zbus::Variant::from(enabled))`.
  - `Scan`: `org.freedesktop.NetworkManager.Device.Wireless::RequestScan(&HashMap::<&str, zbus::Variant<'_>>::new())`.
  - `ConnectSsid(ssid)`: call `org.freedesktop.NetworkManager.Settings::ListConnections() -> Vec<zbus::OwnedObjectPath>` at `/org/freedesktop/NetworkManager/Settings`; for each connection call `org.freedesktop.NetworkManager.Settings.Connection::GetSettings() -> HashMap<String, HashMap<String, zbus::OwnedVariant>>` checking `"802-11-wireless"` → `"ssid"` bytes == `ssid.as_bytes()`; convert `let dev_path = zbus::ObjectPath::try_from(dev_path_str.as_str())?;` and call `org.freedesktop.NetworkManager::ActivateConnection` with **`(&conn_path, &dev_path, zbus::ObjectPath::from_static_str_unchecked("/"))`** (`ooo`, NOT strings!).
  - `Disconnect`: `org.freedesktop.NetworkManager.Device::Disconnect()` on `device_path`.
- **Exact `zbus 6.8.0` BlueZ D-Bus calls** (on system bus `org.bluez`):
  - `zbus::fdo::ObjectManagerProxy::builder(&sys_conn).destination("org.bluez").path("/").build().await?.get_managed_objects().await` (note `.destination()` and `.path()` return `Self`, no `?`): select lexicographically smallest `org.bluez.Adapter1` object path, collect `org.bluez.Device1` entries with name fallback `Alias` (if non-empty) → `Name` (if non-empty) → `Address`.
  - `SetPowered(powered)`: `PropertiesProxy::set(InterfaceName::from_static_str_unchecked("org.bluez.Adapter1"), "Powered", &zbus::Variant::from(powered))`.
  - `ToggleDiscovery`: `org.bluez.Adapter1::StartDiscovery()` / `StopDiscovery()`.
  - `Connect(path)` / `Disconnect(path)`: `org.bluez.Device1::Connect()` / `Disconnect()` at `zbus::ObjectPath::try_from(path.as_str())`.

### Tests

- `network_decodes_ssids_checks_security_dedups_and_sorts_active_first`
- `bluetooth_sorts_connected_and_paired_devices_first`
- Extend `dbus::tests::dbus_snapshot_defaults_are_empty_and_absent` for `wifi` and `bluetooth`.

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell network::`, `cargo test --offline -p tema-shell bluetooth::`, `cargo test --offline -p tema-shell dbus::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Add NetworkManager Wi-Fi and BlueZ Bluetooth backends to DbusRuntime`

---

## Phase 2: Wi-Fi & Bluetooth panels in `ControlCenterView` & `tema-shell`

- **Goal:** Add interactive Wi-Fi & Bluetooth toggles and compact 3-row device lists to `ControlCenterView` (`CC_LOGICAL_H = 660`) and wire `NetworkCommand` / `BluetoothCommand` dispatch + refresh-on-open into `tema-shell`.
- **Edit:**
  - `crates/tema-shell/src/ui/control_center.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts & Behavior

In `crates/tema-shell/src/ui/control_center.rs`:
- Set `pub const CC_LOGICAL_H: u32 = 660;` (enough height for Quick Toggles + Wi-Fi + Bluetooth + Audio + Brightness + Notifications + Power without overflow).
- Extend `ControlCenterAction`:
  - `ToggleWifi(bool)` (carries target enabled state `!dbus.wifi.enabled`)
  - `ScanWifi`
  - `ConnectWifi(String)`
  - `DisconnectWifi`
  - `ToggleBluetooth(bool)` (carries target powered state `!dbus.bluetooth.powered`)
  - `ToggleBtDiscovery`
  - `ConnectBluetooth(String)`
  - `DisconnectBluetooth(String)`
- Add **Wi-Fi** section (shown when `dbus.wifi.available`): header toggle (`ToggleWifi(!enabled)`) + `Scan` button (`ScanWifi`), plus up to 3 AP rows when `dbus.wifi.enabled` (SSID, `{strength}%`, `[*]` when secured; clicking active AP emits `DisconnectWifi`, inactive emits `ConnectWifi(ap.ssid.clone())`).
- Add **Bluetooth** section (shown when `dbus.bluetooth.available`): header toggle (`ToggleBluetooth(!powered)`) + `Scan`/`Stop` button (`ToggleBtDiscovery`), plus up to 3 paired/connected devices when `dbus.bluetooth.powered` (clicking connected device emits `DisconnectBluetooth(dev.object_path.clone())`, disconnected emits `ConnectBluetooth(dev.object_path.clone())`).

In `crates/tema-shell/src/bin/tema-shell.rs`:
- When opening `control_center`, also send `dbus.send_network(NetworkCommand::Refresh)` and `dbus.send_bluetooth(BluetoothCommand::Refresh)`.
- Dispatch all 8 new `ControlCenterAction` variants directly to `dbus.send_network(...)` and `dbus.send_bluetooth(...)`.

### Tests

- `control_center_view_hit_tests_wifi_and_bluetooth_controls`
- Full `cargo fmt -- --check`, `cargo test --offline -p tema-ipc`, `cargo test --offline -p tema-shell`, and `cargo build --offline --workspace --bins`.

### Done when

- All tests and workspace binaries build with 0 warnings.

### Commit

`Add Wi-Fi and Bluetooth panels to ControlCenterView and tema-shell`
