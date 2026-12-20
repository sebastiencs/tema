# hyprland-focus-grab-v1: implementation plan

## Goal

Implement `hyprland_focus_grab_manager_v1` (version 1) and `hyprland_focus_grab_v1`
(version 1) so that shells such as quickshell and AGS can open a panel or menu
that keeps keyboard and pointer input to its own surfaces, and is told
(`cleared`) when the user clicks elsewhere. tema follows Hyprland's observable
behaviour in every edge case (index decision).

Spec: `protocols/hyprland-protocols/protocols/hyprland-focus-grab-v1.xml`.

Round index: `PROTOCOLS_ROUND4_PLAN.md`. Track B order:
`SESSION_LOCK_REPLACEMENT_FIX_PLAN.md` → `LOCK_NOTIFY_PLAN.md` → this plan →
`GLOBAL_SHORTCUTS_PLAN.md`. Prerequisite: round 4 Phase 0 is committed
(generated types exist, the two interfaces are `fake_obj!` stubs), and `SESSION_LOCK_REPLACEMENT_FIX_PLAN.md` and `LOCK_NOTIFY_PLAN.md`
are done. Executor rules: `R3_EXECUTOR_RULES.md`.

Four phases, in order, one commit each, tree green after each. Every design
choice is made below. If the code does not match what this plan describes,
stop and report (`BLOCKED:`) instead of improvising. Line numbers are hints
taken at Phase 0 (`4f2f61f`) + `LOCK_NOTIFY_PLAN.md`; the quoted anchors are
the truth.

Reference behaviour (all under `~/github/Hyprland/src`):
`protocols/FocusGrab.cpp` (`start` `:47-56`, `finish` `:58-70`, `commit`
`:113-143`), `managers/SeatManager.cpp` (`refocusGrab` `:645-676`, `setGrab`
`:756-863`, `CSeatGrab::accepts/remove` `:879-891`),
`managers/input/InputManager.cpp:562-577` (pointer outside the grab, DnD
exempt) and `:928-938` (the press is sent, then a hard re-hit-test clears the
grab), `desktop/state/FocusState.cpp:238` (keyboard focus refused outside the
grab), `desktop/view/LayerSurface.cpp:211-224,434` (a layer surface that takes
the keyboard clears the grab), `managers/SessionLockManager.cpp:101` (lock
clears it), `protocols/XDGShell.cpp:978-1001` (an xdg_popup grab replaces it),
`managers/input/PointerConstraintController.cpp:167,213` (the only constraint
code that reads the grab). wlroots, sway, jay, mutter and smithay do not
implement this protocol.

### How to apply the edits

Each edit below names a file, then gives a **Find** block and a **Replace with**
block. Find the Find text exactly (it occurs exactly once in that file; if it
does not, STOP), and replace it with the Replace text. A **Create** block is the
full content of a new file. Copy every block verbatim. Run `cargo fmt` at the
end of each phase (the blocks are already formatted, so it should change
nothing in them).

"No warning" below always means both `cargo build 2>&1 | grep -c '^warning'`
and `cargo test --no-run 2>&1 | grep -c '^warning'` print `0`.

---

## Generated names (from Phase 0, in `src/protocol_generated.rs`)

- Ids: `HyprlandFocusGrabManagerV1Id`, `HyprlandFocusGrabV1Id`.
- `hyprland_focus_grab_manager_v1::Request::{CreateGrab { grab: HyprlandFocusGrabV1Id }, Destroy}`.
  Wire opcodes: `create_grab` = 0 (one `new_id` arg), `destroy` = 1.
- `hyprland_focus_grab_v1::Request::{AddSurface { surface: WlSurfaceId }, RemoveSurface { surface: WlSurfaceId }, Commit, Destroy}`.
  Wire opcodes: `add_surface` = 0, `remove_surface` = 1, `commit` = 2, `destroy` = 3.
- `hyprland_focus_grab_v1::Event::Cleared` (opcode 0, no args).
- `INTERFACE_VERSION` is 1 for both. Neither interface has an `error` enum.
- Phase 0 stub lines in `src/wayland_objects/mod.rs`:
  `{ hyprland_focus_grab_manager_v1, HyprlandFocusGrabManagerV1 },` and
  `{ hyprland_focus_grab_v1, HyprlandFocusGrabV1 },`.

These were checked against the Phase 0 commit. If one differs or is missing, stop.

---

## Decisions (settled, do not revisit)

**Seat and where the state lives**
- The grab acts on **seat0 only** (index decision). Other seats keep their
  normal focus rules and may focus anything, including whitelisted surfaces;
  an xdg_popup grab on another seat does not touch seat0's focus grab.
- The committed whitelist of the active grab lives on the seat:
  `SeatState::focus_grab: Option<FocusGrabState>` (`src/seat.rs`), with
  `FocusGrabState { grab: Resolved<HyprlandFocusGrabV1Id>, surfaces: Vec<Resolved<WlSurfaceId>> }`
  in the new module `src/input/focus_grab.rs`. Only seat0's field is ever set,
  so every input path reads `state.seats[seat].focus_grab` generically and other
  seats see `None`. The input path never touches the client-owned grab object.
- Invariant: a grab is **active** exactly when seat0's `focus_grab` names it,
  and then its whitelist is not empty. A grab that is not active is **inert**:
  it has no committed whitelist and affects nothing.

**Double buffering (spec: "Does not take effect until commit is called")**
- `add_surface` / `remove_surface` only queue a `PendingChange { surface, add }`
  on the grab object. At most one entry per surface: a new request for the same
  surface replaces the old entry (the last request wins). `commit` applies them
  in order: add = push if absent and the surface still exists ("duplicate
  additions are ignored"), remove = drop if present. An inert grab starts from
  an empty whitelist. (Hyprland's state machine gives the same result except
  for remove-then-add of a committed surface, which it treats as remove; tema
  keeps the surface, the sequential reading of the spec.)
- An unknown `wl_surface` id disconnects the client (`resolve_or_disconnect`,
  the usual invalid-object rule). Ids are per client, so every whitelisted
  surface belongs to the grab's client.

**Start and end of a grab**
- `commit` that makes the whitelist go from empty to non-empty starts the grab.
  The **newest grab wins** (Hyprland `setGrab` replaces the previous grab and
  runs its `onEnd`): another active focus grab, of any client, ends with
  `cleared`, and an active xdg_popup grab on seat0 is dismissed.
- `commit` that leaves the whitelist empty ends the grab and sends `cleared`
  (Hyprland `FocusGrab.cpp:141` `finish(true)`), even though the client emptied
  it itself. An unchanged whitelist does nothing.
- `destroy` of an active grab ends it **without** `cleared` (Hyprland
  `finish(false)`). Client disconnect: same. Destroying the manager leaves its
  grabs working (spec).
- **Commit while the session is locked** (Hyprland `SeatManager.cpp:756-759`
  refuses the grab silently): the grab stays inert, nothing is stored on seat0
  and **no `cleared` is sent**. The queued changes are consumed by that commit.
  Unlike Hyprland (whose object then believes it is active and never re-arms,
  `FocusGrab.cpp:47-51`), a later commit that adds a surface, after the unlock,
  activates it normally. A bare commit after the unlock does nothing, as in
  Hyprland.
- Every end with `cleared` also drops the grab's uncommitted changes
  (Hyprland `finish` clears `m_surfaces`, `FocusGrab.cpp:66`), so a stale queued
  `add_surface` cannot re-activate the grab on the client's next bare commit.
  This is done synchronously in `focus_grab::end` through
  `HyprlandFocusGrabV1::clear_pending`, skipped when the object is the one
  currently handling a request (`state.objects.is_grabbed`), which only happens
  when that request is its own `commit`, which already took the changes.
- `cleared` is sent through `ClientAction::FocusGrabCleared { grab }` (model:
  `ShortcutsInhibitorState`). When the client processes it, the event is skipped
  if the object is gone or if that grab is active again (a commit the client
  sent before it saw the clear re-activated it), so a client never receives
  `cleared` for a grab that is in effect.

**Keyboard** (spec: keyboard events go to the client; a compositor-picked
whitelisted surface is entered if none is)
- While a grab is active, seat0's keyboard focus is always a whitelisted surface
  (Hyprland `FocusState.cpp:238` refuses any other). This is enforced in
  `normalize_keyboard_focus_with_snapshot` (`src/input/focus.rs`), which every
  focus change goes through: a requested focus is kept when whitelisted;
  otherwise the current focus is kept when whitelisted; otherwise the first
  whitelisted surface (commit order) that still exists gets focus. Compositor
  focus actions and newly mapped windows therefore cannot take focus from the
  grab. A whitelisted surface that exists but is not mapped can still be picked
  (Hyprland too); only destruction removes it from the whitelist.
- On activation, keyboard (and pointer) focus go to the whitelisted surface
  under the pointer, else to the first whitelisted surface (Hyprland
  `refocusGrab`). On a later commit the current keyboard focus is kept when
  still whitelisted (Hyprland `refocusKeyboard`), so removing the focused
  surface moves focus to another whitelisted surface on that commit (spec
  sentence on `remove_surface`).
- Compositor key bindings keep running while a grab is active (Hyprland checks
  binds before the seat grab). VT switching too. Keyboard-shortcuts-inhibit is
  unchanged: it applies when the focused (whitelisted) surface has an inhibitor.

**Pointer** (spec: events inside whitelisted surfaces pass, events outside
clear the grab)
- "Inside" means the picked surface **is** a whitelisted surface. Its
  subsurfaces and popups are outside, exactly like Hyprland (`CSeatGrab::accepts`
  compares the surface itself). A client whitelists popup surfaces explicitly.
- **Motion outside** the whitelist (Hyprland `InputManager.cpp:562-577`, the
  non-hard branch): seat0's pointer focus stays on the last whitelisted surface
  it had, and motion keeps going to it with surface-local coordinates outside
  the surface. If the pointer focus is not whitelisted (activation, or it was
  removed), the first whitelisted surface gets it. So while a grab is active the
  pointer focus is always a whitelisted surface. Scroll and gestures follow
  pointer focus, so they reach it too. The grab is not cleared by motion.
  Implemented by `focus_grab::pointer_focus_within_grab`, called in
  `refresh_pointer_focus_at` right after the xdg_popup filter.
- **The grab's focused window** (Phase 2): Hyprland keeps a focused window
  (`Desktop::focusState()->window()`) apart from the seat's keyboard focus, and
  the grab only moves the latter (`SeatManager.cpp:645-676` `refocusGrab` calls
  `setKeyboardFocus`). `rawWindowFocus` sets the focused window before the grab
  refuses the surface (`FocusState.cpp:186`, then `:238`), so compositor focus
  requests still move it. tema mirrors it in `FocusGrabState::window`: at
  activation the most recent managed window of seat0's focus history (carried
  over from a grab this one replaces); then every keyboard focus request that
  names a managed window outside the whitelist
  (`note_keyboard_focus_request`, called at the top of
  `set_keyboard_focus_with_snapshot`, before normalization), and every press
  inside the whitelist on another window (below). Requests for whitelisted
  surfaces are the grab's own refocus and leave it alone. tema has no
  follow-mouse; it behaves like Hyprland with `input:follow_mouse` 0/2, where
  hovering does not move the focused window.
- **Press outside** (Hyprland `processMouseDownNormal`,
  `InputManager.cpp:890-899` and `:934-938`; `classify_press`), decided on the
  real scene pick (`scene_pick_for_pointer`), not on the substituted pointer
  focus. Hyprland first checks the window under the pointer (`windowAt`, which
  looks through layer surfaces; tema `pick::window_root_at`):
  - **another window** (a managed window other than the grab's focused window,
    pointer not locked or confined): Hyprland calls `refocus()`
    (`:893-898`, `:1842-1844`), and `mouseMoveUnified(refocus = true)` ends the
    grab before anything is delivered (`:562-564`, `setGrab(nullptr)`); the
    press then goes to the new pointer focus (`:928`). tema
    (`GrabPress::EndBefore`): `end_for_press` (`cleared`, pointer refresh,
    keyboard to the clicked surface) runs, then the press is delivered to what
    is under the pointer, and `last_pointer_press` is set to that surface so its
    serial is valid there. The release goes there too.
  - **anything else** (the desktop, a layer surface with no window under it,
    the grab's focused window, or a constrained pointer): the press is
    delivered to the whitelisted pointer focus first, then the grab ends
    (`:934-938`, hard re-hit-test). tema (`GrabPress::EndAfter`): delivery,
    then `end_for_press` (pointer enters what is under it, keyboard moves to it
    or stays where it is through `keep_or_restore_keyboard_focus`). The
    release goes to the new pointer focus, as in Hyprland.
  - A press **inside** the whitelist keeps the grab; when a window other than
    the focused one is under the pointer, Hyprland's `refocus()` makes it the
    focused window (`:684-686`, `rawWindowFocus`), and so does tema.
  - `input:follow_mouse = 3` and `input:swallow_focus_click` have no tema
    equivalent (Hyprland defaults: 1 and false).
- **Bindings first**: the press is classified before
  `apply_pointer_press_keyboard_focus` (whose focus request would otherwise move
  the grab's focused window first), but acted on only after the decoration
  action and the `[mouse_bindings]` block of `handle_pointer_button_at`, so a
  press that starts a pointer binding (Super+click move/resize) or a decoration
  action returns before it and keeps the grab, as a consumed Hyprland bind
  returns before `:890` (`InputManager.cpp:857-858`). A press while a
  drag-and-drop or an interactive move/resize runs never reaches it either.
  Test: `a_pointer_binding_press_outside_the_focus_grab_keeps_it`.
- **Drag-and-drop is exempt** (Hyprland `:562` `!PROTO::data->dndActive()`):
  DnD targets are picked by `refresh_drag_focus` through
  `surface_focus_pick_at_excluding`, which this plan does not filter, and motion
  during a drag does not call `refresh_pointer_focus_at`. `focus_grab::refocus`
  also does nothing during a drag. `wp_pointer_warp_v1` is not filtered either
  (Hyprland neither). Test: `drag_and_drop_targets_ignore_the_whitelist`.
- **Refocus points** (Phase 3): Hyprland's `refocus()` ends the grab whenever
  the surface under the pointer is not whitelisted (`InputManager.cpp:562-564`
  with `refocus == true`); motion and `simulateMouseMovement` do not
  (`pointerOnly` / `refocus == false`). tema's equivalent is
  `focus_grab::refocus` (end with `cleared`, refresh the pointer; the caller
  handles the keyboard). Hyprland calls `refocus()` while a grab can be active:
  - when its focused window unmaps and no candidate is left to focus
    (`Window.cpp:1704-1739`: `wasLastWindow`, no candidate, empty workspace).
    tema: `focused_window_close` also names seat0 when the closing window is
    the grab's focused window, and `focus_after_focused_window_close` calls
    `window_closed_without_successor` when it finds no candidate. When it finds
    one, the request for it moves the grab's focused window (Hyprland
    `fullWindowFocus(candidate)`);
  - when a layer surface that had the seat's keyboard or pointer focus unmaps
    or is destroyed (`LayerSurface.cpp:142-144`, `:289-300`, then
    `refocusLastWindow`, `InputManager.cpp:1853-1903`): unless the focused
    window is on a visible workspace of that output, no exclusive layer surface
    is mapped and no top/overlay layer surface other than an on-demand one is
    under the pointer. tema: `layer_unmapped`, queued as the `LayerUnmapped`
    post-action from `apply_commit` (unmap) and `destroy_impl`;
  - **not** on window map (`mapWindow` calls `fullWindowFocus`, refused by the
    grab, which only moves the focused window) nor on a regular workspace switch
    (`Monitor.cpp:1379-1399`: `fullWindowFocus` and `simulateMouseMovement`). tema
    does the same: a new window's focus request and a workspace switch's focus
    request only move the grab's focused window.
  - Other Hyprland callers have no tema counterpart: special workspaces
    (`Monitor.cpp:1486,1522,1596`), the X11 configure request of a tiled
    window (`Window.cpp:979`), monitor hotplug cursor warp
    (`MonitorState.cpp:85-102`), `input:focus_on_close` / held-button refocus
    (`InputManager.cpp:764,836`), tablets and touch. The session lock calls
    (`SessionLockManager.cpp:84,236`) are covered by the lock rule below.
- Touch and tablets: tema has no `wl_touch` and no tablet support; nothing to do.
- **Pointer constraints**: nothing is suspended or blocked because a grab is
  active. Hyprland reads the grab only in
  `PointerConstraintController.cpp:167` (constraint *suspension* must not
  preserve pointer focus while a grab exists) and `:213` (a *window-rule*
  confinement only re-targets a surface the grab accepts). tema has neither
  constraint suspension nor window-rule confinement, so there is nothing to
  replicate. Constraints follow pointer focus as always: a lock or confinement
  on a whitelisted surface keeps working; one on another surface ends when the
  grab moves the pointer focus away (`release_pointer_lock_unless_surface` in
  `refresh_pointer_focus_at`), and `maybe_activate_pointer_lock/confine` run at
  the end of every pointer refresh, so no explicit recheck is needed when a
  grab ends.

**After a grab ends by itself** (client emptied it or destroyed it)
- The pointer focus is refreshed (it may enter any surface again) and
  `keep_or_restore_keyboard_focus` runs: the current keyboard focus stays when
  it is still usable, otherwise the most recent usable window gets it. Hyprland
  refocuses by its `follow_mouse` policy; tema keeps its own focus policy.
- Ends caused by a press outside move focus as described above. Ends caused by
  another grab, a session lock, a layer surface, a destroyed surface or a client
  disconnect do not refocus here: the new owner or the existing destroy /
  disconnect path sets focus itself (each ends in a focus change, so pointer
  constraints are re-evaluated there). Ends caused by a refocus point refresh
  the pointer; the closing-window path then clears the keyboard (tema's normal
  close with nothing left), the layer path keeps or restores it.

**Interplay**
- **xdg_popup grab** (`begin_popup_grab`, `src/seat.rs`): starting one on seat0
  ends an active focus grab with `cleared`; activating a focus grab dismisses an
  xdg_popup grab (`popup_done` through `ClientAction::DismissPopupGrab`). Newest
  wins both ways, as in Hyprland, where both are `CSeatGrab`s.
- **Session lock**: the lock always wins. `release_seat_input` (run for every
  seat when a lock is accepted, `gate_for_session_lock`) ends the grab with
  `cleared` (Hyprland `SessionLockManager.cpp:101`). A commit while locked stays
  inert (above).
- **Layer surfaces** (Hyprland `LayerSurface.cpp:211-224` and `:434`), in
  `ZwlrLayerSurfaceV1::apply_commit`: when a layer surface **maps** with
  `exclusive` keyboard interactivity, or with `on_demand` while seat0 has no
  active pointer lock or confinement, or when a mapped layer surface **turns**
  `exclusive`, seat0's grab ends with `cleared` unless that layer surface is
  whitelisted. A layer surface that was already mapped (exclusive or not) when
  the grab started does not end it, and the grab keeps keyboard focus over it,
  as in Hyprland. Layer surfaces with interactivity `none` never end it.
- **Workspace switch**, **VT switch** (session pause), **output hotplug**: the
  grab is not touched (Hyprland neither, see "Refocus points"). Keyboard focus
  stays in the whitelist.
- **Xwayland**: X windows' `wl_surface`s belong to the Xwayland client, so they
  can never be whitelisted. They cannot get keyboard focus while a grab is
  active, and a click on one clears the grab. X focus follows seat0 as today.
- **Input method / virtual keyboard**: keys still go to the focused (whitelisted)
  surface through the existing paths. Nothing to do.

**Surface destroyed** (spec: "treated the same as an explicit call to remove_surface")
- The destroyed surface leaves the committed whitelist at once (Hyprland
  `eraseSurface` commits the removal immediately). If the whitelist becomes
  empty, the grab ends with `cleared`. Focus is not moved there: the existing
  `ClearFocusAfterDestroy` post-action refocuses after the surface is gone, and
  its `set_keyboard_focus` keeps focus inside the whitelist. A pending addition
  of a destroyed surface is dropped at commit (`Resolved` ids are generational,
  so a stale entry never aliases a new surface).

**Security context**: the manager is hidden from sandboxed clients (index
decision). Hidden is tema's default; this plan only adds an assertion to the
hidden-globals test.

**Not done**: no IPC, no config option, no permission prompt (Hyprland has none
for this protocol).

### Spec sentence → where it is handled

| Spec text | Handled by |
|---|---|
| manager `destroy`: "doesn't destroy existing focus grab objects" | Phase 1, manager `Destroy`; test `destroying_the_manager_keeps_grabs` |
| "restricts input focus … as long as the focus grab object exists and has at least one comitted surface" | Phase 1 `commit` / `grab_destroyed`; Phase 2 routing |
| "Mouse and touch events inside a whitelisted surface will be passed … normally" | Phase 2; test `a_press_inside_keeps_the_grab` |
| "events outside of a whitelisted surface will clear the grab object" | Phase 2: a press outside clears, before or after its delivery as in Hyprland (motion stays on the whitelisted surface); Phase 3 refocus points; tests `a_press_on_another_window_clears_first_and_reaches_it`, `a_press_on_the_focused_window_reaches_the_whitelisted_surface_then_clears`, `a_press_on_the_desktop_reaches_the_whitelisted_surface_then_clears`, `motion_outside_stays_on_the_whitelisted_surface` |
| "Keyboard events will be passed to the client and a compositor-picked surface … will receive a wl_keyboard::enter" | Phase 2 normalization + `refocus_inside`; tests `activation_*`, `keyboard_focus_cannot_leave_the_whitelist` |
| "the compositor will clear the whitelist, rendering the grab inert and sending the cleared event" | `end(…, notify = true)` takes the whitelist off seat0 and drops pending changes |
| "The same will happen if another focus grab or similar action is started" | Phase 1 newest-wins; Phase 3 xdg_popup grab, lock, layer surfaces |
| `add_surface`: "Destroying the surface is treated the same as … remove_surface" | Phase 1 `forget_destroyed_surface`; tests `destroying_a_whitelisted_surface_removes_it_at_once`, `destroying_the_focused_whitelisted_surface_refocuses_inside` |
| `add_surface`: "duplicate additions are ignored" | Phase 1 `commit`; test `duplicate_additions_are_ignored` |
| `add_surface`/`remove_surface`: "Does not take effect until commit is called" | Phase 1 pending list; test `add_surface_takes_effect_on_commit` |
| `remove_surface`: "If the grab was active and the removed surface was entered by the keyboard, another surface will be entered on commit" | Phase 2 `refocus_inside`; test `removing_the_focused_surface_moves_keyboard_focus_on_commit` |
| `commit`: "If the list previously had no entries and now has at least one, the grab will start. If it previously had entries and now has none, the grab will become inert." | Phase 1 `commit`; tests `add_surface_takes_effect_on_commit`, `removing_the_last_surface_ends_the_grab_with_cleared` |
| `destroy`: "Destroy the grab object and remove the grab if active" | Phase 1/2 `Destroy` arm; tests `destroying_the_active_grab_ends_it_without_cleared`, `destroying_the_grab_lets_the_pointer_in_again` |
| `cleared`: "Sent when an active grab is cancelled by the compositor, regardless of cause" | `queue_cleared` + `send_cleared`; test `the_cleared_action_sends_the_event_only_to_an_inactive_grab` |

---

## What already exists (reuse, do not rebuild)

- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`,
  `src/wayland_objects/zwp_keyboard_shortcuts_inhibit_manager_v1.rs` (test
  helpers `dispatch`, `closed`, `sent`).
- Event sent from outside a request: `ClientAction::ShortcutsInhibitorState`
  (variant in `src/clients.rs` ~1164, arm in `Client::process` ~4444).
- The xdg_popup grab: `SeatState::popup_grab` (`src/seat.rs` ~428),
  `start_popup_grab` / `dismiss_popup_grab` (~1748, ~1776), `begin_popup_grab`
  (~2951), its pointer filter in `refresh_pointer_focus_at`
  (`src/input/focus.rs` ~835).
- Keyboard focus: `normalize_keyboard_focus_with_snapshot` (`src/input/focus.rs`
  ~1118), `keep_or_restore_keyboard_focus` (~348), `set_keyboard_focus`.
- Pointer: `refresh_pointer_focus_at` (`src/input/focus.rs` ~818; it sends
  enter/leave/motion from `SurfaceFocusPick::rect`), `scene_pick_for_pointer`
  (`src/input/pick.rs`), `State::surface_scene_origin` (`src/state.rs` ~3949),
  `WlSurface::render_state_at` (the same rectangle the pick uses).
- Button path: `handle_pointer_button_at` (`src/seat.rs` ~1941): decoration
  action, `apply_pointer_press_keyboard_focus`, `[mouse_bindings]`, then the
  dispatch to the pointer focus.
- Lock gate: `release_seat_input` (`src/seat.rs` ~2185), called by
  `gate_for_session_lock` (~2158) when a lock is accepted.
- Layer commits: `ZwlrLayerSurfaceV1::apply_commit`
  (`src/wayland_objects/zwlr_layer_surface_v1.rs` ~668: `was_mapped`,
  `was_keyboard_interactivity`, `capture.map`).
- Surface destruction: `WlSurface::delete_self` (`src/wayland_objects/wl_surface.rs`
  ~4428), which queues `PostWlSurface::ClearFocusAfterDestroy`.
- Test helpers: `state_for_tests`, `test_client_and_dispatcher`,
  `insert_window`, `test_output_drm0_wh` (`src/test_support.rs`),
  `WlSurface::test_map`, `State::assign_root_surface_to_workspace`,
  `State::managed_window_mut`, the floating stack of a workspace layout
  (pattern: `src/input/pick.rs` test `scene_pick_prefers_topmost_managed_root_from_scene_order`),
  `crate::seats::create_seat`, the pointer-lock fixture `prepare` in
  `src/input/pointer_lock.rs` tests, and the layer map test
  `mapping_an_exclusive_overlay_refreshes_focus_while_its_layer_surface_is_grabbed`
  in `src/wayland_objects/zwlr_layer_surface_v1.rs`.

---

## Phase 1: objects, global, whitelist bookkeeping

**Goal:** the global is advertised; grabs can be created, filled, committed and
destroyed; the active whitelist is tracked on seat0 with the newest-wins, lock
and surface-destroy rules; `cleared` is delivered and drops pending changes.
Input routing is not changed yet (Phase 2).

### 1a. New module `src/input/focus_grab.rs`

Create `src/input/focus_grab.rs`:
```rust
//! `hyprland_focus_grab_v1` on seat0: the committed whitelist of the active grab.
//!
//! The protocol names no seat, so only seat0 ever holds a grab. At most one grab
//! is active: the newest activation wins and the previous one gets `cleared`.
//! The whitelist lives here, on the seat, so the input path never has to reach
//! the client-owned grab object.

use crate::{
    clients::{ClientAction, Resolved},
    protocol_generated::{HyprlandFocusGrabV1Id, WlSurfaceId},
    runner::Dispatcher,
    seat::SeatState,
    seats::SeatId,
    state::State,
};

/// The active focus grab of a seat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FocusGrabState {
    pub(crate) grab: Resolved<HyprlandFocusGrabV1Id>,
    /// Committed whitelist, in the order the surfaces were first committed. Never empty.
    pub(crate) surfaces: Vec<Resolved<WlSurfaceId>>,
}

/// One `add_surface` (`add == true`) or `remove_surface`, waiting for `commit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingChange {
    pub(crate) surface: Resolved<WlSurfaceId>,
    pub(crate) add: bool,
}

impl SeatState {
    /// The grab object whose whitelist is active on this seat.
    pub(crate) fn focus_grab_owner(&self) -> Option<Resolved<HyprlandFocusGrabV1Id>> {
        self.focus_grab.as_ref().map(|grab| grab.grab)
    }

    /// Whitelist of the active grab; empty when there is none.
    pub(crate) fn focus_grab_surfaces(&self) -> &[Resolved<WlSurfaceId>] {
        self.focus_grab
            .as_ref()
            .map_or(&[], |grab| grab.surfaces.as_slice())
    }
}

/// `hyprland_focus_grab_v1.commit`: apply `changes` (in request order) to the
/// whitelist `grab` has on seat0.
///
/// An inactive grab starts from an empty whitelist. A whitelist that becomes
/// non-empty activates the grab (ending any other one, with `cleared`); one that
/// becomes empty ends it, with `cleared` (Hyprland does the same). An unchanged
/// whitelist does nothing. While the session is locked a grab never activates
/// and nothing is sent (Hyprland's `setGrab` refuses it silently).
pub(crate) fn commit(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    grab: Resolved<HyprlandFocusGrabV1Id>,
    changes: Vec<PendingChange>,
) {
    let seat = SeatId::SEAT0;
    let was_active = state.seats[seat].focus_grab_owner() == Some(grab);
    let old =
        if was_active { state.seats[seat].focus_grab_surfaces().to_vec() } else { Vec::new() };
    let mut surfaces = old.clone();
    for change in changes {
        if !change.add {
            surfaces.retain(|surface| *surface != change.surface);
        } else if change.surface.exists(state) && !surfaces.contains(&change.surface) {
            surfaces.push(change.surface);
        }
    }
    if surfaces == old {
        return;
    }
    if surfaces.is_empty() {
        // `old` was not empty, so this grab was the active one.
        end(state, dispatcher, seat, true);
        return;
    }
    if state.session_lock.input_gated() {
        // The grab stays inert: nothing is stored on the seat and no `cleared`
        // is sent. A later commit that adds a surface activates it.
        log::info!("focus grab {:?} ignored while the session is locked", grab);
        return;
    }
    if !was_active {
        end(state, dispatcher, seat, true);
    }
    log::info!("focus grab {:?} active surfaces={:?}", grab, surfaces);
    state.seats[seat].focus_grab = Some(FocusGrabState { grab, surfaces });
}

/// End `seat`'s active grab, if any. `notify` queues `cleared` for it and drops
/// its uncommitted changes, like Hyprland's `finish`. Focus is not moved.
/// Returns whether a grab ended.
pub(crate) fn end(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    notify: bool,
) -> bool {
    let Some(ended) = state.seats[seat].focus_grab.take() else {
        return false;
    };
    log::info!("focus grab {:?} ended notify={}", ended.grab, notify);
    if notify {
        // During its own request handler the object is grabbed; it has no
        // pending changes then (`commit` took them).
        if !state.objects.is_grabbed(ended.grab.object_id()) {
            if let Some(object) = ended.grab.try_ref_mut(state) {
                object.clear_pending();
            }
        }
        queue_cleared(dispatcher, ended.grab);
    }
    true
}

/// `grab` is going away (its `destroy` request or its client disconnecting):
/// end it without `cleared`. Returns whether it was the active grab.
pub(crate) fn grab_destroyed(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    grab: Resolved<HyprlandFocusGrabV1Id>,
) -> bool {
    if state.seats[SeatId::SEAT0].focus_grab_owner() != Some(grab) {
        return false;
    }
    end(state, dispatcher, SeatId::SEAT0, false)
}

/// `surface` is being destroyed. The spec treats this as `remove_surface`, and
/// tema applies that removal at once, like Hyprland. Focus is not moved here:
/// the surface-destroy path refocuses once the surface is gone.
pub(crate) fn forget_destroyed_surface(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    surface: Resolved<WlSurfaceId>,
) {
    let seat = SeatId::SEAT0;
    let Some(grab) = state.seats[seat].focus_grab.as_mut() else {
        return;
    };
    let before = grab.surfaces.len();
    grab.surfaces.retain(|candidate| *candidate != surface);
    if grab.surfaces.len() == before || !grab.surfaces.is_empty() {
        return;
    }
    end(state, dispatcher, seat, true);
}

fn queue_cleared(dispatcher: &mut Dispatcher, grab: Resolved<HyprlandFocusGrabV1Id>) {
    dispatcher.dispatch_to(grab.client_id(), ClientAction::FocusGrabCleared { grab });
}
```

File: `src/input/mod.rs`

Find:
```rust
pub(crate) mod focus;
```
Replace with:
```rust
pub(crate) mod focus;
pub(crate) mod focus_grab;
```

### 1b. Seat field (`src/seat.rs`)

File: `src/seat.rs`

Find:
```rust
    popup_grab: Option<PopupGrabState>,
    pub(crate) pointer_interactive_grab: Option<ActiveGrabState>,
```
Replace with:
```rust
    popup_grab: Option<PopupGrabState>,
    /// `hyprland_focus_grab_v1` whitelist; only seat0 ever has one.
    pub(crate) focus_grab: Option<crate::input::focus_grab::FocusGrabState>,
    pub(crate) pointer_interactive_grab: Option<ActiveGrabState>,
```

Find:
```rust
            popup_grab: None,
            pointer_interactive_grab: None,
```
Replace with:
```rust
            popup_grab: None,
            focus_grab: None,
            pointer_interactive_grab: None,
```

Do **not** touch `clear_device_state` or `remove_client`: the grab object's
`on_client_disconnect` ends the grab, and device removal must not end it
silently.

### 1c. Grab object `src/wayland_objects/hyprland_focus_grab_v1.rs`

Create `src/wayland_objects/hyprland_focus_grab_v1.rs`:
```rust
//! `hyprland_focus_grab_v1`: one client-owned whitelist. Its committed state lives
//! on seat0 (`crate::input::focus_grab`) while the grab is active.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    input::focus_grab::PendingChange,
    object::{Object, Parser, RequestResult},
    protocol_generated::{hyprland_focus_grab_v1, HyprlandFocusGrabV1Id, WaylandId, WlSurfaceId},
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct HyprlandFocusGrabV1 {
    id: HyprlandFocusGrabV1Id,
    /// `add_surface` / `remove_surface` since the last `commit`, at most one
    /// entry per surface: the last request for a surface wins.
    pending: Vec<PendingChange>,
}

impl HyprlandFocusGrabV1 {
    pub(crate) fn new(id: HyprlandFocusGrabV1Id) -> Self {
        Self { id, pending: Vec::new() }
    }

    /// Only tests read it.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> &[PendingChange] {
        &self.pending
    }

    /// The compositor ended this grab: drop what was not committed (Hyprland
    /// `CFocusGrab::finish` clears its surface list).
    pub(crate) fn clear_pending(&mut self) {
        self.pending.clear();
    }

    fn queue(&mut self, surface: Resolved<WlSurfaceId>, add: bool) {
        self.pending.retain(|change| change.surface != surface);
        self.pending.push(PendingChange { surface, add });
    }
}

/// `cleared`, from `ClientAction::FocusGrabCleared`. Skipped when the object is
/// gone, or when a commit processed after the clear made it active again.
pub(crate) fn send_cleared(
    grab: Resolved<HyprlandFocusGrabV1Id>,
    state: &State,
    dispatcher: &mut ClientDispatcher,
) {
    if state.seats.seat0.focus_grab_owner() == Some(grab) {
        return;
    }
    let Some(object) = grab.try_ref(state) else {
        return;
    };
    object.send_event(hyprland_focus_grab_v1::Event::Cleared, dispatcher);
}

impl Object for HyprlandFocusGrabV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use hyprland_focus_grab_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            AddSurface { surface } => {
                let surface =
                    client.resolve_or_disconnect(WlSurfaceId::from(surface), state, dispatcher)?;
                self.queue(surface, true);
            }
            RemoveSurface { surface } => {
                let surface =
                    client.resolve_or_disconnect(WlSurfaceId::from(surface), state, dispatcher)?;
                self.queue(surface, false);
            }
            Commit => {
                let changes = std::mem::take(&mut self.pending);
                if let Some(grab) = client.resolve(self.id, state) {
                    crate::input::focus_grab::commit(state, dispatcher, grab, changes);
                }
            }
            Destroy => {
                if let Some(grab) = client.resolve(self.id, state) {
                    crate::input::focus_grab::grab_destroyed(state, dispatcher, grab);
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(grab) = client.resolve(self.id, state) {
            crate::input::focus_grab::grab_destroyed(state, dispatcher, grab);
        }
    }
}
```

### 1d. Manager and global `src/wayland_objects/hyprland_focus_grab_manager_v1.rs` (with the Phase 1 tests)

Create `src/wayland_objects/hyprland_focus_grab_manager_v1.rs`:
```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_focus_grab_manager_v1, Constants, HyprlandFocusGrabManagerV1Id,
        HyprlandFocusGrabV1Id, NewId, WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{hyprland_focus_grab_v1::HyprlandFocusGrabV1, wl_display::WlDisplay},
};

/// Hidden from sandboxed clients (not in `SANDBOX_ALLOWED_INTERFACES`), like Hyprland.
#[derive(Debug)]
pub struct HyprlandFocusGrabManagerV1Global;

impl HyprlandFocusGrabManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandFocusGrabManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (HyprlandFocusGrabManagerV1::INTERFACE_NAME, HyprlandFocusGrabManagerV1::INTERFACE_VERSION)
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
            HyprlandFocusGrabManagerV1 { id: HyprlandFocusGrabManagerV1Id::from(id) },
        );
    }
}

#[derive(Debug)]
pub struct HyprlandFocusGrabManagerV1 {
    id: HyprlandFocusGrabManagerV1Id,
}

impl Object for HyprlandFocusGrabManagerV1 {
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
        use hyprland_focus_grab_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreateGrab { grab } => {
                client.insert_object(
                    state,
                    HyprlandFocusGrabV1::new(HyprlandFocusGrabV1Id::from(grab)),
                );
            }
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{
            Arguments, Client, ClientAction, ClientId, ClientManagerAction, RawRequest, Resolved,
        },
        globals::{Global, Globals},
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            Constants, ExtSessionLockV1Id, HyprlandFocusGrabManagerV1Id, HyprlandFocusGrabV1Id,
            NewId, WlSurfaceId,
        },
        runner::{Dispatcher, Model},
        session_lock::PreLockFocus,
        state::{ObjectId, OutputId, State},
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{hyprland_focus_grab_v1::HyprlandFocusGrabV1, wl_surface::WlSurface},
    };

    use super::{HyprlandFocusGrabManagerV1, HyprlandFocusGrabManagerV1Global};

    const ADD_SURFACE: u16 = 0;
    const REMOVE_SURFACE: u16 = 1;
    const COMMIT: u16 = 2;
    const DESTROY: u16 = 3;

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        /// `wl_surface` 5.
        first: Resolved<WlSurfaceId>,
        /// `wl_surface` 8.
        second: Resolved<WlSurfaceId>,
        manager: Resolved<HyprlandFocusGrabManagerV1Id>,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (first, _) = client
            .insert_object(&mut state, WlSurface::new(WlSurfaceId::from(5), client.client_id(), 6));
        let (second, _) = client
            .insert_object(&mut state, WlSurface::new(WlSurfaceId::from(8), client.client_id(), 6));
        let (manager, _) = client.insert_object(
            &mut state,
            HyprlandFocusGrabManagerV1 { id: HyprlandFocusGrabManagerV1Id::from(6) },
        );
        Fixture { state, client, dispatcher, first, second, manager }
    }

    fn request(object_id: u32, request_id: u16, words: &[u32]) -> RawRequest<'static> {
        RawRequest {
            object_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        }
    }

    fn dispatch(
        fixture: &mut Fixture,
        object: ObjectId,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = request(wire_id, request_id, words);
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        let result = fixture.state.objects.grab(object).on(
            &mut fixture.client,
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        );
        client_dispatcher.drain_post_actions(&mut fixture.client, &mut fixture.state);
        result
    }

    /// `create_grab(id)` on the manager (object 6).
    fn create(fixture: &mut Fixture, id: u32) {
        let manager = fixture.manager.object_id();
        dispatch(fixture, manager, 6, 0, &[id]).unwrap();
    }

    fn grab(fixture: &Fixture, id: u32) -> Resolved<HyprlandFocusGrabV1Id> {
        fixture
            .client
            .resolve(HyprlandFocusGrabV1Id::from(id), &fixture.state)
            .unwrap()
    }

    /// One request on grab `id`.
    fn on_grab(fixture: &mut Fixture, id: u32, request_id: u16, words: &[u32]) -> RequestResult {
        let object = grab(fixture, id).object_id();
        dispatch(fixture, object, id, request_id, words)
    }

    fn whitelist(fixture: &Fixture) -> Vec<Resolved<WlSurfaceId>> {
        fixture.state.seats.seat0.focus_grab_surfaces().to_vec()
    }

    fn cleared_queued(fixture: &Fixture, id: u32) -> usize {
        let mut count = 0;
        fixture
            .dispatcher
            .test_matching_actions_for::<ClientAction, ClientId>(ClientId::from_raw(1), |action| {
                if let ClientAction::FocusGrabCleared { grab } = action {
                    if grab.wayland_id() == HyprlandFocusGrabV1Id::from(id) {
                        count += 1;
                    }
                }
            });
        count
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    fn destroy_surface(fixture: &mut Fixture, surface: Resolved<WlSurfaceId>) {
        let mut surface = fixture
            .state
            .objects
            .grab_object::<WlSurface>(surface.object_id());
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        surface.delete_self(&mut fixture.client, &mut fixture.state, &mut client_dispatcher);
        client_dispatcher.drain_post_actions(&mut fixture.client, &mut fixture.state);
    }

    /// Wire events queued for sending: `(object, opcode, arg0, arg1)`, missing args are 0.
    fn sent(dispatcher: &Dispatcher) -> Vec<(u32, u32, u32, u32)> {
        let mut sent = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() < 8 {
                return;
            }
            let object = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
            let arg = if buffer.len() >= 12 {
                u32::from_ne_bytes(buffer[8..12].try_into().unwrap())
            } else {
                0
            };
            let second = if buffer.len() >= 16 {
                u32::from_ne_bytes(buffer[12..16].try_into().unwrap())
            } else {
                0
            };
            sent.push((object, opcode, arg, second));
        });
        sent
    }

    #[test]
    fn the_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(HyprlandFocusGrabManagerV1::INTERFACE_NAME));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut global = HyprlandFocusGrabManagerV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(HyprlandFocusGrabManagerV1Id::from(6), &state));
        assert_eq!(
            HyprlandFocusGrabManagerV1Global.interface(),
            ("hyprland_focus_grab_manager_v1", 1)
        );
    }

    #[test]
    fn create_grab_makes_an_inert_grab() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        assert!(fixture
            .client
            .contains_object(HyprlandFocusGrabV1Id::from(7), &fixture.state));
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert!(!closed(&fixture));
    }

    #[test]
    fn add_surface_takes_effect_on_commit() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert_eq!(grab(&fixture, 7).rref(&fixture.state).pending().len(), 1);

        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert_eq!(fixture.state.seats.seat0.focus_grab_owner(), Some(grab(&fixture, 7)));
        assert_eq!(whitelist(&fixture), vec![fixture.first]);
        assert!(grab(&fixture, 7).rref(&fixture.state).pending().is_empty());
        assert_eq!(cleared_queued(&fixture, 7), 0);
    }

    #[test]
    fn duplicate_additions_are_ignored() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        assert_eq!(grab(&fixture, 7).rref(&fixture.state).pending().len(), 1);
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, ADD_SURFACE, &[8]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert_eq!(whitelist(&fixture), vec![fixture.first, fixture.second]);
    }

    #[test]
    fn a_removal_before_commit_cancels_the_addition() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, REMOVE_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert_eq!(cleared_queued(&fixture, 7), 0);
    }

    #[test]
    fn removing_the_last_surface_ends_the_grab_with_cleared() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, ADD_SURFACE, &[8]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        on_grab(&mut fixture, 7, REMOVE_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert_eq!(whitelist(&fixture), vec![fixture.second]);
        assert_eq!(cleared_queued(&fixture, 7), 0);

        on_grab(&mut fixture, 7, REMOVE_SURFACE, &[8]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert_eq!(cleared_queued(&fixture, 7), 1);
    }

    #[test]
    fn the_newest_grab_wins() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        create(&mut fixture, 9);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        on_grab(&mut fixture, 9, ADD_SURFACE, &[8]).unwrap();
        on_grab(&mut fixture, 9, COMMIT, &[]).unwrap();
        assert_eq!(fixture.state.seats.seat0.focus_grab_owner(), Some(grab(&fixture, 9)));
        assert_eq!(whitelist(&fixture), vec![fixture.second]);
        assert_eq!(cleared_queued(&fixture, 7), 1);
        assert_eq!(cleared_queued(&fixture, 9), 0);

        // The cleared grab starts again from an empty whitelist.
        on_grab(&mut fixture, 7, ADD_SURFACE, &[8]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert_eq!(fixture.state.seats.seat0.focus_grab_owner(), Some(grab(&fixture, 7)));
        assert_eq!(whitelist(&fixture), vec![fixture.second]);
        assert_eq!(cleared_queued(&fixture, 9), 1);
    }

    #[test]
    fn destroying_the_active_grab_ends_it_without_cleared() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        on_grab(&mut fixture, 7, DESTROY, &[]).unwrap();
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert!(!fixture
            .client
            .contains_object(HyprlandFocusGrabV1Id::from(7), &fixture.state));
        assert_eq!(cleared_queued(&fixture, 7), 0);
        assert!(!closed(&fixture));
    }

    #[test]
    fn destroying_an_inactive_grab_keeps_the_active_one() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        create(&mut fixture, 9);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        on_grab(&mut fixture, 9, DESTROY, &[]).unwrap();
        assert_eq!(fixture.state.seats.seat0.focus_grab_owner(), Some(grab(&fixture, 7)));
    }

    #[test]
    fn destroying_a_whitelisted_surface_removes_it_at_once() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, ADD_SURFACE, &[8]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();

        let first = fixture.first;
        destroy_surface(&mut fixture, first);
        assert_eq!(whitelist(&fixture), vec![fixture.second]);
        assert_eq!(cleared_queued(&fixture, 7), 0);

        let second = fixture.second;
        destroy_surface(&mut fixture, second);
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert_eq!(cleared_queued(&fixture, 7), 1);
    }

    #[test]
    fn a_pending_addition_of_a_destroyed_surface_is_dropped() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        let first = fixture.first;
        destroy_surface(&mut fixture, first);
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert_eq!(cleared_queued(&fixture, 7), 0);
    }

    #[test]
    fn a_commit_while_locked_stays_inert_without_cleared() {
        let mut fixture = new_fixture();
        fixture.state.session_lock.install(
            ClientId::from_raw(2),
            Resolved::new(
                ClientId::from_raw(2),
                ExtSessionLockV1Id::from(9),
                ObjectId::from(9_000usize),
            ),
            false,
            PreLockFocus::default(),
            std::iter::empty::<OutputId>(),
        );
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert_eq!(cleared_queued(&fixture, 7), 0);

        // After the unlock, a commit that adds a surface activates the grab.
        fixture.state.session_lock = Default::default();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert_eq!(whitelist(&fixture), vec![fixture.first]);
    }

    #[test]
    fn a_grab_ended_by_a_newer_one_drops_its_pending_changes() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        create(&mut fixture, 9);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        on_grab(&mut fixture, 7, ADD_SURFACE, &[8]).unwrap();
        on_grab(&mut fixture, 9, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 9, COMMIT, &[]).unwrap();
        assert_eq!(cleared_queued(&fixture, 7), 1);
        assert!(grab(&fixture, 7).rref(&fixture.state).pending().is_empty());
        // A bare commit of the cleared grab changes nothing.
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        assert_eq!(fixture.state.seats.seat0.focus_grab_owner(), Some(grab(&fixture, 9)));
    }

    #[test]
    fn client_disconnect_ends_the_grab_without_cleared() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        {
            let mut grab = fixture
                .state
                .objects
                .try_grab_object::<HyprlandFocusGrabV1>(grab(&fixture, 7).object_id())
                .unwrap();
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            grab.on_client_disconnect(
                &mut fixture.client,
                &mut fixture.state,
                &mut client_dispatcher,
            );
        }
        assert!(fixture.state.seats.seat0.focus_grab.is_none());
        assert_eq!(cleared_queued(&fixture, 7), 0);
    }

    #[test]
    fn an_unknown_surface_disconnects() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        assert!(on_grab(&mut fixture, 7, ADD_SURFACE, &[99]).is_err());
        assert!(closed(&fixture));
        assert!(grab(&fixture, 7).rref(&fixture.state).pending().is_empty());
    }

    #[test]
    fn destroying_the_manager_keeps_grabs() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        let manager = fixture.manager.object_id();
        dispatch(&mut fixture, manager, 6, 1, &[]).unwrap();
        assert!(!fixture
            .client
            .contains_object(HyprlandFocusGrabManagerV1Id::from(6), &fixture.state));
        assert_eq!(fixture.state.seats.seat0.focus_grab_owner(), Some(grab(&fixture, 7)));
    }

    #[test]
    fn the_cleared_action_sends_the_event_only_to_an_inactive_grab() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7);
        let grab7 = grab(&fixture, 7);
        on_grab(&mut fixture, 7, ADD_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        fixture
            .dispatcher
            .test_take_queued_actions::<IoUringAction>();

        // Active again (a commit ran after the clear): nothing is sent.
        fixture
            .client
            .process(
                &mut fixture.state,
                ClientAction::FocusGrabCleared { grab: grab7 },
                &mut fixture.dispatcher,
            )
            .unwrap();
        assert!(sent(&fixture.dispatcher).is_empty());

        on_grab(&mut fixture, 7, REMOVE_SURFACE, &[5]).unwrap();
        on_grab(&mut fixture, 7, COMMIT, &[]).unwrap();
        fixture
            .client
            .process(
                &mut fixture.state,
                ClientAction::FocusGrabCleared { grab: grab7 },
                &mut fixture.dispatcher,
            )
            .unwrap();
        assert_eq!(sent(&fixture.dispatcher), vec![(7, 0, 0, 0)]);
    }
}
```

### 1e. Registration

File: `src/wayland_objects/mod.rs`

Find:
```rust
pub mod hyprland_ctm_control_manager_v1;
```
Replace with:
```rust
pub mod hyprland_ctm_control_manager_v1;
pub mod hyprland_focus_grab_manager_v1;
pub mod hyprland_focus_grab_v1;
```
(`LOCK_NOTIFY_PLAN.md` put its two `pub mod hyprland_lock_…` lines right after
the ctm line; the new lines go between, which keeps the list alphabetical.)

Find (the two Phase 0 stub lines; keep the `// Round 4, track B` comment):
```rust
    { hyprland_focus_grab_manager_v1, HyprlandFocusGrabManagerV1 },
    { hyprland_focus_grab_v1, HyprlandFocusGrabV1 },
```
Replace with nothing (delete both lines).

File: `src/globals.rs`

Find:
```rust
        ext_workspace_manager_v1::ExtWorkspaceManagerV1Global,
```
Replace with:
```rust
        ext_workspace_manager_v1::ExtWorkspaceManagerV1Global,
        hyprland_focus_grab_manager_v1::HyprlandFocusGrabManagerV1Global,
```

Find (the track C marker; the new line goes directly above it, after the line
`LOCK_NOTIFY_PLAN.md` added there):
```rust
            // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md
```
Replace with:
```rust
            HyprlandFocusGrabManagerV1Global::new,
            // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md
```

### 1f. `cleared` delivery (`src/clients.rs`)

File: `src/clients.rs`

Find (the `ClientAction` variant, ~1164):
```rust
    ShortcutsInhibitorState {
        inhibitor: Resolved<crate::protocol_generated::ZwpKeyboardShortcutsInhibitorV1Id>,
        active: bool,
    },
```
Replace with:
```rust
    ShortcutsInhibitorState {
        inhibitor: Resolved<crate::protocol_generated::ZwpKeyboardShortcutsInhibitorV1Id>,
        active: bool,
    },
    /// `hyprland_focus_grab_v1.cleared`: the compositor ended this grab.
    FocusGrabCleared {
        grab: Resolved<crate::protocol_generated::HyprlandFocusGrabV1Id>,
    },
```

Find (the arm in `Client::process`, ~4444):
```rust
            ShortcutsInhibitorState { inhibitor, active } => {
                if let Some(inhibitor) = inhibitor.try_ref(state) {
                    inhibitor.send_state(active, &mut dispatcher);
                }
            }
```
Replace with:
```rust
            ShortcutsInhibitorState { inhibitor, active } => {
                if let Some(inhibitor) = inhibitor.try_ref(state) {
                    inhibitor.send_state(active, &mut dispatcher);
                }
            }
            FocusGrabCleared { grab } => {
                crate::wayland_objects::hyprland_focus_grab_v1::send_cleared(
                    grab,
                    state,
                    &mut dispatcher,
                );
            }
```
If the compiler reports another exhaustive `match` on `ClientAction`, STOP and
report (none existed when this plan was written).

### 1g. Surface destruction (`src/wayland_objects/wl_surface.rs`, `delete_self`)

File: `src/wayland_objects/wl_surface.rs`

Find (~4494):
```rust
        // Leave goes out while this id is still live. delete_id below retires it,
```
Replace with:
```rust
        crate::input::focus_grab::forget_destroyed_surface(state, dispatcher, object);
        // Leave goes out while this id is still live. delete_id below retires it,
```
(`WlSurface::on_client_disconnect` needs nothing: every whitelisted surface
belongs to the grab's client, whose grab object ends the grab in its own
`on_client_disconnect`.)

### 1h. Hidden from sandboxed clients (`src/security_context.rs`)

File: `src/security_context.rs`

Find (in the test `hidden_globals_from_the_decision_table_are_hidden`):
```rust
            "ext_workspace_manager_v1",
```
Replace with:
```rust
            "hyprland_focus_grab_manager_v1",
            "ext_workspace_manager_v1",
```
Do not add the interface to `SANDBOX_ALLOWED_INTERFACES`.

### Phase 1 tests

All in `hyprland_focus_grab_manager_v1.rs` (1d). Each fails before this phase
because the types and the global do not exist; the behaviour each one pins:

1. `the_global_is_advertised_at_version_one`: global listed, version 1, bind creates the manager.
2. `create_grab_makes_an_inert_grab`.
3. `add_surface_takes_effect_on_commit`: pending until `commit`, then active with `[5]`.
4. `duplicate_additions_are_ignored`.
5. `a_removal_before_commit_cancels_the_addition`: no activation, no `cleared`.
6. `removing_the_last_surface_ends_the_grab_with_cleared`.
7. `the_newest_grab_wins`: grab 9 replaces grab 7 (`cleared` for 7), and back.
8. `destroying_the_active_grab_ends_it_without_cleared`.
9. `destroying_an_inactive_grab_keeps_the_active_one`.
10. `destroying_a_whitelisted_surface_removes_it_at_once`: then the last one ends the grab with `cleared`.
11. `a_pending_addition_of_a_destroyed_surface_is_dropped`.
12. `a_commit_while_locked_stays_inert_without_cleared`: and a commit after the unlock activates it.
13. `a_grab_ended_by_a_newer_one_drops_its_pending_changes`: fails without `clear_pending` in `end`.
14. `client_disconnect_ends_the_grab_without_cleared`.
15. `an_unknown_surface_disconnects`.
16. `destroying_the_manager_keeps_grabs`.
17. `the_cleared_action_sends_the_event_only_to_an_inactive_grab`: `(7, 0, 0, 0)` is `cleared` on object 7.

The security-context test `hidden_globals_from_the_decision_table_are_hidden`
must still pass.

**Done when:**
- `cargo fmt -- --check` passes; no warning (both commands, see top);
  `cargo test` shows only the known failures (`R3_EXECUTOR_RULES.md`).
- `cargo test hyprland_focus_grab_manager_v1` runs 17 tests, all pass.
- `rg -n 'HyprlandFocusGrabManagerV1Global::new' src/globals.rs` prints one line.
- `rg -n 'hyprland_focus_grab_manager_v1, HyprlandFocusGrabManagerV1' src/wayland_objects/mod.rs` prints nothing.
- `rg -n '"hyprland_focus_grab_manager_v1"' src/security_context.rs` prints one line.
- `git status --short | grep -v '^??'` lists exactly the modified files staged below.

**Commit** (stage exactly these files by name: `src/input/focus_grab.rs`,
`src/input/mod.rs`, `src/seat.rs`, `src/wayland_objects/hyprland_focus_grab_v1.rs`,
`src/wayland_objects/hyprland_focus_grab_manager_v1.rs`,
`src/wayland_objects/mod.rs`, `src/globals.rs`, `src/clients.rs`,
`src/wayland_objects/wl_surface.rs`, `src/security_context.rs`; message exactly):
```
Advertise hyprland-focus-grab and track the seat0 whitelist

Add hyprland_focus_grab_manager_v1 and its grab objects. add_surface and
remove_surface are applied on commit; a non-empty whitelist becomes the
active grab of seat0, the newest grab wins, and cleared is sent when the
compositor ends one. A destroyed surface leaves the whitelist at once, and
a commit while the session is locked stays inert. The global is hidden
from sandboxed clients. Input routing is unchanged.
```

---

## Phase 2: route seat0 input through the whitelist

**Goal:** while a grab is active, seat0's pointer and keyboard focus stay on
whitelisted surfaces and motion outside keeps going to the whitelisted surface.
A press outside ends the grab: before the press when it lands on a window other
than the grab's focused window (the press then reaches that window), after it
otherwise (the press reaches the whitelisted surface), as in Hyprland. When the
grab ends, input returns to normal.

### 2a. Helpers in `src/input/focus_grab.rs`

File: `src/input/focus_grab.rs`

Find:
```rust
    clients::{ClientAction, Resolved},
    protocol_generated::{HyprlandFocusGrabV1Id, WlSurfaceId},
    runner::Dispatcher,
    seat::SeatState,
```
Replace with:
```rust
    clients::{ClientAction, Resolved},
    input::{SurfaceFocus, SurfaceFocusPick, SurfaceRect},
    protocol_generated::{HyprlandFocusGrabV1Id, WlSurfaceId},
    runner::Dispatcher,
    seat::{InputTime, SeatState},
```

Find:
```rust
    /// Committed whitelist, in the order the surfaces were first committed. Never empty.
    pub(crate) surfaces: Vec<Resolved<WlSurfaceId>>,
}
```
Replace with:
```rust
    /// Committed whitelist, in the order the surfaces were first committed. Never empty.
    pub(crate) surfaces: Vec<Resolved<WlSurfaceId>>,
    /// Root of Hyprland's focused window (`Desktop::focusState()->window()`) while
    /// the grab is active. The grab does not move it: it is the window focused when
    /// the grab started, then the last window a focus request or a press named.
    pub(crate) window: Option<Resolved<WlSurfaceId>>,
}
```

Find:
```rust
            .map_or(&[], |grab| grab.surfaces.as_slice())
    }
}
```
Replace with:
```rust
            .map_or(&[], |grab| grab.surfaces.as_slice())
    }

    /// True when no grab is active or `surface` is whitelisted. Only the surface
    /// itself counts: its subsurfaces and popups are outside, as in Hyprland.
    pub(crate) fn focus_grab_accepts(&self, surface: Resolved<WlSurfaceId>) -> bool {
        self.focus_grab
            .as_ref()
            .is_none_or(|grab| grab.surfaces.contains(&surface))
    }

    /// Root of the active grab's focused window (see `FocusGrabState::window`).
    pub(crate) fn focus_grab_window(&self) -> Option<Resolved<WlSurfaceId>> {
        self.focus_grab.as_ref().and_then(|grab| grab.window)
    }
}
```

Find (in `commit`):
```rust
        // `old` was not empty, so this grab was the active one.
        end(state, dispatcher, seat, true);
        return;
```
Replace with:
```rust
        // `old` was not empty, so this grab was the active one.
        end(state, dispatcher, seat, true);
        refocus_after_end(state, dispatcher, seat);
        return;
```

Find (in `commit`):
```rust
    if !was_active {
        end(state, dispatcher, seat, true);
    }
```
Replace with:
```rust
    // Hyprland's focused window is global: it carries over from the grab this one
    // replaces, else it is the window that had focus last.
    let window = match state.seats[seat].focus_grab.as_ref() {
        Some(active) => active.window,
        None => last_focused_window(state, seat),
    };
    if !was_active {
        end(state, dispatcher, seat, true);
    }
```

Find (end of `commit`):
```rust
    state.seats[seat].focus_grab = Some(FocusGrabState { grab, surfaces });
}
```
Replace with:
```rust
    state.seats[seat].focus_grab = Some(FocusGrabState { grab, surfaces, window });
    refocus_inside(state, dispatcher, seat, !was_active);
}
```

Find:
```rust
fn queue_cleared(dispatcher: &mut Dispatcher, grab: Resolved<HyprlandFocusGrabV1Id>) {
```
Replace with:
```rust
/// Keyboard focus while `seat` has an active grab; `None` when it has none.
///
/// Keeps `requested` when it is whitelisted, else the current focus when it is,
/// else the first whitelisted surface that still exists (Hyprland's order).
pub(crate) fn keyboard_focus_within_grab(
    state: &State,
    seat: SeatId,
    requested: Option<SurfaceFocus>,
) -> Option<Option<SurfaceFocus>> {
    let grab = state.seats[seat].focus_grab.as_ref()?;
    let whitelisted = |focus: &SurfaceFocus| grab.surfaces.contains(&focus.surface);
    Some(
        requested
            .filter(whitelisted)
            .or_else(|| state.seats[seat].keyboard_focus.filter(whitelisted))
            .or_else(|| {
                grab.surfaces
                    .iter()
                    .copied()
                    .find(|surface| surface.exists(state))
                    .map(SurfaceFocus::new)
            }),
    )
}

/// Pointer focus while `seat` has an active grab, for the surface `pick` under
/// the pointer (Hyprland `InputManager.cpp:562-577`, `SeatManager::refocusGrab`).
///
/// A whitelisted `pick` is kept. Otherwise the pointer stays on `old` when it is
/// whitelisted (motion then goes there with coordinates outside the surface),
/// else it goes to the first whitelisted surface. Without a grab, `pick`.
pub(crate) fn pointer_focus_within_grab(
    state: &State,
    seat: SeatId,
    pick: Option<SurfaceFocusPick>,
    old: Option<SurfaceFocusPick>,
) -> Option<SurfaceFocusPick> {
    let Some(grab) = state.seats[seat].focus_grab.as_ref() else {
        return pick;
    };
    let whitelisted = |focus: &SurfaceFocusPick| grab.surfaces.contains(&focus.target.surface);
    if pick.is_some_and(|focus| whitelisted(&focus)) {
        return pick;
    }
    if let Some(old) = old.filter(whitelisted) {
        return Some(whitelisted_pick(state, old.target.surface).unwrap_or(old));
    }
    grab.surfaces
        .iter()
        .find_map(|surface| whitelisted_pick(state, *surface))
}

/// Pointer target for a whitelisted surface the pointer is not over: its current
/// rectangle in the scene (an empty one at its origin while it is unmapped).
fn whitelisted_pick(state: &State, surface: Resolved<WlSurfaceId>) -> Option<SurfaceFocusPick> {
    let wl_surface = surface.try_ref(state)?;
    let (x, y) = state.surface_scene_origin(surface).unwrap_or((0, 0));
    let rect = match wl_surface.render_state_at(x, y) {
        Some(render) => SurfaceRect {
            x: render.x,
            y: render.y,
            width: render.width,
            height: render.height,
        },
        None => SurfaceRect { x, y, width: 0, height: 0 },
    };
    Some(SurfaceFocusPick { target: SurfaceFocus::new(surface), rect })
}

/// Root of the most recent managed window in `seat`'s keyboard focus history. When
/// a grab starts this is Hyprland's focused window: `refocusGrab` moves the seat's
/// keyboard focus, not `Desktop::focusState()->window()`.
fn last_focused_window(state: &State, seat: SeatId) -> Option<Resolved<WlSurfaceId>> {
    state.seats[seat]
        .keyboard_focus_history()
        .into_iter()
        .map(|focus| focus.surface)
        .find(|root| state.window_for_root(*root).is_some())
}

/// Called by `set_keyboard_focus` with the requested focus, before normalization.
/// Hyprland's `rawWindowFocus` records a window as the focused one even when the
/// grab then refuses its surface (`FocusState.cpp:186`, then `:238`). tema records
/// a request that names a managed window outside the whitelist the same way
/// (requests for whitelisted surfaces come from the grab's own refocus).
pub(crate) fn note_keyboard_focus_request(
    state: &mut State,
    seat: SeatId,
    requested: Option<SurfaceFocus>,
) {
    let Some(focus) = requested else {
        return;
    };
    if state.seats[seat].focus_grab.is_none() {
        return;
    }
    let root = state
        .root_surface_for_surface(focus.surface)
        .unwrap_or(focus.surface);
    if state.window_for_root(root).is_none() {
        return;
    }
    if let Some(grab) = state.seats[seat].focus_grab.as_mut() {
        if !grab.surfaces.contains(&root) {
            grab.window = Some(root);
        }
    }
}

/// What a button press does to `seat`'s grab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrabPress {
    /// No grab, not a press, or a press on a whitelisted surface.
    Keep,
    /// A press outside on a window other than the grab's focused window: the grab
    /// ends first, then the press reaches what is under the pointer.
    EndBefore,
    /// Any other press outside: it reaches the whitelisted pointer focus, then the
    /// grab ends.
    EndAfter,
}

/// Classify a button press, as Hyprland's `processMouseDownNormal` does
/// (`InputManager.cpp:890-899`, `:934-938`). When the pointer is not constrained
/// and a window other than the grab's focused window is under it, Hyprland runs
/// `refocus()`: outside the whitelist that ends the grab before the press
/// (`:562-564`); inside, it only makes that window the focused one. Every other
/// press outside (desktop, layer surface, the focused window, constrained
/// pointer) is delivered first and ends the grab after (`:934-938`).
pub(crate) fn classify_press(state: &mut State, seat: SeatId, button_state: u32) -> GrabPress {
    let Some(grab) = state.seats[seat].focus_grab.as_ref() else {
        return GrabPress::Keep;
    };
    if button_state != 1 {
        return GrabPress::Keep;
    }
    let focused_window = grab.window;
    let inside = super::scene_pick_for_pointer(state, seat)
        .surface_focus
        .is_some_and(|pick| state.seats[seat].focus_grab_accepts(pick.target.surface));
    let constrained = state.seats[seat].active_pointer_lock.is_some()
        || state.seats[seat].active_pointer_confine.is_some();
    let window = if constrained {
        None
    } else {
        super::pick::window_root_at(state, state.seats[seat].pointer_position())
    };
    let refocus = window.is_some() && window != focused_window;
    if inside {
        if refocus {
            if let Some(grab) = state.seats[seat].focus_grab.as_mut() {
                grab.window = window;
            }
        }
        return GrabPress::Keep;
    }
    if refocus {
        GrabPress::EndBefore
    } else {
        GrabPress::EndAfter
    }
}

/// End the grab for a press outside: `cleared`, the pointer enters what is under
/// it, and keyboard focus goes to that surface (or stays where it is when there is
/// none). For `GrabPress::EndBefore` the caller then delivers the press to the new
/// pointer focus; for `EndAfter` the press was delivered already and the release
/// goes to the new pointer focus. Both as in Hyprland.
pub(crate) fn end_for_press(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    time: u32,
) {
    end(state, dispatcher, seat, true);
    super::focus::refresh_pointer_focus(state, dispatcher, seat, time, false);
    match state.seats[seat].pointer_focus.map(|focus| focus.target) {
        Some(target) => super::focus::set_keyboard_focus(state, dispatcher, seat, Some(target)),
        None => super::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat),
    }
}

/// Input after a grab ended: the pointer may enter any surface again and
/// keyboard focus stays where it is when still usable.
pub(crate) fn refocus_after_end(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    super::focus::refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);
    super::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
}

/// Input after activation or a whitelist change: the pointer leaves surfaces
/// outside the whitelist and keyboard focus moves into it. On activation the
/// whitelisted surface under the pointer is preferred, as in Hyprland.
fn refocus_inside(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    prefer_pointer: bool,
) {
    super::focus::refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);
    let requested = if prefer_pointer {
        state.seats[seat].pointer_focus.map(|focus| focus.target)
    } else {
        state.seats[seat].keyboard_focus
    };
    super::focus::set_keyboard_focus(state, dispatcher, seat, requested);
}

fn queue_cleared(dispatcher: &mut Dispatcher, grab: Resolved<HyprlandFocusGrabV1Id>) {
```

### 2b. Keyboard focus normalization (`src/input/focus.rs`)

File: `src/input/focus.rs`

Find (in `normalize_keyboard_focus_with_snapshot`, ~1127):
```rust
    if state.session_lock.input_gated() {
        return lock_keyboard_focus(state, seat, requested_focus);
    }
    let requested_focus = requested_focus.and_then(|focus| {
```
Replace with:
```rust
    if state.session_lock.input_gated() {
        return lock_keyboard_focus(state, seat, requested_focus);
    }
    if let Some(focus) =
        crate::input::focus_grab::keyboard_focus_within_grab(state, seat, requested_focus)
    {
        return focus;
    }
    let requested_focus = requested_focus.and_then(|focus| {
```
The lock check stays first: a lock always wins. The grab check comes before the
exclusive-layer rule, so an exclusive layer that was already mapped does not
take the keyboard from the grab (Hyprland: a layer only wins when it maps,
Phase 3).

Find (the start of `set_keyboard_focus_with_snapshot`, ~38):
```rust
    if !state.seats.contains(seat) {
        return;
    }
    let new_focus = normalize_keyboard_focus_with_snapshot(state, seat, new_focus, snapshot);
```
Replace with:
```rust
    if !state.seats.contains(seat) {
        return;
    }
    crate::input::focus_grab::note_keyboard_focus_request(state, seat, new_focus);
    let new_focus = normalize_keyboard_focus_with_snapshot(state, seat, new_focus, snapshot);
```

### 2c. Pointer focus (`src/input/focus.rs`, `refresh_pointer_focus_at`)

File: `src/input/focus.rs`

Find (~835):
```rust
    if let Some(grab_client_id) = state.seats[seat].popup_grab_client() {
        if new_focus.is_some_and(|focus| focus.target.client_id() != grab_client_id) {
            new_focus = None;
        }
    }
```
Replace with:
```rust
    if let Some(grab_client_id) = state.seats[seat].popup_grab_client() {
        if new_focus.is_some_and(|focus| focus.target.client_id() != grab_client_id) {
            new_focus = None;
        }
    }
    new_focus =
        crate::input::focus_grab::pointer_focus_within_grab(state, seat, new_focus, old_focus);
```
Do **not** filter picks in `src/input/pick.rs` (`surface_focus_pick_at_excluding`
also picks drag-and-drop targets, which stay unfiltered); 2d only adds a new
function there.

### 2d. Press outside (`src/input/pick.rs`, `src/seat.rs` `handle_pointer_button_at`)

Hyprland's `windowAt` (the window under the pointer, looking through layer
surfaces) has no tema equivalent yet; add it next to `scene_pick_for_pointer`.

File: `src/input/pick.rs`

Find:
```rust
pub(crate) fn scene_pick_for_pointer(state: &State, seat: crate::seats::SeatId) -> ScenePick {
```
Replace with:
```rust
/// Root of the topmost managed window under `pointer_pos`, looking through layer
/// surfaces and unmanaged roots stacked above it, like Hyprland's `windowAt`
/// (window edges and the floating resize ring count).
pub(crate) fn window_root_at(
    state: &State,
    pointer_pos: (f64, f64),
) -> Option<Resolved<WlSurfaceId>> {
    if state.session_lock.input_gated() {
        return None;
    }
    let scene = state.build_scene_model();
    let roots: Vec<Resolved<WlSurfaceId>> = if state.outputs.iter().next().is_none() {
        compose_global_root_order(state, &scene, None)
            .into_iter()
            .rev()
            .collect()
    } else {
        let output_id = pointer_output(state, pointer_pos)?;
        compose_output(state, &scene, output_id, None)
            .entries
            .iter()
            .rev()
            .filter(|entry| {
                entry.participates_in_input
                    || (entry.participates_in_render
                        && state.root_surface_is_mapped(entry.root_surface))
            })
            .map(|entry| entry.root_surface)
            .collect()
    };
    roots
        .into_iter()
        .filter(|root| state.window_for_root(*root).is_some())
        .find(|root| try_pick_root(state, pointer_pos, *root).is_some())
}

pub(crate) fn scene_pick_for_pointer(state: &State, seat: crate::seats::SeatId) -> ScenePick {
```
Do not change any other function of `pick.rs` (`surface_focus_pick_at_excluding`
also picks drag-and-drop targets, which stay unfiltered).

File: `src/seat.rs`

Find (~2028, in `handle_pointer_button_at`, before the `[mouse_bindings]` block):
```rust
    if button_state == 1 {
        apply_pointer_press_keyboard_focus(state, dispatcher, seat, pointer_focus);
    }
```
Replace with:
```rust
    // Hyprland decides before the press moves focus (`InputManager.cpp:890`), so the
    // grab's focused window is read before this press asks for keyboard focus.
    let focus_grab_press = if state.session_lock.input_gated() {
        crate::input::focus_grab::GrabPress::Keep
    } else {
        crate::input::focus_grab::classify_press(state, seat, button_state)
    };

    if button_state == 1 {
        apply_pointer_press_keyboard_focus(state, dispatcher, seat, pointer_focus);
    }
```

Find (~2044, after the `[mouse_bindings]` block):
```rust
    let Some(pointer_focus) = state.seats[seat].pointer_focus else {
        if button_state != 1 {
            finish_pointer_interactive_grab(state, dispatcher, seat, time);
        }
        return;
    };
```
Replace with:
```rust
    // Bindings above run first and keep the grab, as a consumed Hyprland bind does.
    if focus_grab_press == crate::input::focus_grab::GrabPress::EndBefore {
        // Hyprland (`InputManager.cpp:890-899`, then `:562-564`): a press on another
        // window ends the grab first, then reaches what is under the pointer.
        crate::input::focus_grab::end_for_press(state, dispatcher, seat, time);
        if !duplicate_press {
            state.seats[seat].last_pointer_press = state.seats[seat]
                .pointer_focus
                .map(|focus| PointerPressState { serial, focus: focus.target });
        }
    }
    let end_focus_grab_after_press =
        focus_grab_press == crate::input::focus_grab::GrabPress::EndAfter;

    let Some(pointer_focus) = state.seats[seat].pointer_focus else {
        if end_focus_grab_after_press {
            crate::input::focus_grab::end_for_press(state, dispatcher, seat, time);
        }
        if button_state != 1 {
            finish_pointer_interactive_grab(state, dispatcher, seat, time);
        }
        return;
    };
```

Find (the end of the same function):
```rust
        SeatClientEvent::PointerFrame,
    );

    if button_state != 1 {
        finish_pointer_interactive_grab(state, dispatcher, seat, time);
    }
}
```
Replace with:
```rust
        SeatClientEvent::PointerFrame,
    );

    if end_focus_grab_after_press {
        // Hyprland (`InputManager.cpp:934-938`): the press went to the whitelisted
        // surface, then a hard re-hit-test ends the grab.
        crate::input::focus_grab::end_for_press(state, dispatcher, seat, time);
    }

    if button_state != 1 {
        finish_pointer_interactive_grab(state, dispatcher, seat, time);
    }
}
```
Notes: `classify_press` runs before `apply_pointer_press_keyboard_focus`, whose
request for the clicked window would otherwise become the grab's focused window
(through `note_keyboard_focus_request`) before the comparison. The
`last_pointer_press` update makes the press serial belong to the surface that
actually received the press, so that window can use it (e.g. for an
interactive move). While a grab is active the pointer focus is always a
whitelisted surface, so the `else` branch is only a safety net for `EndAfter`.

### 2e. Destroy restores input (`src/wayland_objects/hyprland_focus_grab_v1.rs`)

File: `src/wayland_objects/hyprland_focus_grab_v1.rs`

Find:
```rust
            Destroy => {
                if let Some(grab) = client.resolve(self.id, state) {
                    crate::input::focus_grab::grab_destroyed(state, dispatcher, grab);
                }
```
Replace with:
```rust
            Destroy => {
                if let Some(grab) = client.resolve(self.id, state) {
                    if crate::input::focus_grab::grab_destroyed(state, dispatcher, grab) {
                        crate::input::focus_grab::refocus_after_end(
                            state,
                            dispatcher,
                            crate::seats::SeatId::SEAT0,
                        );
                    }
                }
```
(`on_client_disconnect` stays as it is: the disconnect path moves focus itself.)

### 2f. Tests

File: `src/input/focus_grab.rs`

Find (the end of the file):
```rust
    dispatcher.dispatch_to(grab.client_id(), ClientAction::FocusGrabCleared { grab });
}
```
Replace with:
```rust
    dispatcher.dispatch_to(grab.client_id(), ClientAction::FocusGrabCleared { grab });
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientAction, ClientId, RawRequest, Resolved},
        input::SurfaceFocus,
        protocol_generated::{HyprlandFocusGrabV1Id, WlSurfaceId},
        runner::Dispatcher,
        seat::{handle_pointer_button, handle_pointer_motion_absolute, SeatClientEvent},
        seats::SeatId,
        state::{ObjectId, State, WorkspaceId},
        test_support::{
            insert_window, state_for_tests, test_client_and_dispatcher, test_output_drm0_wh,
        },
        wayland_objects::{hyprland_focus_grab_v1::HyprlandFocusGrabV1, wl_surface::WlSurface},
    };

    use super::{commit, PendingChange};

    const SEAT0: SeatId = SeatId::SEAT0;
    const BTN_LEFT: u32 = 0x110;

    struct Scene {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        /// Surface 71: a 100x100 window at the origin.
        lower: Resolved<WlSurfaceId>,
        /// Surface 72: a 50x50 window above the top-left corner of `lower`.
        upper: Resolved<WlSurfaceId>,
        /// Grab object 9.
        grab: Resolved<HyprlandFocusGrabV1Id>,
    }

    /// Output 200x100 with two floating windows of client 1. The pointer at
    /// (10, 10) is on `upper`, at (75, 75) on `lower`, at (150, 50) on nothing.
    fn scene() -> Scene {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let output_id = state.insert_output(test_output_drm0_wh(200, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let lower = map_window(&mut state, &mut client, workspace_id, 71, 100);
        let upper = map_window(&mut state, &mut client, workspace_id, 72, 50);
        let stack =
            vec![state.window_for_root(lower).unwrap(), state.window_for_root(upper).unwrap()];
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = stack;
        let (grab, _) = client
            .insert_object(&mut state, HyprlandFocusGrabV1::new(HyprlandFocusGrabV1Id::from(9)));
        Scene { state, client, dispatcher, lower, upper, grab }
    }

    fn map_window(
        state: &mut State,
        client: &mut Client,
        workspace_id: WorkspaceId,
        raw: u32,
        size: i32,
    ) -> Resolved<WlSurfaceId> {
        let (surface, _) = client
            .insert_object(state, WlSurface::new(WlSurfaceId::from(raw), client.client_id(), 6));
        state.register_root_surface(surface);
        insert_window(state, surface);
        let _ = state.assign_root_surface_to_workspace(surface, workspace_id);
        surface
            .ref_mut(state)
            .test_map(ObjectId::from(500 + raw as usize), 0, 0, size, size);
        state.managed_window_mut(surface).unwrap().mapped = true;
        surface
    }

    fn change(scene: &mut Scene, surfaces: &[Resolved<WlSurfaceId>], add: bool) {
        let changes = surfaces
            .iter()
            .map(|surface| PendingChange { surface: *surface, add })
            .collect();
        commit(&mut scene.state, &mut scene.dispatcher, scene.grab, changes);
    }

    fn move_pointer(scene: &mut Scene, x: f64, y: f64) {
        handle_pointer_motion_absolute(&mut scene.state, &mut scene.dispatcher, SEAT0, x, y, 10);
    }

    fn button(scene: &mut Scene, button_state: u32) {
        handle_pointer_button(
            &mut scene.state,
            &mut scene.dispatcher,
            SEAT0,
            BTN_LEFT,
            button_state,
            20,
        );
    }

    fn focus_keyboard(scene: &mut Scene, surface: Option<Resolved<WlSurfaceId>>) {
        crate::input::set_keyboard_focus(
            &mut scene.state,
            &mut scene.dispatcher,
            SEAT0,
            surface.map(SurfaceFocus::new),
        );
    }

    fn pointer_target(scene: &Scene) -> Option<Resolved<WlSurfaceId>> {
        scene
            .state
            .seats
            .seat0
            .pointer_focus
            .map(|focus| focus.target.surface)
    }

    fn keyboard_target(scene: &Scene) -> Option<Resolved<WlSurfaceId>> {
        scene
            .state
            .seats
            .seat0
            .keyboard_focus
            .map(|focus| focus.surface)
    }

    fn buttons_sent(scene: &Scene) -> usize {
        scene
            .dispatcher
            .test_count_queued_action::<ClientAction>(|action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { event: SeatClientEvent::PointerButton { .. }, .. }
                )
            })
    }

    /// Queued `wl_pointer.motion` events whose surface-local x is `x`.
    fn motions_at_x(scene: &Scene, x: f32) -> usize {
        scene
            .dispatcher
            .test_count_queued_action::<ClientAction>(|action| {
                matches!(
                    action,
                    ClientAction::SeatEvent {
                        event: SeatClientEvent::PointerMotion { x: motion_x, .. },
                        ..
                    } if *motion_x == x
                )
            })
    }

    /// One request on grab object 9 (`add_surface` 0, `remove_surface` 1, `commit` 2, `destroy` 3).
    fn grab_request(scene: &mut Scene, request_id: u16, words: &[u32]) {
        let request = RawRequest {
            object_id: 9,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = scene.client.test_dispatcher(&mut scene.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(9u32.into());
        scene
            .state
            .objects
            .grab(scene.grab.object_id())
            .on(&mut scene.client, &mut scene.state, request, &mut client_dispatcher)
            .unwrap();
    }

    fn cleared_queued(scene: &Scene) -> bool {
        scene
            .dispatcher
            .test_has_queued_action_for::<ClientAction, ClientId>(ClientId::from_raw(1), |action| {
                matches!(action, ClientAction::FocusGrabCleared { .. })
            })
    }

    /// Drop every queued client action, so the next checks only see what follows.
    fn drain(scene: &mut Scene) {
        let _ = scene.dispatcher.test_take_queued_actions::<ClientAction>();
    }

    /// True when the first queued `wl_pointer.button` follows a `wl_pointer.enter`
    /// on `surface`: the press was delivered after the pointer moved there.
    fn button_after_enter(scene: &Scene, surface: Resolved<WlSurfaceId>) -> bool {
        let buttons = scene
            .dispatcher
            .test_queued_positions::<ClientAction>(|action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { event: SeatClientEvent::PointerButton { .. }, .. }
                )
            });
        let enters = scene
            .dispatcher
            .test_queued_positions::<ClientAction>(|action| {
                matches!(
                    action,
                    ClientAction::SeatEvent {
                        event: SeatClientEvent::PointerEnter { surface: entered, .. },
                        ..
                    } if *entered == surface
                )
            });
        buttons
            .first()
            .is_some_and(|button| enters.first().is_some_and(|enter| enter < button))
    }

    #[test]
    fn motion_outside_stays_on_the_whitelisted_surface() {
        let mut scene = scene();
        let lower = scene.lower;
        move_pointer(&mut scene, 10.0, 10.0);
        assert_eq!(pointer_target(&scene), Some(scene.upper));
        move_pointer(&mut scene, 150.0, 50.0);
        assert_eq!(pointer_target(&scene), None);
        change(&mut scene, &[lower], true);
        // Not over a whitelisted surface: the first one gets the pointer.
        assert_eq!(pointer_target(&scene), Some(lower));
        move_pointer(&mut scene, 10.0, 10.0);
        assert_eq!(pointer_target(&scene), Some(lower));
        move_pointer(&mut scene, 150.0, 50.0);
        assert_eq!(pointer_target(&scene), Some(lower));
        // Motion keeps flowing, with coordinates outside the 100x100 surface.
        assert_eq!(motions_at_x(&scene, 150.0), 1);
        assert!(scene.state.seats.seat0.focus_grab.is_some());
        assert!(!cleared_queued(&scene));
    }

    #[test]
    fn activation_focuses_the_whitelisted_surface_under_the_pointer() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        focus_keyboard(&mut scene, Some(upper));
        move_pointer(&mut scene, 75.0, 75.0);
        change(&mut scene, &[upper, lower], true);
        assert_eq!(keyboard_target(&scene), Some(lower));
        assert_eq!(pointer_target(&scene), Some(lower));
    }

    #[test]
    fn activation_falls_back_to_the_first_whitelisted_surface() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        move_pointer(&mut scene, 150.0, 50.0);
        change(&mut scene, &[upper, lower], true);
        assert_eq!(keyboard_target(&scene), Some(upper));
        assert_eq!(pointer_target(&scene), Some(upper));
    }

    #[test]
    fn keyboard_focus_cannot_leave_the_whitelist() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        change(&mut scene, &[lower], true);
        assert_eq!(keyboard_target(&scene), Some(lower));
        focus_keyboard(&mut scene, Some(upper));
        assert_eq!(keyboard_target(&scene), Some(lower));
        focus_keyboard(&mut scene, None);
        assert_eq!(keyboard_target(&scene), Some(lower));
    }

    #[test]
    fn removing_the_focused_surface_moves_keyboard_focus_on_commit() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        move_pointer(&mut scene, 75.0, 75.0);
        change(&mut scene, &[upper, lower], true);
        assert_eq!(keyboard_target(&scene), Some(lower));
        change(&mut scene, &[lower], false);
        assert_eq!(keyboard_target(&scene), Some(upper));
        assert_eq!(pointer_target(&scene), Some(upper));
    }

    #[test]
    fn destroying_the_focused_whitelisted_surface_refocuses_inside() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        move_pointer(&mut scene, 75.0, 75.0);
        change(&mut scene, &[upper, lower], true);
        assert_eq!(keyboard_target(&scene), Some(lower));
        {
            let mut surface = scene
                .state
                .objects
                .grab_object::<WlSurface>(lower.object_id());
            let mut client_dispatcher = scene.client.test_dispatcher(&mut scene.dispatcher);
            surface.delete_self(&mut scene.client, &mut scene.state, &mut client_dispatcher);
            client_dispatcher.drain_post_actions(&mut scene.client, &mut scene.state);
        }
        assert_eq!(keyboard_target(&scene), Some(upper));
        assert!(scene.state.seats.seat0.focus_grab.is_some());
    }

    #[test]
    fn a_press_on_another_window_clears_first_and_reaches_it() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        move_pointer(&mut scene, 75.0, 75.0);
        change(&mut scene, &[lower], true);
        // No window had focus before the grab: `upper` is not the focused window.
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), None);
        move_pointer(&mut scene, 10.0, 10.0);
        assert_eq!(pointer_target(&scene), Some(lower));
        drain(&mut scene);
        button(&mut scene, 1);
        assert_eq!(buttons_sent(&scene), 1);
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert!(cleared_queued(&scene));
        assert_eq!(pointer_target(&scene), Some(upper));
        assert_eq!(keyboard_target(&scene), Some(upper));
        // The press went to `upper`, after the pointer entered it.
        assert!(button_after_enter(&scene, upper));
        button(&mut scene, 0);
        assert_eq!(buttons_sent(&scene), 2);
    }

    #[test]
    fn a_press_on_the_focused_window_reaches_the_whitelisted_surface_then_clears() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        focus_keyboard(&mut scene, Some(upper));
        move_pointer(&mut scene, 75.0, 75.0);
        change(&mut scene, &[lower], true);
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), Some(upper));
        move_pointer(&mut scene, 10.0, 10.0);
        drain(&mut scene);
        button(&mut scene, 1);
        assert_eq!(buttons_sent(&scene), 1);
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert!(cleared_queued(&scene));
        assert_eq!(pointer_target(&scene), Some(upper));
        assert_eq!(keyboard_target(&scene), Some(upper));
        // The press went to `lower` (the whitelisted pointer focus) before the
        // pointer entered `upper`.
        assert!(!button_after_enter(&scene, upper));
    }

    #[test]
    fn a_press_on_the_desktop_reaches_the_whitelisted_surface_then_clears() {
        let mut scene = scene();
        let lower = scene.lower;
        change(&mut scene, &[lower], true);
        move_pointer(&mut scene, 150.0, 50.0);
        assert_eq!(pointer_target(&scene), Some(lower));
        drain(&mut scene);
        button(&mut scene, 1);
        assert_eq!(buttons_sent(&scene), 1);
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert!(cleared_queued(&scene));
        assert_eq!(pointer_target(&scene), None);
    }

    #[test]
    fn a_press_inside_keeps_the_grab() {
        let mut scene = scene();
        let lower = scene.lower;
        change(&mut scene, &[lower], true);
        move_pointer(&mut scene, 75.0, 75.0);
        button(&mut scene, 1);
        button(&mut scene, 0);
        assert!(scene.state.seats.seat0.focus_grab.is_some());
        assert!(!cleared_queued(&scene));
        assert_eq!(buttons_sent(&scene), 2);
    }

    #[test]
    fn removing_the_last_surface_lets_the_pointer_in_again() {
        let mut scene = scene();
        let lower = scene.lower;
        change(&mut scene, &[lower], true);
        move_pointer(&mut scene, 10.0, 10.0);
        assert_eq!(pointer_target(&scene), Some(lower));
        change(&mut scene, &[lower], false);
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert!(cleared_queued(&scene));
        assert_eq!(pointer_target(&scene), Some(scene.upper));
    }

    #[test]
    fn destroying_the_grab_lets_the_pointer_in_again() {
        let mut scene = scene();
        let lower = scene.lower;
        change(&mut scene, &[lower], true);
        move_pointer(&mut scene, 10.0, 10.0);
        assert_eq!(pointer_target(&scene), Some(lower));
        grab_request(&mut scene, 3, &[]);
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert_eq!(pointer_target(&scene), Some(scene.upper));
        assert!(!cleared_queued(&scene));
    }

    #[test]
    fn a_press_inside_on_another_window_makes_it_the_focused_window() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        change(&mut scene, &[lower, upper], true);
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), None);
        move_pointer(&mut scene, 10.0, 10.0);
        button(&mut scene, 1);
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), Some(upper));
        assert!(scene.state.seats.seat0.focus_grab.is_some());
        assert!(!cleared_queued(&scene));
    }

    #[test]
    fn a_refused_focus_request_moves_the_focused_window() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        change(&mut scene, &[lower], true);
        focus_keyboard(&mut scene, Some(upper));
        assert_eq!(keyboard_target(&scene), Some(lower));
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), Some(upper));
        // A press on `upper` is now a press on the focused window: press first.
        move_pointer(&mut scene, 10.0, 10.0);
        drain(&mut scene);
        button(&mut scene, 1);
        assert!(cleared_queued(&scene));
        assert!(!button_after_enter(&scene, upper));
    }

    #[test]
    fn drag_and_drop_targets_ignore_the_whitelist() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        change(&mut scene, &[lower], true);
        let target =
            crate::input::surface_focus_pick_at_excluding(&scene.state, SEAT0, (10.0, 10.0), None);
        assert_eq!(target.map(|pick| pick.target.surface), Some(upper));
    }

    #[test]
    fn a_cleared_grab_drops_its_pending_changes() {
        let mut scene = scene();
        let lower = scene.lower;
        change(&mut scene, &[lower], true);
        // add_surface(72), not committed.
        grab_request(&mut scene, 0, &[72]);
        assert_eq!(scene.grab.rref(&scene.state).pending().len(), 1);
        move_pointer(&mut scene, 150.0, 50.0);
        button(&mut scene, 1);
        assert!(cleared_queued(&scene));
        assert!(scene.grab.rref(&scene.state).pending().is_empty());
    }
}
```

File: `src/seat.rs`

Find (in `mod tests`, ~4441):
```rust
    #[test]
    fn compositor_mouse_move_binding_starts_drag_and_swallows_button_events() {
```
Replace with:
```rust
    #[test]
    fn a_pointer_binding_press_outside_the_focus_grab_keeps_it() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(170),
            XdgSurfaceId::from(180),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(180),
            XdgToplevelId::from(190),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(900usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);
        let (whitelisted, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(171), client.client_id(), 6),
        );
        state.seats.seat0.focus_grab = Some(crate::input::focus_grab::FocusGrabState {
            grab: crate::clients::Resolved::new(
                client.client_id(),
                crate::protocol_generated::HyprlandFocusGrabV1Id::from(9),
                ObjectId::from(9_000usize),
            ),
            surfaces: vec![whitelisted],
            window: None,
        });
        state.config = RuntimeConfig::parse_for_test(
            r#"
            [mouse_bindings]
            "Super+mouse:left" = { action = "move-window" }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (70.0, 80.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
        assert!(state.seats.seat0.focus_grab.is_some());
        assert!(!dispatcher.test_has_queued_action::<ClientAction>(|action| {
            matches!(action, ClientAction::FocusGrabCleared { .. })
        }));
    }

    #[test]
    fn compositor_mouse_move_binding_starts_drag_and_swallows_button_events() {
```

File: `src/input/pointer_lock.rs`

Find (the end of the last test and of `mod tests`):
```rust
        assert_eq!(setup.state.seats.seat0.active_pointer_lock, Some(setup.lock));
        assert_eq!(lock_events(&setup.dispatcher, true), 2);
    }
}
```
Replace with:
```rust
        assert_eq!(setup.state.seats.seat0.active_pointer_lock, Some(setup.lock));
        assert_eq!(lock_events(&setup.dispatcher, true), 2);
    }

    /// Commit a seat0 focus grab of client 3 whitelisting `surfaces`.
    fn focus_grab(setup: &mut LockSetup, surfaces: &[Resolved<WlSurfaceId>]) {
        let grab = Resolved::new(
            ClientId::from_raw(3),
            crate::protocol_generated::HyprlandFocusGrabV1Id::from(20),
            ObjectId::from(9_020usize),
        );
        let changes = surfaces
            .iter()
            .map(|surface| crate::input::focus_grab::PendingChange { surface: *surface, add: true })
            .collect();
        crate::input::focus_grab::commit(&mut setup.state, &mut setup.dispatcher, grab, changes);
    }

    #[test]
    fn a_focus_grab_on_the_locked_surface_keeps_the_lock() {
        let mut setup = prepare(ConstraintLifetime::Persistent, None, (10.0, 10.0));
        focus_keyboard(&mut setup);
        assert_eq!(setup.state.seats.seat0.active_pointer_lock, Some(setup.lock));
        let surface = setup.surface;
        focus_grab(&mut setup, &[surface]);
        assert!(setup.state.seats.seat0.focus_grab.is_some());
        assert_eq!(setup.state.seats.seat0.active_pointer_lock, Some(setup.lock));
    }

    #[test]
    fn a_focus_grab_elsewhere_releases_the_lock() {
        let mut setup = prepare(ConstraintLifetime::Persistent, None, (10.0, 10.0));
        focus_keyboard(&mut setup);
        assert_eq!(setup.state.seats.seat0.active_pointer_lock, Some(setup.lock));
        let (other, _) = setup.client.insert_object(
            &mut setup.state,
            WlSurface::new(WlSurfaceId::from(6), ClientId::from_raw(3), 6),
        );
        other.try_ref_mut(&mut setup.state).unwrap().test_map(
            ObjectId::from(60usize),
            0,
            0,
            100,
            80,
        );
        setup.state.register_root_surface(other);
        focus_grab(&mut setup, &[other]);
        assert_eq!(
            setup
                .state
                .seats
                .seat0
                .pointer_focus
                .map(|focus| focus.target.surface),
            Some(other)
        );
        assert!(setup.state.seats.seat0.active_pointer_lock.is_none());
    }
}
```

The scene in `focus_grab.rs`: output 200x100, client 1, floating window `lower`
(surface 71, 100x100 at the origin) under floating window `upper` (surface 72,
50x50 at the origin); grab object 9. Pointer (10, 10) is on `upper`, (75, 75)
on `lower`, (150, 50) on nothing (the first test checks this before any grab).
What each test covers, and why it fails without this phase:

1. `motion_outside_stays_on_the_whitelisted_surface`: 2c (without it the pointer goes to `upper` / nothing).
2. `activation_focuses_the_whitelisted_surface_under_the_pointer`: 2a `refocus_inside`.
3. `activation_falls_back_to_the_first_whitelisted_surface`: 2a/2c.
4. `keyboard_focus_cannot_leave_the_whitelist`: 2b.
5. `removing_the_focused_surface_moves_keyboard_focus_on_commit`: 2a/2b/2c.
6. `destroying_the_focused_whitelisted_surface_refocuses_inside`: 2b (the
   destroy path's refocus picks `upper` only because of the normalization).
7. `a_press_on_another_window_clears_first_and_reaches_it`: 2d `EndBefore` (no
   window had focus before the grab, so `upper` is not the focused window; the
   button event comes after the `wl_pointer.enter` on `upper`). Fails with the
   old "press first" rule.
8. `a_press_on_the_focused_window_reaches_the_whitelisted_surface_then_clears`:
   2d `EndAfter` for the window that had focus when the grab started (the button
   comes before the enter on `upper`).
9. `a_press_on_the_desktop_reaches_the_whitelisted_surface_then_clears`: 2d
   `EndAfter` for a press on nothing.
10. `a_press_inside_keeps_the_grab`: guard for 2d. It also passes before 2d is
    written; that is expected, do not STOP for it.
11. `removing_the_last_surface_lets_the_pointer_in_again`: 2a `refocus_after_end`.
12. `destroying_the_grab_lets_the_pointer_in_again`: 2e.
13. `a_press_inside_on_another_window_makes_it_the_focused_window`: 2a
    `classify_press` (inside branch).
14. `a_refused_focus_request_moves_the_focused_window`: 2a
    `note_keyboard_focus_request` + 2b hook; the next press on that window is
    then delivered first.
15. `drag_and_drop_targets_ignore_the_whitelist`: pins the DnD exemption
    (`surface_focus_pick_at_excluding` is not filtered). It passes before this
    phase too; it fails if anyone filters DnD picks. Expected, do not STOP.
16. `a_cleared_grab_drops_its_pending_changes`: 2d (the press clears) + Phase 1 `clear_pending`.
17. `a_pointer_binding_press_outside_the_focus_grab_keeps_it` (`seat.rs`): pins
    "bindings first": a Super+click move on a window outside the whitelist starts
    the move and keeps the grab (no `cleared`). It fails if the 2d end is moved
    above the `[mouse_bindings]` block (that press would be `EndBefore`).
18. `a_focus_grab_on_the_locked_surface_keeps_the_lock` (`pointer_lock.rs`):
    pins that a grab does not suspend constraints. It passes before this phase
    too; it fails if anyone blocks pointer capture during a grab. Expected, do
    not STOP for it.
19. `a_focus_grab_elsewhere_releases_the_lock` (`pointer_lock.rs`): 2c (the
    pointer focus moves to the whitelisted surface, which releases the lock).

**Done when:**
- `cargo fmt -- --check`; no warning (both commands); `cargo test` with only
  the known failures.
- `cargo test input::focus_grab` runs 16 tests, all pass;
  `cargo test a_focus_grab_` runs 2 tests, all pass;
  `cargo test a_pointer_binding_press_outside_the_focus_grab_keeps_it` runs 1
  test, it passes;
  `cargo test hyprland_focus_grab_manager_v1` still runs 17, all pass.
- `cargo test popup_grab`, `cargo test pointer_lock` and `cargo test pointer_confine` pass.
- Exact counts (`rtk proxy` keeps the hook from rewriting the output):
  `rtk proxy grep -cE 'pointer_focus_within_grab|keyboard_focus_within_grab|note_keyboard_focus_request' src/input/focus.rs` prints `3`;
  `rtk proxy grep -cE 'classify_press|end_for_press|GrabPress::' src/seat.rs` prints `7`;
  `rtk proxy grep -c 'fn window_root_at' src/input/pick.rs` prints `1`;
  `rtk proxy grep -c 'focus_grab' src/input/pick.rs` prints `0`.

**Commit** (stage exactly: `src/input/focus_grab.rs`, `src/input/focus.rs`,
`src/input/pick.rs`, `src/seat.rs`, `src/wayland_objects/hyprland_focus_grab_v1.rs`,
`src/input/pointer_lock.rs`; message exactly):
```
Keep seat0 input inside the active focus grab

While a hyprland focus grab is active, seat0's pointer and keyboard focus
stay on whitelisted surfaces, as in Hyprland: motion outside keeps going
to the whitelisted surface. A press outside on a window other than the
grab's focused window ends the grab first and reaches that window; any
other press outside reaches the whitelisted surface, then ends the grab.
Activation focuses the whitelisted surface under the pointer, else the
first one. Input returns to normal when the grab ends.
```

---

## Phase 3: xdg_popup grabs, session lock, layer surfaces, refocus points

**Goal:** the newest of an xdg_popup grab and a focus grab wins; a session lock
and a layer surface that takes the keyboard end the focus grab. Where Hyprland
runs `refocus()` while a grab is active (its focused window closes and nothing
is left to focus; a layer surface with seat0's keyboard or pointer focus
unmaps or is destroyed, unless Hyprland refocuses its visible focused window
instead), the grab ends with `cleared` when the pointer is outside the
whitelist.

### 3a. Activation dismisses an xdg_popup grab, layer and refocus helpers (`src/input/focus_grab.rs`)

File: `src/input/focus_grab.rs`

Find:
```rust
    if !was_active {
        end(state, dispatcher, seat, true);
    }
```
Replace with:
```rust
    if !was_active {
        end(state, dispatcher, seat, true);
        // The newest grab wins, as in Hyprland: activation dismisses an xdg_popup grab.
        if let Some((client_id, popups)) = state.seats[seat].dismiss_popup_grab() {
            dispatcher.dispatch_to(client_id, ClientAction::DismissPopupGrab { popups });
        }
    }
```

Find:
```rust
fn queue_cleared(dispatcher: &mut Dispatcher, grab: Resolved<HyprlandFocusGrabV1Id>) {
```
Replace with:
```rust
/// A layer surface takes the keyboard: it mapped with exclusive or on-demand
/// interactivity, or a mapped one became exclusive (Hyprland
/// `LayerSurface.cpp`). seat0's grab ends with `cleared` unless it whitelists
/// that surface.
pub(crate) fn layer_takes_keyboard(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    surface: Resolved<WlSurfaceId>,
) {
    if state.seats[SeatId::SEAT0].focus_grab_accepts(surface) {
        return;
    }
    end(state, dispatcher, SeatId::SEAT0, true);
}

/// Hyprland `refocus()` (`InputManager.cpp:1842-1844`, then `:562-564`) while
/// `seat` has a grab: the grab ends with `cleared` when the surface under the
/// pointer is not whitelisted and no drag-and-drop runs, and the pointer then
/// enters what is under it. Keyboard focus is left to the caller. Returns
/// whether the grab ended.
pub(crate) fn refocus(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) -> bool {
    if state.seats[seat].focus_grab.is_none() || state.seats[seat].active_drag().is_some() {
        return false;
    }
    let inside = super::scene_pick_for_pointer(state, seat)
        .surface_focus
        .is_some_and(|pick| state.seats[seat].focus_grab_accepts(pick.target.surface));
    if inside {
        return false;
    }
    end(state, dispatcher, seat, true);
    super::focus::refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);
    true
}

/// The window `closed` closed and nothing on its workspace can take keyboard
/// focus. When it is the grab's focused window, Hyprland forgets it and runs
/// `refocus()` (`Window.cpp:1704-1739`: no candidate and an empty workspace).
pub(crate) fn window_closed_without_successor(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    closed: Resolved<WlSurfaceId>,
) {
    let Some(grab) = state.seats[seat].focus_grab.as_mut() else {
        return;
    };
    if grab.window != Some(closed) {
        return;
    }
    grab.window = None;
    refocus(state, dispatcher, seat);
}

/// True when `surface` is seat0's keyboard or pointer focus (Hyprland
/// `WASLASTFOCUS`, `LayerSurface.cpp:290`).
pub(crate) fn seat0_focus_is(state: &State, surface: Resolved<WlSurfaceId>) -> bool {
    let seat = &state.seats[SeatId::SEAT0];
    seat.keyboard_focus
        .is_some_and(|focus| focus.surface == surface)
        || seat
            .pointer_focus
            .is_some_and(|focus| focus.target.surface == surface)
}

/// A layer surface on `output` that had seat0's keyboard or pointer focus was
/// unmapped or destroyed (Hyprland `CLayerSurface::onUnmap`,
/// `LayerSurface.cpp:289-300`, then `refocusLastWindow`,
/// `InputManager.cpp:1853-1903`). Hyprland refocuses its focused window when that
/// window is on a visible workspace of `output`, no exclusive layer surface is
/// mapped and no top or overlay layer surface other than an on-demand one is
/// under the pointer. Otherwise it runs `refocus()`, which ends the grab when the
/// pointer is outside it; the keyboard then keeps or restores its focus.
pub(crate) fn layer_unmapped(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output: Option<crate::state::OutputId>,
) {
    let seat = SeatId::SEAT0;
    let Some(grab) = state.seats[seat].focus_grab.as_ref() else {
        return;
    };
    let window_visible = grab.window.is_some_and(|root| {
        state
            .root_surface_workspace(root)
            .is_some_and(|workspace_id| {
                state.workspace_is_active(workspace_id)
                    && output.is_none_or(|output_id| {
                        state
                            .workspace_output_ids(workspace_id)
                            .contains(&output_id)
                    })
            })
    });
    let exclusive_layer =
        super::focus::topmost_exclusive_layer_focus_with_snapshot(state, None).is_some();
    if window_visible && !exclusive_layer && !keyboard_layer_under_pointer(state, seat) {
        return;
    }
    if refocus(state, dispatcher, seat) {
        super::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
    }
}

/// Post-action that runs `layer_unmapped` once the layer surface object is no
/// longer grabbed: the scene composition and the pointer pick read every layer
/// surface, and the one being handled is grabbed during its own request.
pub(crate) struct LayerUnmapped {
    pub(crate) output: Option<crate::state::OutputId>,
}

impl crate::object::PostAction for LayerUnmapped {
    fn execute(
        self: Box<Self>,
        _client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut crate::clients::ClientDispatcher,
    ) {
        layer_unmapped(state, dispatcher, self.output);
    }
}

/// A top or overlay layer surface whose keyboard interactivity is not on-demand
/// is under the pointer (the layers `refocusLastWindow` looks at first).
fn keyboard_layer_under_pointer(state: &State, seat: SeatId) -> bool {
    use crate::{
        protocol_generated::zwlr_layer_surface_v1::KeyboardInteractivity,
        wayland_objects::zwlr_layer_surface_v1::LayerShellLayer,
    };
    let Some(pick) = super::scene_pick_for_pointer(state, seat).surface_focus else {
        return false;
    };
    let root = state
        .root_surface_for_surface(pick.target.surface)
        .unwrap_or(pick.target.surface);
    let Some(layer) = root
        .try_ref(state)
        .and_then(|surface| surface.layer_surface())
        .and_then(|layer| layer.try_ref(state))
    else {
        return false;
    };
    matches!(layer.layer(), LayerShellLayer::Top | LayerShellLayer::Overlay)
        && layer.keyboard_interactivity() != KeyboardInteractivity::OnDemand as u32
}

fn queue_cleared(dispatcher: &mut Dispatcher, grab: Resolved<HyprlandFocusGrabV1Id>) {
```

### 3b. An xdg_popup grab and the session lock end a focus grab (`src/seat.rs`)

File: `src/seat.rs`

Find (in `begin_popup_grab`, ~2974):
```rust
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    state.seats[seat].start_popup_grab(client_id, popup, popup_surface);
```
Replace with:
```rust
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    // The newest grab wins, as in Hyprland: an xdg_popup grab ends a focus grab.
    crate::input::focus_grab::end(state, dispatcher, seat, true);
    state.seats[seat].start_popup_grab(client_id, popup, popup_surface);
```
(`end` acts on the given seat only, and only seat0 has a focus grab, so a popup
grab on another seat leaves seat0's focus grab alone.)

Find (in `release_seat_input`, ~2206):
```rust
    if let Some((client_id, popups)) = state.seats[seat].dismiss_popup_grab() {
        dispatcher.dispatch_to(client_id, ClientAction::DismissPopupGrab { popups });
    }
    let now = InputTime::now();
```
Replace with:
```rust
    if let Some((client_id, popups)) = state.seats[seat].dismiss_popup_grab() {
        dispatcher.dispatch_to(client_id, ClientAction::DismissPopupGrab { popups });
    }
    // A session lock always wins over a focus grab.
    crate::input::focus_grab::end(state, dispatcher, seat, true);
    let now = InputTime::now();
```

### 3c. A layer surface that takes the keyboard or unmaps with focus (`src/wayland_objects/zwlr_layer_surface_v1.rs`, `apply_commit`, `destroy_impl`)

File: `src/wayland_objects/zwlr_layer_surface_v1.rs`

Find (~716):
```rust
        if capture.unmap {
            self.dismiss_popup_children(client, state, dispatcher);
            self.reset_after_unmap();
        }
```
Replace with:
```rust
        // Hyprland `WASLASTFOCUS` (`LayerSurface.cpp:290`), read before the unmap.
        let unmapped_with_focus =
            capture.unmap && crate::input::focus_grab::seat0_focus_is(state, self.surface);
        if capture.unmap {
            self.dismiss_popup_children(client, state, dispatcher);
            self.reset_after_unmap();
        }

        // Hyprland (`LayerSurface.cpp`): mapping a layer surface that takes the
        // keyboard, or turning a mapped one exclusive, ends a focus grab that
        // does not whitelist it. On-demand only counts while the pointer is free.
        let none = zwlr_layer_surface_v1::KeyboardInteractivity::None as u32;
        let exclusive = zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        let interactivity = self.current.keyboard_interactivity;
        let pointer_constrained = state.seats.seat0.active_pointer_lock.is_some()
            || state.seats.seat0.active_pointer_confine.is_some();
        let takes_keyboard_on_map = capture.map
            && (interactivity == exclusive || (interactivity != none && !pointer_constrained));
        let turned_exclusive = was_mapped
            && self.mapped
            && was_keyboard_interactivity != exclusive
            && interactivity == exclusive;
        if takes_keyboard_on_map || turned_exclusive {
            crate::input::focus_grab::layer_takes_keyboard(state, dispatcher, self.surface);
        }
```
This runs before the existing keyboard refresh of the same function, so the
layer then gets focus through the usual rules. It only reads seat0 and may
clear the grab object's pending list (the grab object is never the object being
handled here).

The unmap check is queued as a post-action (`LayerUnmapped`): `apply_commit`
runs while this layer surface object is grabbed, and the scene composition and
pointer pick that `layer_unmapped` performs would look it up (and panic). The
focus is read before the unmap, as Hyprland reads `WASLASTFOCUS`.

Find (the end of `apply_commit`, followed by `send_configure`):
```rust
                    Some(layout_snapshot),
                );
            }
        }
    }

    fn send_configure(&mut self, size: (u32, u32), dispatcher: &mut ClientDispatcher) {
```
Replace with:
```rust
                    Some(layout_snapshot),
                );
            }
        }

        if unmapped_with_focus {
            dispatcher.dispatch_post_action(crate::input::focus_grab::LayerUnmapped {
                output: self.assigned_output_id,
            });
        }
    }

    fn send_configure(&mut self, size: (u32, u32), dispatcher: &mut ClientDispatcher) {
```

Find (the body of `destroy_impl`; Hyprland unmaps a mapped layer surface on
destroy, `LayerSurface.cpp:142-144`):
```rust
        let this = client.resolve(self.id, state).unwrap();
        self.dismiss_popup_children(client, state, dispatcher);
        if let Some(mut surface) = self.surface.try_grab(state) {
            surface.force_unmap_for_role_dismissal(client, state, dispatcher);
            surface.clear_layer_surface_role(this);
        }
        state.unregister_layer_surface_object(this);
        self.unregister_from_manager(state);
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
        dispatcher.dispatch(crate::clients::ClientManagerAction::LayerShellLayoutChanged);
        for seat in state.seats.ids() {
            crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
        }
```
Replace with:
```rust
        let this = client.resolve(self.id, state).unwrap();
        let unmapped_with_focus =
            self.mapped && crate::input::focus_grab::seat0_focus_is(state, self.surface);
        self.dismiss_popup_children(client, state, dispatcher);
        if let Some(mut surface) = self.surface.try_grab(state) {
            surface.force_unmap_for_role_dismissal(client, state, dispatcher);
            surface.clear_layer_surface_role(this);
        }
        state.unregister_layer_surface_object(this);
        self.unregister_from_manager(state);
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
        dispatcher.dispatch(crate::clients::ClientManagerAction::LayerShellLayoutChanged);
        for seat in state.seats.ids() {
            crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
        }
        if unmapped_with_focus {
            dispatcher.dispatch_post_action(crate::input::focus_grab::LayerUnmapped {
                output: self.assigned_output_id,
            });
        }
```

### 3d. A closing focused window (`src/input/focus.rs`, `src/wayland_objects/wl_surface.rs`)

Hyprland's focused window during a grab is not the keyboard focus (the grab
holds that), so tema's "the focused window closed" path must also fire for the
grab's focused window. When nothing on its workspace can take focus, Hyprland
runs `refocus()` (`Window.cpp:1704-1739`); when something can, it focuses it
(`rawWindowFocus`, refused by the grab but recorded through
`note_keyboard_focus_request`).

File: `src/input/focus.rs`

Find (in `focused_window_close`, ~489):
```rust
        .filter(|seat| {
            state.seats[*seat]
                .keyboard_focus()
                .and_then(|focus| state.root_surface_for_surface(focus.surface))
                == Some(surface)
        })
```
Replace with:
```rust
        .filter(|seat| {
            state.seats[*seat]
                .keyboard_focus()
                .and_then(|focus| state.root_surface_for_surface(focus.surface))
                == Some(surface)
                || state.seats[*seat].focus_grab_window() == Some(surface)
        })
```

Find (the end of `focus_after_focused_window_close`, ~670):
```rust
        set_keyboard_focus(state, dispatcher, seat, Some(candidate));
        return;
    }
    set_keyboard_focus(state, dispatcher, seat, None);
}
```
Replace with:
```rust
        set_keyboard_focus(state, dispatcher, seat, Some(candidate));
        return;
    }
    crate::input::focus_grab::window_closed_without_successor(
        state,
        dispatcher,
        seat,
        close.closed,
    );
    set_keyboard_focus(state, dispatcher, seat, None);
}
```

Find (~1147):
```rust
fn topmost_exclusive_layer_focus_with_snapshot(
```
Replace with:
```rust
pub(crate) fn topmost_exclusive_layer_focus_with_snapshot(
```

File: `src/wayland_objects/wl_surface.rs`

Find (in `delete_self`, ~4483):
```rust
            close.seats.retain(|seat| {
                state
                    .seats
                    .get(*seat)
                    .and_then(|seat_state| seat_state.keyboard_focus())
                    .is_some_and(|focus| focus.surface == object)
            });
```
Replace with:
```rust
            close.seats.retain(|seat| {
                state.seats.get(*seat).is_some_and(|seat_state| {
                    seat_state
                        .keyboard_focus()
                        .is_some_and(|focus| focus.surface == object)
                        || seat_state.focus_grab_window() == Some(object)
                })
            });
```
(An `xdg_toplevel.destroy` records the close before the window is dropped; this
keeps seat0 in that record when the closing window is the grab's focused one.)

### 3e. Tests

File: `src/input/focus_grab.rs`

Find (in the test module's `use crate::{ … }`):
```rust
        protocol_generated::{HyprlandFocusGrabV1Id, WlSurfaceId},
        runner::Dispatcher,
        seat::{handle_pointer_button, handle_pointer_motion_absolute, SeatClientEvent},
```
Replace with:
```rust
        protocol_generated::{HyprlandFocusGrabV1Id, WlSurfaceId, XdgPopupId},
        runner::Dispatcher,
        seat::{handle_pointer_button, handle_pointer_motion_absolute, SeatClientEvent},
```

Find (the end of the last Phase 2 test and of the module):
```rust
        assert!(cleared_queued(&scene));
        assert!(scene.grab.rref(&scene.state).pending().is_empty());
    }
}
```
Replace with:
```rust
        assert!(cleared_queued(&scene));
        assert!(scene.grab.rref(&scene.state).pending().is_empty());
    }

    fn fake_popup() -> Resolved<XdgPopupId> {
        Resolved::new(ClientId::from_raw(1), XdgPopupId::from(60), ObjectId::from(9_060usize))
    }

    #[test]
    fn an_xdg_popup_grab_clears_the_focus_grab() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        change(&mut scene, &[lower], true);
        crate::seat::begin_popup_grab(
            &mut scene.state,
            &mut scene.dispatcher,
            SEAT0,
            ClientId::from_raw(1),
            fake_popup(),
            upper,
        );
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert!(cleared_queued(&scene));
        assert_eq!(keyboard_target(&scene), Some(upper));
    }

    #[test]
    fn activation_dismisses_an_xdg_popup_grab() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        scene
            .state
            .seats
            .seat0
            .start_popup_grab(ClientId::from_raw(1), fake_popup(), upper);
        change(&mut scene, &[lower], true);
        assert!(scene.state.seats.seat0.popup_grab_client().is_none());
        assert!(scene
            .dispatcher
            .test_has_queued_action_for::<ClientAction, ClientId>(
                ClientId::from_raw(1),
                |action| { matches!(action, ClientAction::DismissPopupGrab { .. }) }
            ));
        assert_eq!(scene.state.seats.seat0.focus_grab_owner(), Some(scene.grab));
        assert_eq!(keyboard_target(&scene), Some(lower));
    }

    #[test]
    fn locking_the_session_clears_the_grab() {
        let mut scene = scene();
        let lower = scene.lower;
        change(&mut scene, &[lower], true);
        crate::seat::gate_for_session_lock(&mut scene.state, &mut scene.dispatcher);
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert!(cleared_queued(&scene));
    }

    #[test]
    fn other_seats_are_not_affected() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        let seat1 = crate::seats::create_seat(
            &mut scene.state,
            &mut scene.dispatcher,
            "seat1",
            crate::seats::SeatOrigin::Ipc,
        )
        .unwrap();
        change(&mut scene, &[lower], true);
        assert!(scene.state.seats[seat1].focus_grab.is_none());
        assert!(scene.state.seats[seat1].focus_grab_accepts(upper));
        crate::input::set_keyboard_focus(
            &mut scene.state,
            &mut scene.dispatcher,
            seat1,
            Some(SurfaceFocus::new(upper)),
        );
        assert_eq!(
            scene.state.seats[seat1]
                .keyboard_focus
                .map(|focus| focus.surface),
            Some(upper)
        );
        crate::seat::begin_popup_grab(
            &mut scene.state,
            &mut scene.dispatcher,
            seat1,
            ClientId::from_raw(1),
            fake_popup(),
            upper,
        );
        assert_eq!(scene.state.seats.seat0.focus_grab_owner(), Some(scene.grab));
        assert!(!cleared_queued(&scene));
    }

    fn destroy_surface(scene: &mut Scene, surface: Resolved<WlSurfaceId>) {
        let mut wl_surface = scene
            .state
            .objects
            .grab_object::<WlSurface>(surface.object_id());
        let mut client_dispatcher = scene.client.test_dispatcher(&mut scene.dispatcher);
        wl_surface.delete_self(&mut scene.client, &mut scene.state, &mut client_dispatcher);
        client_dispatcher.drain_post_actions(&mut scene.client, &mut scene.state);
    }

    #[test]
    fn closing_the_focused_window_with_nothing_left_clears_when_the_pointer_is_outside() {
        let mut scene = scene();
        let lower = scene.lower;
        let other = scene
            .state
            .create_workspace(None, Some("other".to_string()));
        let lonely = map_window(&mut scene.state, &mut scene.client, other, 73, 40);
        move_pointer(&mut scene, 150.0, 50.0);
        change(&mut scene, &[lower], true);
        // A refused focus request makes `lonely` the grab's focused window.
        focus_keyboard(&mut scene, Some(lonely));
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), Some(lonely));
        destroy_surface(&mut scene, lonely);
        assert!(scene.state.seats.seat0.focus_grab.is_none());
        assert!(cleared_queued(&scene));
    }

    #[test]
    fn closing_the_focused_window_with_a_successor_keeps_the_grab() {
        let mut scene = scene();
        let (lower, upper) = (scene.lower, scene.upper);
        move_pointer(&mut scene, 150.0, 50.0);
        change(&mut scene, &[lower], true);
        focus_keyboard(&mut scene, Some(upper));
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), Some(upper));
        // `lower` is left on the workspace: Hyprland focuses it, no refocus.
        destroy_surface(&mut scene, upper);
        assert!(scene.state.seats.seat0.focus_grab.is_some());
        assert!(!cleared_queued(&scene));
        assert_eq!(keyboard_target(&scene), Some(lower));
    }

    #[test]
    fn closing_another_window_keeps_the_grab() {
        let mut scene = scene();
        let lower = scene.lower;
        let other = scene
            .state
            .create_workspace(None, Some("other".to_string()));
        let lonely = map_window(&mut scene.state, &mut scene.client, other, 73, 40);
        move_pointer(&mut scene, 150.0, 50.0);
        change(&mut scene, &[lower], true);
        assert_eq!(scene.state.seats.seat0.focus_grab_window(), None);
        destroy_surface(&mut scene, lonely);
        assert!(scene.state.seats.seat0.focus_grab.is_some());
        assert!(!cleared_queued(&scene));
    }
}
```

File: `src/wayland_objects/zwlr_layer_surface_v1.rs`

Find (the last line of the last test of `mod tests`, followed by the end of the
test and of the module):
```rust
        assert_eq!(layer_surface.committed, LayerSurfaceState::new(LayerShellLayer::Top));
    }
}
```
Replace with:
```rust
        assert_eq!(layer_surface.committed, LayerSurfaceState::new(LayerShellLayer::Top));
    }

    /// An active focus grab of client 4 on seat0 whitelisting only `surface`.
    fn focus_grab_on(state: &mut State, surface: Resolved<WlSurfaceId>) {
        state.seats.seat0.focus_grab = Some(crate::input::focus_grab::FocusGrabState {
            grab: Resolved::new(
                ClientId::from_raw(4),
                crate::protocol_generated::HyprlandFocusGrabV1Id::from(9),
                ObjectId::from(9_000usize),
            ),
            surfaces: vec![surface],
            window: None,
        });
    }

    fn focus_grab_cleared(dispatcher: &Dispatcher) -> bool {
        dispatcher.test_has_queued_action_for::<crate::clients::ClientAction, ClientId>(
            ClientId::from_raw(4),
            |action| matches!(action, crate::clients::ClientAction::FocusGrabCleared { .. }),
        )
    }

    /// Maps a top layer surface (wl_surface 3 of client 1) with `interactivity`
    /// while a focus grab whitelists `wl_surface 30` of client 1, or the layer
    /// itself when `whitelist_layer`. Returns the state, the dispatcher, the
    /// client and the layer's wl_surface.
    fn map_layer_during_focus_grab(
        interactivity: zwlr_layer_surface_v1::KeyboardInteractivity,
        whitelist_layer: bool,
    ) -> (State, Dispatcher, Client, Resolved<WlSurfaceId>) {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1280, 800));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let surface_id = WlSurfaceId::from(3u32);
        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(surface_id, client.client_id(), 6));
        state.register_root_surface(surface_resolved);
        let (other, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(30u32), client.client_id(), 6),
        );
        focus_grab_on(&mut state, if whitelist_layer { surface_resolved } else { other });

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let layer_id = ZwlrLayerSurfaceV1Id::from(10u32);
        let mut layer = ZwlrLayerSurfaceV1::new(
            layer_id,
            fake_layer_manager(2),
            4,
            surface_resolved,
            Some(output_id),
            LayerShellLayer::Top,
            "menu".to_string(),
        );
        layer.assigned_output_id = Some(output_id);
        layer.initial_commit_complete = true;
        layer.initial_commit_requested = true;
        layer.current.anchor = ANCHOR_MASK;
        layer.current.keyboard_interactivity = interactivity as u32;
        layer.committed = layer.current;
        layer.last_acked = Some(LayerConfigure { serial: 1, width: 1280, height: 800 });
        let (layer_resolved, _) = client.insert_object(&mut state, layer);
        state.register_layer_surface_object(layer_resolved);
        {
            let surface = surface_resolved.ref_mut(&mut state);
            surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher,
                )
                .unwrap();
            surface.set_layer_surface_impl(layer_resolved);
        }

        let pixels = vec![0u8; 16];
        let (buffer, _) = client.insert_object(
            &mut state,
            crate::wayland_objects::wl_buffer::WlBuffer::new(
                crate::wayland_objects::wl_buffer::NewWlBufferParams {
                    id: crate::protocol_generated::WlBufferId::from(17u32),
                    offset: 0,
                    width: 2,
                    height: 2,
                    stride: 8,
                    format: &crate::drm::ARGB8888,
                    mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&pixels),
                },
            )
            .unwrap(),
        );
        let mut attach = RawEvent::new(surface_id.into(), 1, 3);
        attach.id(buffer.wayland_id());
        attach.int(0);
        attach.int(0);
        for request in [attach, RawEvent::new(surface_id.into(), 6, 0)] {
            let mut surface = client.grab_object(surface_id, &mut state);
            surface
                .on(
                    &mut client,
                    &mut state,
                    crate::test_support::raw_request_from_event(request),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        drop(client_dispatcher);
        (state, dispatcher, client, surface_resolved)
    }

    /// Unmaps the layer surface of `map_layer_during_focus_grab` (null buffer, commit).
    fn unmap_layer(state: &mut State, dispatcher: &mut Dispatcher, client: &mut Client) {
        let surface_id = WlSurfaceId::from(3u32);
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        let mut attach = RawEvent::new(surface_id.into(), 1, 3);
        attach.uint(0);
        attach.int(0);
        attach.int(0);
        for request in [attach, RawEvent::new(surface_id.into(), 6, 0)] {
            let mut surface = client.grab_object(surface_id, state);
            surface
                .on(
                    client,
                    state,
                    crate::test_support::raw_request_from_event(request),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        client_dispatcher.drain_post_actions(client, state);
    }

    #[test]
    fn mapping_an_exclusive_layer_outside_the_whitelist_clears_the_focus_grab() {
        let (state, dispatcher, _, layer_root) = map_layer_during_focus_grab(
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            false,
        );
        assert!(state.seats.seat0.focus_grab.is_none());
        assert!(focus_grab_cleared(&dispatcher));
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(layer_root))
        );
    }

    #[test]
    fn mapping_an_on_demand_layer_outside_the_whitelist_clears_the_focus_grab() {
        let (state, dispatcher, _, _) = map_layer_during_focus_grab(
            zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand,
            false,
        );
        assert!(state.seats.seat0.focus_grab.is_none());
        assert!(focus_grab_cleared(&dispatcher));
    }

    #[test]
    fn mapping_a_layer_without_keyboard_keeps_the_focus_grab() {
        let (state, dispatcher, _, _) =
            map_layer_during_focus_grab(zwlr_layer_surface_v1::KeyboardInteractivity::None, false);
        assert!(state.seats.seat0.focus_grab.is_some());
        assert!(!focus_grab_cleared(&dispatcher));
    }

    #[test]
    fn mapping_a_whitelisted_exclusive_layer_keeps_the_focus_grab() {
        let (state, dispatcher, _, layer_root) = map_layer_during_focus_grab(
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            true,
        );
        assert!(state.seats.seat0.focus_grab.is_some());
        assert!(!focus_grab_cleared(&dispatcher));
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(layer_root))
        );
    }

    #[test]
    fn an_exclusive_layer_mapped_before_the_grab_does_not_end_it() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        let root_object_id = insert_root_surface(&mut state, 51);
        let root = resolved_wl_surface(&state, root_object_id);
        state
            .objects
            .get_mut(root_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(251usize), 0, 0, 200, 40);
        let mut layer_surface = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(61u32),
            fake_layer_manager(2),
            5,
            root,
            Some(output_id),
            LayerShellLayer::Top,
            "launcher".to_string(),
        );
        layer_surface.assigned_output_id = Some(output_id);
        layer_surface.initial_commit_complete = true;
        layer_surface.initial_commit_requested = true;
        layer_surface.mapped = true;
        layer_surface.current.keyboard_interactivity =
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive as u32;
        layer_surface.committed = layer_surface.current;
        let (_, layer_oid) = state.insert_object(layer_surface);
        let layer =
            Resolved::new(ClientId::from_raw(1), ZwlrLayerSurfaceV1Id::from(61u32), layer_oid);
        let mut dispatcher = Dispatcher::default();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let mut surface = state.objects.grab_object::<WlSurface>(root_object_id);
            assert!(surface
                .set_role(
                    crate::wayland_objects::wl_surface::Role::LayerSurface,
                    &mut client_dispatcher
                )
                .is_ok());
            surface.set_layer_surface_impl(layer);
        }
        state.register_layer_surface_object(layer);
        let other_object_id = insert_root_surface(&mut state, 53);
        let other = resolved_wl_surface(&state, other_object_id);
        focus_grab_on(&mut state, other);
        crate::input::refresh_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert!(state.seats.seat0.focus_grab.is_some());
        assert!(!focus_grab_cleared(&dispatcher));
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(other))
        );
    }

    #[test]
    fn unmapping_the_focused_whitelisted_layer_clears_the_focus_grab() {
        let (mut state, mut dispatcher, mut client, layer_root) = map_layer_during_focus_grab(
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            true,
        );
        assert_eq!(
            state.seats.seat0.keyboard_focus(),
            Some(crate::input::SurfaceFocus::new(layer_root))
        );
        unmap_layer(&mut state, &mut dispatcher, &mut client);
        assert!(state.seats.seat0.focus_grab.is_none());
        assert!(focus_grab_cleared(&dispatcher));
    }

    #[test]
    fn unmapping_the_focused_layer_keeps_the_focus_grab_while_its_window_is_visible() {
        let (mut state, mut dispatcher, mut client, _) = map_layer_during_focus_grab(
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
            true,
        );
        let output_id = state.outputs.iter().next().unwrap().0;
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (window_root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(40u32), client.client_id(), 6),
        );
        state.register_root_surface(window_root);
        crate::test_support::insert_window(&mut state, window_root);
        let _ = state.assign_root_surface_to_workspace(window_root, workspace_id);
        state.seats.seat0.focus_grab.as_mut().unwrap().window = Some(window_root);
        unmap_layer(&mut state, &mut dispatcher, &mut client);
        assert!(state.seats.seat0.focus_grab.is_some());
        assert!(!focus_grab_cleared(&dispatcher));
    }
}
```

What each test covers:
1. `an_xdg_popup_grab_clears_the_focus_grab`: 3b `begin_popup_grab`.
2. `activation_dismisses_an_xdg_popup_grab`: 3a.
3. `locking_the_session_clears_the_grab`: 3b `release_seat_input`.
4. `other_seats_are_not_affected`: seat-keyed code; it passes before Phase 3
   too (it pins the seat0-only decision against later changes). Expected, do not
   STOP for it.
5. `mapping_an_exclusive_layer_outside_the_whitelist_clears_the_focus_grab`: 3c.
6. `mapping_an_on_demand_layer_outside_the_whitelist_clears_the_focus_grab`: 3c.
7. `mapping_a_layer_without_keyboard_keeps_the_focus_grab`: guard for 3c (passes before it).
8. `mapping_a_whitelisted_exclusive_layer_keeps_the_focus_grab`: guard for 3c (passes before it).
9. `an_exclusive_layer_mapped_before_the_grab_does_not_end_it`: pins 2b's order
   (passes before 3c). Tests 7-9 are expected to pass without 3c; do not STOP.
10. `closing_the_focused_window_with_nothing_left_clears_when_the_pointer_is_outside`
    (`focus_grab.rs`): 3d + 3a `window_closed_without_successor` / `refocus`
    (the closed window is alone on an inactive workspace, the pointer is on
    nothing).
11. `closing_the_focused_window_with_a_successor_keeps_the_grab`: guard for 3d
    (`lower` is left to focus, so Hyprland does not refocus). Passes before 3d.
12. `closing_another_window_keeps_the_grab`: guard for 3d (the closed window is
    not the grab's focused window). Passes before 3d.
13. `unmapping_the_focused_whitelisted_layer_clears_the_focus_grab`
    (`zwlr_layer_surface_v1.rs`): 3c `LayerUnmapped` + 3a `layer_unmapped` (no
    focused window, pointer on nothing).
14. `unmapping_the_focused_layer_keeps_the_focus_grab_while_its_window_is_visible`:
    guard for 3c (the grab's focused window is on the active workspace).
    Passes before 3c. Tests 11, 12 and 14 are expected to pass without the code
    they guard; do not STOP.

**Done when:**
- `cargo fmt -- --check`; no warning (both commands); `cargo test` with only
  the known failures.
- `cargo test focus_grab` runs 49 tests, all pass: 17 manager tests, 23
  `input::focus_grab` tests, the 2 `a_focus_grab_*` pointer-lock tests,
  `a_pointer_binding_press_outside_the_focus_grab_keeps_it` and the 6 layer
  tests whose names contain `focus_grab`. `cargo test input::focus_grab` runs
  23. `cargo test an_exclusive_layer_mapped_before_the_grab_does_not_end_it`
  passes. If a count differs, STOP and report the list.
- `cargo test popup`, `cargo test session_lock`, `cargo test lock_notif` and
  `cargo test zwlr_layer_surface` pass.
- Exact counts (`rtk proxy` keeps the hook from rewriting the output):
  `rtk proxy grep -cF 'focus_grab::end(' src/seat.rs` prints `2`;
  `rtk proxy grep -c 'layer_takes_keyboard' src/wayland_objects/zwlr_layer_surface_v1.rs` prints `1`;
  `rtk proxy grep -c 'focus_grab::LayerUnmapped' src/wayland_objects/zwlr_layer_surface_v1.rs` prints `2`;
  `rtk proxy grep -cE 'window_closed_without_successor|focus_grab_window' src/input/focus.rs` prints `2`;
  `rtk proxy grep -c 'focus_grab_window' src/wayland_objects/wl_surface.rs` prints `1`.

**Commit** (stage exactly: `src/input/focus_grab.rs`, `src/input/focus.rs`,
`src/seat.rs`, `src/wayland_objects/zwlr_layer_surface_v1.rs`,
`src/wayland_objects/wl_surface.rs`; message exactly):
```
End focus grabs for popup grabs, locks, layers and refocus

The newest grab wins between an xdg_popup grab and a hyprland focus grab,
as in Hyprland. Locking the session ends the focus grab with cleared, and
so does mapping a layer surface that takes the keyboard (exclusive, or
on-demand while the pointer is free) or turning one exclusive, unless the
grab whitelists it. Where Hyprland runs refocus() (its focused window
closes with nothing left to focus, a focused layer surface unmaps), the
grab ends when the pointer is outside the whitelist.
```

---

## Phase 4: documentation

**Goal:** `ARCHITECTURE.md` section 5.14.

File: `ARCHITECTURE.md`

Find:
```markdown
## 6. Linux Graphics Stack: The Lower Half
```
Replace with:
```markdown
## 5.14 Focus grab

`hyprland_focus_grab_manager_v1` lets a shell (quickshell, AGS) keep input on
its own surfaces while a panel or menu is open. It is hidden from sandboxed
clients. A `hyprland_focus_grab_v1` object queues `add_surface` and
`remove_surface` (the last request for a surface wins) and applies them on
`commit`. The protocol names no seat, so a grab acts on seat0 only; other seats
are not affected. tema follows Hyprland's observable behaviour.

The committed whitelist of the active grab lives on seat0, in
`SeatState::focus_grab` (`src/input/focus_grab.rs`), never on the client's
object. A commit that makes the whitelist non-empty activates the grab. The
newest grab wins: another focus grab, of any client, ends with `cleared`, and an
xdg_popup grab is dismissed. A commit that empties the whitelist ends the grab
with `cleared`; destroying the object or disconnecting ends it without. A
commit while the session is locked leaves the grab inert and sends nothing. A
destroyed surface leaves the whitelist at once. Every end with `cleared` drops
the object's uncommitted changes. `cleared` travels as
`ClientAction::FocusGrabCleared` and is dropped if that grab is active again by
the time the client handles it.

While a grab is active:
- seat0's pointer focus is always a whitelisted surface (the surface itself,
  not its subsurfaces or popups): the one under the pointer, else the last one
  it had, else the first committed one. Motion outside keeps going to it with
  coordinates outside the surface. Drag-and-drop targets are not restricted;
- a button press outside ends the grab with `cleared`, and the pointer and the
  keyboard move to what was clicked. When the press lands on a window other
  than the grab's focused window (and the pointer is not constrained) the grab
  ends first and the press reaches that window; otherwise (desktop, layer
  surface, the focused window) the press reaches the whitelisted surface first.
  The grab's focused window is Hyprland's `focusState()->window()`: the window
  focused when the grab started, then the last window a focus request or a
  press named (`FocusGrabState::window`). Pointer bindings and decoration
  actions run first and keep the grab;
- keyboard focus normalization keeps seat0's focus on a whitelisted surface: on
  activation the one under the pointer, else the current one, else the first
  committed one. Compositor key bindings still run;
- pointer constraints follow pointer focus as usual.

A session lock, a new xdg_popup grab, and a layer surface that maps with
exclusive (or, with the pointer free, on-demand) keyboard interactivity or turns
exclusive end the grab with `cleared`, unless that layer surface is whitelisted.
So does Hyprland's `refocus()` with the pointer outside the whitelist
(`focus_grab::refocus`): when the grab's focused window closes and nothing on
its workspace can take focus, and when a layer surface with seat0's keyboard or
pointer focus unmaps or is destroyed while the focused window is not visible on
its output, an exclusive layer surface is mapped, or a top/overlay layer
surface (not on-demand) is under the pointer. Window maps and workspace and VT
switches leave it. When the client empties or destroys its grab, the pointer
focus is refreshed and the keyboard keeps its focus when still usable.

## 6. Linux Graphics Stack: The Lower Half
```
(`LOCK_NOTIFY_PLAN.md` added section 5.13 there; 5.14 lands after it, which is
the intended order.)

No config change, so `config.toml.example` is untouched. `README.md` has no
protocol list.

**Done when:** `rtk proxy grep -c '^## 5.14 Focus grab' ARCHITECTURE.md` prints
`1`; `rtk proxy grep -nE '^## (5\.13|5\.14|6\.)' ARCHITECTURE.md` lists `5.13`,
then `5.14`, then `6.` (three lines, in that order); `cargo test` still green
(no code change).

**Commit** (stage exactly `ARCHITECTURE.md`; message exactly):
```
Document hyprland-focus-grab in ARCHITECTURE.md

Add section 5.14: the seat0 whitelist, how pointer and keyboard input
follow it, and what ends a grab.
```

---

## Manual tests (cannot run in the executor's environment; list them in the report)

1. quickshell: a `PopupWindow`/`PanelWindow` with `HyprlandFocusGrab { windows: [popup]; active: true; onCleared: popup.visible = false }`.
   Open it: the keyboard goes to the popup; moving the pointer over other
   windows shows no hover there (the popup keeps receiving motion); clicking
   another window (not the one focused before the popup opened) closes the
   popup, and that window gets keyboard focus and the click itself (e.g. a
   button in it activates on that first click). Clicking the window that was
   focused before the popup opened, or the desktop, closes the popup without
   delivering the click there (`WAYLAND_DEBUG=1` on the shell shows the
   `wl_pointer.button` arriving on the popup).
2. Same, with two whitelisted windows (bar + popup): clicking the bar keeps the
   grab; a compositor key binding (workspace switch) still works and the popup
   keeps the keyboard; Super+drag on a non-whitelisted window starts the move
   and keeps the grab.
3. Open the grab, then a launcher with exclusive keyboard (fuzzel/wofi as layer
   shell): the popup gets `cleared`, the launcher has the keyboard. With the
   launcher already open before the grab, the grab keeps the keyboard.
4. Open the grab, then lock (`hyprlock` or `swaylock`): `cleared`, the lock
   surface has the keyboard; after unlock, no grab is active. Opening the popup
   while locked sends no `cleared`.
5. Open the grab and right-click inside a whitelisted window that opens an
   xdg_popup menu with a grab: the focus grab gets `cleared` (Hyprland does the
   same).
6. A game or remote-desktop window with a pointer lock, whitelisted: the lock
   stays while the grab is active.
7. `WAYLAND_DEBUG=1` on the client: `hyprland_focus_grab_v1#N.cleared()` appears
   once per compositor-ended grab, never after the client's own `destroy`.
8. A sandboxed client (flatpak, or `wayland-info` started through a
   security-context listener) does not list `hyprland_focus_grab_manager_v1`.
9. Open the grab with the pointer outside the popup, then close the focused
   window with a key binding while it is the only window of its workspace: the
   popup gets `cleared`. With another window left on that workspace, the grab
   stays.
10. A quickshell popup that hides its layer surface without ending the grab
    (or a layer-shell launcher whitelisted by the grab, closed with Escape):
    with no focused window visible on that output, or the pointer on a bar
    (top layer, interactivity `none`), the grab gets `cleared`; with a visible
    focused window and the pointer over it, the grab stays.

## Risks / things the executor must STOP on

- Any Find block that is not found exactly once in its file.
- `src/clients.rs`: `LOCK_NOTIFY_PLAN.md` added its own `ClientAction` variant
  and arm; the anchors above only quote the `ShortcutsInhibitorState` variant
  and arm, and the new lines go right after them. If the anchor text itself
  changed, STOP.
- `src/seat.rs` `release_seat_input`: if the 3b anchor no longer matches (an
  earlier track B plan changed that function), STOP.
- `src/input/focus.rs`: the 2b anchor must be inside
  `normalize_keyboard_focus_with_snapshot`, the 2c anchor inside
  `refresh_pointer_focus_at`. If one sits in another function, STOP.
- `src/seat.rs`: the three 2d anchors must be inside `handle_pointer_button_at`:
  the first right before the `[mouse_bindings]` block (it is the only
  `apply_pointer_press_keyboard_focus` call in that function), the other two
  after it. 2d uses `duplicate_press`, `serial` and `PointerPressState` from that
  function and module; if one is missing or renamed, STOP.
- `src/input/pick.rs`: `window_root_at` uses the private helpers
  `compose_global_root_order`, `compose_output`, `pointer_output` and
  `try_pick_root` of the same file, and mirrors `scene_pick_at_excluding`. If
  one of them is missing or has another signature, STOP.
- `src/input/focus.rs`: the second 2b anchor must be the start of
  `set_keyboard_focus_with_snapshot`; the 3d anchors must be inside
  `focused_window_close` and at the end of `focus_after_focused_window_close`.
  If not, STOP.
- `src/wayland_objects/zwlr_layer_surface_v1.rs`: the 3c end-of-`apply_commit`
  anchor must be followed by `fn send_configure`, and the `destroy_impl` anchor
  must be that function's whole body. If not, STOP. Never call
  `layer_unmapped` directly from `apply_commit` or `destroy_impl`: the layer
  object is grabbed there and the scene composition would panic; the
  `LayerUnmapped` post-action exists for that.
- Done-when counts use `rtk proxy grep -c…`: the user's hook rewrites plain
  `rg`/`grep` output, `rtk proxy` prints the raw count. If `rtk` is not
  installed, run the same `grep -c…` without `rtk proxy`.
- `is_none_or` (2a) needs Rust 1.82+; the repository already uses it
  (`src/wayland_objects/pointer_constraint.rs`). If it fails to compile, STOP.
- If the first assertions of `motion_outside_stays_on_the_whitelisted_surface`
  (before any grab) fail, the floating window placement differs from what this
  plan measured: STOP and report the actual pointer targets.
- `GLOBAL_SHORTCUTS_PLAN.md` (next in the track) changes key dispatch in
  `handle_keyboard_key_at`; this plan does not touch that function.
