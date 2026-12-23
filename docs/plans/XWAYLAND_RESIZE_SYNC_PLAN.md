# Xwayland Interactive Resize Throttling & `_NET_WM_SYNC_REQUEST` Plan

## Summary

Eliminate interactive resize lag and unpainted black bands on Xwayland windows (both floating and tiled) by:
1. Adding XSync (`SYNC` 3.1) wire support, startup negotiation, and the `_NET_WM_SYNC_REQUEST`, `_NET_WM_SYNC_REQUEST_COUNTER`, and `_XWAYLAND_ALLOW_COMMITS` atoms in `src/x11/`.
2. Coalescing and throttling Xwayland `ConfigureWindow` requests during interactive floating and tiled resizes to at most 1 configure in flight (released on surface commit or a 50 ms timeout, bypassing throttle on final release), matching `XdgToplevel`'s resize pacing.
3. Implementing EWMH `_NET_WM_SYNC_REQUEST` (basic counter) + `_XWAYLAND_ALLOW_COMMITS` commit gating with a 150 ms monotonic `TimerFd` safety timeout so Xwayland withholds `wl_surface.commit` until the X11 client finishes painting the resized frame.

## Prerequisites

- Base branch: `wip` (at or after `3c3f13b`).
- `/usr/share/xcb/sync.xml` is present on the host for `cargo test regenerate_x11_generated -- --ignored`.
- Work in a dedicated git worktree (e.g., `.claude/worktrees/xwayland-resize-sync`) on its own branch.

## Read First

- `src/x11/gen/emit.rs` (lines 14–98, 250–290, 935–960: `MODULE_FILES`, `SELECTION`, `Gen::resolve`, `encode_named`)
- `src/x11/atoms.rs` (lines 20–145: `atoms!` macro)
- `src/x11/startup.rs` (lines 31–160, 250–400, 560–575, 850–1095: `Extensions`, `StartupEvent`, `SPECS`, `send_version`, `note_version`, `wire_name`, startup tests)
- `src/x11/testing.rs` (lines 1–60, 295–360: `EXTENSIONS`, `reply_to`)
- `src/xwayland/mod.rs` (lines 98–170, 395–420: `XwaylandAction`, `ModelAction`, `on_surface`)
- `src/xwayland/surfaces.rs` (lines 1–50: `SurfaceEvent`, `SurfaceSerials::apply`)
- `src/xwayland/xwm/mod.rs` (lines 52–245, 264–340: `Wm`, `WmEvent`, `Wm::start`, `Wm::handle`, `Wm::stop`)
- `src/xwayland/xwm/cursor.rs` (lines 150–170: `fresh_id`)
- `src/xwayland/xwm/window.rs` (lines 59–250, 535–560, 965–1010, 1100–1290: `Managed`, `XWindow`, `on_core_event`, `on_surface_event`, `forget`, `on_unmap`, `leave_managed`, `reconfigure`, `resize`, `reconfigure_window`, `configure_target`, `send_protocol_message`)
- `src/xwayland/xwm/props.rs` (lines 23–90, 150–248: `WindowProps`, `loads`, `apply`, `on_property_reply`)
- `src/xwayland/xwm/setup.rs` (lines 115–135: `supported_atoms`)
- `src/xwayland/xwm/timer.rs` (lines 1–127: `TransferTimer`)
- `src/xwayland/xwm/toplevel.rs` (lines 165–200: `XToplevel::interactive_resize`)
- `src/xwayland/xwm/tests.rs` (lines 1035–1075, 1860–1885: `props::loads` and `setup_requests` tests)
- `src/xwayland/xwm/manage_tests.rs` (lines 815–830, 2110–2145: floating resize tests)
- `src/wayland_objects/wl_surface.rs` (lines 4645–4710: Xwayland commit path)
- `src/wayland_objects/xdg_surface.rs` (lines 98–110, 497–540: `RESIZE_CONFIGURE_TIMEOUT` reference pattern)

## What It Is, and What It Is Not

**What works when done:**
- Floating and tiled interactive resizes of Xwayland windows coalesce per-tick in `Phase::Layout` instead of flooding `ConfigureWindow` at 1000 Hz pointer motion rate.
- Non-XSync Xwayland windows throttle interactive `ConfigureWindow` to 1 in flight, releasing on `wl_surface` buffer commit (`SurfaceEvent::Committed`) or after 50 ms, and always send the final size immediately on grab release.
- XSync-capable Xwayland windows (advertising `_NET_WM_SYNC_REQUEST` in `WM_PROTOCOLS` and setting `_NET_WM_SYNC_REQUEST_COUNTER`, e.g., Emacs, GTK, Qt, Electron) gate Xwayland commits via `_XWAYLAND_ALLOW_COMMITS = 0` → `_NET_WM_SYNC_REQUEST` → `ConfigureWindow` → `SyncAlarmNotify` (or 150 ms safety timer) → `_XWAYLAND_ALLOW_COMMITS = 1`, eliminating unpainted black bands during resize.

**Out of scope:**
- Extended two-counter `_NET_WM_SYNC_REQUEST` (client-initiated continuous frame pacing outside WM resizes). Using the basic counter (index 0 of `_NET_WM_SYNC_REQUEST_COUNTER`, which is always populated even when a client advertises 2 counters) covers interactive resizes cleanly without extended-counter parity state machines.
- Native Wayland (`xdg_toplevel`) resize behavior (already throttled in `xdg_surface.rs`).
- Changing tiled focus-border rendering during resize.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | **Basic `_NET_WM_SYNC_REQUEST` counter (index 0):** Universally supported by GTK, Qt, Emacs, Chromium/Electron even when 2 counters are advertised; avoids extended-counter odd/even state complexity while fully synchronizing WM-initiated resizes. |
| D2 | **XSync (`SYNC` 3.1) is optional in `x11::startup` (`required: false`):** Matches `X-Resource` (`res: Option<ExtensionInfo>`): if `QueryExtension("SYNC")` replies `present == 0`, startup skips `SyncInitialize` and leaves `extensions.sync = None`; if `present != 0`, `SyncInitialize` is sent and `note_version` behaves identically to `ResVersion`. |
| D3 | **`_XWAYLAND_ALLOW_COMMITS` gating + 150 ms `TimerFd` safety deadline:** Xwayland only holds intermediate black pixmaps when `_XWAYLAND_ALLOW_COMMITS = 0`. A real monotonic `TimerFd` (modeled on `TransferTimer`) guarantees `_XWAYLAND_ALLOW_COMMITS = 1` is restored within 150 ms even if the user stops moving the mouse and the client hangs or ignores `_NET_WM_SYNC_REQUEST`. |
| D4 | **Coalesce floating resize via `XwaylandAction::Reconfigure` (`Phase::Layout`):** `WmEvent::Resize` updates `managed.floating_size` and, when `resizing == true`, dispatches `XwaylandAction::Reconfigure` (which already coalesces in `Phase::Layout`). When `resizing == false` (grab release), it bypasses throttling and immediately emits the final configure. |

## Versions

No new crate dependencies. Uses existing `/usr/share/xcb/sync.xml` (XSync 3.1), existing `heck` crate (`ToSnakeCase`), and existing `nix::sys::timerfd`.

## Phase Dependency Graph

```
Phase 1 (src/x11/*: XSync codegen, startup, atoms, testing)
   │
   ▼
Phase 2 (XWM resize coalescing, 1-in-flight throttling, SurfaceEvent::Committed)
   │
   ▼
Phase 3 (XWM _NET_WM_SYNC_REQUEST, _XWAYLAND_ALLOW_COMMITS, ResizeSyncTimer)
```

Phases run sequentially because Phase 2 builds on `src/xwayland/xwm/` structures and Phase 3 layers XSync + `_XWAYLAND_ALLOW_COMMITS` onto Phase 2's throttled `reconfigure_window` path and uses Phase 1's XSync types/atoms.

---

## Phase 1: X11 XSync Protocol Generation, Startup Negotiation, and Atoms

**Goal:** Fix `emit.rs` for module-qualified types (`sync:INT64`) and camelCase XML field names (`valueType`/`testType`), generate XSync (`SYNC` 3.1) wire types in `src/x11/generated.rs`, negotiate `SYNC` as an optional extension in `src/x11/startup.rs`, and intern `_NET_WM_SYNC_REQUEST`, `_NET_WM_SYNC_REQUEST_COUNTER`, and `_XWAYLAND_ALLOW_COMMITS`.

**Edit:**
- `src/x11/gen/emit.rs`
- `src/x11/generated.rs` (regenerated by `cargo test --bin tema regenerate_x11_generated -- --ignored`)
- `src/x11/mod.rs`
- `src/x11/atoms.rs`
- `src/x11/startup.rs`
- `src/x11/testing.rs`
- `src/xwayland/xwm/tests.rs`

**Contracts:**
- In `src/x11/gen/emit.rs`:
  - Import `heck::ToSnakeCase` alongside `heck::ToUpperCamelCase`.
  - In `Gen::resolve` (lines 250–259): split module-qualified XML type names (like `sync:INT64`):
    ```rust
    fn resolve<'a>(
        &'a self,
        from: &str,
        name: &str,
        want: Want,
    ) -> Result<(&'a Module, &'a Item), String> {
        let (start, bare) = name.split_once(':').unwrap_or((from, name));
        let mut seen = HashSet::new();
        self.resolve_in(start, bare, want, &mut seen)
            .ok_or_else(|| format!("unknown {} {name} referenced from {from}", want.label()))
    }
    ```
  - In `encode_named` (line 945): convert camelCase XML field names (`valueType`, `testType`) to `snake_case`:
    ```rust
    rust_name: ident(&named.name.to_snake_case())?,
    ```
    (Leaves `const_ident` unchanged and does not alter any existing `generated.rs` field names.)
  - `MODULE_FILES`: add `"sync"` → `&["xproto", "composite", "xfixes", "res", "render", "sync"]`.
  - `SELECTION`: add:
    ```rust
    ("sync", "Initialize", SelectionKind::Request),
    ("sync", "CreateAlarm", SelectionKind::Request),
    ("sync", "ChangeAlarm", SelectionKind::Request),
    ("sync", "DestroyAlarm", SelectionKind::Request),
    ("sync", "AlarmNotify", SelectionKind::Event),
    ```
  - Regenerating `src/x11/generated.rs` emits `ExtensionName::Sync`, `Event::SyncAlarmNotify(SyncAlarmNotify)`, `SyncInitialize`, `SyncInitializeReply`, `SyncCreateAlarm`, `SyncCreateAlarmAux` (with `.counter()`, `.value_type()`, `.value()`, `.test_type()`, `.delta()`, `.events()`), `SyncChangeAlarm`, `SyncChangeAlarmAux`, `SyncDestroyAlarm`, `SyncAlarmNotify`, `Alarm`, `Counter`, `Int64`, `Testtype`, `Valuetype`, `Alarmstate`, `Ca`. Re-export these from `src/x11/mod.rs`.
- In `src/x11/atoms.rs`:
  - Insert in alphabetical order inside `intern { ... }` **before `XdndTypeList`** (lines 517 and 530 assert `XdndTypeList` is last):
    ```rust
    _NET_WM_SYNC_REQUEST,
    _NET_WM_SYNC_REQUEST_COUNTER,
    _XWAYLAND_ALLOW_COMMITS,
    ```
  - Update the atom count assertion at `src/x11/atoms.rs:500` from `68 + 13` to `71 + 13`.
- In `src/x11/startup.rs`:
  - Add `pub(crate) sync: Option<ExtensionInfo>` to `Extensions` and `Building`.
  - Add `SyncVersion(Result<SyncInitializeReply, XReplyError>)` to `StartupEvent`.
  - Add to `SPECS` (now `[Spec; 5]`):
    ```rust
    Spec {
        name: ExtensionName::Sync,
        wire: b"SYNC",
        major: 3,
        minor: 1,
        required: false,
    },
    ```
  - In `send_version`, handle `ExtensionName::Sync` by sending `SyncInitialize { desired_major_version: 3, desired_minor_version: 1 }` and mapping the reply to `StartupEvent::SyncVersion`.
  - In `Startup::handle` / `note_version`, handle `StartupEvent::SyncVersion(result)` identically to `ResVersion` (pass `u32::from(reply.major_version)` and `u32::from(reply.minor_version)` to `note_version`; optionality is handled in `finish_extensions` when `present == 0`).
  - Update `wire_name(name: ExtensionName)` (`src/x11/startup.rs:565–572`) to include `ExtensionName::Sync => "SYNC"`.
  - Update existing startup tests in `src/x11/startup.rs` (`standard_server()`, sequence numbers, extension/version counts, including `a_query_error_fails_before_version_queries` adding a 5th `extension_reply(5, &server[4])` and `a_missing_x_resource_is_ready_without_a_version_query` including index 4 `Sync` at sequence 9 / `intern_wire(10)`) for the 5th `SPECS` entry.
- In `src/x11/testing.rs`:
  - Add `pub(crate) const SYNC_MAJOR_OPCODE: u8`, `pub(crate) const SYNC_FIRST_EVENT: u8`, and `SYNC_FIRST_ERROR` constants (non-overlapping with existing `COMPOSITE`/`XFIXES`/`RENDER`/`RES` constants) and a `FixedExtension` entry for `b"SYNC"` in `EXTENSIONS`.
  - In `reply_to`, handle `SYNC_MAJOR_OPCODE` by replying with `SyncInitializeReply { sequence, major_version: 3, minor_version: 1 }`.
- In `src/xwayland/xwm/tests.rs`:
  - Update the 6 post-startup sequence number offsets (`lines 116, 150, 177, 221, 342, 388`) from `8 + NAMES.len()` to `10 + NAMES.len()` (5 `QueryExtension` + 5 version requests).

**Steps:**
1. Update `src/x11/gen/emit.rs` (`ToSnakeCase`, `Gen::resolve`, `encode_named`, `MODULE_FILES`, `SELECTION`).
2. Run `cargo test --bin tema regenerate_x11_generated -- --ignored` to regenerate `src/x11/generated.rs`. Verify `SyncCreateAlarmAux` has `value_type` and `test_type` methods, `SyncAlarmNotify` has `Int64` fields, and `Event::parse` dispatches `(ExtensionName::Sync, SyncAlarmNotify::NUMBER)`.
3. Re-export the generated XSync types from `src/x11/mod.rs`.
4. Add the 3 atoms to `src/x11/atoms.rs`.
5. Wire `ExtensionName::Sync` through `src/x11/startup.rs` (`Extensions`, `StartupEvent`, `SPECS`, `Building`, `finish_extensions`, `send_version`, `handle`, `note_version`, `spec`, `wire_name`, and existing unit tests).
6. Update `src/x11/testing.rs` (`EXTENSIONS`, `pub(crate) SYNC_MAJOR_OPCODE`, `pub(crate) SYNC_FIRST_EVENT`, `reply_to`).
7. Update the 6 `8 + NAMES.len()` sequence offsets to `10 + NAMES.len()` in `src/xwayland/xwm/tests.rs` (lines 116, 150, 177, 221, 342, 388) and any exhaustive matches on `ExtensionName`, `StartupEvent`, `Event`, or `Extensions` across `src/x11/` and `src/xwayland/`.

**Tests:**
- Existing `x11::startup::tests::*` pass with `extensions.sync.is_some()` and the 3 new atoms interned.
- New test in `src/x11/startup.rs`: `startup_succeeds_when_optional_sync_extension_is_absent` (verifies `extensions.sync.is_none()` when `QueryExtension("SYNC")` replies `present: 0`).
- New wire round-trip test in `src/x11/gen/emit.rs`: `sync_create_alarm_and_alarm_notify_wire_roundtrip` (verifies `SyncCreateAlarm` with `SyncCreateAlarmAux` including `value_type`, `test_type`, and `Int64` `value`/`delta` encodes cleanly, and `Event::parse` decodes `SyncAlarmNotify` using `SYNC_FIRST_EVENT + SyncAlarmNotify::NUMBER`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema x11::`
- `cargo test --bin tema xwayland::`

**Commit:** `Add X11 XSync 3.1 protocol support, startup negotiation, and sync atoms`

---

## Phase 2: XWM Interactive Resize Coalescing & 1-In-Flight Throttling

**Goal:** Coalesce floating and tiled interactive resizes of Xwayland windows in `Phase::Layout` and throttle `ConfigureWindow` to at most 1 configure in flight (released on `wl_surface` buffer commit or 50 ms timeout, bypassed on grab release).

**Edit:**
- `src/xwayland/surfaces.rs`
- `src/xwayland/xwm/mod.rs`
- `src/xwayland/xwm/toplevel.rs`
- `src/xwayland/xwm/window.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/xwayland/xwm/manage_tests.rs`

**Contracts:**
- In `src/xwayland/surfaces.rs`:
  ```rust
  #[derive(Clone, Copy, Debug, Eq, PartialEq)]
  pub(crate) enum SurfaceEvent {
      SerialAssigned { serial: u64, surface: Resolved<WlSurfaceId> },
      Committed { surface: Resolved<WlSurfaceId> },
      Destroyed { serial: u64, surface: Resolved<WlSurfaceId> },
  }
  ```
  In `SurfaceSerials::apply`: handle `SurfaceEvent::Committed { .. } => {}` (no serial table mutation).
- In `src/xwayland/xwm/mod.rs`:
  - Update `WmEvent::Resize`:
    ```rust
    Resize {
        window: Window,
        width: i32,
        height: i32,
        resizing: bool,
    },
    ```
- In `src/xwayland/xwm/toplevel.rs`:
  - `XToplevel::interactive_resize(&self, dispatcher, size, resizing)` passes `resizing` through to `WmEvent::Resize { window: self.x_window, width: size.0, height: size.1, resizing }`.
- In `src/xwayland/xwm/window.rs`:
  - Constant:
    ```rust
    pub(super) const XWAYLAND_RESIZE_CONFIGURE_TIMEOUT: Duration = Duration::from_millis(50);
    ```
  - On `Managed`:
    ```rust
    pub(super) resize_in_flight: Option<Instant>,
    pub(super) resize_deferred: bool,
    ```
    (Initialized to `None` / `false`.)
  - Helper `fn window_is_interactively_resizing(state: &State, window: WindowId, surface: Option<Resolved<WlSurfaceId>>) -> bool`:
    - Returns `true` if any seat has `resize_grab_window() == Some(window)` (floating resize grab active), OR if `surface` is `Some(s)` and `crate::seat::tiled_resize_active_root_surfaces(state).contains(&s)` (tiled resize grab active).

**Steps:**
1. Add `SurfaceEvent::Committed { surface }` to `src/xwayland/surfaces.rs` and handle `SurfaceEvent::Committed { .. } => {}` in `SurfaceSerials::apply`.
2. In `src/wayland_objects/wl_surface.rs`, in `Resolved<WlSurfaceId>::apply_update` **outside** `if was_mapped != is_mapped` (right after line 4692), when `has_xwayland_role && changed && is_mapped`, dispatch:
   ```rust
   dispatcher.dispatch(crate::xwayland::XwaylandAction::Surface {
       client: client.client_id(),
       event: crate::xwayland::SurfaceEvent::Committed { surface: self },
   });
   ```
3. In `Wm::on_surface_event` (`src/xwayland/xwm/window.rs`): wrap the `match event` body in `let outcome = match event { ... }; self.io.flush(&mut self.conn, ctx.dispatcher); outcome` (matching `Wm::handle`) so any `ConfigureWindow` queued by `SurfaceEvent::Committed` is flushed immediately.
4. Update `WmEvent::Resize` in `src/xwayland/xwm/mod.rs`, `XToplevel::interactive_resize` in `src/xwayland/xwm/toplevel.rs` to carry `resizing: bool`, and `Wm::on_configure_request` (`src/xwayland/xwm/window.rs:612`) to call `self.resize(event.window, width, height, false, ctx)?` so client `ConfigureRequest`s still configure synchronously.
5. Update `Wm::resize(id, width, height, resizing, ctx)` in `src/xwayland/xwm/window.rs`:
   - Update `managed.floating_size = Some((at_least_one(width), at_least_one(height)))`.
   - If `resizing`: dispatch `XwaylandAction::Reconfigure` (coalesces all motion events in `Phase::EventHandling` into a single `Phase::Layout` pass) and return `Ok(())`.
   - If `!resizing`: clear `managed.resize_in_flight = None` and `managed.resize_deferred = false`, then immediately call `self.reconfigure_window_at(id, ctx, false, Instant::now())` so grab release always sends the final size immediately.
6. Update `Wm::reconfigure` and `Wm::reconfigure_window` in `src/xwayland/xwm/window.rs`:
   - Factor `reconfigure_window_at(&mut self, id: Window, ctx: &mut WmCtx<'_>, interactive_resize: bool, now: Instant) -> Result<(), WmFailure>`.
   - `reconfigure_window(id, ctx)` computes `interactive_resize = window_is_interactively_resizing(ctx.state, managed.window, window.surface)` and delegates to `reconfigure_window_at(id, ctx, interactive_resize, Instant::now())`.
   - Inside `reconfigure_window_at`:
     - First check throttle state when `interactive_resize == true`: if `managed.resize_in_flight` is `Some(sent_at)` and `now.saturating_duration_since(sent_at) < XWAYLAND_RESIZE_CONFIGURE_TIMEOUT`, set `managed.resize_deferred = true` and return `Ok(())` (before calling `configure_target`, so `take_window_floating_restore` is never consumed when deferring).
     - Compute `let Some(target) = self.configure_target(id, ctx) else { return Ok(()) };`; if `configured == Some(target)`, clear `resize_deferred = false` and return `Ok(())`.
     - Send `ConfigureWindow`, set `managed.configured = Some(target)`.
     - If `interactive_resize`: set `managed.resize_in_flight = Some(now)` and `managed.resize_deferred = false`.
     - Else: set `managed.resize_in_flight = None` and `managed.resize_deferred = false`.
7. Handle `SurfaceEvent::Committed { surface }` in `Wm::on_surface_event`:
   - Find the `XWindow` matching `window.surface == Some(surface)`.
   - If `managed.resize_in_flight.is_some()`:
     - Clear `managed.resize_in_flight = None`.
     - If `std::mem::take(&mut managed.resize_deferred)` is `true`: call `self.reconfigure_window(id, ctx)?` to flush the latest size immediately (flushed by Step 3).
8. Update `src/xwayland/xwm/manage_tests.rs` (line 821: pass `resizing: false`; lines 2110–2141 `a_floating_resize_sends_the_new_size`: add `resizing: true` to the `matches!` pattern at line 2124, pass `resizing: true` at line 2132, and call `handle_event(&mut wm, &mut state, &mut dispatcher, &surfaces, WmEvent::Reconfigure)` after `WmEvent::Resize { resizing: true }` since motion now coalesces via `XwaylandAction::Reconfigure`).

**Tests:**
- `floating_resize_coalesces_motion_and_throttles_to_one_in_flight` (multiple `WmEvent::Resize { resizing: true }` in one tick produce 1 `XwaylandAction::Reconfigure` / 1 `ConfigureWindow`; a second `reconfigure_window_at` within 50 ms is deferred; `SurfaceEvent::Committed` flushes the deferred newest size and writes it to `self.io`; `WmEvent::Resize { resizing: false }` bypasses throttle immediately).
- `floating_resize_throttle_releases_after_timeout` (a second `reconfigure_window_at` at `now + 50ms` sends without waiting for commit).
- `tiled_resize_throttles_while_split_grab_active_and_flushes_on_commit` (verifies `window_is_interactively_resizing` is true during `PointerInteractiveGrab::ResizeSplit` and false after grab ends).
- Update `src/xwayland/xwm/toplevel.rs::interactive_resize_queues_the_wm_resize` for the new `resizing: bool` field.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema xwayland::`
- `cargo test --bin tema wayland_objects::wl_surface::`

**Commit:** `Coalesce and throttle Xwayland interactive resize ConfigureWindow requests`

---

## Phase 3: `_NET_WM_SYNC_REQUEST`, `_XWAYLAND_ALLOW_COMMITS`, and Safety Timer

**Goal:** Synchronize Xwayland resizes for XSync-capable clients using `_NET_WM_SYNC_REQUEST` (basic counter) and `_XWAYLAND_ALLOW_COMMITS` with a 150 ms monotonic `TimerFd` safety timeout, eliminating unpainted black bands when enlarging X11 windows.

**Edit:**
- `src/xwayland/xwm/setup.rs`
- `src/xwayland/xwm/props.rs`
- `src/xwayland/xwm/timer.rs`
- `src/xwayland/xwm/cursor.rs`
- `src/xwayland/xwm/mod.rs`
- `src/xwayland/xwm/window.rs`
- `src/xwayland/xwm/tests.rs`
- `src/xwayland/xwm/manage_tests.rs`

**Contracts:**
- In `src/xwayland/xwm/setup.rs`:
  - Update `supported_atoms(atoms) -> [Atom; 12]` to include `atoms._NET_WM_SYNC_REQUEST`.
- In `src/xwayland/xwm/props.rs`:
  - Add `pub(super) sync_counter: Option<Counter>` to `WindowProps` (default `None`).
  - Update `loads(atoms) -> [(Atom, Atom); 13]` to include `(atoms._NET_WM_SYNC_REQUEST_COUNTER, atoms.CARDINAL)`.
  - In `apply(...)`: when `atom == atoms._NET_WM_SYNC_REQUEST_COUNTER`, call helper `apply_sync_counter(&mut props, result)`:
    ```rust
    fn apply_sync_counter(props: &mut WindowProps, result: Result<Property, PropertyError>) {
        let Ok(property) = result else {
            return;
        };
        if property.format == 0 {
            props.sync_counter = None;
            return;
        }
        let Ok(words) = property.as_u32s() else {
            props.sync_counter = None;
            return;
        };
        props.sync_counter = words.first().copied().filter(|&v| v != 0).map(Counter);
    }
    ```
    (Basic counter is index 0 even when 2 counters are advertised; deleted property has `format == 0` and clears `sync_counter` to `None`.)
  - In `Wm::on_property_reply`: capture `let old_counter = tracked.props.sync_counter;` before `apply(...)`; if `atom == atoms._NET_WM_SYNC_REQUEST_COUNTER && old_counter != new_counter`, call `self.reset_sync_state(window, true, ctx.dispatcher)?` so stale alarms are destroyed and `_XWAYLAND_ALLOW_COMMITS = 1` is restored.
- In `src/xwayland/xwm/cursor.rs`:
  - Change `fn fresh_id(&mut self) -> Result<u32, WmFailure>` (line 153) visibility to `pub(super) fn fresh_id(...)` so `window.rs` can allocate XSync `Alarm` XIDs with proper `WmFailure` handling.
- In `src/xwayland/xwm/timer.rs`:
  - Add `ResizeSyncTimer` (same `CLOCK_MONOTONIC` `TimerFd` + `BTreeMap<Window, Instant>` + `IoUringAction::Read` pattern as `TransferTimer`, dispatching `WmEvent::ResizeSyncTimer`, with `pub(super) const SYNC_TIMEOUT: Duration = Duration::from_millis(150);`, methods `new(run)`, `arm_window(window, deadline, dispatcher)`, `remove(window, dispatcher)`, `expire(now) -> Vec<Window>`, `read_finished()`, `arm(dispatcher)`, `stop(dispatcher)`).
- In `src/xwayland/xwm/mod.rs`:
  - Add `sync_timer: timer::ResizeSyncTimer` field to `Wm` (initialized in `Wm::start`, stopped via `self.sync_timer.stop(dispatcher)` in `Wm::stop`).
  - Add `ResizeSyncTimer` variant to `WmEvent`, handled in `Wm::handle` by calling `self.on_resize_sync_timer(ctx)`.
- In `src/xwayland/xwm/window.rs`:
  - Sync state on `Managed`:
    ```rust
    pub(super) sync_alarm: Option<Alarm>,
    pub(super) sync_value: u64,
    pub(super) sync_pending: Option<u64>,
    pub(super) commits_blocked: bool,
    ```
  - Helper `fn window_supports_sync_request(&self, window: &XWindow) -> Option<Counter>`:
    - Returns `Some(counter)` iff `self.phase` is `WmPhase::Ready(ready)` with `ready.extensions.sync.is_some()`, `window.props.protocols.contains(&ready.atoms._NET_WM_SYNC_REQUEST)`, and `window.props.sync_counter == Some(counter)`.
  - Helper `fn set_allow_commits(&mut self, id: Window, allow: bool) -> Result<(), WmFailure>`:
    - Reuses `crate::x11::change_property_u32s(id, atoms._XWAYLAND_ALLOW_COMMITS, atoms.CARDINAL, &[u32::from(allow)])` and `self.send_request(&change.request())`.
  - Helper `fn send_sync_request(&mut self, id: Window, value: u64) -> Result<(), WmFailure>`:
    - Sends a `WM_PROTOCOLS` `ClientMessage` via `SendEvent` (`destination: id`, `event_mask: EventMask::NoEvent`, `format: 32`, `data32: [atoms._NET_WM_SYNC_REQUEST.0, 0, value as u32, (value >> 32) as u32, 0]`).
  - Helper `pub(super) fn reset_sync_state(&mut self, id: Window, restore_commits: bool, dispatcher: &mut Dispatcher) -> Result<(), WmFailure>`:
    - Cancels `self.sync_timer.remove(id, dispatcher)`.
    - Extracts `sync_alarm` and `commits_blocked` from `managed` (setting `sync_alarm = None`, `sync_pending = None`, `commits_blocked = false`, `resize_in_flight = None`, `resize_deferred = false`).
    - If `sync_alarm` was `Some(alarm)`, sends `SyncDestroyAlarm { alarm }` (best-effort if window/connection is tearing down).
    - If `restore_commits && commits_blocked`, calls `self.set_allow_commits(id, true)?`.

**Steps:**
1. Update `supported_atoms` in `src/xwayland/xwm/setup.rs` and update the `_NET_SUPPORTED` assertion in `src/xwayland/xwm/tests.rs` (lines 1862–1880).
2. Add `sync_counter: Option<Counter>` to `WindowProps`, update `loads(atoms)` and `apply(...)` in `src/xwayland/xwm/props.rs`, call `reset_sync_state` on counter change/deletion in `on_property_reply`, and update the `props::loads` assertion in `src/xwayland/xwm/tests.rs` (lines 1038–1072).
3. Make `fresh_id` `pub(super)` in `src/xwayland/xwm/cursor.rs`.
4. Add `ResizeSyncTimer` in `src/xwayland/xwm/timer.rs` and wire `sync_timer` + `WmEvent::ResizeSyncTimer` into `src/xwayland/xwm/mod.rs` (`Wm::start`, `Wm::handle`, `Wm::stop`).
5. In `Wm::reconfigure_window_at` (`src/xwayland/xwm/window.rs`):
   - Combined throttle check when `interactive_resize == true`:
     ```rust
     if interactive_resize
         && (managed.sync_pending.is_some()
             || managed.resize_in_flight.is_some_and(|sent_at| {
                 now.saturating_duration_since(sent_at) < XWAYLAND_RESIZE_CONFIGURE_TIMEOUT
             }))
     {
         managed.resize_deferred = true;
         return Ok(());
     }
     ```
     (An in-flight XSync request continues deferring past 50 ms until `SyncAlarmNotify` or the 150 ms `sync_timer`; after `_XWAYLAND_ALLOW_COMMITS = 1` is sent, `resize_in_flight = Some(now)` defers the next configure until Xwayland actually commits the unblocked frame via `SurfaceEvent::Committed` or 50 ms elapses.)
   - Compute `size_changed = (target.width, target.height) != configured.map_or((window.geometry.width, window.geometry.height), |c| (c.width, c.height))`. Only use `_NET_WM_SYNC_REQUEST` + `_XWAYLAND_ALLOW_COMMITS` when `size_changed` is `true` and `window_supports_sync_request` returns `Some(counter)` (avoids blocking commits on position-only moves or initial placement at the window's existing size).
   - When emitting a synced `ConfigureWindow` (both during interactive resize AND on final release/layout size change):
     1. Advance `sync_value`: `managed.sync_value = managed.sync_value.wrapping_add(1); if managed.sync_value == 0 { managed.sync_value = 1; }`.
     2. Compute `int64 = Int64 { hi: (value >> 32) as i32, lo: value as u32 }`.
     3. If `managed.sync_alarm` is `None`: allocate `alarm = Alarm(self.fresh_id()?)`, send `SyncCreateAlarm` with `SyncCreateAlarmAux::default().counter(counter).value_type(Valuetype::Absolute).value(int64).test_type(Testtype::PositiveComparison).delta(Int64 { hi: 0, lo: 0 }).events(1)`, store `managed.sync_alarm = Some(alarm)`.
     4. Else: send `SyncChangeAlarm` on the existing alarm with `counter(counter).value_type(Valuetype::Absolute).value(int64).test_type(Testtype::PositiveComparison).delta(Int64 { hi: 0, lo: 0 }).events(1)`.
     5. If `!managed.commits_blocked`: call `self.set_allow_commits(id, false)?` and set `managed.commits_blocked = true`.
     6. Call `self.send_sync_request(id, value)?` **before** `ConfigureWindow`.
     7. Send `ConfigureWindow`, update `managed.configured = Some(target)`.
     8. Set `managed.sync_pending = Some(value)`, `managed.resize_in_flight = Some(now)`, `managed.resize_deferred = false`, and arm `self.sync_timer.arm_window(id, now + timer::SYNC_TIMEOUT, ctx.dispatcher)`.
6. Handle `Event::SyncAlarmNotify(ev)` in `Wm::on_core_event`:
   - Find the window whose `managed.sync_alarm == Some(ev.alarm)`.
   - Require `let Some(pending) = managed.sync_pending else { return Ok(()) };`.
   - Guard signed `Int64.hi`: if `ev.counter_value.hi < 0`, ignore and return `Ok(())`; otherwise compute `let counter_value = (u64::from(ev.counter_value.hi as u32) << 32) | u64::from(ev.counter_value.lo);` and ignore if `counter_value < pending`.
   - Clear `managed.sync_pending = None` and call `self.sync_timer.remove(id, ctx.dispatcher)`.
   - If `managed.commits_blocked`:
     - Call `self.set_allow_commits(id, true)?` and set `managed.commits_blocked = false`.
     - Set `managed.resize_in_flight = Some(Instant::now())` and do **not** call `reconfigure_window` synchronously — this prevents sending `ChangeProperty(_XWAYLAND_ALLOW_COMMITS = 1)` and `ChangeProperty(_XWAYLAND_ALLOW_COMMITS = 0)` in the same X11 write batch before Xwayland's `BlockHandler` commits the painted frame. Once Xwayland commits (`SurfaceEvent::Committed`), Step 7 clears `resize_in_flight` and flushes `resize_deferred` immediately (and if Xwayland had no damage to commit, the 50 ms `XWAYLAND_RESIZE_CONFIGURE_TIMEOUT` or grab release still releases `resize_in_flight`).
   - Else (`!commits_blocked`): clear `managed.resize_in_flight = None` and if `std::mem::take(&mut managed.resize_deferred)` is `true`, call `self.reconfigure_window(id, ctx)?`.
7. Handle `SurfaceEvent::Committed` in `Wm::on_surface_event`:
   - If `managed.sync_pending.is_some()`, do NOT clear `resize_in_flight` on commit (wait for `SyncAlarmNotify` or `ResizeSyncTimer`).
   - Otherwise (`sync_pending.is_none()`), clear `resize_in_flight = None` and if `std::mem::take(&mut managed.resize_deferred)` is `true`, call `self.reconfigure_window(id, ctx)?` to flush the deferred resize now that Xwayland has committed the unblocked frame.
8. Handle `WmEvent::ResizeSyncTimer` via factored `expire_resize_sync(&mut self, now: Instant, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>` (for deterministic unit testing without sleeping, matching `expire_transfers`):
   - `Wm::on_resize_sync_timer(ctx)` calls `self.sync_timer.read_finished(); self.expire_resize_sync(Instant::now(), ctx)`.
   - `expire_resize_sync(now, ctx)` expires due windows via `self.sync_timer.expire(now)`, re-arms `self.sync_timer.arm(ctx.dispatcher)`, and for each expired `id`: clears `sync_pending = None`; if `commits_blocked`, calls `self.set_allow_commits(id, true)?`, sets `commits_blocked = false`, and sets `resize_in_flight = Some(now)` (letting `SurfaceEvent::Committed` or the next 50 ms timeout flush `resize_deferred` without re-blocking commits in the same batch); else clears `resize_in_flight = None` and flushes `resize_deferred` if set.
9. Cleanup invariants (never leak an alarm or leave `_XWAYLAND_ALLOW_COMMITS = 0`):
   - In `leave_managed` (`src/xwayland/xwm/window.rs:969`, which covers `on_unmap`, `unpair`, and `on_configure` override-redirect transitions): call `let _ = self.reset_sync_state(id, true, ctx.dispatcher);` **before** `window.managed.take()`.
   - In `Wm::forget` (`DestroyNotify`, before removing from `self.windows`): call `let _ = self.reset_sync_state(event.window, false, ctx.dispatcher);` (destroys alarm and removes timer without sending `ChangeProperty` on a destroyed window).

**Tests:**
- `sync_request_blocks_commits_until_alarm_notify_and_flushes_deferred_resize` (verifies exact wire order: `SyncCreateAlarm` → `ChangeProperty(_XWAYLAND_ALLOW_COMMITS = 0)` → `SendEvent(_NET_WM_SYNC_REQUEST)` → `ConfigureWindow`; second resize while pending is deferred; stale `SyncAlarmNotify` with `counter_value < pending` or negative `hi` is ignored; matching `SyncAlarmNotify` sends `ChangeProperty(_XWAYLAND_ALLOW_COMMITS = 1)` without immediately re-blocking; subsequent `SurfaceEvent::Committed` flushes the deferred size with `SyncChangeAlarm` → `ChangeProperty(_XWAYLAND_ALLOW_COMMITS = 0)` → `SendEvent(_NET_WM_SYNC_REQUEST)` → `ConfigureWindow`).
- `sync_request_timeout_unblocks_commits_and_flushes_deferred_resize` (advances `now + 150ms` via `expire_resize_sync(now, ctx)`; verifies `_XWAYLAND_ALLOW_COMMITS = 1` is restored without re-blocking in the same batch, and subsequent `SurfaceEvent::Committed` flushes the deferred resize).
- `position_only_move_and_same_size_initial_configure_skip_sync_request` (verifies moving a window or first-time configure at existing `window.geometry` size sends `ConfigureWindow` without `_XWAYLAND_ALLOW_COMMITS = 0` or `_NET_WM_SYNC_REQUEST`).
- `leave_managed_and_destroy_clean_up_sync_alarm_and_restore_commits` (verifies `SyncDestroyAlarm` + `_XWAYLAND_ALLOW_COMMITS = 1` on unmap/unpair, and `SyncDestroyAlarm` without `ChangeProperty` on destroy).
- `counter_property_change_destroys_old_alarm_and_restores_commits` (verifies `on_property_reply` for `_NET_WM_SYNC_REQUEST_COUNTER` resets sync state).
- `window_without_sync_protocol_uses_commit_throttling_without_allow_commits` (verifies fallback when `_NET_WM_SYNC_REQUEST` or `_NET_WM_SYNC_REQUEST_COUNTER` is absent).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema x11::`
- `cargo test --bin tema xwayland::`
- Manual check on TTY2: resize floating and tiled Emacs (`Super+mouse:right`), verify smooth resize with no black bands and no stuck window on fast drag/release.

**Commit:** `Synchronize Xwayland resizes with _NET_WM_SYNC_REQUEST and _XWAYLAND_ALLOW_COMMITS`
