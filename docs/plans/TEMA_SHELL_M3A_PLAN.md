# `tema-shell` M3a Plan — `tema` Two-Socket IPC Client & Core Bar Pills

Implement the reconnecting two-socket `$TEMA_SOCK` client (event subscription stream + short-lived command socket), a zero-dependency local wall-clock formatter with tick-aligned `poll()` sleep, and wire live **Workspaces** (active highlight badge + click-to-switch), **Active Window Title**, and **Clock** pills into `BarView` and `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D1, D5, and M3a).
- Base branch & commit: `tema-shell` (`c8a545f`, M1 + M2a + M2b complete).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (D1, D5, and M3a)
- `crates/tema-ipc/src/lib.rs` (`Request`, `Reply`, `Response`, `Event`, `Topic`, `Workspace`, `Window`, `Output`, `LineBuffer`, `encode_line`, `socket_path`, `MAX_LINE`)
- `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/config.rs` (`BarConfig`, `BarModule`, `ThemeConfig`)
- `crates/tema-shell/src/ui/bar.rs` (`BarView`)
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M3a is done:**
- Two-socket `$TEMA_SOCK` client (`TemaIpcClient`) reusing `tema_ipc`:
  - Persistent non-blocking event socket subscribed to `[Topic::Workspaces, Topic::FocusedWindow, Topic::Windows, Topic::Outputs]`, reading the `Subscribed` reply and any immediately following initial `Event` lines through `self.read_buf` (plus initial snapshot fetch over the command socket on connect/reconnect).
  - Short-lived request/reply socket for one-shot commands (`Request::SwitchWorkspace`, `Request::FocusWindow`, etc.) so commands never collide with incoming event frames.
  - Automatic reconnect with exponential backoff (250 ms → 500 ms → 1 s → 2 s cap) if `tema` restarts or the socket is temporarily unavailable.
- Local wall-clock formatter (`clock.rs`) using `libc::localtime_r` + `libc::strftime` (aarch64-safe `libc::c_char`) with tick-aligned `ms_until_next_tick(format)` so `poll()` wakes strictly on the next minute (or second if a seconds specifier is in the format).
- Live **Workspaces** pill in `BarView`: displays `1..=count` badges per output with active highlight pill (`theme.highlight` fill + `theme.background` bold text), occupied (`theme.text`) vs empty (`theme.muted`) styling, per-badge hover `HitId`, and left-click (`BTN_LEFT = 0x110`) → `Request::SwitchWorkspace { index }`.
- Live **Active Window Title** pill: shows focused window's title (fallback to `app_id`, truncated to 42 chars with `…`, or muted `"Desktop"` when none).
- Live **Clock** pill: shows live formatted time from `BarModule::Clock { format }` in bold `theme.text`.

**What is out of scope (deferred to later milestones):**
- `ext-image-copy-capture-v1` live workspace thumbnail previews (M3b).
- `/proc`/`/sys` telemetry & Bento System Monitor (M4).
- PipeWire audio (M5a), `zbus`/UPower/MPRIS (M5b), System Tray (M6), Notifications (M7), Control Center (M8a/M8b), Lock/Polkit/Greetd (M9/M10a/M10b).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | `tema-shell` reuses the shared `tema-ipc` crate directly for `$TEMA_SOCK` framing and types. |
| D5 | Two-socket `$TEMA_SOCK` client (dedicated persistent event subscription socket + short-lived command socket) prevents request/reply interleaving with streamed events. |

## Versions

No new crate dependencies. Reuses `tema-ipc`, `serde_json`, `libc`, `log`, `nix` (`0.31.3`, where `PollTimeout` is `i32`-backed with `TryFrom<u64>` / `PollTimeout::MAX`) already in `crates/tema-shell/Cargo.toml`.

## Dependency graph

- **Phase 1** (`TemaIpcClient` two-socket client + `clock.rs` formatter/tick scheduler)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/ipc.rs`, `crates/tema-shell/src/clock.rs`
- **Phase 2** (`BarView` live `TemaState` + `Clock` rendering & `BarAction` hit-test mapping) — depends on Phase 1
  - Touches: `crates/tema-shell/src/ui/bar.rs`, `crates/tema-shell/src/ui/mod.rs`, `crates/tema-shell/src/bin/tema-shell.rs` (only updating the `build_and_render` call site to pass `&TemaState::default()` so every commit builds cleanly)
- **Phase 3** (`tema-shell` event loop integration: IPC fd + reconnect + clock tick + click-to-switch + cursor-shape dedup) — depends on Phase 2
  - Touches: `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: Two-socket `$TEMA_SOCK` client (`ipc.rs`) & wall-clock helper (`clock.rs`)

- **Goal:** Implement `TemaIpcClient` (event stream + snapshot + one-shot command socket + exponential backoff reconnect) and `clock` formatting/tick helpers with zero new dependencies.
- **Edit:**
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/ipc.rs` (create)
  - `crates/tema-shell/src/clock.rs` (create)

### Contracts

In `crates/tema-shell/src/lib.rs`:
```rust
pub mod clock;
pub mod config;
pub mod ctl;
pub mod ipc;
pub mod render;
pub mod ui;
pub mod wayland;
pub use tema_ipc;
```

In `crates/tema-shell/src/ipc.rs`:
```rust
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TemaState {
    pub workspaces: Vec<tema_ipc::Workspace>,
    pub windows: Vec<tema_ipc::Window>,
    pub focused_window: Option<tema_ipc::Window>,
    pub outputs: Vec<tema_ipc::Output>,
}

pub struct TemaIpcClient { /* socket_path, event_stream: Option<UnixStream>, read_buf: LineBuffer, state: TemaState, next_reconnect: Option<Instant>, backoff_ms: u64 */ }
```
Public API on `TemaIpcClient`:
- `pub fn new(socket_path: PathBuf) -> Self`: initializes disconnected with `next_reconnect: Some(Instant::now())` and `backoff_ms: 250`.
- `pub fn connect_default() -> Self`: calls `Self::new(tema_ipc::socket_path())` and attempts an initial `try_connect(Instant::now())`.
- `pub fn as_raw_fd(&self) -> Option<RawFd>`: returns `event_stream.as_ref().map(AsRawFd::as_raw_fd)`.
- `pub fn is_connected(&self) -> bool`
- `pub fn state(&self) -> &TemaState`
- `pub fn ms_until_reconnect(&self, now: Instant) -> Option<u64>`: returns `None` when connected, `Some(0)` if `next_reconnect <= now`, else remaining milliseconds.
- `pub fn try_connect(&mut self, now: Instant) -> bool`:
  - If already connected or `next_reconnect > Some(now)`, returns `false`.
  - Connects a blocking `UnixStream` (with 500 ms read/write timeouts during handshake), resets `self.read_buf = LineBuffer::default()`, and sends `Request::Subscribe { events: vec![Topic::Workspaces, Topic::FocusedWindow, Topic::Windows, Topic::Outputs] }` via `tema_ipc::encode_line`.
  - **CRITICAL (no `BufReader` over-read):** Because `tema` writes `Reply::Ok(Response::Subscribed)` followed immediately in the same outgoing buffer by initial `Event` lines, read bytes directly from `stream.read(&mut chunk)` into `self.read_buf` (retrying on `ErrorKind::Interrupted`) until `self.read_buf.next_line()` yields the first line. Verify it parses as `Reply::Ok(Response::Subscribed)`.
  - Drain any remaining complete lines already buffered in `self.read_buf` as `tema_ipc::Event`s into `self.state`.
  - Fetch initial snapshots via `self.send_request(...)` (`Workspaces`, `Windows`, `FocusedWindow { seat: None }`, `Outputs`) into `self.state` (ensuring `self.state` is populated even if the compositor did not emit initial events synchronously).
  - Switch `event_stream` to non-blocking (`set_nonblocking(true)`), store `self.event_stream = Some(stream)`, reset `backoff_ms = 250`, clear `next_reconnect`, and return `true`.
  - On any error, drop the stream, reset `self.read_buf = LineBuffer::default()`, schedule `next_reconnect = Some(now + Duration::from_millis(self.backoff_ms))`, double `self.backoff_ms` capped at `2000`, log a debug/warn message, and return `false`.
- `pub fn drain_events(&mut self, now: Instant) -> bool`:
  - Reads non-blockingly from `event_stream` in a loop: retry on `ErrorKind::Interrupted`, stop on `ErrorKind::WouldBlock`, push read bytes into `self.read_buf`, and parse each complete line as `tema_ipc::Event` updating `self.state` (`Workspaces`, `Windows`, `FocusedWindow`, `Outputs`; ignore `NightLight`/`Bell`; log and skip any unparseable JSON line without disconnecting).
  - On EOF (`0` bytes read), `LineError`, or non-`WouldBlock`/non-`Interrupted` I/O error: close `event_stream`, reset `self.read_buf = LineBuffer::default()`, schedule reconnect at `now + 250ms` (`backoff_ms = 250`).
  - Returns `true` if `self.state` changed (preserving `changed = true` even if EOF/error occurs after applying earlier lines).
- `pub fn send_request(&self, req: &tema_ipc::Request) -> Result<tema_ipc::Response, String>`:
  - Opens a fresh short-lived `UnixStream::connect(&self.socket_path)` with 1 s read/write timeouts, writes `tema_ipc::encode_line(req)`, reads one `\n`-terminated line via `BufReader::new(stream.take((tema_ipc::MAX_LINE + 2) as u64)).read_line(&mut line)` and verifies `line.ends_with('\n')` (returning a clear error if truncated/overlong or EOF), parses `tema_ipc::Reply`, and returns `Ok(resp)` or `Err(msg)`.
- `pub fn switch_workspace(&self, index: u32) -> Result<(), String>`: calls `self.send_request(&tema_ipc::Request::SwitchWorkspace { index })` and maps `Ok(_)` to `Ok(())`.
- `pub fn focus_window(&self, id: u64) -> Result<(), String>`: calls `self.send_request(&tema_ipc::Request::FocusWindow { id })` and maps `Ok(_)` to `Ok(())`.

In `crates/tema-shell/src/clock.rs`:
- `pub fn format_local_time(format: &str) -> String`:
  - Uses `SystemTime::now()` → `libc::localtime_r` (checking for null return) → `libc::strftime` into a 128-byte `[u8; 128]` stack buffer cast via `.cast::<libc::c_char>()` (aarch64-safe, never `as *mut i8`), sanitizing interior NULs in `format` and falling back to `"%H:%M"` if `format` is empty or `strftime` returns `0`.
- `pub fn format_has_seconds(format: &str) -> bool`:
  - Scans `format` respecting `%%` escapes, skipping optional `strftime` flags/width/modifiers (`-`, `_`, `0`, `^`, `#`, ASCII digits, `E`, `O`) between `%` and the conversion specifier, and returns `true` if any of `S`, `T`, `X`, `r`, `s`, `c` appears.
- `pub fn ms_until_next_tick(format: &str) -> u64`:
  - Uses `SystemTime::now().duration_since(UNIX_EPOCH)` to compute remaining milliseconds until the next second boundary (if `format_has_seconds(format)`) or next minute boundary, plus a 50 ms safety margin so `localtime_r` is guaranteed to have rolled over.

### Steps

1. Update `crates/tema-shell/src/lib.rs` to export `pub mod clock;` and `pub mod ipc;`.
2. Implement `crates/tema-shell/src/ipc.rs` reusing `tema_ipc::{Request, Reply, Response, Event, Topic, LineBuffer, encode_line, socket_path, MAX_LINE}`.
3. Implement `crates/tema-shell/src/clock.rs`.
4. Add unit tests for `ipc` (mock `UnixListener` server sending `Subscribed` + immediate initial `Event` in the same write, plus streamed `Workspaces`/`FocusedWindow` events, `switch_workspace` command, and reconnect after disconnect) and `clock` (`format_has_seconds` including `%%S`/`%-S`/`%c`, `format_local_time`, `ms_until_next_tick` bounds).

### Tests

- `ipc_subscribes_fetches_snapshot_receives_events_and_sends_switch_workspace`
- `ipc_reconnects_after_disconnect_with_backoff`
- `clock_detects_seconds_formats_and_computes_tick_bounds`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell ipc::`, and `cargo test -p tema-shell clock::` pass with 0 warnings.

### Commit

`Add two-socket tema IPC client and local clock formatter`

---

## Phase 2: Live Workspaces, Title & Clock pills in `BarView`

- **Goal:** Upgrade `BarView` to render live `TemaState` workspaces (clickable badges with active highlight), active window title, and live clock text, and expose `hovered()` + `action_for_hit()`.
- **Edit:**
  - `crates/tema-shell/src/ui/bar.rs`
  - `crates/tema-shell/src/ui/mod.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs` (minimal 1-line call-site update passing `&TemaState::default()` into `build_and_render` so the package compiles cleanly at this commit)

### Contracts

In `crates/tema-shell/src/ui/bar.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BarAction {
    SwitchWorkspace(u32),
    ToggleStats,
    ToggleControlCenter,
}
```
Updated `BarView` API:
- `pub fn hovered(&self) -> Option<HitId>` (returns `self.hovered`).
- `pub fn action_for_hit(&self, hit: HitId) -> Option<BarAction>` (looks up `hit` in `self.hit_actions: HashMap<HitId, BarAction>`).
- `pub fn layout(&mut self, config: &ShellConfig, bar_cfg: &BarConfig, output_name: &str, tema: &TemaState, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`:
  - Clears `self.hit_actions.clear()` at the start of `layout()` before populating fresh `HitId` → `BarAction` mappings.
- `pub fn build_and_render(&mut self, config: &ShellConfig, bar_cfg: &BarConfig, output_name: &str, tema: &TemaState, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`: calls `self.layout(...)` then `self.last_layout.paint(renderer, text)`.

Module rendering rules inside `BarView`:
- **`BarModule::Workspaces { count, .. }`:**
  - Outer rounded pill (`surface` fill, `accent` border, `padding_x = 6 * scale`, `gap = 4 * scale`, no outer `hit_id` so individual badges own hover/click).
  - Determines workspaces for `output_name`: entries in `tema.workspaces` where `ws.outputs.is_empty() || ws.outputs.iter().any(|o| o == output_name)`.
  - Badge count is `(*count).max(max_ws_index_for_output).clamp(1, 12)`.
  - For each `idx in 1..=badge_count`:
    - Allocates its own `HitId`, inserts `BarAction::SwitchWorkspace(idx)` into `self.hit_actions` and inserts `hit_id` into `active_ids` so hover animations work per workspace badge.
    - Active (`ws.active || ws.focused`): filled rounded badge (`fill = theme.highlight`, `radius = badge_h * 0.5`), bold `theme.background` text (`idx.to_string()`).
    - Occupied (`ws.windows > 0`, inactive): transparent fill, animated hover border `lerp_rgba(Rgba::new(0, 0, 0, 0), theme.highlight, hover_t)`, `theme.text` label.
    - Empty (`windows == 0`, inactive): transparent fill, animated hover border, `theme.muted` label.
- **`BarModule::Title`:**
  - Uses `tema.focused_window`: if `Some(w)`, displays `if !w.title.is_empty() { &w.title } else { &w.app_id }`, truncated to at most 42 Unicode scalar values (appending `'…'` when truncated) in `theme.text`.
  - If `None`, displays `"Desktop"` in `theme.muted`.
- **`BarModule::Clock { format }`:**
  - Displays `crate::clock::format_local_time(format)` in bold `theme.text`.
- **`BarModule::Stats { .. }`:** registers `BarAction::ToggleStats` on its pill `HitId`.
- **`BarModule::ControlCenter`:** registers `BarAction::ToggleControlCenter` on its pill `HitId`.
- All other modules keep their M2b placeholder labels.

In `crates/tema-shell/src/ui/mod.rs`:
- Re-export `BarAction` alongside `BarView`.

### Steps

1. Update `crates/tema-shell/src/ui/bar.rs` with `BarAction`, `hit_actions`, `hovered()`, `action_for_hit()`, live `Workspaces` per-badge pills, truncated `Title`, and live `Clock`.
2. Re-export `BarAction` in `crates/tema-shell/src/ui/mod.rs`.
3. Update the `build_and_render` call in `crates/tema-shell/src/bin/tema-shell.rs` to pass `&TemaState::default()`.
4. Update the existing `bar_view_builds_left_center_right_pills_and_hit_tests_hover` test for `&TemaState::default()` and the 5 workspace badge `HitId`s (12 total `hit_rects` on default config instead of 8), and add new tests for workspace badge actions and title truncation.

### Tests

- `bar_view_builds_left_center_right_pills_and_hit_tests_hover`
- `bar_view_workspaces_badges_map_to_switch_workspace_actions`
- `bar_view_truncates_long_window_title`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell ui::bar::` pass with 0 warnings.

### Commit

`Wire live tema workspaces, window title, and clock into BarView`

---

## Phase 3: Integrate `TemaIpcClient`, clock ticks & workspace click-to-switch in `tema-shell`

- **Goal:** Poll `TemaIpcClient` + reconnect/clock timeouts in `tema-shell`, dispatch left-click `BarAction::SwitchWorkspace(index)` over IPC, redraw bars on state/clock changes, and deduplicate cursor shape updates.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts & Behavior

In `crates/tema-shell/src/bin/tema-shell.rs`:
1. Add `const BTN_LEFT: u32 = 0x110;` (Linux `BTN_LEFT`).
2. Add `last_cursor_shape: Option<u32>` on `BarSurface`:
   - On `PointerEnter`: always call `client.set_cursor_shape(serial, shape)` and store `bar.last_cursor_shape = Some(shape)`.
   - On `PointerMotion`: only call `client.set_cursor_shape(serial, shape)` when `bar.last_cursor_shape != Some(shape)`, then update `bar.last_cursor_shape = Some(shape)` (fixes M2b End-of-Plan Minor #1).
   - On `PointerLeave`: reset `bar.last_cursor_shape = None`.
3. Helper `bar_clock_format(config: &ShellConfig) -> &str`: recursively inspects `config.bar.{left, center, right}` (including children of `BarModule::Pill`) for `BarModule::Clock { format }`; if any uses seconds (`clock::format_has_seconds`), returns that format, else the first clock format found, defaulting to `"%H:%M"`.
4. Track `let mut next_clock_tick = Instant::now() + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(&config)));` and recompute it whenever `reload_config` succeeds (so switching between `"%H:%M"` and `"%H:%M:%S"` via KDL hot-reload takes effect immediately).
5. Instantiate `let mut tema_ipc = TemaIpcClient::connect_default();` at daemon startup (non-fatal if `tema` IPC socket is absent — reconnects automatically).
6. In the `poll()` loop:
   - Include `tema_ipc.as_raw_fd()` in `poll_fds` when connected (`PollFlags::POLLIN`).
   - Compute `poll_timeout_ms`: minimum of `next_clock_tick.saturating_duration_since(now).as_millis() as u64` and `tema_ipc.ms_until_reconnect(now)` (when disconnected), converted via `PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::MAX)`.
   - After `poll()`:
     - If `!tema_ipc.is_connected()`, call `tema_ipc.try_connect(now)`; if it connected, mark `bars_dirty = true`.
     - If `tema_ipc` fd had `POLLIN | POLLHUP | POLLERR`, call `tema_ipc.drain_events(now)`; if it returned `true`, mark `bars_dirty = true`.
     - If `now >= next_clock_tick`, recompute `next_clock_tick = now + Duration::from_millis(clock::ms_until_next_tick(bar_clock_format(&config)))` and mark `bars_dirty = true`.
     - If `bars_dirty`, redraw all configured bars via `present_bar(..., tema_ipc.state(), ...)`.
7. On `ShellEvent::PointerButton { surface_id, button, pressed }`:
   - Keep the existing `if pressed && backdrop.surface_id() == Some(surface_id) { backdrop.close(&mut client); }` check for **any** button first.
   - Else if `pressed && button == BTN_LEFT`: if matching `bar` has `let Some(hit) = bar.view.hovered()`, look up `bar.view.action_for_hit(hit)`:
     - `Some(BarAction::SwitchWorkspace(idx))` → call `if let Err(e) = tema_ipc.switch_workspace(idx) { log::warn!("switch_workspace({idx}) failed: {e}"); }`.
     - `Some(BarAction::ToggleStats | BarAction::ToggleControlCenter)` → log debug (wired in M4 / M8a).
8. Pass `tema_ipc.state()` into `present_bar` and `reload_config`.

### Steps

1. Wire `TemaIpcClient`, `next_clock_tick`, `poll()` timeout calculation, `BTN_LEFT` workspace click dispatch, and `last_cursor_shape` deduplication into `crates/tema-shell/src/bin/tema-shell.rs`.
2. Run all formatting, tests, and workspace binary builds.

### Tests

- `cargo fmt -- --check`
- `cargo test -p tema-ipc`
- `cargo test -p tema-shell`
- `cargo build --workspace --bins`

### Done when

- All tests and workspace binary builds pass with 0 warnings.
- Hand-verified (optional): `tema-shell` shows live workspaces, active window title, and clock on `tema`, and clicking a workspace badge switches workspaces immediately.

### Commit

`Integrate tema IPC, live clock ticks, and workspace click-to-switch in tema-shell`
