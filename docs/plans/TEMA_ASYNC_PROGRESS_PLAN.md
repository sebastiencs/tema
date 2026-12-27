# Tema Async Progress & Loading States Plan

Add consistent, animated progress/loading feedback for every remaining async network and Bluetooth operation across `tema-settings` and the `tema-shell` Control Center: Bluetooth per-device Connect/Pair/Disconnect, NetworkManager VPN / Tailscale / Mullvad / WARP connect/disconnect states, and Control Center Wi-Fi & Bluetooth drawer spinners.

## Prerequisites
- Clean `wip` branch at `88cfbd4` (which already includes `WifiState.connecting_ssid`, `WifiState.connecting_stage`, and `ui::settings::wifi::spinner_pill`).

## Read first
- `crates/tema-shell/src/bluetooth.rs` (`BluetoothState`, `BluetoothDevice`)
- `crates/tema-shell/src/dbus/bluetooth.rs` (`fetch_bluetooth_state`, `refresh_bluetooth`, `handle_bluetooth_command`)
- `crates/tema-shell/src/ui/settings/bluetooth.rs` (`build_bluetooth_page`)
- `crates/tema-shell/src/network.rs` (`WifiState`, `VpnConnection`)
- `crates/tema-shell/src/dbus/network.rs` (`fetch_wifi_state`, `refresh_wifi`, `handle_network_command`)
- `crates/tema-shell/src/vpn/mod.rs` (`TailscaleState`, `MullvadState`, `WarpState`, `VpnServicesState`)
- `crates/tema-shell/src/dbus/vpn.rs` (`execute_vpn_command`, `handle_tailscale_mutation`)
- `crates/tema-shell/src/ui/settings/wifi.rs` (`spinner_pill`, VPN/Tailscale/Mullvad/WARP cards)
- `crates/tema-shell/src/ui/control_center.rs` (`ControlCenterView`, `ControlCenterLayoutCacheKey`, `build_wifi_drawer`, `build_bluetooth_drawer`)
- `crates/tema-shell/src/bin/tema-settings.rs` (`scanning_active` spinner tick loop)
- `crates/tema-shell/src/bin/tema-shell.rs` (`ControlCenterSurface`, poll timeout clamping, post-poll tick)

## What it is, and what it is not
- **In scope:**
  - Per-device `Connecting…` / `Pairing…` / `Disconnecting…` animated spinner pills for Bluetooth devices in `tema-settings`, disabling other device action buttons while an op is in flight.
  - Per-profile `Connecting…` / `Disconnecting…` animated spinner pills for NetworkManager VPNs, animated spinner pills for Tailscale toggle (`Connecting…` / `Disconnecting…`), and animated spinners for Mullvad (`Connecting` / `Disconnecting`) and Cloudflare WARP (`Connecting`) in `tema-settings`.
  - Live animated spinner indicators in `tema-shell` Control Center for Wi-Fi (`Scanning…`, `connecting_ssid` + `connecting_stage.label()`) and Bluetooth (`Scanning…`, `busy_device` op label), with a 90 ms spinner timer active *only* while Control Center is open and a Wi-Fi/Bluetooth op is running.
- **Out of scope:**
  - Changing BlueZ/NetworkManager/VPN D-Bus protocols or adding cancel buttons for in-flight BlueZ/NM operations.
  - Adding new Settings pages or modifying Fingerprint/Firewall/Sharing `busy` behavior.

## Decisions this plan relies on
| ID | Summary |
|---|---|
| D1 | Reuse `ui::settings::wifi::spinner_pill` (10-frame braille `SPINNER_FRAMES`, 90 ms tick) across Bluetooth and VPN cards in `tema-settings` for visual consistency. |
| D2 | Control Center `ControlCenterLayoutCacheKey` includes `spinner_frame` only when an async Wi-Fi/Bluetooth operation is active (otherwise `0`) so idle Control Center never invalidates its layout cache or wakes the compositor poll loop. |

## Versions
No new dependencies.

## Phase Dependency Graph
```
Phase 1 (Bluetooth per-device progress) ──┬──> Phase 2 (VPN progress: NM, Tailscale, Mullvad, WARP)
                                          └──> Phase 3 (Control Center Wi-Fi & Bluetooth spinners)
```
- **Phase 2** and **Phase 3** have **zero file overlap** and can run in parallel once Phase 1 lands!
  - Phase 1 edits: `bluetooth.rs`, `dbus/bluetooth.rs`, `ui/settings/bluetooth.rs`, `ui/settings/mod.rs` (unit test), `bin/tema-settings.rs`
  - Phase 2 edits: `network.rs`, `dbus/network.rs`, `vpn/mod.rs`, `dbus/vpn.rs`, `ui/settings/wifi.rs`, `ui/settings/mod.rs` (unit tests), `bin/tema-settings.rs`
  - Phase 3 edits: `ui/control_center.rs`, `bin/tema-shell.rs`

---

## Phase 1: Bluetooth per-device Connect / Pair / Disconnect progress state

**Goal:** Track the currently busy Bluetooth device and operation (`Connecting…` / `Pairing…` / `Disconnecting…`) in `BluetoothState`, update it immediately in `dbus/bluetooth.rs`, render an animated `spinner_pill` on that device row in `tema-settings`, and animate the 90 ms spinner while busy.

**Edit:**
- `crates/tema-shell/src/bluetooth.rs`
- `crates/tema-shell/src/dbus/bluetooth.rs`
- `crates/tema-shell/src/ui/settings/bluetooth.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/bin/tema-settings.rs`

### Contracts
In `crates/tema-shell/src/bluetooth.rs`:
```rust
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
```
Add to `BluetoothState`:
```rust
pub busy_device: Option<(String, BluetoothBusyOp)>,
```

### Steps
1. In `crates/tema-shell/src/bluetooth.rs`:
   - Add `BluetoothBusyOp` and `pub busy_device: Option<(String, BluetoothBusyOp)>` on `BluetoothState` (`Default` initializes it to `None`).
2. In `crates/tema-shell/src/dbus/bluetooth.rs`:
   - Import `BluetoothBusyOp` from `crate::bluetooth`.
   - Set `busy_device: None` in `fetch_bluetooth_state`.
   - In `refresh_bluetooth`: preserve `next.busy_device = snap.bluetooth.busy_device.clone()` only if `next.available && next.powered` and the device is still in `next.devices` and hasn't already reached the target state (clear when `Connecting`/`Pairing` and `dev.connected`/`dev.paired`, or `Disconnecting` and `!dev.connected`).
   - In `handle_bluetooth_command`:
     - Immediately at the start of `BluetoothCommand::Connect(path)`, `Pair(path)`, and `Disconnect(path)`, call `update_snapshot` to set `snap.bluetooth.busy_device = Some((path.clone(), op))` and `snap.bluetooth.last_error = None` so the UI wakes and shows the spinner *before* awaiting `call_bt_device_method`.
     - After `call_bt_device_method` completes and `fetch_bluetooth_state` runs at the end of `handle_bluetooth_command`, `next.busy_device` is `None` (the blocking D-Bus method has finished, so the spinner clears automatically).
3. In `crates/tema-shell/src/ui/settings/bluetooth.rs`:
   - Import `BluetoothBusyOp` from `crate::bluetooth` (if needed) and `super::wifi::spinner_pill`.
   - On each device row in `build_bluetooth_page`:
     - Check `let busy_op = bt.busy_device.as_ref().and_then(|(p, op)| (p == &dev.object_path).then_some(*op));`.
     - If `let Some(op) = busy_op`: render `spinner_pill(theme, op.label(), spinner_frame, s, border_w)` instead of Connect / Disconnect / Pair.
     - Otherwise, render the existing Connected/Disconnect, Connect, or Pair controls — passing `None` as the button action on Connect / Disconnect / Pair / Trust / Remove while `bt.busy_device.is_some()` so overlapping BlueZ calls cannot be triggered.
4. In `crates/tema-shell/src/ui/settings/mod.rs`:
   - (Existing `BluetoothState { ... }` test literals at `L5547`, `L7605`, and `ui/control_center.rs:3126` already use `..Default::default()`.)
   - Add a unit test `bluetooth_page_shows_spinner_and_disables_actions_while_device_busy` verifying that when `bt.busy_device = Some((path, BluetoothBusyOp::Connecting))`, that row renders `"Connecting…"` and emits no Connect/Disconnect/Pair hit actions for any device.
5. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Update `scanning_active` (`L3243–3244`) for `SettingsPage::Bluetooth` from `dbus_snap.bluetooth.discovering` to `dbus_snap.bluetooth.discovering || dbus_snap.bluetooth.busy_device.is_some()`.

### Tests
- `ui::settings::tests::bluetooth_page_emits_toggle_scan_connect_pair_trust_and_remove_actions`
- New test `ui::settings::tests::bluetooth_page_shows_spinner_and_disables_actions_while_device_busy`
- `bluetooth::tests::*`

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib -- bluetooth:: ui::settings::tests::bluetooth_ && cargo check -p tema-shell --all-targets
```

**Commit:** `feat(tema-settings): add animated per-device progress state for Bluetooth connect, pair, and disconnect`

---

## Phase 2: VPN progress states (NetworkManager VPN, Tailscale, Mullvad, WARP)

**Goal:** Add animated `Connecting…` / `Disconnecting…` progress spinners for NetworkManager VPN profiles, Tailscale, Mullvad, and Cloudflare WARP in `tema-settings`.

**Edit:**
- `crates/tema-shell/src/network.rs`
- `crates/tema-shell/src/dbus/network.rs`
- `crates/tema-shell/src/vpn/mod.rs`
- `crates/tema-shell/src/dbus/vpn.rs`
- `crates/tema-shell/src/ui/settings/wifi.rs`
- `crates/tema-shell/src/ui/settings/mod.rs`
- `crates/tema-shell/src/bin/tema-settings.rs`

### Contracts
In `crates/tema-shell/src/network.rs`:
```rust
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
```
Add to `WifiState` (`crates/tema-shell/src/network.rs`):
```rust
pub busy_vpn: Option<(String, VpnBusyOp)>,
```
Add to `TailscaleState` (`crates/tema-shell/src/vpn/mod.rs`):
```rust
pub busy_op: Option<crate::network::VpnBusyOp>,
```

### Steps
1. In `crates/tema-shell/src/network.rs`:
   - Add `VpnBusyOp` and `pub busy_vpn: Option<(String, VpnBusyOp)>` on `WifiState`.
2. In `crates/tema-shell/src/dbus/network.rs`:
   - Import `VpnBusyOp`.
   - Set `busy_vpn: None` in all `WifiState { ... }` literals in `fetch_wifi_state`.
   - In `handle_network_command`:
     - At the start of `NetworkCommand::ConnectVpn(conn_path)`: call `update_snapshot` setting `snap.wifi.busy_vpn = Some((conn_path.clone(), VpnBusyOp::Connecting))` and `snap.wifi.last_error = None`.
     - At the start of `NetworkCommand::DisconnectVpn(active_path)`: find the matching `vpn.connection_path` (or fall back to `active_path.clone()`) and call `update_snapshot` setting `snap.wifi.busy_vpn = Some((key, VpnBusyOp::Disconnecting))` and `snap.wifi.last_error = None`.
     - At the end of `handle_network_command`, `next.busy_vpn` clears to `None` once the D-Bus call finishes and state refreshes.
   - In `refresh_wifi`: preserve `snap.wifi.busy_vpn` only if `next.nm_available` and the matching VPN is still present in `next.vpns` and has not already reached its target active state (clear if `!next.nm_available`, if the VPN disappeared from `next.vpns`, or if `Connecting && vpn.active` or `Disconnecting && !vpn.active`).
3. In `crates/tema-shell/src/vpn/mod.rs` and `crates/tema-shell/src/dbus/vpn.rs`:
   - Add `pub busy_op: Option<crate::network::VpnBusyOp>` to `TailscaleState` (`Default` = `None`).
   - In `execute_vpn_command` (`dbus/vpn.rs`): before calling `tailscale::set_want_running(socket_path, running)`, call `update_snapshot` setting `snap.vpn.tailscale.busy_op = Some(if running { VpnBusyOp::Connecting } else { VpnBusyOp::Disconnecting })` and `snap.vpn.tailscale.last_error = None`.
   - Clear `snap.vpn.tailscale.busy_op = None;` in all three in-place error paths in `dbus/vpn.rs`: `set_tailscale_permission_denied` (`L136–147`), `refresh_tailscale` `Err(err)` (`L173–181`), and `handle_tailscale_mutation` `Err(err)` (`L201–208`) (the success/unavailable paths already replace `snap.vpn.tailscale` with a fresh struct where `busy_op: None`).
4. In `crates/tema-shell/src/ui/settings/wifi.rs`:
   - On NM VPN rows (`L537–571`): if `wifi.busy_vpn` matches `vpn.connection_path` (or `vpn.active_path.as_deref()`), render `spinner_pill(theme, op.label(), spinner_frame, s, border_w)` instead of Connect / Disconnect; disable Connect/Disconnect on other NM VPN rows while `wifi.busy_vpn.is_some()`.
   - On the Tailscale header row (`L680–706`): when `let Some(op) = ts.busy_op`, render `spinner_pill(theme, op.label(), spinner_frame, s, border_w)` instead of `status_badge`.
   - On the Mullvad header row (`L1033–1034`, local `mv`): when `matches!(mv.state, MullvadConnectionState::Connecting | MullvadConnectionState::Disconnecting)`, render `spinner_pill(theme, mv.state.label(), spinner_frame, s, border_w)` instead of static `status_pill`.
   - On the Cloudflare WARP header row (`L1204–1205`, local `warp`): when `warp.state == WarpConnectionState::Connecting`, render `spinner_pill(theme, warp.state.label(), spinner_frame, s, border_w)` instead of static `status_pill`.
5. In `crates/tema-shell/src/ui/settings/mod.rs`:
   - Add unit test assertions in `ui::settings::tests` verifying that `wifi.busy_vpn`, `vpn.tailscale.busy_op`, `MullvadConnectionState::Connecting`, and `WarpConnectionState::Connecting` render spinner pills and disable competing NM VPN connect/disconnect actions while `busy_vpn.is_some()`.
6. In `crates/tema-shell/src/bin/tema-settings.rs`:
   - Extend `scanning_active` for `SettingsPage::Wifi` to also check:
     - `dbus_snap.wifi.busy_vpn.is_some()`
     - `dbus_snap.vpn.tailscale.busy_op.is_some()`
     - `matches!(dbus_snap.vpn.mullvad.state, MullvadConnectionState::Connecting | MullvadConnectionState::Disconnecting)`
     - `dbus_snap.vpn.warp.state == WarpConnectionState::Connecting`
   - Import `MullvadConnectionState`, `WarpConnectionState` from `tema_shell::vpn`.

### Tests
- `ui::settings::tests::wifi_page_*` (add assertions for `busy_vpn`, `tailscale.busy_op`, Mullvad `Connecting`, and WARP `Connecting` rendering spinner pills)
- `network::tests::*`

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib -- network:: dbus::vpn::tests:: ui::settings::tests::wifi_ && cargo check -p tema-shell --all-targets
```

**Commit:** `feat(tema-settings): add animated progress spinners for NM VPN, Tailscale, Mullvad, and WARP`

---

## Phase 3: Control Center Wi-Fi & Bluetooth live progress indicators

**Goal:** Display live animated spinner progress in `ControlCenterView` for Wi-Fi scanning/connecting (`wifi.connecting_ssid` + `wifi.connecting_stage`) and Bluetooth scanning/device operations (`bt.busy_device`), driven by a 90 ms spinner timer in `tema-shell.rs` only while Control Center is open and busy.

**Edit:**
- `crates/tema-shell/src/ui/control_center.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts
On `ControlCenterView` (`crates/tema-shell/src/ui/control_center.rs`):
```rust
pub fn set_spinner_frame(&mut self, frame: u8)
pub fn has_active_progress(&self, dbus: &DbusSnapshot) -> bool
```
Where `has_active_progress(&self, dbus: &DbusSnapshot) -> bool` returns `true` iff:
- `self.open_anim.target() > 0.0`, AND
- `(self.expanded == Some(ControlCenterDrawer::Wifi) && dbus.wifi.available && (dbus.wifi.scanning || dbus.wifi.connecting_ssid.is_some())) || (self.expanded == Some(ControlCenterDrawer::Bluetooth) && dbus.bluetooth.available && (dbus.bluetooth.discovering || dbus.bluetooth.busy_device.is_some()))`.

### Steps
1. In `crates/tema-shell/src/ui/control_center.rs`:
   - Import `WifiConnectionStage` from `crate::network` (and import `BluetoothBusyOp` inside `#[cfg(test)] mod tests` where needed for tests, avoiding an unused non-test import warning).
   - Add `const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];`.
   - Add `spinner_frame: u8` (default `0`) to `ControlCenterView` and `spinner_frame: u8` to `ControlCenterLayoutCacheKey` (populated as `if self.has_active_progress(dbus) { self.spinner_frame } else { 0 }` so idle Control Center never busts its layout cache).
   - Implement `set_spinner_frame(&mut self, frame: u8)` and `has_active_progress(&self, dbus: &DbusSnapshot) -> bool`.
   - Update `build_list_row` (`L1666`) to accept `hit_id: Option<HitId>` (setting `hit_id` on the returned `UiNode`) and update all 3 existing callers (`build_wifi_drawer` `L1852`, `build_bluetooth_drawer` `L1951`, and `build_audio_device_group` `L2335` passing `Some(hit_id)`).
   - In `build_wifi_drawer`:
     - Pass `spinner_frame: u8`.
     - Header action label: when `wifi.scanning`, show `format!("{spinner_glyph} Scan")` with active highlight (`true`); otherwise `"Scan"` (`false`).
     - On each AP row: if `wifi.connecting_ssid.as_deref() == Some(ap.ssid.as_str())`, compute `let stage = wifi.connecting_stage.unwrap_or(WifiConnectionStage::Connecting);`, show `prefix = format!("{spinner_glyph} ")`, `right = stage.label().to_string()`, mark row highlighted (`true`), and pass `hit_id: None` so clicking an already-connecting network does not re-trigger. For other non-active AP rows while `wifi.connecting_ssid.is_some()`, also pass `hit_id: None` (disabled while connecting, matching Settings). Active connected AP keeps `DisconnectWifi`.
   - In `build_bluetooth_drawer`:
     - Pass `spinner_frame: u8`.
     - Header action label: when `bt.discovering`, show `format!("{spinner_glyph} Stop")` with active highlight (`true`); otherwise `"Scan"` (`false`).
     - On each device row: if `bt.busy_device` matches `dev.object_path`, show `prefix = format!("{spinner_glyph} ")`, `right = op.label().to_string()`, highlighted (`true`), and pass `hit_id: None`. For other rows while `bt.busy_device.is_some()`, also pass `hit_id: None` so overlapping BlueZ calls cannot be triggered.
   - Add unit tests in `ui::control_center::tests` verifying `has_active_progress`, Wi-Fi connecting stage rendering (with hit disabled), and Bluetooth busy device rendering (with hit disabled).
2. In `crates/tema-shell/src/bin/tema-shell.rs`:
   - Track `let mut cc_spinner_frame: u8 = 0;`, `let mut cc_spinner_next = Instant::now();`, and `let mut cc_wifi_refresh_next = Instant::now();` in the main event loop.
   - In the poll timeout section (`L16045`): if `control_center.as_ref().is_some_and(|cc| !cc.closing && cc.view.has_active_progress(&dbus_snap))`, clamp `timeout_ms = timeout_ms.min(ms_until_deadline(cc_spinner_next, now))`.
   - In the post-poll tick section (`L16826`): if `let Some(cc) = control_center.as_mut().filter(|cc| !cc.closing && cc.view.has_active_progress(&dbus_snap))`:
     - If `now >= cc_spinner_next`:
       - Advance `cc_spinner_frame = cc_spinner_frame.wrapping_add(1)`.
       - Call `cc.view.set_spinner_frame(cc_spinner_frame)`.
       - Set `cc_spinner_next = now + Duration::from_millis(90)`.
       - Set `cc.dirty = true;`.
       - If `!cc.host.frame_pending`, and `let Some((w, h)) = cc.host.configured`, call `let audio_state = audio.state();` and `present_control_center(&mut client, gpu.as_mut(), cc, &config, &audio_state, &dbus_snap, &ddc_snap, tema_ipc.state(), None, w, h, cc.view.has_active_animations())?;`.
     - If `cc.view.expanded_drawer() == Some(ControlCenterDrawer::Wifi) && dbus_snap.wifi.connecting_ssid.is_some() && now >= cc_wifi_refresh_next`:
       - Call `dbus.send_network(NetworkCommand::Refresh);` and set `cc_wifi_refresh_next = now + Duration::from_millis(500);`.

### Tests
- `ui::control_center::tests::*` (including new progress indicator tests)
- `cargo test -p tema-shell --bin tema-shell`

### Done when
```bash
cargo fmt -- --check && cargo test -p tema-shell --lib ui::control_center::tests && cargo test -p tema-shell --bin tema-shell && cargo check -p tema-shell --all-targets
```

**Commit:** `feat(tema-shell): show animated Wi-Fi and Bluetooth progress states in Control Center`
