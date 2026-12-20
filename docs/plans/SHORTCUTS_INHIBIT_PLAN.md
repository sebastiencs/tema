# keyboard-shortcuts-inhibit-unstable-v1 — implementation plan

## Goal

Implement `zwp_keyboard_shortcuts_inhibit_manager_v1` (version 1) and
`zwp_keyboard_shortcuts_inhibitor_v1` (version 1) so that VMs, remote desktop
clients and game streamers receive every key while they have keyboard focus,
including the chords tema binds in `[bindings]`.

Spec: `/usr/share/wayland-protocols/unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1.xml`.

Prerequisite: `PROTOCOLS_PLAN.md` Phase 0 is done (generated types exist, the two
interfaces are stubs in `fake_obj!`).

Three phases, in order, one commit each, tree green after each
(`cargo build`, `cargo test`). Every design choice is made below. If the code
does not match what this plan describes, stop and report instead of improvising.
Line numbers are hints taken at commit `87edeac`; search for the named symbol.

Reference behavior (not code): wlroots
`~/github/wlroots/types/wlr_keyboard_shortcuts_inhibit_v1.c`, sway
`~/github/sway/sway/input/input-manager.c:306-364` (activates every new inhibitor
at once), `sway/input/keyboard.c:443-505` (checks the inhibitor of the focused
surface before matching bindings), `sway/commands/shortcuts_inhibitor.c`
(user toggle). mutter `src/core/keybindings.c:1453-1460` (non-maskable bindings).

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Ids: `ZwpKeyboardShortcutsInhibitManagerV1Id`, `ZwpKeyboardShortcutsInhibitorV1Id`.
- `zwp_keyboard_shortcuts_inhibit_manager_v1::Request::{Destroy, InhibitShortcuts { id: ZwpKeyboardShortcutsInhibitorV1Id, surface: WlSurfaceId, seat: WlSeatId }}`.
  Wire opcodes: `destroy` = 0, `inhibit_shortcuts` = 1 (args in order `id`, `surface`, `seat`).
- `zwp_keyboard_shortcuts_inhibit_manager_v1::Error::AlreadyInhibited` (= 0).
- `zwp_keyboard_shortcuts_inhibitor_v1::Request::Destroy` (opcode 0).
- `zwp_keyboard_shortcuts_inhibitor_v1::Event::{Active, Inactive}` (opcodes 0, 1, no args).

These names were checked against the generated file after Phase 0 (`40249ee`)
and match. If one differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**Model**
- tema has exactly one logical seat. Every `wl_seat` object a client binds is
  that seat. Uniqueness is therefore **one inhibitor per surface**, whatever
  `wl_seat` object the request names. A second `inhibit_shortcuts` on a surface
  that already has a live (attached) inhibitor raises `already_inhibited` on the
  manager and disconnects the client. The `seat` argument is resolved with
  `resolve_or_disconnect` (an unknown id disconnects, like every other object
  argument) and is otherwise not stored.
- The inhibitor is stored on the `WlSurface` as
  `shortcuts_inhibitor: Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>>`.
  There is no global list in `State`.
- Each inhibitor has a `user_enabled: bool`. It is the protocol's "active" state:
  `active` is sent when it becomes `true`, `inactive` when it becomes `false`.
  It is **independent of keyboard focus** (spec: no `inactive` when the surface
  loses focus, is unmapped, or is destroyed; wlroots and sway behave the same).
- **Effective inhibition** (what the key path checks): the current
  `state.seat.keyboard_focus` surface is exactly the inhibitor's surface (no walk
  to the root or parent; a focused popup of an inhibited toplevel is not
  inhibited — same as sway), **that surface is the root of a live window**
  (`state.window_for_root(surface).is_some()`, `src/window.rs:167`), and that
  inhibitor has `user_enabled == true`.
  The window check is required: keyboard focus can stay on a role-less
  `wl_surface` after `xdg_toplevel.destroy` (the role is destroyed and
  `destroy_window` runs, but focus is only moved later — see
  `xdg_surface.rs:2205-2220` and `WlSurface.closed_window_focus`,
  `wl_surface.rs:284-287`). `destroy_window` removes the root from
  `window_by_root`, so the check fails from that moment. Consequence (accepted):
  an inhibitor on a layer-shell, lock or popup surface never inhibits anything.
- **User denial survives re-creation** — DEFAULT, awaiting answer Q6.
  `WlSurface` gets `shortcuts_inhibit_denied: bool` (initially `false`). The
  toggle sets it to `!active` every time it flips an inhibitor (toggle-off →
  `true`, toggle-on → `false`). A new inhibitor created on a surface whose
  `shortcuts_inhibit_denied` is `true` starts with `user_enabled = false` and
  **no event is sent**; the toggle can grant it later (sends `active`, clears the
  flag). This closes the hole where a client destroys its toggled-off inhibitor
  and creates a new one to grab shortcuts back. The flag lives and dies with the
  surface.
- Surface destroyed: the surface drops its association; the inhibitor object
  stays alive and inert (`surface: None`) until the client destroys it, exactly
  like `ZwpIdleInhibitorV1` (`src/wayland_objects/zwp_idle_inhibitor_v1.rs:11-17`).
  No event is sent.
- Destroying the manager leaves existing inhibitors working.

**Grant policy** — DEFAULT, awaiting answer Q1
- Every new inhibitor is granted at once (unless the surface is denied, see Q6):
  `user_enabled = true` and `active` is sent in the same request handler, right
  after the object is created. No permission prompt, no config option to refuse.

**Key releases across a toggle**
- A binding press that runs (including the toggle itself) calls
  `intercept_keyboard_key`, so its release is swallowed (`src/seat.rs:1875`).
  An inhibited press is not intercepted, so its release is forwarded.
- Consequence for a press forwarded while inhibited and released after the user
  toggled off: the release is not intercepted and reaches the client, which saw
  the press — correct pairing, no stuck key. Consequence for the toggle chord:
  its own key (`Escape`) is intercepted and swallowed on release; the modifiers
  (`Super`, `Shift`) are plain key events the client already received while
  inhibited and keeps receiving. No code is needed for this; Phase 3 has a test.

**What stays active while inhibited** — DEFAULT, awaiting answer Q3
- VT switching (`Ctrl+Alt+F1..F12`, `src/seat.rs:1879-1886`) is checked before
  bindings and is **never** inhibited (no change to that code).
- Bindings whose action is the new `toggle-shortcuts-inhibit` are **never**
  inhibited.
- Every other `[bindings]` entry is inhibited: the key press and its release are
  forwarded to the focused client as if the binding did not exist.
- No per-binding flag.

**Escape hatch** — DEFAULT, awaiting answer Q2
- New binding action `toggle-shortcuts-inhibit` (TOML
  `{ action = "toggle-shortcuts-inhibit" }`, Rust
  `CompositorAction::ToggleShortcutsInhibit`). It flips `user_enabled` of the
  inhibitor attached to the **current keyboard focus surface** and sends
  `inactive` or `active` accordingly. With no focus, or a focus without an
  inhibitor, it does nothing (debug log).
- `config.toml.example` binds it to `"Super+Shift+Escape"`. The built-in default
  config (no file) has no bindings at all today and stays that way.
- While the session is locked, bindings are skipped entirely
  (`!state.session_lock.input_gated()` guard, `src/seat.rs:1888`); the toggle is
  skipped too. Nothing changes there.

**Mouse bindings** — DEFAULT, awaiting answer Q4
- `[mouse_bindings]` (`binding_for_pointer_button`, `src/config.rs:1035`) are not
  affected by inhibition.

**IPC** — DEFAULT, awaiting answer Q5
- Nothing is exposed over IPC or `temactl`.

**Interplay (no code needed, verified)**
- Input method: `crate::input::ime::forward_hardware_key` runs after bindings
  (`src/seat.rs:1897`). An inhibited key falls through to it exactly as an
  unbound key does today.
- Session lock: the lock surface gets focus; `input_gated()` already skips all
  bindings. An inhibitor on a desktop surface is irrelevant while locked.
- Xwayland windows: the protocol needs a `wl_surface` the client owns; X clients
  never create one. Nothing to do.
- `zwp_virtual_keyboard_v1` keys do not go through `handle_keyboard_key`
  bindings today; nothing changes.

---

## What already exists (reuse, do not rebuild)

- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  (global `:15-44`, `CreateInhibitor` handler `:68-81`, test `Fixture`/`dispatch`/`closed`
  `:105-162`), `src/wayland_objects/zwp_idle_inhibitor_v1.rs` (inert-after-surface-
  destroy model, `detach`, `detach_destroyed_surface`, `on_client_disconnect`).
- Protocol error pattern: `zwp_pointer_constraints_v1.rs:70-78` (`reject_constraint`)
  and `:127-134` (`AlreadyConstrained`), `Client::protocol_violation_disconnect`
  `src/clients.rs:951`.
- Sending an event from a request handler: `EventWriter::send_event`
  (`src/clients.rs:3971`), e.g. `xdg_session_v1.rs:160-166` (`created` /
  `restored` sent right after `insert_object`).
- Window helpers: `State::window_for_root` `src/window.rs:167`,
  `State::destroy_window` `src/window.rs:156`, test helper
  `crate::test_support::insert_window(state, root) -> WindowId`
  (`src/test_support.rs:65`).
- Sending an event from outside a request (global `Dispatcher`): add a
  `ClientAction` variant, dispatch with `dispatcher.dispatch_to(client_id, …)`,
  handle it in `Client::process`. Model to copy: `ClientAction::SessionReplaced`
  (enum `src/clients.rs:800-803`, handler `:3666-3672`, sender `src/session.rs:353`).
- `WlSurface` (`src/wayland_objects/wl_surface.rs`): fields `:265-280`
  (`idle_inhibitors` `:274`), `new` `:656` (initializer `idle_inhibitors: Vec::new()`
  `:692`), idle inhibitor accessors `:711-726`, `delete_self` `:3939` (calls
  `self.release_idle_inhibitors(state)` at `:3961`), `on_client_disconnect`
  `:4165` (calls it at `:4178`).
- Keyboard path: `handle_keyboard_key` `src/seat.rs:1859`. Order: modifier update,
  intercepted-release swallow `:1875`, VT switch `:1879-1886`, bindings
  `:1888-1895`, IME `:1897`, focus fixup, forward to client.
  `state.seat.keyboard_focus: Option<SurfaceFocus>` (`src/seat.rs:329`);
  `SurfaceFocus { pub surface: Resolved<WlSurfaceId> }` (`src/input/types.rs:16`).
- Bindings: `CompositorAction` `src/config.rs:472`, `compositor_action_from_file`
  `:1737`, `unit_action` `:1783`, `execute_action` `:1650`,
  `binding_for_key` `:1023`. Example config `config.toml.example:168-190`, its
  test `example_config_keeps_the_daily_bindings` `src/config.rs:3788`.
- Globals: `Globals::initialize` `src/globals.rs` (`ZwpIdleInhibitManagerV1Global::new`
  in the list).
- Key-path tests: module `xdg_seat_tests` in `src/seat.rs` (starts `:2745`),
  e.g. `compositor_binding_swallows_key_press_and_release` `:6900`,
  helper `client_saw_key` `:6940`. Keycodes used there: 125 = Super (KEY_LEFTMETA),
  28 = Return, 29 = Ctrl, 56 = Alt, 42 = Shift (KEY_LEFTSHIFT), 1 = Escape (KEY_ESC),
  16 = Q. `fake_focus` (`src/test_support.rs:239`) builds a `Resolved` with
  `ObjectId 0`, which **aliases the first object inserted into `state.objects`**.
  Existing tests that use `fake_focus` insert no `WlSurface`, so `try_ref` finds
  nothing and they stay "not inhibited". New tests must **never mix**
  `fake_focus` with real objects: always focus a surface through
  `SurfaceFocus::new(resolved)` where `resolved` comes from `client.insert_object`.
- Wire-event decoding in tests: `sent_events` in
  `src/wayland_objects/xdg_toplevel_icon_manager_v1.rs:327-351` returns
  `(object, opcode, arg0, arg1)` for every queued `IoUringAction::Sendmsg`.
  `wl_display.error` appears as `(1, 0, <object id>, <code>)` (see `error_codes`
  `:353-360` in the same file).

---

## Phase 1 — Objects, global, surface association

**Goal:** the global is advertised; clients can create and destroy inhibitors;
`active` is sent on creation; `already_inhibited` works; cleanup is correct. The
key path is unchanged in this phase.

### 1a. `src/wayland_objects/mod.rs`
- Add `pub mod zwp_keyboard_shortcuts_inhibit_manager_v1;` and
  `pub mod zwp_keyboard_shortcuts_inhibitor_v1;` between
  `pub mod zwp_input_popup_surface_v2;` and `pub mod zwp_linux_buffer_params_v1;`.
- Delete the two `fake_obj!` lines
  `{ zwp_keyboard_shortcuts_inhibit_manager_v1, ZwpKeyboardShortcutsInhibitManagerV1 },`
  and `{ zwp_keyboard_shortcuts_inhibitor_v1, ZwpKeyboardShortcutsInhibitorV1 },`.

### 1b. New file `src/wayland_objects/zwp_keyboard_shortcuts_inhibitor_v1.rs`

```rust
//! `zwp_keyboard_shortcuts_inhibitor_v1`. One per surface (tema has one seat).

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwp_keyboard_shortcuts_inhibitor_v1, WaylandId, WlSurfaceId,
        ZwpKeyboardShortcutsInhibitorV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

/// Surface destruction drops the association and leaves this object inert until
/// the client destroys it (same model as `ZwpIdleInhibitorV1`).
#[derive(Debug)]
pub struct ZwpKeyboardShortcutsInhibitorV1 {
    id: ZwpKeyboardShortcutsInhibitorV1Id,
    surface: Option<Resolved<WlSurfaceId>>,
    /// Protocol "active" state. Flipped only by the user toggle; never by focus.
    user_enabled: bool,
}

impl ZwpKeyboardShortcutsInhibitorV1 {
    pub(crate) fn new(
        id: ZwpKeyboardShortcutsInhibitorV1Id,
        surface: Resolved<WlSurfaceId>,
        user_enabled: bool,
    ) -> Self {
        Self { id, surface: Some(surface), user_enabled }
    }

    /// Only tests read it; production code goes through the surface.
    #[cfg(test)]
    pub(crate) fn surface(&self) -> Option<Resolved<WlSurfaceId>> { self.surface }

    // Phase 2 uses it in production; remove this attribute in Phase 2.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn user_enabled(&self) -> bool { self.user_enabled }

    // Phase 3 uses it in production; remove this attribute in Phase 3.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_user_enabled(&mut self, enabled: bool) { self.user_enabled = enabled; }

    pub(crate) fn send_state(&self, active: bool, dispatcher: &mut ClientDispatcher) {
        let event = if active {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active
        } else {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive
        };
        self.send_event(event, dispatcher);
    }

    fn detach(&mut self, client: &Client, state: &mut State) {
        let Some(surface) = self.surface.take() else { return };
        let Some(me) = client.resolve(self.id, state) else { return };
        if let Some(surface) = surface.try_ref_mut(state) {
            surface.clear_shortcuts_inhibitor(me);
        }
    }
}

/// The surface is going away: drop the association, keep the client-owned object.
pub(crate) fn detach_destroyed_surface(
    inhibitor: Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>>,
    state: &mut State,
) {
    if let Some(inhibitor) = inhibitor.and_then(|i| i.try_ref_mut(state)) {
        inhibitor.surface = None;
    }
}
```

`impl Object`:
- `id()` → `self.id.into()`.
- `on`: the only request is `zwp_keyboard_shortcuts_inhibitor_v1::Request::Destroy`
  → `self.detach(client, state);` then
  `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());`.
  No event.
- `on_client_disconnect(&mut self, client, state, _dispatcher)` → `self.detach(client, state);`.

### 1c. New file `src/wayland_objects/zwp_keyboard_shortcuts_inhibit_manager_v1.rs`

Copy the shape of `zwp_idle_inhibit_manager_v1.rs`. Exact import block:
```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwp_keyboard_shortcuts_inhibit_manager_v1, Constants, NewId, WaylandId, WlSeatId,
        WlSurfaceId, ZwpKeyboardShortcutsInhibitManagerV1Id, ZwpKeyboardShortcutsInhibitorV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay, zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
    },
};
```
If the compiler flags one of these as unused, remove only that one.
- `#[derive(Debug)] pub struct ZwpKeyboardShortcutsInhibitManagerV1Global;` with `new() -> Box<dyn Global>`,
  `interface()` returning
  `(ZwpKeyboardShortcutsInhibitManagerV1::INTERFACE_NAME, ZwpKeyboardShortcutsInhibitManagerV1::INTERFACE_VERSION)`,
  `bind` inserting `ZwpKeyboardShortcutsInhibitManagerV1 { id: ZwpKeyboardShortcutsInhibitManagerV1Id::from(id) }`.
- `#[derive(Debug)] pub struct ZwpKeyboardShortcutsInhibitManagerV1 { id: ZwpKeyboardShortcutsInhibitManagerV1Id }`.
- `on`:
  - `Destroy` → `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());`
  - `InhibitShortcuts { id, surface, seat }`, in this exact order:
    ```rust
    let surface = client.resolve_or_disconnect(WlSurfaceId::from(surface), state, dispatcher)?;
    client.resolve_or_disconnect(WlSeatId::from(seat), state, dispatcher)?;
    if surface.rref(state).shortcuts_inhibitor().is_some() {
        client.protocol_violation_disconnect(
            dispatcher,
            self.id.into(),
            zwp_keyboard_shortcuts_inhibit_manager_v1::Error::AlreadyInhibited as u32,
            "keyboard shortcuts are already inhibited for this surface and seat",
        );
        return Ok(());
    }
    let granted = !surface.rref(state).shortcuts_inhibit_denied();
    let (inhibitor, _) = client.insert_object(
        state,
        ZwpKeyboardShortcutsInhibitorV1::new(
            ZwpKeyboardShortcutsInhibitorV1Id::from(id),
            surface,
            granted,
        ),
    );
    surface.try_ref_mut(state).expect("shortcuts inhibitor surface").set_shortcuts_inhibitor(inhibitor);
    if granted {
        inhibitor.rref(state).send_state(true, dispatcher);
    }
    log::info!(
        "keyboard shortcuts inhibitor client={:?} surface={:?} granted={}",
        client.client_id(), surface, granted,
    );
    ```
    (`ZwpKeyboardShortcutsInhibitorV1Id::from(id)` is a no-op if `id` is already
    typed; keep it, as `zwp_idle_inhibit_manager_v1.rs:69` does.)

### 1d. `WlSurface` (`src/wayland_objects/wl_surface.rs`)
- Fields after `idle_inhibitors` (`:274`):
  ```rust
  shortcuts_inhibitor: Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>>,
  /// The user toggled shortcuts back on for this surface; a re-created inhibitor
  /// starts disabled until the user grants it again.
  shortcuts_inhibit_denied: bool,
  ```
  initialized `shortcuts_inhibitor: None, shortcuts_inhibit_denied: false,` after
  `idle_inhibitors: Vec::new(),` (`:692`).
  Add `ZwpKeyboardShortcutsInhibitorV1Id` to the `protocol_generated` import.
- Methods next to the idle-inhibitor accessors (`:711-726`):
  ```rust
  pub(crate) fn shortcuts_inhibitor(&self) -> Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>> {
      self.shortcuts_inhibitor
  }
  pub(crate) fn shortcuts_inhibit_denied(&self) -> bool {
      self.shortcuts_inhibit_denied
  }
  // Phase 3 uses it in production; remove this attribute in Phase 3.
  #[cfg_attr(not(test), allow(dead_code))]
  pub(crate) fn set_shortcuts_inhibit_denied(&mut self, denied: bool) {
      self.shortcuts_inhibit_denied = denied;
  }
  pub(crate) fn set_shortcuts_inhibitor(&mut self, inhibitor: Resolved<ZwpKeyboardShortcutsInhibitorV1Id>) {
      debug_assert!(self.shortcuts_inhibitor.is_none());
      self.shortcuts_inhibitor = Some(inhibitor);
  }
  /// Only clears when `inhibitor` is the attached one.
  pub(crate) fn clear_shortcuts_inhibitor(&mut self, inhibitor: Resolved<ZwpKeyboardShortcutsInhibitorV1Id>) {
      if self.shortcuts_inhibitor == Some(inhibitor) {
          self.shortcuts_inhibitor = None;
      }
  }
  fn release_shortcuts_inhibitor(&mut self, state: &mut State) {
      crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::detach_destroyed_surface(
          self.shortcuts_inhibitor.take(),
          state,
      );
  }
  ```
- In `delete_self` and in `on_client_disconnect`, add
  `self.release_shortcuts_inhibitor(state);` on the line right after each existing
  `self.release_idle_inhibitors(state);` (`:3961`, `:4178`).

### 1e. Global
`src/globals.rs`: import `zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1Global`
and add `ZwpKeyboardShortcutsInhibitManagerV1Global::new,` to the
`Globals::initialize` list on the line after `ZwpIdleInhibitManagerV1Global::new,`.

### Tests (in `zwp_keyboard_shortcuts_inhibit_manager_v1.rs`, `#[cfg(test)] mod tests`)

Fixture copied from `zwp_idle_inhibit_manager_v1.rs:105-162`: client 1, `WlSurface`
id 5 (`WlSurface::new(WlSurfaceId::from(5), client.client_id(), 6)`), `WlSeat`
id 3 (`WlSeat::new(WlSeatId::from(3))`), manager id 6. Helper
`inhibit(fixture, id) -> RequestResult` = `dispatch(fixture, manager, 6, 1, &[id, 5, 3])`.
Helper `sent(dispatcher: &crate::runner::Dispatcher) -> Vec<(u32, u32, u32, u32)>`:
copy `sent_events` from `xdg_toplevel_icon_manager_v1.rs:327-351` verbatim
(rename it `sent`); each tuple is `(object, opcode, arg0, arg1)`, missing args are 0.
`active` from inhibitor 7 is `(7, 0, 0, 0)`, `inactive` is `(7, 1, 0, 0)`.

1. `the_global_is_advertised_at_version_one` — `Globals::initialize` contains
   `"zwp_keyboard_shortcuts_inhibit_manager_v1"`; `interface()` is `(…, 1)`; bind
   creates the manager object.
2. `inhibit_creates_an_active_inhibitor` — after `inhibit(7)`: object 7 exists,
   `surface.rref().shortcuts_inhibitor()` is the resolved id 7, its
   `user_enabled()` is true, `sent()` equals `vec![(7, 0, 0, 0)]`, client not closed.
3. `a_second_inhibitor_on_the_surface_is_already_inhibited` — `inhibit(7)` then
   `inhibit(8)`: client closed, object 8 not created, surface still points at 7,
   and `sent()` contains `(1, 0, 6, 0)` (`wl_display.error` on object 6, code
   `already_inhibited` = 0).
4. `a_new_inhibitor_is_allowed_after_the_old_one_is_destroyed` — `inhibit(7)`,
   destroy 7 (`dispatch(inhibitor_obj, 7, 0, &[])`), `inhibit(8)` succeeds;
   surface points at 8; `sent()` contains `(8, 0, 0, 0)`.
5. `an_unknown_seat_disconnects` — `dispatch(manager, 6, 1, &[7, 5, 99])` is
   `Err`, closed, no object 7, surface has no inhibitor, `sent()` contains no
   tuple whose object is 7.
6. `an_unknown_surface_disconnects` — `&[7, 99, 3]`, same assertions.
7. `destroying_the_manager_keeps_the_inhibitor` — inhibitor 7 still attached.
8. `destroying_the_surface_leaves_an_inert_inhibitor` — copy
   `zwp_idle_inhibit_manager_v1.rs` `destroying_the_surface_leaves_an_inert_inhibitor`:
   after `delete_self`, object 7 exists, `surface()` is `None`, and `sent()`
   contains no `(7, 1, _, _)` tuple (only the `(7, 0, 0, 0)` from creation);
   destroying 7 afterwards succeeds and does not close the client.
9. `client_disconnect_clears_the_surface_association` — call the inhibitor's
   `on_client_disconnect`; the surface has no inhibitor.
10. `a_denied_surface_creates_a_disabled_inhibitor` — set
    `surface.ref_mut().set_shortcuts_inhibit_denied(true)`, `inhibit(7)`: object 7
    exists and is attached, `user_enabled()` is false, `sent()` is empty.

**Done when:** `cargo build` and `cargo test` pass with **no new warnings**
(`cargo build 2>&1 | grep -c warning` and `cargo test --no-run` unchanged from
before the phase); the key path is untouched.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise keyboard-shortcuts-inhibit and track inhibitors

Add the zwp_keyboard_shortcuts_inhibit_manager_v1 global and its inhibitor
objects. Every inhibitor is granted and sent active when created; a second
one for the same surface and seat fails with already_inhibited. Compositor
bindings are not affected yet.
```

---

## Phase 2 — Inhibit compositor bindings for the focused surface

**Goal:** while the keyboard-focus surface has an enabled inhibitor, `[bindings]`
do not run and their keys reach the client. VT switching still works.

### 2a. Helper in `zwp_keyboard_shortcuts_inhibitor_v1.rs`
```rust
/// Inhibitor attached to the current keyboard-focus surface, enabled or not.
/// The focus must be the root of a live window: after `xdg_toplevel.destroy`,
/// focus can still sit on the role-less surface until the successor search runs.
pub(crate) fn focused_inhibitor(state: &State) -> Option<Resolved<ZwpKeyboardShortcutsInhibitorV1Id>> {
    let focus = state.seat.keyboard_focus?;
    state.window_for_root(focus.surface)?;
    focus.surface.try_ref(state)?.shortcuts_inhibitor()
}

/// True when compositor bindings must be skipped for the focused surface.
pub(crate) fn shortcuts_inhibited(state: &State) -> bool {
    focused_inhibitor(state)
        .and_then(|inhibitor| inhibitor.try_ref(state))
        .is_some_and(|inhibitor| inhibitor.user_enabled())
}
```

### 2b. `handle_keyboard_key` (`src/seat.rs:1888-1895`)
Replace the bindings block with:
```rust
if key_state == 1 && !state.session_lock.input_gated() {
    if let Some(action) = state.config.binding_for_key(&state.keyboard, key) {
        let bypasses_inhibit = matches!(action, config::CompositorAction::ToggleShortcutsInhibit);
        if !bypasses_inhibit
            && crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::shortcuts_inhibited(state)
        {
            log::debug!("seat binding inhibited by the focused surface key={} action={:?}", key, action);
        } else {
            log::info!("seat executing compositor binding key={} action={:?}", key, action);
            state.seat.intercept_keyboard_key(key);
            config::execute_action(state, dispatcher, action);
            return;
        }
    }
}
```
`CompositorAction::ToggleShortcutsInhibit` does not exist until Phase 3. In this
phase write the line as `let bypasses_inhibit = false;` with the comment
`// Phase 3: the toggle-shortcuts-inhibit action bypasses inhibition.` and
replace it in Phase 3. The inhibited branch does **not** call
`intercept_keyboard_key`, so the release is forwarded too.
The inhibited check uses `state.seat.keyboard_focus` as it is **before** the
"no focus → pointer focus" fixup below it (no focus means not inhibited).

In this phase remove the `#[cfg_attr(not(test), allow(dead_code))]` line above
`user_enabled()` (it is now used in production).

### Tests (module `xdg_seat_tests`, `src/seat.rs`)
Imports to add to the module's existing `use { … }` block (`src/seat.rs:2746-2797`):
- `crate::input::SurfaceFocus`
- in `protocol_generated::{…}`: `ZwpKeyboardShortcutsInhibitorV1Id` (`WlSurfaceId`
  and `WlSeatId` are already imported)
- in `wayland_objects::{…}`:
  `zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1`
  (`wl_surface::WlSurface` is already imported)
- `crate::test_support::insert_window` (add to the existing `test_support::{…}` list)

Shared helpers inside the module:
```rust
/// Real surface `surface_id` of `client`, registered as a window root, focused.
fn focused_window_surface(
    state: &mut State,
    client: &mut Client,
    surface_id: u32,
) -> Resolved<WlSurfaceId> {
    let (surface, _) = client.insert_object(
        state,
        WlSurface::new(WlSurfaceId::from(surface_id), client.client_id(), 6),
    );
    insert_window(state, surface);
    state.seat.keyboard_focus = Some(SurfaceFocus::new(surface));
    surface
}

/// Focused window surface 10 with inhibitor 11 attached, `user_enabled = enabled`.
fn inhibited_focus(
    state: &mut State,
    client: &mut Client,
    enabled: bool,
) -> (Resolved<WlSurfaceId>, Resolved<ZwpKeyboardShortcutsInhibitorV1Id>) {
    let surface = focused_window_surface(state, client, 10);
    let (inhibitor, _) = client.insert_object(
        state,
        ZwpKeyboardShortcutsInhibitorV1::new(
            ZwpKeyboardShortcutsInhibitorV1Id::from(11),
            surface,
            enabled,
        ),
    );
    surface.ref_mut(state).set_shortcuts_inhibitor(inhibitor);
    (surface, inhibitor)
}
```
Every test creates `let (mut client, mut dispatcher) = test_client_and_dispatcher(7);`
so `client_saw_key` (client 7) works, and never calls `fake_focus`. Config for
each test:
```toml
[bindings]
"Super+Return" = { action = "quit" }
```
1. `an_inhibited_surface_receives_a_bound_chord` — enabled inhibitor; press 125,
   press 28, release 28: `!dispatcher.shutdown_requested()`, and the number of
   queued `ClientAction::SeatEvent { event: SeatClientEvent::KeyboardKey { key: 28, .. } }`
   for client 7 (`test_count_queued_action`) is 2 (press and release).
2. `a_disabled_inhibitor_lets_the_binding_run` — `enabled = false`: press 125, 28:
   `dispatcher.shutdown_requested()`, `!client_saw_key(&dispatcher, 28)`.
3. `an_inhibitor_on_another_surface_does_not_inhibit` — `inhibited_focus(…, true)`,
   then `focused_window_surface(…, 12)` (moves focus to surface 12, no inhibitor):
   the binding runs.
4. `vt_switch_still_works_while_inhibited` — enabled inhibitor; `press_ctrl_alt`,
   press 59: `queued_switch_vts(&dispatcher) == vec![1]`, `!client_saw_key(&dispatcher, 59)`.
5. `a_removed_inhibitor_no_longer_inhibits` — enabled inhibitor, then
   `surface.ref_mut(state).clear_shortcuts_inhibitor(inhibitor)` (what the
   inhibitor's `destroy` does): the inhibitor object still exists, the surface has
   no inhibitor, press 125, 28: `dispatcher.shutdown_requested()` and
   `!client_saw_key(&dispatcher, 28)`.
6. `a_surface_without_a_window_does_not_inhibit` — enabled inhibitor, then
   `state.destroy_window(state.window_for_root(surface).unwrap())` (what
   `xdg_toplevel.destroy` does while focus stays on the role-less surface);
   keyboard focus is unchanged: press 125, 28: `dispatcher.shutdown_requested()`.

**Done when:** `cargo build`, `cargo test` pass with no new warnings; the
existing key-path tests (`compositor_binding_swallows_key_press_and_release`,
the VT tests) pass unchanged.

**Commit** (stage only this phase's files by name; message exactly):
```
Pass compositor shortcuts to a surface that inhibits them

While the keyboard focus is a window surface with an active inhibitor,
[bindings] are skipped and their keys reach the client, so VMs and remote
desktops receive Super combinations. VT switching keeps working, and mouse
bindings are unchanged.
```

---

## Phase 3 — `toggle-shortcuts-inhibit` action

**Goal:** the user can restore and re-grant shortcuts for the focused surface;
the client gets `inactive` / `active`.

### 3a. Config (`src/config.rs`)
- `CompositorAction`: add a unit variant `ToggleShortcutsInhibit,` after
  `ToggleFullscreen,` with doc comment
  `/// Flip the keyboard-shortcuts inhibitor of the focused surface. Never inhibited.`
- `compositor_action_from_file`: add, after the `"toggle-fullscreen"` arm,
  ```rust
  "toggle-shortcuts-inhibit" => unit_action(
      description, &action, command, index, CompositorAction::ToggleShortcutsInhibit,
  ),
  ```
- `execute_action`: add an arm
  `CompositorAction::ToggleShortcutsInhibit => crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::toggle_focused(state, dispatcher),`
- In `src/seat.rs` replace `let bypasses_inhibit = false;` and its Phase 2
  comment with
  `let bypasses_inhibit = matches!(action, config::CompositorAction::ToggleShortcutsInhibit);`.

### 3b. Event delivery (`src/clients.rs`)
- `ClientAction`: add after `SessionReplaced { … }`:
  ```rust
  /// `zwp_keyboard_shortcuts_inhibitor_v1.active` / `.inactive` after a user toggle.
  ShortcutsInhibitorState {
      inhibitor: Resolved<crate::protocol_generated::ZwpKeyboardShortcutsInhibitorV1Id>,
      active: bool,
  },
  ```
- `Client::process` match, after the `SessionReplaced` arm (`:3666-3672`):
  ```rust
  ShortcutsInhibitorState { inhibitor, active } => {
      if let Some(inhibitor) = inhibitor.try_ref(state) {
          inhibitor.send_state(active, &mut dispatcher);
      }
  }
  ```
  If the compiler reports another exhaustive `match` on `ClientAction`, add the
  variant there in the style of its neighbours (`SessionReplaced`).

### 3c. `toggle_focused` in `zwp_keyboard_shortcuts_inhibitor_v1.rs`
```rust
pub(crate) fn toggle_focused(state: &mut State, dispatcher: &mut crate::runner::Dispatcher) {
    let Some(resolved) = focused_inhibitor(state) else {
        log::debug!("toggle-shortcuts-inhibit ignored; focused surface has no inhibitor");
        return;
    };
    let Some(inhibitor) = resolved.try_ref_mut(state) else { return };
    let active = !inhibitor.user_enabled();
    inhibitor.set_user_enabled(active);
    // `focused_inhibitor` returned Some, so the focus surface exists.
    if let Some(focus) = state.seat.keyboard_focus {
        if let Some(surface) = focus.surface.try_ref_mut(state) {
            surface.set_shortcuts_inhibit_denied(!active);
        }
    }
    log::info!("keyboard shortcuts inhibitor {:?} active={}", resolved, active);
    dispatcher.dispatch_to(
        resolved.client_id(),
        crate::clients::ClientAction::ShortcutsInhibitorState { inhibitor: resolved, active },
    );
}
```
The state flips immediately (so the very next key uses it); the event is sent
when the client processes the action. In this phase remove the
`#[cfg_attr(not(test), allow(dead_code))]` lines above `set_user_enabled` and
`set_shortcuts_inhibit_denied`.

### 3d. `config.toml.example`
In `[bindings]`, after the `"Super+F"` line add:
```toml
# Restore (or give back) compositor shortcuts when a VM or remote desktop grabbed them.
"Super+Shift+Escape" = { action = "toggle-shortcuts-inhibit" }
```
Update `example_config_keeps_the_daily_bindings` (`src/config.rs:3788`): insert
`("Super+Shift+Escape", CompositorAction::ToggleShortcutsInhibit),` between
`("Super+Shift+C", CompositorAction::ReloadConfig),` and
`("Super+Space", CompositorAction::ToggleFloating),` (the vector is sorted by
description: `"Super+Shift+C" < "Super+Shift+Escape" < "Super+Space"`).

### Tests
In `src/config.rs` tests:
1. `toggle_shortcuts_inhibit_parses` — `"Super+X" = { action = "toggle-shortcuts-inhibit" }`
   compiles to `CompositorAction::ToggleShortcutsInhibit`; adding `command = "x"`
   or `index = 1` fails (same as other unit actions).

In `src/seat.rs` `xdg_seat_tests` (reuse `inhibited_focus`, client 7), config:
```toml
[bindings]
"Super+Return" = { action = "quit" }
"Super+Shift+Escape" = { action = "toggle-shortcuts-inhibit" }
```
Helper in the module:
```rust
/// `active` values of every queued `ShortcutsInhibitorState` for client 7, in order.
fn queued_inhibitor_states(dispatcher: &Dispatcher) -> Vec<bool> {
    let mut states = Vec::new();
    dispatcher.test_matching_actions_for::<ClientAction, ClientId>(ClientId::from_raw(7), |action| {
        if let ClientAction::ShortcutsInhibitorState { active, .. } = action {
            states.push(*active);
        }
    });
    states
}
fn toggle_chord(state: &mut State, dispatcher: &mut Dispatcher, time: u32) {
    handle_keyboard_key(state, dispatcher, 125, 1, time);     // Super down
    handle_keyboard_key(state, dispatcher, 42, 1, time + 1);  // Shift down
    handle_keyboard_key(state, dispatcher, 1, 1, time + 2);   // Escape down → toggle
    handle_keyboard_key(state, dispatcher, 1, 0, time + 3);   // Escape up (swallowed)
    handle_keyboard_key(state, dispatcher, 42, 0, time + 4);  // Shift up
    handle_keyboard_key(state, dispatcher, 125, 0, time + 5); // Super up
}
```
(Check the closure signature of `test_matching_actions_for` against its use in
`src/clients.rs` `xwayland_client_marks`; adapt only the parameter pattern.)

2. `the_toggle_runs_while_inhibited_and_restores_bindings` — enabled inhibitor;
   `toggle_chord(…, 10)`: inhibitor `user_enabled()` is false,
   `surface.rref(state).shortcuts_inhibit_denied()` is true,
   `queued_inhibitor_states == vec![false]`, `!client_saw_key(&dispatcher, 1)`.
   Then press 125, press 28: `dispatcher.shutdown_requested()`.
3. `toggling_twice_reactivates` — enabled inhibitor; `toggle_chord(…, 10)` then
   `toggle_chord(…, 20)`: `user_enabled()` is true,
   `shortcuts_inhibit_denied()` is false,
   `queued_inhibitor_states == vec![false, true]`. Then press 125, press 28:
   `!dispatcher.shutdown_requested()` and `client_saw_key(&dispatcher, 28)`.
4. `the_toggle_without_an_inhibitor_does_nothing` — `focused_window_surface(…, 10)`
   (no inhibitor); `toggle_chord(…, 10)`: `queued_inhibitor_states` is empty,
   `!client_saw_key(&dispatcher, 1)` (the binding ran and swallowed the key),
   `shortcuts_inhibit_denied()` is false.
5. `a_recreated_inhibitor_stays_denied` — enabled inhibitor (surface 10,
   inhibitor 11); `toggle_chord(…, 10)`; then simulate the client destroying and
   re-creating it: `surface.ref_mut(state).clear_shortcuts_inhibitor(inhibitor11)`,
   then create the new one exactly as the manager does —
   `let granted = !surface.rref(state).shortcuts_inhibit_denied();` (false),
   insert `ZwpKeyboardShortcutsInhibitorV1::new(ZwpKeyboardShortcutsInhibitorV1Id::from(12), surface, granted)`
   and `set_shortcuts_inhibitor`. Press 125, press 28:
   `dispatcher.shutdown_requested()` (still not inhibited). Release 28, 125.
   `toggle_chord(…, 30)`: inhibitor 12 `user_enabled()` is true,
   `queued_inhibitor_states == vec![false, true]`. (The manager-level variant of
   this, with the real `inhibit_shortcuts` request, is Phase 1 test 10.)
6. `a_release_after_toggling_off_reaches_the_client` — enabled inhibitor;
   press 125, press 28 (forwarded: `client_saw_key(28)`, no shutdown); then press
   42, press 1 (toggle runs with Super still held, inhibitor now disabled);
   release 28: the count of queued `KeyboardKey { key: 28, .. }` events for
   client 7 is 2 (press and release both delivered), and
   `!dispatcher.shutdown_requested()` (the release does not run the binding).

In `zwp_keyboard_shortcuts_inhibit_manager_v1.rs` tests:
7. `the_state_action_sends_inactive_then_active` — create inhibitor 7, clear
   sent events (`dispatcher.test_take_queued_actions::<IoUringAction>()`), run
   `client.process(state, ClientAction::ShortcutsInhibitorState { inhibitor, active: false }, dispatcher)`
   then `active: true`: `sent()` equals `vec![(7, 1, 0, 0), (7, 0, 0, 0)]`.
8. `the_state_action_for_a_destroyed_inhibitor_sends_nothing` — destroy 7 first,
   clear sent events, then process the action: `sent()` is empty, no panic.

**Done when:** `cargo build`, `cargo test` pass with no new warnings and no
`allow(dead_code)` left in the two new files or for the new `WlSurface`
methods; `config.toml.example` loads.

**Commit** (stage only this phase's files by name; message exactly):
```
Add toggle-shortcuts-inhibit to take shortcuts back from a client

The new action flips the focused surface's inhibitor between active and
inactive and is never inhibited itself. config.toml.example binds it to
Super+Shift+Escape. A denial is remembered on the surface, so a client that
re-creates its inhibitor does not get the shortcuts back.
```

---

## Open questions (defaults are written above; change them only if answered)

- **Q1 — grant policy.** Default: auto-grant every inhibitor, no config. Alternatives:
  a `[general] shortcuts_inhibit = "auto" | "deny"` option, or start disabled and
  require the toggle to grant (mutter asks with a dialog).
- **Q2 — escape hatch.** Default: action `toggle-shortcuts-inhibit`, example chord
  `Super+Shift+Escape` (`Super+Escape` is already `quit` in the example).
- **Q3 — which bindings bypass inhibition.** Default: only VT switching and the
  toggle action. Alternative: a per-binding `inhibitable = false` field so e.g.
  workspace switching keeps working inside a VM.
- **Q4 — mouse bindings.** Default: `[mouse_bindings]` (Ctrl+drag move/resize)
  stay active while inhibited.
- **Q5 — IPC.** Default: nothing exposed. Alternative: `Window.shortcuts_inhibited`
  in IPC and a `temactl` column.
- **Q6 — toggle-off survives re-creation.** Default: a per-surface
  `shortcuts_inhibit_denied` flag; a new inhibitor on a denied surface starts
  disabled with no event. Alternative: sway's behaviour (a new inhibitor is always
  granted), which lets a client undo the user's toggle by re-creating it — a
  known hole.
