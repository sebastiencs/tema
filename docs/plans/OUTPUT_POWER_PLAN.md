# wlr-output-power-management-unstable-v1 — implementation plan

## Goal

Let clients (wlopm, swayidle + wlopm, kanshi-adjacent scripts), the user's key
bindings and `temactl` turn outputs **off** (DPMS-like: CRTC `ACTIVE=0`, mode,
layout, workspaces and `wl_output` kept) and back **on**. Any user input turns
every off output back on.

Protocol: `zwlr_output_power_manager_v1` (version 1) and `zwlr_output_power_v1`
(version 1). Spec:
`/usr/share/wlr-protocols/unstable/wlr-output-power-management-unstable-v1.xml`
(inside the toolbox: `/run/host/usr/share/wlr-protocols/unstable/…`).

Prerequisites: `PROTOCOLS_ROUND2_PLAN.md` Phase 0 is done (generated types exist,
both interfaces are `fake_obj!` stubs), and `VIRTUAL_POINTER_PLAN.md` is done
(it moves `record_real_input` from `src/libinput.rs` to `src/seat.rs` as
`pub(crate) fn record_real_input` and calls it from the virtual pointer).

Six phases (1a, 1b, 2, 3, 4, 5), in order, one commit each, tree green after each (`cargo build` with
no new warnings, `cargo test`). Every design choice is made below. If the code
does not match what this plan describes, **stop and report** instead of
improvising. Line numbers are hints taken at `69d73c8` (before Phase 0 and the
earlier plans of this round); search for the named symbol.

Reference behavior (not code):
- Hyprland `src/protocols/OutputPower.cpp` (non-exclusive: every control of a
  monitor gets `mode` on each change; `failed` on monitor destroy; no
  `invalid_mode` check), `src/output/Monitor.cpp` `CMonitor::setDPMS` /
  `commitDPMSState` (output `setEnabled(false)` commit, full damage on), 
  `src/config/shared/actions/ConfigActions.cpp` `Actions::dpms`,
  `src/managers/input/InputManager.cpp:1137-1180` (`key_press_enables_dpms`:
  any key event of any keyboard, virtual ones included, wakes, **after** the key
  is delivered), `src/pointer/PointerManager.cpp:1070-1160`
  (`mouse_move_enables_dpms`: motion, absolute motion, swipe/pinch begin),
  `src/managers/SessionLockManager.cpp:103,169` (a monitor with DPMS off does not
  hold back `locked`; with no active monitor `locked` is sent at once).
- wlroots `types/wlr_output_power_management_v1.c` (`invalid_mode` protocol
  error; **exclusive**: a second control on the same output gets `failed`;
  `failed` on output destroy). sway `sway/desktop/output.c:706-727`
  (`set_mode` → output config `power`), `sway/server.c:112` (privileged global).
- jay: no output-power implementation (`~/github/jay/src` has no
  `output_power`); nothing to compare.

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Ids: `ZwlrOutputPowerManagerV1Id`, `ZwlrOutputPowerV1Id`.
- `zwlr_output_power_manager_v1::Request::{GetOutputPower { id: ZwlrOutputPowerV1Id, output: WlOutputId }, Destroy}`.
  Wire opcodes: `get_output_power` = 0 (args in order `id`, `output`), `destroy` = 1.
- `zwlr_output_power_v1::Request::{SetMode { mode: u32 }, Destroy}` (opcodes 0, 1).
- `zwlr_output_power_v1::Event::{Mode { mode: u32 }, Failed}` (opcodes 0, 1).
- `zwlr_output_power_v1::Mode::{Off = 0, On = 1}`,
  `zwlr_output_power_v1::Error::InvalidMode` (= 1).
- `Constants` is implemented for
  `crate::wayland_objects::zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1`
  (`"zwlr_output_power_manager_v1"`, 1) and
  `crate::wayland_objects::zwlr_output_power_v1::ZwlrOutputPowerV1`
  (`"zwlr_output_power_v1"`, 1).

Derived from the XML and from how the generator names `zwlr_gamma_control_v1`
(`Event::Failed` unit variant, `Error::InvalidGamma = 1`, enum-typed args as
`u32`). If one differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**State model: "powered" is separate from "enabled"**
- `state::Output` gets `pub powered: bool` (initially `true`). `enabled` keeps
  its meaning (part of the compositor space, `wl_output` advertised). An off
  output stays `enabled`: it keeps its mode, position, workspaces, windows,
  `wl_output`/`xdg_output`, and stays a pointer and layout target.
- `powered` is the **wanted** state. The DRM side keeps what KMS really has in
  a new `DrmOutput::crtc_powered: bool`. `DrmAction::SyncPower` makes KMS match
  `powered`. Only `crate::output_power::set_output_power` writes `powered`.
- Power control ignores outputs with `enabled == false` (`set_output_power`
  returns `false`, `get_output_power` sends `failed`). A later
  wlr-output-management plan (enable/disable) builds on this: disabling an
  output must send `failed` to its power controls (same path as removal:
  `Client::fail_output_power_for_output`), and enabling it again must leave
  `powered = true`.
- Hotplug: a new output starts on (`Output::new`), whatever the other outputs
  are. A removed output takes its state with it; its controls get `failed`.
  Note: tema has no live connector hotplug today (`handle_drm_change_for_devnum`
  only refreshes cached output state); a real unplug is detected at VT resume,
  where the restore fails and the output is removed. A new DRM device brings
  new outputs, which start on.

**How "off" is done (src/drm.rs)**
- What `SyncPower` does is decided by the pure function
  `output_power::power_step(session_active, want_on, crtc_powered, waiting)`
  returning `PowerStep::{Nothing, ResumeClock, WaitForFlip, TurnOff, TurnOn}`
  (table in Phase 1a). `ResumeClock` (wanted on and KMS already on) dispatches
  the idempotent `OutputSchedulerAction::Restored`; it repairs an off-then-on
  that never reached KMS because a flip was in flight.
- Off (`TurnOff`): dispatch `OutputSchedulerAction::Disarm`, then one blocking
  atomic commit with only CRTC `ACTIVE=0` and `ALLOW_MODESET` (no `NONBLOCK`,
  no page-flip event: the kernel rejects an event on an inactive CRTC). Mode
  blob, planes and connector routing stay.
- A flip in flight (`WaitForFlip`) changes nothing: the scheduler is **not**
  disarmed, so its flip watchdog stays armed. `handle_flip_complete` and
  `handle_flip_watchdog` both dispatch `SyncPower` again when `powered` and
  `crtc_powered` differ. Meanwhile `render_frame` refuses to start a frame for
  an unpowered output. If the flip never completes, the existing watchdog
  path runs exactly as for any lost flip, and power-off is retried when it
  finishes; if the pipeline is still waiting after that, the output stays lit
  (frozen) until the next power change or input. Accepted: a lost flip is
  already a driver bug that the watchdog handles.
- On: the VT-restore path is reused. `Drm::restore_output` is split; the new
  `Drm::arm_crtc_restore` creates the mode blob from the retained mode, checks
  a full `ACTIVE=1` + `MODE_ID` + connector + primary plane modeset with
  `TEST_ONLY`, stores it in `pending_modeset` for the next rendered frame,
  resets the pipeline (full redraw, pending damage = whole output). Then the
  scheduler gets the existing `OutputSchedulerAction::Restored` and paints one
  fresh frame (`RequestFrameReason::ModeChange`). It does not re-probe the
  connector (that part stays in `restore_output`). `crtc_powered` becomes
  `true` when the restore is armed, while KMS stays `ACTIVE=0` until the first
  frame commits; a power-off in that window runs one redundant, harmless
  `ACTIVE=0` commit.
- `render_frame` refuses to render (as it does while the session is paused)
  when the output is not powered or its CRTC is off.
- `OutputScheduler::maybe_resume_after_restore` also requires
  `state.output_powered(output_id)`, so the session-resume `Restored` never
  restarts an off output's clock. No new scheduler action.
- Failure: off commit fails → log `warn`, set the output back on and dispatch
  `Restored`. Power-on `TEST_ONLY` fails → log `warn`, set
  `State::output_power_retry_after = Some(now + 1 s)`, set the output back off.
  The next input after that instant retries. This is kept as a TEST_ONLY
  failure path even though tema has no live connector hotplug today
  (`handle_drm_change_for_devnum` only refreshes cached output state; a real
  unplug is noticed at VT resume, where the restore fails and the output is
  removed): a TEST_ONLY can still fail on a driver or link error.

**Clients of an off output (reuse the session-pause behavior)**
- Frame callbacks of surfaces only on that output wait in `on_screen` until the
  first frame after power-on (same as a VT switch or a hidden workspace).
- A flip in flight at power-off completes normally (presentation feedback
  `presented`). Feedback committed while off waits like frame callbacks.
- fifo barriers: `commit_gate::fallback_deadline` returns `now + 1 s`
  (`FIFO_FALLBACK_UNPOWERED`) when the surface's output is powered off. DEFAULT:
  1 s, not the 25 ms session-pause value — a fifo client must not spin at 40 fps
  on a dark screen, and 1 s still never stalls forever.
- commit-timing: the disarmed clock is `Passive`, so targets are used as is
  (existing rule). Nothing to add.
- Captures (screencopy, ext-image-copy) of an off output stay pending until it
  is on again, exactly like during a VT switch. A remote-desktop user's virtual
  input wakes it.

**Wake on input**
- `crate::output_power::wake_on_input(state, dispatcher)` turns every enabled
  off output on. It is the single wake function. **Only presses, motion,
  scroll, gestures, touch-down and tablet/pad events wake; key and button
  releases never do**, so the release of the key that ran `power-off-outputs`
  does not undo it.
- It is **not** called from `seat::record_real_input` (that function also runs
  for releases and stays idle-only). Instead an explicit
  `crate::output_power::wake_on_input(state, dispatcher);` line is added at
  these exact sites (Phase 3):
  - `src/libinput.rs`: `PointerEvent::Motion`, `PointerEvent::MotionAbsolute`,
    `PointerEvent::ScrollWheel`, `ScrollFinger`, `ScrollContinuous`,
    `input::Event::Gesture` (any) — right after their `record_real_input`;
    `PointerEvent::Button` and `KeyboardEvent::Key` — after the state is
    computed, only when it is `1` (pressed); new arm for
    `Touch(TouchEvent::Down)`, `Tablet(_)`, `TabletPad(_)` (tema does not route
    them yet; they still mean the user is back).
  - `src/wayland_objects/zwlr_virtual_pointer_v1.rs` (from
    `VIRTUAL_POINTER_PLAN.md`): `Motion`, `MotionAbsolute`, `Frame` arms right
    after their `seat::record_real_input`; `Button` arm after its
    `seat::record_real_input`, only `if pressed`.
  - `src/wayland_objects/zwp_virtual_keyboard_v1.rs` `Key` with state pressed.
    DEFAULT: virtual keyboard presses wake (Hyprland does the same; wayvnc and
    on-screen keyboards are a user at the screen). The virtual keyboard is
    still not idle activity.
- **The waking event is delivered** to clients as usual (Hyprland too). Reason:
  the first key typed at a lock screen should reach it; swallowing would need
  press/release pairing.
- No guard after a power off: with releases excluded, nothing the user does by
  accident right after pressing the binding wakes the screens except moving
  the pointer, which is a real wake. The only throttle is
  `State::output_power_retry_after` (1 s after a failed power-on `TEST_ONLY`),
  so a broken output is not re-tested on every pointer motion event.
- While the session is paused libinput events are drained before routing
  (existing gate), so nothing wakes.

**VT switching**
- Switching away: the `Ctrl+Alt+Fn` press is input, so outputs wake and then
  the normal pause runs. Nothing special.
- `SyncPower` does nothing while `!state.session_active` (no DRM master). A
  client may still change `powered` while paused; clients get `mode` events.
- Coming back: `resume_drm_backend` already re-arms `ACTIVE=1` for every
  output; for each restored output it now calls
  `set_output_power(state, dispatcher, output_id, true)`. DEFAULT: every output
  is on after a VT switch back (switching VT is user input; the other VT left
  the CRTC in an unknown state anyway).

**Session lock**
- An off output cannot present, so it must not hold back `locked`. While the
  lock is `Locking`, an output that is (or becomes) powered off leaves the
  acceptance barrier (`required = false`) but stays covered, so its first frame
  after power-on is the lock scene (the pipeline is forced to a full redraw and
  the old framebuffer is replaced in the same `ACTIVE=1` commit).
- If every required output got released this way, the barrier is satisfied and
  `locked` is sent at once (Hyprland does the same). The existing rule "an empty
  barrier never confirms" stays for the hotplug-only case: `SessionLock` gets a
  `released_unpowered` flag that is the only way an all-not-required barrier
  confirms.
- Bindings stay gated while locked (existing `input_gated` check), so
  `power-off-outputs` does nothing at the lock screen. `wlopm`/`temactl` work.

**Protocol**
- Global advertised always (`Globals::initialize`): every tema output is a DRM
  output whose CRTC has `ACTIVE` (`refresh_retained_output` requires it).
- Non-exclusive (Hyprland, not wlroots): any number of controls per output, in
  any number of clients; each gets `mode` on every change, whoever caused it
  (client, binding, IPC, input wake, VT resume, failure revert).
- `get_output_power`: `wl_output` resolved with `resolve_or_disconnect`. If its
  output is gone (`WlOutput::output_id() == None`) or not enabled, the control
  is created inert and gets `failed` at once. Otherwise it gets `mode` with the
  current `powered`.
- `set_mode`: a value other than 0/1 is `invalid_mode` (wlroots). On an inert
  control it is ignored. If the mode is already the current one, `mode` is sent
  to this control alone (DEFAULT: a client waiting for confirmation never
  waits forever; Hyprland sends nothing).
- Output removed → every control of it gets `failed` and becomes inert.
- Destroying the manager leaves the controls working. No animation (Hyprland's
  fade to black is not copied).

**Security context**: `zwlr_output_power_manager_v1` is **hidden** from
sandboxed clients (not added to `SANDBOX_ALLOWED_INTERFACES`). Hyprland keeps
it off its allow-list (`ProtocolManager.cpp:351-400`), sway lists it as
privileged (`sway/server.c:112`). A sandboxed app must not blank the screens.

**Compositor actions and IPC**
- Bindings: `{ action = "power-off-outputs" }` and
  `{ action = "power-on-outputs" }` (Rust `CompositorAction::PowerOffOutputs`,
  `CompositorAction::PowerOnOutputs`), every enabled output. Named like the
  existing kebab-case verbs (`toggle-floating`, `workspace-next`).
  `config.toml.example` gets a commented example; no default binding.
- IPC request `{"request":"set_output_power","output":"DP-1","on":false}`
  (`output` absent or `null` = every enabled output); reply `{"ok":"done"}` or
  `{"error":"no output named `DP-9`"}`. `temactl output-power on|off [NAME]`.
  IPC `Output` gets `powered` (default `true` when absent, for old compositors);
  power changes mark the IPC snapshot dirty, so `outputs` subscribers see them.

---

## What already exists (reuse, do not rebuild)

- Per-output object with `failed`: `src/wayland_objects/zwlr_gamma_control_manager_v1.rs`
  (`create_gamma_control` `:47-80`) and `zwlr_gamma_control_v1.rs`; removal path
  `Client::handle_output_removed` / `invalidate_gamma_control_for_output`
  (`src/clients.rs:3212-3285`).
- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  (Fixture, `request`, `dispatch`, `closed`).
- Wire-event decoding in tests: `sent_events` / `error_codes` in
  `src/wayland_objects/xdg_toplevel_icon_manager_v1.rs:331-365`.
- Broadcast to every client: `ClientManagerAction::GammaControlFailed` →
  `ClientAction::GammaControlFailed` (`src/clients.rs:262,735-740,970,3784`).
  `Client::iter_resolved_of::<Id>(state)` (`:1428`).
- DRM: `Drm::restore_output` (`:2807`), `refresh_retained_output`,
  `restore_modeset_request`, `settle_pipeline_reset` (`:7340`),
  `resume_drm_backend` (`:7276`), `DrmOutputModel` + `DrmAction` (`:5712-5732`),
  `render_frame` (`:6454`, early `session_active` check), `handle_flip_complete`
  (`:7103`), `OutputPipeline::is_waiting_for_flip` (`drm/output_pipeline.rs`).
- Scheduler: `OutputSchedulerAction::{Disarm, Restored}`,
  `maybe_resume_after_restore` (`src/scheduler/output_scheduler.rs:310`), tests
  `resume_waits_for_restore_then_requests_one_mode_change`, helper `render_frames`.
- fifo fallback: `commit_gate::fallback_deadline` (`src/commit_gate.rs:191`),
  tests use `test_out` and `snapshot` helpers (`:520`).
- Session lock: `SessionLock` (`src/session_lock.rs`), `barrier_satisfied`
  (`:352`), `confirm_if_presented`, `accept_lock` / `confirm_lock` /
  `on_protected_frame_presented` (`src/wayland_objects/ext_session_lock_v1.rs`),
  `Lock` handler (`ext_session_lock_manager_v1.rs:37`), tests there (`lock`,
  `insert_manager`, `LOCK_ID`, `test_output_drm1`).
- Bindings: `CompositorAction` (`src/config.rs:491`), `execute_action`
  (`:1703`), `compositor_action_from_file` (`:1795`), `unit_action`, test
  `toggle_shortcuts_inhibit_parses` (`:4135`).
- Virtual keyboard key handler: `src/wayland_objects/zwp_virtual_keyboard_v1.rs:129-171`,
  test fixture `new_fixture`, `call`, `send_keymap`, `KEYMAP`.
- IPC: `src/ipc/proto.rs` (`Request`, `Response`, `Output`), `connection.rs`
  (`answer` `:186`, `handle_line` `:270`, `request_error`), `server.rs`
  (`IpcServerAction` `:71`), `snapshot.rs:153`, `src/bin/temactl.rs`.
- `crate::ipc::mark_dirty(state, dispatcher)`.

---

## Phase 1a — Power state, scheduler and fifo, the power decision table

**Goal:** `Output::powered`, the scheduler and fifo rules for an off output, and
the pure `power_step` table with tests. Nothing changes `powered` yet, so
behavior does not change.

`src/main.rs` starts with `#![allow(dead_code)]`, which also covers "field is
never read" and unused functions, so items that only get callers in later
phases build without warnings.

1. **`src/state.rs`**
   - In `pub struct Output`, after `pub enabled: bool,` add:
     ```rust
     /// Wanted DPMS state. `false` keeps the output in the layout with its CRTC off.
     /// Written only by `output_power::set_output_power`. Independent of `enabled`.
     pub powered: bool,
     ```
   - In `Output::new`, after `enabled: false,` add `powered: true,`.
   - The test module of `src/state.rs` builds `Output { … }` literals by hand
     (eight of them, near `:6411`, `:6438`, `:6475`, `:6502`, `:6539`, `:6566`,
     `:6617`, `:6644`). In each, add `powered: true,` right after the
     `enabled: …,` line. `grep -rn "gamma_control_object_id: None" src` lists
     every `Output` literal in the tree: `src/state.rs` (`Output::new` + the eight
     test literals) and `src/test_support.rs`; all of them must get the field.
   - After `pub fn output_supports_gamma_control(…)` add:
     ```rust
     /// `false` for an unknown output and after a DPMS-style power off.
     pub fn output_powered(&self, output_id: OutputId) -> bool {
         self.outputs
             .try_get(output_id)
             .is_some_and(|output| output.powered)
     }
     ```
2. **`src/test_support.rs`** `test_output`: after `enabled: true,` add `powered: true,`.
3. **New `src/output_power.rs`** (Phase 1b adds the rest):
   ```rust
   //! Output power (DPMS). `Output::powered` is the wanted state; the output's
   //! DRM model applies it with `DrmAction::SyncPower`. See ARCHITECTURE.md 5.5.

   /// What `DrmAction::SyncPower` does for one output.
   #[derive(Clone, Copy, Debug, PartialEq, Eq)]
   pub(crate) enum PowerStep {
       /// Paused session, or wanted off and already off.
       Nothing,
       /// Wanted on and the CRTC is on: (re)start the frame clock with the
       /// idempotent `OutputSchedulerAction::Restored`.
       ResumeClock,
       /// A page flip is in flight; `handle_flip_complete` or
       /// `handle_flip_watchdog` dispatches `SyncPower` again.
       WaitForFlip,
       /// Disarm the scheduler and commit `ACTIVE=0`.
       TurnOff,
       /// Arm the CRTC restore and send `Restored`.
       TurnOn,
   }

   pub(crate) fn power_step(
       session_active: bool,
       want_on: bool,
       crtc_powered: bool,
       waiting: bool,
   ) -> PowerStep {
       if !session_active {
           return PowerStep::Nothing;
       }
       if want_on == crtc_powered {
           return if want_on { PowerStep::ResumeClock } else { PowerStep::Nothing };
       }
       if waiting {
           return PowerStep::WaitForFlip;
       }
       if want_on {
           PowerStep::TurnOn
       } else {
           PowerStep::TurnOff
       }
   }
   ```
   Tests (module `tests`, `use super::*;`):
   - `power_step_does_nothing_while_paused`: every one of the 8
     `(want_on, crtc_powered, waiting)` combinations with `session_active = false`
     gives `Nothing`.
   - `power_step_table`: with `session_active = true`:
     `(true, true, false)` and `(true, true, true)` → `ResumeClock`;
     `(false, false, _)` → `Nothing`; `(false, true, true)` → `WaitForFlip`;
     `(true, false, true)` → `WaitForFlip`; `(false, true, false)` → `TurnOff`;
     `(true, false, false)` → `TurnOn`.
   - `off_then_on_during_a_flip_resumes_the_clock` (the regression the table
     exists for): off requested while waiting → `power_step(true, false, true, true) == WaitForFlip`;
     on requested before the flip completes, KMS never went off →
     `power_step(true, true, true, true) == ResumeClock`.
4. **`src/main.rs`**: add `mod output_power;` right before `mod output_scale;`.
5. **`src/scheduler/output_scheduler.rs`** `maybe_resume_after_restore`: add
   `|| !state.output_powered(self.output_id)` as the last condition of the
   early-return `if`.
   Test `a_restore_leaves_a_powered_off_output_disarmed` (copy the setup of
   `resume_waits_for_restore_then_requests_one_mode_change`): `Disarm`; set
   `state.outputs.get_mut(output_id).powered = false`; `Restored` →
   `!scheduler.session_active` and `render_frames(&dispatcher) == 0`; set
   `powered = true`; `Restored` → `scheduler.session_active` and
   `render_frames(&dispatcher) == 1`; a third `Restored` keeps
   `render_frames(&dispatcher) == 1` (idempotent, `ResumeClock` relies on it).
6. **`src/commit_gate.rs`**: after `FIFO_FALLBACK_LONG_MIN` add
   ```rust
   /// A powered-off output never latches. One second keeps fifo clients from spinning.
   pub(crate) const FIFO_FALLBACK_UNPOWERED: Duration = Duration::from_secs(1);
   ```
   and make the first statement of `fallback_deadline`:
   ```rust
   if output.is_some_and(|output| {
       state
           .outputs
           .try_get(output)
           .is_some_and(|output| !output.powered)
   }) {
       return now + FIFO_FALLBACK_UNPOWERED;
   }
   ```
   Test `fallback_is_one_second_on_a_powered_off_output`: `test_out(&mut state, 1, 60_000)`,
   insert a `Fixed` snapshot as in `fallback_on_a_24hz_output_is_four_refreshes`,
   set `powered = false`, assert `fallback_deadline(&state, Some(out), now) == now + FIFO_FALLBACK_UNPOWERED`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Add an output power state and its scheduling rules

Output::powered is the wanted DPMS state, separate from enabled. A powered
off output does not resume its frame clock and its fifo barriers fall back
after 1 s. power_step decides what a power sync does. Nothing turns an
output off yet, so behavior is unchanged.
```

---

## Phase 1b — Switch the CRTC off and on

**Goal:** `output_power::set_output_power` and the DRM side (`SyncPower`,
`ACTIVE=0`, restore-based power on). Only the VT-resume path calls it, so
behavior does not change.

1. **`src/state.rs`** `pub struct State`: after `pub session_active: bool,` add
   ```rust
   /// After a failed power-on TEST_ONLY, input before this instant does not retry.
   pub output_power_retry_after: Option<Instant>,
   ```
   and in `State::new`'s initializer, after `session_active: true,` add
   `output_power_retry_after: None,`. (Read only from Phase 3; covered by
   `#![allow(dead_code)]`.)
2. **`src/output_power.rs`**: add at the top, below the module doc:
   ```rust
   use std::time::{Duration, Instant};

   use crate::{
       drm::DrmAction,
       runner::Dispatcher,
       state::{OutputId, State},
   };

   /// After a failed power on, input this soon does not retry it.
   pub(crate) const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(1);

   /// Record the wanted power state of one output and let its DRM model apply it.
   /// `false` when nothing changed: unknown or disabled output, or already so.
   pub(crate) fn set_output_power(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       output_id: OutputId,
       on: bool,
   ) -> bool {
       let Some(output) = state.outputs.try_get_mut(output_id) else {
           return false;
       };
       if !output.enabled || output.powered == on {
           return false;
       }
       output.powered = on;
       log::info!("output {}: power {}", output.name, if on { "on" } else { "off" });
       dispatcher.dispatch_to(output_id, DrmAction::SyncPower);
       true
   }

   /// A power on failed its TEST_ONLY: turn the output back off and hold retries.
   pub(crate) fn power_on_failed(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
       state.output_power_retry_after = Some(Instant::now() + RETRY_AFTER_FAILURE);
       set_output_power(state, dispatcher, output_id, false);
   }
   ```
   (`Instant` is used by `power_on_failed`.) Tests (add `use crate::test_support::{state_for_tests, test_output_drm1};`):
   - `set_output_power_records_the_state_and_asks_the_drm_model`: insert
     `test_output_drm1(0, 0, 800, 600)`; `set_output_power(…, false)` returns
     `true`; `!state.output_powered(id)`;
     `dispatcher.test_has_queued_action_for::<DrmAction, OutputId>(id, |a| matches!(a, DrmAction::SyncPower))`;
     a second identical call returns `false`; `set_output_power(…, true)`
     returns `true` and `state.output_powered(id)`.
   - `a_disabled_or_unknown_output_is_not_power_controlled`: set
     `state.outputs.get_mut(id).enabled = false`; the call returns `false` and
     `powered` stays `true`. Remove the output (`state.outputs.remove(id)`); the
     call returns `false`.
   - `a_failed_power_on_turns_the_output_off_and_holds_retries`: output on;
     `power_on_failed(…)` → `!output_powered`, `output_power_retry_after.is_some()`.
3. **`src/drm.rs`**
   - `pub struct DrmOutput`: after `hdr_kms_rejected: bool,` add:
     ```rust
     /// What KMS has: `false` after `power_off_output`, `true` again once a full
     /// CRTC restore is armed (KMS itself stays ACTIVE=0 until that first frame).
     crtc_powered: bool,
     ```
     In the `Ok(DrmOutput { … })` initializer (`:4643`), after
     `hdr_kms_rejected: …,` add `crtc_powered: true,`.
   - In `impl Drm`, right after `fn disable_output`, add:
     ```rust
     /// DPMS off: CRTC `ACTIVE=0` only. Mode, planes and connector routing stay.
     /// Blocking, without a page-flip event; the caller makes sure no flip is in flight.
     fn power_off_output(&mut self, drm_crtc_id: u32) -> Result<(), String> {
         let changes = {
             let output = self
                 .output(drm_crtc_id)
                 .ok_or_else(|| "missing DRM output".to_string())?;
             let active_prop = output
                 .in_use
                 .crtc
                 .active_prop
                 .ok_or_else(|| "CRTC has no ACTIVE property".to_string())?;
             let mut changes = control::atomic::AtomicModeReq::new();
             changes.add_property(
                 output.in_use.crtc.handle,
                 active_prop,
                 control::property::Value::UnsignedRange(0),
             );
             changes
         };
         self.fd
             .atomic_commit(control::AtomicCommitFlags::ALLOW_MODESET, changes)
             .map_err(|error| format!("{error:?}"))?;
         if let Some(output) = self.output_mut(drm_crtc_id) {
             output.crtc_powered = false;
         }
         Ok(())
     }
     ```
   - Split `fn restore_output`: keep its signature; its body becomes
     ```rust
     self.refresh_retained_output(drm_crtc_id)
         .map_err(OutputRestoreError::Refresh)?;
     self.arm_crtc_restore(drm_crtc_id)
     ```
     and add right after it a new private
     `fn arm_crtc_restore(&mut self, drm_crtc_id: u32) -> Result<(Vec<DeferredRelease>, Vec<SubmissionPresentationFeedback>, Option<u64>), OutputRestoreError>`
     with the doc comment `/// TEST_ONLY a full CRTC + connector + primary plane modeset and leave it for the next rendered frame. Used by the VT restore and by power-on.`
     whose body is **every line of the old `restore_output` after the
     `refresh_retained_output(…)?;` statement, unchanged**, plus one line: in the
     block that does `output.pending_modeset = Some(PendingModeset { … });`, add
     `output.crtc_powered = true;` right after that assignment.
   - `pub enum DrmAction`: after `SessionChanged { active: bool },` add
     ```rust
     /// Make the CRTC match `Output::powered` (DPMS). See `output_power`.
     SyncPower,
     ```
     In `impl Model for DrmOutputModel` `process`, after the
     `DrmAction::SessionChanged { active } => { … }` arm add
     `DrmAction::SyncPower => self.sync_power(state, dispatcher),`.
   - Add free functions next to `settle_pipeline_reset`:
     ```rust
     /// The user wants this output on and its CRTC is on (or turns on with the next commit).
     fn output_lit(state: &State, drm_id: DrmId, output_id: OutputId) -> bool {
         if !state.output_powered(output_id) {
             return false;
         }
         let Some(drm_crtc_id) = state.output_crtc_id(output_id) else {
             return false;
         };
         state
             .drm
             .try_get(drm_id)
             .and_then(|drm| drm.output(drm_crtc_id))
             .is_some_and(|output| output.crtc_powered)
     }

     /// After a flip completed or was given up: retry a power change that waited for it.
     fn resync_power_after_flip(state: &State, dispatcher: &mut Dispatcher, drm_id: DrmId, output_id: OutputId) {
         let Some(drm_crtc_id) = state.output_crtc_id(output_id) else {
             return;
         };
         let crtc_powered = state
             .drm
             .try_get(drm_id)
             .and_then(|drm| drm.output(drm_crtc_id))
             .is_some_and(|output| output.crtc_powered);
         if crtc_powered != state.output_powered(output_id) {
             dispatcher.dispatch_to(output_id, DrmAction::SyncPower);
         }
     }
     ```
   - `DrmOutputModel::render_frame`: right after the existing
     `if !state.session_active { … return; }` block, add:
     ```rust
     if !output_lit(state, self.drm_id, self.output_id) {
         dispatcher.dispatch_to(
             output_scheduler_id(self.output_id),
             OutputSchedulerAction::RenderAttempted { started: false },
         );
         return;
     }
     ```
   - `DrmOutputModel::handle_flip_complete`: at the very end (after the
     `ScheduleAnimation` dispatch) add
     `resync_power_after_flip(state, dispatcher, self.drm_id, self.output_id);`.
   - `DrmOutputModel::handle_flip_watchdog`: at the very end (after the
     `discard_frame_for_timeline(…);` call) add the same line.
   - In `impl DrmOutputModel`, after `fn handle_session_changed`, add:
     ```rust
     /// Make the CRTC match `Output::powered`. See `output_power::power_step`.
     fn sync_power(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
         let Some(drm_crtc_id) = state.output_crtc_id(self.output_id) else {
             return;
         };
         let Some((crtc_powered, waiting)) = state
             .drm
             .try_get(self.drm_id)
             .and_then(|drm| drm.output(drm_crtc_id))
             .map(|output| (output.crtc_powered, output.pipeline.is_waiting_for_flip()))
         else {
             return;
         };
         let step = crate::output_power::power_step(
             state.session_active,
             state.output_powered(self.output_id),
             crtc_powered,
             waiting,
         );
         match step {
             crate::output_power::PowerStep::Nothing
             | crate::output_power::PowerStep::WaitForFlip => {}
             crate::output_power::PowerStep::ResumeClock => {
                 dispatcher.dispatch_to(
                     output_scheduler_id(self.output_id),
                     OutputSchedulerAction::Restored,
                 );
             }
             crate::output_power::PowerStep::TurnOn => {
                 let result = state.drm.get_mut(self.drm_id).arm_crtc_restore(drm_crtc_id);
                 match result {
                     Ok((releases, feedbacks, damage_blob)) => {
                         settle_pipeline_reset(
                             state,
                             dispatcher,
                             self.drm_id,
                             self.output_id,
                             releases,
                             feedbacks,
                             damage_blob,
                         );
                         log::info!("output {:?}: CRTC power on armed", self.output_id);
                         dispatcher.dispatch_to(
                             output_scheduler_id(self.output_id),
                             OutputSchedulerAction::Restored,
                         );
                     }
                     Err(error) => {
                         log::warn!("output {:?}: power on failed: {error}", self.output_id);
                         crate::output_power::power_on_failed(state, dispatcher, self.output_id);
                     }
                 }
             }
             crate::output_power::PowerStep::TurnOff => {
                 dispatcher.dispatch_to(
                     output_scheduler_id(self.output_id),
                     OutputSchedulerAction::Disarm,
                 );
                 let result = state.drm.get_mut(self.drm_id).power_off_output(drm_crtc_id);
                 match result {
                     Ok(()) => log::info!("output {:?}: CRTC powered off", self.output_id),
                     Err(error) => {
                         log::warn!("output {:?}: power off failed: {error}", self.output_id);
                         crate::output_power::set_output_power(state, dispatcher, self.output_id, true);
                         dispatcher.dispatch_to(
                             output_scheduler_id(self.output_id),
                             OutputSchedulerAction::Restored,
                         );
                     }
                 }
             }
         }
     }
     ```
     (`State` here is `crate::state::State`; use the same spelling as the
     neighbouring methods. In the off-failure branch, `set_output_power(…, true)`
     also queues a `SyncPower` that resolves to `ResumeClock`; the extra
     `Restored` is idempotent.)
   - `resume_drm_backend`: in the `Ok((releases, feedbacks, damage_blob)) => { … }`
     arm, after the `settle_pipeline_reset(…);` call, add
     `crate::output_power::set_output_power(state, dispatcher, output_id, true);`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Switch the CRTC off and on to match the output power state

DrmAction::SyncPower commits ACTIVE=0 for an off output once no flip is in
flight, or arms the VT-restore modeset to turn it back on. Off outputs do not
render. Only the VT resume calls set_output_power yet, so behavior is
unchanged.
```

---

## Phase 2 — Session lock with powered-off outputs

**Goal:** an off output never holds back `locked`.

1. **`src/session_lock.rs`**
   - `pub struct SessionLock`: after `locked_sent: bool,` add
     ```rust
     /// A required output left the barrier because it was powered off. Only then
     /// may a barrier with no required output confirm.
     released_unpowered: bool,
     ```
     `Default`: `released_unpowered: false,`. `install`: add
     `self.released_unpowered = false;` next to `self.locked_sent = false;`.
   - After `pub fn mark_output_presented` add:
     ```rust
     /// A powered-off output cannot present. While `Locking`, it leaves the
     /// acceptance barrier but stays covered, so its first frame after power-on
     /// is the lock scene.
     pub fn release_unpowered_output(&mut self, output_id: OutputId) -> bool {
         if self.phase != SessionLockPhase::Locking || self.locked_sent {
             return false;
         }
         let Some(output) = self.outputs.get_mut(&output_id) else {
             return false;
         };
         if !output.required {
             return false;
         }
         output.required = false;
         self.released_unpowered = true;
         true
     }
     ```
   - `barrier_satisfied` becomes:
     ```rust
     (self.released_unpowered || self.outputs.values().any(|output| output.required))
         && self
             .outputs
             .values()
             .filter(|output| output.required)
             .all(|output| output.presented)
     ```
     and its doc comment gains: `A barrier emptied by powered-off outputs does.`
2. **`src/wayland_objects/ext_session_lock_v1.rs`**
   - `accept_lock`: before `state.session_lock.install(…)` add
     ```rust
     let unpowered = outputs
         .iter()
         .copied()
         .filter(|output_id| !state.output_powered(*output_id))
         .collect::<Vec<_>>();
     ```
     and after `install(…)`:
     ```rust
     for output_id in unpowered {
         state.session_lock.release_unpowered_output(output_id);
     }
     ```
   - After `on_protected_frame_presented` add:
     ```rust
     /// An output was powered off while locking. It no longer has to present.
     pub(crate) fn on_output_powered_off(
         state: &mut State,
         output_id: crate::state::OutputId,
         dispatcher: &mut crate::runner::Dispatcher,
     ) {
         if !state.session_lock.release_unpowered_output(output_id) {
             return;
         }
         let Some(lock) = state.session_lock.confirm_if_presented() else {
             return;
         };
         let client_id = lock.client_id();
         if let Some(mut lock) = lock.try_ref_mut(state) {
             lock.mark_locked_sent();
         }
         dispatcher.dispatch_to(client_id, crate::clients::ClientAction::SendSessionLockLocked);
     }
     ```
3. **`src/wayland_objects/ext_session_lock_manager_v1.rs`** `Lock { id }` arm: in
   the `else` branch, after the `publish_locked_hint(…)` call, add
   `crate::wayland_objects::ext_session_lock_v1::confirm_lock(state, dispatcher);`.
4. **`src/output_power.rs`** `set_output_power`: after the
   `dispatcher.dispatch_to(output_id, DrmAction::SyncPower);` line add
   ```rust
   if !on {
       crate::wayland_objects::ext_session_lock_v1::on_output_powered_off(state, output_id, dispatcher);
   }
   ```

Tests in `ext_session_lock_manager_v1.rs` `mod tests`:
- `a_lock_with_every_output_powered_off_is_locked_at_once`: insert
  `test_output_drm1(0, 0, 800, 600)`, set its `powered = false`, `lock(…)`; phase
  is `Locked`, and the lock object `locked_notified()`.
- `powering_off_the_unpresented_output_confirms_the_lock`: outputs
  `test_output_drm1(0, 0, 800, 600)` and `test_output_drm1_crtc(2, 800, 0, 800, 600)`;
  `lock`; `state.session_lock.mark_output_presented(first)`; phase still
  `Locking`; `crate::output_power::set_output_power(&mut state, &mut dispatcher, second, false)`;
  phase `Locked` and
  `dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(client.client_id(), |a| matches!(a, ClientAction::SendSessionLockLocked))`.
- `a_powered_off_output_after_locked_changes_nothing`: one output, `lock`,
  `state.session_lock.mark_locked_for_tests()`;
  `!state.session_lock.release_unpowered_output(output)`.
- The existing `an_empty_output_set_does_not_confirm_the_lock` must stay green.

**Done when:** `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Let powered-off outputs leave the session lock barrier

An output that is off when a lock is accepted, or turned off while locking,
no longer has to present before locked is sent. It stays covered, so its
first frame after power on is the lock scene. Behavior changes only once an
output can be turned off.
```

---

## Phase 3 — Bindings and wake on input

**Goal:** `power-off-outputs` / `power-on-outputs` bindings; presses, motion,
scroll, gestures, touch and tablet input wake every off output. Releases do not.

1. **`src/output_power.rs`**, add:
   ```rust
   pub(crate) fn set_all_outputs_power(state: &mut State, dispatcher: &mut Dispatcher, on: bool) {
       let output_ids = state
           .outputs
           .iter()
           .map(|(output_id, _)| output_id)
           .collect::<Vec<_>>();
       for output_id in output_ids {
           set_output_power(state, dispatcher, output_id, on);
       }
   }

   /// The single wake function: user input turns every powered-off output back on.
   /// Called at press, motion, scroll, gesture, touch-down and tablet sites, never
   /// for key or button releases. Called before the event is routed; the event is
   /// still delivered. Within `RETRY_AFTER_FAILURE` of a failed power on it does nothing.
   pub(crate) fn wake_on_input(state: &mut State, dispatcher: &mut Dispatcher) {
       if state
           .outputs
           .iter()
           .all(|(_, output)| output.powered || !output.enabled)
       {
           return;
       }
       if state
           .output_power_retry_after
           .is_some_and(|retry_after| Instant::now() < retry_after)
       {
           return;
       }
       set_all_outputs_power(state, dispatcher, true);
   }
   ```
   Tests (add `crate::test_support::test_output_drm1_crtc` and
   `crate::config::CompositorAction` to the test imports):
   - `wake_on_input_turns_every_off_output_on`: two outputs
     (`test_output_drm1(0, 0, 800, 600)`, `test_output_drm1_crtc(2, 800, 0, 800, 600)`),
     `set_all_outputs_power(…, false)`; `wake_on_input` → both on.
   - `wake_on_input_waits_after_a_failed_power_on`: one output off,
     `state.output_power_retry_after = Some(Instant::now() + Duration::from_secs(60))`;
     `wake_on_input` → still off; set it to `None`; `wake_on_input` → on.
   - `wake_on_input_does_nothing_when_every_output_is_on`: fresh dispatcher;
     no `DrmAction::SyncPower` queued afterwards.
   - `power_bindings_turn_every_output_off_and_on`:
     `crate::config::execute_action(&mut state, &mut dispatcher, CompositorAction::PowerOffOutputs)`
     → all off; `PowerOnOutputs` → all on.
2. **`src/config.rs`**
   - `CompositorAction`: after `ToggleShortcutsInhibit,` add
     ```rust
     /// Turn every enabled output off (DPMS). A press or pointer motion turns them back on.
     PowerOffOutputs,
     /// Turn every enabled output back on.
     PowerOnOutputs,
     ```
   - `execute_action`, after the `ToggleShortcutsInhibit` arm:
     ```rust
     CompositorAction::PowerOffOutputs => {
         crate::output_power::set_all_outputs_power(state, dispatcher, false);
     }
     CompositorAction::PowerOnOutputs => {
         crate::output_power::set_all_outputs_power(state, dispatcher, true);
     }
     ```
   - `compositor_action_from_file`, after the `"toggle-shortcuts-inhibit"` arm:
     ```rust
     "power-off-outputs" => unit_action(
         description,
         &action,
         command,
         index,
         CompositorAction::PowerOffOutputs,
     ),
     "power-on-outputs" => unit_action(
         description,
         &action,
         command,
         index,
         CompositorAction::PowerOnOutputs,
     ),
     ```
   - Tests, next to `toggle_shortcuts_inhibit_parses` (`:4134`), two copies of it
     with one binding each:
     - `power_off_outputs_parses`: `"Super+P" = { action = "power-off-outputs" }`
       → actions `vec![CompositorAction::PowerOffOutputs]`; with
       `command = "x"` or `index = 1` added, the parse fails.
     - `power_on_outputs_parses`: `"Super+P" = { action = "power-on-outputs" }`
       → `vec![CompositorAction::PowerOnOutputs]`; same two rejections.
3. **`config.toml.example`**: after the `"Super+Shift+Escape"` binding line add
   ```toml
   # Turn every output off. A key press, click, scroll, touch or pointer motion
   # turns them back on; releasing the binding's keys does not.
   # "Super+Shift+P" = { action = "power-off-outputs" }
   ```
4. **`src/libinput.rs`** (after `VIRTUAL_POINTER_PLAN.md` the calls read
   `record_real_input(state, dispatcher);`, imported from `seat`; that function
   is not changed). In the `Event` loop:
   - `PointerEvent::Motion`, `PointerEvent::MotionAbsolute`,
     `PointerEvent::ScrollWheel`, `PointerEvent::ScrollFinger`,
     `PointerEvent::ScrollContinuous` and `input::Event::Gesture(gesture)`: add
     `crate::output_power::wake_on_input(state, dispatcher);` on the line right
     after `record_real_input(state, dispatcher);`.
   - `PointerEvent::Button`: right after the `let button_state = match … };`
     statement add
     ```rust
     if button_state == 1 {
         crate::output_power::wake_on_input(state, dispatcher);
     }
     ```
   - `KeyboardEvent::Key`: right after the `let key_state = match … };`
     statement add the same block with `key_state == 1`.
   - In the outer `match event { … }`, before the final `_ => {}` arm, add
     ```rust
     // Not routed to clients yet; they still mean the user is back.
     input::Event::Touch(input::event::TouchEvent::Down(_))
     | input::Event::Tablet(_)
     | input::Event::TabletPad(_) => {
         crate::output_power::wake_on_input(state, dispatcher);
     }
     ```
5. **`src/wayland_objects/zwlr_virtual_pointer_v1.rs`** (written by
   `VIRTUAL_POINTER_PLAN.md`), in `impl Object for ZwlrVirtualPointerV1`, `fn on`,
   inside `match client.parse::<Self>(req, dispatcher)? { … }`:
   - Arm `Motion { time: _, dx, dy }`: on the line right after
     `seat::record_real_input(state, dispatcher);` add
     `crate::output_power::wake_on_input(state, dispatcher);`.
   - Arm `MotionAbsolute { time: _, x, y, x_extent, y_extent }`: same, right
     after its `seat::record_real_input(state, dispatcher);` (before
     `let Some(rect) = self.absolute_rect(state)`).
   - Arm `Button { time: _, button, state: button_state }`: right after its
     `seat::record_real_input(state, dispatcher);` (before `if pressed {`) add
     ```rust
     if pressed {
         crate::output_power::wake_on_input(state, dispatcher);
     }
     ```
     (`pressed` is the `let pressed = button_state == 1;` defined earlier in
     that arm.)
   - Arm `Frame` (the version from that plan's scroll phase): right after its
     `seat::record_real_input(state, dispatcher);` (before
     `seat::handle_pointer_scroll(state, dispatcher, frame);`) add the same
     plain `wake_on_input` line.
   - `Axis`, `AxisSource`, `AxisStop`, `AxisDiscrete`, `Destroy`: unchanged
     (scroll wakes at `Frame`).
   If any of these arms has no `seat::record_real_input(state, dispatcher);`
   line, stop and report.

   Test, appended to that file's `#[cfg(test)] mod tests` (it already has
   `Fixture { state, dispatcher, vp, right }`, `new_fixture()` with unbound
   pointer wire id 40, `call(client, state, dispatcher, wire_id, request_id, words)`
   and `fixed(f64) -> u32`; `OutputId` is already imported):
   ```rust
   fn power_all_off(fixture: &mut Fixture) {
       let ids: Vec<OutputId> = fixture.state.outputs.iter().map(|(id, _)| id).collect();
       for id in ids {
           fixture.state.outputs.get_mut(id).powered = false;
       }
   }

   fn all_powered(fixture: &Fixture) -> bool {
       fixture.state.outputs.iter().all(|(_, output)| output.powered)
   }

   #[test]
   fn presses_motion_and_scroll_wake_outputs_but_releases_do_not() {
       let mut fixture = new_fixture();
       power_all_off(&mut fixture);
       // Release of a button this pointer never pressed: recorded, never wakes.
       call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 2, &[5, 0x110, 0])
           .unwrap();
       assert!(fixture.state.outputs.iter().all(|(_, output)| !output.powered));
       // Relative motion wakes.
       call(
           &mut fixture.vp,
           &mut fixture.state,
           &mut fixture.dispatcher,
           40,
           0,
           &[5, fixed(30.0), fixed(20.0)],
       )
       .unwrap();
       assert!(all_powered(&fixture));
       // A button press wakes.
       power_all_off(&mut fixture);
       call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 2, &[5, 0x110, 1])
           .unwrap();
       assert!(all_powered(&fixture));
       // Its release does not.
       power_all_off(&mut fixture);
       call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 2, &[5, 0x110, 0])
           .unwrap();
       assert!(fixture.state.outputs.iter().all(|(_, output)| !output.powered));
       // A scroll frame (axis 0 = vertical, then frame) wakes.
       call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 3, &[5, 0, fixed(10.0)])
           .unwrap();
       call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 4, &[]).unwrap();
       assert!(all_powered(&fixture));
   }
   ```
   Wire opcodes used (from the XML): `motion` 0, `button` 2, `axis` 3, `frame` 4.
6. **`src/wayland_objects/zwp_virtual_keyboard_v1.rs`** `Key { … }` arm: right
   after `if !legal { return Ok(()); }` add
   ```rust
   if pressed {
       crate::output_power::wake_on_input(state, dispatcher);
   }
   ```
   Tests (the test module imports only `collections::VecDeque` and
   `os::fd::{FromRawFd, OwnedFd}` from `std`; add `crate::test_support::test_output_drm1`
   to its `crate::{…}` import; no `std::time` import is needed):
   - `a_virtual_key_press_wakes_powered_off_outputs`: `new_fixture()`; insert
     `test_output_drm1(0, 0, 800, 600)`, set its `powered = false`;
     `send_keymap(&mut fixture, KEYMAP)`; press:
     `call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 40, 1, &[10, 1, 1], None)`
     → `powered` is `true`.
   - `a_virtual_key_release_does_not_wake`: same, press first (wakes), then set
     `powered = false` again by hand, release:
     `call(…, 40, 1, &[11, 1, 0], None)` → `powered` stays `false`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass. Manual:
bind `power-off-outputs`, press it: screens go dark and stay dark after every
key is released; a mouse move lights them with the desktop intact and the
motion delivered.

**Commit** (stage only this phase's files by name; message exactly):
```
Add power-off-outputs bindings and wake outputs on input

New actions power-off-outputs and power-on-outputs. Presses, pointer motion,
scroll, gestures, touch and tablet input, the virtual pointer and virtual
keyboard presses turn every off output back on; releases do not. The waking
event is still delivered.
```

---

## Phase 4 — The protocol objects and global

**Goal:** advertise `zwlr_output_power_manager_v1`; mode/failed events.

1. **`src/wayland_objects/mod.rs`**: add `pub mod zwlr_output_power_manager_v1;`
   and `pub mod zwlr_output_power_v1;` after `pub mod zwlr_layer_surface_v1;`;
   delete the stub lines `{ zwlr_output_power_manager_v1, ZwlrOutputPowerManagerV1 },`
   and `{ zwlr_output_power_v1, ZwlrOutputPowerV1 },` from `fake_obj!`.
2. **New `src/wayland_objects/zwlr_output_power_v1.rs`**:
   ```rust
   use crate::{
       clients::{Client, ClientDispatcher, EventWriter, RawRequest},
       object::{Object, Parser, RequestResult},
       protocol_generated::{zwlr_output_power_v1, WaylandId, ZwlrOutputPowerV1Id},
       state::{GrabbedObject, OutputId, State},
       wayland_objects::wl_display::WlDisplay,
   };

   /// One power control. Any number may exist per output (not exclusive).
   #[derive(Debug)]
   pub struct ZwlrOutputPowerV1 {
       id: ZwlrOutputPowerV1Id,
       /// `None` after `failed`; the object then ignores `set_mode` until destroyed.
       output_id: Option<OutputId>,
   }

   impl ZwlrOutputPowerV1 {
       pub fn new(id: ZwlrOutputPowerV1Id, output_id: Option<OutputId>) -> Self {
           Self { id, output_id }
       }

       pub fn output_id(&self) -> Option<OutputId> {
           self.output_id
       }

       pub fn send_mode(&self, powered: bool, dispatcher: &mut ClientDispatcher) {
           let mode = if powered {
               zwlr_output_power_v1::Mode::On as u32
           } else {
               zwlr_output_power_v1::Mode::Off as u32
           };
           self.send_event(zwlr_output_power_v1::Event::Mode { mode }, dispatcher);
       }

       pub fn send_failed(&self, dispatcher: &mut ClientDispatcher) {
           self.send_event(zwlr_output_power_v1::Event::Failed, dispatcher);
       }

       /// The output is gone. Sends `failed` once.
       pub fn fail(&mut self, dispatcher: &mut ClientDispatcher) {
           if self.output_id.take().is_some() {
               self.send_failed(dispatcher);
           }
       }

       fn set_mode(
           &self,
           client: &mut Client,
           state: &mut State,
           mode: u32,
           dispatcher: &mut ClientDispatcher,
       ) {
           let on = if mode == zwlr_output_power_v1::Mode::On as u32 {
               true
           } else if mode == zwlr_output_power_v1::Mode::Off as u32 {
               false
           } else {
               client.protocol_violation_disconnect(
                   dispatcher,
                   self.id.into(),
                   zwlr_output_power_v1::Error::InvalidMode as u32,
                   format!("zwlr_output_power_v1.set_mode: invalid mode {mode}"),
               );
               return;
           };
           let Some(output_id) = self.output_id else {
               return;
           };
           if !crate::output_power::set_output_power(state, dispatcher, output_id, on) {
               self.send_mode(state.output_powered(output_id), dispatcher);
           }
       }
   }

   impl Object for ZwlrOutputPowerV1 {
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
           use zwlr_output_power_v1::Request::*;

           match client.parse::<Self>(req, dispatcher)? {
               SetMode { mode } => self.set_mode(client, state, mode, dispatcher),
               Destroy => {
                   client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into())
               }
           }
           Ok(())
       }
   }
   ```
3. **New `src/wayland_objects/zwlr_output_power_manager_v1.rs`** (template:
   `zwlr_gamma_control_manager_v1.rs`), whole file except the tests:
   ```rust
   use crate::{
       clients::{Client, ClientDispatcher, RawRequest},
       globals::Global,
       object::{Object, Parser, RequestResult},
       protocol_generated::{
           zwlr_output_power_manager_v1, Constants, NewId, WaylandId, WlOutputId,
           ZwlrOutputPowerManagerV1Id, ZwlrOutputPowerV1Id,
       },
       state::{GrabbedObject, State},
       wayland_objects::{wl_display::WlDisplay, zwlr_output_power_v1::ZwlrOutputPowerV1},
   };

   /// Version 1, hidden from sandboxed clients (not in `SANDBOX_ALLOWED_INTERFACES`).
   #[derive(Debug)]
   pub struct ZwlrOutputPowerManagerV1Global;

   impl ZwlrOutputPowerManagerV1Global {
       pub fn new() -> Box<dyn Global> {
           Box::new(Self)
       }
   }

   impl Global for ZwlrOutputPowerManagerV1Global {
       fn interface(&self) -> (&'static str, u32) {
           (ZwlrOutputPowerManagerV1::INTERFACE_NAME, ZwlrOutputPowerManagerV1::INTERFACE_VERSION)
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
               ZwlrOutputPowerManagerV1 { id: ZwlrOutputPowerManagerV1Id::from(id) },
           );
       }
   }

   #[derive(Debug)]
   pub struct ZwlrOutputPowerManagerV1 {
       pub(crate) id: ZwlrOutputPowerManagerV1Id,
   }

   impl ZwlrOutputPowerManagerV1 {
       /// `failed` at once for a removed or disabled output, else the current `mode`.
       fn get_output_power(
           &self,
           client: &mut Client,
           state: &mut State,
           id: ZwlrOutputPowerV1Id,
           output: WlOutputId,
           dispatcher: &mut ClientDispatcher,
       ) -> RequestResult {
           let output = client.resolve_or_disconnect(output, state, dispatcher)?;
           let output_id = output.rref(state).output_id().filter(|output_id| {
               state
                   .outputs
                   .try_get(*output_id)
                   .is_some_and(|output| output.enabled)
           });
           let powered = output_id.is_some_and(|output_id| state.output_powered(output_id));
           let (control, _) = client.insert_object(state, ZwlrOutputPowerV1::new(id, output_id));
           let control = control.rref(state);
           if output_id.is_some() {
               control.send_mode(powered, dispatcher);
           } else {
               control.send_failed(dispatcher);
           }
           Ok(())
       }
   }

   impl Object for ZwlrOutputPowerManagerV1 {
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
           use zwlr_output_power_manager_v1::Request::*;

           match client.parse::<Self>(req, dispatcher)? {
               Destroy => {
                   client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into())
               }
               GetOutputPower { id, output } => {
                   self.get_output_power(client, state, id, output, dispatcher)?;
               }
           }
           Ok(())
       }
   }
   ```
   (`wayland_objects/mod.rs` has `#![allow(unused)]`, so an unused import there
   is not a warning.)
4. **`src/globals.rs`**: import
   `zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1Global` and add
   `ZwlrOutputPowerManagerV1Global::new,` right after
   `ZwlrForeignToplevelManagerV1Global::new,` in `Globals::initialize`.
5. **`src/security_context.rs`** test `hidden_globals_from_the_decision_table_are_hidden`:
   append `"zwlr_output_power_manager_v1",` after the last entry of the array.
   `SANDBOX_ALLOWED_INTERFACES` is not changed.
6. **`src/clients.rs`**
   - `ClientManagerAction`: after `GammaControlFailed { output_id: OutputId },`
     add
     ```rust
     /// Every client sends `mode` with `powered` to its power controls of this
     /// output. The value travels with the action, so a fast off/on is seen as
     /// mode(off) then mode(on).
     OutputPowerChanged { output_id: OutputId, powered: bool },
     ```
     Handler (after the `GammaControlFailed` arm of `ClientManager`):
     ```rust
     OutputPowerChanged { output_id, powered } => {
         for client_id in self.set.iter().copied() {
             dispatcher.dispatch_to(
                 client_id,
                 ClientAction::OutputPowerChanged { output_id, powered },
             );
         }
     }
     ```
   - `ClientAction`: after `GammaControlFailed { output_id: OutputId },` add
     `OutputPowerChanged { output_id: OutputId, powered: bool },`. In
     `Client::process`, after the `GammaControlFailed { output_id } => { … }` arm:
     ```rust
     OutputPowerChanged { output_id, powered } => {
         self.send_output_power_mode(state, &mut dispatcher, output_id, powered);
     }
     ```
   - In `impl Client`, after `fn forget_ctm_state_for_output`, add:
     ```rust
     pub(crate) fn send_output_power_mode(
         &mut self,
         state: &mut State,
         dispatcher: &mut ClientDispatcher,
         output_id: OutputId,
         powered: bool,
     ) {
         let controls = self
             .iter_resolved_of::<crate::protocol_generated::ZwlrOutputPowerV1Id>(state)
             .collect::<Vec<_>>();
         for control in controls {
             let Some(control) = control.try_ref(state) else {
                 continue;
             };
             if control.output_id() == Some(output_id) {
                 control.send_mode(powered, dispatcher);
             }
         }
     }

     /// The output is gone: each of its power controls sends `failed` and turns inert.
     pub(crate) fn fail_output_power_for_output(
         &mut self,
         state: &mut State,
         dispatcher: &mut ClientDispatcher,
         output_id: OutputId,
     ) {
         let controls = self
             .iter_resolved_of::<crate::protocol_generated::ZwlrOutputPowerV1Id>(state)
             .collect::<Vec<_>>();
         for control in controls {
             let Some(mut control) = control.try_ref_mut(state) else {
                 continue;
             };
             if control.output_id() == Some(output_id) {
                 control.fail(dispatcher);
             }
         }
     }
     ```
   - `handle_output_removed`: first statement
     `self.fail_output_power_for_output(state, dispatcher, output_id);`.
7. **`src/output_power.rs`** `set_output_power`: right after the
   `dispatcher.dispatch_to(output_id, DrmAction::SyncPower);` line add
   `dispatcher.dispatch(crate::clients::ClientManagerAction::OutputPowerChanged { output_id, powered: on });`.
   Extend `set_output_power_records_the_state_and_asks_the_drm_model` to assert
   `OutputPowerChanged { output_id, powered: false }` is queued after the off
   call.

Tests in `zwlr_output_power_manager_v1.rs` (Fixture: `state_for_tests()`,
`output_id = state.insert_output(test_output_drm1(0, 0, 800, 600))`,
`test_client_and_dispatcher(1)`, `WlOutput::new(WlOutputId::from(5), output_id, 4)`
inserted (keep the returned `Resolved<WlOutputId>`), manager id 6; copy
`request`/`dispatch`/`closed` from the idle-inhibit tests and
`sent_events`/`error_codes` from `xdg_toplevel_icon_manager_v1.rs`;
`get(f, id)` = dispatch on the manager, wire 6, opcode 0, words `[id, 5]`;
`set_mode(f, id, mode)` = dispatch on the resolved control, wire `id`, opcode 0,
`[mode]`; `fail_events(f, id)` = number of `(id, 1, _, _)` entries in
`sent_events`):
- `the_power_global_is_advertised_at_version_one_and_hidden_from_sandboxes`:
  `globals.contains_interface("zwlr_output_power_manager_v1")`,
  `ZwlrOutputPowerManagerV1Global.interface() == ("zwlr_output_power_manager_v1", 1)`,
  `!crate::security_context::sandbox_may_see("zwlr_output_power_manager_v1")`.
- `get_output_power_sends_the_current_mode`: `get(7)` → `(7, 0, 1, _)` sent;
  set `powered = false` directly, `get(8)` → `(8, 0, 0, _)`.
- `set_mode_off_turns_the_output_off_and_broadcasts`: `set_mode(7, 0)` →
  `!output_powered`, `ClientManagerAction::OutputPowerChanged { output_id, powered: false }`
  and `DrmAction::SyncPower` (for `output_id`) queued; not closed.
- `set_mode_to_the_current_mode_answers_this_control`: `set_mode(7, 1)` → two
  `(7, 0, 1, _)` events, no `OutputPowerChanged` queued.
- `an_invalid_mode_is_a_protocol_error`: `set_mode(7, 2)` → `error_codes == [1]`, closed.
- `a_removed_wl_output_gives_an_inert_control`:
  `wl_output.ref_mut(&mut state).mark_removed()`, `get(7)` → `(7, 1, 0, 0)`;
  `set_mode(7, 0)` → output still powered, nothing closed.
- `every_control_of_the_output_gets_the_carried_mode`: `get(7)`, `get(8)`;
  `client.process(&mut state, ClientAction::OutputPowerChanged { output_id, powered: false }, &mut dispatcher)`
  then the same with `powered: true` → for each of 7 and 8 the mode events in
  order are `1` (creation), `0`, `1`, although `state.outputs` still says
  powered throughout.
- `failing_the_controls_of_an_output_sends_failed_once`: `get(7)`;
  `{ let mut d = client.test_dispatcher(&mut dispatcher); client.fail_output_power_for_output(&mut state, &mut d, output_id); }`
  → `fail_events(7) == 1` and `(7, 1, 0, 0)` sent; call it again →
  `fail_events(7)` still 1; `set_mode(7, 0)` → output still powered.
- `output_removed_fails_the_controls`: `get(7)`;
  `client.process(&mut state, ClientAction::OutputRemoved { output_id }, &mut dispatcher)`
  → `fail_events(7) == 1` (shows `handle_output_removed` calls it).
- `destroy_deletes_the_control_and_the_manager_leaves_controls`: destroy the
  manager (opcode 1) → control 7 still works (`set_mode(7, 0)` turns off);
  destroy control 7 (opcode 1) → `!client.contains_object(ZwlrOutputPowerV1Id::from(7), &state)`.

**Done when:** `cargo build` with no new warnings and `cargo test` pass. Manual:
`wlopm` lists outputs as `on`; `wlopm --off '*'` darkens them, `wlopm` reports
`off`; `wlopm --on '*'` restores them.

**Commit** (stage only this phase's files by name; message exactly):
```
Implement wlr-output-power-management

Advertise zwlr_output_power_manager_v1 version 1, hidden from sandboxed
clients. Controls are not exclusive: each gets mode on every power change
and failed when its output goes away. Clients such as wlopm can now turn
outputs off and on.
```

---

## Phase 5 — IPC, temactl and documentation

**Goal:** `temactl output-power on|off [NAME]`, `powered` in IPC outputs, docs.

1. **`src/output_power.rs`**: add
   ```rust
   /// IPC selector. `None` is every enabled output; a name must match `Output::name`.
   pub(crate) fn outputs_by_name(state: &State, name: Option<&str>) -> Result<Vec<OutputId>, String> {
       let output_ids = state
           .outputs
           .iter()
           .filter(|(_, output)| output.enabled && name.is_none_or(|name| output.name == name))
           .map(|(output_id, _)| output_id)
           .collect::<Vec<_>>();
       match name {
           Some(name) if output_ids.is_empty() => Err(format!("no output named `{name}`")),
           _ => Ok(output_ids),
       }
   }
   ```
   and in `set_output_power`, after the `OutputPowerChanged` dispatch, add
   `crate::ipc::mark_dirty(state, dispatcher);`.
   Test `outputs_by_name_matches_names_and_rejects_unknown_ones` (`output-1`
   found, `None` → all, `"DP-9"` → `Err("no output named `DP-9`")`).
2. **`src/ipc/proto.rs`**
   - `Request`, after `WindowIcon { … }`:
     ```rust
     /// Turn outputs on or off (DPMS). `output` absent or null is every enabled output.
     SetOutputPower {
         #[serde(default)]
         output: Option<String>,
         on: bool,
     },
     ```
   - `Response`, after `Subscribed`: `/// \`set_output_power\` was accepted.` `Done,`.
   - `Output`, after `active_workspace`:
     ```rust
     /// `false` after a power off. Absent from older compositors, read as `true`.
     #[serde(default = "powered_default")]
     pub powered: bool,
     ```
     and next to `fn one()`: `fn powered_default() -> bool { true }`.
   - Tests: `output()` gets `powered: true`; append `,"powered":true` after
     `"active_workspace":"ws-1-2"` / `"active_workspace":null` in the three
     reference strings; add to `requests_match_the_reference_json`:
     `SetOutputPower { output: Some("DP-1".into()), on: false }` ↔
     `{"request":"set_output_power","output":"DP-1","on":false}`, and
     `{"request":"set_output_power","on":true}` parses to `output: None`; add
     `Reply::Ok(Response::Done)` ↔ `{"ok":"done"}`; test
     `an_output_without_powered_reads_as_on` (the old JSON string without
     `powered` deserializes with `powered == true`).
3. **`src/ipc/snapshot.rs`** output rows: add `powered: output.powered,` after
   `active_workspace: …,`.
4. **`src/ipc/server.rs`** `IpcServerAction`: after `Bell { … },` add
   `SetOutputPower { output: Option<String>, on: bool },`; in `process`, after
   the `Bell` arm:
   ```rust
   IpcServerAction::SetOutputPower { output, on } => {
       if let Ok(output_ids) = crate::output_power::outputs_by_name(state, output.as_deref()) {
           for output_id in output_ids {
               crate::output_power::set_output_power(state, dispatcher, output_id, on);
           }
       }
   }
   ```
5. **`src/ipc/connection.rs`**
   - `answer`: after the `Subscribe` intercept add
     ```rust
     if let Ok(Request::SetOutputPower { output, on }) = serde_json::from_str::<Request>(line) {
         let reply = match crate::output_power::outputs_by_name(state, output.as_deref()) {
             Ok(_) => {
                 dispatcher.dispatch(IpcServerAction::SetOutputPower { output, on });
                 Reply::Ok(Response::Done)
             }
             Err(error) => Reply::Error(error),
         };
         return self.enqueue_or_close(&proto::encode_line(&reply));
     }
     ```
   - `handle_line`: add arm
     `Ok(Request::SetOutputPower { .. }) => Reply::Error("set_output_power needs a connection".to_string()),`
     (never reached: `answer` intercepts it).
   - `request_error`: add `| "set_output_power"` to the known names.
   - Test `set_output_power_replies_done_and_asks_the_server`: state with
     `test_output_drm1`; `connection.ingest(&state, b"{\"request\":\"set_output_power\",\"output\":\"output-1\",\"on\":false}\n", &mut dispatcher)`;
     queued text `{"ok":"done"}\n`; `IpcServerAction::SetOutputPower { on: false, .. }`
     queued. Then name `DP-9` → `{"error":"no output named `DP-9`"}\n`, nothing queued.
6. **`src/bin/temactl.rs`**
   - `USAGE`: after `  outputs [-j]` add `  output-power on|off [NAME]`; after the
     `waybar window prints…` line add
     `output-power without NAME turns every output on or off. Input turns them on.`
   - `Command`: `OutputPower { on: bool, output: Option<String> },`.
   - `parse_args`, after the `outputs` arms:
     ```rust
     ["output-power", "on"] => Ok(Command::OutputPower { on: true, output: None }),
     ["output-power", "off"] => Ok(Command::OutputPower { on: false, output: None }),
     ["output-power", "on", name] => {
         Ok(Command::OutputPower { on: true, output: Some(name.to_string()) })
     }
     ["output-power", "off", name] => {
         Ok(Command::OutputPower { on: false, output: Some(name.to_string()) })
     }
     ```
   - `execute`: 
     ```rust
     Command::OutputPower { on, output } => {
         ok_response(request(&proto::Request::SetOutputPower { output, on })?)?;
         Ok(())
     }
     ```
   - `format_output`: in the header `format!`, add a fourth `{}` after the
     disabled suffix with `if output.powered { "" } else { " (powered off)" }`.
   - Tests: `output(enabled)` gets `powered: true`; in
     `arguments_select_commands_and_reject_bad_usage` add the four
     `output-power` forms and reject `["output-power"]`, `["output-power", "dim"]`;
     test `a_powered_off_output_is_marked`: first line of
     `format_output(&output)` with `powered = false` ends with `" (powered off)"`.
7. **`ARCHITECTURE.md`**: add section `## 5.5 Output power` after the last `5.x`
   section (5.3 and 5.4 belong to other plans; if neither exists yet, put it
   after `## 5.2 VT switching` and still call it 5.5):

   > `Output::powered` is the wanted DPMS state; `enabled` is whether the output
   > is part of the layout. An off output keeps its mode, layout, workspaces and
   > `wl_output`. Only `output_power::set_output_power` writes `powered`. It sends
   > `DrmAction::SyncPower` to the output's DRM model, `OutputPowerChanged` to
   > every client (each `zwlr_output_power_v1` of that output gets `mode`) and
   > marks the IPC snapshot dirty.
   >
   > `SyncPower` asks `output_power::power_step` what to do from the session
   > state, `powered`, `DrmOutput::crtc_powered` and whether a flip is in flight.
   > Off disarms the output scheduler and commits `ACTIVE=0` alone, blocking and
   > without an event, once no flip is in flight (`handle_flip_complete` and
   > `handle_flip_watchdog` retry). Wanted on with the CRTC still on sends the
   > idempotent `Restored`, which repairs an off-then-on during a flip. On reuses
   > the VT restore: `arm_crtc_restore` tests a full modeset and leaves it for the
   > next frame, then `Restored` paints one full frame. `render_frame` and
   > `maybe_resume_after_restore` refuse an off output. While the session is
   > paused nothing is committed; the resume restore turns every output on.
   >
   > `output_power::wake_on_input` is the one wake function. It is called at
   > press sites only: libinput motion, scroll, gestures, key and button presses,
   > touch-down, tablet and pad events; virtual pointer motion, button presses
   > and scroll frames; virtual keyboard presses. Releases never wake, so the
   > release of the binding key does not undo `power-off-outputs`.
   > `seat::record_real_input` stays idle-only. The waking event is still
   > delivered. After a failed power on, input is ignored for one second
   > (`State::output_power_retry_after`).
   >
   > Clients on an off output behave as during a VT switch: frame callbacks and
   > presentation feedback wait for the first frame after power on, captures stay
   > pending, commit-timing targets are used as is. A fifo barrier falls back
   > after 1 s. A session lock does not wait for an off output: it leaves the
   > `locked` barrier but stays covered.
   >
   > Controls: `zwlr_output_power_manager_v1` v1, hidden from sandboxed clients,
   > not exclusive; `failed` on output removal or for a disabled output;
   > `invalid_mode` for a mode other than 0/1. Bindings `power-off-outputs` and
   > `power-on-outputs` (skipped while locked); IPC `set_output_power` and
   > `temactl output-power on|off [NAME]`.
   >
   > ### Manual check
   > 1. `wlopm` prints every output `on`. `wlopm --off '*'` darkens them; a mouse
   >    move lights them with the desktop intact.
   > 2. `swayidle -w timeout 5 'wlopm --off \*' resume 'wlopm --on \*'`: screens go
   >    dark after 5 s and come back on input.
   > 3. `temactl output-power off DP-1` darkens that output only; `temactl outputs`
   >    shows `(powered off)`; a key press turns it on.
   > 4. Lock with `swaylock` while screens are off: `swaylock` reports locked at
   >    once; waking shows the lock screen, never the desktop.
   > 5. Turn outputs off, switch VT and back: every output is on.

**Done when:** `cargo build` with no new warnings and `cargo test` pass;
`temactl output-power off` then a mouse move works on real hardware.

**Commit** (stage only this phase's files by name; message exactly):
```
Expose output power over IPC and temactl

IPC set_output_power turns one output, or every output, on or off, and the
outputs snapshot gains powered. temactl output-power on|off [NAME] sends it.
Document output power in ARCHITECTURE.md.
```

---

## Open questions (DEFAULTs taken, the user may override)

- Q1 Only presses, motion, scroll, gestures, touch-down and tablet events wake;
  releases do not. No guard after a power off; a 1 s retry throttle only after
  a failed power-on TEST_ONLY. DEFAULT: as stated.
- Q2 Virtual keyboard presses wake (Hyprland). DEFAULT: yes.
- Q3 After a VT switch back every output is on. DEFAULT: yes.
- Q4 fifo fallback on an off output is 1 s, not 25 ms. DEFAULT: 1 s.
- Q5 Controls are not exclusive (Hyprland), unlike wlroots. DEFAULT: not exclusive.
- Q6 `set_mode` to the current mode answers that control with `mode`. DEFAULT: yes.
- Q7 Power bindings are skipped while locked (existing gate). DEFAULT: skipped.
- Q8 Touch-down and tablet events wake although tema does not route them. DEFAULT: yes.
- Q9 A hotplugged output starts on. DEFAULT: yes.
- Q10 No fade-to-black animation. DEFAULT: none.
