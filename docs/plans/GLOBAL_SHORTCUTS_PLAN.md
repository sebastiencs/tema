# hyprland-global-shortcuts-v1: implementation plan

## Goal

Implement `hyprland_global_shortcuts_manager_v1` (version 1) and
`hyprland_global_shortcut_v1` (version 1) so that apps (through
xdg-desktop-portal-hyprland: OBS, Discord push-to-talk, …) can register named
shortcuts, and a `[bindings]` entry `{ action = "global-shortcut", shortcut = "app_id:id" }`
sends the app `pressed` when the key goes down and `released` when that key
comes up. A read-only IPC request `global_shortcuts` and `temactl
global-shortcuts` list the registered shortcuts.

Spec: `protocols/hyprland-protocols/protocols/hyprland-global-shortcuts-v1.xml`.

Prerequisite: round 4 Phase 0 (`PROTOCOLS_ROUND4_PLAN.md`) is committed: the
generated types exist and the two interfaces are `fake_obj!` stubs. Track B,
plan 3 of 3: `LOCK_NOTIFY_PLAN.md` and `FOCUS_GRAB_PLAN.md` land before this
plan in the same worktree (`../tema-wt-r4-input`, branch `plan/r4-input`).

Four phases, in order, one commit each, tree green after each. Every design
choice is made below. If the code does not match what this plan describes, stop
and report (`BLOCKED:`) instead of improvising. Line numbers are hints taken at
`wip` `9796077` + Phase 0; search for the quoted anchor text.

Reference implementation: Hyprland
`~/github/Hyprland/src/protocols/GlobalShortcuts.cpp/.hpp` (registry and
events), `src/config/shared/actions/ConfigActions.cpp:1684` (`Actions::global`:
splits `app_id:id` at the first `:`, ignores an empty id or an unregistered
pair, sends `pressed`/`released` from `m_passPressed`),
`src/config/lua/bindings/LuaBindingsDispatchers.cpp:251` (`dsp_global` asks for
a release follow-up) and `src/keybinds/Manager.cpp:612-640` (`invokeBind`: the
release callback is stored on the pressed key and device; a bind with no key
is invoked again with `pressed = false` at once).

The prototype of this exact plan (Phase 0 patch + the four phases below,
copied verbatim) built with no warnings after every phase, passed
`cargo fmt -- --check`, and the final full `cargo test` showed only the 10
known `x11::gen::xml::tests` failures (2829 passed in the tema binary;
`cargo test --bin temactl`: 32 passed).

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Ids: `HyprlandGlobalShortcutsManagerV1Id`, `HyprlandGlobalShortcutV1Id`
  (`crate::protocol_generated`).
- `hyprland_global_shortcuts_manager_v1::Request::RegisterShortcut { shortcut: HyprlandGlobalShortcutV1Id, id: String, app_id: String, description: String, trigger_description: String }`
  (opcode 0; wire order `shortcut`, `id`, `app_id`, `description`,
  `trigger_description`), `hyprland_global_shortcuts_manager_v1::Request::Destroy` (opcode 1).
- `hyprland_global_shortcuts_manager_v1::Error::AlreadyTaken` (= 0) exists but
  is **not used** (see Decisions: a duplicate is accepted and inert).
- `hyprland_global_shortcut_v1::Request::Destroy` (opcode 0).
- `hyprland_global_shortcut_v1::Event::Pressed { tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32 }` (opcode 0),
  `hyprland_global_shortcut_v1::Event::Released { tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32 }` (opcode 1).
- `Constants::INTERFACE_NAME` / `INTERFACE_VERSION` are implemented for
  `crate::wayland_objects::hyprland_global_shortcuts_manager_v1::HyprlandGlobalShortcutsManagerV1`
  (`"hyprland_global_shortcuts_manager_v1"`, 1) and for
  `crate::wayland_objects::hyprland_global_shortcut_v1::HyprlandGlobalShortcutV1`
  (`"hyprland_global_shortcut_v1"`, 1). Both interfaces are version 1: there
  is no `*_SINCE` constant to check.
- Phase 0 stubs to delete (Phase 1), in `src/wayland_objects/mod.rs`:
  `    { hyprland_global_shortcuts_manager_v1, HyprlandGlobalShortcutsManagerV1 },`
  and `    { hyprland_global_shortcut_v1, HyprlandGlobalShortcutV1 },`.

If one of these names differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**Registry and duplicates** (user decision)
- One compositor-wide registry, `State::global_shortcuts: GlobalShortcutRegistry`
  (defined in `src/wayland_objects/hyprland_global_shortcut_v1.rs`), maps each
  `(app_id, id)` pair to its **owner**: a `RegisteredShortcut { shortcut:
  Resolved<HyprlandGlobalShortcutV1Id>, description, trigger_description }`.
- The first `register_shortcut` of a pair owns it. A **duplicate** registration
  of an owned pair (same client or another) is **not a protocol error**: the
  `hyprland_global_shortcut_v1` object is created as usual, but it is not put in
  the registry, so it is **inert** and never receives `pressed`/`released`.
  tema logs a warning naming both clients:
  `global shortcut "app_id:id" of client <new> is already registered by client <owner>; the new one stays inert`.
  Reason: the spec says `already_taken`, but Hyprland in practice never raises
  it (its `register_shortcut` calls `isTaken(id, app_id)` with the two arguments
  swapped), so clients (xdg-desktop-portal-hyprland re-registering after a
  restart, two OBS instances) never expect it. `Error::AlreadyTaken` is unused.
- When the owner is destroyed or its client disconnects, the pair becomes free.
  Ownership does **not** pass to an inert duplicate (kept simple): the
  duplicate stays inert for its whole life, and the next `register_shortcut`
  of that pair owns it. Destroying an inert duplicate changes nothing.
- The pair is the key: `obs:record`, `obs:pause` and `:record` are three pairs.
  An empty `app_id` or `id` is accepted at registration (the spec forbids
  neither; a binding cannot name an empty id, so such a shortcut never fires).
- Destroying the manager keeps every shortcut it created registered and working
  (spec: "All objects created by the manager will still remain valid").
  Hyprland deviates (it erases the client's shortcuts on manager destroy).
- No per-client cap and no ownership check. Entries live exactly as long as
  their objects (removed on destroy and on disconnect), so they are bounded by
  what the client keeps alive, and sandboxed clients cannot reach the global.
  First-come squatting by an unsandboxed client (registering `obs:record`
  before OBS does) is accepted: the real app's object is then inert, the
  warning names both clients, and `temactl global-shortcuts` shows the owner's
  descriptions.
- Client strings are never logged raw: the pair is formatted as
  `format!("{app_id}:{id}")` and logged with `{:?}` (so it appears in quotes,
  `"obs:record"`), and `description` / `trigger_description` with `{:?}`.
  `temactl global-shortcuts` prints them through `str::escape_debug`. A newline
  in a client string therefore cannot forge a log or output line.
- Hidden from sandboxed clients: tema hides every interface not in
  `SANDBOX_ALLOWED_INTERFACES` (`src/security_context.rs`), so nothing is added
  there; Phase 1 adds `"hyprland_global_shortcuts_manager_v1"` to the
  `hidden_globals_from_the_decision_table_are_hidden` test.

**IPC** (user decision)
- Nothing triggers a shortcut over IPC (index decision). A read-only request
  `{"request":"global_shortcuts"}` replies
  `{"ok":{"global_shortcuts":[{"app_id":…,"id":…,"description":…,"trigger_description":…}]}}`
  with every owned pair, sorted by app_id then id (the registry's `BTreeMap`
  order). Inert duplicates are not listed. `temactl global-shortcuts [-j]`
  prints it (text blocks like `temactl seats`, or the JSON value with `-j`).
- The owning client is **not** listed: tema's IPC exposes no client pid or
  process name today (`Window.sandbox` is the only per-client data, and it is
  per window). Adding one is out of scope for this plan.

**Config syntax** (`[bindings]`, also accepted in `[gestures]`, which share `ActionFile`)
- `"Super+Shift+R" = { action = "global-shortcut", shortcut = "app_id:id" }`.
  New optional `ActionFile` field `shortcut: Option<String>`; new variant
  `CompositorAction::GlobalShortcut { app_id: String, id: String }`.
- The value is split at the **first** `:` (`str::split_once(':')`), exactly like
  Hyprland's `action.find_first_of(':')`: `"a:b:c"` → app_id `a`, id `b:c`;
  `":record"` → empty app_id (allowed, as in Hyprland), id `record`.
- Validation errors (each a config load/reload error, as for every other binding):
  - `shortcut` missing: ``binding `{description}` action `global-shortcut` requires `shortcut = "app_id:id"` ``
  - no `:`: ``binding `{description}` shortcut `{shortcut}` is not "app_id:id"``
  - empty id (Hyprland ignores such a bind; tema rejects it at load): ``binding `{description}` shortcut `{shortcut}` has an empty id``
  - `command` or `index` given: the existing `reject_command` / `reject_index`
    messages (``… action `global-shortcut` does not take `command` ``).
  - `shortcut` on any other known action: ``binding `{description}` action `{action}` does not take `shortcut` ``.
    An unknown action keeps its existing "unknown action" error.
- In `[gestures]` the action runs `tap` (see below); Phase 2 tests that a
  `[gestures]` entry with it parses.

**Press and release**
- A `global-shortcut` binding is matched and gated exactly like every other
  `[bindings]` entry in `handle_keyboard_key_at` (`src/seat.rs`): only on a
  press (`key_state == 1`), never while `state.session_lock.input_gated()`, and
  not while the focused surface of that seat has an active
  keyboard-shortcuts inhibitor (then the key goes to the client and nothing is
  sent). VT switching is checked before bindings and is unaffected.
- When it runs, the key is intercepted (`intercept_keyboard_key`, as today,
  so its release never reaches a client) and, instead of `execute_action`,
  `hyprland_global_shortcut_v1::press_key(state, dispatcher, seat, key, app_id, id, input_time)`
  runs. If the pair has an owner, it records `(seat, key) → owner` in the
  registry's `held` map and sends `pressed` to the owner. If the pair has no
  owner: a debug log (`global shortcut {app_id}:{id} is not registered; binding ignored`;
  these strings come from the user's config), nothing recorded, and the key is
  still swallowed (Hyprland's `global` dispatcher also consumes the key).
- **Release detection:** at the very top of the release path of
  `handle_keyboard_key_at` (before the intercepted-release swallow), every
  release (`key_state == 0`) calls
  `hyprland_global_shortcut_v1::release_key(state, dispatcher, seat, key, input_time)`,
  which removes `(seat, key)` from `held` and, if it was there, sends `released`
  to that same object. So the release is the **release of the key that triggered
  the bind, on the same seat** (Hyprland stores the release callback on the
  pressed key and device the same way). Releasing the modifiers first does
  not release the shortcut; the same key code released on another seat does not
  either.
- **A press of `(seat, key)` that is already in `held`** first sends `released`
  to the previous object, then records and sends `pressed` (both with the new
  press's time). This covers a stale entry left by a keyboard unplugged while
  the key was down (tema does not synthesize releases on device removal), and
  two keyboards of one seat pressing the same key: `pressed` and `released`
  always alternate, and the next press after a replug is not lost.
- Two different keys bound to the same shortcut each send their own
  `pressed`/`released` pair, as in Hyprland.
- Synthesized releases go through the same path, so a held shortcut always gets
  its `released`: session lock (`gate_for_session_lock` → `release_seat_input`),
  VT switch / session pause (`quiesce_for_session_pause`), seat removal
  (`remove_seat` → `release_seat_input`), a device moved to another seat by a
  config reload (`release_pressed_input`). Those releases carry `InputTime::now()`.
  The later real release of the key finds nothing in `held` and sends nothing.
- Shortcut destroyed or client gone while held: its `held` entries are dropped
  by `unregister`; the release sends nothing.
- Shortcut registered while the key is held (the press found no owner): the
  release sends nothing (no `released` without a `pressed`).
- Config reload while held: `held` does not depend on the config. The release
  still sends `released` even if the binding was removed or changed.
- A `global-shortcut` action with no key (a `[gestures]` swipe, or any other
  `execute_action` caller) runs `tap`: `pressed` then `released` with the same
  `InputTime::now()` timestamp, like Hyprland's `invokeBind(bind, false)` for a
  bind without a key.
- Remaining limitation: a keyboard unplugged while a bound key is down sends no
  `released` until that key code goes down or up again on that seat, the seat
  is removed, the session is paused or locked, or the shortcut is destroyed.

**Timestamps**
- `tv_sec_hi`/`tv_sec_lo`/`tv_nsec` come from the key event's `InputTime`
  (`src/seat.rs`): libinput events carry CLOCK_MONOTONIC microseconds
  (`InputTime::from_usec(key.time_usec())`, `src/libinput.rs:447`), which is the
  clock Hyprland uses (`Time::steadyNow()` = `std::chrono::steady_clock`).
  `sec = usec / 1_000_000`, `tv_sec_hi = (sec >> 32) as u32`,
  `tv_sec_lo = sec as u32`, `tv_nsec = (usec % 1_000_000) * 1000`.
  Hyprland stamps the time of sending instead; tema uses the event time it
  already has, which is the same clock and more precise.
- Delivery: `press_key`/`release_key`/`tap` run with the global `Dispatcher`,
  so they queue `ClientAction::GlobalShortcut { shortcut, pressed, time }` to the
  shortcut's client; `Client::process` sends the event if the object still
  exists (same model as `ClientAction::ShortcutsInhibitorState`).

**Seats**
- A binding fires from whichever seat's keyboard pressed it (index decision);
  `held` is keyed by `(SeatId, key)`. Focus-grab (seat0 only) does not change
  this: bindings run before any focus routing.

**Xwayland, virtual keyboards, input method**
- Xwayland: not relevant (no X protocol for this). `zwp_virtual_keyboard_v1`
  keys do not go through `[bindings]` today, so they never trigger a shortcut.
  The input-method keyboard grab (`forward_hardware_key`) runs after bindings,
  so a bound key never reaches it; nothing changes there.

---

## What already exists (reuse, do not rebuild)

- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  (global, request dispatch fixture, `closed` helper),
  `src/wayland_objects/zwp_idle_inhibitor_v1.rs` (unregister on destroy and on
  `on_client_disconnect`).
- Event from outside a request: `ClientAction::ShortcutsInhibitorState`
  (variant `src/clients.rs:1164`, handler `src/clients.rs:4444`).
- Key path: `handle_keyboard_key_at` `src/seat.rs:2297`. Order: modifier update,
  intercepted-release swallow (`:2312`), VT switch (`:2317`), bindings
  (`:2326-2355`, with the keyboard-shortcuts-inhibit check), IME, focus fixup,
  forward to client. `InputTime` `src/seat.rs:64` (`usec()`, `msec()`,
  `from_usec`, `from_msec`, `now()`).
- Synthesized releases: `gate_for_session_lock` `src/seat.rs:2159`,
  `release_pressed_input` `:2165`, `release_seat_input` `:2183`,
  `quiesce_for_session_pause` `:2213`. All call `handle_keyboard_key_at(…, key, 0, now)`.
- Config: `CompositorAction` `src/config.rs:562`, `ActionFile` `:596`,
  `execute_action` `:1906`, `compositor_action_from_file` `:2014`,
  `reject_command` / `reject_index` (after `indexed_action`),
  test `toggle_shortcuts_inhibit_parses` (`:4708`).
- State: `ctm_control_owner` field `src/state.rs:1216`, initializer `:1390`.
- Sandbox: `hidden_globals_from_the_decision_table_are_hidden` `src/security_context.rs:169`.
- IPC: `Request` / `Response` / `Seat` / `InputDevice` in `src/ipc/proto.rs`
  (`:26`, `:96`, `:157`), `handle_line` and `request_error` in
  `src/ipc/connection.rs` (`:290`, `:342`), `snapshot::seats` in
  `src/ipc/snapshot.rs:60`. `temactl` (`src/bin/temactl.rs`): `USAGE` `:19`,
  `enum Command` `:49`, `parse_args` `:123`, `execute` `:212`, `show`,
  `format_seats` `:322`, `push_block`; tests `format_seats_lists_each_seat_and_its_devices`.
  `temactl` compiles `src/ipc/proto.rs` by path, so its tests run that file's
  tests a second time.
- Test helpers: `state_for_tests`, `test_client_and_dispatcher`, `insert_window`,
  `raw_request_from_event` (`src/test_support.rs`); `Dispatcher::test_matching_actions_for`,
  `test_for_each_queued_action`, `test_has_queued_action(_for)` (`src/runner.rs:318-440`);
  `crate::seats::{create_seat, remove_seat, SeatOrigin}`;
  `state.session_lock.mark_locked_for_tests()`. Keycodes: 125 = Super
  (KEY_LEFTMETA), 19 = R (KEY_R).

---

## Phase 1: objects, global, registry

**Goal:** the global is advertised; clients can register and destroy shortcuts;
the first registration of a pair owns it and a duplicate is inert; cleanup is
correct. No binding triggers anything yet.

### 1a. `src/wayland_objects/mod.rs`
1. In the alphabetical `pub mod` list at the top, insert these two lines so
   the list stays sorted (they go after `pub mod hyprland_ctm_control_manager_v1;`
   and after any `pub mod hyprland_focus_grab_…;` lines added by
   `FOCUS_GRAB_PLAN.md`, and before any `pub mod hyprland_lock_…;` lines added
   by `LOCK_NOTIFY_PLAN.md`; `cargo fmt` keeps this order):
   ```rust
   pub mod hyprland_global_shortcut_v1;
   pub mod hyprland_global_shortcuts_manager_v1;
   ```
2. In the `fake_obj! { … }` block, under the comment
   `// Round 4, track B (LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md)`,
   delete exactly these two lines (keep the comment):
   ```rust
       { hyprland_global_shortcuts_manager_v1, HyprlandGlobalShortcutsManagerV1 },
       { hyprland_global_shortcut_v1, HyprlandGlobalShortcutV1 },
   ```

### 1b. New file `src/wayland_objects/hyprland_global_shortcut_v1.rs` (full content)

```rust
//! `hyprland_global_shortcut_v1` and the compositor-wide registry of shortcuts.

use std::collections::BTreeMap;

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{hyprland_global_shortcut_v1, HyprlandGlobalShortcutV1Id, WaylandId},
    seats::SeatId,
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

/// The shortcut that owns one `(app_id, id)` pair, with the texts it registered.
#[derive(Debug)]
pub(crate) struct RegisteredShortcut {
    pub(crate) shortcut: Resolved<HyprlandGlobalShortcutV1Id>,
    pub(crate) description: String,
    pub(crate) trigger_description: String,
}

/// The owner of every `(app_id, id)` pair, across all clients, and the
/// shortcuts whose `pressed` was sent for a key that is still down. A shortcut
/// registered for a pair that already has an owner is not in this registry:
/// it is inert and never receives an event.
#[derive(Debug, Default)]
pub struct GlobalShortcutRegistry {
    registered: BTreeMap<(String, String), RegisteredShortcut>,
    /// `(seat, key)` whose press sent `pressed`. The release of that key on that
    /// seat sends `released` to the same object.
    held: BTreeMap<(SeatId, u32), Resolved<HyprlandGlobalShortcutV1Id>>,
}

impl GlobalShortcutRegistry {
    /// The shortcut that owns `(app_id, id)`, if any.
    pub(crate) fn owner(
        &self,
        app_id: &str,
        id: &str,
    ) -> Option<Resolved<HyprlandGlobalShortcutV1Id>> {
        self.registered
            .get(&(app_id.to_owned(), id.to_owned()))
            .map(|registered| registered.shortcut)
    }

    /// Make `shortcut` the owner of `(app_id, id)`. When the pair already has an
    /// owner, nothing changes and the owner is returned as the error.
    pub(crate) fn register(
        &mut self,
        app_id: String,
        id: String,
        shortcut: Resolved<HyprlandGlobalShortcutV1Id>,
        description: String,
        trigger_description: String,
    ) -> Result<(), Resolved<HyprlandGlobalShortcutV1Id>> {
        if let Some(owner) = self.owner(&app_id, &id) {
            return Err(owner);
        }
        self.registered.insert(
            (app_id, id),
            RegisteredShortcut { shortcut, description, trigger_description },
        );
        Ok(())
    }

    /// Forget `shortcut`: the pair it owns (an inert duplicate does not take
    /// it over) and every held key that pressed it.
    pub(crate) fn unregister(&mut self, shortcut: Resolved<HyprlandGlobalShortcutV1Id>) {
        self.registered
            .retain(|_, registered| registered.shortcut != shortcut);
        self.held.retain(|_, held| *held != shortcut);
    }

    /// Every owned pair as `((app_id, id), owner)`, sorted by app_id then id.
    // Phase 3 (IPC) uses it in production; remove this attribute in Phase 3.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&(String, String), &RegisteredShortcut)> {
        self.registered.iter()
    }
}

/// One shortcut object. It owns its pair in [`GlobalShortcutRegistry`], or it
/// is an inert duplicate.
#[derive(Debug)]
pub struct HyprlandGlobalShortcutV1 {
    id: HyprlandGlobalShortcutV1Id,
}

impl HyprlandGlobalShortcutV1 {
    pub(crate) fn new(id: HyprlandGlobalShortcutV1Id) -> Self {
        Self { id }
    }

    fn unregister(&self, client: &Client, state: &mut State) {
        if let Some(me) = client.resolve(self.id, state) {
            state.global_shortcuts.unregister(me);
        }
    }
}

impl Object for HyprlandGlobalShortcutV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        match client.parse::<Self>(req, dispatcher)? {
            hyprland_global_shortcut_v1::Request::Destroy => {
                self.unregister(client, state);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        self.unregister(client, state);
    }
}
```

(`held` is only read by `unregister` in this phase; Phase 2 fills it.
`entries()` carries `#[cfg_attr(not(test), allow(dead_code))]` until Phase 3
uses it; this is the only `allow` in the plan and Phase 3 removes it.)

### 1c. New file `src/wayland_objects/hyprland_global_shortcuts_manager_v1.rs` (full content, with its tests)

```rust
//! `hyprland_global_shortcuts_manager_v1`: clients register shortcuts that a
//! `global-shortcut` binding in `[bindings]` triggers. A duplicate `(app_id, id)`
//! is not a protocol error: the new object is created but stays inert.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_global_shortcuts_manager_v1, Constants, HyprlandGlobalShortcutV1Id,
        HyprlandGlobalShortcutsManagerV1Id, NewId, WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        hyprland_global_shortcut_v1::HyprlandGlobalShortcutV1, wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct HyprlandGlobalShortcutsManagerV1Global;

impl HyprlandGlobalShortcutsManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandGlobalShortcutsManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            HyprlandGlobalShortcutsManagerV1::INTERFACE_NAME,
            HyprlandGlobalShortcutsManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(
            state,
            HyprlandGlobalShortcutsManagerV1 { id: HyprlandGlobalShortcutsManagerV1Id::from(id) },
        );
    }
}

/// Holds no state: shortcuts live in `State::global_shortcuts` and outlive the manager.
#[derive(Debug)]
pub struct HyprlandGlobalShortcutsManagerV1 {
    id: HyprlandGlobalShortcutsManagerV1Id,
}

impl Object for HyprlandGlobalShortcutsManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use hyprland_global_shortcuts_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            RegisterShortcut { shortcut, id, app_id, description, trigger_description } => {
                let shortcut = HyprlandGlobalShortcutV1Id::from(shortcut);
                let (resolved, _) =
                    client.insert_object(state, HyprlandGlobalShortcutV1::new(shortcut));
                // Client strings go through `{:?}`, so a newline cannot forge a log line.
                let pair = format!("{app_id}:{id}");
                match state.global_shortcuts.register(
                    app_id,
                    id,
                    resolved,
                    description.clone(),
                    trigger_description.clone(),
                ) {
                    Ok(()) => log::info!(
                        "global shortcut registered {pair:?} client={:?} description={description:?} trigger_description={trigger_description:?}",
                        client.client_id(),
                    ),
                    Err(owner) => log::warn!(
                        "global shortcut {pair:?} of client {:?} is already registered by client {:?}; the new one stays inert",
                        client.client_id(),
                        owner.client_id(),
                    ),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{Client, ClientAction, ClientId, ClientManagerAction, RawEvent, Resolved},
        globals::{Global, Globals},
        object::{Object, RequestResult},
        protocol_generated::{
            Constants, HyprlandGlobalShortcutV1Id, HyprlandGlobalShortcutsManagerV1Id, NewId,
            WaylandId,
        },
        runner::{Dispatcher, Model},
        state::{ObjectId, State},
        test_support::{raw_request_from_event, state_for_tests, test_client_and_dispatcher},
        wayland_objects::hyprland_global_shortcut_v1::HyprlandGlobalShortcutV1,
    };

    use super::{HyprlandGlobalShortcutsManagerV1, HyprlandGlobalShortcutsManagerV1Global};

    const MANAGER: u32 = 6;

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        manager: Resolved<HyprlandGlobalShortcutsManagerV1Id>,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (manager, _) = client.insert_object(
            &mut state,
            HyprlandGlobalShortcutsManagerV1 {
                id: HyprlandGlobalShortcutsManagerV1Id::from(MANAGER),
            },
        );
        Fixture { state, client, dispatcher, manager }
    }

    fn dispatch(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        object: ObjectId,
        event: RawEvent,
    ) -> RequestResult {
        let request = raw_request_from_event(event);
        let wire_id = request.object_id;
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        state
            .objects
            .grab(object)
            .on(client, state, request, &mut client_dispatcher)
    }

    fn register_request(shortcut: u32, app_id: &str, id: &str) -> RawEvent {
        let mut event = RawEvent::new(WaylandId::from(MANAGER), 0, 5);
        event.uint(shortcut);
        event.string(id);
        event.string(app_id);
        event.string("Record the screen");
        event.string("Super+Shift+R");
        event
    }

    fn register(fixture: &mut Fixture, shortcut: u32, app_id: &str, id: &str) -> RequestResult {
        let manager = fixture.manager.object_id();
        dispatch(
            &mut fixture.state,
            &mut fixture.client,
            &mut fixture.dispatcher,
            manager,
            register_request(shortcut, app_id, id),
        )
    }

    fn resolved(fixture: &Fixture, shortcut: u32) -> Resolved<HyprlandGlobalShortcutV1Id> {
        fixture
            .client
            .resolve(HyprlandGlobalShortcutV1Id::from(shortcut), &fixture.state)
            .unwrap()
    }

    fn destroy_shortcut(fixture: &mut Fixture, shortcut: u32) -> RequestResult {
        let object = resolved(fixture, shortcut).object_id();
        dispatch(
            &mut fixture.state,
            &mut fixture.client,
            &mut fixture.dispatcher,
            object,
            RawEvent::new(WaylandId::from(shortcut), 0, 0),
        )
    }

    fn closed(dispatcher: &Dispatcher, client: u64) -> bool {
        dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(client))
        })
    }

    fn has_shortcut(fixture: &Fixture, shortcut: u32) -> bool {
        fixture
            .client
            .contains_object(HyprlandGlobalShortcutV1Id::from(shortcut), &fixture.state)
    }

    fn owner(
        fixture: &Fixture,
        app_id: &str,
        id: &str,
    ) -> Option<Resolved<HyprlandGlobalShortcutV1Id>> {
        fixture.state.global_shortcuts.owner(app_id, id)
    }

    #[test]
    fn the_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(HyprlandGlobalShortcutsManagerV1::INTERFACE_NAME));
        assert_eq!(
            HyprlandGlobalShortcutsManagerV1Global.interface(),
            ("hyprland_global_shortcuts_manager_v1", 1)
        );

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        HyprlandGlobalShortcutsManagerV1Global.bind(
            &mut client,
            &mut state,
            NewId::from(6),
            1,
            &mut client_dispatcher,
        );
        assert!(client.contains_object(HyprlandGlobalShortcutsManagerV1Id::from(6), &state));
    }

    #[test]
    fn register_shortcut_creates_and_owns_the_pair() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        assert!(has_shortcut(&fixture, 7));
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 7)));
        assert_eq!(owner(&fixture, "record", "obs"), None);
        let entries: Vec<_> = fixture
            .state
            .global_shortcuts
            .entries()
            .map(|((app_id, id), registered)| {
                (
                    app_id.as_str(),
                    id.as_str(),
                    registered.description.as_str(),
                    registered.trigger_description.as_str(),
                )
            })
            .collect();
        assert_eq!(entries, vec![("obs", "record", "Record the screen", "Super+Shift+R")]);
        assert!(!closed(&fixture.dispatcher, 1));
    }

    #[test]
    fn a_duplicate_in_the_same_client_is_created_but_inert() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        register(&mut fixture, 8, "obs", "record").unwrap();
        assert!(!closed(&fixture.dispatcher, 1));
        assert!(has_shortcut(&fixture, 8));
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 7)));
        assert_eq!(fixture.state.global_shortcuts.entries().count(), 1);
    }

    #[test]
    fn a_duplicate_from_another_client_is_created_but_inert() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        let (mut other, _) = test_client_and_dispatcher(2);
        let (manager, _) = other.insert_object(
            &mut fixture.state,
            HyprlandGlobalShortcutsManagerV1 {
                id: HyprlandGlobalShortcutsManagerV1Id::from(MANAGER),
            },
        );
        dispatch(
            &mut fixture.state,
            &mut other,
            &mut fixture.dispatcher,
            manager.object_id(),
            register_request(7, "obs", "record"),
        )
        .unwrap();
        assert!(!closed(&fixture.dispatcher, 2));
        assert!(other.contains_object(HyprlandGlobalShortcutV1Id::from(7), &fixture.state));
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 7)));
        assert_eq!(owner(&fixture, "obs", "record").unwrap().client_id(), ClientId::from_raw(1));
    }

    #[test]
    fn the_owner_going_away_does_not_promote_the_duplicate() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        register(&mut fixture, 8, "obs", "record").unwrap();
        destroy_shortcut(&mut fixture, 7).unwrap();
        assert!(has_shortcut(&fixture, 8));
        assert_eq!(owner(&fixture, "obs", "record"), None);
        register(&mut fixture, 9, "obs", "record").unwrap();
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 9)));
    }

    #[test]
    fn destroying_an_inert_duplicate_keeps_the_owner() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        register(&mut fixture, 8, "obs", "record").unwrap();
        destroy_shortcut(&mut fixture, 8).unwrap();
        assert!(!has_shortcut(&fixture, 8));
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 7)));
    }

    #[test]
    fn the_pair_is_the_key_not_each_half() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        register(&mut fixture, 8, "obs", "pause").unwrap();
        register(&mut fixture, 9, "", "record").unwrap();
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 7)));
        assert_eq!(owner(&fixture, "obs", "pause"), Some(resolved(&fixture, 8)));
        assert_eq!(owner(&fixture, "", "record"), Some(resolved(&fixture, 9)));
    }

    #[test]
    fn destroying_a_shortcut_frees_its_pair() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        destroy_shortcut(&mut fixture, 7).unwrap();
        assert!(!has_shortcut(&fixture, 7));
        assert_eq!(owner(&fixture, "obs", "record"), None);
        register(&mut fixture, 8, "obs", "record").unwrap();
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 8)));
    }

    #[test]
    fn destroying_the_manager_keeps_the_shortcuts() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        let manager = fixture.manager.object_id();
        dispatch(
            &mut fixture.state,
            &mut fixture.client,
            &mut fixture.dispatcher,
            manager,
            RawEvent::new(WaylandId::from(MANAGER), 1, 0),
        )
        .unwrap();
        assert!(!fixture
            .client
            .contains_object(HyprlandGlobalShortcutsManagerV1Id::from(MANAGER), &fixture.state));
        assert!(has_shortcut(&fixture, 7));
        assert_eq!(owner(&fixture, "obs", "record"), Some(resolved(&fixture, 7)));
        assert!(!closed(&fixture.dispatcher, 1));
    }

    #[test]
    fn client_disconnect_unregisters_its_shortcuts() {
        let mut fixture = new_fixture();
        register(&mut fixture, 7, "obs", "record").unwrap();
        let object = resolved(&fixture, 7).object_id();
        {
            let mut shortcut = fixture
                .state
                .objects
                .try_grab_object::<HyprlandGlobalShortcutV1>(object)
                .unwrap();
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            shortcut.on_client_disconnect(
                &mut fixture.client,
                &mut fixture.state,
                &mut client_dispatcher,
            );
        }
        assert_eq!(owner(&fixture, "obs", "record"), None);

        fixture
            .client
            .process(&mut fixture.state, ClientAction::Close, &mut fixture.dispatcher)
            .unwrap();
        assert!(!has_shortcut(&fixture, 7));
    }
}
```

### 1d. `src/state.rs`
1. In `pub struct State`, directly after the line
   `    pub ctm_control_owner: Option<Resolved<HyprlandCtmControlManagerV1Id>>,`
   (`:1216`) insert:
   ```rust
       /// `hyprland_global_shortcut_v1` registrations and the keys that pressed one.
       pub global_shortcuts:
           crate::wayland_objects::hyprland_global_shortcut_v1::GlobalShortcutRegistry,
   ```
2. In `State::new`, directly after the line `            ctm_control_owner: None,`
   (`:1390`, the only occurrence) insert:
   ```rust
               global_shortcuts: Default::default(),
   ```

### 1e. `src/globals.rs`
1. In the `use crate::{ … wayland_objects::{ … } }` list, directly after
   `        ext_workspace_manager_v1::ExtWorkspaceManagerV1Global,` insert
   (if `FOCUS_GRAB_PLAN.md` or `LOCK_NOTIFY_PLAN.md` already inserted
   `hyprland_…` lines there, put this line among them in alphabetical order:
   after `hyprland_focus_grab_…`, before `hyprland_lock_…`):
   ```rust
           hyprland_global_shortcuts_manager_v1::HyprlandGlobalShortcutsManagerV1Global,
   ```
2. In `Globals::initialize`, directly above the line
   `            // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md`
   insert (below any `…Global::new,` lines the two earlier track B plans put there):
   ```rust
               HyprlandGlobalShortcutsManagerV1Global::new,
   ```

### 1f. `src/security_context.rs`
In the test `hidden_globals_from_the_decision_table_are_hidden`, directly after
the line `            "hyprland_ctm_control_manager_v1",` insert:
```rust
            "hyprland_global_shortcuts_manager_v1",
```
(Do not add anything to `SANDBOX_ALLOWED_INTERFACES`. This assertion is a
regression guard: it passes before and after, and fails only if someone later
adds the manager to the allow list.)

### Tests (Phase 1)
All in `hyprland_global_shortcuts_manager_v1.rs` (1c), `#[cfg(test)] mod tests`:
1. `the_global_is_advertised_at_version_one`: `Globals::initialize` lists the
   interface at version 1; `bind` creates the manager. Fails without 1e.
2. `register_shortcut_creates_and_owns_the_pair`: object 7 exists and owns
   `obs:record`; the swapped pair has no owner; `entries()` holds the two
   descriptions.
3. `a_duplicate_in_the_same_client_is_created_but_inert`: object 8 exists,
   client not closed, 7 still owns the pair, one entry. Fails if the second
   registration replaces the owner.
4. `a_duplicate_from_another_client_is_created_but_inert`: client 2 is not
   closed and has its object 7; client 1's object 7 still owns the pair.
5. `the_owner_going_away_does_not_promote_the_duplicate`: destroy owner 7 →
   pair has no owner although 8 lives; registering 9 makes 9 the owner.
6. `destroying_an_inert_duplicate_keeps_the_owner`.
7. `the_pair_is_the_key_not_each_half`: `obs:record`, `obs:pause`, `:record`
   each have their own owner.
8. `destroying_a_shortcut_frees_its_pair`: fails without `unregister` in `Destroy`.
9. `destroying_the_manager_keeps_the_shortcuts`.
10. `client_disconnect_unregisters_its_shortcuts`: fails without
    `on_client_disconnect`.

**Done when:** `cargo fmt -- --check` passes; `cargo build` has no warnings;
`cargo test` shows only the known failures (`R3_EXECUTOR_RULES.md`);
`cargo test hyprland_global_shortcuts_manager_v1` runs 10 tests, all passing;
`rg -n 'hyprland_global_shortcut' src/wayland_objects/mod.rs` shows the two
`pub mod` lines and no `fake_obj!` line;
`rg -n 'HyprlandGlobalShortcutsManagerV1Global::new' src/globals.rs` shows one line;
`rg -n 'AlreadyTaken|protocol_violation' src/wayland_objects/hyprland_global_shortcut*` shows nothing;
`git status --short | grep -v '^??'` lists exactly `src/globals.rs`,
`src/security_context.rs`, `src/state.rs`, `src/wayland_objects/mod.rs` (the
two new files show as `??` until staged).

**Commit** (stage exactly these files by name:
`src/wayland_objects/hyprland_global_shortcut_v1.rs`,
`src/wayland_objects/hyprland_global_shortcuts_manager_v1.rs`,
`src/wayland_objects/mod.rs`, `src/globals.rs`, `src/state.rs`,
`src/security_context.rs`; message exactly):
```
Advertise hyprland-global-shortcuts and register shortcuts

Add the hyprland_global_shortcuts_manager_v1 global and its shortcut
objects. The first registration of an app_id and id pair owns it; a
duplicate is created but stays inert, with a warning naming both clients,
since Hyprland never raises already_taken in practice. Destroying the owner
or disconnecting frees the pair. The manager is hidden from sandboxed
clients. No binding triggers a shortcut yet.
```

---

## Phase 2: the `global-shortcut` binding, pressed and released

**Goal:** `{ action = "global-shortcut", shortcut = "app_id:id" }` parses (in
`[bindings]` and `[gestures]`); its key press sends `pressed` to the owner, the
release of that key on that seat sends `released`.

### 2a. Replace `src/wayland_objects/hyprland_global_shortcut_v1.rs` entirely with

```rust
//! `hyprland_global_shortcut_v1` and the compositor-wide registry of shortcuts.

use std::collections::BTreeMap;

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{hyprland_global_shortcut_v1, HyprlandGlobalShortcutV1Id, WaylandId},
    runner::Dispatcher,
    seat::InputTime,
    seats::SeatId,
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

/// The shortcut that owns one `(app_id, id)` pair, with the texts it registered.
#[derive(Debug)]
pub(crate) struct RegisteredShortcut {
    pub(crate) shortcut: Resolved<HyprlandGlobalShortcutV1Id>,
    pub(crate) description: String,
    pub(crate) trigger_description: String,
}

/// The owner of every `(app_id, id)` pair, across all clients, and the
/// shortcuts whose `pressed` was sent for a key that is still down. A shortcut
/// registered for a pair that already has an owner is not in this registry:
/// it is inert and never receives an event.
#[derive(Debug, Default)]
pub struct GlobalShortcutRegistry {
    registered: BTreeMap<(String, String), RegisteredShortcut>,
    /// `(seat, key)` whose press sent `pressed`. The release of that key on that
    /// seat sends `released` to the same object.
    held: BTreeMap<(SeatId, u32), Resolved<HyprlandGlobalShortcutV1Id>>,
}

impl GlobalShortcutRegistry {
    /// The shortcut that owns `(app_id, id)`, if any.
    pub(crate) fn owner(
        &self,
        app_id: &str,
        id: &str,
    ) -> Option<Resolved<HyprlandGlobalShortcutV1Id>> {
        self.registered
            .get(&(app_id.to_owned(), id.to_owned()))
            .map(|registered| registered.shortcut)
    }

    /// Make `shortcut` the owner of `(app_id, id)`. When the pair already has an
    /// owner, nothing changes and the owner is returned as the error.
    pub(crate) fn register(
        &mut self,
        app_id: String,
        id: String,
        shortcut: Resolved<HyprlandGlobalShortcutV1Id>,
        description: String,
        trigger_description: String,
    ) -> Result<(), Resolved<HyprlandGlobalShortcutV1Id>> {
        if let Some(owner) = self.owner(&app_id, &id) {
            return Err(owner);
        }
        self.registered.insert(
            (app_id, id),
            RegisteredShortcut { shortcut, description, trigger_description },
        );
        Ok(())
    }

    /// Forget `shortcut`: the pair it owns (an inert duplicate does not take
    /// it over) and every held key that pressed it.
    pub(crate) fn unregister(&mut self, shortcut: Resolved<HyprlandGlobalShortcutV1Id>) {
        self.registered
            .retain(|_, registered| registered.shortcut != shortcut);
        self.held.retain(|_, held| *held != shortcut);
    }

    /// Every owned pair as `((app_id, id), owner)`, sorted by app_id then id.
    // Phase 3 (IPC) uses it in production; remove this attribute in Phase 3.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&(String, String), &RegisteredShortcut)> {
        self.registered.iter()
    }
}

/// `(tv_sec_hi, tv_sec_lo, tv_nsec)` of `time`. tema's input times are on
/// CLOCK_MONOTONIC, the clock Hyprland uses (`Time::steadyNow`).
pub(crate) fn timestamp(time: InputTime) -> (u32, u32, u32) {
    let usec = time.usec();
    let sec = usec / 1_000_000;
    ((sec >> 32) as u32, sec as u32, ((usec % 1_000_000) * 1000) as u32)
}

/// A `global-shortcut` binding ran for the press of `key` on `seat`.
///
/// A press of a key that is still held (a stale entry after a keyboard was
/// unplugged, or two keyboards of one seat) first sends `released` for the old
/// press, so `pressed` and `released` always alternate.
pub(crate) fn press_key(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    key: u32,
    app_id: &str,
    id: &str,
    time: InputTime,
) {
    let Some(shortcut) = state.global_shortcuts.owner(app_id, id) else {
        log::debug!("global shortcut {app_id}:{id} is not registered; binding ignored");
        return;
    };
    if let Some(previous) = state.global_shortcuts.held.insert((seat, key), shortcut) {
        log::debug!("global shortcut {app_id}:{id} key {key} pressed again while held");
        send(dispatcher, previous, false, time);
    }
    send(dispatcher, shortcut, true, time);
}

/// `key` went up on `seat`. Sends `released` when its press sent `pressed`.
pub(crate) fn release_key(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    key: u32,
    time: InputTime,
) {
    if let Some(shortcut) = state.global_shortcuts.held.remove(&(seat, key)) {
        send(dispatcher, shortcut, false, time);
    }
}

/// A `global-shortcut` action with no key to wait for (a gesture binding):
/// `pressed` then `released` at once, as Hyprland does for a bind without a key.
pub(crate) fn tap(state: &mut State, dispatcher: &mut Dispatcher, app_id: &str, id: &str) {
    let Some(shortcut) = state.global_shortcuts.owner(app_id, id) else {
        log::debug!("global shortcut {app_id}:{id} is not registered; binding ignored");
        return;
    };
    let now = InputTime::now();
    send(dispatcher, shortcut, true, now);
    send(dispatcher, shortcut, false, now);
}

fn send(
    dispatcher: &mut Dispatcher,
    shortcut: Resolved<HyprlandGlobalShortcutV1Id>,
    pressed: bool,
    time: InputTime,
) {
    log::debug!("global shortcut {shortcut:?} pressed={pressed}");
    dispatcher.dispatch_to(
        shortcut.client_id(),
        ClientAction::GlobalShortcut { shortcut, pressed, time },
    );
}

/// One shortcut object. It owns its pair in [`GlobalShortcutRegistry`], or it
/// is an inert duplicate.
#[derive(Debug)]
pub struct HyprlandGlobalShortcutV1 {
    id: HyprlandGlobalShortcutV1Id,
}

impl HyprlandGlobalShortcutV1 {
    pub(crate) fn new(id: HyprlandGlobalShortcutV1Id) -> Self {
        Self { id }
    }

    pub(crate) fn send_trigger(
        &self,
        pressed: bool,
        time: InputTime,
        dispatcher: &mut ClientDispatcher,
    ) {
        let (tv_sec_hi, tv_sec_lo, tv_nsec) = timestamp(time);
        let event = if pressed {
            hyprland_global_shortcut_v1::Event::Pressed { tv_sec_hi, tv_sec_lo, tv_nsec }
        } else {
            hyprland_global_shortcut_v1::Event::Released { tv_sec_hi, tv_sec_lo, tv_nsec }
        };
        self.send_event(event, dispatcher);
    }

    fn unregister(&self, client: &Client, state: &mut State) {
        if let Some(me) = client.resolve(self.id, state) {
            state.global_shortcuts.unregister(me);
        }
    }
}

impl Object for HyprlandGlobalShortcutV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        match client.parse::<Self>(req, dispatcher)? {
            hyprland_global_shortcut_v1::Request::Destroy => {
                self.unregister(client, state);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        self.unregister(client, state);
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{Client, ClientAction, ClientId, Resolved},
        config::{CompositorAction, RuntimeConfig},
        input::SurfaceFocus,
        io_uring::model::IoUringAction,
        protocol_generated::{
            HyprlandGlobalShortcutV1Id, WlSurfaceId, ZwpKeyboardShortcutsInhibitorV1Id,
        },
        runner::{Dispatcher, Model},
        seat::{
            gate_for_session_lock, handle_keyboard_key, quiesce_for_session_pause, InputTime,
            SeatClientEvent,
        },
        seats::{create_seat, remove_seat, SeatId, SeatOrigin},
        state::State,
        test_support::{insert_window, state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            wl_surface::WlSurface,
            zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
        },
    };

    use super::{timestamp, HyprlandGlobalShortcutV1};

    const SUPER: u32 = 125;
    const KEY_R: u32 = 19;

    /// Client 7 with shortcut 20 registered as `obs:record`, and
    /// `Super+R` bound to it.
    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        shortcut: Resolved<HyprlandGlobalShortcutV1Id>,
    }

    fn bound_state() -> State {
        let mut state = state_for_tests();
        state.config = RuntimeConfig::parse_for_test(
            r#"
            [bindings]
            "Super+R" = { action = "global-shortcut", shortcut = "obs:record" }
            "#,
            &state.xkb,
        )
        .unwrap();
        state
    }

    fn new_fixture() -> Fixture {
        let mut state = bound_state();
        let (mut client, dispatcher) = test_client_and_dispatcher(7);
        let (shortcut, _) = client.insert_object(
            &mut state,
            HyprlandGlobalShortcutV1::new(HyprlandGlobalShortcutV1Id::from(20)),
        );
        state
            .global_shortcuts
            .register("obs".to_owned(), "record".to_owned(), shortcut, String::new(), String::new())
            .unwrap();
        Fixture { state, client, dispatcher, shortcut }
    }

    fn key(fixture: &mut Fixture, seat: SeatId, key: u32, pressed: bool, time: u32) {
        handle_keyboard_key(
            &mut fixture.state,
            &mut fixture.dispatcher,
            seat,
            key,
            u32::from(pressed),
            time,
        );
    }

    /// Super down at 10, R down at 20.
    fn press_chord(fixture: &mut Fixture, seat: SeatId) {
        key(fixture, seat, SUPER, true, 10);
        key(fixture, seat, KEY_R, true, 20);
    }

    /// `(pressed, usec)` of every queued `GlobalShortcut` action for client 7, in order.
    fn triggers(dispatcher: &Dispatcher) -> Vec<(bool, u64)> {
        let mut triggers = Vec::new();
        dispatcher.test_matching_actions_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| {
                if let ClientAction::GlobalShortcut { pressed, time, .. } = action {
                    triggers.push((*pressed, time.usec()));
                }
            },
        );
        triggers
    }

    fn client_saw_key(dispatcher: &Dispatcher, key: u32) -> bool {
        dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent {
                        seat: _,
                        event: SeatClientEvent::KeyboardKey { key: event_key, .. },
                    } if *event_key == key
                )
            },
        )
    }

    /// Focused window surface 10 of client 7 (no inhibitor).
    fn focus_window(fixture: &mut Fixture) -> Resolved<WlSurfaceId> {
        let (surface, _) = fixture.client.insert_object(
            &mut fixture.state,
            WlSurface::new(WlSurfaceId::from(10), fixture.client.client_id(), 6),
        );
        insert_window(&mut fixture.state, surface);
        fixture.state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(surface));
        surface
    }

    #[test]
    fn the_timestamp_splits_monotonic_microseconds() {
        let usec = ((1u64 << 32) + 7) * 1_000_000 + 1;
        assert_eq!(timestamp(InputTime::from_usec(usec)), (1, 7, 1000));
        assert_eq!(timestamp(InputTime::from_msec(20)), (0, 0, 20_000_000));
    }

    #[test]
    fn the_bound_key_sends_pressed_then_released_with_event_times() {
        let mut fixture = new_fixture();
        focus_window(&mut fixture);
        press_chord(&mut fixture, SeatId::SEAT0);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000)]);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000), (false, 30_000)]);
        assert!(!client_saw_key(&fixture.dispatcher, KEY_R));
    }

    #[test]
    fn releasing_the_modifier_first_does_not_release_the_shortcut() {
        let mut fixture = new_fixture();
        press_chord(&mut fixture, SeatId::SEAT0);
        key(&mut fixture, SeatId::SEAT0, SUPER, false, 25);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000)]);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000), (false, 30_000)]);
    }

    #[test]
    fn an_unregistered_shortcut_sends_nothing_and_still_takes_the_key() {
        let mut fixture = new_fixture();
        focus_window(&mut fixture);
        fixture.state.global_shortcuts.unregister(fixture.shortcut);
        press_chord(&mut fixture, SeatId::SEAT0);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert!(triggers(&fixture.dispatcher).is_empty());
        assert!(!client_saw_key(&fixture.dispatcher, KEY_R));
    }

    #[test]
    fn destroying_the_shortcut_while_held_sends_no_release() {
        let mut fixture = new_fixture();
        press_chord(&mut fixture, SeatId::SEAT0);
        fixture.state.global_shortcuts.unregister(fixture.shortcut);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000)]);
    }

    #[test]
    fn registering_while_the_key_is_held_sends_no_release() {
        let mut fixture = new_fixture();
        fixture.state.global_shortcuts.unregister(fixture.shortcut);
        press_chord(&mut fixture, SeatId::SEAT0);
        fixture
            .state
            .global_shortcuts
            .register(
                "obs".to_owned(),
                "record".to_owned(),
                fixture.shortcut,
                String::new(),
                String::new(),
            )
            .unwrap();
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert!(triggers(&fixture.dispatcher).is_empty());
    }

    #[test]
    fn only_the_same_seat_releases_the_shortcut() {
        let mut fixture = new_fixture();
        let seat1 =
            create_seat(&mut fixture.state, &mut fixture.dispatcher, "seat1", SeatOrigin::Ipc)
                .unwrap();
        press_chord(&mut fixture, SeatId::SEAT0);
        key(&mut fixture, seat1, KEY_R, true, 21);
        key(&mut fixture, seat1, KEY_R, false, 22);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000)]);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000), (false, 30_000)]);
    }

    #[test]
    fn removing_the_seat_releases_its_held_shortcut() {
        let mut fixture = new_fixture();
        let seat1 =
            create_seat(&mut fixture.state, &mut fixture.dispatcher, "seat1", SeatOrigin::Ipc)
                .unwrap();
        press_chord(&mut fixture, seat1);
        assert!(remove_seat(&mut fixture.state, &mut fixture.dispatcher, seat1));
        let triggers = triggers(&fixture.dispatcher);
        assert_eq!(triggers.len(), 2);
        assert_eq!(triggers[0], (true, 20_000));
        assert!(!triggers[1].0);
    }

    #[test]
    fn locking_the_session_releases_a_held_shortcut() {
        let mut fixture = new_fixture();
        press_chord(&mut fixture, SeatId::SEAT0);
        gate_for_session_lock(&mut fixture.state, &mut fixture.dispatcher);
        let after_lock = triggers(&fixture.dispatcher);
        assert_eq!(after_lock.len(), 2);
        assert_eq!(after_lock[0], (true, 20_000));
        assert!(!after_lock[1].0);
        fixture.state.session_lock.mark_locked_for_tests();
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(triggers(&fixture.dispatcher), after_lock);
    }

    #[test]
    fn a_second_press_while_held_releases_then_presses() {
        let mut fixture = new_fixture();
        press_chord(&mut fixture, SeatId::SEAT0);
        key(&mut fixture, SeatId::SEAT0, KEY_R, true, 25);
        assert_eq!(
            triggers(&fixture.dispatcher),
            vec![(true, 20_000), (false, 25_000), (true, 25_000)]
        );
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(
            triggers(&fixture.dispatcher),
            vec![(true, 20_000), (false, 25_000), (true, 25_000), (false, 30_000)]
        );
    }

    #[test]
    fn an_inert_duplicate_never_receives_events() {
        let mut fixture = new_fixture();
        let (mut other, _) = test_client_and_dispatcher(8);
        let (duplicate, _) = other.insert_object(
            &mut fixture.state,
            HyprlandGlobalShortcutV1::new(HyprlandGlobalShortcutV1Id::from(21)),
        );
        assert_eq!(
            fixture.state.global_shortcuts.register(
                "obs".to_owned(),
                "record".to_owned(),
                duplicate,
                String::new(),
                String::new(),
            ),
            Err(fixture.shortcut)
        );
        let to_duplicate = |dispatcher: &Dispatcher| {
            dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
                ClientId::from_raw(8),
                |action| matches!(action, ClientAction::GlobalShortcut { .. }),
            )
        };
        press_chord(&mut fixture, SeatId::SEAT0);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000), (false, 30_000)]);
        assert!(!to_duplicate(&fixture.dispatcher));

        fixture.state.global_shortcuts.unregister(fixture.shortcut);
        key(&mut fixture, SeatId::SEAT0, KEY_R, true, 40);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 50);
        assert!(!to_duplicate(&fixture.dispatcher));
        assert_eq!(fixture.state.global_shortcuts.owner("obs", "record"), None);
    }

    #[test]
    fn the_binding_does_not_fire_while_locked() {
        let mut fixture = new_fixture();
        fixture.state.session_lock.mark_locked_for_tests();
        press_chord(&mut fixture, SeatId::SEAT0);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert!(triggers(&fixture.dispatcher).is_empty());
    }

    #[test]
    fn a_session_pause_releases_a_held_shortcut() {
        let mut fixture = new_fixture();
        press_chord(&mut fixture, SeatId::SEAT0);
        quiesce_for_session_pause(&mut fixture.state, &mut fixture.dispatcher);
        let triggers = triggers(&fixture.dispatcher);
        assert_eq!(triggers.len(), 2);
        assert!(!triggers[1].0);
    }

    #[test]
    fn a_config_reload_while_held_still_releases() {
        let mut fixture = new_fixture();
        press_chord(&mut fixture, SeatId::SEAT0);
        fixture.state.config =
            RuntimeConfig::parse_for_test("[bindings]\n", &fixture.state.xkb).unwrap();
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert_eq!(triggers(&fixture.dispatcher), vec![(true, 20_000), (false, 30_000)]);
    }

    #[test]
    fn an_active_shortcuts_inhibitor_passes_the_key_to_the_client() {
        let mut fixture = new_fixture();
        let surface = focus_window(&mut fixture);
        let (inhibitor, _) = fixture.client.insert_object(
            &mut fixture.state,
            ZwpKeyboardShortcutsInhibitorV1::new(
                ZwpKeyboardShortcutsInhibitorV1Id::from(11),
                surface,
                true,
            ),
        );
        surface
            .ref_mut(&mut fixture.state)
            .set_shortcuts_inhibitor(SeatId::SEAT0, inhibitor);
        press_chord(&mut fixture, SeatId::SEAT0);
        key(&mut fixture, SeatId::SEAT0, KEY_R, false, 30);
        assert!(triggers(&fixture.dispatcher).is_empty());
        assert!(client_saw_key(&fixture.dispatcher, KEY_R));
    }

    #[test]
    fn an_action_without_a_key_presses_and_releases_at_once() {
        let mut fixture = new_fixture();
        crate::config::execute_action(
            &mut fixture.state,
            &mut fixture.dispatcher,
            SeatId::SEAT0,
            CompositorAction::GlobalShortcut { app_id: "obs".to_owned(), id: "record".to_owned() },
        );
        let triggers = triggers(&fixture.dispatcher);
        assert_eq!(triggers.len(), 2);
        assert!(triggers[0].0);
        assert!(!triggers[1].0);
        assert_eq!(triggers[0].1, triggers[1].1);
    }

    /// `(object, opcode, args)` of every queued wire message.
    fn sent(dispatcher: &Dispatcher) -> Vec<(u32, u32, Vec<u32>)> {
        let mut sent = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            let words: Vec<u32> = buffer
                .chunks_exact(4)
                .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                .collect();
            if words.len() >= 2 {
                sent.push((words[0], words[1] & 0xffff, words[2..].to_vec()));
            }
        });
        sent
    }

    #[test]
    fn the_client_action_sends_pressed_and_released_on_the_wire() {
        let mut fixture = new_fixture();
        let usec = ((1u64 << 32) + 7) * 1_000_000 + 1;
        for pressed in [true, false] {
            fixture
                .client
                .process(
                    &mut fixture.state,
                    ClientAction::GlobalShortcut {
                        shortcut: fixture.shortcut,
                        pressed,
                        time: InputTime::from_usec(usec),
                    },
                    &mut fixture.dispatcher,
                )
                .unwrap();
        }
        assert_eq!(
            sent(&fixture.dispatcher),
            vec![(20, 0, vec![1, 7, 1000]), (20, 1, vec![1, 7, 1000])]
        );
    }

    #[test]
    fn the_client_action_for_a_destroyed_shortcut_sends_nothing() {
        let mut fixture = new_fixture();
        let object = fixture.shortcut.object_id();
        let _ = fixture.state.remove_object(object);
        fixture
            .client
            .process(
                &mut fixture.state,
                ClientAction::GlobalShortcut {
                    shortcut: fixture.shortcut,
                    pressed: true,
                    time: InputTime::from_msec(1),
                },
                &mut fixture.dispatcher,
            )
            .unwrap();
        assert!(sent(&fixture.dispatcher).is_empty());
    }
}
```

What changed from Phase 1: imports (`ClientAction`, `EventWriter`,
`runner::Dispatcher`, `seat::InputTime`), new free functions `timestamp`,
`press_key`, `release_key`, `tap`, `send`, new method `send_trigger`, and the
test module. The `allow` on `entries()` stays until Phase 3.

### 2b. Edits to `src/config.rs`, `src/clients.rs`, `src/seat.rs`, in this order

Each "replace" anchor occurs exactly once in its file (line hints:
`CompositorAction` `src/config.rs:562`, `ActionFile` `:596`, `execute_action`
`:1906`, `compositor_action_from_file` `:2014`, `toggle_shortcuts_inhibit_parses`
`:4708`; `ClientAction::ShortcutsInhibitorState` `src/clients.rs:1164` and its
`process` arm `:4444`; `handle_keyboard_key_at` `src/seat.rs:2297`).

**2b.1** `src/config.rs`: replace
```rust
    /// One-based destination workspace on the active output's group.
    MoveToWorkspace {
        index: u32,
    },
}
```
with
```rust
    /// One-based destination workspace on the active output's group.
    MoveToWorkspace {
        index: u32,
    },
    /// `hyprland_global_shortcut_v1` registered as `app_id:id`: `pressed` on the
    /// key press, `released` when that key goes up.
    GlobalShortcut {
        app_id: String,
        id: String,
    },
}
```

**2b.2** `src/config.rs`: replace
```rust
    #[serde(default)]
    index: Option<u32>,
}
```
with
```rust
    #[serde(default)]
    index: Option<u32>,
    /// `"app_id:id"` of `action = "global-shortcut"`.
    #[serde(default)]
    shortcut: Option<String>,
}
```

**2b.3** `src/config.rs`: replace
```rust
    let ActionFile { action, command, index } = file;
    match action.as_str() {
```
with
```rust
    let ActionFile { action, command, index, mut shortcut } = file;
    let parsed = match action.as_str() {
```

**2b.4** `src/config.rs`: replace
```rust
        "move-to-workspace" => indexed_action(description, &action, command, index, |index| {
            CompositorAction::MoveToWorkspace { index }
        }),
        other => bail!("binding `{description}` has unknown action `{other}`"),
    }
}
```
with
```rust
        "move-to-workspace" => indexed_action(description, &action, command, index, |index| {
            CompositorAction::MoveToWorkspace { index }
        }),
        "global-shortcut" => {
            global_shortcut_action(description, &action, command, index, shortcut.take())
        }
        other => bail!("binding `{description}` has unknown action `{other}`"),
    }?;
    if shortcut.is_some() {
        bail!("binding `{description}` action `{action}` does not take `shortcut`");
    }
    Ok(parsed)
}

/// `{ action = "global-shortcut", shortcut = "app_id:id" }`. Split at the first `:`,
/// like Hyprland's `global, app_id:id`: the app_id has no `:` and may be empty.
fn global_shortcut_action(
    description: &str,
    action: &str,
    command: Option<String>,
    index: Option<u32>,
    shortcut: Option<String>,
) -> anyhow::Result<CompositorAction> {
    reject_command(description, action, command)?;
    reject_index(description, action, index)?;
    let Some(shortcut) = shortcut else {
        bail!("binding `{description}` action `{action}` requires `shortcut = \"app_id:id\"`");
    };
    let Some((app_id, id)) = shortcut.split_once(':') else {
        bail!("binding `{description}` shortcut `{shortcut}` is not \"app_id:id\"");
    };
    if id.is_empty() {
        bail!("binding `{description}` shortcut `{shortcut}` has an empty id");
    }
    Ok(CompositorAction::GlobalShortcut { app_id: app_id.to_owned(), id: id.to_owned() })
}
```

**2b.5** `src/config.rs`: replace
```rust
        CompositorAction::MoveToWorkspace { index } => {
            move_focused_window_to_workspace(state, dispatcher, seat, index);
        }
```
with
```rust
        CompositorAction::MoveToWorkspace { index } => {
            move_focused_window_to_workspace(state, dispatcher, seat, index);
        }
        CompositorAction::GlobalShortcut { app_id, id } => {
            crate::wayland_objects::hyprland_global_shortcut_v1::tap(
                state, dispatcher, &app_id, &id,
            );
        }
```

**2b.6** `src/config.rs`: replace
```rust
    #[test]
    fn toggle_shortcuts_inhibit_parses() {
```
with
```rust
    #[test]
    fn global_shortcut_parses_app_id_and_id() {
        let xkb = Xkb::new();
        let parse = |value: &str| {
            RuntimeConfig::parse_for_test(
                &format!("[bindings]\n\"Super+R\" = {{ action = \"global-shortcut\", {value} }}\n"),
                &xkb,
            )
            .map(|config| config.bindings[0].action.clone())
            .map_err(|error| format!("{error:#}"))
        };
        let shortcut = |app_id: &str, id: &str| {
            Ok(CompositorAction::GlobalShortcut { app_id: app_id.to_owned(), id: id.to_owned() })
        };
        assert_eq!(parse(r#"shortcut = "obs:record""#), shortcut("obs", "record"));
        assert_eq!(parse(r#"shortcut = ":record""#), shortcut("", "record"));
        assert_eq!(parse(r#"shortcut = "a:b:c""#), shortcut("a", "b:c"));
        for (value, message) in [
            ("shortcut = \"record\"", "is not \"app_id:id\""),
            ("shortcut = \"obs:\"", "has an empty id"),
            ("shortcut = \"obs:record\", command = \"x\"", "does not take `command`"),
            ("shortcut = \"obs:record\", index = 1", "does not take `index`"),
        ] {
            let error = parse(value).unwrap_err();
            assert!(error.contains(message), "{value}: {error}");
        }
        let missing = RuntimeConfig::parse_for_test(
            r#"
            [bindings]
            "Super+R" = { action = "global-shortcut" }
            "#,
            &xkb,
        )
        .unwrap_err();
        assert!(
            format!("{missing:#}").contains("requires `shortcut = \"app_id:id\"`"),
            "{missing:#}"
        );
        let gestures = RuntimeConfig::parse_for_test(
            r#"
            [gestures]
            "swipe:3:left" = { action = "global-shortcut", shortcut = "obs:record" }
            "#,
            &xkb,
        )
        .unwrap();
        assert_eq!(
            gestures.binding_for_swipe(3, SwipeDirection::Left),
            shortcut("obs", "record").ok()
        );
        let error = RuntimeConfig::parse_for_test(
            r#"
            [bindings]
            "Super+X" = { action = "quit", shortcut = "obs:record" }
            "#,
            &xkb,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("action `quit` does not take `shortcut`"),
            "{error:#}"
        );
    }

    #[test]
    fn toggle_shortcuts_inhibit_parses() {
```

**2b.7** `src/clients.rs`: replace
```rust
    ShortcutsInhibitorState {
        inhibitor: Resolved<crate::protocol_generated::ZwpKeyboardShortcutsInhibitorV1Id>,
        active: bool,
    },
```
with
```rust
    ShortcutsInhibitorState {
        inhibitor: Resolved<crate::protocol_generated::ZwpKeyboardShortcutsInhibitorV1Id>,
        active: bool,
    },
    /// `hyprland_global_shortcut_v1.pressed` / `.released` from a `global-shortcut` binding.
    GlobalShortcut {
        shortcut: Resolved<crate::protocol_generated::HyprlandGlobalShortcutV1Id>,
        pressed: bool,
        time: crate::seat::InputTime,
    },
```

**2b.8** `src/clients.rs`: replace
```rust
            ShortcutsInhibitorState { inhibitor, active } => {
                if let Some(inhibitor) = inhibitor.try_ref(state) {
                    inhibitor.send_state(active, &mut dispatcher);
                }
            }
```
with
```rust
            ShortcutsInhibitorState { inhibitor, active } => {
                if let Some(inhibitor) = inhibitor.try_ref(state) {
                    inhibitor.send_state(active, &mut dispatcher);
                }
            }
            GlobalShortcut { shortcut, pressed, time } => {
                if let Some(shortcut) = shortcut.try_ref(state) {
                    shortcut.send_trigger(pressed, time, &mut dispatcher);
                }
            }
```

**2b.9** `src/seat.rs`: replace
```rust
    if key_state == 0 && state.seats[seat].take_intercepted_keyboard_key(key) {
        log::debug!("seat swallowed intercepted key release key={} time={}", key, time);
        return;
    }
```
with
```rust
    if key_state == 0 {
        crate::wayland_objects::hyprland_global_shortcut_v1::release_key(
            state, dispatcher, seat, key, input_time,
        );
    }

    if key_state == 0 && state.seats[seat].take_intercepted_keyboard_key(key) {
        log::debug!("seat swallowed intercepted key release key={} time={}", key, time);
        return;
    }
```

**2b.10** `src/seat.rs`: replace
```rust
                log::info!("seat executing compositor binding key={} action={:?}", key, action);
                state.seats[seat].intercept_keyboard_key(key);
                config::execute_action(state, dispatcher, seat, action);
                return;
```
with
```rust
                log::info!("seat executing compositor binding key={} action={:?}", key, action);
                state.seats[seat].intercept_keyboard_key(key);
                if let config::CompositorAction::GlobalShortcut { app_id, id } = &action {
                    crate::wayland_objects::hyprland_global_shortcut_v1::press_key(
                        state, dispatcher, seat, key, app_id, id, input_time,
                    );
                } else {
                    config::execute_action(state, dispatcher, seat, action);
                }
                return;
```

If the compiler reports another non-exhaustive `match` on `CompositorAction`
or `ClientAction` that is not covered here, stop and report (the prototype
found none). If `FOCUS_GRAB_PLAN.md` changed either `src/seat.rs` anchor, stop
and report.

### Tests (Phase 2)
In `src/config.rs`:
1. `global_shortcut_parses_app_id_and_id`: valid forms, every error message,
   the missing-`shortcut` error, `shortcut` on `quit`, and a `[gestures]`
   entry `"swipe:3:left"` resolving through `binding_for_swipe`. Fails without
   the config edits.

In `hyprland_global_shortcut_v1.rs` (2a), fixture: client 7, shortcut object 20
owning `obs:record`, config `"Super+R" = { action = "global-shortcut", shortcut = "obs:record" }`;
`triggers()` lists queued `ClientAction::GlobalShortcut` for client 7 as
`(pressed, usec)`:
2. `the_timestamp_splits_monotonic_microseconds`: `(1, 7, 1000)` for
   `((1 << 32) + 7) s + 1 µs`.
3. `the_bound_key_sends_pressed_then_released_with_event_times`: `[(true, 20000)]`
   after the press at 20 ms, `[(true, 20000), (false, 30000)]` after the release
   at 30 ms; the focused client never sees key 19. Fails without the seat.rs edits.
4. `releasing_the_modifier_first_does_not_release_the_shortcut`.
5. `an_unregistered_shortcut_sends_nothing_and_still_takes_the_key`.
6. `destroying_the_shortcut_while_held_sends_no_release`: fails if `unregister`
   does not drop `held` entries.
7. `registering_while_the_key_is_held_sends_no_release`.
8. `only_the_same_seat_releases_the_shortcut`: a release of key 19 on `seat1`
   does not release seat0's press. Fails if `held` is keyed by key only.
9. `removing_the_seat_releases_its_held_shortcut`.
10. `locking_the_session_releases_a_held_shortcut`: `released` is queued right
    after `gate_for_session_lock`, before any real release, and the later real
    release adds nothing. Fails if the lock path does not release held keys
    (removing the `gate_for_session_lock` call from the test makes it fail).
11. `a_second_press_while_held_releases_then_presses`: press at 20, press again
    at 25, release at 30 → `[(true,20000),(false,25000),(true,25000),(false,30000)]`.
    Fails with a "skip if held" `press_key`.
12. `an_inert_duplicate_never_receives_events`: client 8's duplicate gets no
    `GlobalShortcut` action, neither while 7 owns the pair nor after 7 is
    unregistered. Fails if `register` replaced the owner or promoted the duplicate.
13. `the_binding_does_not_fire_while_locked`.
14. `a_session_pause_releases_a_held_shortcut` (VT switch path).
15. `a_config_reload_while_held_still_releases`.
16. `an_active_shortcuts_inhibitor_passes_the_key_to_the_client`.
17. `an_action_without_a_key_presses_and_releases_at_once` (`tap`, gestures).
18. `the_client_action_sends_pressed_and_released_on_the_wire`: wire
    `(20, 0, [1, 7, 1000])` then `(20, 1, [1, 7, 1000])`. Fails without the
    `Client::process` arm.
19. `the_client_action_for_a_destroyed_shortcut_sends_nothing`.

**Done when:** `cargo fmt -- --check` passes; `cargo build` has no warnings;
`cargo test` shows only the known failures; `cargo test global_shortcut` runs
29 tests in the tema binary (10 + 18 + the config test), all passing;
`rg -n 'hyprland_global_shortcut_v1::(press_key|release_key)' src/seat.rs`
shows 2 lines; `git status --short | grep -v '^??'` lists exactly
`src/clients.rs`, `src/config.rs`, `src/seat.rs`,
`src/wayland_objects/hyprland_global_shortcut_v1.rs`.

**Commit** (stage exactly those four files by name; message exactly):
```
Trigger global shortcuts from a global-shortcut binding

A [bindings] entry { action = "global-shortcut", shortcut = "app_id:id" }
sends pressed to the shortcut that owns the pair when its key goes down and
released when that key comes up on the same seat, with the key event's
monotonic time. Lock, VT switch and seat removal release a held shortcut,
and a repeated press releases the previous one first. An unregistered
shortcut does nothing; a gesture sends both events at once.
```

---

## Phase 3: read-only IPC listing and `temactl global-shortcuts`

**Goal:** `{"request":"global_shortcuts"}` lists every owned pair with its two
descriptions; `temactl global-shortcuts [-j]` prints it. Nothing can trigger a
shortcut through IPC. Same shape as the `seats` query: a `Request` and a
`Response` variant, a `snapshot::` function, a `handle_line` arm, the request
name in `request_error`, and a `temactl` command with text and `-j` output.

### 3a. Edits, in this order

Each anchor occurs exactly once in its file.

**3a.1** `src/wayland_objects/hyprland_global_shortcut_v1.rs`: delete exactly these lines:
```rust
    // Phase 3 (IPC) uses it in production; remove this attribute in Phase 3.
    #[cfg_attr(not(test), allow(dead_code))]
```

**3a.2** `src/ipc/proto.rs`: replace
```rust
    Seats,
    /// Move input devices to a seat.```
with
```rust
    Seats,
    /// Shortcuts apps registered through hyprland-global-shortcuts-v1. Read-only.
    GlobalShortcuts,
    /// Move input devices to a seat.```

**3a.3** `src/ipc/proto.rs`: replace
```rust
    Seats(Vec<Seat>),
```
with
```rust
    Seats(Vec<Seat>),
    GlobalShortcuts(Vec<GlobalShortcut>),
```

**3a.4** `src/ipc/proto.rs`: replace
```rust
pub struct InputDevice {
    pub name: String,
    pub sysname: String,
    pub id_path: Option<String>,
    pub pointer: bool,
    pub keyboard: bool,
}
```
with
```rust
pub struct InputDevice {
    pub name: String,
    pub sysname: String,
    pub id_path: Option<String>,
    pub pointer: bool,
    pub keyboard: bool,
}

/// One `(app_id, id)` pair registered through hyprland-global-shortcuts-v1, with
/// the texts its owner gave. A `[bindings]` entry
/// `{ action = "global-shortcut", shortcut = "app_id:id" }` triggers it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlobalShortcut {
    pub app_id: String,
    pub id: String,
    pub description: String,
    pub trigger_description: String,
}
```

**3a.5** `src/ipc/proto.rs`: replace
```rust
        assert_json(&Request::Seats, r#"{"request":"seats"}"#);
```
with
```rust
        assert_json(&Request::Seats, r#"{"request":"seats"}"#);
        assert_json(&Request::GlobalShortcuts, r#"{"request":"global_shortcuts"}"#);
```

**3a.6** `src/ipc/proto.rs`: replace
```rust
    #[test]
    fn seat_origin_is_reported_and_defaults_to_default() {
```
with
```rust
    #[test]
    fn global_shortcuts_reply_matches_the_reference_json() {
        assert_json(
            &Reply::Ok(Response::GlobalShortcuts(vec![GlobalShortcut {
                app_id: "obs".into(),
                id: "record".into(),
                description: "Record".into(),
                trigger_description: "Super+R".into(),
            }])),
            r#"{"ok":{"global_shortcuts":[{"app_id":"obs","id":"record","description":"Record","trigger_description":"Super+R"}]}}"#,
        );
    }

    #[test]
    fn seat_origin_is_reported_and_defaults_to_default() {
```

**3a.7** `src/ipc/snapshot.rs`: replace
```rust
fn window_info(state: &State, window: WindowId) -> Option<proto::Window> {
```
with
```rust
/// `global_shortcuts` request: every owned pair, sorted by app_id then id.
/// Inert duplicates are not listed.
pub(crate) fn global_shortcuts(state: &State) -> Vec<proto::GlobalShortcut> {
    state
        .global_shortcuts
        .entries()
        .map(|((app_id, id), registered)| proto::GlobalShortcut {
            app_id: app_id.clone(),
            id: id.clone(),
            description: registered.description.clone(),
            trigger_description: registered.trigger_description.clone(),
        })
        .collect()
}

fn window_info(state: &State, window: WindowId) -> Option<proto::Window> {
```

**3a.8** `src/ipc/connection.rs`: replace
```rust
        Ok(Request::Seats) => Reply::Ok(Response::Seats(snapshot::seats(state))),
```
with
```rust
        Ok(Request::Seats) => Reply::Ok(Response::Seats(snapshot::seats(state))),
        Ok(Request::GlobalShortcuts) => {
            Reply::Ok(Response::GlobalShortcuts(snapshot::global_shortcuts(state)))
        }
```

**3a.9** `src/ipc/connection.rs`: replace
```rust
        | "set_output_power" | "seats" | "move_device" => "malformed request".to_string(),
```
with
```rust
        | "set_output_power" | "seats" | "move_device" | "global_shortcuts" => {
            "malformed request".to_string()
        }
```

**3a.10** `src/ipc/connection.rs`: replace
```rust
    #[test]
    fn seats_report_a_transient_seat_and_its_origin() {
```
with
```rust
    #[test]
    fn global_shortcuts_lists_the_owned_pairs() {
        let mut state = state_for_tests();
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"global_shortcuts"}"#)),
            "{\"ok\":{\"global_shortcuts\":[]}}\n"
        );
        let shortcut = crate::clients::Resolved::new(
            crate::clients::ClientId::from_raw(1),
            crate::protocol_generated::HyprlandGlobalShortcutV1Id::from(7),
            crate::state::ObjectId::from(1usize),
        );
        state
            .global_shortcuts
            .register(
                "obs".into(),
                "record".into(),
                shortcut,
                "Record \"it\"".into(),
                "Super+R".into(),
            )
            .unwrap();
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"global_shortcuts"}"#)),
            concat!(
                r#"{"ok":{"global_shortcuts":[{"app_id":"obs","id":"record","#,
                r#""description":"Record \"it\"","trigger_description":"Super+R"}]}}"#,
                "\n"
            )
        );
    }

    #[test]
    fn seats_report_a_transient_seat_and_its_origin() {
```

**3a.11** `src/bin/temactl.rs`: replace
```rust
  move-device DEVICE SEAT
  window-icon```
with
```rust
  move-device DEVICE SEAT
  global-shortcuts [-j]
  window-icon```

**3a.12** `src/bin/temactl.rs`: replace
```rust
move-device takes a sysname (event7) or a device name; an unknown SEAT is created.
```
with
```rust
move-device takes a sysname (event7) or a device name; an unknown SEAT is created.
global-shortcuts lists what apps registered; it cannot trigger them.
```

**3a.13** `src/bin/temactl.rs`: replace
```rust
    MoveDevice { device: String, seat: String },
    WindowIcon(WindowIconCommand),```
with
```rust
    MoveDevice { device: String, seat: String },
    GlobalShortcuts { json: bool },
    WindowIcon(WindowIconCommand),```

**3a.14** `src/bin/temactl.rs`: replace
```rust
        ["move-device", device, seat] => {
            Ok(Command::MoveDevice { device: device.to_string(), seat: seat.to_string() })
        }
```
with
```rust
        ["move-device", device, seat] => {
            Ok(Command::MoveDevice { device: device.to_string(), seat: seat.to_string() })
        }
        ["global-shortcuts"] => Ok(Command::GlobalShortcuts { json: false }),
        ["global-shortcuts", "-j"] => Ok(Command::GlobalShortcuts { json: true }),
```

**3a.15** `src/bin/temactl.rs`: replace
```rust
        Command::MoveDevice { device, seat } => {
            ok_response(request(&proto::Request::MoveDevice { device, seat })?)?;
            Ok(())
        }
```
with
```rust
        Command::MoveDevice { device, seat } => {
            ok_response(request(&proto::Request::MoveDevice { device, seat })?)?;
            Ok(())
        }
        Command::GlobalShortcuts { json } => {
            show(request(&proto::Request::GlobalShortcuts)?, json, |response| match response {
                proto::Response::GlobalShortcuts(shortcuts) => {
                    Some(format_global_shortcuts(shortcuts))
                }
                _ => None,
            })
        }
```

**3a.16** `src/bin/temactl.rs`: replace
```rust
fn format_outputs(outputs: &[proto::Output]) -> String {
```
with
```rust
/// Client-chosen strings go through `escape_debug`, so a newline cannot forge a line.
fn format_global_shortcuts(shortcuts: &[proto::GlobalShortcut]) -> String {
    if shortcuts.is_empty() {
        return "No global shortcuts\n".to_string();
    }
    let mut text = String::new();
    for (index, shortcut) in shortcuts.iter().enumerate() {
        let block = format!(
            "Shortcut {}:{}\n  Description: {}\n  Trigger: {}\n",
            shortcut.app_id.escape_debug(),
            shortcut.id.escape_debug(),
            shortcut.description.escape_debug(),
            shortcut.trigger_description.escape_debug(),
        );
        push_block(&mut text, index, &block);
    }
    text
}

fn format_outputs(outputs: &[proto::Output]) -> String {
```

**3a.17** `src/bin/temactl.rs`: replace
```rust
    #[test]
    fn format_seats_lists_each_seat_and_its_devices() {
```
with
```rust
    #[test]
    fn global_shortcuts_parses_and_formats() {
        assert_eq!(
            parse_args(["global-shortcuts"]).unwrap(),
            Command::GlobalShortcuts { json: false }
        );
        assert_eq!(
            parse_args(["global-shortcuts", "-j"]).unwrap(),
            Command::GlobalShortcuts { json: true }
        );
        assert!(parse_args(["global-shortcuts", "obs"]).is_err());
        assert!(USAGE.contains("global-shortcuts [-j]"));
        assert_eq!(format_global_shortcuts(&[]), "No global shortcuts\n");
        let shortcuts = vec![
            proto::GlobalShortcut {
                app_id: String::new(),
                id: "ptt".into(),
                description: "Push to talk".into(),
                trigger_description: String::new(),
            },
            proto::GlobalShortcut {
                app_id: "obs".into(),
                id: "record".into(),
                description: "Line\nforged".into(),
                trigger_description: "Super+R".into(),
            },
        ];
        let expected = "\
Shortcut :ptt
  Description: Push to talk
  Trigger: \n\
\n\
Shortcut obs:record
  Description: Line\\nforged
  Trigger: Super+R
";
        assert_eq!(format_global_shortcuts(&shortcuts), expected);
    }

    #[test]
    fn format_seats_lists_each_seat_and_its_devices() {
```

### Tests (Phase 3)
1. `ipc::proto::tests::requests_match_the_reference_json` (extended):
   `{"request":"global_shortcuts"}`.
2. `ipc::proto::tests::global_shortcuts_reply_matches_the_reference_json`:
   field names and order of the reply.
3. `ipc::connection::tests::global_shortcuts_lists_the_owned_pairs`: empty list,
   then one registered pair with a quote in its description (JSON-escaped).
   Fails without the `handle_line` arm (the request would be "malformed").
4. temactl `tests::global_shortcuts_parses_and_formats`: arguments, `USAGE`,
   "No global shortcuts", two blocks with an empty app_id and a newline in a
   description printed as `\n`.

**Done when:** `cargo fmt -- --check` passes; `cargo build` has no warnings (in
particular no `dead_code` for `entries`, `description` or
`trigger_description`); `cargo test` shows only the known failures;
`cargo test --bin temactl` passes; `cargo test global_shortcuts` runs 12 tests in
the tema binary and 2 in temactl, all passing;
`rg -n 'allow\(dead_code\)' src/wayland_objects/hyprland_global_shortcut_v1.rs`
shows nothing; `git status --short | grep -v '^??'` lists exactly
`src/bin/temactl.rs`, `src/ipc/connection.rs`, `src/ipc/proto.rs`,
`src/ipc/snapshot.rs`, `src/wayland_objects/hyprland_global_shortcut_v1.rs`.

**Commit** (stage exactly those five files by name; message exactly):
```
List registered global shortcuts over IPC

Add the read-only global_shortcuts request and temactl global-shortcuts,
which list each app_id and id pair with the descriptions its owner gave,
so a user can find what to bind. Inert duplicates are not listed, and
nothing over IPC can trigger a shortcut.
```

---

## Phase 4: documentation

### 4a. `ARCHITECTURE.md`
1. Directly above the line `## 6. Linux Graphics Stack: The Lower Half` (after
   the 5.13 and 5.14 sections the earlier track B plans added) insert:

```markdown
## 5.15 Global shortcuts

`hyprland_global_shortcuts_manager_v1` (hyprland-global-shortcuts-v1) lets a
client, usually xdg-desktop-portal-hyprland on behalf of an app, register
named actions. The user binds keys to them in `[bindings]` (or `[gestures]`)
with `{ action = "global-shortcut", shortcut = "app_id:id" }`
(`CompositorAction::GlobalShortcut`); the string is split at its first `:`,
like Hyprland's `global, app_id:id`. Nothing else triggers a shortcut. The
manager is hidden from sandboxed clients.

`State::global_shortcuts` (`GlobalShortcutRegistry`, in
`hyprland_global_shortcut_v1.rs`) maps each `(app_id, id)` to the shortcut that
owns it, with its `description` and `trigger_description`. The first
registration owns the pair. A later registration of the same pair, from the
same client or another, is not a protocol error (Hyprland in practice never
rejects one): the object is created but stays inert and never receives an
event, and tema logs a warning naming both clients. When the owner is destroyed
or its client disconnects the pair is free; an inert duplicate does not take it
over, and the next registration owns it. Destroying the manager keeps the
shortcuts, as the spec says. There is no per-client limit: entries live exactly
as long as their objects, and sandboxed clients cannot reach the global.
Client strings are logged with `{:?}` quoting, so `"app_id:id"` appears in
quotes in the log.

`{"request":"global_shortcuts"}` (`temactl global-shortcuts [-j]`) lists the
owned pairs with their two descriptions, sorted by app_id then id
(`snapshot::global_shortcuts`). It is read-only. Inert duplicates and the
owning client are not listed.

`handle_keyboard_key_at` runs a `global-shortcut` binding like any other: not
while the session lock gates input, not while the focused surface inhibits
shortcuts, and from whichever seat pressed the key. The key is intercepted, and
`press_key` sends `pressed` to the owner and records `(seat, key)` in the
registry's `held` map. Every release of that key on that seat runs
`release_key` first, which sends `released` to the same object. Synthesized
releases count: session lock (`gate_for_session_lock`), VT switch
(`quiesce_for_session_pause`), seat removal and a device moved to another seat
by a config reload all release held keys, so a `pressed` always gets its
`released`. A press of a key that is already in `held` (a keyboard unplugged
while the key was down, or two keyboards of one seat) first sends `released`
for the old press, then `pressed`. Releasing the modifiers first does not
release the shortcut, and a config reload does not touch `held`. Destroying a
shortcut drops its `held` entries, so its key's release sends nothing, and a
shortcut registered while the key is down gets no `released`. A binding whose
pair has no owner only logs at debug level; its key is still swallowed. A
gesture binding has no key to wait for, so `tap` sends `pressed` and
`released` at once.

The timestamps come from the key event: libinput times are CLOCK_MONOTONIC
microseconds, the clock Hyprland uses. Synthesized releases use the current
time. The events reach the client through `ClientAction::GlobalShortcut`.

```

2. In section `## 26. IPC`, replace the sentence
   `` `temactl seats` and `temactl move-device DEVICE SEAT` wrap them.`` with
   `` `temactl seats` and `temactl move-device DEVICE SEAT` wrap them. `global_shortcuts` and `temactl global-shortcuts` are described in 5.15.``
   (it occurs once, in the first paragraph of section 26).

### 4b. `config.toml.example`
In `[bindings]`, directly after the line
`"Super+Shift+4" = { action = "move-to-workspace", index = 4 }` insert (all
commented out, so `example_config_keeps_the_daily_bindings` is unchanged):

```toml
# Shortcuts that apps register through hyprland-global-shortcuts-v1, usually via
# xdg-desktop-portal-hyprland (OBS, push-to-talk). `shortcut` is "app_id:id", split
# at the first colon; the app_id may be empty (":id"). `temactl global-shortcuts`
# lists the registered pairs. The app gets `pressed` when the key goes down and
# `released` when that same key comes up. A binding whose shortcut no app has
# registered does nothing, and its key still does not reach the focused window.
# "Super+Shift+R" = { action = "global-shortcut", shortcut = "myapp:record" }
```

**Done when:** `cargo fmt -- --check`, `cargo build` (no warnings), `cargo test`
(only the known failures; `example_config_keeps_the_daily_bindings` passes);
`rg -n '^## 5.15 Global shortcuts' ARCHITECTURE.md` shows one line placed
before `## 6.`; `rg -n 'global-shortcut' config.toml.example` shows the
commented example; `git status --short | grep -v '^??'` lists exactly
`ARCHITECTURE.md` and `config.toml.example`.

**Commit** (stage exactly `ARCHITECTURE.md` and `config.toml.example`; message exactly):
```
Document global shortcuts

Add ARCHITECTURE.md section 5.15 on the registry, inert duplicates, the
global-shortcut binding, how a held shortcut is released and the
global_shortcuts IPC listing. config.toml.example shows a commented
global-shortcut binding.
```

---

## Manual tests (need a real session; the executor skips them and lists them)

1. `WAYLAND_DEBUG=1` with `xdg-desktop-portal-hyprland` running under tema
   (`XDG_CURRENT_DESKTOP=Hyprland` or a portals.conf that picks the hyprland
   backend for `org.freedesktop.impl.portal.GlobalShortcuts`): an app using the
   GlobalShortcuts portal (OBS 30+, Settings → Hotkeys, or Discord / Vesktop
   push-to-talk) binds a shortcut; tema logs
   `global shortcut registered "<app_id>:<id>"` (in quotes) and
   `temactl global-shortcuts` lists it. Bind it in `[bindings]`, reload, press
   and hold: the app reacts on press, and on release (push-to-talk stops).
   `WAYLAND_DEBUG` shows `pressed` and `released` with `tv_sec_lo` close to
   `CLOCK_MONOTONIC` seconds.
2. Hold the bound key, then lock with `loginctl lock-session` (hyprlock /
   swaylock): the app gets `released` at lock time.
3. Hold the bound key and switch VT (Ctrl+Alt+F2): `released` is sent.
4. Restart the portal while the old one still runs (or run a small test client
   that registers the same pair): the second client stays connected, tema logs
   the warning naming both clients, and only the first client gets events.
5. Hold the bound key, unplug that keyboard, plug it back, press the key: the
   app gets `released` then `pressed`.
6. A Flatpak (sandboxed, security-context) client does not see
   `hyprland_global_shortcuts_manager_v1` in `wl_registry` (`wayland-info`
   inside `flatpak run --command=wayland-info …`).
7. With a VM viewer focused that holds an active keyboard-shortcuts inhibitor,
   the bound key goes to the VM and the app gets nothing.
8. `temactl global-shortcuts -j` prints one JSON line; `temactl global-shortcuts`
   prints "No global shortcuts" with no app registered.

---

## Risks / things the executor must STOP on

- `FOCUS_GRAB_PLAN.md` (lands just before) touches seat0 keyboard/pointer focus
  routing but, per its text, not `handle_keyboard_key_at`. If it changed either
  `src/seat.rs` anchor in 2b (the release swallow block or the binding block),
  stop and report: the release hook must stay before the intercepted-release
  swallow, and the press hook must stay where `execute_action` runs for a binding.
- `FOCUS_GRAB_PLAN.md` adds a `ClientAction::FocusGrabCleared` variant and arm
  right after `ShortcutsInhibitorState`; the 2b anchors (the unchanged
  `ShortcutsInhibitorState` variant and arm) still match once, and this plan
  inserts between them and `FocusGrabCleared`. `LOCK_NOTIFY_PLAN.md` also
  inserts right after `"hyprland_ctm_control_manager_v1",` in
  `src/security_context.rs`; "directly after" still matches once. If any of
  these anchors matches zero or several times, stop and report.
- If `ctm_control_owner: None,` appears more than once in `src/state.rs`, stop
  and report.
- If `CompositorAction` gained new variants after `MoveToWorkspace` (from a
  sibling plan), the 2b anchor will not match: stop and report.
- If `handle_keyboard_key_at` no longer receives `input_time: InputTime`, or
  `InputTime::usec()` is missing, stop and report.
- If another `Request` / `Response` variant was added after `Seats` in
  `src/ipc/proto.rs` by a sibling plan, or `request_error`'s name list changed,
  the 3a anchors will not match: stop and report.
- Any test from the lists above passing before its step is applied, or failing
  after, is a STOP.
