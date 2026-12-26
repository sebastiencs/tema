# M8: Native EIS Server & Input Capture Barriers Plan

Add a privileged EIS (`libei`) server in `tema` over `$XDG_RUNTIME_DIR/tema-eis.sock` (`0600`, `SCM_RIGHTS` FD passing) using `reis = "0.7.1"`, supporting EIS-session-scoped transient seats, emulated pointer/keyboard/scroll injection into `tema`'s seat pipeline, and screen-edge `InputCapture` barriers with session-lock and escape-keybind safety.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M8, D8, Session Lock Security Contract).
- New dependency: `reis = "0.7.1"` (pure Rust, MIT, default features — no async runtime).

## Read first

- `src/seats.rs` (lines 40–55, 110–120, 438–515, 555–725)
- `src/seat.rs` (lines 415–505, 1455–1470, 1950–2050, 2200–2295, 2453–2595, 2970–3000)
- `src/libinput.rs` (lines 560–720)
- `src/wayland_objects/zwlr_virtual_pointer_v1.rs` (lines 36–110, 165–245, 315–515)
- `src/xkb.rs` (lines 20–35, 95–115 — `keymap_blob()`)
- `src/input/pointer_lock.rs` (lines 145–175)
- `src/ipc/server.rs` (lines 115–170 — `IoUringAction::Accept` listener pattern)
- `src/io_uring/model.rs` (lines 40–80, 265–315, 540–570 — `Recvmsg`, `Sendmsg`, `Poll`, `PollOut`, `PollRemove`)
- `src/main.rs` (lines 105–125, 170–240, 405–460) & `src/runner.rs` (lines 854–880)

## What it is, and what it is not

**What works when done:**
- `tema` listens on `$XDG_RUNTIME_DIR/tema-eis.sock` (`0600`, same-UID privileged control socket) for control commands from `tema-portal`:
  - `CreateSession { mode, pointer, keyboard, transient_seat }` → creates a `socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC)`, starts an `EisClient` model on one end, and passes the peer FD back via `SCM_RIGHTS` (`IoUringAction::Sendmsg`).
  - `SetBarriers { session_id, barriers }` / `EnableCapture { session_id }` / `DisableCapture { session_id }` / `ReleaseCapture { session_id, cursor_pos }` / `CloseSession { session_id }` → manages `InputCapture` barriers and session lifecycle.
- **EIS `Sender` sessions (RemoteDesktop — EI client sends emulated input to `tema`):** inject pointer motion, absolute pointer motion, buttons (with per-session held-button cleanup on disconnect), scroll, and keyboard keys (via `seat::handle_pointer_*` / `seat::handle_keyboard_key_at`, advertising `state.xkb.keymap_blob()` via `ei_keyboard.keymap` and output regions via `ei_device.region`).
- **EIS `Receiver` sessions (InputCapture — EI client receives captured input from `tema`):** detect pointer crossings of registered outer-output screen edges before `clamp_pointer_to_outputs`, hide the local cursor and release local focus, emit `CaptureActivated` on the control socket and `ei_device.start_emulating`, forward raw pointer/button/scroll/key/modifiers events to the EIS client, and release cleanly (emitting `CaptureDeactivated`) on escape keybind (`Ctrl+Alt+Shift+Escape`), `ReleaseCapture`, client disconnect, or session lock.
- While `state.session_lock.input_gated()` is true, all EIS emulated input is dropped and any active `InputCapture` session is immediately deactivated.

**Out of scope:**
- `tema-portal` D-Bus daemon and PipeWire streaming (M9a–M10).
- Touch (`ei_touchscreen`) emulation (tracked with `wl_touch`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D8 | Dedicated `$XDG_RUNTIME_DIR/tema-eis.sock` (`0600`, `SCM_RIGHTS`) keeps `tema-ipc` free of FD passing. |
| EI ContextType | Per libei/reis spec, `ContextType::Sender` (`= 2`) = RemoteDesktop (client sends input to EIS); `ContextType::Receiver` (`= 1`) = InputCapture (client receives captured input from EIS). |
| `reis` I/O | `reis::eis::Context` owns its non-blocking `UnixStream` internally and performs `recvmsg`/`sendmsg` inside `Context::read()` / `Context::flush()`. Drive `EisClient` with `IoUringAction::Poll` / `PollOut` / `PollRemove`, not `Recvmsg` / `Sendmsg`. |
| Transient Seat | EIS sessions can request an EIS-session-scoped transient seat directly inside `tema` (reusing `SeatOrigin::Transient`, cleaned up on EIS disconnect). |
| Lock | While `session_lock.input_gated()` is true, all EIS input is ignored and active `InputCapture` barriers are immediately released via `seat::gate_for_session_lock`. |

## Versions

| Crate | Version | Where | Why |
|---|---|---|---|
| `reis` | `0.7.1` | root `Cargo.toml` (`[dependencies]`, default features) | Pure-Rust `libei`/`libeis` wire protocol types, marshalling, and handshake helpers (MIT, no async runtime). Implementer must re-check via `cargo info reis` and report exact version used. |

## Phase dependency graph

```
Phase 1 (reis dep + mod eis + EIS transient seats + tema-eis.sock control protocol)
   └──► Phase 2 (EisClient Poll-driven handshake + Sender/RemoteDesktop injection + control wiring)
           └──► Phase 3 (InputCapture barriers + Receiver forwarding + seat.rs + control wiring)
                   └──► Phase 4 (main.rs / runner.rs startup & shutdown + end-to-end tests)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `Cargo.toml`, `Cargo.lock`, `src/main.rs`, `src/seats.rs`, `src/eis/mod.rs` (create), `src/eis/control.rs` (create) |
| Phase 2 | `src/eis/mod.rs`, `src/eis/client.rs` (create), `src/eis/control.rs` |
| Phase 3 | `src/eis/mod.rs`, `src/eis/barriers.rs` (create), `src/eis/client.rs`, `src/eis/control.rs`, `src/seat.rs`, `src/state.rs` |
| Phase 4 | `src/main.rs`, `src/runner.rs`, `src/eis/control.rs`, `src/eis/barriers.rs` |

---

## Phase 1: Add `reis`, `mod eis;`, EIS transient seats & `tema-eis.sock` control server

**Goal:** Add `reis = "0.7.1"`, declare `mod eis;` in `src/main.rs`, add EIS-scoped transient seat helpers in `src/seats.rs`, and implement the `tema-eis.sock` (`0600`) control protocol and listener with `SCM_RIGHTS` FD passing.

**Edit:**
- `Cargo.toml`
- `Cargo.lock`
- `src/main.rs`
- `src/seats.rs`
- `src/eis/mod.rs` (create)
- `src/eis/control.rs` (create)

### Contracts

In `src/seats.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum TransientSeatOwner {
    Wayland(ClientId),
    Eis(u64),
}

pub(crate) fn create_eis_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    eis_session_id: u64,
) -> Result<SeatId, TransientSeatDenied>

pub(crate) fn remove_eis_transient_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
) -> bool
```
Invariants on `Seats::transient_owners: BTreeMap<SeatId, TransientSeatOwner>`:
- `transient_owner(seat) -> Option<ClientId>` continues returning `Option<ClientId>` (matching only `TransientSeatOwner::Wayland(c)`).
- `transient_count_for(client)` counts only `TransientSeatOwner::Wayland(c)` entries.
- `remove_transient_seat` removes only `TransientSeatOwner::Wayland(_)` seats; `remove_eis_transient_seat` removes only `TransientSeatOwner::Eis(_)` seats. Both share the `MAX_TRANSIENT_SEATS` total cap.

In `src/eis/mod.rs` (shared types used by `control.rs`, `client.rs`, and `barriers.rs`):
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EisSessionMode {
    /// EI client sends emulated input to tema (RemoteDesktop).
    Sender,
    /// EI client receives captured input from tema (InputCapture).
    Receiver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarrierSpec {
    pub id: u32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}
```

In `src/eis/control.rs` (newline-delimited JSON control protocol over `$XDG_RUNTIME_DIR/tema-eis.sock`, with 1 `SCM_RIGHTS` FD attached to `SessionCreated` replies):
```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum EisControlRequest {
    CreateSession {
        mode: EisSessionMode,
        pointer: bool,
        keyboard: bool,
        transient_seat: bool,
    },
    SetBarriers { session_id: u64, barriers: Vec<BarrierSpec> },
    EnableCapture { session_id: u64 },
    DisableCapture { session_id: u64 },
    ReleaseCapture { session_id: u64, cursor_pos: Option<(f64, f64)> },
    CloseSession { session_id: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum EisControlReply {
    SessionCreated { session_id: u64 }, // accompanied by 1 SCM_RIGHTS peer FD
    Ok,
    Error { message: String },
    /// Server-pushed event when a barrier triggers capture on a Receiver session.
    CaptureActivated {
        session_id: u64,
        barrier_id: u32,
        activation_id: u32,
        cursor_pos: (f64, f64),
    },
    /// Server-pushed event when capture ends (escape key, lock, disconnect, or release).
    CaptureDeactivated {
        session_id: u64,
        activation_id: u32,
    },
}
```

### Steps

1. Run `cargo info reis` to verify `0.7.1` and add `reis = "0.7.1"` to root `Cargo.toml`.
2. In `src/main.rs`: add `mod eis;` so Phases 1–3 compile and execute `src/eis/*` tests immediately.
3. In `src/seats.rs`: widen `Seats::transient_owners` to `BTreeMap<SeatId, TransientSeatOwner>` preserving all existing `transient_owner`/`transient_count_for`/`remove_transient_seat` behavior, and add `create_eis_transient_seat` / `remove_eis_transient_seat`.
4. Create `src/eis/mod.rs` (defining `EisSessionMode`, `BarrierSpec`, `pub mod control;`) and `src/eis/control.rs`:
   - `EisControlServer` model (modeled on `IpcServer` at `src/ipc/server.rs:118-166`): binds `$XDG_RUNTIME_DIR/tema-eis.sock` with `0o600` permissions, accepts connections via `IoUringAction::Accept`, spawns `EisControlConn` models, unlinks socket on `Stop`/`Drop`.
   - `EisControlConn`: reads JSON lines via `IoUringAction::Recvmsg` (treating `Ok(RecvmsgCompleted { buffer, .. })` with `buffer.is_empty()` as EOF), replies via `IoUringAction::Sendmsg` (note: `Sendmsg` takes no `id` field; serialize outgoing messages with a send queue and `send_in_flight` flag matching `ProcessManager::submit`). Phase 1 stubs session spawning with `Error { message: "not wired yet" }` (wired in Phases 2 & 3).

### Tests

1. `src/seats.rs`: `create_eis_transient_seat` respects `MAX_TRANSIENT_SEATS`, creates a `SeatOrigin::Transient` seat, does not appear in Wayland `transient_owner`, and `remove_eis_transient_seat` cleans it up.
2. `src/eis/control.rs`: JSON round-trip tests for all `EisControlRequest` and `EisControlReply` variants (including `CaptureActivated` and `CaptureDeactivated`).

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema eis -- --test-threads=8 && cargo test --bin tema seats -- --test-threads=8
```

**Commit:** `eis: add reis dependency, EIS transient seats, and tema-eis.sock control server`

---

## Phase 2: `EisClient` handshake, `Sender` (RemoteDesktop) input injection & control wiring

**Goal:** Implement the `IoUringAction::Poll`-driven `EisClient` `Model` using `reis::eis::Context`, wire `CreateSession` / `CloseSession` in `src/eis/control.rs`, and support `Sender` (RemoteDesktop) pointer/scroll/button/keyboard injection into `tema`'s seat pipeline.

**Edit:**
- `src/eis/mod.rs`
- `src/eis/client.rs` (create)
- `src/eis/control.rs`

### Contracts

In `src/eis/client.rs`:
```rust
model_instance_id!(pub(crate) EisClientId => EisClient);

pub struct EisClient {
    /* session_id, control_conn: EisControlConnId, mode: EisSessionMode,
       pointer: bool, keyboard: bool, seat_id: SeatId, transient_seat: bool,
       pointer_registered: bool, context: reis::eis::Context,
       held_buttons: BTreeMap<u32, u64>, held_keys: BTreeSet<u32>,
       pending_scroll: PendingScroll, poll_in_id, poll_out_id */
}
```

### Steps

1. Implement `EisClient` in `src/eis/client.rs` driven by `IoUringAction::Poll` (readiness for `context.read()` + draining `context.pending_request()`) and `IoUringAction::PollOut` (armed whenever `context.flush()` returns `WouldBlock`/`EAGAIN`, cancelled via `IoUringAction::PollRemove` on stop/disconnect):
   - Handle `ei_handshake`: validate client `ContextType` matches `self.mode` (`ContextType::Sender` for `EisSessionMode::Sender`, `ContextType::Receiver` for `EisSessionMode::Receiver`; disconnect on mismatch), negotiate interface versions, create `ei_connection` and `ei_seat`, advertise seat capabilities (pointer, pointer_absolute, button, scroll if `self.pointer`; keyboard if `self.keyboard`), and send `ei_seat.done`.
   - On `ei_seat.bind(capabilities)`: create the bound `ei_device` objects (for pointer_absolute, advertise `ei_device.region(x, y, width, height, scale)` for each `state.output_layout().entries()`; for keyboard, send `ei_keyboard.keymap` using `state.xkb.keymap_blob()`'s sealed `MemFd`), call `ei_device.done` and `ei_device.resumed(serial)`.
   - When pointer capability is bound on a `Sender` session, call `crate::seats::note_virtual_pointer(state, dispatcher, self.seat_id, true)` (recording `pointer_registered = true` so `SeatState::has_pointer()` becomes `true` on transient seats).
2. Handle incoming `Sender` (RemoteDesktop) device requests:
   - Gate every injected event on `!state.session_lock.input_gated() && state.session_active && !dispatcher.shutdown_requested() && state.seats.contains(self.seat_id)`.
   - `ei_pointer.motion_relative` → `seat::handle_pointer_motion`
   - `ei_pointer_absolute.motion_absolute` → `seat::handle_pointer_motion_absolute_at`
   - `ei_button.button` → track per-client held buttons (`BTreeMap<u32, u64>` matching `ZwlrVirtualPointerV1`) → `seat::handle_pointer_button_at`
   - `ei_scroll.scroll` / `scroll_discrete` / `scroll_stop` → accumulate in `PendingScroll`, flush on `ei_device.frame` via `seat::handle_pointer_scroll`
   - `ei_keyboard.key` → track per-client held keys (`BTreeSet<u32>`) → `seat::handle_keyboard_key_at`
   - `ei_connection.sync` / `ei_pingpong` → reply immediately so clients never stall.
3. On `EisClient` disconnect / `Stop`:
   - Release all still-held buttons and keys cleanly.
   - If `self.pointer_registered`, call `crate::seats::note_virtual_pointer(state, dispatcher, self.seat_id, false)`.
   - If `self.transient_seat`, call `crate::seats::remove_eis_transient_seat(state, dispatcher, self.seat_id)`.
4. In `src/eis/control.rs`:
   - Wire `EisControlRequest::CreateSession`: allocate `session_id`, optionally call `seats::create_eis_transient_seat`, create a non-blocking `UnixStream::pair()`, start `EisClient` via `dispatcher.start_model(EisClientId, ...)` on one end, and reply `EisControlReply::SessionCreated { session_id }` with the peer `Rc<OwnedFd>` via `SCM_RIGHTS`.
   - Wire `EisControlRequest::CloseSession` and `EisControlConn` disconnect to stop owned `EisClient` models.

### Tests

1. Unit test in `src/eis/client.rs`: pair a `reis::ei::Context` (`ContextType::Sender`) with `EisClient` over an in-process `UnixStream::pair()`, complete handshake + `ei_seat.bind`, send relative motion + button press + scroll + frame, verify `SeatState::pointer_position()` updates, verify input is ignored while `session_lock` is locked, and verify held buttons release on client drop.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema eis -- --test-threads=8
```

**Commit:** `eis: implement Poll-driven EisClient handshake and Sender input injection`

---

## Phase 3: `InputCapture` barriers, `Receiver` forwarding, `seat.rs` & control wiring

**Goal:** Implement `InputCapture` outer-edge barrier registration and crossing detection in `src/eis/barriers.rs`, forward captured input (including XKB modifiers) to `Receiver` `EisClient`s, hide/restore the local cursor, wire barrier commands/events in `src/eis/control.rs`, and release immediately on escape combo or session lock.

**Edit:**
- `src/eis/mod.rs`
- `src/eis/barriers.rs` (create)
- `src/eis/client.rs`
- `src/eis/control.rs`
- `src/seat.rs`
- `src/state.rs`

### Contracts

In `src/eis/barriers.rs`:
```rust
#[derive(Clone, Copy, Debug)]
pub struct BarrierHit {
    pub clamp_pos: (f64, f64),
}

#[derive(Default, Debug)]
pub struct EisBarrierState { /* registered barriers per session, enabled set, active capture (session_id, control_conn, eis_client, seat, activation_id) */ }

pub(crate) fn check_barrier_crossing(
    state: &mut State,
    seat: SeatId,
    old_pos: (f64, f64),
    raw_new_pos: (f64, f64),
    dispatcher: &mut Dispatcher,
) -> Option<BarrierHit>

pub(crate) fn is_capturing(state: &State, seat: SeatId) -> bool
pub(crate) fn forward_pointer_motion(state: &mut State, seat: SeatId, dx: f64, dy: f64, dispatcher: &mut Dispatcher)
pub(crate) fn forward_pointer_button(state: &mut State, seat: SeatId, button: u32, pressed: bool, dispatcher: &mut Dispatcher)
pub(crate) fn forward_pointer_scroll(state: &mut State, seat: SeatId, frame: &PointerScrollFrame, dispatcher: &mut Dispatcher)
pub(crate) fn forward_keyboard_key(state: &mut State, seat: SeatId, key: u32, pressed: bool, mods: Option<KeyboardModifiers>, dispatcher: &mut Dispatcher)
pub(crate) fn release_capture(state: &mut State, session_id: u64, cursor_pos: Option<(f64, f64)>, dispatcher: &mut Dispatcher)
pub(crate) fn release_all_for_lock(state: &mut State, dispatcher: &mut Dispatcher)
```

### Steps

1. Create `src/eis/barriers.rs` and add `pub eis_barriers: crate::eis::barriers::EisBarrierState` to `State`:
   - Validate barrier segments lie on an outer edge of `state.output_layout().entries()` (horizontal or vertical segment with positive length).
   - `check_barrier_crossing`: only runs when `!state.session_lock.input_gated()`, `!crate::input::pointer_lock::compositor_blocks_pointer_capture(state, seat)`, `active_pointer_lock.is_none()`, and `active_pointer_confine.is_none()`. Tests segment `(old_pos -> raw_new_pos)` against enabled barriers; on hit:
     - Activates capture on `(session_id, seat)`, increments `activation_id`.
     - Clamps `seat.pointer_pos` to `clamp_pos`, clears local pointer focus & hides the local cursor (`state.seats[seat].clear_cursor()` + `request_outputs_for_points` to clear cursor plane).
     - Dispatches `EisClientAction::StartEmulating { sequence }` to the `Receiver` `EisClient` and `EisControlConnAction::SendReply(EisControlReply::CaptureActivated { ... })` to the owning control connection.
     - Returns `Some(BarrierHit { clamp_pos })`.
   - `release_capture`: dispatches `EisClientAction::StopEmulating` + `EisControlReply::CaptureDeactivated`, clears active capture, optionally warps cursor via `seat::after_pointer_warp` + `clamp_pointer_to_outputs`, and refreshes pointer focus + cursor.
   - `release_all_for_lock`: calls `release_capture` on any active capture session.
2. In `src/eis/client.rs`: handle `EisClientAction::{StartEmulating, StopEmulating, ForwardMotion, ForwardButton, ForwardScroll, ForwardKey { key, pressed, mods }}` by sending `ei_device.start_emulating`/`stop_emulating`, `ei_pointer.motion_relative`, `ei_button.button`, `ei_scroll.*`, `ei_keyboard.key` (+ `ei_keyboard.modifiers` whenever `mods` is `Some`), and `ei_device.frame`, flushing via `context.flush()` + `PollOut` if `WouldBlock`.
3. In `src/eis/control.rs`: wire `SetBarriers`, `EnableCapture`, `DisableCapture`, `ReleaseCapture` into `state.eis_barriers`, and clean up session barriers / active capture on `CloseSession` or control/EIS disconnect.
4. Hook `src/seat.rs`:
   - In `handle_pointer_motion`: check `if crate::eis::barriers::is_capturing(state, seat)` **before** `send_relative_pointer_motion` (L1966) — forward `(dx, dy)` and return immediately! Otherwise, after computing `(old_x + dx, old_y + dy)` and before `clamp_pointer_to_outputs`, call `check_barrier_crossing`: if `Some(_)`, **return early** (so `refresh_pointer_focus_at` does not re-enter local focus!).
   - In `handle_pointer_button_at` & `handle_pointer_scroll`: if `is_capturing(state, seat)`, forward to EIS and return.
   - In `handle_keyboard_key_at`: after VT-switch check (L2486), if `is_capturing(state, seat)`: if `key_state == 1` and `Ctrl+Alt+Shift+Escape`, call `state.seats[seat].intercept_keyboard_key(key)` (so the `Escape` release doesn't leak to the desktop) and `release_capture(..., None, dispatcher)` and return; otherwise forward key + changed modifiers from `seat.keyboard.update_key(...)` to EIS and return.
   - In `gate_for_session_lock` (L2289): call `crate::eis::barriers::release_all_for_lock(state, dispatcher)`.

### Tests

Unit tests in `src/eis/barriers.rs`:
1. `barrier_crossing_triggers_on_outer_edge_hides_cursor_and_ignores_interior_motion`
2. `barrier_crossing_blocked_while_locked_or_pointer_locked`
3. `release_all_for_lock_deactivates_active_capture`
4. `escape_combo_releases_active_capture_and_intercepts_release`

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema eis -- --test-threads=8
```

**Commit:** `eis: add InputCapture screen-edge barriers, Receiver forwarding, and session-lock release`

---

## Phase 4: Wire `EisControlServer` into `main.rs` / `runner.rs` & end-to-end tests

**Goal:** Register and cleanly stop `EisControlServer` in `src/main.rs` and `src/runner.rs`, and add end-to-end control-socket + `SCM_RIGHTS` FD-handoff tests.

**Edit:**
- `src/main.rs`
- `src/runner.rs`
- `src/eis/control.rs`
- `src/eis/barriers.rs`

### Steps

1. In `src/main.rs`: register `EisControlServer` with `runner.add_model(...)` and start it alongside `IpcServer` (using `$XDG_RUNTIME_DIR/tema-eis.sock`).
2. In `src/runner.rs`: call `self.stop_loaded_singleton::<crate::eis::control::EisControlServer>(&mut dispatcher)` during clean shutdown next to `ContentTypeTimer` (L869).
3. Add end-to-end test in `src/eis/control.rs` verifying `CreateSession` returns `SessionCreated` + a working `SCM_RIGHTS` EIS FD, `SetBarriers` + `EnableCapture` + `DisableCapture` + `CloseSession` round-trip cleanly, and disconnecting the control socket tears down owned EIS sessions.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema eis -- --test-threads=8 && cargo build --bin tema
```

**Commit:** `eis: wire EisControlServer lifecycle in main and runner`
