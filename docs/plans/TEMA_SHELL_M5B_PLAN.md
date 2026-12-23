# `tema-shell` M5b Plan — Shared `zbus` Runtime, UPower Battery & MPRIS Media Pill

Build the shared `zbus` (`6.8.0`, built-in `default-rt` — zero `tokio`, with `futures-lite 2.7.0` + `async-channel 2.5.0`) async D-Bus runtime thread with a wakeup pipe for `poll()`, implement the UPower battery monitor (`battery.rs`) and MPRIS media player client (`mpris.rs`), and wire live **Battery** and **Media** pills into `BarView` and `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D7, and M5b).
- Base branch & commit: `tema-shell` (`c8a545f`, M2b complete).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M5b)
- `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/ui/{mod,bar}.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M5b is done:**
- Shared `zbus 6.8.0` D-Bus runtime (`dbus.rs`) running on a single background thread (`zbus::block_on`) managing both session and system `zbus::Connection`s and waking the Wayland `poll()` loop via a non-blocking `libc::pipe2(O_CLOEXEC | O_NONBLOCK)` wakeup pipe (foundation for M6 System Tray, M7 Notifications, M8a/M8b Control Center, and M10a Polkit; pipe is equivalent to `eventfd` for `poll()` and needs no extra `nix` feature).
- **UPower Battery** (`battery.rs`): subscribes to `org.freedesktop.UPower` `/org/freedesktop/UPower/devices/DisplayDevice` (`org.freedesktop.UPower.Device` properties `Percentage: f64`, `State: u32`, `IsPresent: bool`, `TimeToEmpty: i64`, `TimeToFull: i64`), gracefully hiding the battery label on desktops without a battery (`is_present == false`) and highlighting low battery (`<= warn_below` while discharging) in `theme.danger`.
- **MPRIS Media** (`mpris.rs`): discovers `org.mpris.MediaPlayer2.*` bus names on the session bus (`/org/mpris/MediaPlayer2`, `org.mpris.MediaPlayer2.Player`), tracks active player metadata (`xesam:title`, `xesam:artist`, `mpris:artUrl`, `PlaybackStatus`), and supports `PlayPause`, `Next`, and `Previous` commands.
- Live **Battery** and **Media** pills in `BarView` + `tema-shell`: left-click (`BTN_LEFT = 0x110`) on Media pill toggles `PlayPause`, right-click (`BTN_RIGHT = 0x111`) calls `Next`, middle-click (`BTN_MIDDLE = 0x112`) calls `Previous`.

**What is out of scope:**
- Morphing center media drawer with album art texture & progress bar (deferred follow-up on top of M5b's `art_url` + `MediaState`).
- System Tray / `DBusMenu` (M6), Notifications (M7), NetworkManager/BlueZ/login1 Control Center (M8a/M8b), Polkit (M10a) — all plug into M5b's shared `dbus.rs` runtime.

## Versions

| Crate | Exact Version | Where | Why |
|---|---|---|---|
| `zbus` | `6.8.0` (default features: `default-rt`, `proxy`, `service`, `object-manager`) | `crates/tema-shell/Cargo.toml` | Pure-Rust async D-Bus client & server without `tokio` |
| `futures-lite` | `2.7.0` | `crates/tema-shell/Cargo.toml` | `StreamExt::next()` and `future::or` / `race` combinators for `zbus` `SignalStream`s |
| `async-channel` | `2.5.0` | `crates/tema-shell/Cargo.toml` | Async command + shutdown channel to wake/stop `zbus::block_on` cleanly on `Drop` |

## Dependency graph

- **Phase 1** (`zbus 6.8.0` + `futures-lite 2.7.0` + `async-channel 2.5.0` deps + shared `dbus.rs` runtime + `battery.rs` + `mpris.rs`)
  - Touches: `Cargo.lock`, `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/dbus.rs`, `crates/tema-shell/src/battery.rs`, `crates/tema-shell/src/mpris.rs`
- **Phase 2** (`BarView` live Battery & Media pills via `set_dbus_snapshot`, keeping `layout`/`build_and_render` backwards-compatible!) — depends on Phase 1
  - Touches: `crates/tema-shell/src/ui/bar.rs`
- **Phase 3** (`tema-shell` integration: `DbusRuntime` wakeup fd + media left/right/middle click actions) — depends on Phase 2
  - Touches: `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: Shared `zbus` runtime (`dbus.rs`), UPower (`battery.rs`) & MPRIS (`mpris.rs`)

- **Goal:** Add `zbus = "6.8.0"`, `futures-lite = "2.7.0"`, `async-channel = "2.5.0"`, build the shared single-thread D-Bus runtime with wakeup pipe & clean async shutdown, and implement UPower battery + MPRIS media state & commands.
- **Edit:**
  - `Cargo.lock`
  - `crates/tema-shell/Cargo.toml`
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/dbus.rs` (create)
  - `crates/tema-shell/src/battery.rs` (create)
  - `crates/tema-shell/src/mpris.rs` (create)

### Contracts

**Important `zbus 6.8.0` API note:** In `zbus 6.8.0`, `zbus::zvariant` (`Value`/`OwnedValue`) is `#[deprecated(since = "6.0.0")]`. Use `zbus::OwnedVariant` / `zbus::Variant` (and `zbus::fdo::PropertiesProxy` / `zbus::fdo::DBusProxy`) so the build produces **0 warnings**.

In `crates/tema-shell/src/battery.rs`:
```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BatteryStatus {
    #[default]
    Unknown,
    Charging,
    Discharging,
    Full,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BatteryState {
    pub is_present: bool,
    pub percentage: f64,
    pub status: BatteryStatus,
    pub time_to_empty_secs: i64,
    pub time_to_full_secs: i64,
}
```
- `pub const UPOWER_DEST: &str = "org.freedesktop.UPower";`
- `pub const UPOWER_DISPLAY_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";`
- `pub const UPOWER_DEVICE_IFACE: &str = "org.freedesktop.UPower.Device";`
- `pub fn status_from_upower_u32(code: u32) -> BatteryStatus`: `1 => Charging`, `2 => Discharging`, `4 => Full`, `_ => Unknown`.
- `pub fn format_battery_label(state: &BatteryState) -> Option<String>`:
  - Returns `None` when `!state.is_present`.
  - Computes `let pct = state.percentage.round().clamp(0.0, 100.0) as u32;`.
  - Returns `Some(format!("{pct}%+"))` when `state.status == BatteryStatus::Charging`, else `Some(format!("{pct}%"))`.

In `crates/tema-shell/src/mpris.rs`:
```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaState {
    pub player_name: Option<String>,
    pub title: String,
    pub artist: String,
    pub art_url: Option<String>,
    pub status: PlaybackStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaCommand {
    PlayPause,
    Next,
    Previous,
}
```
- `pub const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";`
- `pub const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";`
- `pub const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";`
- `pub fn playback_status_from_str(s: &str) -> PlaybackStatus` (`"Playing"`, `"Paused"`, else `Stopped`).
- `pub fn format_media_label(state: &MediaState, max_chars: usize) -> String`:
  - If `max_chars == 0`, returns `String::new()`.
  - If `state.player_name.is_none()` or `state.title.is_empty()`, returns `"No Media".to_string()`.
  - Builds `full = if state.artist.is_empty() { state.title.clone() } else { format!("{} — {}", state.artist, state.title) }`.
  - If `full.chars().count() <= max_chars`, returns `full`; else takes `max_chars.saturating_sub(1)` chars and appends `'…'` (so total chars `<= max_chars`).
- Multi-player selection: when listing `org.mpris.MediaPlayer2.*` names via `zbus::fdo::DBusProxy::list_names()`, prefers the first player whose `PlaybackStatus == "Playing"`, else the first available player; when the active player's owner disappears via `NameOwnerChanged`, re-selects from remaining players or resets to `MediaState::default()`.
- Metadata extraction from `HashMap<String, zbus::OwnedVariant>`: extracts `"xesam:title"` (`String`), `"xesam:artist"` (`Vec<String>` joined with `", "`), `"mpris:artUrl"` (`String`).

In `crates/tema-shell/src/dbus.rs`:
```rust
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbusSnapshot {
    pub battery: BatteryState,
    pub media: MediaState,
}
```
- `pub struct DbusRuntime`:
  - Creates a non-blocking wakeup pipe (`libc::pipe2(O_CLOEXEC | O_NONBLOCK)` wrapped in `OwnedFd`) and an `async_channel::unbounded::<RuntimeCommand>()` (where `RuntimeCommand` has `Media(MediaCommand)` and `Shutdown`).
  - Spawns a single background thread running `zbus::block_on(...)` that:
    - Connects to `Connection::system().await` (for UPower `PropertiesProxy::get_all` + `receive_properties_changed`) and `Connection::session().await` (for `DBusProxy::list_names` + `receive_name_owner_changed` + active MPRIS `PropertiesProxy::receive_properties_changed`), degrading gracefully if either bus is absent.
    - Drives all active streams + `cmd_rx.recv()` concurrently in a loop using `futures_lite::future::or` / `StreamExt::next()`, so receiving `RuntimeCommand::Shutdown` exits the loop immediately without blocking `Drop`.
    - Updates `Arc<Mutex<DbusSnapshot>>` and writes `&[1u8]` to the wakeup pipe on any change.
  - `pub fn start() -> Self`
  - `pub fn wakeup_fd(&self) -> Option<RawFd>`
  - `pub fn drain_wakeup(&self) -> bool` (loops `read` until `WouldBlock`, returning `true` if any wakeup bytes were drained)
  - `pub fn snapshot(&self) -> DbusSnapshot`
  - `pub fn send_media(&self, cmd: MediaCommand)`
  - `impl Drop for DbusRuntime`: sends `RuntimeCommand::Shutdown` (non-blocking `try_send`) and joins the thread cleanly.

### Steps

1. Add `zbus = "6.8.0"`, `futures-lite = "2.7.0"`, `async-channel = "2.5.0"` to `crates/tema-shell/Cargo.toml` and export `pub mod battery; pub mod dbus; pub mod mpris;` in `lib.rs`.
2. Implement `battery.rs`, `mpris.rs`, and `dbus.rs` using `zbus::OwnedVariant` (zero deprecation warnings).
3. Add unit tests for UPower state mapping & formatting, MPRIS label truncation (`max_chars == 0`, artist+title, title-only, `"No Media"`), and `DbusSnapshot` defaults.

### Tests

- `battery_maps_upower_codes_and_hides_when_absent`
- `mpris_formats_and_truncates_artist_title_and_handles_no_media`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell battery::`, `cargo test -p tema-shell mpris::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add shared zbus D-Bus runtime, UPower battery, and MPRIS media backends`

---

## Phase 2: Live Battery & Media pills in `BarView`

- **Goal:** Store `DbusSnapshot` on `BarView` via `set_dbus_snapshot` (keeping `layout`/`build_and_render` signatures backwards-compatible!), hide absent Battery cleanly, highlight low battery in `theme.danger`, and expose `hovered()` + `is_media_hit(HitId)`.
- **Edit:**
  - `crates/tema-shell/src/ui/bar.rs`

### Contracts

In `crates/tema-shell/src/ui/bar.rs`:
- Add fields on `BarView`:
  - `dbus: DbusSnapshot` (defaults to `DbusSnapshot::default()`)
  - `media_hit_ids: HashSet<HitId>` (cleared at the start of `layout()`)
- Add public methods on `BarView`:
  - `pub fn set_dbus_snapshot(&mut self, snapshot: DbusSnapshot)`
  - `pub fn hovered(&self) -> Option<HitId>`
  - `pub fn is_media_hit(&self, id: HitId) -> bool`
- Rendering rules:
  - `build_inner_module_node` returns `Option<UiNode>`: for `BarModule::Battery { warn_below }`, calls `format_battery_label(&self.dbus.battery)`; returns `None` when `!is_present` (omitting Battery inside `BarModule::Pill { children: [Audio, Battery] }` so desktops have no empty battery text!). When present, uses `config.theme.danger` if `percentage <= *warn_below as f64 && status == BatteryStatus::Discharging`, else `config.theme.text`.
  - `build_pill_node` returns `Option<UiNode>`: omits a pill completely if all of its inner children returned `None` (on `ShellConfig::default()`, `Audio` is still present inside `Pill`, so `bar_view_builds_left_center_right_pills_and_hit_tests_hover`'s `hit_rects.len() == 8` continues to pass!).
  - For `BarModule::Media`: renders `format_media_label(&self.dbus.media, 36)` (in `theme.text` when playing/paused, else `theme.muted`) and inserts its `hit_id` into `self.media_hit_ids`.

### Steps

1. Update `crates/tema-shell/src/ui/bar.rs` with `dbus: DbusSnapshot`, `set_dbus_snapshot`, `hovered`, `is_media_hit`, `Option<UiNode>` battery omission, and live media rendering.
2. Add unit tests `bar_view_hides_absent_battery_and_highlights_low_battery` and `bar_view_renders_mpris_media_title`.

### Tests

- `bar_view_hides_absent_battery_and_highlights_low_battery`
- `bar_view_renders_mpris_media_title`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell ui::bar::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Wire UPower battery and MPRIS media pills into BarView`

---

## Phase 3: Integrate `DbusRuntime` in `tema-shell`

- **Goal:** Poll `DbusRuntime::wakeup_fd()` in `tema-shell`, redraw bars on battery/media updates, and dispatch media click actions (`BTN_LEFT` = PlayPause, `BTN_RIGHT` = Next, `BTN_MIDDLE` = Previous).
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Start `let dbus = DbusRuntime::start();` at daemon startup, initialize each `BarSurface`'s `bar.view.set_dbus_snapshot(dbus.snapshot())`, and use `Vec<PollFd>` in the `poll()` loop to include `dbus.wakeup_fd()` when `Some(fd)`.
2. After `poll()`, if `dbus.drain_wakeup()` returns `true`, clone `let snap = dbus.snapshot();`, update `bar.view.set_dbus_snapshot(snap.clone())` on all bars, and redraw all configured bars.
3. On `ShellEvent::PointerButton { surface_id, button, pressed }` (after the existing `backdrop` check): if `pressed` and matching `bar` has `let Some(hit) = bar.view.hovered()` where `bar.view.is_media_hit(hit)`:
   - `0x110` (`BTN_LEFT`) → `dbus.send_media(MediaCommand::PlayPause)`
   - `0x111` (`BTN_RIGHT`) → `dbus.send_media(MediaCommand::Next)`
   - `0x112` (`BTN_MIDDLE`) → `dbus.send_media(MediaCommand::Previous)`
4. Run full `cargo fmt -- --check`, `cargo test -p tema-shell`, and `cargo build --workspace --bins`.

### Done when

- All tests and workspace binary builds pass with 0 warnings.

### Commit

`Integrate shared zbus runtime, battery, and MPRIS media controls in tema-shell`
