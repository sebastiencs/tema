# `tema-shell` M8a Plan — Control Center Shell, Audio/Brightness/Night-Light & Power Menu

Build the animated Control Center overlay (`tema-shell ctl toggle-control-center` or bar `ControlCenter` pill) with PipeWire output/input device switcher & volume slider, `org.freedesktop.login1` screen brightness slider (unprivileged `SetBrightness` + `/sys/class/backlight` read), `tema` night-light toggle (plus `set_night_light` IPC API), DND toggle + newest-first notification history preview, and power menu (`tema-lock` + `login1` suspend/reboot/poweroff).

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D7, D8, and M8a).
- Base branch: `tema-shell` after M3a (`tema` IPC), M5a (`AudioBackend`), M5b (`DbusRuntime`), and M7 (`NotificationState`).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M8a)
- `crates/tema-shell/src/audio.rs` (`AudioState`, `AudioCommand`)
- `crates/tema-shell/src/ipc.rs` (`TemaIpcClient`)
- `crates/tema-shell/src/dbus.rs` (`DbusRuntime`, `DbusSnapshot`)
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M8a is done:**
- `system.rs` (`BrightnessState`, `PowerAction::{Lock, Suspend, Reboot, PowerOff}`, `SystemCommand::{RefreshBrightness, SetBrightnessPct(u8), Power(PowerAction)}`):
  - Deterministically discovers `/sys/class/backlight/*` (sorted by entry name, skipping unreadable or `max_brightness == 0` entries), reads current % with divide-by-zero guards, and writes via `org.freedesktop.login1.Session::SetBrightness("backlight", device, value)` (`ssu` at `/org/freedesktop/login1/session/auto`).
  - Power actions via `org.freedesktop.login1.Manager::{Suspend, Reboot, PowerOff}(false)` (`b` at `/org/freedesktop/login1`), plus `Lock` spawning sibling `tema-lock` (falling back to `$PATH`) with a tiny reaper thread so no zombies accumulate.
- `ipc.rs`: adds `night_light: tema_ipc::NightLightInfo` to `TemaState` (`SUBSCRIBED_TOPICS` expanded to 5 with `Topic::NightLight`, `Request::GetNightLight` in snapshot, `Event::NightLight` in `apply_event`, plus `toggle_night_light()` & `set_night_light(...)` public APIs, updating both `ipc.rs` mock-server tests from `0..4` to `0..5`).
- `ui/control_center.rs` (`ControlCenterView`, `400 × 520` logical):
  - Quick toggles row: **Night Light** (with temperature readout), **DND**, and hook slot for **Wi-Fi / Bluetooth** (populated in M8b).
  - **Audio** section: clickable volume slider bar + mute toggle + clickable **sink & source** device switcher (`SelectSink(String)` / `SelectSource(String)`).
  - **Brightness** section (shown when `brightness.device.is_some()`): clickable brightness slider bar.
  - **Notifications** compact history section (newest-first last 3 notifications from `dbus.notifications.history` + `Clear` button).
  - **Power** footer: `Lock`, `Suspend`, `Reboot`, `Power Off` buttons.
- `bin/tema-shell.rs`:
  - Opens/closes `ControlCenterSurface` (`LAYER_OVERLAY`, `Anchor::BOTTOM | Anchor::RIGHT` or `Anchor::TOP | Anchor::RIGHT` clearing bar height + 12 px) + `PopupBackdrop` on `CtlRequest::ToggleControlCenter` or `BarAction::ToggleControlCenter`, with full popup mutual exclusion across `monitor_popup`, `control_center`, `preview_popup`, `tray_menu_popup`, and `polkit_modal`.

**What is out of scope:**
- Interactive night-light temperature/brightness sliders (M8a exposes `set_night_light` API + toggle button).
- NetworkManager Wi-Fi and BlueZ Bluetooth panels inside Control Center (M8b).

## Versions

No new crate dependencies.

## Dependency graph

- **Phase 1** (`system.rs` backlight reader + `login1` brightness/power D-Bus helpers + `ipc.rs` night-light topic/commands + `dbus.rs` `SystemCommand` wiring)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/system.rs`, `crates/tema-shell/src/ipc.rs`, `crates/tema-shell/src/dbus.rs`
- **Phase 2** (`ui/control_center.rs` `ControlCenterView` layout, sliders, sink/source switcher & hit-testing) — depends on Phase 1
  - Touches: `crates/tema-shell/src/ui/control_center.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 3** (On-demand `ControlCenterSurface` + `ToggleControlCenter` + full `PopupBackdrop` mutual exclusion in `bin/tema-shell.rs`) — depends on Phase 2
  - Touches: `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: `system.rs` (`login1` brightness & power) + `ipc.rs` night-light

- **Goal:** Implement deterministic sysfs backlight reading, initial + on-demand `login1` `SetBrightness` & `Suspend`/`Reboot`/`PowerOff` D-Bus calls in `DbusRuntime`, and `Topic::NightLight` + `toggle_night_light`/`set_night_light` in `TemaIpcClient`.
- **Edit:**
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/system.rs` (create)
  - `crates/tema-shell/src/ipc.rs`
  - `crates/tema-shell/src/dbus.rs`

### Contracts

In `crates/tema-shell/src/system.rs`:
```rust
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrightnessState {
    pub device: Option<String>,
    pub current: u32,
    pub max: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PowerAction {
    Lock,
    Suspend,
    Reboot,
    PowerOff,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemCommand {
    RefreshBrightness,
    SetBrightnessPct(u8),
    Power(PowerAction),
}
```
- `impl BrightnessState`:
  - `pub fn percent(&self) -> u8`: if `self.max == 0` returns `0`, else `((self.current as f64 / self.max as f64) * 100.0).round().clamp(0.0, 100.0) as u8`.
  - `pub fn value_for_percent(&self, pct: u8) -> u32`: if `self.max == 0` returns `0`, else `((self.max as f64) * (pct.min(100) as f64) / 100.0).round() as u32`.
- `pub fn read_backlight_from_dir(dir: &Path) -> BrightnessState`: sorts entry names deterministically, skips entries where `brightness` or `max_brightness` is unreadable/unparseable or `max_brightness == 0`, returning `BrightnessState::default()` if none valid.
- `pub fn read_system_backlight() -> BrightnessState`: calls `read_backlight_from_dir(Path::new("/sys/class/backlight"))`.

In `crates/tema-shell/src/ipc.rs`:
- Add `pub night_light: tema_ipc::NightLightInfo` to `TemaState`.
- Expand `SUBSCRIBED_TOPICS` from `[Topic; 4]` to `[Topic; 5]` adding `Topic::NightLight`; add `Request::GetNightLight` to `fetch_initial_snapshots`; handle `Event::NightLight(info)` in `apply_event` (updating `state.night_light` and returning `true` if changed).
- Add `pub fn toggle_night_light(&self) -> Result<(), String>` and `pub fn set_night_light(&self, enabled: Option<bool>, temperature: Option<u32>, brightness: Option<f32>) -> Result<(), String>`.
- Update both mock-server tests in `ipc.rs` from `0..4` to `0..5` handling `Request::GetNightLight`.

In `crates/tema-shell/src/dbus.rs`:
- Add `pub brightness: BrightnessState` to `DbusSnapshot` and `pub fn send_system(&self, cmd: SystemCommand)` to `DbusRuntime`.
- At startup of `run_dbus_loop`, call `system::read_system_backlight()` and publish it via `update_snapshot` (so `snapshot.brightness.device` is populated immediately!).
- Handle `RuntimeCommand::System(cmd)` in **both** command dispatch sites in `run_dbus_loop` (`try_recv` drain and `LoopEvent::Cmd`):
  - `RefreshBrightness`: re-reads `read_system_backlight()` and calls `update_snapshot`.
  - `SetBrightnessPct(pct)`: if `device` is `Some`, calls `org.freedesktop.login1` `/org/freedesktop/login1/session/auto` `org.freedesktop.login1.Session::SetBrightness` with body `&("backlight", device.as_str(), value)` (`ssu`), then re-reads `read_system_backlight()` and calls `update_snapshot` so UI wakes and redraws.
  - `Power(Suspend | Reboot | PowerOff)`: calls `org.freedesktop.login1` `/org/freedesktop/login1` `org.freedesktop.login1.Manager::{Suspend, Reboot, PowerOff}` with body `&(false,)` (`b`). (`Power(Lock)` is a no-op in `dbus.rs`, handled in `bin/tema-shell.rs`.)

### Tests

- `system_reads_backlight_deterministically_and_guards_zero_max`
- Updated `ipc.rs` tests passing with `Request::GetNightLight`.

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell system::`, `cargo test -p tema-shell ipc::`, `cargo test -p tema-shell dbus::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add login1 brightness/power backend and tema night-light IPC support`

---

## Phase 2: `ControlCenterView` (`ui/control_center.rs`)

- **Goal:** Build the `taffy`-laid-out Control Center view with clickable toggles, volume/brightness slider track rect extraction, sink & source switchers, newest-first notification history summary, and power buttons.
- **Edit:**
  - `crates/tema-shell/src/ui/control_center.rs` (create)
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/ui/control_center.rs`:
```rust
pub const CC_LOGICAL_W: u32 = 400;
pub const CC_LOGICAL_H: u32 = 520;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlCenterAction {
    ToggleNightLight,
    ToggleDnd,
    ClearNotifications,
    ToggleMute,
    SetVolumePct(u8),
    SelectSink(String),
    SelectSource(String),
    SetBrightnessPct(u8),
    Power(PowerAction),
}
```
- `pub struct ControlCenterView`:
  - `pub fn new() -> Self` + `impl Default`
  - `pub fn layout(&mut self, config: &ShellConfig, audio: &AudioState, dbus: &DbusSnapshot, tema: &TemaState, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`
  - `pub fn build_and_render(&mut self, config: &ShellConfig, audio: &AudioState, dbus: &DbusSnapshot, tema: &TemaState, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`
  - `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<ControlCenterAction>`:
    - Only the outer slider track carries the slider `HitId` (inner fill bar has `hit_id: None`).
    - Extracts and stores the volume & brightness track `RectF`s from `last_layout.hit_rects` during `layout()`, computes `(((phys_x - r.x) / r.width).clamp(0.0, 1.0) * 100.0).round() as u8` (guarding `r.width > 0.0`).
  - Displays newest-first last 3 entries from `dbus.notifications.history` + `Clear` button, plus `audio.sinks` (`SelectSink`) and `audio.sources` (`SelectSource`).

In `crates/tema-shell/src/ui/mod.rs`:
- Declare `pub mod control_center;` and re-export `ControlCenterAction`, `ControlCenterView`, `CC_LOGICAL_W`, `CC_LOGICAL_H`.

### Tests

- `control_center_view_layouts_sections_and_hit_tests_sliders_and_buttons`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell ui::control_center::` pass with 0 warnings.

### Commit

`Add ControlCenterView with audio/brightness sliders, toggles, and power menu`

---

## Phase 3: Integrate `ControlCenterSurface` in `tema-shell`

- **Goal:** Map `ControlCenterSurface` + `PopupBackdrop` on `CtlRequest::ToggleControlCenter` or `BarAction::ToggleControlCenter`, enforce clean mutual exclusion across all popups, dispatch all `ControlCenterAction`s, and destroy cleanly on close/shutdown.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Track `control_center: Option<ControlCenterSurface>` (`targets` before `swapchain`, `pointer_pos: Option<(f64, f64)>`, cleaned up via `close_control_center` and dropped **before** `gpu` on shutdown).
2. Fix shared `PopupBackdrop` mutual exclusion:
   - `toggle_monitor_popup` checks `if monitor_popup.is_some()` (NOT `|| backdrop.is_open()`), closing `control_center` / `tray_menu_popup` / `preview_popup` before opening `monitor_popup`.
   - `toggle_control_center` closes `monitor_popup` / `tray_menu_popup` / `preview_popup` first; if `control_center.is_some()`, closes it + `backdrop`; else calls `dbus.send_system(SystemCommand::RefreshBrightness)` and opens `backdrop` + `ControlCenterSurface`.
   - Clicking `backdrop`, pressing `Escape`, or `LayerClosed` on `backdrop` closes whichever popup is open; `LayerClosed` / `OutputRemoved` on `control_center` calls `close_control_center`.
3. Handle `LayerConfigured`, `FractionalScale`, `BufferReleased`, `PointerEnter`/`Motion`/`Leave` (updating `pointer_pos` + cursor shape), and live re-renders on `audio.drain_wakeup()`, `dbus.drain_wakeup()`, `tema_ipc.drain_events(...)`, and config hot-reload while `control_center` is open.
4. Dispatch `ControlCenterAction` clicks:
   - `ToggleNightLight` → `tema_ipc.toggle_night_light()`
   - `ToggleDnd` / `ClearNotifications` → `dbus.send_notification(...)`
   - `ToggleMute` → `audio.send(AudioCommand::ToggleDefaultSinkMute)`
   - `SetVolumePct(pct)` → resolve `audio.state().default_sink().map(|d| d.id)` and send `AudioCommand::SetVolume { node_id, volume_pct: pct }`
   - `SelectSink(name)` / `SelectSource(name)` → `audio.send(AudioCommand::SetDefaultSink | SetDefaultSource)`
   - `SetBrightnessPct(pct)` → `dbus.send_system(SystemCommand::SetBrightnessPct(pct))`
   - `Power(Lock)` → close `control_center`, resolve sibling `tema-lock` next to `current_exe()` (fallback `"tema-lock"`), spawn with `.stdin(Stdio::null())` and a reaper thread (`std::thread::spawn(move || { let _ = child.wait(); })`)
   - `Power(Suspend | Reboot | PowerOff)` → close `control_center` and call `dbus.send_system(SystemCommand::Power(act))`.
5. Run full `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, and `cargo build --workspace --bins`.

### Done when

- All tests and workspace binaries build with 0 warnings.

### Commit

`Integrate Control Center overlay with audio, brightness, night-light, and power controls`
