# `pointer-gestures-unstable-v1` + touchpad gesture bindings — implementation plan

## Goal

1. Advertise `zwp_pointer_gestures_v1` at **version 3** and forward libinput
   touchpad gestures (swipe, pinch, hold) to the client under the pointer
   (Phases 1–2).
2. Let tema reserve swipe gestures through a `[gestures]` config table, in the
   style of `[bindings]` (Phase 3, trigger mode: the action runs when the fingers
   lift).
3. A horizontal swipe bound to `workspace-next` / `workspace-previous` drives the
   existing workspace slide 1:1 with finger travel (Phase 4).

| Interface | Requests | Events |
|---|---|---|
| `zwp_pointer_gestures_v1` (global, v3) | `get_swipe_gesture` (0), `get_pinch_gesture` (1), `release` (2, since 2), `get_hold_gesture` (3, since 3) | — |
| `zwp_pointer_gesture_swipe_v1` | `destroy` (0) | `begin` (0), `update` (1), `end` (2) |
| `zwp_pointer_gesture_pinch_v1` | `destroy` (0) | `begin` (0), `update` (1), `end` (2) |
| `zwp_pointer_gesture_hold_v1` | `destroy` (0, since 3) | `begin` (0, since 3), `end` (1, since 3) |

The protocol has **no error enum**.

Prerequisite: Phase 0 of `PROTOCOLS_PLAN.md` is done (the four interfaces are
generated and stubbed in `fake_obj!`).

Spec XML: `/usr/share/wayland-protocols/unstable/pointer-gestures/pointer-gestures-unstable-v1.xml`
(inside a toolbox: `/run/host/usr/share/...`).

Reference implementations (behavior only): wlroots
`~/github/wlroots/types/wlr_pointer_gestures_v1.c`, jay
`~/github/jay/src/ifs/wl_seat/gesture_owner.rs`, sway
`~/github/sway/sway/input/seatop_default.c` (gesture bindings eat gestures).

**Rules for the implementer.** Every design choice is made below; there are no
open questions to wait for. Do the phases **in order**, one commit per phase,
`cargo build` and `cargo test` green with no new warnings after each. Each phase
leaves a working compositor, so the work can stop after any phase. If the code
differs from what this plan describes, stop and report instead of improvising.
Line numbers were taken at commit `87edeac`; search for the named symbol if they
drifted. Manual checks are never part of "Done when": list the manual steps of
the phase in your report and the human runs them.

---

## Decisions (settled, do not revisit)

### Routing to clients (Phases 1–2)

- A gesture is delivered to the **client owning the pointer-focus surface at
  `begin`** (`state.seat.pointer_focus.target.surface`). That surface is the
  gesture's *target*; `begin` carries it (it may be a subsurface or a popup).
- `begin` is **swallowed** (target `None`) when, at `begin` time:
  - there is no pointer focus, or
  - a DnD is active (`state.seat.active_drag().is_some()`, which also covers
    `xdg_toplevel_drag`), or
  - a compositor pointer grab is active (`state.seat.pointer_interactive_grab.is_some()`:
    interactive move/resize, tiled drag, split resize).
  A swallowed gesture is still tracked, so its later `update`/`end` are dropped.
- **Focus change rule:** a gesture is cancelled only when pointer focus moves to
  **no surface or to a surface of another client**. A re-pick to another surface
  of the same client (subsurface, popup) keeps the gesture alive; updates and the
  end keep going to that client. The cancel sends `end(cancelled = 1)` to the
  target client and drops the rest of the gesture.
- The cancel happens **eagerly, before `wl_pointer.leave`**, at every place that
  moves pointer focus (Phase 2, step 2d), and **lazily** in `update`/`end` as a
  backstop: the client that `begin` would pick now must equal the target client.
  Exception: when a client destroys the focused surface itself, the `leave` is
  written immediately and the cancelled `end` is queued, so it arrives after
  `leave` (acceptable: the client destroyed the surface).
- libinput never interleaves two gestures. If a `begin` arrives while one is
  active anyway, the active one is cancelled first. An `update`/`end` of a kind
  different from the active gesture is ignored.
- Every gesture event resets the idle clock (`record_real_input`).
- Session lock: `gate_for_session_lock` clears pointer focus (→ cancel). Gestures
  that begin while locked go to the lock surface if it has pointer focus, and are
  never bound by tema. Session pause: `quiesce_for_session_pause` clears pointer
  focus (→ cancel). Device removal (`LibinputAction::Quiesce`) cancels the
  gesture before libinput drains the device's events. Pointer lock / confine and
  popup grabs: no special case. A `Quiesce` of **any** device (a keyboard too)
  ends the gesture in progress; accepted, since device removal mid-gesture is
  rare and libinput would drop the end of a removed touchpad's gesture anyway.

### Objects (Phases 1–2)

- Resources are tracked per `wl_pointer`, like `zwp_relative_pointer_v1`
  (`SeatState.relative_pointers`, `src/seat.rs:358`). When the `wl_pointer` is
  released its gesture objects become inert.
- Events go to **every** live gesture object of the right kind belonging to the
  target client (all its `wl_pointer`s).
- A gesture object created **while a gesture is in progress** is accepted and
  receives that gesture's remaining `update`/`end` without a `begin` (wlroots
  does the same; clients ignore an `end` they did not see begin).
- `release` on a manager bound below version 2, and `get_hold_gesture` on a
  manager bound below version 3, disconnect with `wl_display::Error::InvalidMethod`
  (pattern: `wl_data_device_manager.release`, `src/wayland_objects/wl_data_device_manager.rs:86`).
  `release` destroys only the manager.
- `begin` and `end` take a fresh seat serial (`state.seat.next_serial()`), recorded
  with `record_client_serial` when written. `time` is libinput's millisecond time;
  a compositor-side cancel uses `monotonic_time_msec()`.
- `dx`/`dy` are libinput's **accelerated** deltas (`dx()`/`dy()`), logical units,
  multiplied by the client's wire scale on the way out (`Client::wire_point`).
  Pinch `scale` (absolute, libinput `scale()`) and `rotation` (relative degrees
  clockwise, `angle_delta()`) are never wire-scaled. `fingers` is
  `u32::try_from(finger_count()).unwrap_or(0)`. `cancelled` is `1`/`0` (`i32`).
- The `begin` writer skips a target surface that no longer exists
  (`!surface.exists(state)`), like the `PointerLeave` writer.
- No config option hides the global.

### Gesture bindings (Phase 3)

- New top-level config table `[gestures]`, `BTreeMap<String, ActionFile>`: same
  value shape as `[bindings]` (`{ action = "...", command = "...", index = N }`),
  same action names, same validation (`compositor_action_from_file`).
- **Key syntax:** `swipe:<fingers>:<direction>`, e.g. `"swipe:3:left"`.
  - The kind is `swipe` (ASCII case-insensitive). `pinch` and `hold` are
    **rejected** with the error `gesture binding `<key>`: only swipe gestures can
    be bound`. Rationale: two-finger pinch is the zoom gesture of browsers and
    viewers and hold is how clients stop kinetic scrolling; binding them would
    break apps for little gain. Swipe needs three or more fingers, so two-finger
    scrolling is never affected.
  - `<fingers>` is a decimal integer in `3..=5` (libinput reports swipes with
    3 or more fingers; 5 is the most any touchpad reports). Anything else →
    `gesture binding `<key>`: finger count must be 3, 4 or 5`.
  - `<direction>` is `left`, `right`, `up` or `down` (ASCII case-insensitive).
    Anything else → `gesture binding `<key>`: direction must be left, right, up or down`.
  - Surrounding whitespace in each part is trimmed. Exactly three `:`-separated
    parts, otherwise `gesture binding `<key>` must look like swipe:<fingers>:<direction>`.
  - No modifiers. Two keys parsing to the same `(fingers, direction)` →
    `duplicate gesture binding for `<key>``.
- **Ownership is decided at `begin` by finger count:** a swipe whose finger count
  has **any** `[gestures]` binding (any direction) is owned by tema from begin to
  end and never reaches clients. A swipe with an unbound finger count, and every
  pinch and hold, go to clients. A swipe that begins while the session lock gates
  input is never owned.
- **Direction is decided at `end`** (trigger mode) from the accumulated `dx`/`dy`
  of all updates: dominant axis = horizontal when `|dx| >= |dy|`, else vertical;
  distance = `max(|dx|, |dy|)`. If distance `< 64.0` logical px
  (`GESTURE_TRIGGER_DISTANCE`), nothing happens. Otherwise direction is
  `left` (`dx < 0`), `right` (`dx > 0`), `up` (`dy < 0`) or `down` (`dy > 0`), and
  the binding for `(fingers, direction)` runs through `config::execute_action`.
  No binding for that direction → nothing (the gesture was still swallowed).
  A libinput-cancelled end runs nothing.
- The config is read at `begin` (ownership) and at `end` (lookup); a reload in
  between is fine.
- `config.toml.example` ships:
  ```toml
  [gestures]
  # Touchpad swipes. Keys are swipe:<fingers>:<direction>, fingers 3 to 5,
  # direction left, right, up or down. A finger count with any binding here is
  # reserved: those swipes never reach applications. Pinch and hold always do.
  # A binding runs when the fingers lift.
  "swipe:3:left" = { action = "workspace-next" }
  "swipe:3:right" = { action = "workspace-previous" }
  ```
  Phase 4 replaces the line `# A binding runs when the fingers lift.` with
  `# Horizontal swipes bound to workspace-next / workspace-previous follow the`
  and `# fingers; every other binding runs when the fingers lift.`
  Natural direction: fingers moving **left** push the content left, and tema's
  `Next` slide brings the incoming workspace in **from the right**
  (`WorkspaceTransitionDirection` doc, `src/visual_animation/workspace.rs:7`),
  so left = next, like GNOME and macOS. Without a config file there are no
  gesture bindings (same as `[bindings]`: `defaults_with_path` has none).

### 1:1 workspace tracking (Phase 4)

- **Always on** for a binding whose action is `workspace-next` or
  `workspace-previous` **and** whose direction is `left` or `right`; no config
  flag. Rationale: following the fingers is strictly better than a delayed jump
  for the one action whose animation is spatial, and fewer knobs means fewer
  untested combinations. Vertical bindings and every other action stay in trigger
  mode.
- Tracking starts once the accumulated travel reaches **16.0** logical px
  (`WORKSPACE_SWIPE_START_DISTANCE`) on either axis. At that moment: if
  `|dx| >= |dy|`, the direction is `left` when `dx < 0` else `right`; if the
  binding for `(fingers, that direction)` is workspace-next/previous and
  `State::begin_workspace_swipe` succeeds, tracking runs; in every other case
  (vertical, other action, no binding, start refused) the gesture falls back to
  trigger mode for the rest of the gesture.
- `begin_workspace_swipe` refuses (→ trigger mode) when: input is gated by the
  session lock; there is no active/fallback output or group; the group has fewer
  than 2 workspaces; the group's transition is already a Tracking one; or both
  workspace animation durations are zero. A **running non-tracking slide** (e.g.
  the previous swipe or a keybinding still settling) is **snapped to its end**
  (`group.transition = None`; `active_workspace` already points at its target)
  and tracking starts from the now-active workspace — Hyprland does the same.
  Otherwise it installs a **Tracking** transition `from = active`, `to = adjacent`
  with the same **wrap-around** rule as `State::activate_adjacent_workspace`
  (`(index ± 1) % len`), so swiping past the last workspace reaches the first,
  exactly like the keybinding. No rubber-band.
- **Tracking direction follows the fingers:** the transition's
  `WorkspaceTransitionDirection` is the bound action (`workspace-next` → `Next`,
  `workspace-previous` → `Previous`), **not** `workspace_transition_direction`
  (`src/state.rs:1179`, which compares indices and would say `Previous` for a
  wrap from the last workspace to the first). This is deliberate so the slide
  moves with the fingers on a wrap; do not "fix" it. On commit,
  `sync_workspace_transition` keeps the existing transition (it involves both
  workspaces), so the direction stays.
- **Progress mapping:** `travel = sign * dx_total` where `sign = -1.0` for a
  `left` binding and `+1.0` for `right`, and `dx_total` is the accumulated
  `dx` since the gesture began (including the 16 px start). `progress =
  clamp(travel / WORKSPACE_SWIPE_DISTANCE, 0.0, 1.0)` with
  `WORKSPACE_SWIPE_DISTANCE = 300.0` logical px (Hyprland's default
  `gestures:workspace_swipe_distance`): a fixed touchpad travel, independent of
  the output width. Reversing the fingers lowers progress; it clamps at 0 (the
  original workspace fully back) and never flips to the other neighbor within one
  gesture.
- At tracking start, and whenever the cancel path drops the transition at once,
  tema publishes the workspace state of the group's outputs
  (`ext_workspace_manager_v1::publish_workspace_state_changed`), so the incoming
  workspace's windows get `wl_surface.enter`, their preferred scale and a relayout
  while they slide in (visibility already shows both endpoints of
  `group.transition`, `src/scene/visibility.rs:198-209`).
- While tracking, `WorkspaceGroupTransition` is in a new `Tracking` phase: the
  animation pump never advances it, `needs_frames()` is false, `pause()` keeps it
  `Tracking`, and its two progress values are set directly from finger travel.
  `active_workspace` is **not** changed until the end commits. Each progress
  change requests a frame on every output of the group.
- **Velocity:** `velocity` (logical px/ms along `travel`) is an exponential moving
  average updated on each swipe update with `dt = time - last_time > 0`:
  `velocity = 0.5 * velocity + 0.5 * (travel_delta / dt)`. At end, if
  `end_time - last_time > 50` ms the velocity is treated as `0.0` (fingers rested
  before lifting).
- **End:** libinput-cancelled → cancel. Else if `|velocity| >= 0.5` px/ms
  (`WORKSPACE_SWIPE_FLING_VELOCITY`) → commit iff `velocity > 0`. Else commit iff
  `progress >= 0.5` (`WORKSPACE_SWIPE_COMMIT_PROGRESS`).
  - Commit: `state.activate_workspace(to)` (which retargets the existing
    transition to goal 1 through `sync_workspace_transition`, so the slide
    continues from the current progress with the remaining duration), then the
    same tail as the keybinding (`release_pointer_capture`, publish, kick the pump).
  - Cancel: `transition.request_goal(UnitValue::ZERO)` (drop the transition if
    already there), kick the pump; the slide returns from the current progress.
    When the session is inactive (`!state.session_active`, VT switched away) the
    transition is dropped at once instead (`group.transition = None`): nothing
    can present, so there is nothing to animate.
- A new `begin` of any kind first aborts an owned swipe still in progress
  (`abort_owned_swipe`), so a Tracking transition can never be left behind.
- **Abort outcomes** (the rest of the gesture is swallowed and runs nothing):
  - The group's transition stops being *our* Tracking transition (a keybinding or
    IPC switched workspace mid-swipe, an output/group was removed and
    `clear_invalid_workspace_transition` dropped it): detected on the next update
    or at end; tema leaves the transition alone.
  - Session lock (`gate_for_session_lock`), session pause / VT switch
    (`quiesce_for_session_pause`), device removal (`LibinputAction::Quiesce`) and
    libinput `Stop`: tema cancels the slide (goal 0) if it is still ours.

---

## What already exists (reuse, do not rebuild)

- Generated code (after Phase 0): modules `zwp_pointer_gestures_v1`,
  `zwp_pointer_gesture_swipe_v1`, `zwp_pointer_gesture_pinch_v1`,
  `zwp_pointer_gesture_hold_v1` in `src/protocol_generated.rs`; ids
  `ZwpPointerGesturesV1Id`, `ZwpPointerGestureSwipeV1Id`,
  `ZwpPointerGesturePinchV1Id`, `ZwpPointerGestureHoldV1Id`. Expected shapes
  (generator rules in `src/protocol.rs`: `int`→`i32`, `fixed`→`f32`, `object`→typed
  id, `*_SINCE` consts only when > 1):
  - `zwp_pointer_gestures_v1::Request::{GetSwipeGesture { id: ZwpPointerGestureSwipeV1Id, pointer: WlPointerId }, GetPinchGesture { id: ZwpPointerGesturePinchV1Id, pointer: WlPointerId }, Release, GetHoldGesture { id: ZwpPointerGestureHoldV1Id, pointer: WlPointerId }}`;
    consts `RELEASE_SINCE = 2`, `GET_HOLD_GESTURE_SINCE = 3`.
  - `zwp_pointer_gesture_swipe_v1::Request::Destroy`;
    `Event::{Begin { serial: u32, time: u32, surface: WlSurfaceId, fingers: u32 }, Update { time: u32, dx: f32, dy: f32 }, End { serial: u32, time: u32, cancelled: i32 }}`.
  - `zwp_pointer_gesture_pinch_v1`: same, with
    `Update { time: u32, dx: f32, dy: f32, scale: f32, rotation: f32 }`.
  - `zwp_pointer_gesture_hold_v1::Request::Destroy`;
    `Event::{Begin { serial, time, surface: WlSurfaceId, fingers }, End { serial, time, cancelled: i32 }}`.
  - `Constants` impls give `INTERFACE_NAME` / `INTERFACE_VERSION` (3).
  If any name differs, stop and report.
- Template: `src/wayland_objects/zwp_relative_pointer_manager_v1.rs`,
  `src/wayland_objects/zwp_relative_pointer_v1.rs`; seat side
  `SeatState.relative_pointers` (`src/seat.rs:358`), `unregister_pointer`
  (`:501`), `register_relative_pointer` (`:509`), `relative_pointers_for_client`
  (`:544`), `remove_client` (`:1051`, relative pointers at `:1069`),
  `clear_device_state` (`:475`).
- Version gate pattern: `src/wayland_objects/wl_data_device_manager.rs:85-95`.
- Manager test fixture pattern: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs:87-170`.
- Seat → client events: `SeatClientEvent` (`src/seat.rs:58`),
  `dispatch_client_event` (`src/seat.rs:2284`), `Client::handle_seat_event`
  (`src/clients.rs:1364`; `PointerLeave` arm with its `surface.exists` guard
  `:1391`; relative motion arm `:1470`; `Self::wire_point` `:1322`). Comment to
  update at `src/clients.rs:1373-1376`.
- Pointer focus: `SeatState.pointer_focus: Option<SurfaceFocusPick>`
  (`src/seat.rs:327`), `next_serial` (`:1160`), `record_client_serial` (`:1190`),
  `active_drag()` (`:828`), `pointer_interactive_grab` field (`:337`).
- Focus-moving sites: `refresh_pointer_focus` `src/input/focus.rs:700` (change
  block `:737`; every refresh path goes through it), `clear_pointer_focus`
  `src/seat.rs:1842` (used by `gate_for_session_lock` `:1788` and
  `quiesce_for_session_pause` `:1812`), `clear_pointer_focus_for_compositor_grab`
  `src/input/grab.rs:958`, `leave_destroyed_surface_focus` `src/input/focus.rs:469`
  (takes `&mut ClientDispatcher`, which derefs to `Dispatcher`, `src/clients.rs:3175`).
- Time: `crate::seat::monotonic_time_msec()` (`src/seat.rs:2060`);
  `src/input/focus.rs:1080` has a private copy.
- libinput: event loop `src/libinput.rs:224` (keyboard arm `:352`, catch-all
  `_ => {}` `:375`), `Quiesce { devnum } => self.quiesce_device(state, devnum)`
  (`:393`), `Stop` (`:418-440`), `record_real_input` (`:212`). `input` 0.9.0 with
  default features (`libinput_1_21`) has `GestureEvent::Hold`. All gesture enums
  are `#[non_exhaustive]`: every `match` needs `_ => {}`. Traits:
  `GestureEventTrait` (`time()`, `finger_count()`), `GestureEventCoordinates`
  (`dx()`, `dy()`), `GesturePinchEventTrait` (`scale()`), `GestureEndEvent`
  (`cancelled()`); `GesturePinchUpdateEvent::angle_delta()` is inherent.
- Config: `RuntimeConfig` (`src/config.rs:146`), `Binding` (`:446`),
  `CompositorAction` (`:473`), `ActionFile` (`:497`), `ConfigFile` (`:543`),
  `compile` (`:860`, bindings loop `:861-871`), `defaults_with_path` (`:971`),
  `binding_for_key` (`:1023`), `execute_action` (`:1650`),
  `compositor_action_from_file` (`:1738`), `activate_adjacent_workspace` (`:2098`),
  `publish_workspace_group` (`:2017`), `parse_binding` (`:2131`), test
  `example_config_keeps_the_daily_bindings` (`:3789`), test helpers
  `insert_managed_root` (`:3965`), `group_workspaces` / `group_transition` /
  `output_frame_requested` (`:4273-4300`), `RuntimeConfig::parse_for_test`.
  Keybinding dispatch: `src/seat.rs:1889-1896`.
- Workspaces: `WorkspaceGroup { outputs, workspaces, active_workspace, transition }`
  (`src/state.rs:568`), `activate_workspace` (`:1803`),
  `activate_adjacent_workspace` (`:1837`), `workspace_motion_for_output` (`:1878`),
  `sync_workspace_transition` (`:1929`), `clear_invalid_workspace_transition`
  (`:1963`), the pump's transition loop (`:3166-3220`: pauses when the group cannot
  present, otherwise `resume()` + `advance_sides`), `workspace_group_output_ids`
  (`:1871`), `workspace_group_for_output` (`:1358`), `active_output_id`,
  `fallback_output_id`, `output_bounds`. Visibility uses `group.transition`'s two
  endpoints (`src/scene/visibility.rs:198-209`).
- Animation: `WorkspaceGroupTransition`, `TransitionPhase`, `request_goal`,
  `pause`/`resume`, `advance_sides`, `start_side` (remaining duration from the
  current progress) in `src/visual_animation/workspace.rs`; `UnitValue`
  (`src/visual_animation/track.rs`: `ZERO`, `ONE`, `saturating_from_ratio`).
  `config.animations.workspace_in()/workspace_out().duration()`
  (`src/animation_config.rs:203-207`).
- Redraw: `crate::drm::request_outputs(state, ids, dispatcher)` (`src/drm.rs:5801`),
  `crate::drm::kick_visual_animation_pump(dispatcher)` (`:5854`).
- Test helpers: `state_for_tests`, `test_client_and_dispatcher`, `fake_focus`,
  `test_output_drm0_wh` (`src/test_support.rs:21`, `:186`, `:239`, `:169`);
  `Dispatcher::test_take_actions_for::<T, I>(id)` (`src/runner.rs:351`, ordered,
  removes them), `test_has_queued_action_for` (`:381`), `test_count_queued_action`
  (`:399`), `test_for_each_queued_action`; `Client::set_wire_scale_for_tests`
  (`src/clients.rs:872`); `WireScale::new(2)`; test `DragState` in
  `local_drag_drop_without_source_finishes_immediately` (`src/seat.rs:7639`).
  Wire words: `[object_id, (size_bytes << 16) | opcode, args…]`, fixed =
  `((v * 256.0).round() as i32) as u32`.

---

## Phase 1 — Protocol objects, seat registry, global (no events yet)

**Goal:** clients bind the global and create/destroy gesture objects; tema tracks
them per `wl_pointer`. No event is sent yet.

### 1a. `src/input/gesture.rs` (new) + `src/input/mod.rs`

Add `pub(crate) mod gesture;` to `src/input/mod.rs` after `pub(crate) mod focus;`.

```rust
//! `zwp_pointer_gestures_v1` resource bookkeeping and gesture routing.

use crate::{
    clients::Resolved,
    protocol_generated::{
        WaylandId, ZwpPointerGestureHoldV1Id, ZwpPointerGesturePinchV1Id,
        ZwpPointerGestureSwipeV1Id,
    },
};

/// One gesture object created through `zwp_pointer_gestures_v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerGestureResource {
    Swipe(Resolved<ZwpPointerGestureSwipeV1Id>),
    Pinch(Resolved<ZwpPointerGesturePinchV1Id>),
    Hold(Resolved<ZwpPointerGestureHoldV1Id>),
}

impl PointerGestureResource {
    pub(crate) fn wayland_id(self) -> WaylandId {
        match self {
            Self::Swipe(resource) => resource.wayland_id().into(),
            Self::Pinch(resource) => resource.wayland_id().into(),
            Self::Hold(resource) => resource.wayland_id().into(),
        }
    }
}
```

### 1b. `SeatState` registry (`src/seat.rs`)

- Add `WaylandId` to the `protocol_generated::{…}` import at the top.
- New field after `relative_pointers` (`:358`):
  ```rust
  /// `zwp_pointer_gesture_*_v1` objects, per `wl_pointer` they were created for.
  pointer_gestures: BTreeMap<Resolved<WlPointerId>, Vec<crate::input::gesture::PointerGestureResource>>,
  ```
  `BTreeMap::default()` in `Default for SeatState` after `relative_pointers`.
- `unregister_pointer` (`:501`): add `self.pointer_gestures.remove(&pointer);`.
- `remove_client` (`:1051`): after `self.relative_pointers.retain(…);` add
  `self.pointer_gestures.retain(|pointer, _| pointer.client_id() != client_id);`
- New methods next to the relative pointer ones:
  ```rust
  pub(crate) fn register_pointer_gesture(
      &mut self,
      pointer: Resolved<WlPointerId>,
      gesture: crate::input::gesture::PointerGestureResource,
  ) {
      let resources = self.pointer_gestures.entry(pointer).or_default();
      if !resources.contains(&gesture) {
          resources.push(gesture);
      }
  }

  pub(crate) fn unregister_pointer_gesture(
      &mut self,
      pointer: Resolved<WlPointerId>,
      gesture: WaylandId,
  ) {
      let Some(resources) = self.pointer_gestures.get_mut(&pointer) else {
          return;
      };
      resources.retain(|registered| registered.wayland_id() != gesture);
      if resources.is_empty() {
          self.pointer_gestures.remove(&pointer);
      }
  }

  #[cfg(test)]
  pub(crate) fn pointer_gestures(
      &self,
      pointer: Resolved<WlPointerId>,
  ) -> &[crate::input::gesture::PointerGestureResource] {
      self.pointer_gestures.get(&pointer).map(Vec::as_slice).unwrap_or(&[])
  }
  ```

### 1c. Gesture objects

`src/wayland_objects/zwp_pointer_gesture_swipe_v1.rs`:

```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwp_pointer_gesture_swipe_v1, WaylandId, WlPointerId, ZwpPointerGestureSwipeV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwpPointerGestureSwipeV1 {
    id: ZwpPointerGestureSwipeV1Id,
    pointer: Resolved<WlPointerId>,
}

impl ZwpPointerGestureSwipeV1 {
    pub(crate) fn new(id: ZwpPointerGestureSwipeV1Id, pointer: Resolved<WlPointerId>) -> Self {
        Self { id, pointer }
    }

    fn unregister(&self, state: &mut State) {
        state.seat.unregister_pointer_gesture(self.pointer, self.id.into());
    }
}

impl Object for ZwpPointerGestureSwipeV1 {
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
        match client.parse::<Self>(req, dispatcher)? {
            zwp_pointer_gesture_swipe_v1::Request::Destroy => {
                self.unregister(state);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        self.unregister(state);
    }
}
```

`zwp_pointer_gesture_pinch_v1.rs` (`ZwpPointerGesturePinchV1`, `ZwpPointerGesturePinchV1Id`)
and `zwp_pointer_gesture_hold_v1.rs` (`ZwpPointerGestureHoldV1`, `ZwpPointerGestureHoldV1Id`)
are identical with names substituted. If `mut self` warns `unused_mut`, drop `mut`.

### 1d. Manager + global: `src/wayland_objects/zwp_pointer_gestures_v1.rs`

```rust
use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    input::gesture::PointerGestureResource,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wl_display, zwp_pointer_gestures_v1, Constants, NewId, WaylandId, ZwpPointerGesturesV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay, zwp_pointer_gesture_hold_v1::ZwpPointerGestureHoldV1,
        zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1,
        zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1,
    },
};

#[derive(Debug)]
pub struct ZwpPointerGesturesV1Global;

impl ZwpPointerGesturesV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwpPointerGesturesV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZwpPointerGesturesV1::INTERFACE_NAME, ZwpPointerGesturesV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(
            state,
            ZwpPointerGesturesV1 { id: ZwpPointerGesturesV1Id::from(id), version },
        );
    }
}

#[derive(Debug)]
pub struct ZwpPointerGesturesV1 {
    id: ZwpPointerGesturesV1Id,
    version: u32,
}
```

`Object::on` (`use zwp_pointer_gestures_v1::Request::*;`):

| Request | Handling |
|---|---|
| `GetSwipeGesture { id, pointer }` | `let pointer = client.resolve_or_disconnect(pointer, state, dispatcher)?;` `let (swipe, _) = client.insert_object(state, ZwpPointerGestureSwipeV1::new(id, pointer));` `state.seat.register_pointer_gesture(pointer, PointerGestureResource::Swipe(swipe));` |
| `GetPinchGesture { id, pointer }` | same with `ZwpPointerGesturePinchV1` / `PointerGestureResource::Pinch` |
| `Release` | if `self.version < zwp_pointer_gestures_v1::RELEASE_SINCE`: `client.protocol_violation_disconnect(dispatcher, self.id.into(), wl_display::Error::InvalidMethod as u32, "zwp_pointer_gestures_v1.release requires version >= 2"); return Ok(());` else `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());` |
| `GetHoldGesture { id, pointer }` | if `self.version < zwp_pointer_gestures_v1::GET_HOLD_GESTURE_SINCE`: disconnect as above with `"zwp_pointer_gestures_v1.get_hold_gesture requires version >= 3"`, `return Ok(())`; else as swipe with `ZwpPointerGestureHoldV1` / `PointerGestureResource::Hold` |

### 1e. Registration

- `src/wayland_objects/mod.rs`: after `pub mod zwp_pointer_constraints_v1;` add
  `pub mod zwp_pointer_gesture_hold_v1;`, `pub mod zwp_pointer_gesture_pinch_v1;`,
  `pub mod zwp_pointer_gesture_swipe_v1;`, `pub mod zwp_pointer_gestures_v1;`;
  delete the four Phase 0 stub lines for these interfaces from `fake_obj!`.
- `src/globals.rs`: import `zwp_pointer_gestures_v1::ZwpPointerGesturesV1Global`
  and add `ZwpPointerGesturesV1Global::new,` right after
  `ZwpPointerConstraintsV1Global::new,` (`:135`). Advertising before events flow is
  harmless.

### Tests (Phase 1) — in `zwp_pointer_gestures_v1.rs`

Imports:
```rust
use std::collections::VecDeque;
use crate::{
    clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest, Resolved},
    globals::{Global, Globals},
    input::gesture::PointerGestureResource,
    object::RequestResult,
    protocol_generated::{
        Constants, NewId, WlPointerId, ZwpPointerGestureHoldV1Id, ZwpPointerGesturePinchV1Id,
        ZwpPointerGestureSwipeV1Id, ZwpPointerGesturesV1Id,
    },
    state::{ObjectId, State},
    test_support::{state_for_tests, test_client_and_dispatcher},
    wayland_objects::wl_pointer::WlPointer,
};
use super::{ZwpPointerGesturesV1, ZwpPointerGesturesV1Global};
```
Fixture: `fn fixture(version: u32) -> Fixture` — client 1, `WlPointer::new(WlPointerId::from(5), 9)`
inserted and registered (`state.seat.register_pointer(pointer)`), manager
`ZwpPointerGesturesV1 { id: ZwpPointerGesturesV1Id::from(6), version }`; `request`,
`dispatch`, `closed` helpers copied from `zwp_idle_inhibit_manager_v1.rs:120-155`.

1. `pointer_gestures_global_is_advertised_at_version_three` — `globals.contains_interface("zwp_pointer_gestures_v1")`
   after `initialize`; `ZwpPointerGesturesV1Global.interface() == ("zwp_pointer_gestures_v1", 3)`;
   `bind(…, NewId::from(6), 2, …)` inserts a manager with `version == 2`.
2. `each_get_request_registers_one_object_of_its_kind` — v3; opcode 0 `[7, 5]`,
   1 `[8, 5]`, 3 `[9, 5]`; `state.seat.pointer_gestures(pointer) == [Swipe(7), Pinch(8), Hold(9)]`
   (values from `client.resolve(…Id::from(n), &state).unwrap()`).
3. `destroying_a_gesture_object_unregisters_it` — swipe 7 + pinch 8; `destroy`
   (opcode 0, no args) on 7; registry `[Pinch(8)]`; `!client.contains_object(ZwpPointerGestureSwipeV1Id::from(7), &state)`.
4. `release_keeps_created_gestures` — v2; swipe 7; `release` (opcode 2); manager
   gone, swipe 7 exists and registered; `!closed`.
5. `release_below_version_two_disconnects` — v1; `release` → `closed`.
6. `get_hold_gesture_below_version_three_disconnects` — v2; opcode 3 `[9, 5]` →
   `closed`, no hold object.
7. `releasing_the_wl_pointer_or_disconnecting_forgets_its_gestures` — swipe 7;
   `state.seat.unregister_pointer(pointer)` → registry empty; register pointer
   again + swipe 8; `state.seat.remove_client(ClientId::from_raw(1))` → empty.

**Done when:** build + tests green, no new warnings; diff touches only
`src/input/mod.rs`, `src/input/gesture.rs`, `src/seat.rs`, `src/globals.rs`,
`src/wayland_objects/mod.rs` and the four new object files.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise zwp_pointer_gestures_v1 and track gesture objects

Add the zwp_pointer_gestures_v1 global (version 3) and the swipe, pinch and
hold gesture objects. The seat keeps them per wl_pointer so gestures can be
routed to them. No gesture event is sent yet.
```

---

## Phase 2 — Event delivery: client writer, seat routing, libinput

**Goal:** libinput gestures reach the client under the pointer with every rule of
"Routing to clients". One commit.

### 2a. Object send methods

`ZwpPointerGestureSwipeV1` (add imports `crate::clients::EventWriter`,
`crate::protocol_generated::WlSurfaceId`):

```rust
pub(crate) fn send_begin(
    &self,
    serial: u32,
    time: u32,
    surface: Resolved<WlSurfaceId>,
    fingers: u32,
    dispatcher: &mut ClientDispatcher,
) {
    self.send_event(
        zwp_pointer_gesture_swipe_v1::Event::Begin {
            serial,
            time,
            surface: surface.wayland_id(),
            fingers,
        },
        dispatcher,
    );
}

pub(crate) fn send_update(&self, time: u32, dx: f32, dy: f32, dispatcher: &mut ClientDispatcher) {
    self.send_event(zwp_pointer_gesture_swipe_v1::Event::Update { time, dx, dy }, dispatcher);
}

pub(crate) fn send_end(
    &self,
    serial: u32,
    time: u32,
    cancelled: bool,
    dispatcher: &mut ClientDispatcher,
) {
    self.send_event(
        zwp_pointer_gesture_swipe_v1::Event::End { serial, time, cancelled: i32::from(cancelled) },
        dispatcher,
    );
}
```

`ZwpPointerGesturePinchV1`: same `send_begin`/`send_end`, plus
`send_update(&self, time: u32, dx: f32, dy: f32, scale: f32, rotation: f32, dispatcher: &mut ClientDispatcher)`
writing `Event::Update { time, dx, dy, scale, rotation }`.
`ZwpPointerGestureHoldV1`: `send_begin`/`send_end` only.

### 2b. `src/input/gesture.rs` additions

Extend the imports to:
```rust
use crate::{
    clients::{ClientDispatcher, ClientId, Resolved},
    protocol_generated::{
        WaylandId, WlSurfaceId, ZwpPointerGestureHoldV1Id, ZwpPointerGesturePinchV1Id,
        ZwpPointerGestureSwipeV1Id,
    },
    runner::Dispatcher,
    seat::{dispatch_client_event, SeatClientEvent},
    state::State,
};
```

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerGestureKind {
    Swipe,
    Pinch,
    Hold,
}

/// The libinput gesture in progress on the seat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivePointerGesture {
    pub(crate) kind: PointerGestureKind,
    /// Surface whose client was sent `begin`. Only its client matters after
    /// `begin`. `None` when the gesture was swallowed or has been cancelled:
    /// later updates and the end from libinput are dropped.
    pub(crate) target: Option<Resolved<WlSurfaceId>>,
}

impl PointerGestureResource {
    pub(crate) fn kind(self) -> PointerGestureKind {
        match self {
            Self::Swipe(_) => PointerGestureKind::Swipe,
            Self::Pinch(_) => PointerGestureKind::Pinch,
            Self::Hold(_) => PointerGestureKind::Hold,
        }
    }

    pub(crate) fn send_begin(
        self,
        state: &State,
        serial: u32,
        time: u32,
        surface: Resolved<WlSurfaceId>,
        fingers: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        match self {
            Self::Swipe(resource) => {
                if let Some(object) = resource.try_ref(state) {
                    object.send_begin(serial, time, surface, fingers, dispatcher);
                }
            }
            Self::Pinch(resource) => {
                if let Some(object) = resource.try_ref(state) {
                    object.send_begin(serial, time, surface, fingers, dispatcher);
                }
            }
            Self::Hold(resource) => {
                if let Some(object) = resource.try_ref(state) {
                    object.send_begin(serial, time, surface, fingers, dispatcher);
                }
            }
        }
    }

    pub(crate) fn send_end(
        self,
        state: &State,
        serial: u32,
        time: u32,
        cancelled: bool,
        dispatcher: &mut ClientDispatcher,
    ) {
        // Same three arms, each calling `object.send_end(serial, time, cancelled, dispatcher)`.
    }
}

/// Surface a client gesture starting now would go to.
fn gesture_target(state: &State) -> Option<Resolved<WlSurfaceId>> {
    if state.seat.active_drag().is_some() || state.seat.pointer_interactive_grab.is_some() {
        return None;
    }
    state.seat.pointer_focus.map(|focus| focus.target.surface)
}

pub(crate) fn handle_pointer_gesture_begin(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    kind: PointerGestureKind,
    time: u32,
    fingers: u32,
) {
    cancel_pointer_gesture(state, dispatcher, time);
    let target = gesture_target(state);
    state.seat.active_pointer_gesture = Some(ActivePointerGesture { kind, target });
    let Some(surface) = target else {
        return;
    };
    let serial = state.seat.next_serial();
    dispatch_client_event(
        dispatcher,
        surface.client_id(),
        SeatClientEvent::PointerGestureBegin { kind, serial, time, surface, fingers },
    );
}

/// Client for an update or end of `kind`. Cancels the gesture first when the
/// client that `begin` would pick now is not the target's client.
fn live_target(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    kind: PointerGestureKind,
    time: u32,
) -> Option<ClientId> {
    let active = state.seat.active_pointer_gesture?;
    if active.kind != kind {
        return None;
    }
    let client_id = active.target?.client_id();
    if gesture_target(state).map(|surface| surface.client_id()) == Some(client_id) {
        return Some(client_id);
    }
    cancel_pointer_gesture(state, dispatcher, time);
    None
}

pub(crate) fn handle_pointer_gesture_swipe_update(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    time: u32,
    dx: f64,
    dy: f64,
) {
    let Some(client_id) = live_target(state, dispatcher, PointerGestureKind::Swipe, time) else {
        return;
    };
    dispatch_client_event(
        dispatcher,
        client_id,
        SeatClientEvent::PointerGestureSwipeUpdate { time, dx: dx as f32, dy: dy as f32 },
    );
}

pub(crate) fn handle_pointer_gesture_pinch_update(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    time: u32,
    dx: f64,
    dy: f64,
    scale: f64,
    rotation: f64,
) {
    let Some(client_id) = live_target(state, dispatcher, PointerGestureKind::Pinch, time) else {
        return;
    };
    dispatch_client_event(
        dispatcher,
        client_id,
        SeatClientEvent::PointerGesturePinchUpdate {
            time,
            dx: dx as f32,
            dy: dy as f32,
            scale: scale as f32,
            rotation: rotation as f32,
        },
    );
}

pub(crate) fn handle_pointer_gesture_end(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    kind: PointerGestureKind,
    time: u32,
    cancelled: bool,
) {
    let Some(active) = state.seat.active_pointer_gesture else {
        return;
    };
    if active.kind != kind {
        return;
    }
    let client_id = live_target(state, dispatcher, kind, time);
    state.seat.active_pointer_gesture = None;
    let Some(client_id) = client_id else {
        return;
    };
    let serial = state.seat.next_serial();
    dispatch_client_event(
        dispatcher,
        client_id,
        SeatClientEvent::PointerGestureEnd { kind, serial, time, cancelled },
    );
}

/// End the gesture in progress as cancelled for the client that got its
/// `begin`. libinput's remaining updates and end are dropped.
pub(crate) fn cancel_pointer_gesture(state: &mut State, dispatcher: &mut Dispatcher, time: u32) {
    let Some(active) = state.seat.active_pointer_gesture.as_mut() else {
        return;
    };
    let Some(surface) = active.target.take() else {
        return;
    };
    let kind = active.kind;
    let serial = state.seat.next_serial();
    dispatch_client_event(
        dispatcher,
        surface.client_id(),
        SeatClientEvent::PointerGestureEnd { kind, serial, time, cancelled: true },
    );
}

/// Pointer focus is about to change to `new_client` (`None`: no focus). Cancel
/// unless the gesture's client keeps pointer focus.
pub(crate) fn cancel_pointer_gesture_unless_client(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    time: u32,
    new_client: Option<ClientId>,
) {
    let keeps = state
        .seat
        .active_pointer_gesture
        .and_then(|active| active.target)
        .is_some_and(|surface| Some(surface.client_id()) == new_client);
    if !keeps {
        cancel_pointer_gesture(state, dispatcher, time);
    }
}
```

### 2c. `src/seat.rs`

- `SeatState` new field after `pointer_gestures`:
  `pub(crate) active_pointer_gesture: Option<crate::input::gesture::ActivePointerGesture>,`
  default `None`.
- `clear_device_state` (`:475`): `self.active_pointer_gesture = None;`.
- `remove_client` (`:1051`), after the `pointer_gestures.retain` line:
  ```rust
  if let Some(gesture) = self.active_pointer_gesture.as_mut() {
      if gesture.target.is_some_and(|surface| surface.client_id() == client_id) {
          gesture.target = None;
      }
  }
  ```
- New method next to `register_pointer_gesture`:
  ```rust
  pub(crate) fn pointer_gestures_for_client(
      &self,
      client_id: ClientId,
      kind: crate::input::gesture::PointerGestureKind,
  ) -> Vec<crate::input::gesture::PointerGestureResource> {
      self.pointer_gestures
          .iter()
          .filter(|(pointer, _)| pointer.client_id() == client_id)
          .flat_map(|(_, gestures)| gestures.iter().copied())
          .filter(|gesture| gesture.kind() == kind)
          .collect()
  }
  ```
- `SeatClientEvent` (`:58`), after `RelativePointerMotion`:
  ```rust
  /// `begin` for the focused client's gesture objects of `kind`.
  PointerGestureBegin {
      kind: crate::input::gesture::PointerGestureKind,
      serial: u32,
      time: u32,
      surface: Resolved<WlSurfaceId>,
      fingers: u32,
  },
  /// Logical deltas; the client applies its wire scale.
  PointerGestureSwipeUpdate { time: u32, dx: f32, dy: f32 },
  /// `scale` is absolute since `begin`; `rotation` is degrees clockwise since the previous event.
  PointerGesturePinchUpdate { time: u32, dx: f32, dy: f32, scale: f32, rotation: f32 },
  PointerGestureEnd {
      kind: crate::input::gesture::PointerGestureKind,
      serial: u32,
      time: u32,
      cancelled: bool,
  },
  ```

### 2d. Eager cancel hooks

1. `refresh_pointer_focus`, `src/input/focus.rs:737`: first statement inside
   `if old_focus.map(|focus| focus.target) != new_focus.map(|focus| focus.target) {`
   (before `let serial = …`):
   ```rust
   crate::input::gesture::cancel_pointer_gesture_unless_client(
       state,
       dispatcher,
       time,
       new_focus.map(|focus| focus.target.client_id()),
   );
   ```
2. `clear_pointer_focus`, `src/seat.rs:1842`, first statement:
   `crate::input::gesture::cancel_pointer_gesture(state, dispatcher, monotonic_time_msec());`
3. `clear_pointer_focus_for_compositor_grab`, `src/input/grab.rs:958`, first
   statement: `crate::input::gesture::cancel_pointer_gesture(state, dispatcher, crate::seat::monotonic_time_msec());`
4. `leave_destroyed_surface_focus`, `src/input/focus.rs:469`, first statement
   inside `if state.seat.pointer_focus.is_some_and(|focus| focus.target.surface == surface) {`:
   `crate::input::gesture::cancel_pointer_gesture(state, dispatcher, monotonic_time_msec());`
   (`&mut ClientDispatcher` coerces to `&mut Dispatcher`; if it does not, pass
   `&mut **dispatcher`.)
5. `src/libinput.rs` `Quiesce { devnum } =>` (`:393`): replace with
   ```rust
   Quiesce { devnum } => {
       crate::input::gesture::cancel_pointer_gesture(
           state,
           dispatcher,
           crate::seat::monotonic_time_msec(),
       );
       self.quiesce_device(state, devnum);
   }
   ```

### 2e. `Client::handle_seat_event` (`src/clients.rs:1364`)

After the `RelativePointerMotion` arm:

```rust
SeatClientEvent::PointerGestureBegin { kind, serial, time, surface, fingers } => {
    if !surface.exists(state) {
        return;
    }
    let gestures = state.seat.pointer_gestures_for_client(self.id, kind);
    if !gestures.is_empty() {
        state.seat.record_client_serial(self.id, serial);
    }
    for gesture in gestures {
        gesture.send_begin(state, serial, time, surface, fingers, dispatcher);
    }
}
SeatClientEvent::PointerGestureSwipeUpdate { time, dx, dy } => {
    let (dx, dy) = Self::wire_point(scale, dx, dy);
    for gesture in state
        .seat
        .pointer_gestures_for_client(self.id, crate::input::gesture::PointerGestureKind::Swipe)
    {
        if let crate::input::gesture::PointerGestureResource::Swipe(swipe) = gesture {
            if let Some(swipe) = swipe.try_ref(state) {
                swipe.send_update(time, dx, dy, dispatcher);
            }
        }
    }
}
SeatClientEvent::PointerGesturePinchUpdate { time, dx, dy, scale: pinch_scale, rotation } => {
    let (dx, dy) = Self::wire_point(scale, dx, dy);
    for gesture in state
        .seat
        .pointer_gestures_for_client(self.id, crate::input::gesture::PointerGestureKind::Pinch)
    {
        if let crate::input::gesture::PointerGestureResource::Pinch(pinch) = gesture {
            if let Some(pinch) = pinch.try_ref(state) {
                pinch.send_update(time, dx, dy, pinch_scale, rotation, dispatcher);
            }
        }
    }
}
SeatClientEvent::PointerGestureEnd { kind, serial, time, cancelled } => {
    let gestures = state.seat.pointer_gestures_for_client(self.id, kind);
    if !gestures.is_empty() {
        state.seat.record_client_serial(self.id, serial);
    }
    for gesture in gestures {
        gesture.send_end(state, serial, time, cancelled, dispatcher);
    }
}
```

If `handle_seat_event` returns a value or the match is an expression where
`return;` does not fit, replace the guard with an `if surface.exists(state) { … }`
block around the arm body (as the `PointerLeave` arm does). The pinch arm binds
the event's `scale` as `pinch_scale` because `scale` is the local `WireScale`.

Replace the comment at `:1373-1376` with:
`// Surface-local pointer values are logical. A wire-scaled client receives them multiplied by S: positions, relative motion and gesture deltas. Pinch scale and rotation are unitless. wl_touch is not advertised; tablet and wp_pointer_warp do not exist.`

### 2f. libinput (`src/libinput.rs`)

Add to the `input::event::{…}` import:
`gesture::{GestureEndEvent, GestureEvent, GestureEventCoordinates, GestureEventTrait, GestureHoldEvent, GesturePinchEvent, GesturePinchEventTrait, GestureSwipeEvent},`

Before the final `_ => {}` of the event loop (`:375`):
```rust
input::Event::Gesture(gesture) => {
    record_real_input(state, dispatcher);
    deliver_gesture(state, dispatcher, gesture);
}
```

Next to `deliver_pointer_scroll`:

```rust
fn gesture_fingers(count: i32) -> u32 {
    u32::try_from(count).unwrap_or(0)
}

fn deliver_gesture(state: &mut State, dispatcher: &mut Dispatcher, event: GestureEvent) {
    use crate::input::gesture::{
        handle_pointer_gesture_begin, handle_pointer_gesture_end,
        handle_pointer_gesture_pinch_update, handle_pointer_gesture_swipe_update,
        PointerGestureKind::{Hold, Pinch, Swipe},
    };
    match event {
        GestureEvent::Swipe(swipe) => match swipe {
            GestureSwipeEvent::Begin(begin) => handle_pointer_gesture_begin(
                state,
                dispatcher,
                Swipe,
                begin.time(),
                gesture_fingers(begin.finger_count()),
            ),
            GestureSwipeEvent::Update(update) => handle_pointer_gesture_swipe_update(
                state,
                dispatcher,
                update.time(),
                update.dx(),
                update.dy(),
            ),
            GestureSwipeEvent::End(end) => {
                handle_pointer_gesture_end(state, dispatcher, Swipe, end.time(), end.cancelled())
            }
            _ => {}
        },
        GestureEvent::Pinch(pinch) => match pinch {
            GesturePinchEvent::Begin(begin) => handle_pointer_gesture_begin(
                state,
                dispatcher,
                Pinch,
                begin.time(),
                gesture_fingers(begin.finger_count()),
            ),
            GesturePinchEvent::Update(update) => handle_pointer_gesture_pinch_update(
                state,
                dispatcher,
                update.time(),
                update.dx(),
                update.dy(),
                update.scale(),
                update.angle_delta(),
            ),
            GesturePinchEvent::End(end) => {
                handle_pointer_gesture_end(state, dispatcher, Pinch, end.time(), end.cancelled())
            }
            _ => {}
        },
        GestureEvent::Hold(hold) => match hold {
            GestureHoldEvent::Begin(begin) => handle_pointer_gesture_begin(
                state,
                dispatcher,
                Hold,
                begin.time(),
                gesture_fingers(begin.finger_count()),
            ),
            GestureHoldEvent::End(end) => {
                handle_pointer_gesture_end(state, dispatcher, Hold, end.time(), end.cancelled())
            }
            _ => {}
        },
        _ => {}
    }
}
```
Remove any trait import the compiler reports unused; never add `#[allow]`.

### Tests (Phase 2)

**Seat routing** — `src/input/gesture.rs` `#[cfg(test)] mod tests`. Imports:
```rust
use crate::{
    clients::{Client, ClientAction, ClientId, Resolved},
    input::types::{PointerFocus, SurfaceFocusPick, SurfaceRect},
    protocol_generated::{WlPointerId, WlSurfaceId},
    runner::Dispatcher,
    seat::SeatClientEvent,
    state::{DragPhase, DragSource, DragState, ObjectId, State},
    test_support::{fake_focus, state_for_tests, test_client_and_dispatcher},
    wayland_objects::{wl_pointer::WlPointer, wl_surface::WlSurface},
};
use super::*;
```
(`PointerFocus` is the alias `SurfaceFocusPick`, `src/input/types.rs:157`; if
`DragSource` is not exported from `crate::state`, use the path the seat test at
`src/seat.rs:7639` uses.) Helpers: `fn focus(state: &mut State, client: u64, surface: u32)`
sets `state.seat.pointer_focus = Some(PointerFocus { target: fake_focus(ClientId::from_raw(client), WlSurfaceId::from(surface)), rect: SurfaceRect { x: 0, y: 0, width: 10, height: 10 } })`;
`fn gesture_events(dispatcher: &mut Dispatcher, client: u64) -> Vec<SeatClientEvent>`
= `dispatcher.test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(client))`
filtered to `ClientAction::SeatEvent { event }` → `event` (keeps order). Negative
checks use `dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(id, |a| matches!(a, ClientAction::SeatEvent { event: SeatClientEvent::PointerGesture… }))`.
Client A = 7 / surface 50, client B = 8 / surface 60.

1. `begin_goes_to_the_pointer_focus` — focus A; begin(Swipe, 10, 3) → client 7 gets
   one `PointerGestureBegin { kind: Swipe, time: 10, fingers: 3, surface }` with
   `surface == fake_focus(7, 50).surface`; `active_pointer_gesture == Some(ActivePointerGesture { kind: Swipe, target: Some(that surface) })`.
2. `updates_and_end_follow_the_begin` — focus A; begin(Pinch, 10, 2);
   pinch_update(11, 1.5, -2.0, 1.25, 4.0); end(Pinch, 12, false) → in order:
   Begin, `PinchUpdate { time: 11, dx: 1.5, dy: -2.0, scale: 1.25, rotation: 4.0 }`,
   `End { kind: Pinch, time: 12, cancelled: false }`; Begin and End serials
   differ; `active_pointer_gesture.is_none()` after.
3. `libinput_cancel_is_forwarded` — begin(Hold) then end(Hold, 5, true) → last
   event `End { kind: Hold, cancelled: true }`.
4. `begin_without_focus_swallows_the_whole_gesture` — no focus; begin(Swipe);
   focus A; swipe_update; end → no gesture event for client 7;
   `active_pointer_gesture.is_none()` after end.
5. `begin_during_a_drag_is_swallowed` — focus A; `state.seat.set_active_drag(…)`
   built like `src/seat.rs:7644` with `target: None`; begin(Swipe) → nothing for
   client 7; `target == None`.
6. `focus_moving_to_another_client_cancels` — focus A; begin(Swipe); focus B;
   swipe_update → client 7 gets `End { kind: Swipe, cancelled: true }`; client 8
   gets no gesture event; another update and the end produce nothing more.
6b. `focus_moving_within_the_client_keeps_the_gesture` — focus A; begin(Swipe);
   focus (7, surface 51); swipe_update(…, 3.0, 0.0) → client 7 gets
   `SwipeUpdate { dx: 3.0, .. }`, no `End`.
7. `clearing_focus_cancels_before_leave` — focus A; begin(Swipe);
   `crate::seat::quiesce_for_session_pause(&mut state, &mut dispatcher)` → among
   client 7's events, `PointerGestureEnd { cancelled: true, .. }` comes before
   `PointerLeave`; then end(Swipe, false) queues nothing for client 7.
8. `end_of_another_kind_is_ignored` — begin(Swipe); end(Pinch) → no End for
   client 7; `active_pointer_gesture.unwrap().kind == Swipe`.
9. `a_new_begin_cancels_the_previous_gesture` — begin(Swipe), begin(Pinch) →
   `End { kind: Swipe, cancelled: true }` then `Begin { kind: Pinch }`.
10. `client_removal_drops_the_target` — begin(Swipe) on A; `state.seat.remove_client(ClientId::from_raw(7))`;
    target `None`; focus A again; end → nothing for client 7.
11a. `refresh_to_no_focus_cancels_before_leave` — focus A (no outputs, so the
    scene pick is empty); begin(Swipe);
    `crate::input::refresh_pointer_focus(&mut state, &mut dispatcher, 5, false)` →
    client 7 gets `End { cancelled: true, time: 5 }` before `PointerLeave`.
11b. `destroyed_focus_surface_cancels` — client 7 via `test_client_and_dispatcher(7)`;
    real surface `client.insert_object(&mut state, WlSurface::new(WlSurfaceId::from(50), ClientId::from_raw(7), 6))`;
    `state.seat.pointer_focus = Some(PointerFocus { target: SurfaceFocus::new(surface), rect })`;
    begin(Swipe); with `let mut cd = client.test_dispatcher(&mut dispatcher);`
    call `crate::input::focus::leave_destroyed_surface_focus(&mut state, &mut cd, surface)`;
    drop `cd`; client 7 got `End { cancelled: true }`; `pointer_focus.is_none()`.

**Client writer** — `src/wayland_objects/zwp_pointer_gestures_v1.rs` tests
(add imports `crate::clients::ClientAction`, `crate::io_uring::model::IoUringAction`,
`crate::runner::{Dispatcher, Model}`, `crate::seat::SeatClientEvent`,
`crate::input::gesture::PointerGestureKind`, `crate::protocol_generated::WlSurfaceId`,
`crate::wire_scale::WireScale`,
`crate::wayland_objects::{wl_surface::WlSurface, zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1}`).
Send with `client.process(&mut state, ClientAction::SeatEvent { event }, &mut dispatcher).unwrap()`;
decode `IoUringAction::Sendmsg` buffers into `Vec<u32>` words and **count**
buffers equal to an expected word vector with `dispatcher.test_count_queued_action::<IoUringAction>(…)`.
Setup: client 3; real `WlSurface::new(WlSurfaceId::from(4), client_id, 6)`;
registered `WlPointer` 5 with swipe 7, pinch 8, hold 9; registered `WlPointer` 10
with swipe 11 (objects created with `::new(id, pointer)` and
`register_pointer_gesture`).

12. `begin_reaches_every_object_of_its_kind_only` — `Begin { kind: Swipe, serial: 20, time: 30, surface, fingers: 3 }`
    → exactly one buffer `[7, (24 << 16), 20, 30, 4, 3]` and one `[11, (24 << 16), 20, 30, 4, 3]`;
    zero buffers whose first word is 8 or 9.
13. `swipe_update_deltas_follow_the_wire_scale` — `client.set_wire_scale_for_tests(WireScale::new(2))`;
    `SwipeUpdate { time: 5, dx: 1.5, dy: -0.25 }` → one buffer each
    `[7, (20 << 16) | 1, 5, fixed(3.0), fixed(-0.5)]` and the same with 11.
14. `pinch_update_scales_deltas_but_not_scale_or_rotation` — scale 2,
    `PinchUpdate { time: 5, dx: 1.0, dy: 2.0, scale: 1.5, rotation: -10.0 }` →
    `[8, (28 << 16) | 1, 5, fixed(2.0), fixed(4.0), fixed(1.5), fixed(-10.0)]`.
15. `end_encodes_opcode_and_cancelled_flag` — `End { kind: Hold, serial: 21, time: 6, cancelled: true }`
    → `[9, (20 << 16) | 1, 21, 6, 1]`; `End { kind: Swipe, serial: 22, time: 6, cancelled: false }`
    → one `[7, (20 << 16) | 2, 22, 6, 0]` and one `[11, (20 << 16) | 2, 22, 6, 0]`.
16. `begin_for_a_dead_surface_is_skipped` — `Begin` with a `Resolved` surface
    whose object does not exist (`Resolved::new(client_id, WlSurfaceId::from(99), ObjectId::from(999usize))`)
    → no buffer at all.
17. `a_destroyed_gesture_object_gets_nothing` — destroy swipe 7 through its
    `destroy` request; a swipe `Begin` → only 11 gets a buffer.

**Done when:** build + tests green, no new warnings. Report these manual steps:
`WAYLAND_DEBUG=1` with a GTK4 app (e.g. `gtk4-demo`, `eog`): two-finger pinch
zooms and logs `zwp_pointer_gesture_pinch_v1.begin/update/end`; Firefox 3-finger
swipe navigates history; flinging a GTK4 list then resting one finger stops it
(hold); a keybinding that switches workspace mid-pinch logs `end(…, 1)` before
`wl_pointer.leave`.

**Commit** (stage only this phase's files by name; message exactly):
```
Deliver touchpad swipe, pinch and hold gestures to clients

libinput gestures go to the client under the pointer as begin, update and
end events. A gesture is cancelled when pointer focus moves to no surface or
to another client, and when libinput input is quiesced. GTK4 pinch-zoom and
Firefox history swipes now work.
```

---

## Phase 3 — `[gestures]` config + trigger-mode bindings

**Goal:** swipes whose finger count is bound are owned by tema and run their
action when the fingers lift. One commit.

### 3a. Config (`src/config.rs`)

```rust
/// Swipe direction of a `[gestures]` binding. `Up` is toward the top of the touchpad.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SwipeDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GestureBinding {
    /// The key as written in the config, e.g. `swipe:3:left`.
    pub description: String,
    pub fingers: u32,
    pub direction: SwipeDirection,
    pub action: CompositorAction,
}
```

- `RuntimeConfig`: new field `pub gesture_bindings: Vec<GestureBinding>,` after
  `mouse_bindings`; `defaults_with_path`: `gesture_bindings: Vec::new(),`.
- `ConfigFile`: new field `gestures: BTreeMap<String, ActionFile>,` after
  `mouse_bindings`.
- `compile`, after the mouse bindings loop:
  ```rust
  let mut gesture_bindings = Vec::with_capacity(parsed.gestures.len());
  let mut seen_gestures = BTreeSet::new();
  for (description, action) in parsed.gestures {
      let (fingers, direction) = parse_gesture_binding(&description)?;
      if !seen_gestures.insert((fingers, direction)) {
          bail!("duplicate gesture binding for `{description}`");
      }
      let action = compositor_action_from_file(&description, action)?;
      gesture_bindings.push(GestureBinding { description, fingers, direction, action });
  }
  ```
  and `gesture_bindings,` in the `Ok(Self { … })` after `mouse_bindings,`.
- New parser next to `parse_binding`:
  ```rust
  fn parse_gesture_binding(description: &str) -> anyhow::Result<(u32, SwipeDirection)> {
      let parts: Vec<&str> = description.split(':').map(str::trim).collect();
      let [kind, fingers, direction] = parts.as_slice() else {
          bail!("gesture binding `{description}` must look like swipe:<fingers>:<direction>");
      };
      if kind.eq_ignore_ascii_case("pinch") || kind.eq_ignore_ascii_case("hold") {
          bail!("gesture binding `{description}`: only swipe gestures can be bound");
      }
      if !kind.eq_ignore_ascii_case("swipe") {
          bail!("gesture binding `{description}` must look like swipe:<fingers>:<direction>");
      }
      let fingers = fingers
          .parse::<u32>()
          .ok()
          .filter(|fingers| (3..=5).contains(fingers))
          .ok_or_else(|| {
              anyhow::anyhow!("gesture binding `{description}`: finger count must be 3, 4 or 5")
          })?;
      let direction = match direction.to_ascii_lowercase().as_str() {
          "left" => SwipeDirection::Left,
          "right" => SwipeDirection::Right,
          "up" => SwipeDirection::Up,
          "down" => SwipeDirection::Down,
          _ => bail!(
              "gesture binding `{description}`: direction must be left, right, up or down"
          ),
      };
      Ok((fingers, direction))
  }
  ```
- Lookups on `impl RuntimeConfig`, next to `binding_for_pointer_button`:
  ```rust
  /// A swipe with this many fingers is reserved by tema.
  pub fn swipe_fingers_bound(&self, fingers: u32) -> bool {
      self.gesture_bindings.iter().any(|binding| binding.fingers == fingers)
  }

  pub fn binding_for_swipe(
      &self,
      fingers: u32,
      direction: SwipeDirection,
  ) -> Option<CompositorAction> {
      self.gesture_bindings
          .iter()
          .find(|binding| binding.fingers == fingers && binding.direction == direction)
          .map(|binding| binding.action.clone())
  }
  ```
- `config.toml.example`: insert the `[gestures]` block from the Decisions section
  right after the `[mouse_bindings]` block (before the `# Optional: fixed scale…`
  comment).

### 3b. Owned swipes (`src/input/gesture.rs`)

```rust
/// Travel needed before a bound swipe runs its action, in logical px.
pub(crate) const GESTURE_TRIGGER_DISTANCE: f64 = 64.0;

/// A swipe tema owns through `[gestures]`. It never reaches clients.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OwnedSwipe {
    pub(crate) fingers: u32,
    /// Accumulated libinput deltas since `begin`, logical px.
    pub(crate) dx: f64,
    pub(crate) dy: f64,
    pub(crate) mode: OwnedSwipeMode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OwnedSwipeMode {
    /// The direction is decided when the fingers lift.
    Trigger,
    /// The gesture ends without running anything.
    Aborted,
}
```

- `ActivePointerGesture`: change the derive to `#[derive(Clone, Copy, Debug, PartialEq)]`
  (drop `Eq`: `OwnedSwipe` holds `f64`) and add the field
  `pub(crate) owned: Option<OwnedSwipe>,`. Every existing construction gets
  `owned: None` (Phase 2's `handle_pointer_gesture_begin` and tests 1/… that
  compare the whole struct).
- `handle_pointer_gesture_begin`: its **first statement** becomes
  `abort_owned_swipe(state, dispatcher);` (before `cancel_pointer_gesture`), so a
  new gesture never leaves an owned swipe — and, from Phase 4, a Tracking
  transition — behind. Then, after `cancel_pointer_gesture(…)`, insert:
  ```rust
  if kind == PointerGestureKind::Swipe
      && !state.session_lock.input_gated()
      && state.config.swipe_fingers_bound(fingers)
  {
      state.seat.active_pointer_gesture = Some(ActivePointerGesture {
          kind,
          target: None,
          owned: Some(OwnedSwipe { fingers, dx: 0.0, dy: 0.0, mode: OwnedSwipeMode::Trigger }),
      });
      return;
  }
  ```
- `handle_pointer_gesture_swipe_update`: first statement:
  ```rust
  if let Some(owned) = state
      .seat
      .active_pointer_gesture
      .as_mut()
      .filter(|active| active.kind == PointerGestureKind::Swipe)
      .and_then(|active| active.owned.as_mut())
  {
      owned.dx += dx;
      owned.dy += dy;
      return;
  }
  ```
  (Phase 4 replaces the `return` with a call into tracking.)
- `handle_pointer_gesture_end`: after the `active.kind != kind` check insert:
  ```rust
  if let Some(owned) = active.owned {
      state.seat.active_pointer_gesture = None;
      if !cancelled && owned.mode == OwnedSwipeMode::Trigger {
          run_swipe_binding(state, dispatcher, owned);
      }
      return;
  }
  ```
- New:
  ```rust
  fn swipe_direction(dx: f64, dy: f64) -> Option<crate::config::SwipeDirection> {
      use crate::config::SwipeDirection;
      if dx.abs().max(dy.abs()) < GESTURE_TRIGGER_DISTANCE {
          return None;
      }
      Some(if dx.abs() >= dy.abs() {
          if dx < 0.0 { SwipeDirection::Left } else { SwipeDirection::Right }
      } else if dy < 0.0 {
          SwipeDirection::Up
      } else {
          SwipeDirection::Down
      })
  }

  fn run_swipe_binding(state: &mut State, dispatcher: &mut Dispatcher, owned: OwnedSwipe) {
      let Some(direction) = swipe_direction(owned.dx, owned.dy) else {
          return;
      };
      let Some(action) = state.config.binding_for_swipe(owned.fingers, direction) else {
          return;
      };
      log::info!("seat executing gesture binding fingers={} direction={direction:?} action={action:?}", owned.fingers);
      crate::config::execute_action(state, dispatcher, action);
  }

  /// Stop an owned swipe: it ends without running anything. Phase 4 also
  /// cancels a tracked workspace slide here.
  pub(crate) fn abort_owned_swipe(state: &mut State, dispatcher: &mut Dispatcher) {
      let _ = dispatcher;
      if let Some(owned) = state
          .seat
          .active_pointer_gesture
          .as_mut()
          .and_then(|active| active.owned.as_mut())
      {
          owned.mode = OwnedSwipeMode::Aborted;
      }
  }
  ```
  (If `let _ = dispatcher;` is flagged by clippy in this repo, name the parameter
  `_dispatcher` in Phase 3 and rename it in Phase 4.)
- Abort hooks (first statement of each):
  `gate_for_session_lock` (`src/seat.rs:1788`) and `quiesce_for_session_pause`
  (`:1812`): `crate::input::gesture::abort_owned_swipe(state, dispatcher);`.
  `src/libinput.rs` `Quiesce` arm (before the `cancel_pointer_gesture` added in
  2d) and `Stop` arm (before `state.seat.clear_device_state();`):
  `crate::input::gesture::abort_owned_swipe(state, dispatcher);`.
  (`gate_for_session_lock` / `quiesce_for_session_pause` also run
  `clear_pointer_focus`, whose `cancel_pointer_gesture` does nothing for an owned
  swipe because its target is `None`.)

### Tests (Phase 3)

Config (`src/config.rs` tests, `RuntimeConfig::parse_for_test(input, &Xkb::new())`):

1. `parses_swipe_gesture_bindings` — `[gestures]` with `"swipe:3:left" = { action = "workspace-next" }`,
   `" Swipe : 4 : UP " = { action = "spawn", command = "foo" }` → two
   `GestureBinding`s with `(3, Left, WorkspaceNext)` and `(4, Up, Spawn { command: "foo" })`.
2. `rejects_pinch_and_hold_gesture_bindings` — `"pinch:3:in"` and `"hold:3:left"`
   each fail; the error chain (`format!("{error:#}")`) contains
   `only swipe gestures can be bound`.
3. `rejects_bad_gesture_binding_keys` — `"swipe:2:left"`, `"swipe:6:left"`,
   `"swipe:x:left"` (finger message); `"swipe:3:diagonal"` (direction message);
   `"swipe:3"`, `"swipe:3:left:extra"` (shape message).
4. `rejects_duplicate_gesture_bindings` — `"swipe:3:left"` and `"swipe:3:LEFT"` →
   error containing `duplicate gesture binding`.
5. `example_config_ships_three_finger_workspace_swipes` — load
   `config.toml.example` as in `example_config_keeps_the_daily_bindings` (`:3789`);
   `gesture_bindings` (description, action) equals
   `[("swipe:3:left", WorkspaceNext), ("swipe:3:right", WorkspacePrevious)]`.
6. `gesture_binding_lookups` — `swipe_fingers_bound(3)` true, `(4)` false;
   `binding_for_swipe(3, Right)` is `WorkspacePrevious`, `(3, Up)` is `None`.

Routing (`src/input/gesture.rs` tests; set `state.config.gesture_bindings`
directly to a `vec![GestureBinding { description: "swipe:3:left".into(), fingers: 3, direction: SwipeDirection::Left, action: CompositorAction::Spawn { command: "true".into() } }]`
and check for the queued `crate::process::ProcessManagerAction::Spawn(_)` with
`dispatcher.test_has_queued_action(|a: &ProcessManagerAction| matches!(a, ProcessManagerAction::Spawn(_)))`
):

7. `bound_finger_count_is_owned_and_never_reaches_clients` — focus A; begin(Swipe,
   fingers 3); update(-40, 0); update(-40, 0); end(false) → no gesture event for
   client 7; Spawn queued.
8. `short_or_unbound_direction_runs_nothing` — total dx -50 → no Spawn; separate
   run with total dx +100 (right, unbound) → no Spawn; neither reaches client 7.
9. `vertical_dominant_swipe_uses_the_vertical_binding` — binding `swipe:3:down`;
   update(30, 80) → Spawn queued.
10. `unbound_finger_count_goes_to_clients` — begin(Swipe, fingers 4) → client 7
    gets `PointerGestureBegin`.
11. `cancelled_or_aborted_owned_swipe_runs_nothing` — dx -100 then end(true) →
    no Spawn; new gesture dx -100, `abort_owned_swipe`, end(false) → no Spawn.
12. `session_lock_never_owns_a_swipe` — make `state.session_lock.input_gated()`
    true the way existing seat lock tests do (search `input_gated` in
    `src/seat.rs` tests; if no setter is reachable in < 10 lines, skip this test
    and say so in the report); begin(Swipe, 3) with focus A → client 7 gets `Begin`.

**Done when:** build + tests green, no new warnings. Report the manual step: with
the example config, a 3-finger swipe left/right switches workspace when the
fingers lift, and 3-finger swipes no longer reach Firefox.

**Commit** (stage only this phase's files by name; message exactly):
```
Add [gestures] bindings that run actions on touchpad swipes

A [gestures] entry binds swipe:<fingers>:<direction> (3 to 5 fingers) to a
compositor action. Bound swipes no longer reach clients, and the action runs
when the fingers lift after at least 64 px of travel. config.toml.example
binds 3-finger left and right to the next and previous workspace.
```

---

## Phase 4 — 1:1 workspace tracking

**Goal:** a horizontal swipe bound to workspace-next/previous moves the slide with
the fingers, then commits or snaps back. One commit.

### 4a. `src/visual_animation/workspace.rs`

- `TransitionPhase`: add variant `Tracking` (doc: "Progress follows a touchpad
  swipe. The clocks do not run until `request_goal`.").
- New constructor and methods on `WorkspaceGroupTransition`:
  ```rust
  /// A slide held by a touchpad swipe at progress 0, aimed at `to`.
  pub fn tracking(
      from: WorkspaceId,
      to: WorkspaceId,
      direction: WorkspaceTransitionDirection,
  ) -> Self {
      let mut transition = Self::pending(from, to, direction);
      transition.phase = TransitionPhase::Tracking;
      transition
  }

  pub fn is_tracking(self) -> bool {
      self.phase == TransitionPhase::Tracking
  }

  /// Place both workspaces at `progress`. Only a tracking transition moves;
  /// returns whether the sampled progress changed.
  pub fn set_tracked_progress(&mut self, progress: UnitValue) -> bool {
      if self.phase != TransitionPhase::Tracking {
          return false;
      }
      let changed = self.outgoing != progress || self.incoming != progress;
      self.outgoing = progress;
      self.incoming = progress;
      self.outgoing_track = RetargetableTrack::settled(progress);
      self.incoming_track = RetargetableTrack::settled(progress);
      changed
  }
  ```
- `needs_frames`: `!matches!(self.phase, TransitionPhase::Paused { .. } | TransitionPhase::Tracking)`.
- `pause`: return early also when `self.phase == TransitionPhase::Tracking`.
- `advance_sides`: the first early return becomes
  `if matches!(self.phase, TransitionPhase::Paused { .. } | TransitionPhase::Tracking) { return WorkspaceTransitionAdvance::Unchanged; }`.
  The later `let goal = match self.phase { … }` must handle `Tracking` too: add
  `TransitionPhase::Tracking => self.goal` (unreachable after the early return,
  but keeps the match exhaustive).
- `request_goal` and `resume` are unchanged (`request_goal` leaves `Tracking`
  for `Pending`, which starts the clocks from the current progress via
  `start_side`).
- Update the module doc in `src/visual_animation/mod.rs` ("`VisualAnimationPump::…`
  is the sole phase that mutates that progress") to add: "A workspace transition
  in its tracking phase is the exception: a touchpad swipe sets its progress."

### 4b. `State` helpers (`src/state.rs`, `impl State`, next to `activate_adjacent_workspace`)

At module level near `WorkspaceGroup`:

```rust
/// Where a tracked workspace swipe slides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkspaceSwipeStart {
    pub(crate) group_id: WorkspaceGroupId,
    pub(crate) from: WorkspaceId,
    pub(crate) to: WorkspaceId,
}

/// How a released tracking slide ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceSwipeSettle {
    /// `to` is active; the slide continues to it.
    Committed,
    /// The slide animates back to `from`.
    Returning,
    /// The transition was dropped at once (already at 0, or the session is inactive).
    Dropped,
}
```

In `impl State`:

```rust
/// Install a tracking slide from the active workspace of the active output's
/// group to its neighbor in `direction` (wrapping like `activate_adjacent_workspace`).
/// A running non-tracking slide is snapped to its end first.
pub(crate) fn begin_workspace_swipe(
    &mut self,
    direction: WorkspaceTransitionDirection,
) -> Option<WorkspaceSwipeStart> {
    if self.session_lock.input_gated() {
        return None;
    }
    if self.config.animations.workspace_in().duration().is_zero()
        && self.config.animations.workspace_out().duration().is_zero()
    {
        return None;
    }
    let output_id = self.active_output_id().or_else(|| self.fallback_output_id())?;
    let group_id = self.workspace_group_for_output(output_id)?;
    let group = self.workspace_groups.try_get_mut(group_id)?;
    let from = group.active_workspace?;
    let len = group.workspaces.len();
    if len <= 1 {
        return None;
    }
    if let Some(transition) = group.transition {
        if transition.is_tracking() {
            return None;
        }
        // `active_workspace` already is the running slide's destination.
        group.transition = None;
    }
    let index = group.workspaces.iter().position(|workspace| *workspace == from)?;
    let to = group.workspaces[match direction {
        WorkspaceTransitionDirection::Next => (index + 1) % len,
        WorkspaceTransitionDirection::Previous => (index + len - 1) % len,
    }];
    group.transition = Some(WorkspaceGroupTransition::tracking(from, to, direction));
    Some(WorkspaceSwipeStart { group_id, from, to })
}

/// The group's transition, when it is still the tracking slide `from → to`.
fn tracked_transition_mut(
    &mut self,
    group_id: WorkspaceGroupId,
    from: WorkspaceId,
    to: WorkspaceId,
) -> Option<&mut WorkspaceGroupTransition> {
    self.workspace_groups
        .try_get_mut(group_id)?
        .transition
        .as_mut()
        .filter(|transition| {
            transition.is_tracking()
                && transition.from_workspace() == from
                && transition.to_workspace() == to
        })
}

/// `None`: the slide is no longer ours. `Some(changed)` otherwise.
pub(crate) fn set_workspace_swipe_progress(
    &mut self,
    swipe: WorkspaceSwipeStart,
    progress: UnitValue,
) -> Option<bool> {
    Some(
        self.tracked_transition_mut(swipe.group_id, swipe.from, swipe.to)?
            .set_tracked_progress(progress),
    )
}

/// Release a tracking slide. `commit` activates `to`; otherwise the slide
/// returns to `from`. `None`: the slide was no longer ours and nothing was done.
pub(crate) fn settle_workspace_swipe(
    &mut self,
    swipe: WorkspaceSwipeStart,
    commit: bool,
) -> Option<WorkspaceSwipeSettle> {
    self.tracked_transition_mut(swipe.group_id, swipe.from, swipe.to)?;
    if commit && self.activate_workspace(swipe.to) {
        return Some(WorkspaceSwipeSettle::Committed);
    }
    let session_active = self.session_active;
    let transition = self.tracked_transition_mut(swipe.group_id, swipe.from, swipe.to)?;
    if session_active && !transition.request_goal(UnitValue::ZERO) {
        return Some(WorkspaceSwipeSettle::Returning);
    }
    if let Some(group) = self.workspace_groups.try_get_mut(swipe.group_id) {
        group.transition = None;
    }
    Some(WorkspaceSwipeSettle::Dropped)
}
```
`activate_workspace(to)` reaches `sync_workspace_transition`, which finds the
transition involving both workspaces and calls `request_goal(ONE)`, leaving
`Tracking` and keeping the finger direction; if both sides are already at 1 it
drops the transition. `request_goal(ZERO)` returning `true` means both sides are
already at 0, so the transition is dropped. Import `UnitValue` from
`crate::visual_animation` if `state.rs` does not already.

### 4c. `src/config.rs`

Split `activate_adjacent_workspace` (`:2098`) so the tail is reusable:
```rust
/// What a workspace switch by binding does after `active_workspace` changed.
pub(crate) fn finish_workspace_activation(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    group_id: WorkspaceGroupId,
) {
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher);
    publish_workspace_group(state, dispatcher, group_id);
}
```
and make `activate_adjacent_workspace` call it in place of its last two lines.

### 4d. Tracking in `src/input/gesture.rs`

```rust
/// Travel before a bound horizontal swipe decides whether to track, logical px.
pub(crate) const WORKSPACE_SWIPE_START_DISTANCE: f64 = 16.0;
/// Finger travel (logical px) for a full slide (Hyprland's `workspace_swipe_distance`).
pub(crate) const WORKSPACE_SWIPE_DISTANCE: f64 = 300.0;
/// Progress at or past which a slow release commits.
pub(crate) const WORKSPACE_SWIPE_COMMIT_PROGRESS: f64 = 0.5;
/// Release speed (logical px/ms along the binding direction) that decides by direction alone.
pub(crate) const WORKSPACE_SWIPE_FLING_VELOCITY: f64 = 0.5;
/// A release this long (ms) after the last update has no fling.
pub(crate) const WORKSPACE_SWIPE_FLING_MAX_AGE_MS: u32 = 50;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WorkspaceSwipe {
    pub(crate) start: crate::state::WorkspaceSwipeStart,
    /// `-1.0` for a `left` binding, `+1.0` for `right`: travel = sign * dx.
    pub(crate) sign: f64,
    pub(crate) progress: f64,
    pub(crate) travel: f64,
    pub(crate) last_time: u32,
    /// Logical px/ms along the travel, exponential moving average.
    pub(crate) velocity: f64,
}
```

- `OwnedSwipeMode` gains `Undecided` and `Workspace(WorkspaceSwipe)`. The begin
  path of 3b now starts in `OwnedSwipeMode::Undecided` (not `Trigger`).
- The owned branch of `handle_pointer_gesture_swipe_update` becomes:
  ```rust
  if state
      .seat
      .active_pointer_gesture
      .is_some_and(|active| active.kind == PointerGestureKind::Swipe && active.owned.is_some())
  {
      owned_swipe_update(state, dispatcher, time, dx, dy);
      return;
  }
  ```
- New:
  ```rust
  fn owned_swipe(state: &mut State) -> Option<&mut OwnedSwipe> {
      state.seat.active_pointer_gesture.as_mut()?.owned.as_mut()
  }

  fn owned_swipe_update(state: &mut State, dispatcher: &mut Dispatcher, time: u32, dx: f64, dy: f64) {
      let Some(owned) = owned_swipe(state) else { return };
      owned.dx += dx;
      owned.dy += dy;
      let owned = *owned;
      match owned.mode {
          OwnedSwipeMode::Undecided => {
              if owned.dx.abs().max(owned.dy.abs()) < WORKSPACE_SWIPE_START_DISTANCE {
                  return;
              }
              let mode = start_workspace_swipe(state, owned, time);
              if let Some(current) = owned_swipe(state) {
                  current.mode = mode;
              }
              if let OwnedSwipeMode::Workspace(swipe) = mode {
                  let outputs = state.workspace_group_output_ids(swipe.start.group_id);
                  crate::wayland_objects::ext_workspace_manager_v1::publish_workspace_state_changed(
                      state, dispatcher, outputs,
                  );
                  track_workspace_swipe(state, dispatcher, time);
              }
          }
          OwnedSwipeMode::Workspace(_) => track_workspace_swipe(state, dispatcher, time),
          OwnedSwipeMode::Trigger | OwnedSwipeMode::Aborted => {}
      }
  }

  /// Decide, at the start distance, whether this swipe tracks a workspace slide.
  fn start_workspace_swipe(state: &mut State, owned: OwnedSwipe, time: u32) -> OwnedSwipeMode {
      use crate::{config::{CompositorAction, SwipeDirection}, visual_animation::WorkspaceTransitionDirection};
      if owned.dx.abs() < owned.dy.abs() {
          return OwnedSwipeMode::Trigger;
      }
      let (direction, sign) = if owned.dx < 0.0 {
          (SwipeDirection::Left, -1.0)
      } else {
          (SwipeDirection::Right, 1.0)
      };
      let transition_direction = match state.config.binding_for_swipe(owned.fingers, direction) {
          Some(CompositorAction::WorkspaceNext) => WorkspaceTransitionDirection::Next,
          Some(CompositorAction::WorkspacePrevious) => WorkspaceTransitionDirection::Previous,
          _ => return OwnedSwipeMode::Trigger,
      };
      let Some(start) = state.begin_workspace_swipe(transition_direction) else {
          return OwnedSwipeMode::Trigger;
      };
      OwnedSwipeMode::Workspace(WorkspaceSwipe {
          start,
          sign,
          progress: 0.0,
          travel: 0.0,
          last_time: time,
          velocity: 0.0,
      })
  }

  /// Apply the accumulated travel to the tracked slide.
  fn track_workspace_swipe(state: &mut State, dispatcher: &mut Dispatcher, time: u32) {
      let Some(owned) = owned_swipe(state).copied() else { return };
      let OwnedSwipeMode::Workspace(mut swipe) = owned.mode else { return };
      let travel = swipe.sign * owned.dx;
      let dt = time.wrapping_sub(swipe.last_time);
      if dt > 0 && dt < u32::MAX / 2 {
          let instant = (travel - swipe.travel) / f64::from(dt);
          swipe.velocity = 0.5 * swipe.velocity + 0.5 * instant;
          swipe.last_time = time;
      }
      swipe.travel = travel;
      swipe.progress = (travel / WORKSPACE_SWIPE_DISTANCE).clamp(0.0, 1.0);
      let progress = crate::visual_animation::UnitValue::saturating_from_f64(swipe.progress);
      let mode = match state.set_workspace_swipe_progress(swipe.start, progress) {
          None => OwnedSwipeMode::Aborted,
          Some(changed) => {
              if changed {
                  let outputs = state.workspace_group_output_ids(swipe.start.group_id);
                  crate::drm::request_outputs(state, outputs, dispatcher);
              }
              OwnedSwipeMode::Workspace(swipe)
          }
      };
      if let Some(current) = owned_swipe(state) {
          current.mode = mode;
      }
  }

  /// Fingers lifted on a tracked slide.
  fn release_workspace_swipe(
      state: &mut State,
      dispatcher: &mut Dispatcher,
      swipe: WorkspaceSwipe,
      time: u32,
      cancelled: bool,
  ) {
      let velocity = if time.wrapping_sub(swipe.last_time) > WORKSPACE_SWIPE_FLING_MAX_AGE_MS {
          0.0
      } else {
          swipe.velocity
      };
      let commit = !cancelled
          && if velocity.abs() >= WORKSPACE_SWIPE_FLING_VELOCITY {
              velocity > 0.0
          } else {
              swipe.progress >= WORKSPACE_SWIPE_COMMIT_PROGRESS
          };
      settle_tracked_swipe(state, dispatcher, swipe, commit);
  }

  fn settle_tracked_swipe(state: &mut State, dispatcher: &mut Dispatcher, swipe: WorkspaceSwipe, commit: bool) {
      use crate::state::WorkspaceSwipeSettle;
      let group_id = swipe.start.group_id;
      match state.settle_workspace_swipe(swipe.start, commit) {
          None => {}
          Some(WorkspaceSwipeSettle::Committed) => {
              log::info!("workspace swipe committed on group {group_id:?}");
              crate::config::finish_workspace_activation(state, dispatcher, group_id);
          }
          Some(WorkspaceSwipeSettle::Returning) => {
              let outputs = state.workspace_group_output_ids(group_id);
              crate::drm::request_outputs(state, outputs, dispatcher);
              crate::drm::kick_visual_animation_pump(dispatcher);
          }
          Some(WorkspaceSwipeSettle::Dropped) => {
              let outputs = state.workspace_group_output_ids(group_id);
              crate::wayland_objects::ext_workspace_manager_v1::publish_workspace_state_changed(
                  state,
                  dispatcher,
                  outputs.iter().copied(),
              );
              crate::drm::request_outputs(state, outputs, dispatcher);
          }
      }
  }
  ```
- `handle_pointer_gesture_end`, owned branch, becomes:
  ```rust
  if let Some(owned) = active.owned {
      state.seat.active_pointer_gesture = None;
      match owned.mode {
          OwnedSwipeMode::Workspace(swipe) => {
              release_workspace_swipe(state, dispatcher, swipe, time, cancelled)
          }
          OwnedSwipeMode::Trigger | OwnedSwipeMode::Undecided if !cancelled => {
              run_swipe_binding(state, dispatcher, owned)
          }
          _ => {}
      }
      return;
  }
  ```
  (`Undecided` at end means travel < 16 px, so `run_swipe_binding` finds no
  direction; it is listed for clarity.)
- `config.toml.example`: in the `[gestures]` comment, replace
  `# A binding runs when the fingers lift.` with the two lines
  `# Horizontal swipes bound to workspace-next / workspace-previous follow the`
  `# fingers; every other binding runs when the fingers lift.`
- `abort_owned_swipe` becomes:
  ```rust
  pub(crate) fn abort_owned_swipe(state: &mut State, dispatcher: &mut Dispatcher) {
      let Some(owned) = owned_swipe(state) else { return };
      let mode = std::mem::replace(&mut owned.mode, OwnedSwipeMode::Aborted);
      if let OwnedSwipeMode::Workspace(swipe) = mode {
          settle_tracked_swipe(state, dispatcher, swipe, false);
      }
  }
  ```

### Tests (Phase 4)

`src/visual_animation/workspace.rs` tests:

1. `tracking_holds_progress_until_a_goal_is_requested` — `tracking(from, to, Next)`;
   `!needs_frames()`; `set_tracked_progress(half)` returns `true`, `progress() == half`,
   `motion_for(to, 200).translation_x == 100`; `advance(now + 10s, 200ms) == Unchanged`;
   `pause()` keeps `is_tracking()`; `resume()` keeps `is_tracking()`.
2. `release_from_tracking_continues_from_the_finger_position` — tracking at 0.5;
   `request_goal(ONE)` is `false`; `advance(now, 200ms) == Started` with progress
   still 0.5; `advance(now + 100ms, 200ms) == Finished` (remaining half of 200 ms
   linear); progress `ONE`.
3. `set_tracked_progress_ignores_a_running_transition` — `pending(…)`;
   `set_tracked_progress(half)` returns `false`, progress unchanged.

`src/input/gesture.rs` tests (state: `state_for_tests()`,
`state.config.animations.set_workspace_duration_msec(250)`,
`let output = state.insert_output(crate::test_support::test_output_drm0_wh(200, 100));`
(the output gets a group with four workspaces); bindings
`swipe:3:left → WorkspaceNext`, `swipe:3:right → WorkspacePrevious` set directly
on `state.config.gesture_bindings`; read the group with
`state.workspace_groups.try_get(state.workspace_group_for_output(output).unwrap()).unwrap()`;
`workspaces` is that group's `workspaces`; "update(t, dx)" means
`handle_pointer_gesture_swipe_update(&mut state, &mut dispatcher, t, dx, 0.0)`;
progress values compare with `UnitValue::saturating_from_f64(x)`):

4. `small_travel_does_not_start_tracking` — begin(3); update(0, -10) → mode
   `Undecided`, `group.transition.is_none()`.
5. `left_swipe_tracks_the_next_workspace` — begin; update(0, -30) → transition
   `is_tracking()`, `to == workspaces[1]`, direction `Next`;
   `crate::scene::visibility::output_workspace_ids(&state, output, crate::scene::WorkspaceParticipationPolicy::Steady)`
   contains both `workspaces[0]` and `workspaces[1]`; update(10, -120) →
   `progress() == saturating_from_f64(0.5)` (150 / 300), active workspace still
   `workspaces[0]`; a frame was requested for `output` (`output_frame_requested`
   pattern, `src/config.rs:4290`).
6. `slow_release_past_half_commits` — update(t, -30) for t = 0, 10, 20, 30, 40, 50
   (total -180, progress 0.6), end at t = 110 (60 ms after the last update, so
   velocity counts as 0) → active workspace is `workspaces[1]`, transition goal
   is `ONE` and not tracking.
7. `slow_release_before_half_cancels` — update(0, -30), update(10, -60) (progress
   0.3), end at t = 70 → active stays `workspaces[0]`; transition (if still
   present) has goal `ZERO` and is not tracking.
8. `fling_commits_below_half` — update(0, -30), update(10, -45), update(20, -45)
   (progress 0.4, velocity 3.375 px/ms toward next), end at t = 25 → committed
   (active `workspaces[1]`).
9. `fling_back_cancels_above_half` — update(0, -30), update(100, -180),
   update(105, +15), update(110, +15) (progress 0.6; velocity 0.9 → -1.05 →
   -2.025 px/ms), end at t = 112 → cancelled: active stays `workspaces[0]`,
   transition goal `ZERO`.
10. `reversing_past_zero_clamps_to_the_original_workspace` — update(0, -60),
    update(10, +150) → progress `ZERO`, still tracking `workspaces[0] → workspaces[1]`.
11. `right_swipe_on_the_first_workspace_wraps_to_the_last` — begin; update(0, +30) →
    `to == *workspaces.last().unwrap()`, direction `Previous`.
12. `keybinding_mid_swipe_aborts_tracking` — start tracking (update(0, -30));
    `crate::config::execute_action(&mut state, &mut dispatcher, CompositorAction::WorkspaceIndex { index: 3 })`;
    update(10, -30) → owned mode `Aborted`; end → active is `workspaces[2]`, no
    further change.
13. `session_lock_mid_swipe_returns_the_slide` — update(0, -30), update(10, -90)
    (progress 0.4); `crate::seat::gate_for_session_lock(&mut state, &mut dispatcher)`
    → mode `Aborted`, transition goal `ZERO`, active still `workspaces[0]`.
14. `vertical_or_other_action_falls_back_to_trigger` — binding
    `swipe:3:left → Spawn`; update(0, -30) → mode `Trigger`, no transition;
    update(10, -120); end → Spawn queued.
15. `swipe_during_a_running_slide_snaps_and_tracks` —
    `execute_action(WorkspaceNext)` (active `workspaces[1]`, a running non-tracking
    slide); begin; update(0, -30) → the transition `is_tracking()` with
    `from == workspaces[1]`, `to == workspaces[2]`.
16. `disabled_workspace_animation_falls_back_to_trigger` —
    `set_workspace_duration_msec(0)`; update(0, -30) → mode `Trigger`;
    update(10, -120); end → active `workspaces[1]` (trigger mode ran
    `workspace-next`).
17. `new_begin_mid_swipe_returns_the_slide` — update(0, -30), update(10, -120);
    `handle_pointer_gesture_begin(…, PointerGestureKind::Pinch, 20, 2)` → the
    transition is not tracking, goal `ZERO`; active still `workspaces[0]`.
18. `vt_switch_mid_swipe_drops_the_slide` — start tracking; `state.session_active = false`;
    `crate::seat::quiesce_for_session_pause(&mut state, &mut dispatcher)` →
    `group.transition.is_none()`, active still `workspaces[0]`.

**Done when:** build + tests green, no new warnings. Report the manual steps:
3-finger swipe left drags the next workspace in under the fingers; releasing past
half (or flicking) completes, releasing early snaps back; reversing mid-swipe
brings the original back; swiping right on workspace 1 slides in workspace 4;
a second swipe started while the first is still settling continues from the new
workspace; pressing Super+3 mid-swipe jumps to workspace 3 and the rest of the
swipe does nothing; locking the screen mid-swipe returns the slide.

**Commit** (stage only this phase's files by name; message exactly):
```
Make workspace swipes follow the fingers

A swipe bound to workspace-next or workspace-previous now drags the
workspace slide 1:1, 300 px for a full switch. Releasing past half way or
flicking completes the switch, otherwise the slide snaps back. A keyboard
workspace switch, a screen lock or a VT switch mid-swipe ends the tracking.
```

---

## Not in scope

Pinch/hold bindings, bindings with modifiers, vertical tracking, per-device
gesture settings, rubber-band edges.
