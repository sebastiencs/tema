# `pointer-warp-v1` — implementation plan

## Goal

Implement `wp_pointer_warp_v1` (version 1) so that a client can move the pointer
to a position on a surface of the window tree that has pointer focus. Users:
SDL3 / games (`SDL_WarpMouseInWindow`), Wine, Xwayland (`XWarpPointer` inside
the focused X window), toolkits that re-center the pointer.

Spec: `/usr/share/wayland-protocols/staging/pointer-warp/pointer-warp-v1.xml`
(in a toolbox: `/run/host/usr/share/...`).

| Interface | Requests (opcode) | Events | Errors |
|---|---|---|---|
| `wp_pointer_warp_v1` | `destroy` (0, destructor), `warp_pointer(surface: object<wl_surface>, pointer: object<wl_pointer>, x: fixed, y: fixed, serial: uint)` (1) | none | none |

The spec says the compositor *should* honor the request when the surface has
pointer focus (including during an implicit grab), *should* reject it when the
enter serial is wrong or the position is outside the surface, and that the enter
serial may come from any surface of the client. A refused request is silent: the
protocol has no error code and no failure event.

**Prerequisite:** Phase 0 of `PROTOCOLS_ROUND2_PLAN.md` is done (generated types
exist, `{ wp_pointer_warp_v1, WpPointerWarpV1 },` is a stub in `fake_obj!`).

Three phases, in order, one commit each, tree green after each (`cargo build`
with no new warnings, `cargo test`). `src/main.rs` has `#![allow(dead_code)]`,
so Phase 1's not-yet-called functions do not warn. Every design choice is made
below. Decisions marked **DEFAULT — Qn** are open questions for the user:
implement the DEFAULT, do not wait. If the code differs from this plan (a
function is gone, a signature differs, a block is not near the hinted line),
**stop and report** instead of improvising. Line numbers are hints taken at
commit `7c706e1` (before Phase 0 and before the earlier plans of this round);
search for the named symbol.

Reference behavior (not code):
- Hyprland `~/github/Hyprland/src/protocols/PointerWarp.cpp`: requires
  `pointerFocus == surface` exactly; position inside the window main-surface box
  (or layer box) with a 1px margin; serial checked with `serialValid` (enter
  serial or a recorded button serial); `warpTo` then `wl_pointer.motion` + `frame`;
  no check of constraints, grabs or session lock. Not on the sandbox allow-list
  (`ProtocolManager.cpp` `isGlobalPrivileged`, `ALLOWED_WHITELIST`).
- jay `~/github/jay/src/ifs/wl_seat/wp_pointer_warp_v1.rs` and
  `handle_position_hint_requests` in `src/ifs/wl_seat.rs:2166`: serial must equal
  the client's last enter serial; the pointer node must belong to the client
  (any surface of it); the move is queued and applied later only if
  `node_at(new position)` belongs to the same client; it goes through the normal
  absolute-motion path (`motion_event_abs(.., Warp)`), so constraints and focus
  logic apply (focus may move between the client's surfaces). Integration test
  `src/it/tests/t2025_09_03_pointer_warp.rs`.
- `wl_pointer.warp` (wayland.xml, since 11): "pointer location change … not due
  to events on the input device"; must not share a frame with `enter`/`motion`.

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Module `protocol_generated::wp_pointer_warp_v1`.
- Id type `WpPointerWarpV1Id`.
- `impl Constants for crate::wayland_objects::wp_pointer_warp_v1::WpPointerWarpV1`
  with `INTERFACE_NAME = "wp_pointer_warp_v1"`, `INTERFACE_VERSION = 1`.
- `wp_pointer_warp_v1::Request::Destroy` (opcode 0).
- `wp_pointer_warp_v1::Request::WarpPointer { surface: WlSurfaceId, pointer: WlPointerId, x: f32, y: f32, serial: u32 }`
  (opcode 1; wire order `surface`, `pointer`, `x`, `y`, `serial`; `fixed` is
  parsed by `RawRequest::fixed()` as `int / 256.0` into `f32`, like
  `zwp_locked_pointer_v1::Request::SetCursorPositionHint`).
- No `Event` and no `Error` enum are used (the interface has none).

If a name differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**Terms.**
- *focus*: `state.seat.pointer_focus`, a `SurfaceFocusPick { target, rect }`.
- *same tree*: two surfaces of the same client whose
  `State::root_surface_for_surface` (`src/state.rs:3693`; walks popups to their
  parent and subsurfaces to their parent) is the same `Some(root)`. A surface is
  in the same tree as itself.
- *target rect*: the `SurfaceRect` the pick would give `surface`. For the focus
  surface it is `focus.rect`. For another surface it is `surface_pick_rect`
  (new, below), which mirrors `hit_test_subtree` (`src/input/pick.rs:541`): a
  root is hit with base `(0, 0)` (`try_pick_root`, `pick.rs:204`), a popup with
  base `State::surface_scene_origin(popup)`, a subsurface with base
  `parent rect origin + current_subsurface_position()`, and every surface then
  adds its own `on_screen` offset (`WlSurface::root_position()`, which for a
  non-root surface holds the accumulated `wl_surface.offset`), with
  `logical_size()` as size. `pick::surface_global_origin` (`pick.rs:76`) is
  **not** used: it leaves out the `on_screen` offset of non-root surfaces, so
  its origin can differ from the pick rect.

**Acceptance checks.** `warp_pointer` is honored only if **all** of these hold,
checked in this order. The first failing check refuses the warp; a refusal
changes nothing and sends nothing (a `log::debug!` line only).

| # | Check | Refusal (`WarpRefusal::…`) | Why |
|---|---|---|---|
| 0 | `surface` and `pointer` ids resolve for this client | — (protocol: `resolve_or_disconnect` disconnects, like every object argument in tema) | standard invalid-object handling |
| 1 | `state.session_active` (`src/state.rs:1150`) | `SessionInactive` | VT switched away / session paused. `quiesce_for_session_pause` (`src/seat.rs:1909`) clears focus, but `refresh_scene_focus` (`src/input/focus.rs:207`) can restore pointer focus while paused; nothing may move the pointer then. |
| 2 | `!state.session_lock.input_gated()` | `SessionLocked` | DEFAULT — Q4. No client moves the pointer while locked (not even the locker). Fail closed; lock screens do not need warps. |
| 3 | `state.seat.pointer_interactive_grab.is_none() && state.seat.active_drag().is_none()` | `CompositorGrab` | A compositor move/resize grab owns the pointer (and already cleared pointer focus, `clear_pointer_focus_for_compositor_grab`, `src/input/grab.rs:948`). During DnD and `xdg_toplevel_drag_v1` (it rides on `active_drag`) the pointer drives the drag; a warp would teleport the drag. An xdg **popup grab** is *not* refused: focus is then on the grabbing client's surfaces, and check 8 picks through `surface_focus_pick_at`, which already filters by the popup-grab client. |
| 4 | focus is `Some(focus)` and `surface` is in the same tree as `focus.target.surface` | `NotPointerFocus` | Q2 (decided by the coordinator): the focus surface itself, or any surface of its root tree (e.g. the client names its toplevel while focus is on a covering GL/video subsurface, or names a popup of its toplevel). tema has no implicit-grab focus stickiness (focus is re-picked on every motion, `refresh_pointer_focus`), so "has pointer focus, including during an implicit grab" is covered. |
| 5 | the latest `wl_pointer.enter` tema queued went to this client and its serial equals `serial` (`SeatState::pointer_enter_serial_matches`) | `WrongSerial` | Spec. Button serials are **not** accepted (unlike Hyprland's `serialValid`). tema records the enter when it is *queued* (`record_pointer_enter`, `src/input/focus.rs:773`), so a newer enter the client has not read yet makes its older serial fail. Intentional: the client warps with the serial it saw, and the focus has moved since. |
| 6 | `state.seat.active_pointer_lock.is_none()` | `PointerLocked` | DEFAULT — Q3. A locked pointer must not move (`zwp_locked_pointer_v1`); the client has `set_cursor_position_hint` for the unlock position. Moving `pointer_pos` under a lock would also desync `warp_to_committed_hint` (`src/input/pointer_lock.rs:261`). Hyprland does not check this. |
| 7 | the target rect exists, and the **effective** local point (after the rounding below) satisfies `0 <= x < rect.width`, `0 <= y < rect.height` | `OutsideSurface` | Spec "reject if outside of the surface". DEFAULT — Q5: strict, no 1px margin (Hyprland allows 1px). An unmapped target (no logical size) has no rect and is refused here. |
| 8 | `crate::input::pick::surface_focus_pick_at(state, destination)` is `Some(hit)`, `hit.target.surface` is in the same tree as `surface`, and when `hit.target.surface == surface` also `hit.rect == rect` | `NotTopmostAtPoint` | The point must accept input (input region), lie on an output, and not be covered by another client's surface. A covering surface **of the same tree** is accepted: the pointer lands on it (that is where input goes). The rect comparison refuses a warp computed from a stale or mismatched rect. |
| 9 | if `state.seat.active_pointer_confine` is set: it belongs to `hit.target.surface` and the hit-local point lies in its effective region (`pointer_confine::active_confine_allows`) | `OutsideConfinement` | A confined pointer must stay in the region and on its surface. Refuse rather than clip. |

**Destination and rounding.**
`logical = (rect.x + x, rect.y + y)`;
`destination = state.visual_pointer_for_surface(surface, logical)` (`src/state.rs:3198`;
identity unless the window has a render mapping).
When at least one output exists (`state.outputs.iter().next().is_some()`, the
same test as `scene_pick_at_excluding`, `src/input/pick.rs:36`), round it:
`destination = (destination.0.round(), destination.1.round())`. Reason:
`clamp_pointer_to_outputs` (`src/seat.rs:2357-2365`) rounds `pointer_pos` to
integers on every move when outputs exist, so the pointer really ends on the
rounded point (e.g. `x = 99.5` on a 100-wide surface would end at 100, outside).
Then `effective = state.logical_pointer_for_surface(surface, destination) - (rect.x, rect.y)`
(`src/state.rs:3182`) is what check 7 tests. Check 8 picks at the rounded
`destination`. Without outputs (unit tests without an output) nothing is rounded.

**Coordinates.** `x`, `y` arrive in the client's wire space. Convert with
`dispatcher.wire_scale().to_logical_f64(f64::from(v))` (as
`zwp_locked_pointer_v1.rs` `logical_fixed` does). This matters for Xwayland,
which has a wire scale.

**Applying an accepted warp.** `hit_local = state.logical_pointer_for_surface(hit.target.surface, destination) - (hit.rect.x, hit.rect.y)`.
1. `let old = state.seat.pointer_position();`
2. If `hit.target.surface == focus.target.surface` (focus does not change):
   `state.seat.pointer_focus = Some(hit);` then reuse the existing helper
   `crate::input::pointer_confine::warp_pointer(state, dispatcher, hit, hit_local)`
   (`src/input/pointer_confine.rs:287`, made `pub(crate)` in Phase 1). It sets
   `pointer_pos` (back to `destination`), calls `clamp_pointer_to_outputs` (no-op
   on an already-rounded on-output point) and queues
   `SeatClientEvent::PointerWarp { time, x, y }` then `SeatClientEvent::PointerFrame`.
   `Client::process` (`src/clients.rs:1697`) sends `wl_pointer.warp` to version
   ≥ 11 pointers and `wl_pointer.motion` to older ones. No `enter`/`leave`.
3. Else (focus moves to another surface of the same tree):
   `state.seat.pointer_pos = destination; crate::seat::clamp_pointer_to_outputs(state);`
   then `crate::input::refresh_pointer_focus(state, dispatcher, crate::seat::monotonic_time_msec(), false)`
   (`src/input/focus.rs:706`). With `send_motion = false` it queues exactly, all
   to this client: `PointerLeave { serial, old surface }`, `PointerFrame`,
   `PointerEnter { serial, hit surface, x, y }` (x, y = `hit_local`, computed by
   `local_coords`), `PointerFrame`; it records the new enter serial
   (`record_pointer_enter`), keeps an in-progress gesture (same client), and runs
   `maybe_activate_pointer_lock` / `maybe_activate_pointer_confine`. No `warp`
   and no `motion` event (the enter carries the position, and `warp` must not
   share a frame with `enter`).
4. `crate::seat::after_pointer_warp(state, dispatcher, old)` (new, Phase 1):
   refresh the cursor surface's outputs and request a repaint of the outputs
   under the old and new positions when the cursor is visible — the same tail
   `handle_pointer_motion` runs (`src/seat.rs:1700-1704`).
5. `crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher)`
   (`src/input/pointer_lock.rs:155`): a persistent lock or confinement that was
   inactive because the pointer was outside its region activates now (SDL warps
   to the center and then locks; this makes either order work). After step 3 it
   is a harmless repeat.

**What is not sent / not done**
- No relative motion (`zwp_relative_pointer_v1`): a warp is not device motion.
- No idle-activity notification: not user input.
- The `warp` / `enter` coordinates are the effective (rounded) position, so the
  client and tema agree on where the pointer is.

**Object lifetime.** `wp_pointer_warp_v1` holds no state besides its id.
`destroy` deletes it. Nothing to clean up on client disconnect.

**Sandbox allow-list: hidden** (Hyprland's choice: `PROTO::pointerWarp` is not in
`ALLOWED_WHITELIST`). DEFAULT — Q1. Reason: it lets a client move the shared
system pointer, which is an input-injection capability; the allow-list fails
closed, and sandboxed apps keep working without it (they just cannot warp).
Implemented by **not** adding `"wp_pointer_warp_v1"` to
`SANDBOX_ALLOWED_INTERFACES` and adding it to the
`hidden_globals_from_the_decision_table_are_hidden` test list. Xwayland is not a
sandboxed client, so `XWarpPointer` keeps working.

**Version.** Advertised at version 1 (the only version).

---

## What already exists (reuse, do not rebuild)

- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  (global `:15-44`, `on` `:56-83`, test fixture `Fixture` / `request` / `dispatch` /
  `closed` `:105-162`).
- Warp helper to reuse: `fn warp_pointer(state, dispatcher, focus: SurfaceFocusPick, local: (f64, f64))`
  in `src/input/pointer_confine.rs:287` (private today). `pointer_lock.rs:305` has a
  twin with `(local_x, local_y)` arguments; leave it alone.
- Confinement internals: `confine_fields` `:264`, `placed_region` `:249`
  (returns `PlacedRegion { origin, effective }`, `effective` is surface-local),
  `RegionValue::contains(i32, i32)`.
- Pointer-capture recheck: `recheck_pointer_capture` in `src/input/pointer_lock.rs:155`.
- Focus refresh: `crate::input::refresh_pointer_focus(state, dispatcher, time: u32, send_motion: bool)`
  (`src/input/focus.rs:706`, re-exported in `src/input/mod.rs`).
- Seat state (`src/seat.rs`): `SeatState` fields `pointer_pos`, `pointer_focus:
  Option<SurfaceFocusPick>`, `last_pointer_enter: Option<PointerEnterState>`
  (`PointerEnterState { serial, client_id }` `:321`), `pointer_interactive_grab`,
  `active_pointer_lock`, `active_pointer_confine`; methods `record_pointer_enter`
  `:1303`, `clear_pointer_enter` `:1307`, `pointer_cursor_request_allowed` `:1311`
  (model for the new serial check), `pointer_position` `:1457`,
  `cursor_is_visible` `:1409`, `active_drag()` `:914`, `start_popup_grab` `:1544`.
- Seat free functions: `handle_pointer_motion` `:1657` (repaint tail `:1700-1704`),
  `monotonic_time_msec` `:2173` (`pub(crate)`), `clamp_pointer_to_outputs` `:2357`
  (`pub(crate)`), private `refresh_visible_cursor_surface_outputs` `:2430`,
  `request_outputs_for_points` (imported from `crate::drm`, `src/seat.rs:14`).
- `SeatClientEvent::{PointerWarp, PointerEnter, PointerLeave, PointerFrame}` `src/seat.rs:58-80`.
- Pick: `crate::input::pick::surface_focus_pick_at(state, (f64, f64)) -> Option<SurfaceFocusPick>`
  (`src/input/pick.rs:359`, `pub(crate)`; re-exported from `crate::input` only
  under `#[cfg(test)]`, so non-test code uses the `pick::` path).
  `SurfaceFocusPick` and `SurfaceRect` derive `PartialEq` (`src/input/types.rs`).
- Geometry: `State::visual_pointer_for_surface` `src/state.rs:3198`,
  `State::logical_pointer_for_surface` `:3182`, `State::root_surface_for_surface`
  `:3693`, `State::popup_parent_surface` `:3718`, `State::surface_scene_origin`
  `:3855`; `WlSurface::parent_surface()` `wl_surface.rs:1295`,
  `current_subsurface_position()` `:1309`, `root_position()` `:1316`,
  `logical_size() -> Option<SizeI>` `:3923` (`SizeI { width, height }`,
  `src/transform.rs:150`).
- Session: `state.session_active` (`src/state.rs:1150`; tests set it to `false`
  directly, e.g. `src/seat.rs:7400`), `state.session_lock.input_gated()`
  `src/session_lock.rs:115`, test helper `mark_locked_for_tests()` `:372`.
- Wire scale: `ClientDispatcher::wire_scale()` (`src/clients.rs`),
  `WireScale::to_logical_f64` (`src/wire_scale.rs:96`), test setter
  `Client::set_wire_scale_for_tests(WireScale)` (`src/clients.rs:1156`; set it
  **before** `client.test_dispatcher(..)`, which copies the scale).
- Test state helpers: `crate::state::{DragState, DragSource, DragPhase, DragNegotiationState}`
  (`src/state.rs:1043-1114`), `SeatState::set_active_drag`;
  `test_support::{insert_wl_subsurface, insert_window, test_output_drm1}`
  (`test_output_drm1` wraps `test_output`), `State::insert_output`,
  `State::active_workspace_for_output`, `State::assign_root_surface_to_workspace`,
  `State::managed_window_mut`; the output pick recipe is
  `hit_test_prefers_topmost_workspace_root_from_scene_order` (`src/seat.rs:~2806`);
  the subsurface recipe is `hit_test_prefers_above_then_parent_then_below`
  (`src/seat.rs:2658`); repaint check `damage_requested`
  (`src/xwayland/xwm/manage_tests.rs:2154`, uses
  `crate::scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason}`).
- Surface test helpers: `WlSurface::test_map(buffer_object_id, x, y, w, h)`
  (`wl_surface.rs:4037`), `test_set_input_region(RegionValue)` `:4101`,
  `assign_subsurface` `:1275`, `set_subsurface_position` `:1515`,
  `add_pending_child` `:1550`, `restack_child_relative` `:1571`,
  `apply_pending_tree_state` `:2782`; `State::register_root_surface`
  (`src/state.rs:4484`). The confine tests' `prepare`
  (`src/input/pointer_confine.rs:361`) is the model for the fixture.
- Queued-action inspection: `Dispatcher::test_count_queued_action::<T>(impl Fn(&T) -> bool)`,
  `Dispatcher::test_for_each_queued_action::<T>(impl FnMut(&T))`,
  `Dispatcher::test_has_queued_action_for::<T, _>(id, …)` (`src/runner.rs`).
- Security-context allow-list: `src/security_context.rs`.
- Globals: `Globals::initialize` `src/globals.rs:135`.

---

## Phase 1 — Warp logic (not reachable from clients yet)

**Goal:** `warp_pointer_for_client` and its helpers exist and are tested. Nothing
calls them outside tests yet. No behavior change.

### Step 1. `src/seat.rs` — serial check and repaint helper

1a. In `impl SeatState`, right after `pub(crate) fn clear_pointer_enter` (`:1307`), add:

```rust
    /// `serial` is the latest `wl_pointer.enter` serial, and that enter went to
    /// `client_id`. The enter is recorded when it is queued, so a newer enter the
    /// client has not read yet makes its older serial fail (intended).
    pub(crate) fn pointer_enter_serial_matches(&self, client_id: ClientId, serial: u32) -> bool {
        self.last_pointer_enter
            .is_some_and(|enter| enter.client_id == client_id && enter.serial == serial)
    }
```

1b. After `pub(crate) fn clamp_pointer_to_outputs` (`:2357`), add:

```rust
/// Cursor bookkeeping after the compositor moved the pointer without device
/// motion: the same tail as `handle_pointer_motion`, minus focus and DnD.
pub(crate) fn after_pointer_warp(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    old_pointer_pos: (f64, f64),
) {
    refresh_visible_cursor_surface_outputs(state, dispatcher);
    if state.seat.cursor_is_visible() {
        let new_pointer_pos = state.seat.pointer_position();
        request_outputs_for_points(state, [old_pointer_pos, new_pointer_pos], dispatcher);
    }
}
```

### Step 2. `src/input/pointer_confine.rs` — expose the warp helper, add the region check

2a. Change `fn warp_pointer(` (`:287`) to `pub(crate) fn warp_pointer(`. Body unchanged.

2b. After `pub(crate) fn release_grabbed_pointer_confine` (ends before
`fn warp_active_confine_into_region`), add:

```rust
/// `true` when no confinement is active, or when the surface-local `local` of
/// `surface` lies inside the active confinement's effective region. Everything
/// else refuses (fail closed): a confinement on another surface, or an active
/// id whose object is gone (the next recheck clears that id).
pub(crate) fn active_confine_allows(
    state: &State,
    surface: Resolved<WlSurfaceId>,
    local: (f64, f64),
) -> bool {
    let Some(id) = state.seat.active_pointer_confine else {
        return true;
    };
    let Some(fields) = confine_fields(state, id) else {
        return false;
    };
    if fields.surface != surface {
        return false;
    }
    let Some(placed) = placed_region(state, &fields) else {
        return false;
    };
    placed
        .effective
        .contains(local.0.floor() as i32, local.1.floor() as i32)
}
```

### Step 3. New module `src/input/pointer_warp.rs`

Register it in `src/input/mod.rs`: add `pub(crate) mod pointer_warp;` right after
`pub(crate) mod pointer_lock;`.

```rust
//! Client-requested pointer warps (`wp_pointer_warp_v1`).
//!
//! A warp names a surface in the same root tree as the pointer focus, with the
//! latest `wl_pointer.enter` serial (which must have gone to that client), at a
//! point inside that surface. The point is rounded like every pointer move when
//! outputs exist, and the pick there must hit the same tree. It is refused while
//! the session is inactive or locked, during a compositor move/resize grab or a
//! drag, while the pointer is locked, and outside an active confinement. A
//! refusal is silent: the protocol has no error or failure event. Staying on the
//! focus surface sends `wl_pointer.warp` (or `motion` before v11) and `frame`;
//! moving to another surface of the tree sends `leave`/`enter`. No relative
//! motion is sent. Pointer constraints are re-checked afterwards.

use crate::{
    clients::Resolved,
    input::{SurfaceFocusPick, SurfaceRect},
    protocol_generated::WlSurfaceId,
    runner::Dispatcher,
    state::State,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WarpRefusal {
    SessionInactive,
    SessionLocked,
    CompositorGrab,
    NotPointerFocus,
    WrongSerial,
    PointerLocked,
    OutsideSurface,
    NotTopmostAtPoint,
    OutsideConfinement,
}

/// Same client and same `root_surface_for_surface`.
fn same_tree(state: &State, a: Resolved<WlSurfaceId>, b: Resolved<WlSurfaceId>) -> bool {
    if a == b {
        return true;
    }
    if a.client_id() != b.client_id() {
        return false;
    }
    match (state.root_surface_for_surface(a), state.root_surface_for_surface(b)) {
        (Some(root_a), Some(root_b)) => root_a == root_b,
        _ => false,
    }
}

/// The rect `hit_test_subtree` (`src/input/pick.rs`) gives `surface`: the base
/// origin (root: (0, 0); popup: its scene origin; subsurface: parent rect origin
/// plus its subsurface position) plus the surface's own `on_screen` offset,
/// with its logical size. `None` when unmapped.
fn surface_pick_rect(
    state: &State,
    surface: Resolved<WlSurfaceId>,
    depth: u32,
) -> Option<SurfaceRect> {
    if depth > 32 {
        return None;
    }
    let wl_surface = surface.try_ref(state)?;
    let size = wl_surface.logical_size()?;
    let (offset_x, offset_y) = wl_surface.root_position();
    let (base_x, base_y) = if let Some(parent) = wl_surface.parent_surface().copied() {
        let (dx, dy) = wl_surface.current_subsurface_position();
        let parent_rect = surface_pick_rect(state, parent, depth + 1)?;
        (parent_rect.x + dx, parent_rect.y + dy)
    } else if state.popup_parent_surface(surface).is_some() {
        state.surface_scene_origin(surface)?
    } else {
        (0, 0)
    };
    Some(SurfaceRect {
        x: base_x + offset_x,
        y: base_y + offset_y,
        width: size.width,
        height: size.height,
    })
}

fn local_in(state: &State, pick: SurfaceFocusPick, destination: (f64, f64)) -> (f64, f64) {
    let logical = state.logical_pointer_for_surface(pick.target.surface, destination);
    (logical.0 - f64::from(pick.rect.x), logical.1 - f64::from(pick.rect.y))
}

/// `local` is surface-local and logical (already converted from wire scale).
pub(crate) fn warp_pointer_for_client(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    surface: Resolved<WlSurfaceId>,
    local: (f64, f64),
    serial: u32,
) -> Result<(), WarpRefusal> {
    if !state.session_active {
        return Err(WarpRefusal::SessionInactive);
    }
    if state.session_lock.input_gated() {
        return Err(WarpRefusal::SessionLocked);
    }
    if state.seat.pointer_interactive_grab.is_some() || state.seat.active_drag().is_some() {
        return Err(WarpRefusal::CompositorGrab);
    }
    let Some(focus) = state.seat.pointer_focus else {
        return Err(WarpRefusal::NotPointerFocus);
    };
    if !same_tree(state, surface, focus.target.surface) {
        return Err(WarpRefusal::NotPointerFocus);
    }
    if !state
        .seat
        .pointer_enter_serial_matches(surface.client_id(), serial)
    {
        return Err(WarpRefusal::WrongSerial);
    }
    if state.seat.active_pointer_lock.is_some() {
        return Err(WarpRefusal::PointerLocked);
    }
    let rect = if surface == focus.target.surface {
        focus.rect
    } else {
        surface_pick_rect(state, surface, 0).ok_or(WarpRefusal::OutsideSurface)?
    };
    let logical = (f64::from(rect.x) + local.0, f64::from(rect.y) + local.1);
    let mut destination = state.visual_pointer_for_surface(surface, logical);
    if state.outputs.iter().next().is_some() {
        destination = (destination.0.round(), destination.1.round());
    }
    let target = SurfaceFocusPick { target: crate::input::SurfaceFocus::new(surface), rect };
    let (x, y) = local_in(state, target, destination);
    let inside =
        x >= 0.0 && y >= 0.0 && x < f64::from(rect.width) && y < f64::from(rect.height);
    if !inside {
        return Err(WarpRefusal::OutsideSurface);
    }
    let Some(hit) = crate::input::pick::surface_focus_pick_at(state, destination) else {
        return Err(WarpRefusal::NotTopmostAtPoint);
    };
    if !same_tree(state, hit.target.surface, surface)
        || (hit.target.surface == surface && hit.rect != rect)
    {
        return Err(WarpRefusal::NotTopmostAtPoint);
    }
    let hit_local = local_in(state, hit, destination);
    if !crate::input::pointer_confine::active_confine_allows(state, hit.target.surface, hit_local)
    {
        return Err(WarpRefusal::OutsideConfinement);
    }
    let old_pointer_pos = state.seat.pointer_position();
    if hit.target.surface == focus.target.surface {
        state.seat.pointer_focus = Some(hit);
        crate::input::pointer_confine::warp_pointer(state, dispatcher, hit, hit_local);
    } else {
        state.seat.pointer_pos = destination;
        crate::seat::clamp_pointer_to_outputs(state);
        crate::input::refresh_pointer_focus(
            state,
            dispatcher,
            crate::seat::monotonic_time_msec(),
            false,
        );
    }
    crate::seat::after_pointer_warp(state, dispatcher, old_pointer_pos);
    crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher);
    Ok(())
}
```

Visibility notes: `state.session_active` is `pub`; `pointer_interactive_grab`,
`pointer_focus`, `pointer_pos`, `active_pointer_lock` are `pub(crate)`;
`active_drag()` is `pub fn`; `state.outputs` is used the same way in `pick.rs:36`.
If one of them is not reachable from `crate::input`, stop and report.

### Tests

**`src/seat.rs`**, in the test module that holds
`pointer_cursor_request_rejects_wrong_enter_serial` (`:8016`), after it:

- `pointer_enter_serial_matches_only_the_latest_enter_of_that_client`:
  `SeatState::default()`; assert `!pointer_enter_serial_matches(ClientId::from_raw(7), 100)`
  (no enter yet); `record_pointer_enter(ClientId::from_raw(7), 100)`; assert
  matches `(7, 100)`, not `(7, 99)`, not `(8, 100)`; `record_pointer_enter(ClientId::from_raw(8), 101)`;
  assert `!matches(7, 100)` and `matches(8, 101)`; `clear_pointer_enter()`;
  assert `!matches(8, 101)`.

**`src/input/pointer_warp.rs`**, `#[cfg(test)] mod tests`. Never use
`fake_focus`. Never write rect values as literals in assertions: always derive
them from `s.focus.rect` (or a rect read from a pick) through `global()`.

```rust
#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientAction, ClientId, Resolved},
        input::{set_keyboard_focus, SurfaceFocus, SurfaceFocusPick},
        protocol_generated::{
            WlPointerId, WlSubsurfaceId, WlSurfaceId, XdgPopupId, ZwpConfinedPointerV1Id,
            ZwpLockedPointerV1Id,
        },
        region::{RectI, RegionSpec, RegionValue},
        runner::Dispatcher,
        scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
        seat::SeatClientEvent,
        state::{DragNegotiationState, DragPhase, DragSource, DragState, ObjectId, OutputId, State},
        test_support::{
            insert_window, insert_wl_subsurface, state_for_tests, test_client_and_dispatcher,
            test_output_drm1,
        },
        wayland_objects::{
            pointer_constraint::{ConstraintLifetime, SurfacePointerConstraint},
            wl_pointer::WlPointer,
            wl_surface::WlSurface,
            zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        },
    };

    use super::{warp_pointer_for_client, WarpRefusal};

    const CLIENT: u64 = 4;
    const ENTER_SERIAL: u32 = 7;

    struct Setup {
        state: State,
        client: crate::clients::Client,
        dispatcher: Dispatcher,
        surface: Resolved<WlSurfaceId>,
        pointer: Resolved<WlPointerId>,
        focus: SurfaceFocusPick,
    }

    fn rect_region(x: i32, y: i32, width: i32, height: i32) -> RegionValue {
        let mut spec = RegionSpec::default();
        spec.add_rect(RectI::new(x, y, width, height).unwrap());
        RegionValue::from_spec(spec)
    }

    /// Root surface `WlSurfaceId 4` of client 4, mapped 100x80, registered as a
    /// root; a `wl_pointer` (id 5). No focus yet.
    fn base() -> (State, crate::clients::Client, Dispatcher, Resolved<WlSurfaceId>, Resolved<WlPointerId>) {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(CLIENT);
        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(4), ClientId::from_raw(CLIENT), 6),
        );
        surface
            .try_ref_mut(&mut state)
            .unwrap()
            .test_map(ObjectId::from(41usize), 0, 0, 100, 80);
        state.register_root_surface(surface);
        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(5), 9));
        (state, client, dispatcher, surface, pointer)
    }

    /// Pointer at `pointer`, pointer focus from a real pick, latest enter serial
    /// 7 sent to client 4.
    fn focus_at(mut state: State, client: crate::clients::Client, dispatcher: Dispatcher,
                surface: Resolved<WlSurfaceId>, pointer_id: Resolved<WlPointerId>,
                pointer: (f64, f64)) -> Setup {
        state.seat.pointer_pos = pointer;
        let focus = crate::input::pick::surface_focus_pick_at(&state, pointer)
            .expect("a surface is under the pointer");
        state.seat.pointer_focus = Some(focus);
        state
            .seat
            .record_pointer_enter(ClientId::from_raw(CLIENT), ENTER_SERIAL);
        Setup { state, client, dispatcher, surface, pointer: pointer_id, focus }
    }

    fn prepare(pointer: (f64, f64)) -> Setup {
        let (state, client, dispatcher, surface, pointer_id) = base();
        let setup = focus_at(state, client, dispatcher, surface, pointer_id, pointer);
        assert_eq!(setup.focus.target.surface, setup.surface);
        setup
    }

    fn warp(s: &mut Setup, local: (f64, f64), serial: u32) -> Result<(), WarpRefusal> {
        let surface = s.surface;
        warp_to(s, surface, local, serial)
    }

    fn warp_to(
        s: &mut Setup,
        surface: Resolved<WlSurfaceId>,
        local: (f64, f64),
        serial: u32,
    ) -> Result<(), WarpRefusal> {
        warp_pointer_for_client(&mut s.state, &mut s.dispatcher, surface, local, serial)
    }

    fn global(rect: crate::input::SurfaceRect, local: (f64, f64)) -> (f64, f64) {
        (rect.x as f64 + local.0, rect.y as f64 + local.1)
    }

    fn warp_events(dispatcher: &Dispatcher) -> Vec<(f32, f32)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_queued_action::<ClientAction>(|action| {
            if let ClientAction::SeatEvent { event: SeatClientEvent::PointerWarp { x, y, .. } } =
                action
            {
                events.push((*x, *y));
            }
        });
        events
    }

    fn count(dispatcher: &Dispatcher, pick: fn(&SeatClientEvent) -> bool) -> usize {
        dispatcher.test_count_queued_action::<ClientAction>(|action| match action {
            ClientAction::SeatEvent { event } => pick(event),
            _ => false,
        })
    }

    /// Persistent confinement on `on`, with keyboard focus on `on` so that it can
    /// activate.
    fn confine(
        s: &mut Setup,
        on: Resolved<WlSurfaceId>,
        region: RegionValue,
    ) -> Resolved<ZwpConfinedPointerV1Id> {
        let (confine, _) = s.client.insert_object(
            &mut s.state,
            ZwpConfinedPointerV1::new(
                ZwpConfinedPointerV1Id::from(9),
                on,
                s.pointer,
                ConstraintLifetime::Persistent,
                Some(region),
            ),
        );
        on.try_ref_mut(&mut s.state)
            .unwrap()
            .set_pointer_constraint(SurfacePointerConstraint::Confine(confine));
        set_keyboard_focus(&mut s.state, &mut s.dispatcher, Some(SurfaceFocus::new(on)));
        confine
    }

    /// Adds subsurface `WlSurfaceId 14` (client 4), mapped 40x40 at (0, 0) of
    /// the root and stacked above it; the child is not a registered root.
    /// Recipe: `hit_test_prefers_above_then_parent_then_below` in `src/seat.rs`.
    fn add_child(
        state: &mut State,
        client: &mut crate::clients::Client,
        root: Resolved<WlSurfaceId>,
    ) -> Resolved<WlSurfaceId> {
        let (child, _) = client.insert_object(
            state,
            WlSurface::new(WlSurfaceId::from(14), ClientId::from_raw(CLIENT), 6),
        );
        let subsurface = insert_wl_subsurface(
            state,
            ClientId::from_raw(CLIENT),
            WlSubsurfaceId::from(31),
            child.object_id(),
            root.object_id(),
        );
        {
            let root_surface = root.try_ref_mut(state).unwrap();
            root_surface.add_pending_child(child);
            assert!(root_surface.restack_child_relative(child, None, true));
        }
        {
            let child_surface = child.try_ref_mut(state).unwrap();
            child_surface.assign_subsurface(subsurface, root);
            child_surface.set_subsurface_position(0, 0);
            child_surface.test_map(ObjectId::from(42usize), 0, 0, 40, 40);
        }
        {
            let mut root_surface = state.objects.grab_object::<WlSurface>(root.object_id());
            assert!(root_surface.apply_pending_tree_state(state));
        }
        child
    }

    /// One 200x100 output at (0, 0); the fixture root becomes a mapped floating
    /// window on its active workspace. Recipe:
    /// `hit_test_prefers_topmost_workspace_root_from_scene_order` in `src/seat.rs`.
    fn add_output(state: &mut State, root: Resolved<WlSurfaceId>) -> OutputId {
        let output_id = state.insert_output(test_output_drm1(0, 0, 200, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let _ = state.assign_root_surface_to_workspace(root, workspace_id);
        insert_window(state, root);
        let window = state.window_for_root(root).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![window];
        state.managed_window_mut(root).unwrap().mapped = true;
        output_id
    }

    fn damage_requested(dispatcher: &Dispatcher, output: OutputId) -> bool {
        dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output),
            |action| {
                matches!(
                    action,
                    OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
                )
            },
        )
    }

    // tests below
}
```

If a helper used above has a different signature (`insert_wl_subsurface`,
`assign_subsurface`, `restack_child_relative`, `apply_pending_tree_state`,
`assign_root_surface_to_workspace`, the closure types of the `test_*` dispatcher
helpers, `OutputId`'s path), adapt the call only as the referenced seat tests do;
if a recipe does not make the pick find the surface, stop and report.

Tests (names and assertions; `rect` always means `s.focus.rect` unless said):

1. `an_accepted_warp_moves_the_pointer_and_sends_warp_and_frame_only` —
   `prepare((10.0, 10.0))`; `warp(&mut s, (30.5, 40.25), ENTER_SERIAL)` is `Ok(())`;
   `state.seat.pointer_pos == global(rect, (30.5, 40.25))` (no output, no
   rounding); `warp_events == vec![(30.5, 40.25)]`; exactly one `PointerFrame`;
   zero `PointerMotion`, `RelativePointerMotion`, `PointerEnter`, `PointerLeave`;
   `state.seat.pointer_focus == Some(s.focus)`.
2. `a_wrong_or_foreign_enter_serial_is_refused` — `ENTER_SERIAL + 1` gives
   `Err(WrongSerial)`; then `state.seat.record_pointer_enter(ClientId::from_raw(99), ENTER_SERIAL)`
   and `ENTER_SERIAL` gives `Err(WrongSerial)`; pointer still `(10.0, 10.0)`;
   `warp_events` empty.
3. `a_surface_outside_the_focus_tree_is_refused` — insert a second root
   `WlSurface` (`WlSurfaceId::from(24)`, client 4, version 6),
   `test_map(ObjectId::from(43usize), 0, 0, 100, 80)`, `register_root_surface`
   (separate root, same client, not focused): `warp_to(.., second, (5.0, 5.0), ENTER_SERIAL)`
   is `Err(NotPointerFocus)`. Then `state.seat.pointer_focus = None` and
   `warp(..)` gives `Err(NotPointerFocus)`.
4. `points_outside_the_surface_are_refused` — each of `(-0.5, 10.0)`,
   `(10.0, -0.5)`, `(rect.width as f64, 10.0)`, `(10.0, rect.height as f64)`
   gives `Err(OutsideSurface)`; `(rect.width as f64 - 1.0, rect.height as f64 - 1.0)`
   gives `Ok(())`.
5. `a_point_outside_the_input_region_is_refused` — after `prepare((10.0, 10.0))`,
   `test_set_input_region(rect_region(0, 0, 50, 50))` on the surface;
   `(60.0, 60.0)` gives `Err(NotTopmostAtPoint)`, pointer unchanged;
   `(20.0, 20.0)` gives `Ok(())`.
6. `an_inactive_session_refuses_the_warp` — `state.session_active = false`;
   `Err(SessionInactive)`; pointer unchanged, `warp_events` empty.
7. `session_lock_refuses_the_warp` — `state.session_lock.mark_locked_for_tests()`;
   `Err(SessionLocked)`; pointer unchanged.
8. `a_drag_refuses_the_warp` — `state.seat.set_active_drag(DragState { source: DragSource::None { initiator_client_id: ClientId::from_raw(CLIENT) }, origin_surface: s.surface, icon_surface: None, target: None, negotiation: DragNegotiationState::default(), phase: DragPhase::Dragging });`
   → `Err(CompositorGrab)`. (Move/resize grabs share the same `if`.)
9. `a_popup_grab_does_not_refuse_the_warp` —
   `state.seat.start_popup_grab(ClientId::from_raw(CLIENT), Resolved::new(ClientId::from_raw(CLIENT), XdgPopupId::from(20), ObjectId::from(998usize)), s.surface);`
   then `warp(.., (30.0, 30.0), ENTER_SERIAL)` is `Ok(())` and the pointer is at
   `global(rect, (30.0, 30.0))`.
10. `a_locked_pointer_refuses_the_warp` — `state.seat.active_pointer_lock = Some(Resolved::new(ClientId::from_raw(CLIENT), ZwpLockedPointerV1Id::from(10), ObjectId::from(999usize)));`
    → `Err(PointerLocked)`.
11. `an_active_confinement_limits_the_warp` — `prepare((10.0, 10.0))`;
    `confine(&mut s, s.surface, rect_region(0, 0, 50, 50))`; assert
    `active_pointer_confine.is_some()`; `(70.0, 70.0)` gives
    `Err(OutsideConfinement)`; `(20.0, 20.0)` gives `Ok(())` and the pointer is at
    `global(rect, (20.0, 20.0))`.
12. `warping_into_a_confinement_region_activates_it` — `prepare((70.0, 70.0))`;
    `let c = confine(&mut s, s.surface, rect_region(0, 0, 50, 50))`; assert
    `active_pointer_confine.is_none()` (pointer outside, not fullscreen);
    `(20.0, 20.0)` gives `Ok(())`; `active_pointer_confine == Some(c)`.
13. `naming_the_root_while_focus_is_on_a_subsurface_is_accepted` — `base()`, then
    `let child = add_child(&mut state, &mut client, surface)`, then
    `focus_at(.., (10.0, 10.0))`; assert `s.focus.target.surface == child`.
    a) `warp_to(.., s.surface, (20.0, 20.0), ENTER_SERIAL)` is `Ok(())`: the point
       is under the child, so focus stays on `child`; `warp_events` has exactly
       one entry, equal to the child-local position of that point (see the
       formula after this list); zero `PointerEnter`/`PointerLeave`.
    b) Then `warp_to(.., s.surface, (60.0, 60.0), ENTER_SERIAL)` is `Ok(())`: the
       point is outside the child, focus moves to the root:
       `state.seat.pointer_focus.unwrap().target.surface == s.surface`; exactly one
       `PointerLeave` (surface `child`) and one `PointerEnter` (surface
       `s.surface`, x/y equal `(60.0, 60.0)` as `f32`), no new `PointerWarp`
       (still the one from a), zero `PointerMotion`; and
       `state.seat.pointer_enter_serial_matches(ClientId::from_raw(CLIENT), ENTER_SERIAL)`
       is now `false` (a new enter serial was recorded).
14. `a_confinement_on_another_surface_of_the_tree_refuses` — `base()`,
    `add_child`, `focus_at(.., (60.0, 60.0))` (focus on the root);
    `confine(&mut s, s.surface, rect_region(0, 0, 100, 80))` and assert it is
    active; `warp(.., (20.0, 20.0), ENTER_SERIAL)` (under the child) gives
    `Err(OutsideConfinement)`.
15. `with_an_output_the_destination_is_rounded_and_repainted` — `base()`, then
    `let output = add_output(&mut state, surface)`, then `focus_at(.., (10.0, 10.0))`;
    drain earlier actions with `s.dispatcher.test_take_queued_actions::<OutputSchedulerAction>()`.
    a) `(rect.width as f64 - 0.5, 10.0)` gives `Err(OutsideSurface)` (it would
       round onto the right edge).
    b) `(30.4, 40.6)` gives `Ok(())`; `pointer_pos == global(rect, (30.0, 41.0))`;
       `warp_events == vec![(30.0, 41.0)]`; `damage_requested(&s.dispatcher, output)`.

For 13a the expected entry is
`((root_rect.x + 20 - child_rect.x) as f32, (root_rect.y + 20 - child_rect.y) as f32)`
with `root_rect = super::surface_pick_rect(&s.state, s.surface, 0).unwrap()`
(computed before the warp) and `child_rect = s.focus.rect`; write exactly that,
no literals. For 13b compute the enter x/y the same way from `root_rect`
(`(60, 60)` local to the root).

**Done when:** `cargo build` with no new warnings and `cargo test` pass (known
toolbox failures only, see `PROTOCOLS_ROUND2_PLAN.md`); the diff touches only
`src/seat.rs`, `src/input/mod.rs`, `src/input/pointer_confine.rs`,
`src/input/pointer_warp.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Add the pointer warp checks for wp_pointer_warp_v1

Add warp_pointer_for_client: a warp is honored only inside the pointer focus
tree, with the latest enter serial, on the topmost surface at the rounded
destination, and not while paused, locked, grabbed, dragging or confined
elsewhere. Nothing calls it yet, so behavior is unchanged.
```

---

## Phase 2 — The `wp_pointer_warp_v1` object (not advertised)

**Goal:** the request reaches the Phase 1 logic. The global exists but is not in
`Globals::initialize`, so no client sees it. No behavior change.

`src/wayland_objects/mod.rs`:
- add `pub mod wp_pointer_warp_v1;` between `pub mod wp_linux_drm_syncobj_timeline_v1;`
  and `pub mod wp_presentation;` (alphabetical);
- delete the stub line `{ wp_pointer_warp_v1, WpPointerWarpV1 },` from `fake_obj! { … }`.

New file `src/wayland_objects/wp_pointer_warp_v1.rs`:

```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, RequestResult},
    protocol_generated::{wp_pointer_warp_v1, Constants, NewId, WaylandId, WpPointerWarpV1Id},
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

/// Advertised at version 1. Hidden from sandboxed clients (`security_context.rs`).
#[derive(Debug)]
pub struct WpPointerWarpV1Global;

impl WpPointerWarpV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for WpPointerWarpV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (WpPointerWarpV1::INTERFACE_NAME, WpPointerWarpV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, WpPointerWarpV1 { id: WpPointerWarpV1Id::from(id) });
    }
}

#[derive(Debug)]
pub struct WpPointerWarpV1 {
    id: WpPointerWarpV1Id,
}

impl Object for WpPointerWarpV1 {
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
        use wp_pointer_warp_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            WarpPointer { surface, pointer, x, y, serial } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                // tema has one seat; any wl_pointer of the client names it.
                let _pointer = client.resolve_or_disconnect(pointer, state, dispatcher)?;
                let scale = dispatcher.wire_scale();
                let local =
                    (scale.to_logical_f64(f64::from(x)), scale.to_logical_f64(f64::from(y)));
                if let Err(refusal) = crate::input::pointer_warp::warp_pointer_for_client(
                    state, dispatcher, surface, local, serial,
                ) {
                    log::debug!(
                        "pointer warp refused client={:?} surface={:?} local=({:.2}, {:.2}) serial={} reason={:?}",
                        client.client_id(),
                        surface,
                        local.0,
                        local.1,
                        serial,
                        refusal
                    );
                }
            }
        }
        Ok(())
    }
}
```

Notes for the implementer:
- `dispatcher` (`&mut ClientDispatcher`) coerces to `&mut Dispatcher` by deref,
  as in `zwp_idle_inhibit_manager_v1.rs` (`crate::idle_inhibit::refresh(state, dispatcher, …)`).
- If `resolve_or_disconnect` does not accept `WlSurfaceId` / `WlPointerId`
  directly, wrap with `WlSurfaceId::from(surface)` / `WlPointerId::from(pointer)`
  as the idle template does (and import those ids).

### Tests (`src/wayland_objects/wp_pointer_warp_v1.rs`, `#[cfg(test)] mod tests`)

Copy the template's `Fixture` / `request` / `dispatch` / `closed` helpers
(`zwp_idle_inhibit_manager_v1.rs:105-162`) with these objects: client 1,
`WlSurface::new(WlSurfaceId::from(5), client.client_id(), 6)` with
`test_map(ObjectId::from(41usize), 0, 0, 100, 80)` and
`state.register_root_surface(surface)`, manager
`WpPointerWarpV1 { id: WpPointerWarpV1Id::from(6) }`, `WlPointer::new(WlPointerId::from(7), 9)`.
After inserting: `state.seat.pointer_pos = (10.0, 10.0)`;
`state.seat.pointer_focus = crate::input::pick::surface_focus_pick_at(&state, (10.0, 10.0))`
(assert it is `Some` with target `surface`);
`state.seat.record_pointer_enter(client.client_id(), 11)`. Store the focus rect
in the fixture as `rect` and compute positions from it, never literals.
`fn fixed(v: i32) -> u32 { (v * 256) as u32 }`.
`fn warp_request(f, x, y, serial) = dispatch(f, manager_object_id, 6, 1, &[5, 7, x, y, serial])`.

1. `binding_creates_the_manager` — like the template's global test, without
   `Globals::initialize`: bind with `NewId::from(6)` on a fresh state/client,
   assert `client.contains_object(WpPointerWarpV1Id::from(6), &state)` and
   `WpPointerWarpV1Global.interface() == ("wp_pointer_warp_v1", 1)`.
2. `a_valid_request_moves_the_pointer` — `warp_request(f, fixed(30), fixed(40), 11)`
   is `Ok`; `pointer_pos == (rect.x as f64 + 30.0, rect.y as f64 + 40.0)`; not `closed`.
3. `wire_scaled_coordinates_are_converted_to_logical` — before dispatching,
   `fixture.client.set_wire_scale_for_tests(crate::wire_scale::WireScale::new(2))`;
   `warp_request(f, fixed(60), fixed(80), 11)` → pointer at
   `(rect.x as f64 + 30.0, rect.y as f64 + 40.0)`.
4. `a_refused_request_is_silent` — serial 12: `Ok`, pointer still `(10.0, 10.0)`,
   not `closed`, manager still exists.
5. `an_unknown_surface_or_pointer_disconnects` — `dispatch(.., &[99, 7, fixed(1), fixed(1), 11])`
   is `Err` and `closed`; on a fresh fixture `&[5, 99, …]` is `Err` and `closed`;
   pointer unchanged in both.
6. `destroy_removes_the_manager` — `dispatch(f, manager, 6, 0, &[])` is `Ok`;
   `!contains_object(WpPointerWarpV1Id::from(6))`; not `closed`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass;
`grep -n wp_pointer_warp_v1 src/wayland_objects/mod.rs` shows only the `pub mod`
line; the diff touches only `src/wayland_objects/mod.rs` and
`src/wayland_objects/wp_pointer_warp_v1.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Add the wp_pointer_warp_v1 object

Replace the generated stub with the real object. warp_pointer converts the
wire coordinates to logical and hands them to warp_pointer_for_client;
refusals are silent, as the protocol has no error. The global is not
advertised yet, so behavior is unchanged.
```

---

## Phase 3 — Advertise the global, hide it from sandboxes, document it

**Goal:** non-sandboxed clients see `wp_pointer_warp_v1` v1; sandboxed clients
do not. Behavior change: clients can warp the pointer.

1. `src/globals.rs`: in the `use crate::{ … wayland_objects::{ … } }` list add
   `wp_pointer_warp_v1::WpPointerWarpV1Global,` between
   `wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1Global,` and
   `wp_presentation::WpPresentationGlobal,`. In `Globals::initialize`, add
   `WpPointerWarpV1Global::new,` right after `ZwpPointerGesturesV1Global::new,`.
2. `src/security_context.rs`: do **not** touch `SANDBOX_ALLOWED_INTERFACES` or
   `the_allow_list_uses_generated_interface_names`. In
   `hidden_globals_from_the_decision_table_are_hidden`, add
   `"wp_pointer_warp_v1",` right after `"zwp_virtual_keyboard_manager_v1",`.
3. `src/clients.rs`, in the `SeatEvent` handler (`:1660`), the comment currently
   ends `// advertised; tablet and wp_pointer_warp do not exist.` Replace its last
   two lines (`// deltas. Pinch scale … // advertised; tablet and wp_pointer_warp do not exist.`)
   so the whole comment reads:
   ```rust
        // Surface-local pointer values are logical. A wire-scaled client
        // receives them multiplied by S: positions, relative motion and gesture
        // deltas. Pinch scale and rotation are unitless. wl_touch is not
        // advertised; tablet does not exist. wp_pointer_warp_v1 coordinates are
        // converted from wire to logical before they reach the seat.
   ```
4. `src/wayland_objects/wp_pointer_warp_v1.rs` tests: rename
   `binding_creates_the_manager` to `the_warp_global_is_advertised_at_version_one`
   and add at its start, as in the idle template:
   ```rust
   let mut globals = Globals::new();
   globals.initialize();
   assert!(globals.contains_interface(WpPointerWarpV1::INTERFACE_NAME));
   ```
   (import `crate::globals::Globals`).
5. `ARCHITECTURE.md`: add a section right before `## 6. Linux Graphics Stack: The Lower Half`
   (after section 5.2):

   ```markdown
   ## 5.3 Client pointer warps

   `wp_pointer_warp_v1` lets a client move the pointer onto its own window (SDL, Wine, Xwayland's `XWarpPointer`). The logic is in `src/input/pointer_warp.rs`. A warp may name the pointer-focus surface or any surface of the same root tree (its subsurfaces and popups). The serial must be the latest `wl_pointer.enter`, sent to that client. The point must be inside the named surface, and a pick at the destination must hit a surface of the same tree. When outputs exist the destination is rounded first, like every pointer move. A warp is refused while the session is inactive or locked, during a compositor move/resize grab or a drag, while the pointer is locked, and outside an active confinement. Refusals are silent: the protocol has no error.

   If the pointer stays on the focus surface, the client gets `wl_pointer.warp` (`motion` before version 11) and `frame`. If the pick lands on another surface of the tree, focus moves through the normal `leave`/`enter`. No relative motion is sent. The cursor outputs are refreshed, the outputs under the old and new positions are repainted, and pointer constraints are re-checked, so a persistent lock or confinement can activate at the new position. The global is hidden from sandboxed clients.
   ```

**Tests:** the renamed global test (advertised + bind + interface tuple) and the
extended `hidden_globals_from_the_decision_table_are_hidden`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass; the
diff touches only `src/globals.rs`, `src/security_context.rs`, `src/clients.rs`
(comment only), `src/wayland_objects/wp_pointer_warp_v1.rs`, `ARCHITECTURE.md`.
Manual check (optional, needs a session): `wayland-info | grep wp_pointer_warp_v1`
shows version 1.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise wp_pointer_warp_v1

Clients can now warp the pointer within their focused window tree. The
global is hidden from sandboxed clients, as in Hyprland, since it moves the
shared pointer. ARCHITECTURE.md describes the acceptance rules.
```

---

## Open questions (implement the DEFAULT; answers may change it later)

- **Q1 — Sandbox visibility.** DEFAULT: hidden (Hyprland). Alternative: allow it,
  since the checks already confine a warp to the client's own focused window
  tree; Flatpak games (SDL3, Proton/Wine) would then get warps. Changing this is
  one line in `SANDBOX_ALLOWED_INTERFACES` plus its generated-name test.
- **Q2 — Target surface.** Decided by the coordinator: the focus surface or any
  surface of its root tree (closer to jay than to Hyprland, which requires the
  exact focus surface). Not open any more; listed for the record.
- **Q3 — Pointer lock.** DEFAULT: refuse while the pointer is locked. Hyprland
  moves the pointer anyway.
- **Q4 — Session lock.** DEFAULT: refuse for every client, the lock screen
  included.
- **Q5 — Margin.** DEFAULT: strict `[0, width) x [0, height)` on the rounded
  point. Hyprland accepts a 1px margin around the window box.

Not verified: how Xwayland decides when to use `wp_pointer_warp_v1` (it is
expected to warp only inside the X window under the pointer; a warp to another
X window is refused by check 4 or 8 and stays a no-op, as before this plan).
