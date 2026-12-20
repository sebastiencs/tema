# `fifo-v1` and `commit-timing-v1` — implementation plan

## Goal

Implement in tema, as version 1 globals advertised to every client (Xwayland
included):

| Protocol | Interfaces | What tema does with it |
|---|---|---|
| `fifo-v1` | `wp_fifo_manager_v1`, `wp_fifo_v1` | an update with `wait_barrier` waits in its surface's queue while the surface holds a barrier; the barrier clears at the next presented, non-tearing latch of its output |
| `commit-timing-v1` | `wp_commit_timing_manager_v1`, `wp_commit_timer_v1` | an update with a timestamp waits in its surface's queue until applying it can no longer land before that time |

Prerequisites: `PROTOCOLS_PLAN.md` Phase 0 and all of `COMMIT_QUEUE_PLAN.md`.
Both constraints are new `Readiness` reasons of the per-surface queue
(`src/wayland_objects/wl_surface/commit_queue.rs`). Nothing holds a whole client.

Do the phases **in order**, one commit per phase, `cargo build` and `cargo test`
green after each. Every design choice is made below; implement each DEFAULT
without waiting. If something is wrong against the code, stop and report. Line
numbers were taken at `87edeac` (after the commit-queue plan they move; search
for the named symbol).

Spec XMLs: `/usr/share/wayland-protocols/staging/fifo/fifo-v1.xml`,
`/usr/share/wayland-protocols/staging/commit-timing/commit-timing-v1.xml`
(in a toolbox: `/run/host/usr/share/...`).

References (behavior only):
- jay `~/github/jay/src/ifs/wl_surface/wp_fifo_v1.rs`, `wp_commit_timer_v1.rs`,
  `commit_timeline.rs` (`fifo_barrier_set` / `fifo_waiter` `:84-85`,
  `register_commit_time` `:805`, children's commit time folded in with `max`
  `:1095-1097`), `~/github/jay/src/ifs/wl_surface.rs:1725-1766` (barrier set on
  apply) and `:2575-2620` (a tearing latch defers the clear to the next vblank).
- smithay `~/github/smithay/src/wayland/fifo/mod.rs:205-250`,
  `~/github/smithay/src/wayland/commit_timing/mod.rs`.
- weston `~/github/weston/libweston/fifo.c`, `commit-timing.c:205-260`.

---

## Decisions (settled)

**Constraints on `ContentUpdate`:** `fifo_set_barrier: bool`,
`fifo_wait_barrier: bool`, `commit_target: Option<Instant>`, captured from
`Pending` at commit time.
- A commit on an effectively synchronized surface has its `fifo_wait_barrier`
  cleared **before** it is merged into `cached_update` (spec: the constraint is
  ignored in synchronized mode; it stays ignored if the child later becomes
  desync and the cached state is submitted on its own).
- Merge: `fifo_set_barrier |=`, `fifo_wait_barrier |=`, `commit_target = max`.
- A carried child's `fifo_set_barrier` sets the barrier on the child when the
  parent's update is applied.
- Carried children's `commit_target` is folded into the parent update's
  readiness with `max` (jay `commit_timeline.rs:1095`). No spec deviation.

**Readiness** (the signature from `COMMIT_QUEUE_PLAN.md` Phase 9; checks only
for `top: Some(t)`):
- `fifo_wait_barrier` and the surface holds a barrier → `WaitFifo`.
- `ready_at_with_now(state, t.active_output, t.output_count, max_target, t.now) > t.now`
  → `WaitTime { at }`. `t.now` is read once from `state.commit_gate.now()`;
  nothing else calls `Instant::now()` on that path.

**Barrier lifetime** (`src/commit_gate.rs`):
- Set when an update with `fifo_set_barrier` is applied, replacing any older
  barrier on that surface. Each barrier has a sequence number; a latch only acts
  on the barrier it saw.
- **Hard latch** clears it: a frame submitted to KMS without async flip on the
  surface's active output (or any output when it has none), with the surface in
  the frame's `callback_surfaces`.
- **Soft latch** shortens its deadline to `min(deadline, now + one period of
  that output)`: an async (tearing) submission with the surface in the frame;
  a `NoPresent` frame (`src/drm.rs:6692-6711`) with the surface in its
  `frame_callback_surfaces`; and any latch (hard or soft) of an output that is
  the surface's active output while the surface is **not** in that frame
  (occluded). A tearing frame never clears a barrier.
- **Fallback** deadline set with the barrier:
  25 ms when the surface has no active output, or that output has no
  `frame_scheduler` snapshot, or the session is inactive (`!state.session_active`),
  or the snapshot's clock mode is `Passive`; otherwise
  `max(100 ms, 4 × period)`. The long fallback never beats a real latch of a
  visible surface; occluded ones get soft latches.
- Clearing or expiring a barrier dispatches `ClientAction::FlushCommitQueues` to
  the surface's client.

**Ready time** (`commit_gate::ready_at_with_now(state, output, output_count, target, now)`):
- `output_count > 1` → `target`.
- No output, no snapshot, mode not `Fixed`, `clock.tearing`, no `last_present`,
  or a `last_present` that is not trustworthy → `target`. Trustworthy means its
  `flags.refresh_is_constant && !flags.async_flip && flags.kernel_timestamp`, and
  `now − present_time <= 8 periods`.
- Otherwise, with `base = last_present.present_time`, `period` from
  `nominal_refresh_millihz`, `margin = min(period / 4, 2 ms)`:
  - `target + margin <= base` → `base`;
  - else `k = ceil((target + margin − base) / period)`, ready at
    `base + (k − 1) × period + margin`.
  The update is applied at least `margin` after the vblank before the first
  vblank that is ≥ `target + margin`, so a grid that is late by less than
  `margin` cannot show it early.
- No lead is ever subtracted: late is allowed, early is not. tema does not move a
  VRR refresh toward the target (non-goal).

**Frame clock facts the ready time needs** (Phase 4):
`PresentFlags` gains `async_flip: bool` and `kernel_timestamp: bool`;
`FrameClock::update_mode` clears `last_present` when the mode or the nominal
refresh changes.

**Timestamps:** `CLOCK_MONOTONIC` (`wp_presentation.rs:84`), converted to
`Instant` at `set_timestamp`; too far ahead → 24 h from now. `tv_nsec >
999_999_999` or `tv_sec_hi > 0x7fff_ffff` → `invalid_timestamp`.

**Errors** (`client.protocol_violation_disconnect`):
`wp_fifo_manager_v1.already_exists`, `wp_fifo_v1.surface_destroyed` (on
`set_barrier` / `wait_barrier`), `wp_commit_timing_manager_v1.commit_timer_exists`,
`wp_commit_timer_v1.{invalid_timestamp, timestamp_exists, surface_destroyed}`.
`destroy` after the surface is gone is not an error.

**Object lifetime.** Destroying a fifo / timer object keeps the surface's pending
flags and timestamp; a new one may be created after. When the `wl_surface` is
destroyed, it sets the objects' `surface` to `None`.

**Limits.** Waiting updates count toward `MAX_QUEUED_UPDATES_PER_CLIENT` (256).

**Globals.** Static in `Globals::initialize`, advertised to all clients incl.
Xwayland. No config option.

---

## What already exists (reuse, do not rebuild)

From `COMMIT_QUEUE_PLAN.md`: `ContentUpdate` (`content_update.rs`, `new`,
`test_new`, `merge`, `discard_update`), `commit_queue::{readiness, Readiness,
TopLevel, top_level, submit, flush_client, try_apply_head}`,
`ClientAction::FlushCommitQueues`, `WlSurface::{capture_commit, apply_update,
apply_content, drop_queued_updates}`.

Current tree:
- `src/drm.rs`: `type SurfaceKey = Resolved<WlSurfaceId>` `:645`; submitted paths
  in `render_frame`, each calling
  `dispatch_submission_frame_callbacks(&registration.callback_surfaces, frame_time_msec, dispatcher)`:
  direct scanout `:6637`, software-cursor fallback `:6866`, main render `:7039`;
  each `registration` has `async_flip`. `NoPresent` `:6702` passes
  `&frame_callback_surfaces`. `request_output` `:5763`.
- `state.objects: Box<IndexMap<ObjectId, Box<dyn Object>>>` with
  `try_ref_object::<T>(ObjectId)` (`src/indexmap.rs:427`) — a field disjoint
  from `state.drm`.
- `state.frame_scheduler` (`src/state.rs:1143`), `state.session_active`;
  `FrameClockStateSnapshot` (`src/scheduler/frame_clock.rs:93`); `FrameClock::update_mode`
  `:200`; `PresentFlags` `:48` (`zero_copy`, `refresh_is_constant`; literals in
  tests `:586`, `:648`, `:674`, `:695`, `:701`, `:723`, `:742`, `:829`);
  `PresentSample` `:68`.
- `src/scheduler/completion.rs:101-128`: builds `PresentSample` with
  `present_time` = `presented.present_time` or `Instant::now()` fallback
  (`:105`, `:126`).
- `src/scheduler/presentation.rs`: `PresentedSubmission` `:47` (`async_flip`),
  `complete` `:80` (uses `sanitize_present_timestamp` `:90`),
  `SanitizedPresentTimestamp` `:444`, `sanitize_present_timestamp` `:451`
  (kernel time converted in the first branch; `Instant::now()` fallbacks
  ≈`:458` and below), `sample_monotonic_now` `:474`,
  `monotonic_timestamp_to_instant` `:486`.
- timerfd model template: `src/session_store/model.rs:16-90`; registration
  `src/main.rs:370-390`; shutdown list `src/runner.rs:665-674`.
- Templates: `wp_alpha_modifier_v1.rs` (manager, tests with `display_error`,
  `closed`), `wp_tearing_control_v1.rs` (surface extension).
- Test helpers: `state_for_tests`, `test_client_and_dispatcher`,
  `insert_root_surface(state, id) -> ObjectId`, `resolved_wl_surface(state, object_id)`,
  `test_output(...)` + `state.insert_output(...)` (60 Hz) in `src/test_support.rs`;
  `WlSurface::update_output_membership(vec![out])` `wl_surface.rs:1093`;
  dispatcher helpers `src/runner.rs:318-440`
  (`test_has_queued_action::<T>(|a: &T| ...)`,
  `test_has_queued_action_for::<T, _>(id, |a: &T| ...)`).

Test surface recipe (used below as "a test surface on `out`"):
`let out = state.insert_output(test_output(BackendOutputRef::new(DrmId::from(1usize)), 1, 0, 0, 1920, 1080, "out"));`
`let object = insert_root_surface(&mut state, 5); let s = resolved_wl_surface(&state, object);`
`s.ref_mut(&mut state).update_output_membership(vec![out]);`

---

## Phase 1 — `commit_gate`: barriers, timed waits, timer, latch hooks

New `src/commit_gate.rs` (`mod commit_gate;` in `src/main.rs` between `mod color;`
and `mod config;`).

```rust
pub(crate) const FIFO_FALLBACK_SHORT: Duration = Duration::from_millis(25);
pub(crate) const FIFO_FALLBACK_LONG_MIN: Duration = Duration::from_millis(100);
const FIFO_FALLBACK_LONG_REFRESHES: u32 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FifoBarrier { pub(crate) seq: u64, pub(crate) deadline: Instant }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LatchKind { Hard, Soft }

#[derive(Debug, Default)]
pub(crate) struct CommitGate {
    barriers: BTreeMap<Resolved<WlSurfaceId>, FifoBarrier>,
    /// Surfaces whose queue head waits for a time.
    timed: BTreeMap<Resolved<WlSurfaceId>, Instant>,
    next_seq: u64,
    #[cfg(test)]
    pub(crate) test_now: Option<Instant>,
}
```

`impl CommitGate` (`pub(crate)`):

| fn | behavior |
|---|---|
| `now(&self) -> Instant` | `#[cfg(test)]` returns `test_now` when set; else `Instant::now()` |
| `has_barrier(&self, surface) -> bool` | |
| `has_any_barrier(&self) -> bool` | |
| `barrier(&self, surface) -> Option<FifoBarrier>` | |
| `barriers(&self) -> impl Iterator<Item = (Resolved<WlSurfaceId>, FifoBarrier)> + '_` | copies |
| `insert_barrier(&mut self, surface, deadline) -> u64` | `next_seq += 1`, insert/replace, return seq |
| `remove_barrier(&mut self, surface, seq) -> bool` | removes only if the seq matches |
| `shorten_barrier(&mut self, surface, seq, deadline)` | if the seq matches, `deadline = min(deadline, it)` |
| `wait_until(&mut self, surface, at)` | insert/replace in `timed` |
| `take_due(&mut self, now) -> Vec<Resolved<WlSurfaceId>>` | remove barriers with `deadline <= now` and `timed` entries `<= now`; return their surfaces, deduplicated |
| `next_deadline(&self) -> Option<Instant>` | min of both maps |
| `forget_surface(&mut self, surface)` | remove from both maps |
| `remove_client(&mut self, client: ClientId)` | remove every entry whose `surface.client_id() == client` |

Free functions:

```rust
pub(crate) fn refresh_period(refresh_millihz: u32) -> Option<Duration> {
    (refresh_millihz > 0).then(|| Duration::from_nanos(1_000_000_000_000 / u64::from(refresh_millihz)))
}

fn output_period(state: &State, output: OutputId) -> Option<Duration> {
    state.outputs.try_get(output)
        .and_then(|o| refresh_period(o.current_mode.refresh_millihz.max(0) as u32))
}

pub(crate) fn fallback_deadline(state: &State, output: Option<OutputId>, now: Instant) -> Instant {
    let long = output.filter(|_| state.session_active).and_then(|output| {
        let snapshot = state.frame_scheduler.get(&output)?;
        if snapshot.clock.mode == crate::scheduler::frame_clock::FrameClockMode::Passive {
            return None;
        }
        let period = output_period(state, output)?;
        Some((period * FIFO_FALLBACK_LONG_REFRESHES).max(FIFO_FALLBACK_LONG_MIN))
    });
    now + long.unwrap_or(FIFO_FALLBACK_SHORT)
}

/// An update with `set_barrier` was applied (the surface is grabbed by the caller).
pub(crate) fn set_barrier(state: &mut State, dispatcher: &mut Dispatcher, surface: Resolved<WlSurfaceId>, active_output: Option<OutputId>) {
    let now = state.commit_gate.now();
    let deadline = fallback_deadline(state, active_output, now);
    state.commit_gate.insert_barrier(surface, deadline);
    if let Some(output) = active_output {
        crate::drm::request_output(state, output, dispatcher);
    }
    dispatcher.dispatch(CommitGateAction::Arm);
}

pub(crate) fn wait_until(state: &mut State, dispatcher: &mut Dispatcher, surface: Resolved<WlSurfaceId>, at: Instant) {
    state.commit_gate.wait_until(surface, at);
    dispatcher.dispatch(CommitGateAction::Arm);
}

/// Called right after a frame was submitted or ended without presenting.
/// `gate` and `objects` are fields of `State` disjoint from the live `&mut Drm`.
pub(crate) fn note_latched(
    gate: &CommitGate,
    objects: &crate::indexmap::IndexMap<ObjectId, Box<dyn Object>>,
    output_id: OutputId,
    surfaces: &[Resolved<WlSurfaceId>],
    kind: LatchKind,
    dispatcher: &mut Dispatcher,
) {
    if !gate.has_any_barrier() { return; }
    let mut latched = Vec::new();
    for (surface, barrier) in gate.barriers() {
        let in_frame = surfaces.contains(&surface);
        let active = objects
            .try_ref_object::<WlSurface>(surface.object_id())
            .and_then(|s| s.active_output_id());
        let on_this_output = active == Some(output_id);
        if in_frame && (on_this_output || active.is_none()) {
            latched.push((surface, barrier.seq, kind));
        } else if on_this_output {
            latched.push((surface, barrier.seq, LatchKind::Soft)); // occluded
        }
    }
    if !latched.is_empty() {
        dispatcher.dispatch(CommitGateAction::OutputLatched { output_id, latched });
    }
}

fn on_output_latched(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
    latched: Vec<(Resolved<WlSurfaceId>, u64, LatchKind)>,
    now: Instant,
) {
    let period = output_period(state, output_id).unwrap_or(FIFO_FALLBACK_SHORT);
    for (surface, seq, kind) in latched {
        match kind {
            LatchKind::Hard => {
                if state.commit_gate.remove_barrier(surface, seq) {
                    dispatcher.dispatch_to(surface.client_id(), ClientAction::FlushCommitQueues);
                }
            }
            LatchKind::Soft => state.commit_gate.shorten_barrier(surface, seq, now + period),
        }
    }
}
```

(`state.objects` is `Box<crate::indexmap::IndexMap<ObjectId, Box<dyn Object>>>`;
pass `&state.objects` and it derefs to the parameter type. `try_ref_object` is
defined on that `IndexMap` at `src/indexmap.rs:426-430`.)

Model:

```rust
pub(crate) struct CommitGateModel { fd: TimerFd, read: Option<RingId>, stopped: bool }
pub(crate) enum CommitGateAction {
    Arm,
    Fired,
    OutputLatched { output_id: OutputId, latched: Vec<(Resolved<WlSurfaceId>, u64, LatchKind)> },
    Stop,
}
```
- `new()`: timerfd `CLOCK_MONOTONIC`, `TFD_CLOEXEC | TFD_NONBLOCK`,
  `.expect("failed to create commit gate timerfd")`, `stopped: false`.
- `fn service(&mut self, state, dispatcher)`: `let now = state.commit_gate.now();`
  each surface of `take_due(now)` → `dispatch_to(surface.client_id(), FlushCommitQueues)`;
  `next_deadline()`: `None` → `self.fd.unset()`; `Some(at)` → arm
  `Expiration::OneShot(max(at.saturating_duration_since(now), 1 µs))`; if `read` is
  `None`, dispatch one 8-byte `IoUringAction::Read` with
  `Redispatcher::to::<CommitGateModel>(|_| CommitGateAction::Fired)` (copy
  `session_store/model.rs:59-70`).
- `process`: if `self.stopped`: `Fired` → `self.read = None`; every other action
  does nothing; return. Otherwise `Arm` → `service`; `Fired` →
  `read = None; service`; `OutputLatched` →
  `on_output_latched(.., state.commit_gate.now())` then `service`; `Stop` →
  `stopped = true; unset; cancel read`. `const STOP = Some(Stop)`.

Wiring:
- `src/state.rs`: `pub(crate) commit_gate: crate::commit_gate::CommitGate`,
  init `Default::default()`.
- `src/main.rs`: `runner.add_model(Box::new(commit_gate::CommitGateModel::new()));`
  after `IdleScheduler`.
- `src/runner.rs`: `stop_loaded_singleton::<crate::commit_gate::CommitGateModel>`
  after the `IdleScheduler` line.
- `src/clients.rs` `Close`: `state.commit_gate.remove_client(self.id);`.
- `WlSurface::drop_queued_updates` and `delete_self`:
  `state.commit_gate.forget_surface(surface);`.
- `src/drm.rs`, after each submitted-path `dispatch_submission_frame_callbacks`:
  ```rust
  crate::commit_gate::note_latched(
      &state.commit_gate,
      &state.objects,
      self.output_id,
      &registration.callback_surfaces,
      if registration.async_flip { crate::commit_gate::LatchKind::Soft } else { crate::commit_gate::LatchKind::Hard },
      dispatcher,
  );
  ```
  After the `NoPresent` call: same with `&frame_callback_surfaces` and
  `LatchKind::Soft`. `registration.async_flip` is a `bool` field still readable
  at each of the three sites (it is read the same way just above them, e.g.
  `src/drm.rs:6626-6632`).

Tests (`src/commit_gate.rs`; "a test surface on `out`" from the recipe):
1. `insert_barrier_replaces_with_a_new_sequence`.
2. `fallback_without_an_output_is_short` — `fallback_deadline(&state, None, now) == now + 25 ms`.
3. `fallback_on_a_scheduled_60hz_output_is_long` — insert a `frame_scheduler`
   snapshot (`snapshot(FrameClockMode::Fixed, 60_000, false, None)`, helper in
   Phase 4 tests, defined here) for `out`: `now + 100 ms`.
   Same with `FrameClockMode::Passive`: `now + 25 ms`. Same with
   `state.session_active = false`: `now + 25 ms`. Without a snapshot: `now + 25 ms`.
4. `fallback_on_a_24hz_output_is_four_refreshes` — `refresh_millihz = 24_000`,
   Fixed snapshot: `now + 4 × 41_666_666 ns`.
5. `take_due_returns_expired_barriers_and_timed_surfaces`.
6. `next_deadline_is_the_earliest_of_both_maps`.
7. `hard_latch_clears_and_flushes` — barrier on a test surface on `out`;
   `note_latched(&gate, &state.objects, out, &[s], LatchKind::Hard, &mut d)` then
   run the queued `OutputLatched` through `on_output_latched(.., now)`: barrier
   gone and
   `d.test_has_queued_action_for::<ClientAction, _>(s.client_id(), |a: &ClientAction| matches!(a, ClientAction::FlushCommitQueues))`.
8. `soft_latch_shortens_to_one_refresh` — barrier deadline `now + 1 s`;
   `on_output_latched(state, d, out, vec![(s, seq, LatchKind::Soft)], now)`:
   deadline `== now + 16_666_666 ns`.
9. `tearing_latch_does_not_clear`.
10. `occluded_surface_on_the_output_gets_a_soft_latch` — `note_latched` with
    `surfaces = &[]`: the queued action contains `(s, seq, LatchKind::Soft)`.
11. `latch_on_another_output_keeps_the_barrier`.
12. `stale_latch_keeps_a_newer_barrier`.
13. `note_latched_dispatches_nothing_without_barriers` —
    `!d.test_has_queued_action::<CommitGateAction>(|_| true)`.
14. `stopped_model_ignores_arm_and_latch` — process `Stop`, then `Arm`: no
    `IoUringAction::Read` queued.
15. `remove_client_drops_its_entries`.

**Done when:** build and tests pass; nothing sets a barrier yet.

**Commit** (stage only this phase's files by name; message exactly):
```
Add the commit gate for fifo barriers and timed commits

New commit_gate module: per-surface fifo barriers with short and long
fallback deadlines, timed waits on a timerfd, and latch hooks called when an
output presents (hard on a normal flip, soft on a tearing one). Nothing sets
a barrier yet, so behavior is unchanged.
```

---

## Phase 2 — Constraints on `ContentUpdate` and readiness

`wl_surface.rs`:
- `Pending`: `fifo_set_barrier: bool`, `fifo_wait_barrier: bool`,
  `commit_target: Option<Instant>` (defaults `false`, `false`, `None`).
- `ContentUpdate`: same three fields; `new` sets the defaults; `capture_commit`
  moves them out of `Pending`.
- `on_commit`, synchronized branch: `update.fifo_wait_barrier = false;` before
  `merge_cached_update(update)`.
- `ContentUpdate::merge`: `fifo_set_barrier |=`, `fifo_wait_barrier |=`,
  `commit_target = self.commit_target.max(next.commit_target)` (`Option<Instant>`
  orders `None` lowest).
- `apply_content`: bind `let set_barrier = update.fifo_set_barrier;` at the
  top; after `applied_update_seq` is updated:
  ```rust
  if set_barrier {
      let this = client.resolve(self.id, state).unwrap();
      crate::commit_gate::set_barrier(state, dispatcher, this, self.active_output_id());
  }
  ```
- Setters: `set_pending_fifo_barrier`, `set_pending_fifo_wait`,
  `has_pending_commit_target`, `set_pending_commit_target(Instant)`.

`commit_queue.rs`:
- `Readiness` gains `WaitFifo` and `WaitTime { at: Instant }`.
- `top_level(state, surface)` sets `now: state.commit_gate.now()`.
- In `readiness`, after the test-hold check and before the children loop:
  ```rust
  if top.is_some() && update.fifo_wait_barrier && state.commit_gate.has_barrier(surface) {
      return Readiness::WaitFifo;
  }
  ```
  and after the children loop, before `Ready`:
  ```rust
  if let Some(t) = top {
      if let Some(target) = max_target(update) {
          let at = crate::commit_gate::ready_at_with_now(state, t.active_output, t.output_count, target, t.now);
          if at > t.now {
              return Readiness::WaitTime { at };
          }
      }
  }
  ```
  Delete the `let _ = (surface, top);` line and the `#[allow(dead_code)]` that
  `COMMIT_QUEUE_PLAN.md` Phase 9 put on `TopLevel`'s fields.
  `fn max_target(update: &ContentUpdate) -> Option<Instant>`: max of
  `update.commit_target` and `max_target` of every carried child.
- `try_apply_head`: `WaitTime { at }` → `crate::commit_gate::wait_until(state, dispatcher, surface, at)`;
  `WaitFifo` → nothing.
- `commit_gate.rs`, until Phase 4:
  `pub(crate) fn ready_at_with_now(_state: &State, _output: Option<OutputId>, _output_count: usize, target: Instant, _now: Instant) -> Instant { target }`.

Tests (`wl_surface.rs` `mod tests`; time-based tests set
`state.commit_gate.test_now = Some(t0)` first):
1. `set_barrier_in_an_applied_update_creates_a_barrier`.
2. `wait_barrier_without_a_barrier_applies_at_once`.
3. `wait_barrier_with_a_barrier_queues_until_the_barrier_clears` — then
   `remove_barrier(s, seq)` and `ClientAction::FlushCommitQueues`: applied.
4. `other_surfaces_are_not_held_by_a_fifo_wait`.
5. `wait_barrier_of_a_sync_commit_is_cleared_before_caching` — child sync commit
   with wait, child set_desync: the submitted update applies although the child
   holds a barrier.
6. `set_barrier_on_a_carried_child_sets_the_childs_barrier_on_parent_apply`.
7. `future_target_queues_with_a_timed_wait` — `test_now = t0`, target
   `t0 + 50 ms`, no output: queued; `next_deadline() == Some(t0 + 50 ms)`; set
   `test_now = Some(t0 + 50 ms)`, `take_due(t0 + 50 ms)`, `FlushCommitQueues`:
   applied.
8. `past_target_applies_at_once`.
9. `child_target_holds_the_parent_update`.
10. `merged_targets_keep_the_latest`.

**Done when:** build and tests pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Let content updates wait for a fifo barrier or a target time

ContentUpdate carries fifo set/wait flags and an optional target time, and
the queue's readiness check returns WaitFifo or WaitTime for them. A
synchronized child never waits for a barrier on its own. Nothing sets these
fields yet: the protocols come in the next commits.
```

---

## Phase 3 — `wp_fifo_manager_v1` and `wp_fifo_v1`

- Delete the stubs `{ wp_fifo_manager_v1, WpFifoManagerV1 }`,
  `{ wp_fifo_v1, WpFifoV1 }`; add `pub mod wp_fifo_manager_v1;` and
  `pub mod wp_fifo_v1;` between `pub mod wp_cursor_shape_manager_v1;` and
  `pub mod wp_fractional_scale_manager_v1;`.
- `wp_fifo_manager_v1.rs`: `WpFifoManagerV1Global` (`interface()` =
  `(WpFifoManagerV1::INTERFACE_NAME, WpFifoManagerV1::INTERFACE_VERSION)`,
  `bind` inserts `WpFifoManagerV1 { id: id.into() }`), `WpFifoManagerV1 { id }`:
  - `Destroy` → `delete_id`.
  - `GetFifo { id, surface }`:
    ```rust
    let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
    if surface.rref(state).has_fifo_object() {
        client.protocol_violation_disconnect(dispatcher, self.id.into(),
            wp_fifo_manager_v1::Error::AlreadyExists as u32, "wl_surface already has a wp_fifo_v1");
        return Ok(());
    }
    let (fifo, _) = client.insert_object(state, WpFifoV1::new(id, surface));
    surface.ref_mut(state).set_fifo_object(fifo);
    ```
- `wp_fifo_v1.rs`: `WpFifoV1 { id: WpFifoV1Id, surface: Option<Resolved<WlSurfaceId>> }`,
  `new`, `pub(crate) fn mark_surface_destroyed(&mut self)`:
  - `SetBarrier` / `WaitBarrier`: surface `None` or `try_ref_mut` `None` →
    `wp_fifo_v1::Error::SurfaceDestroyed`, `"wl_surface was destroyed"`; else
    `set_pending_fifo_barrier()` / `set_pending_fifo_wait()`.
  - `Destroy`: if the surface exists, `clear_fifo_object(this)`; `delete_id`.
  - `on_client_disconnect`: if the surface exists, `clear_fifo_object(this)`.
- `WlSurface`: `fifo_object: Option<Resolved<WpFifoV1Id>>`, `has_fifo_object`,
  `set_fifo_object`, `clear_fifo_object(object)` (only when equal),
  `fn detach_timing_objects(&mut self, state: &mut State)` (fifo: `take`, then
  `try_ref_mut(state)` → `mark_surface_destroyed()`), called in `delete_self`
  after `cleanup_extension_objects()`.
- `src/globals.rs`: `WpFifoManagerV1Global::new,` after `WpPresentationGlobal::new,`.

Tests (`wp_fifo_manager_v1.rs`; opcodes: manager `destroy` 0, `get_fifo` 1;
fifo `set_barrier` 0, `wait_barrier` 1, `destroy` 2):
1. `the_fifo_global_is_advertised_at_version_one`.
2. `get_fifo_records_the_object_on_the_surface`.
3. `a_second_get_fifo_is_already_exists` — `display_error(&d) == Some((manager_wire_id, 0))`,
   `closed(&d, &client)`.
4. `get_fifo_after_destroy_is_allowed`.
5. `set_barrier_then_commit_sets_a_barrier`.
6. `fifo_pacing_round_trip` — commit A (`set_barrier`), commit B (`set_barrier` +
   `wait_barrier`): B queued; `CommitGateModel::process(&mut state, CommitGateAction::OutputLatched { output_id: out, latched: vec![(s, seq, LatchKind::Hard)] }, &mut d)`,
   then `ClientAction::FlushCommitQueues`: B applied, a barrier with a new seq exists.
7. `destroying_the_fifo_keeps_pending_state`.
8. `set_barrier_after_surface_destroy_is_surface_destroyed` — `display_error`
   code 0 on the fifo id, `closed`.
9. `wait_barrier_after_surface_destroy_is_surface_destroyed`.
10. `destroy_after_surface_destroy_is_not_an_error` — no `display_error`,
    `delete_id` sent.

**Done when:** build and tests pass; `wayland-info` lists `wp_fifo_manager_v1` v1.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise wp_fifo_manager_v1

Clients can attach a wp_fifo_v1 to a surface: set_barrier sets a barrier
when the update applies, and wait_barrier holds the next update until the
surface's output latches a frame. Hidden surfaces fall back to a timeout,
so Vulkan FIFO clients are paced by the display instead of dropping frames.
```

---

## Phase 4 — Commit timing

### 4a. Frame clock facts

- `PresentFlags` (`frame_clock.rs:48`) gains `pub async_flip: bool` and
  `pub kernel_timestamp: bool`; every literal (`frame_clock.rs:586`, `:648`,
  `:674`, `:695`, `:701`, `:723`, `:742`, `:829`, `output_scheduler.rs:846`,
  `:974`, `completion.rs:110`) sets them; tests use
  `async_flip: false, kernel_timestamp: true`.
- `SanitizedPresentTimestamp` gains `pub kernel_timestamp: bool`: `true` only in
  the first branch of `sanitize_present_timestamp` when
  `monotonic_timestamp_to_instant` returned `Some`; `false` on every
  `Instant::now()` fallback.
- `PresentedSubmission` gains `pub kernel_timestamp: bool`, from
  `timestamp.kernel_timestamp` in `complete` (`presentation.rs:90`); other
  `PresentedSubmission` literals (tests) set `true`.
- `completion.rs:110`: `async_flip: presented.as_ref().is_some_and(|p| p.async_flip)`,
  `kernel_timestamp: presented.as_ref().is_some_and(|p| p.kernel_timestamp)`.
- `FrameClock::update_mode`: if `mode != self.mode` or (`nominal_refresh_millihz > 0`
  and `!= self.nominal_refresh_millihz`), set `self.last_present = None` and
  clear `self.present_intervals` before assigning.
  Test (`frame_clock.rs`): `mode_or_refresh_change_forgets_the_last_present`;
  `same_mode_keeps_the_last_present`.

### 4b. Time conversion (`presentation.rs`)

`sample_monotonic_now`, `monotonic_timestamp_to_instant` become `pub(crate)`; add

```rust
const FAR_FUTURE: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) fn monotonic_to_instant(sec: u64, nsec: u32) -> Instant {
    let Some((now_instant, now_sec, now_nsec)) = sample_monotonic_now() else {
        return Instant::now();
    };
    // A timestamp far ahead converts successfully (Instant can hold it), so the
    // 24 h clamp applies to the converted value too, not only to a failed
    // conversion.
    let far = now_instant + FAR_FUTURE;
    monotonic_timestamp_to_instant(now_instant, now_sec, now_nsec, sec, nsec)
        .map(|at| at.min(far))
        .unwrap_or_else(|| if sec >= now_sec { far } else { now_instant })
}
```

### 4c. Ready time (`commit_gate.rs`, replaces the Phase 2 stub)

```rust
const MAX_PREDICTION_PERIODS: u32 = 8;
const MAX_VBLANK_MARGIN: Duration = Duration::from_millis(2);

pub(crate) fn ready_at_with_now(
    state: &State,
    output: Option<OutputId>,
    output_count: usize,
    target: Instant,
    now: Instant,
) -> Instant {
    if output_count > 1 { return target; }
    let Some(snapshot) = output.and_then(|o| state.frame_scheduler.get(&o)) else { return target };
    let clock = &snapshot.clock;
    if clock.mode != crate::scheduler::frame_clock::FrameClockMode::Fixed || clock.tearing {
        return target;
    }
    let (Some(last), Some(period)) = (clock.last_present, refresh_period(clock.nominal_refresh_millihz)) else {
        return target;
    };
    if !(last.flags.refresh_is_constant && !last.flags.async_flip && last.flags.kernel_timestamp) {
        return target;
    }
    let base = last.present_time;
    if now.saturating_duration_since(base) > period * MAX_PREDICTION_PERIODS {
        return target;
    }
    let margin = (period / 4).min(MAX_VBLANK_MARGIN);
    let Some(goal) = target.checked_add(margin) else { return target };
    if goal <= base { return base; }
    let period_ns = period.as_nanos();
    let k = (goal - base).as_nanos().div_ceil(period_ns); // >= 1
    let previous_ns = u64::try_from((k - 1) * period_ns).unwrap_or(u64::MAX);
    base.checked_add(Duration::from_nanos(previous_ns))
        .and_then(|vblank| vblank.checked_add(margin))
        .unwrap_or(target)
}
```

### 4d. Objects

- Delete the stubs `{ wp_commit_timing_manager_v1, WpCommitTimingManagerV1 }`,
  `{ wp_commit_timer_v1, WpCommitTimerV1 }`; add `pub mod wp_commit_timer_v1;` and
  `pub mod wp_commit_timing_manager_v1;` between
  `pub mod wp_color_representation_surface_v1;` and `pub mod wp_cursor_shape_device_v1;`.
- `wp_commit_timing_manager_v1.rs`: global + manager like the fifo manager;
  `GetTimer { id, surface }` with `has_commit_timer_object()` →
  `wp_commit_timing_manager_v1::Error::CommitTimerExists`,
  `"wl_surface already has a wp_commit_timer_v1"`.
- `wp_commit_timer_v1.rs`: `WpCommitTimerV1 { id, surface: Option<Resolved<WlSurfaceId>> }`:
  - `SetTimestamp { tv_sec_hi, tv_sec_lo, tv_nsec }`, in order:
    1. surface `None` or gone → `Error::SurfaceDestroyed`, `"wl_surface was destroyed"`;
    2. `tv_nsec > 999_999_999 || tv_sec_hi > 0x7fff_ffff` → `Error::InvalidTimestamp`, `"invalid timestamp"`;
    3. `has_pending_commit_target()` → `Error::TimestampExists`, `"the commit already has a timestamp"`;
    4. `set_pending_commit_target(monotonic_to_instant((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo), tv_nsec))`.
  - `Destroy`, `on_client_disconnect`: like the fifo object.
- `WlSurface`: `commit_timer_object` field and `has_` / `set_` / `clear_`
  methods; `detach_timing_objects` handles it like the fifo.
- `src/globals.rs`: `WpCommitTimingManagerV1Global::new,` after `WpFifoManagerV1Global::new,`.

Tests

`presentation.rs`:
1. `monotonic_to_instant_round_trips_now` — within 1 ms.
2. `monotonic_to_instant_far_future_is_one_day` — `sec = i64::MAX as u64`:
   between 24 h − 1 s and 24 h ahead.
3. `kernel_timestamp_is_false_on_fallback` — `sanitize_present_timestamp(1, 2_000_000)`.

`commit_gate.rs` — helper
`fn snapshot(mode: FrameClockMode, millihz: u32, tearing: bool, last: Option<(Instant, PresentFlags)>) -> OutputSchedulerSnapshot`
(`FrameClock::new()`, `update_mode`, `set_tearing`, optional `notify_presented(PresentSample { present_time, sequence: 1, flags, timing: None })`;
`session_active: true`, other fields zero / `None` / `false`).
`good = PresentFlags { zero_copy: false, refresh_is_constant: true, async_flip: false, kernel_timestamp: true }`.
`P = Duration::from_nanos(16_666_666)`, `M = 2 ms`, `now = t0`, `B = t0 − 3P`; all
calls `ready_at_with_now(&state, Some(out), 1, target, t0)`:
4. `target_between_vblanks` — target `B + 5P + P/2`: goal `B + 5P + P/2 + M`,
   `k = 6` → `B + 5P + M`.
5. `target_just_before_a_vblank` — target `B + 6P − 1 ms`: goal `B + 6P + 1 ms`,
   `k = 7` → `B + 6P + M`.
6. `target_well_before_a_vblank` — target `B + 6P − 3 ms`: goal `B + 6P − 1 ms`,
   `k = 6` → `B + 5P + M`.
7. `grid_late_by_one_ms_still_not_early` — the sample says `B`, but real vblanks
   are at `B + 1 ms + kP`; target `B + 1 ms + 6P` (a real vblank): goal
   `B + 6P + 3 ms`, `k = 7` → result `B + 6P + M`. Assert the result equals
   `B + 6P + M` and that it is after the real vblank `B + 1 ms + 6P`, so the
   update cannot land before the target.
8. `target_before_last_present_is_base` — with margin `M = 2 ms`
   (`P > 8 ms`): target `B − 3 ms` (so `target + M <= B`) → `B`; target
   `B − 1 ms` (so `target + M = B + 1 ms`, `k = 1`) → `B + M` (one margin
   after the last vblank, never before it).
9. `stale_history_returns_the_target` — `B = t0 − 9P`.
10. `async_last_sample_returns_the_target`.
11. `non_kernel_timestamp_returns_the_target`.
12. `variable_refresh_returns_the_target`.
13. `tearing_returns_the_target`.
14. `two_outputs_return_the_target` (`output_count = 2`).
15. `no_present_no_snapshot_no_output_return_the_target`.
16. `a_240hz_output_uses_a_quarter_period_margin` — `P = 4_166_666 ns`,
    `m = 1_041_666 ns`, `B = t0 − P`, target `B + 2P + 1 ns`: goal
    `B + 2P + 1_041_667 ns`, `k = 3` → `B + 2P + 1_041_666 ns`.

`wp_commit_timer_v1.rs` (opcodes: manager `destroy` 0, `get_timer` 1; timer
`set_timestamp` 0, `destroy` 1):
17. `the_timing_global_is_advertised_at_version_one`.
18. `a_second_get_timer_is_commit_timer_exists`.
19. `tv_nsec_of_one_second_is_invalid_timestamp`.
20. `seconds_above_i64_max_are_invalid_timestamp` (`tv_sec_hi = 0x8000_0000`).
21. `a_second_timestamp_before_commit_is_timestamp_exists`.
22. `a_timestamp_after_commit_is_accepted`.
23. `set_timestamp_after_surface_destroy_is_surface_destroyed`.
24. `destroying_the_timer_keeps_the_pending_timestamp`.

**Done when:** build and tests pass; `wayland-info` lists
`wp_commit_timing_manager_v1` v1.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise wp_commit_timing_manager_v1

A wp_commit_timer_v1 timestamp holds an update until applying it can no
longer show it before that time. The ready time uses the predicted
presentation only when the last present has a kernel timestamp and was not
an async flip. PresentFlags gains async_flip and kernel_timestamp.
```

---

## Phase 5 — Documentation and manual check

`ARCHITECTURE.md` `## 29. Frame pacing: fifo and commit timing` (after the
commit-queue section 28): barrier lifetime (hard / soft / occluded latches,
short and long fallbacks), ready-time rule and its trust conditions, children's
targets, Xwayland, non-goals.

Manual check:
1. `vkcube` (Mesa ≥ 25.0 uses `wp_fifo_v1` for FIFO): `WAYLAND_DEBUG=1` shows
   `set_barrier` + `wait_barrier`; it runs at the output refresh rate.
2. Cover it with an opaque window: still about the refresh rate (soft latches).
   Move it to another workspace: about 40 Hz. Back: refresh rate.
3. VT switch and back: still running.
4. A Proton/DXVK game through Xwayland with vsync on: paced to refresh; other X
   windows stay responsive.
5. `weston-simple-timing` (`~/github/weston/clients/simple-timing.c`), if built:
   no frame presented before its target.

**Done when:** the section is written and the manual check passes.

**Commit** (stage only this phase's files by name; message exactly):
```
Document fifo and commit-timing frame pacing

ARCHITECTURE.md gains section 29: barrier lifetime with hard, soft and
occluded latches and their fallbacks, the ready-time rule and when it is
trusted, children's target times, Xwayland, and what is not supported.
```
