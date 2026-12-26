# M2: ANR Detection & `tema-shell` Modal Plan

Detect unresponsive Wayland (`xdg_wm_base.ping`/`pong`) and XWayland (`_NET_WM_PING`) windows after a configurable timeout, expose ANR state and safe `WaitWindow`/`KillWindow` commands over `tema-ipc`, and render a native `tema-shell` Centered Hero Sheet Wait / Force Quit modal.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M2, D2, Session Lock Security Contract).
- No new Cargo dependencies.

## Read first

- `src/wayland_objects/xdg_wm_base.rs` (lines 40–135)
- `src/clients.rs` (lines 175–185, 940–955, 1130–1230, 4375–4470, 4850–4865)
- `src/state.rs` (lines 1255–1270 — `client_process_info`)
- `src/xwayland/xwm/setup.rs` (lines 110–135)
- `src/xwayland/xwm/mod.rs` (lines 110–145, 265–315)
- `src/xwayland/xwm/window.rs` (lines 160–175, 340–368, 525–570, 905–925, 1715–1775)
- `src/xwayland/xwm/toplevel.rs` (lines 25–45, 170–185)
- `src/wayland_objects/ext_session_lock_v1.rs` (lines 150–170, 260–280, 415–435 — `publish_locked_hint`)
- `src/content_type_timer.rs` (lines 1–150 — template for `AnrTimer`)
- `src/window.rs` (lines 160–245)
- `src/input/focus.rs` (lines 30–120)
- `src/seat.rs` (lines 2055–2135)
- `src/config.rs` (lines 488–505, 1250–1270) & `src/kdl_config.rs` (lines 973–1045)
- `crates/tema-ipc/src/lib.rs` (lines 25–150) & `src/bin/temactl.rs` (lines 1120–1138)
- `src/ipc/connection.rs` (lines 220–275, 340–430), `src/ipc/server.rs` (lines 70–115, 260–375), `src/ipc/snapshot.rs` (lines 14–75)
- `crates/tema-shell/src/ipc.rs` (lines 20–50, 160–190)
- `crates/tema-shell/src/ui/polkit_modal.rs` (lines 1–165) & `crates/tema-shell/src/ui/mod.rs`
- `crates/tema-shell/src/bin/tema-shell.rs` (lines 605–650, 2680–2720, 2975–3035, 4540–4665, 12420–12575, 13730–13795)

## What it is, and what it is not

**What works when done:**
- `general { anr-timeout-ms 5000; }` KDL option (default `5000`, `0` disables ANR).
- Focusing, clicking, or requesting close on a window sends a Wayland `xdg_wm_base.ping` or XWayland `_NET_WM_PING` (throttled while a ping is already in flight or snoozed).
- If no pong arrives within `anr-timeout-ms`, the window is flagged unresponsive (retaining its ping `serial` for late pongs) and broadcast via snapshot-backed `tema-ipc` `Topic::Anr` (`Event::Anr`).
- A late pong, window close, or `WaitWindow` immediately clears/snoozes the unresponsive state.
- `KillWindow` safely terminates XWayland windows via X11 `KillClient` (never `SIGKILL`ing `Xwayland`'s server PID) and Wayland windows via `SIGKILL` to the client PID (plus `ClientManagerAction::Close`).
- `tema-shell` displays a Centered Hero Sheet ANR modal ("Application Not Responding" with app name, title, Wait / Force Quit buttons, and Wayland multi-window process warning), automatically hidden while `session_lock` is active and re-shown on unlock if still unresponsive.

**Out of scope:**
- Coredump/crash reporting, automatic restart of killed apps, or non-window client pinging.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D2 | Native `tema-shell` Centered Hero Sheet modal in its own UI module (`crates/tema-shell/src/ui/anr_modal.rs`), driven via `tema-ipc`. |
| Safety | XWayland `KillWindow` uses X11 `KillClient` (never `SIGKILL` on `Xwayland`'s PID); Wayland `KillWindow` sends `SIGKILL` to the Wayland client PID. |
| Lock | While `state.session_lock.input_gated()` is true, `active_unresponsive` returns empty; `publish_locked_hint` in `ext_session_lock_v1.rs` marks IPC dirty on both lock and unlock when unresponsive windows exist so `tema-shell` hides/re-shows the modal. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (compositor ANR core + Wayland ping/pong + config + timer)
   └──► Phase 2 (XWayland _NET_WM_PING + KillClient + window & lock hooks)
           └──► Phase 3 (tema-ipc Anr topic + WaitWindow/KillWindow + temactl + shell IPC)
                   └──► Phase 4 (tema-shell AnrModalView + modal wiring)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `src/anr.rs` (create), `src/anr_timer.rs` (create), `src/main.rs`, `src/runner.rs`, `src/state.rs`, `src/config.rs`, `src/kdl_config.rs`, `src/clients.rs`, `src/wayland_objects/xdg_wm_base.rs` |
| Phase 2 | `src/anr.rs`, `src/xwayland/xwm/setup.rs`, `src/xwayland/xwm/mod.rs`, `src/xwayland/xwm/window.rs`, `src/xwayland/xwm/toplevel.rs`, `src/xwayland/xwm/tests.rs`, `src/window.rs`, `src/input/focus.rs`, `src/seat.rs`, `src/wayland_objects/ext_session_lock_v1.rs` |
| Phase 3 | `crates/tema-ipc/src/lib.rs`, `src/ipc/snapshot.rs`, `src/ipc/connection.rs`, `src/ipc/server.rs`, `src/bin/temactl.rs`, `crates/tema-shell/src/ipc.rs` |
| Phase 4 | `crates/tema-shell/src/ui/anr_modal.rs` (create), `crates/tema-shell/src/ui/mod.rs`, `crates/tema-shell/src/bin/tema-shell.rs` |

---

## Phase 1: Compositor ANR core, `AnrTimer`, KDL config & Wayland ping/pong

**Goal:** Add `general { anr-timeout-ms }`, `AnrState` + `AnrTimer` model, `ProcessInfo::pid()`, and `xdg_wm_base.ping` / `pong` handling.

**Edit:**
- `src/anr.rs` (create)
- `src/anr_timer.rs` (create)
- `src/main.rs`
- `src/runner.rs`
- `src/state.rs`
- `src/config.rs`
- `src/kdl_config.rs`
- `src/clients.rs`
- `src/wayland_objects/xdg_wm_base.rs`

### Contracts

In `src/config.rs` (`GeneralConfig` & `GeneralConfigFile`):
```rust
pub anr_timeout_ms: u32, // default: 5000 (0 disables ANR)
```
KDL key in `parse_general` (`src/kdl_config.rs`): `anr-timeout-ms` (`single_u32`).

In `src/anr.rs`:
```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnrWindowInfo {
    pub window_id: WindowId,
    pub app_id: String,
    pub title: String,
    pub pid: Option<u32>,
    pub xwayland: bool,
}

#[derive(Default, Debug)]
pub struct AnrState {
    /* pending: BTreeMap<WindowId, PendingPing { serial, deadline }>,
       unresponsive: BTreeMap<WindowId, u32>, // retains ping serial for late pong!
       snoozed_until: BTreeMap<WindowId, Instant>,
       next_serial: u32 */
}

pub(crate) fn ping_window(state: &mut State, window: WindowId, now: Instant, dispatcher: &mut Dispatcher)
pub(crate) fn on_wayland_pong(state: &mut State, client_id: ClientId, serial: u32, dispatcher: &mut Dispatcher)
pub(crate) fn on_timer_fired(state: &mut State, now: Instant, dispatcher: &mut Dispatcher)
pub(crate) fn wait_window(state: &mut State, window: WindowId, now: Instant, dispatcher: &mut Dispatcher)
pub(crate) fn remove_window(state: &mut State, window: WindowId) -> bool
pub(crate) fn has_unresponsive(state: &State) -> bool
pub(crate) fn active_unresponsive(state: &State) -> Vec<AnrWindowInfo>
```

In `src/anr_timer.rs` (mirroring `src/content_type_timer.rs:31, 118`):
```rust
pub struct AnrTimer { /* TimerFd + armed deadline */ }
pub enum AnrTimerAction { Arm { at: Instant }, Disarm, Fired, Stop }
// Model::STOP = Some(AnrTimerAction::Stop)
```

In `src/clients.rs`:
- Add `pub(crate) fn pid(&self) -> Option<u32>` on `ProcessInfo` (`self.cred.pid.try_into().ok().filter(|&p| p > 0)`); read via existing `state.client_process_info: BTreeMap<ClientId, Option<Rc<ProcessInfo>>>` (`src/state.rs:1260`).
- Add `ClientAction::SendWmBasePing { wm_base: Resolved<XdgWmBaseId>, serial: u32 }`, handled in `impl Model for Client { fn process(...) }` (matching `RequestToplevelClose` at `src/clients.rs:4456-4460`):
  ```rust
  if let Some(wm_base) = wm_base.try_ref(state) {
      wm_base.send_event(xdg_wm_base::Event::Ping { serial }, &mut dispatcher);
  }
  ```

### Steps

1. Add `anr_timeout_ms: u32` (default `5000`) to `GeneralConfig` and `GeneralConfigFile`, and parse `anr-timeout-ms` in `src/kdl_config.rs:parse_general`.
2. Create `src/anr_timer.rs` modeled directly on `src/content_type_timer.rs` (including `AnrTimerAction::Stop` and `const STOP: Option<Self::Action> = Some(AnrTimerAction::Stop)`). Register `mod anr; mod anr_timer;` and `runner.add_model(...)` in `src/main.rs`, and stop `AnrTimer` in `src/runner.rs:869`.
3. Create `src/anr.rs` and add `pub anr: AnrState` to `State`:
   - `ping_window`: if `anr_timeout_ms == 0`, return; if `window` already has an in-flight ping, is already unresponsive, or is snoozed until `> now`, return; allocate nonzero wrapping `serial`, record `pending[window] = PendingPing { serial, deadline: now + timeout }`, send `ClientAction::SendWmBasePing` for Wayland windows (XWayland hook added in Phase 2), and re-arm `AnrTimer` to the earliest pending deadline.
   - `on_wayland_pong`: clear any `pending` OR `unresponsive` entry whose `serial` matches for windows belonging to `client_id`; re-arm/disarm `AnrTimer` and call `crate::ipc::mark_dirty(state, dispatcher)` if `unresponsive` changed.
   - `on_timer_fired`: move any `pending` entry with `deadline <= now` into `unresponsive.insert(window, ping.serial)` (calling `crate::ipc::mark_dirty(state, dispatcher)` if any moved) and re-arm `AnrTimer` to the next earliest deadline.
   - `wait_window`: remove `window` from `pending` and `unresponsive`, set `snoozed_until[window] = now + timeout`, and mark IPC dirty if `unresponsive` changed.
   - `remove_window(state, window) -> bool`: remove `window` from `pending`, `unresponsive`, and `snoozed_until` without needing `Dispatcher` (a stale `AnrTimer` firing later is a harmless no-op); return `true` if `window` was in `unresponsive`.
   - `active_unresponsive`: returns empty `Vec` if `state.session_lock.input_gated()`, else resolves live unresponsive windows to `AnrWindowInfo` (using `state.client_process_info` for Wayland; XWayland PID wired in Phase 2).
4. In `src/wayland_objects/xdg_wm_base.rs:127`, replace `Pong { serial: _ } => {}` with `Pong { serial } => crate::anr::on_wayland_pong(state, client.client_id(), serial, dispatcher)` (`ClientDispatcher` implements `DerefMut<Target = Dispatcher>`).

### Tests

Unit tests in `src/anr.rs`:
1. `ping_times_out_into_unresponsive_and_clears_on_late_pong`
2. `wait_window_snoozes_and_clears_unresponsive`
3. `anr_timeout_zero_disables_pinging`
4. `active_unresponsive_hidden_while_session_locked`

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema anr -- --test-threads=8
```

**Commit:** `anr: add compositor ANR tracker, timer, config, and Wayland ping/pong`

---

## Phase 2: XWayland `_NET_WM_PING`, safe `KillWindow`, window & session-lock hooks

**Goal:** Wire XWayland `_NET_WM_PING` / `KillClient`, connect focus/click/close/destroy and lock/unlock hooks, and implement `anr::kill_window`.

**Edit:**
- `src/anr.rs`
- `src/xwayland/xwm/setup.rs`
- `src/xwayland/xwm/mod.rs`
- `src/xwayland/xwm/window.rs`
- `src/xwayland/xwm/toplevel.rs`
- `src/xwayland/xwm/tests.rs`
- `src/xwayland/xwm/manage_tests.rs`
- `src/window.rs`
- `src/input/focus.rs`
- `src/seat.rs`
- `src/wayland_objects/ext_session_lock_v1.rs`

### Contracts

In `src/window.rs` (`pub trait Toplevel`, matching `request_close` at L125):
```rust
fn is_xwayland(&self) -> bool { false }
fn xwayland_pid(&self) -> Option<u32> { None }
fn request_xwayland_ping(&self, _serial: u32, _dispatcher: &mut Dispatcher) {}
fn request_xwayland_kill(&self, _dispatcher: &mut Dispatcher) {}
```

In `src/xwayland/xwm/mod.rs`:
```rust
WmEvent::Ping { window: Window, serial: u32 }
WmEvent::Kill { window: Window }
```

In `src/anr.rs`:
```rust
pub(crate) fn on_xwayland_pong(state: &mut State, window: WindowId, serial: u32, dispatcher: &mut Dispatcher)
pub(crate) fn kill_window(state: &mut State, window: WindowId, dispatcher: &mut Dispatcher) -> bool
```

### Steps

1. In `src/xwayland/xwm/setup.rs:115`: add `atoms._NET_WM_PING` to `supported_atoms` (updating return type from `[Atom; 12]` to `[Atom; 13]`) and update the hardcoded `_NET_SUPPORTED` array assertion in `src/xwayland/xwm/tests.rs:1928-1947`.
2. In `src/window.rs` & `src/xwayland/xwm/{toplevel.rs, mod.rs, window.rs}`:
   - Add the 4 default methods (`is_xwayland`, `xwayland_pid`, `request_xwayland_ping`, `request_xwayland_kill`) to `pub trait Toplevel` in `src/window.rs` (keeping `xwm` and `toplevel` private to `crate::xwayland`).
   - Add `pid: Option<u32>` (with `set_pid()` setter) to `XToplevel`, initialized from `window.pid` when creating `XToplevel` (`window.rs:913`), and pass `ctx` into `Wm::on_client_pid` (`mod.rs:299`, `window.rs:552`) to update the managed `XToplevel`'s `pid`. Implement the 4 `Toplevel` methods on `XToplevel` (`request_xwayland_ping` / `request_xwayland_kill` dispatch `XwaylandAction::Wm { run: self.run, event: WmEvent::Ping/Kill { ... } }`, matching `request_close`).
   - Handle `WmEvent::Ping { window, serial }`: if `win.props.protocols.contains(&atoms._NET_WM_PING)`, send `send_protocol_client_message(window, [atoms._NET_WM_PING.0, serial, window.0, 0, 0])`; if the X11 client does not advertise `_NET_WM_PING` in `WM_PROTOCOLS`, immediately call `crate::anr::on_xwayland_pong(ctx.state, window_id, serial, ctx.dispatcher)` so legacy X11 windows are never falsely flagged ANR.
   - In `Wm::on_client_message` (`window.rs:349`): allow `event.window == ready.root` when `event.r#type == atoms.WM_PROTOCOLS && event.format == 32 && data32[0] == atoms._NET_WM_PING.0`, resolve `Window(data32[2])` to its `WindowId`, and call `crate::anr::on_xwayland_pong(ctx.state, window_id, data32[1], ctx.dispatcher)`.
   - Handle `WmEvent::Kill { window }`: send `KillClient { resource: window.0 }` unconditionally (never killing `Xwayland`'s server PID).
3. In `src/anr.rs`:
   - Complete `ping_window` for XWayland windows via `toplevel.is_xwayland()` → `toplevel.request_xwayland_ping(serial, dispatcher)`, and populate `AnrWindowInfo.{xwayland, pid}` from `toplevel.is_xwayland()` / `toplevel.xwayland_pid()`.
   - Implement `kill_window`:
     - If `toplevel.is_xwayland()`: call `toplevel.request_xwayland_kill(dispatcher)`, call `remove_window`, mark IPC dirty, return `true`.
     - Otherwise (Wayland window): look up non-XWayland client PID via `state.client_process_info`, send `libc::kill(pid as libc::pid_t, libc::SIGKILL)`, dispatch `ClientManagerAction::Close { id: client_id }`, call `remove_window`, mark IPC dirty, return `true`.
4. Wire hooks:
   - `src/input/focus.rs` (`set_keyboard_focus_with_snapshot`): call `anr::ping_window` on newly focused window.
   - `src/seat.rs` (`dispatch_pointer_button`): on `button_state == 1`, call `anr::ping_window` on clicked window.
   - `src/window.rs`: change `State::request_window_close(&mut self, window: WindowId, dispatcher: &mut Dispatcher) -> bool` from `&self` to `&mut self` (both callers already hold `&mut State`) and call `crate::anr::ping_window(self, window, Instant::now(), dispatcher)`; in `State::destroy_window(&mut self, id: WindowId)` call `crate::anr::remove_window(self, id);` (existing destroy paths already trigger IPC refresh).
   - `src/wayland_objects/ext_session_lock_v1.rs`: change `publish_locked_hint` (L420) to take `state: &mut State` (all 3 call sites already hold `&mut State`) and call `if crate::anr::has_unresponsive(state) { crate::ipc::mark_dirty(state, dispatcher); }` so both locking (hiding modal) and unlocking (re-showing deferred modal) update `tema-shell`.

### Tests

1. Unit test in `src/xwayland/xwm/tests.rs`: root-window `_NET_WM_PING` `ClientMessage` calls `on_xwayland_pong`, and windows without `_NET_WM_PING` in `WM_PROTOCOLS` are not flagged ANR.
2. Unit test in `src/anr.rs`: `kill_window` on an XWayland window dispatches `WmEvent::Kill` and never calls `SIGKILL` on XWayland's server PID.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema anr -- --test-threads=8 && cargo test --bin tema xwm -- --test-threads=8
```

**Commit:** `anr: wire XWayland _NET_WM_PING, safe KillClient, and window/lock hooks`

---

## Phase 3: `tema-ipc` `Anr` topic, `WaitWindow`/`KillWindow` requests, `temactl` & shell IPC

**Goal:** Expose `Anr` snapshot events and `WaitWindow`/`KillWindow` requests across `tema-ipc`, `tema`, `temactl`, and `tema-shell`'s IPC client.

**Edit:**
- `crates/tema-ipc/src/lib.rs`
- `src/ipc/snapshot.rs`
- `src/ipc/connection.rs`
- `src/ipc/server.rs`
- `src/bin/temactl.rs`
- `crates/tema-shell/src/ipc.rs`

### Contracts

In `crates/tema-ipc/src/lib.rs`:
```rust
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnrWindow {
    pub window_id: u64,
    pub app_id: String,
    pub title: String,
    pub pid: Option<u32>,
    pub xwayland: bool,
}

// In Request:
WaitWindow { id: u64 },
KillWindow { id: u64 },

// In Topic:
Anr,

// In Event:
Anr { windows: Vec<AnrWindow> },
```

### Steps

1. Add `AnrWindow`, `Request::{WaitWindow, KillWindow}`, `Topic::Anr`, and `Event::Anr { windows }` to `crates/tema-ipc/src/lib.rs`.
2. In `src/ipc/snapshot.rs`: add `pub anr: Vec<AnrWindow>` populated from `crate::anr::active_unresponsive(state)` and map `Topic::Anr` in `snapshot::topic`.
3. In `src/ipc/connection.rs` & `src/ipc/server.rs`:
   - Intercept `Request::WaitWindow { id }` and `Request::KillWindow { id }`, dispatch `IpcServerAction::{WaitWindow { id }, KillWindow { id }}` → `anr::wait_window` / `anr::kill_window`, reply `Response::Done` (or `Error` if unknown window).
   - Add `WaitWindow`/`KillWindow` arms in `handle_line` (L343) and `"wait_window" | "kill_window"` in `request_error` (L423), matching `FocusWindow`.
   - Include `Topic::Anr` in `changed_topics` and keep it opt-in (excluded from empty-subscribe broadcast like `WindowSwitcher` / `ConfigErrors`).
4. In `src/bin/temactl.rs:1122`: add `proto::Topic::Anr => "anr"` to `protocol_name`.
5. In `crates/tema-shell/src/ipc.rs`: add `Topic::Anr` to `SUBSCRIBED_TOPICS` and `pub anr_windows: Vec<AnrWindow>` to `TemaState`, updated on `Event::Anr` and cleared on disconnect (folding `!self.state.anr_windows.is_empty()` into `disconnect_for_reconnect`'s returned `cleared` bool so `tema-shell` closes an open `anr_modal` on IPC disconnect).

### Tests

1. Round-trip JSON serialization tests in `crates/tema-ipc/src/lib.rs` for `Request::WaitWindow`, `Request::KillWindow`, `Topic::Anr`, and `Event::Anr`.
2. `crates/tema-shell/src/ipc.rs` test verifying `apply_event(Event::Anr { .. })` updates `anr_windows` and disconnect clears it.

### Done when

```bash
cargo fmt -- --check && cargo test -p tema-ipc -- --test-threads=8 && cargo test -p tema-shell ipc -- --test-threads=8 && cargo test --bin tema ipc -- --test-threads=8 && cargo test --bin temactl -- --test-threads=8
```

**Commit:** `ipc: add Anr snapshot topic and WaitWindow/KillWindow requests`

---

## Phase 4: `tema-shell` Centered Hero Sheet ANR modal

**Goal:** Implement `AnrModalView` in a dedicated UI module and wire it into `tema-shell`'s modal lifecycle (opening on `tema.anr_windows`, dismissing on pong/close/lock, sending `WaitWindow` on Wait/Escape/Enter or `KillWindow` on Force Quit).

**Edit:**
- `crates/tema-shell/src/ui/anr_modal.rs` (create)
- `crates/tema-shell/src/ui/mod.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/ui/anr_modal.rs`:
```rust
pub const ANR_LOGICAL_W: u32 = 380;
pub const ANR_LOGICAL_H: u32 = 240;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnrModalAction {
    Wait,
    ForceQuit,
}

pub struct AnrModalView { /* layout + hit_actions */ }
impl AnrModalView {
    pub fn new() -> Self
    pub fn build_and_render(&mut self, config: &ShellConfig, window: &AnrWindow, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<AnrModalAction>
}
```

### Steps

1. Create `crates/tema-shell/src/ui/anr_modal.rs` matching `PolkitModalView` / `PinentryModalView` Centered Hero Sheet aesthetics:
   - Warning icon badge (`UiContent::Icon`), title `"Application Not Responding"`, subtitle with app name / window title (plus a subtle muted note `"Force quitting will close all windows of this process."` when `!window.xwayland`), and two action buttons: secondary `"Wait"` (safe default for Escape/Enter) and danger `"Force Quit"`.
   - Export from `crates/tema-shell/src/ui/mod.rs`.
2. Wire `AnrModalSurface` into `crates/tema-shell/src/bin/tema-shell.rs` (keeping glue minimal and matching `PolkitModalSurface` / `PinentryModalSurface`):
   - Sync from `tema.anr_windows.first()` via `sync_anr_modal`:
     - If Polkit or Pinentry is open, defer opening `anr_modal` until the auth modal closes; in `sync_polkit_modal` (L4931–4990, opening branch) and `open_pinentry_modal`, close any already-open `anr_modal` so auth modals always have exclusive `KB_EXCLUSIVE` precedence.
     - Re-run `sync_anr_modal` whenever `polkit_modal` or `pinentry_modal` closes (or on each loop iteration when `anr_modal.is_none() && polkit_modal.is_none() && pinentry_modal.is_none() && !tema_ipc.state().anr_windows.is_empty()`) so a deferred ANR modal opens immediately after auth completes.
     - If `tema.anr_windows` becomes empty (late pong, window closed, or session locked), close `anr_modal` immediately.
     - If `anr_modal` is already open and `tema.anr_windows.first()` changes to a different `window_id` or updated metadata, update `anr_modal.window` and re-present.
   - On `AnrModalAction::Wait`, `Escape`, `Enter`, or backdrop click (`tema-shell.rs:12362-12395`): send `Request::WaitWindow { id }` via `tema_ipc.send_request` and close modal.
   - On `AnrModalAction::ForceQuit`: send `Request::KillWindow { id }` via `tema_ipc.send_request` and close modal.
   - Include `anr_modal` in `close_backdrop_if_unused`, pointer/keyboard event dispatch, and shutdown cleanup.

### Tests

1. Unit tests in `crates/tema-shell/src/ui/anr_modal.rs`: layout fits within `ANR_LOGICAL_W × ANR_LOGICAL_H`, `Wait` and `ForceQuit` hit-test accurately, and Wayland vs XWayland notice text renders properly.

### Done when

```bash
cargo fmt -- --check && cargo test -p tema-shell -- --test-threads=8 && cargo build -p tema-shell --bins
```

**Commit:** `tema-shell: add Centered Hero Sheet ANR modal`
