# Render Review — Milestone M3b Implementation Plan

**Summary:** Fix frame scheduling, clock budgets, timerfd arming, discard backoff, `NoPresent` throttling, VRR/post-idle cadence, `RenderAttempted` power-toggle recovery, animated software cursor scheduling, direct-scanout feedback safety, and unbounded scheduler/cursor memory leaks across `src/scheduler/`, `src/drm.rs`, `src/drm/output_pipeline.rs`, `src/wayland_objects/wl_surface.rs`, `src/clients.rs`, and `src/cursor.rs`.

**Prerequisites:**
- Branch `render-review` at Milestone M3a HEAD (`32e76c2` or later).
- Worktree: `/home/sebastien/travaux/tema/.claude/worktrees/render-review`.
- Baseline checks green: `cargo fmt -- --check`, `cargo check --bins`, `cargo test` (`3,048 + 30` passing).

**Read first:**
- `RENDER_REVIEW_DESIGN.md` — §4 (Scheduler, Frame Clock & Client Lifecycle) and Milestone M3b.
- `RENDER_REVIEW/5-scheduling-cursor.md` — findings `#1`, `#2`, `#5`, `#8`, `#9`, `#10`, `#14`, `#16a`, `#16b`, `#16e`, `#16f`, `#16g`.
- `src/scheduler/output_scheduler.rs` — full file (1,155 lines).
- `src/scheduler/frame_clock.rs` — full file (931 lines).
- `src/scheduler/completion.rs` — full file (235 lines).
- `src/scheduler/mod.rs`, `src/scheduler/presentation.rs` (`1-230`), `src/scheduler/idle_scheduler.rs` (`45-135`).
- `src/drm.rs` — `note_tearing_submission` (`1948`), `OutputSubmission` (`1981`), `build_submission` (`2089`), `submit_render_buffer` / `submit_direct_scanout` (`4450-5290`), `DrmOutputModel::render_frame` (`8200-8650`), `handle_flip_complete` (`9130-9210`).
- `src/drm/output_pipeline.rs` (`195-240`, `537-552`).
- `src/wayland_objects/wl_surface.rs` (`4640-4670`, `4860-4885`), `src/clients.rs` (`4840-4865`), `src/cursor.rs` (`245-265`, `415-445`).

**What it is, and what it is not:**
- **In scope:** `5-#1`, `5-#2`, `5-#5`, `5-#8`, `5-#9`, `5-#10`, `5-#14`, `5-#16a/b/e/f/g`.
- **Out of scope:** Refcounted output-independent buffer release, per-output frame callbacks, and lock-screen cursor (M3c); partial damage tracking (M4a); animation `target_present` sampling (M7).

**Decisions this plan relies on:**
- Per `RENDER_REVIEW_DESIGN.md` §4:
  - One-shot timerfd expirations clamp past-due deadlines to a 1 ns floor (`5-#8`) before or alongside the commit-cost budget fix (`5-#5`).
  - `NoPresent` pacing (`5-#1`) MUST NOT overwrite `FrameClock::last_present` so `src/commit_gate.rs` keeps its real kernel vblank grid (`last.flags.kernel_timestamp`).
  - `OutputSchedulerAction::Restored` remains idempotent when `self.session_active == true` (never scheduling an extra `ModeChange` frame, preserving existing idempotency tests), while unblocking any stale `blocked_on_pipeline` when the DRM pipeline is idle.

**Versions:** No new crate dependencies.

**Dependency Graph & File Touch Map:**
```text
  M3b-P1 (5-#8 timerfd 1ns floor + 5-#5 decaying true commit-cost budget)
     │   Files: output_scheduler.rs, frame_clock.rs, completion.rs, drm.rs, output_pipeline.rs
     ▼
  M3b-P2 (5-#1 NoPresent pacing + 5-#14 VRR/post-idle cadence + 5-#2 discard backoff)
     │   Files: frame_clock.rs, output_scheduler.rs
     ▼
  M3b-P3 (5-#9 RenderAttemptOutcome/power recovery + 5-#10 animation_wakeup + 5-#16e/f)
         Files: scheduler/mod.rs, output_scheduler.rs, drm.rs

  M3b-P4 (5-#16a presentation sequence pruning + 5-#16b IdleScheduler::fired cfg(test) + 5-#16g cursor Box::leak)
         Files: presentation.rs, wl_surface.rs, clients.rs, idle_scheduler.rs, cursor.rs
         (Disjoint from P1–P3; can run sequentially after P3 or in parallel)
```

---

## Phase M3b-P1: Timerfd 1 ns Floor & Decaying True Commit-Cost Budget (`5-#8`, `5-#5`)

**Goal:** Ensure past-due deadlines arm `timerfd` with a 1 ns floor instead of disarming it with `Duration::ZERO`, and measure true decaying KMS commit cost (separate from vblank slack and without double-counting render time) with lead-time clamping for high-refresh displays.

**Edit:**
- `src/scheduler/output_scheduler.rs`
- `src/scheduler/frame_clock.rs`
- `src/scheduler/completion.rs`
- `src/drm.rs`
- `src/drm/output_pipeline.rs`

**Contracts:**

1. **Timerfd 1 ns floor (`src/scheduler/output_scheduler.rs`):**
```rust
const MIN_TIMER_ARM_DURATION: Duration = Duration::from_nanos(1);

fn one_shot_expiration(deadline: Instant, now: Instant) -> Expiration {
    Expiration::OneShot(
        deadline
            .saturating_duration_since(now)
            .max(MIN_TIMER_ARM_DURATION)
            .into(),
    )
}
```
- In `OutputScheduler::arm_from_clock`:
  - Replace both `if deadline <= now { Duration::ZERO } else { deadline.duration_since(now) }` blocks with `one_shot_expiration(deadline, Instant::now())`.
  - In the non-blocked (`!self.blocked_on_pipeline`) branch, **first** check `if !self.session_active { let _ = self.set_expiration(None); return; }` so a pending immediate deadline in `Passive` mode while VT-switched away or disarmed NEVER arms a 1 ns busy-loop!
  - When there is no deadline (`None` in the non-blocked branch), disarm cleanly via `let _ = self.set_expiration(None); return;` (do not pass `Duration::ZERO` as an "arm" value).
  - When a deadline IS armed, call `self.timer_fd.set(expiration, TimerSetTimeFlags::empty())` and `self.dispatch_read(dispatcher)`.

2. **True commit duration plumbing (`src/drm.rs`, `src/drm/output_pipeline.rs`, `src/scheduler/completion.rs`, `src/scheduler/frame_clock.rs`):**
- Add `pub commit_duration: Duration` to:
  - `OutputSubmission` (`src/drm.rs:1979`)
  - `TimelineCompletedSubmission` (`src/scheduler/completion.rs:31`)
  - `PresentTiming` (`src/scheduler/frame_clock.rs:64`, keeping `pub submit_to_present: Option<Duration>` as telemetry)
- Add `commit_duration: Duration` parameter to `OutputPipeline::build_submission` (`src/drm/output_pipeline.rs`) and `DrmOutput::build_submission` (`src/drm.rs`).
- Measurement at all 4 submission paths in `src/drm.rs`:
  - **`submit_render_buffer` async path:** capture `let commit_started_at = Instant::now();` immediately before `self.commit_async_primary_plane(...)`; on `Ok`: `submitted_at = Instant::now()`, `render_submit_duration = commit_started_at.saturating_duration_since(render_started_at)`, `commit_duration = submitted_at.saturating_duration_since(commit_started_at)`.
  - **`submit_render_buffer` sync attempt loop:** capture `let commit_started_at = Instant::now();` inside the loop immediately before `self.fd.atomic_commit_tagged(...)`; on `Ok`: `submitted_at = Instant::now()`, `render_submit_duration = commit_started_at.saturating_duration_since(render_started_at)`, `commit_duration = submitted_at.saturating_duration_since(commit_started_at)`.
  - **`submit_direct_scanout` async & sync paths:** capture `let commit_started_at = Instant::now();` immediately before `commit_async_primary_plane(...)` / `self.fd.atomic_commit_tagged(...)`; on `Ok`: `submitted_at = Instant::now()`, `render_submit_duration = Duration::ZERO`, `commit_duration = submitted_at.saturating_duration_since(commit_started_at)`. Rename unused `render_started_at` parameter on `Drm::submit_direct_scanout` in `src/drm.rs` to `_render_started_at` (leaving `src/drm/kms_submit.rs` untouched) so no unused-variable warning is emitted.
- Forward `commit_duration` in `DrmOutputModel::handle_flip_complete` into `TimelineCompletedSubmission`, and in `complete_frame_for_timeline` (`src/scheduler/completion.rs:116`) into `PresentTiming { ..., commit_duration: completed_submission.commit_duration, submit_to_present: ... }`.

3. **Decaying envelope & lead-time clamping (`src/scheduler/frame_clock.rs`):**
- Feed `timing.commit_duration` (NOT `timing.submit_to_present`) into `composited_submit_history` / `direct_scanout_submit_history` inside `FrameClock::notify_presented` (`frame_clock.rs:241-263`).
- Replace `RollingDurationHistory`'s monotonic 64-sample max with a fast-attack, slow-decay envelope:
  ```rust
  #[derive(Clone, Debug)]
  struct RollingDurationHistory {
      envelope: Option<Duration>,
  }

  impl RollingDurationHistory {
      fn new() -> Self {
          Self { envelope: None }
      }

      fn push(&mut self, duration: Duration) {
          self.envelope = Some(match self.envelope {
              None => duration,
              Some(current) if duration >= current => duration,
              Some(current) => {
                  // Slow 1/16th decay toward the lower sample so one-off spikes subside.
                  let decayed_ns = (current.as_nanos().saturating_mul(15)
                      .saturating_add(duration.as_nanos()))
                      / 16;
                  Duration::from_nanos(u64::try_from(decayed_ns).unwrap_or(u64::MAX))
              }
          });
      }

      fn budget(&self, default: Duration) -> Duration {
          self.envelope.unwrap_or(default)
      }
  }
  ```
  (Remove unused `SHORT_BUDGET_WINDOW` and `LONG_BUDGET_WINDOW` constants.)
- Add helper methods on `FrameClock` (reused in M3b-P2):
  ```rust
  fn max_lead_for_cadence(cadence: Duration) -> Duration {
      if cadence > Duration::from_millis(2) {
          cadence.saturating_sub(Duration::from_millis(1))
      } else {
          Duration::from_nanos((cadence.as_nanos() * 3 / 4) as u64)
      }
  }

  fn clamped_submit_lead(&self, cadence: Duration) -> Duration {
      (self.submit_budget + self.safety_margin).min(Self::max_lead_for_cadence(cadence))
  }

  fn clamped_render_lead(&self, cadence: Duration) -> Duration {
      (self.render_budget + self.submit_budget + self.safety_margin)
          .min(Self::max_lead_for_cadence(cadence))
  }
  ```
- In `FrameClock::recompute_targets` (`frame_clock.rs:446-455`), clamp lead times so total lead time never exceeds the available frame interval on high-refresh (e.g. 240Hz/360Hz) displays:
  ```rust
  let submit_lead = self.clamped_submit_lead(cadence);
  let render_lead = self.clamped_render_lead(cadence);
  let latest_submit_or_commit = target_present.checked_sub(submit_lead).unwrap_or(now);
  let latest_render_start = target_present.checked_sub(render_lead).unwrap_or(now);
  ```

**Steps:**
1. Update `src/scheduler/output_scheduler.rs` with `MIN_TIMER_ARM_DURATION`, `one_shot_expiration`, `!self.session_active` disarm guard, and clean `None` disarming in `arm_from_clock`.
2. Add `commit_duration: Duration` to `OutputSubmission`, `OutputPipeline::build_submission`, `DrmOutput::build_submission`, `TimelineCompletedSubmission`, and `PresentTiming`, and wire measurement at all 4 commit sites in `src/drm.rs` and in `handle_flip_complete` / `complete_frame_for_timeline`. Update existing test literals (`src/drm/output_pipeline.rs:537-552`, `src/scheduler/completion.rs:205`, `src/scheduler/frame_clock.rs:710`).
3. Update `RollingDurationHistory`, `FrameClock::notify_presented`, and `FrameClock::recompute_targets` lead-time clamping in `src/scheduler/frame_clock.rs`.

**Tests:**
- `src/scheduler/output_scheduler.rs`:
  - `past_due_deadline_arms_timerfd_with_one_ns_floor`:
    1. Asserts `one_shot_expiration(now - Duration::from_millis(10), now) == Expiration::OneShot(MIN_TIMER_ARM_DURATION.into())`.
    2. Sets `blocked_on_pipeline = true` with `flip_watchdog_deadline = Some(Instant::now() - Duration::from_millis(10))`, calls `arm_from_clock`, waits briefly (e.g. `nix::poll` with 50ms timeout on `scheduler.timer_fd.as_fd()`), and asserts a non-blocking 8-byte `read` on `scheduler.timer_fd` succeeds with expiration count `>= 1` (proving the kernel actually armed and fired the timerfd rather than disarming it with `0ns`!).
  - `inactive_session_disarms_timerfd_even_with_immediate_pending_work`: sets `session_active = false`, `clock.request_frame(RequestFrameReason::Explicit)`, calls `arm_from_clock`, and asserts `scheduler.timer_fd.get().ok().flatten().is_none()` (disarmed, never 1 ns busy-looping).
- `src/scheduler/frame_clock.rs`:
  - Update `measured_histories_raise_budgets` to pass `commit_duration: Duration::from_millis(3)` (and `submit_to_present: Some(Duration::from_millis(15))`), asserting `submit_budget == Duration::from_millis(3)` (proving vblank slack `submit_to_present` does NOT inflate `submit_budget`!).
  - `budget_envelope_decays_after_one_off_spike`: pushes a 10 ms spike then 32 samples of 1 ms, asserting `submit_budget` rises immediately to 10 ms and decays below 3 ms after quiet frames.
  - `high_refresh_240hz_lead_time_clamps_below_interval`: 240Hz `Fixed` mode (`4.17 ms` interval) with default 5 ms total budget, after `notify_presented(base)` + `request_frame(Damage)`, asserts `decide(base).disposition` is `WaitUntil(deadline)` with `deadline > base` (does not collapse to `RenderNow`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- scheduler::`

**Commit:** `Clamp past-due scheduler timerfd to 1ns and use decaying commit-cost budgets`

---

## Phase M3b-P2: `NoPresent` Pacing, VRR/Post-Idle Cadence & Exponential Discard Backoff (`5-#1`, `5-#2`, `5-#14`)

**Goal:** Pace `NoPresent` callbacks to the output's cadence without disturbing kernel `last_present`, fix VRR cadence and post-idle `MissedTarget` accounting, and apply exponential backoff to `Discarded` frame retries.

**Edit:**
- `src/scheduler/frame_clock.rs`
- `src/scheduler/output_scheduler.rs`

**Contracts:**

1. **`FrameClock` pacing, bootstrap, VRR & idle-gap state (`src/scheduler/frame_clock.rs`):**
- Add private fields on `FrameClock` (initialized to `None` / `false`):
  - `work_requested_at: Option<Instant>`: set via `self.work_requested_at.get_or_insert(Instant::now())` in `request_frame` (and cleared in `consume_pending_work()`).
  - `no_present_until: Option<Instant>`: set by `notify_no_present(now)`, cleared in `notify_presented`, `update_mode` (on mode/refresh change), and once `now >= until`. Does **NOT** touch `self.last_present` (preserving `commit_gate.rs`!).
  - `target_is_ready_now: bool`: set in `recompute_targets()` when bootstrap (`last_present.is_none()`) or post-idle VRR wakeup (`req_now >= earliest_base + min_interval`) means the output can present immediately without counting as `MissedTarget`.
- Add `FrameClock::nominal_interval(&self) -> Duration` as `pub(super) fn nominal_interval(&self) -> Duration` (used by `OutputScheduler` backoff formula).
- Add `pub fn notify_no_present(&mut self, now: Instant)` on `FrameClock`:
  - Computes next pacing boundary `until` strictly `> now`:
    - If `matches!(self.mode, FrameClockMode::Fixed)` and `let Some(last) = self.last_present`:
      ```rust
      let interval = self.nominal_interval();
      let render_lead = self.clamped_render_lead(interval);
      let next_vblank = if last.present_time > now {
          last.present_time
      } else {
          let step_ns = interval.as_nanos().max(1);
          let elapsed_ns = now.duration_since(last.present_time).as_nanos();
          let steps = (elapsed_ns / step_ns) + 1;
          let advance = Duration::from_nanos(
              u64::try_from(steps.saturating_mul(step_ns)).unwrap_or(u64::MAX),
          );
          last.present_time.checked_add(advance).unwrap_or(now + interval)
      };
      let first_render_start = next_vblank.checked_sub(render_lead).unwrap_or(next_vblank);
      let until = if first_render_start > now {
          first_render_start
      } else {
          next_vblank
              .checked_add(interval)
              .and_then(|v| v.checked_sub(render_lead))
              .unwrap_or(now + interval)
      };
      ```
    - Otherwise (`Variable`, `Passive`, or `Fixed` without `last_present`): `let until = now + self.default_cadence();`.
  - Stores `self.no_present_until = Some(until)` and calls `self.recompute_targets_at(now)`.
- In `FrameClock::default_cadence(&self) -> Duration`:
  - For `FrameClockMode::Variable`: return `self.vrr.map(|vrr| refresh_interval(vrr.max_refresh_millihz)).unwrap_or_else(|| self.nominal_interval())` (minimum VRR interval, NEVER `recent_present_interval_hint()`!).
  - Remove the now-unused `recent_present_interval_hint`, `present_intervals`, `push_present_interval`, `PRESENT_HISTORY_LIMIT`, and `std::collections::VecDeque` import so `src/scheduler/frame_clock.rs` has zero dead-code warnings.
- Split `recompute_targets(&mut self)` into `fn recompute_targets_at(&mut self, now: Instant)` (with `fn recompute_targets(&mut self) { self.recompute_targets_at(Instant::now()); }`), and have `decide(&mut self, now: Instant)` call `self.recompute_targets_at(now)` so synthetic `now` values in tests and runtime always evaluate `no_present_until` and targets against the same `now`!
- In `FrameClock::recompute_targets_at(&mut self, now: Instant)`:
  - Reset `self.target_is_ready_now = false;`.
  - If `!self.pending_work`, clear targets and return.
  - **NoPresent cooldown check:** if `let Some(cooldown) = self.no_present_until`:
    - If `now >= cooldown` or `self.timing_hints.allow_immediate` or `self.timing_hints.wants_low_latency`:
      - Clear `self.no_present_until = None;`.
      - If `now >= cooldown`: advance `self.work_requested_at = Some(self.work_requested_at.map_or(now, |req| max_instant(req, cooldown)));` so a commit that arrived during the `NoPresent` cooldown never keeps an old `work_requested_at` that snaps to a past vblank and triggers a false `MissedTarget`!
    - Else (still inside `NoPresent` cooldown, including tearing mode!): set `self.next_target_present = Some(cooldown); self.latest_render_start = Some(cooldown); self.latest_submit_or_commit = Some(cooldown); return;`.
  - Let `req_now = self.work_requested_at.unwrap_or(now);`.
  - **Tearing:** if `self.tearing`: `next_target_present = Some(now)`, `latest_render_start = Some(now)`, `latest_submit_or_commit = Some(now)`, `return;`.
  - **Passive:** unchanged.
  - **Bootstrap (`self.last_present.is_none()`):** set `self.target_is_ready_now = true;`, `target_present = req_now`, `latest_render_start = req_now`, `latest_submit_or_commit = req_now`, `return;`.
  - **Active (`Fixed` / `Variable` with `last_present`):**
    - `earliest_base = self.last_present.unwrap().present_time`.
    - `cadence = self.timing_hints.cadence_hint.unwrap_or_else(|| self.default_cadence())`.
    - Compute base `mut target_present`:
      - If `self.timing_hints.allow_immediate || self.timing_hints.wants_low_latency`: `now` (as today).
      - Else if `matches!(self.mode, FrameClockMode::Fixed)`:
        - `let raw = earliest_base.checked_add(cadence).unwrap_or(req_now);`
        - If `raw <= req_now` (waking from an idle gap!): snap forward along `cadence` grid:
          ```rust
          let step_ns = cadence.as_nanos().max(1);
          let elapsed_ns = req_now.saturating_duration_since(earliest_base).as_nanos();
          let steps = (elapsed_ns / step_ns) + 1;
          let advance = Duration::from_nanos(u64::try_from(steps.saturating_mul(step_ns)).unwrap_or(u64::MAX));
          earliest_base.checked_add(advance).unwrap_or(req_now)
          ```
        - Else: `raw`. (Note: when `request_frame` was called near `base` as in `missed_target_widens_budget_and_reports_miss_amount`, `raw > req_now` so `target_present = base + cadence`, and `decide(base + 50ms)` still genuinely detects `MissedTarget`!)
      - Else (`FrameClockMode::Variable`): `earliest_base.checked_add(cadence).unwrap_or(req_now)`.
    - Apply `min_next_present` / `max_next_present` hints for **both** `Fixed` and `Variable` (preserving existing behavior):
      ```rust
      if let Some(min_next_present) = self.timing_hints.min_next_present {
          target_present = max_instant(target_present, min_next_present);
      }
      if let Some(max_next_present) = self.timing_hints.max_next_present {
          target_present = target_present.min(max_next_present);
      }
      ```
    - If `matches!(self.mode, FrameClockMode::Variable) && self.vrr_enabled`:
      - If `let Some(vrr) = self.vrr`:
        - `lower_bound = earliest_base + refresh_interval(vrr.max_refresh_millihz)`
        - `upper_bound = max_instant(earliest_base + refresh_interval(vrr.min_refresh_millihz), req_now)` (never clamps backwards into the past after an idle gap!)
        - `target_present = max_instant(target_present, lower_bound).min(upper_bound)`
        - If `req_now >= lower_bound && self.timing_hints.min_next_present.is_none_or(|m| req_now >= m)`:
          - The VRR panel has been idle longer than its minimum frame interval and can present immediately! Set `self.target_is_ready_now = true;` and `target_present = req_now`.
    - Compute `latest_submit_or_commit` and `latest_render_start` using `clamped_submit_lead(cadence)` and `clamped_render_lead(cadence)` from `M3b-P1`.
- In `FrameClock::decide(&mut self, now: Instant)`:
  - Calls `self.recompute_targets_at(now);`.
  - When `let Some(cooldown) = self.no_present_until` and `now < cooldown` (and `!allow_immediate && !wants_low_latency`): return `ClockDisposition::WaitUntil(cooldown)` (even when `self.tearing` is `true`, so tearing `NoPresent` cannot busy-loop!).
  - When `self.target_is_ready_now`: return `ClockDisposition::RenderNow` (so bootstrap frame #1 and VRR post-idle wakeups never falsely trigger `MissedTarget`!).

2. **Exponential discard backoff (`src/scheduler/output_scheduler.rs`):**
- Add private fields on `OutputScheduler` (do NOT change `OutputSchedulerSnapshot`):
  - `consecutive_discards: u32` (default `0`)
  - `retry_backoff_until: Option<Instant>` (default `None`)
- Helper:
  ```rust
  const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(1);
  const MIN_RETRY_BACKOFF_BASE: Duration = Duration::from_millis(8);

  fn retry_backoff_delay(nominal_interval: Duration, consecutive_discards: u32) -> Duration {
      let base = nominal_interval.max(MIN_RETRY_BACKOFF_BASE);
      let shift = consecutive_discards.saturating_sub(1).min(7);
      base.saturating_mul(1u32 << shift).min(MAX_RETRY_BACKOFF)
  }
  ```
- On `OutputScheduler::on_frame_completed`:
  - `Presented(_)`: clear `self.consecutive_discards = 0; self.retry_backoff_until = None;`.
  - `NoPresent`: clear `self.consecutive_discards = 0; self.retry_backoff_until = None;` and call `self.clock.notify_no_present(Instant::now())`.
  - `Discarded`: increment `self.discarded_frames` and `self.consecutive_discards`. If `self.session_active`, compute `delay = retry_backoff_delay(self.clock.nominal_interval(), self.consecutive_discards)`, set `self.retry_backoff_until = Some(Instant::now() + delay)`, and call `self.clock.request_frame(RequestFrameReason::RetryAfterPresent)`.
- Clear `self.consecutive_discards = 0; self.retry_backoff_until = None;` in `disarm_clock()` and in `OutputSchedulerAction::Restored`.
- In `try_dispatch_render`: clear expired backoff (`if self.retry_backoff_until.is_some_and(|until| Instant::now() >= until) { self.retry_backoff_until = None; }`) and add `|| self.retry_backoff_until.is_some()` to the early-return guard.
- In `arm_from_clock`: when `!self.blocked_on_pipeline && self.session_active`: clear expired `retry_backoff_until` first (`if self.retry_backoff_until.is_some_and(|until| Instant::now() >= until) { self.retry_backoff_until = None; }`), then if `let Some(until) = self.retry_backoff_until`, arm timerfd to `one_shot_expiration(until, Instant::now())`; else arm from `self.clock.next_deadline()`.
- In `OutputSchedulerAction::Fired`: if `self.retry_backoff_until.is_some_and(|until| Instant::now() >= until)`, set `self.retry_backoff_until = None;` before calling `try_dispatch_render` + `arm_from_clock`.

**Steps:**
1. Update `src/scheduler/frame_clock.rs` per Contract 1 (`notify_no_present`, `default_cadence` for VRR, `work_requested_at` idle-gap handling, `target_is_ready_now`, `no_present_until` cooldown).
2. Update `src/scheduler/output_scheduler.rs` per Contract 2 (`NoPresent` calling `notify_no_present`, exponential discard backoff, resets on `Presented`/`NoPresent`/`Disarm`/`Restored`).

**Tests:**
- `src/scheduler/frame_clock.rs`:
  - `no_present_paces_next_damage_without_overwriting_last_present`: sets `let base = Instant::now(); let now = base;`, calls `notify_presented(base)` (with `kernel_timestamp: true`), then `notify_no_present(now)`, then `request_frame(Damage)`, asserting:
    1. `decide(now).disposition` is `WaitUntil(until)` with `until > now` AND `clock.snapshot().last_present.unwrap().present_time == base` (unchanged!).
    2. When `decide(until)` is called at cooldown expiry, disposition is `RenderNow` and `clock.snapshot().missed_frames == 0` (proving `work_requested_at` advances cleanly without false `MissedTarget`!).
  - `vrr_uses_min_interval_and_post_idle_wakeup_is_not_missed_target`: 48–144Hz VRR:
    1. Presents two frames 20 ms apart (`base1`, `base2 = base1 + 20ms`), then calls `request_frame(Damage)` and `decide(base2)` asserting `target_present == Some(base2 + refresh_interval(144_000))` (uses VRR min interval, NOT previous 20 ms interval!).
    2. After a 100 ms idle gap (e.g. `base = Instant::now() - Duration::from_millis(100)`), calls `request_frame(Damage)` and `decide(Instant::now())`, asserting `RenderNow` and `missed_frames == 0`.
  - `fixed_mode_post_idle_wakeup_snaps_forward_without_missed_target`: captures `let now = Instant::now();`, 60Hz `Fixed`, presents at `now - Duration::from_millis(200)`, calls `request_frame(Damage)` and `decide(now)`, asserting `missed_frames == 0` and `target_present > Some(now)`.
- `src/scheduler/output_scheduler.rs`:
  - `discarded_frames_apply_exponential_retry_backoff_and_reset_on_present`: verifies `retry_backoff_delay` grows `1x -> 2x -> 4x -> ... -> capped 1s`, that `FrameCompleted(Discarded)` does NOT immediately dispatch `DrmAction::RenderFrame` and arms `timer_fd`, and that `Restored` / `Presented` resets backoff.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- scheduler:: commit_gate`

**Commit:** `Pace NoPresent frames, fix VRR/post-idle cadence, and add exponential discard backoff`

---

## Phase M3b-P3: `RenderAttemptOutcome` Recovery, `animation_wakeup` & Direct-Scanout Feedback Safety (`5-#9`, `5-#10`, `5-#16e`, `5-#16f`)

**Goal:** Eliminate scheduler wedges on `RenderAttempted` / power-toggle races, move delayed animation wakeups off `FrameClock::timing_hints` onto a dedicated `animation_wakeup` timer (and re-arm animated cursors on `NoPresent`), prevent direct-scanout failure from silently dropping presentation feedbacks, and demote tearing toggle logs to `debug`.

**Edit:**
- `src/scheduler/mod.rs`
- `src/scheduler/output_scheduler.rs`
- `src/drm.rs`

**Contracts:**

1. **`RenderAttemptOutcome` & power-toggle recovery (`5-#9`):**
- In `src/scheduler/output_scheduler.rs` (and re-export in `src/scheduler/mod.rs`):
  ```rust
  #[derive(Clone, Copy, Debug, Eq, PartialEq)]
  pub enum RenderAttemptOutcome {
      Started,
      /// The DRM output pipeline already has a flip in flight (`WaitingForFlip`).
      PipelineBusy,
      /// Session inactive, output unlit/powered off, missing CRTC, or commits stopped.
      OutputUnavailable,
  }
  ```
- Change `OutputSchedulerAction::RenderAttempted { started: bool }` -> `OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome }`.
- In `OutputScheduler::on_render_attempted(&mut self, dispatcher: &mut Dispatcher, outcome: RenderAttemptOutcome)`:
  ```rust
  const FALLBACK_PIPELINE_WATCHDOG: Duration = Duration::from_secs(2);

  fn on_render_attempted(&mut self, dispatcher: &mut Dispatcher, outcome: RenderAttemptOutcome) {
      self.render_dispatched = false;
      match outcome {
          RenderAttemptOutcome::Started => {
              self.blocked_on_pipeline = false;
              self.flip_watchdog_deadline = None;
              self.clock.consume_pending_work();
              self.arm_from_clock(dispatcher);
          }
          RenderAttemptOutcome::PipelineBusy => {
              self.blocked_on_pipeline = true;
              if self.flip_watchdog_deadline.is_none() {
                  self.flip_watchdog_deadline = Some(Instant::now() + FALLBACK_PIPELINE_WATCHDOG);
              }
              self.arm_from_clock(dispatcher);
          }
          RenderAttemptOutcome::OutputUnavailable => {
              // Do NOT set blocked_on_pipeline = true when no flip is in flight, and
              // unconditionally disarm timerfd so pending_work cannot spin at 1ns while
              // waiting for Restored / ModeUpdated / Arm / RequestFrame.
              let _ = self.set_expiration(None);
          }
      }
  }
  ```
- In `OutputSchedulerAction::Restored` (`output_scheduler.rs:504-507`):
  - Reset `self.consecutive_discards = 0; self.retry_backoff_until = None;`.
  - Set `self.restore_confirmed = true;`.
  - If `!self.session_active`: call `self.maybe_resume_after_restore(state, dispatcher);` (existing path, requests one `ModeChange`).
  - Else (`self.session_active` is already `true`):
    - Check if `self.blocked_on_pipeline` is stale via `let waiting_for_flip = state.output_crtc_id(self.output_id).is_some_and(|crtc| state.drm.try_get(self.drm_id).is_some_and(|drm| drm.output_is_waiting_for_flip(crtc)));`. Track `let cleared_stale_block = self.blocked_on_pipeline && !waiting_for_flip;`; if `cleared_stale_block`, clear `self.blocked_on_pipeline = false; self.flip_watchdog_deadline = None;`.
    - If `!dispatcher.shutdown_requested() && state.session_active && state.output_wants_crtc(self.output_id) && (cleared_stale_block || self.clock.pending_work())` (note: does NOT call `request_frame(ModeChange)`, preserving all 3 `Restored` idempotency tests!): call `self.sync_mode_from_state(state); self.try_dispatch_render(dispatcher); self.arm_from_clock(dispatcher);`.
- Expose `pub(crate) fn output_is_waiting_for_flip(&self, drm_crtc_id: u32) -> bool { self.output(drm_crtc_id).is_some_and(|output| output.pipeline.is_waiting_for_flip()) }` on `Drm` in `src/drm.rs`.
- In `DrmOutputModel::render_frame` (`src/drm.rs:8200-8245`):
  - `!state.session_active` -> `RenderAttempted { outcome: RenderAttemptOutcome::OutputUnavailable }`
  - `!output_lit(...)` -> `RenderAttempted { outcome: RenderAttemptOutcome::OutputUnavailable }`
  - `let Some(drm_crtc_id) = state.output_crtc_id(self.output_id) else { dispatcher.dispatch_to(output_scheduler_id(self.output_id), OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::OutputUnavailable }); return; };`
  - `!ready` (`begin_render` returned `false`): check `let waiting_for_flip = state.drm.try_get(self.drm_id).is_some_and(|d| d.output_is_waiting_for_flip(drm_crtc_id));` -> dispatch `PipelineBusy` if `waiting_for_flip`, else `OutputUnavailable`.
  - `ready` -> `RenderAttempted { outcome: RenderAttemptOutcome::Started }`.

2. **Dedicated `animation_wakeup` timer & `NoPresent` animated cursor rescheduling (`5-#10`):**
- Add private field `animation_wakeup: Option<Instant>` (default `None`) on `OutputScheduler`.
- Clear `self.animation_wakeup = None;` in `disarm_clock()` and `OutputSchedulerAction::Stop`.
- Rewrite `OutputScheduler::schedule_animation(&mut self, state: &State, dispatcher: &mut Dispatcher, delay_msec: Option<u32>)`:
  - Remove the now-unused `TimingHints` import at `src/scheduler/output_scheduler.rs:18`.
  - If `!self.session_active` or `delay_msec` is `None`, return early.
  - `self.sync_mode_from_state(state);`
  - Compute `let delay = Duration::from_millis(u64::from(delay_msec).max(1));` and `let wakeup = Instant::now() + delay;`.
  - Set `self.animation_wakeup = Some(self.animation_wakeup.map_or(wakeup, |prev| prev.min(wakeup)));` (NEVER touching `FrameClock::timing_hints.min_next_present`, so real client `Damage` updates are never stalled by a 100ms cursor delay!).
  - Call `self.arm_from_clock(dispatcher);`.
- In `OutputScheduler::arm_from_clock`:
  - When `!self.blocked_on_pipeline && self.retry_backoff_until.is_none()`:
    - Pick `let next_deadline = match (self.clock.next_deadline(), self.animation_wakeup) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) };`.
    - Arm timerfd with `one_shot_expiration(deadline, Instant::now())` if `Some(deadline)`, else `let _ = self.set_expiration(None); return;`.
- In `OutputSchedulerAction::Fired`:
  - In the `else` branch (not watchdog timeout):
    - Clear `retry_backoff_until` if due (`Instant::now() >= until`).
    - If `self.animation_wakeup.is_some_and(|at| Instant::now() >= at)`: set `self.animation_wakeup = None;` and call `self.clock.request_frame(RequestFrameReason::Animation);`.
    - Call `self.try_dispatch_render(dispatcher); self.arm_from_clock(dispatcher);`.
- In `src/drm.rs` (`NoPresent` path in `render_frame`, around line `8514`):
  - If `cursor_animation_delay_msec.is_some()`, dispatch `OutputSchedulerAction::ScheduleAnimation { delay_msec: cursor_animation_delay_msec }` to `output_scheduler_id(self.output_id)` so animated software cursors never die after a `NoPresent` tick!

3. **Direct-scanout fallback feedback safety & tearing log level (`5-#16e`, `5-#16f`, `src/drm.rs`):**
- In `DrmOutputModel::render_frame`:
  - Right after direct-scanout `Err` (currently `if !software_cursor_items.is_empty()`): change condition to `if !software_cursor_items.is_empty() || submitted_cursor` so `build_frame_plan(..., None, protected)` runs with `cursor_plane = None` and adds full-output damage when `presentation_feedbacks` are present.
  - Defensively inside the `NoPresent` branch: if `!presentation_feedbacks.is_empty()`, call `PresentationSubsystem::dispatch_discarded(dispatcher, &[crate::scheduler::presentation::DiscardedFeedback { feedbacks: presentation_feedbacks }]);`.
- In `note_tearing_submission` (`src/drm.rs:1946`): change both `log::info!` calls to `log::debug!`.

**Steps:**
1. Add `RenderAttemptOutcome` in `src/scheduler/output_scheduler.rs`, re-export from `src/scheduler/mod.rs`, update `OutputSchedulerAction::RenderAttempted`, `on_render_attempted`, `Restored`, `animation_wakeup` / `schedule_animation` / `arm_from_clock` / `Fired`, and update the existing test at `src/scheduler/output_scheduler.rs:992`.
2. Update `src/drm.rs`: add `Drm::output_is_waiting_for_flip(drm_crtc_id)`, update all 4 + 1 (`drm_crtc_id == None`) `RenderAttempted` dispatches in `render_frame`, add `ScheduleAnimation` and defensive `dispatch_discarded` on `NoPresent`, widen direct-scanout fallback plan rebuild to `!software_cursor_items.is_empty() || submitted_cursor`, and change `note_tearing_submission` `log::info!` -> `log::debug!`.

**Tests:**
- `src/scheduler/output_scheduler.rs`:
  - `output_unavailable_render_attempt_does_not_wedge_pipeline_and_restored_recovers_pending_work`: sends `RequestFrame(Damage)` (queuing render #1) -> `RenderAttempted { outcome: OutputUnavailable }` while output powered off -> asserts `!blocked_on_pipeline && !render_dispatched` and timerfd disarmed; then turns output back on and sends `Restored` with a fresh `Dispatcher` -> asserts `DrmAction::RenderFrame` is dispatched!
  - `schedule_animation_does_not_stall_concurrent_damage`: calls `ScheduleAnimation { delay_msec: Some(200) }` then immediately `RequestFrame { reason: Damage }` -> asserts `DrmAction::RenderFrame` dispatches immediately (not delayed by 200ms) while `animation_wakeup` remains armed for later!
  - `schedule_animation_fires_render_when_wakeup_is_due`: sets `animation_wakeup` to a past instant (or calls `schedule_animation(Some(1))` and simulates `Fired` once due) and verifies `DrmAction::RenderFrame` is dispatched.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- scheduler:: drm::`

**Commit:** `Fix RenderAttempted power-toggle recovery, cursor animation wakeup, and scanout feedback fallback`

---

## Phase M3b-P4: Unbounded State & Memory Leak Cleanups (`5-#16a`, `5-#16b`, `5-#16g`)

**Goal:** Prune `PresentationSubsystem::surface_sequences` on surface destroy and client disconnect, restrict `IdleScheduler::fired` history to `#[cfg(test)]`, and remove `Box::leak` on cursor theme change.

**Edit:**
- `src/scheduler/presentation.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/clients.rs`
- `src/scheduler/idle_scheduler.rs`
- `src/cursor.rs`

**Contracts & Steps:**

1. **Prune `PresentationSubsystem::surface_sequences` (`5-#16a`):**
- In `src/scheduler/presentation.rs`:
  ```rust
  pub(crate) fn remove_surface(&mut self, surface: crate::clients::Resolved<WlSurfaceId>) {
      self.surface_sequences.remove(&surface);
      for timeline in self.timelines.values_mut() {
          for submission in timeline.submissions.values_mut() {
              for feedback in &mut submission.feedbacks {
                  if feedback.surface == Some(surface) {
                      feedback.surface = None;
                  }
              }
          }
      }
  }

  pub(crate) fn remove_client(&mut self, client_id: ClientId) {
      self.surface_sequences
          .retain(|surface, _| surface.client_id() != client_id);
      for timeline in self.timelines.values_mut() {
          for submission in timeline.submissions.values_mut() {
              for feedback in &mut submission.feedbacks {
                  if feedback
                      .surface
                      .is_some_and(|surface| surface.client_id() == client_id)
                  {
                      feedback.surface = None;
                  }
              }
          }
      }
  }
  ```
- Call `state.presentation.remove_surface(object);` in `WlSurface::delete_self` (`src/wayland_objects/wl_surface.rs:4644`, right beside `discard_all_presentation_feedbacks`) and `state.presentation.remove_surface(resolved);` in `WlSurface::on_client_disconnect` (`src/wayland_objects/wl_surface.rs:4869`).
- Call `state.presentation.remove_client(self.id);` in `Client::Close` (`src/clients.rs:4847`, right beside `state.commit_gate.remove_client(self.id)`).

2. **Gate `IdleScheduler::fired` under `#[cfg(test)]` (`5-#16b`):**
- In `src/scheduler/idle_scheduler.rs`:
  - Gate `fired: Vec<IdleDeadlineId>` field (`:55`), its initialization in `new()` (`:91`), `pub fn fired(&self)` (`:99-101`), and the `due` sorting + `self.fired.extend(...)` in `expire()` (`:111-126`) under `#[cfg(test)]`.
  - In `#[cfg(not(test))]`, `expire(&mut self, now: Instant)` simply runs `self.deadlines.retain(|_, at| *at > now);`.

3. **Eliminate `Box::leak` in `CursorState::set_theme` (`5-#16g`):**
- In `src/cursor.rs`:
  - Change `CursorState::install_named_cursor` (`:418`) parameter `resolved_name: &'static str` -> `resolved_name: &str`.
  - In `CursorState::set_theme` (`:250-255`), replace `let leaked_name: &'static str = Box::leak(name.into_boxed_str()); let _ = self.install_named_cursor(owner, leaked_name, animation);` with `let _ = self.install_named_cursor(owner, &name, animation);`.

**Tests:**
- `src/scheduler/presentation.rs`:
  - `remove_surface_and_client_prune_surface_sequences_and_prevent_reinsertion`: registers and completes a submission for surface S1 (client 1) and S2 (client 2), registers an in-flight submission for S1, calls `remove_surface(S1)` -> completes in-flight submission -> asserts S1 is NOT in `surface_sequences`; then calls `remove_client(client 2)` -> asserts `surface_sequences.is_empty()`.
- `src/cursor.rs`:
  - Existing `cursor::tests` remain green (and verify `cargo check --bins` compiles `idle_scheduler.rs` in non-test mode with 0 warnings!).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- scheduler::presentation scheduler::idle_scheduler cursor::`
- Full suite after M3b-P4: `cargo test`

**Commit:** `Prune presentation surface sequences, gate IdleScheduler history to tests, and remove cursor Box::leak`
