## How scheduling is structured

Each output has an `OutputScheduler` model (one timerfd plus a `FrameClock`) and a `DrmOutputModel`. Everything that wants a repaint dispatches `OutputSchedulerAction::RequestFrame`; in practice only the `Damage`, `Animation`, `ModeChange` and `RetryAfterPresent` reasons are used. The scheduler sets `pending_work`, asks `FrameClock::decide`, and either dispatches `DrmAction::RenderFrame` or arms the timer for `latest_render_start`. `render_frame` replies `RenderAttempted{started}`, then ends in one of three ways: `PipelineBlocked{watchdog_deadline}` after a successful atomic commit, `FrameCompleted(NoPresent)` when there is no damage and no cursor plane, or `FrameCompleted(Discarded)` on submit failure. `DrmReader` turns page-flip events into `DrmAction::FlipComplete`, which calls `finish_page_flip`, sends presentation feedback, resolves deferred buffer releases and sends `FrameCompleted(Presented)`. Frame callbacks and fifo latches are sent at submit time, not at flip completion. The runner queue is a single FIFO (`runner.rs:186-218`), which I relied on for ordering arguments.

Nothing was built or run; all findings are from reading the code.

## Findings

### 1. MAJOR (high) — frame callbacks are unthrottled on the "no damage" path: client and compositor busy-loop
- `src/drm.rs:7539-7565`: `if damage.is_empty() && cursor_plane.is_none() && !…has_displayed_cursor_slot() { … dispatch_submission_frame_callbacks(&frame_callback_surfaces, …); … FrameCompleted(NoPresent)`
- `src/scheduler/output_scheduler.rs:419`: `FrameCompletionOutcome::NoPresent => {}`
- `src/scheduler/frame_clock.rs:416-423` (target is `last_present + cadence`) and `336-346` (`now >= target_present` gives `MissedTarget`, which renders).
- `src/wayland_objects/wl_surface.rs:3884-3894` and `3725-3742`: a commit carrying only a frame callback sets `needs_frame` and calls `request_outputs`.
- Scenario: a client on an output with no hardware cursor shown (secondary monitor, hidden cursor, or software cursor) commits `wl_surface.frame` + `commit` with no damage and no presentation feedback.
  1. The frame is requested; the plan has empty damage; callbacks fire immediately with `NoPresent`.
  2. `last_present` is not advanced, so on the next request `latest_render_start` or `target_present` is already past and the render is dispatched at once.
  3. The client receives `done`, commits again, and the loop runs at CPU speed. Every iteration builds the full scene and bumps `missed_frames`.
- An output with a displayed hardware cursor is spared only because every frame there does a real flip.
- Fix direction: on `NoPresent`, advance the clock's base to the predicted vblank, or defer the callbacks to it.

### 2. MAJOR (high) — a failed atomic commit is retried immediately with no backoff
- `src/scheduler/output_scheduler.rs:414-418`: `Discarded => { … self.clock.request_frame(RequestFrameReason::RetryAfterPresent); }`, followed by `try_dispatch_render`; `RetryAfterPresent` sets `allow_immediate`, so the decision is `RenderNow`.
- `src/drm.rs:7877-7914` (and `7780-7827`, `7829-7875`): on submit error, `mark_render_failed(); discard_frame_for_timeline(… FrameCompleted(completion))`.
- Scenario: any persistent commit error (EBUSY while a previous flip is pending, EINVAL, EACCES). The cycle RenderFrame → full render → failing ioctl → `log::error!("Could not submit DRM frame")` → Discarded → RenderFrame repeats with no delay, at 100% CPU/GPU with a log flood.
- Fix direction: retry at the next predicted vblank, with a capped backoff.

### 3. MAJOR (medium) — flip watchdog is short, drops in-flight state, and flip events are not matched to submissions
- `src/drm.rs:8761-8772`: `Duration::from_nanos(interval_ns.saturating_mul(4)).max(Duration::from_millis(50))` (about 67 ms at 60 Hz). It is computed at `drm.rs:7296`, before scene build, render and commit.
- `src/drm.rs:8081-8116` (`handle_flip_watchdog`): resolves `in_flight_releases` and discards the in-flight frame.
- `src/drm/output_pipeline.rs:432-441` and `374-381`: discarding drops the `SubmittedFrame`, including a direct-scanout `DrmFrameBuffer` (RmFB of a framebuffer the kernel may still be flipping to). `displayed_cursor_slot` stays `None`.
- `src/drm.rs:6027`, `6341-6347`, `7979-8063`: `FlipComplete` carries only `crtc_id` and a backend generation; `finish_page_flip` completes whatever is in flight.
- Scenario: a flip legitimately takes longer than about 4 refreshes. Examples are an `ALLOW_MODESET` commit, or a render in-fence held up behind a slow client acquire fence (see finding 12).
  1. The watchdog fires. Buffers are released while possibly still read or scanned out, and feedback is discarded.
  2. Finding 2 kicks in: commits return EBUSY in a tight loop until the kernel finishes the old flip.
  3. Once a retry succeeds, the old flip's event arrives and completes the new submission early (wrong timestamp, early releases).
  4. The next commit hits EBUSY again. The off-by-one persists until the output goes idle for a frame.
  5. If a cursor plane was in the request, finding 6 also triggers.
- Not verified: actual modeset durations, and that the kernel returns EBUSY here (standard atomic-helper behaviour, assumed).
- Fix direction: tag submissions and match them to events (or ignore events when nothing is expected), give modeset commits a longer deadline, and do not drop the scanout framebuffer or releases on timeout.

### 4. MAJOR (high) — millisecond clock saturates instead of wrapping after 49.7 days of uptime
- `src/drm.rs:8750-8759`, `src/cursor.rs:574-583`, `src/wayland_objects/wl_surface.rs:66-75`: `millis.min(u64::from(u32::MAX)) as u32`.
- Scenario: once CLOCK_MONOTONIC passes 2^32 ms, `frame_time_msec` is `0xFFFFFFFF` forever. Every `wl_callback.done` carries the same time, so clients that animate from the callback time freeze. `select_animation_frame` (`cursor.rs:557`, `now_msec.wrapping_sub(started_at_msec)`) gets a constant, so animated cursors freeze.
- `seat.rs:2552` and `wayland_objects/wl_display.rs:9` define functions of the same name; I did not read their bodies.
- Fix direction: truncate (`millis as u32`) so the value wraps as the protocol expects.

### 5. MAJOR (high) — submit budget ratchets up, so the render deadline degenerates to "render right after the flip"
- `src/scheduler/completion.rs:124-130`: `submit_to_present: Some(present_time.saturating_duration_since(submitted_at))`.
- `src/scheduler/frame_clock.rs:498-504` (`submit_budget = max of history`), `533-537` (budget is the max over 64 samples, no decay), `446-451` (`latest_render_start = target - (render_budget + submit_budget + safety_margin)`).
- Scenario: a frame rendered at `latest_render_start` and presented at `target` measures `submit_to_present = submit_budget + safety_margin + (render_budget - actual)`, which is strictly larger than `submit_budget`. That becomes the new max, so the budget grows by at least 1 ms per frame until `latest_render_start <= last_present`. From then on every frame is rendered immediately at `FrameCompleted`, with a full refresh of latency, and `WaitUntil` is effectively dead.
- Knock-on: `ScheduleAnimation` wakeups (`delay` of about one refresh minus roughly 18 ms of budgets) fire immediately. An animation that is active but produces no damage then loops ScheduleAnimation → RenderFrame → NoPresent → KickOutput → ScheduleAnimation with no delay (`drm.rs:6657-6661`, `6680-6682`). I did not verify which animations have such phases.
- Fix direction: measure what is actually needed (commit-ioctl duration, or whether the targeted vblank was hit), not the slack before vblank.

### 6. MAJOR (high) — one failed commit with a cursor plane disables the hardware cursor for the rest of the session
- `src/drm.rs:4736-4741`: `output.cursor_slots = [None, None];`
- Slots are allocated only at `src/drm.rs:2945-2948` (inside `create_drm`).
- `src/drm.rs:3750`: `preferred_upload_cursor_slot()?` returns `None` once both slots are gone.
- Callers that clear the slots: `drm.rs:7505-7514` (any direct-scanout submit error when a cursor was in the request), `7752`, `7787`, `7839`, `4792-4850`.
- Scenario: any atomic failure while the cursor plane is in the request, including ones unrelated to the cursor (EBUSY from finding 3, a rejected scanout framebuffer). Both cursor buffers are destroyed and never re-created. `CursorPlaneState::Backoff` (`drm.rs:8792-8820`) becomes "ready" again but there is no slot, so the software cursor is used forever. On a fullscreen surface that also ends direct scanout.
- Destroying the slots also removes a framebuffer that may still be on the cursor plane.
- Fix direction: keep the slots on a commit failure (only the backoff should apply), or re-run `initialize_cursor_plane_slots` when backoff expires.

### 7. MAJOR (medium) — buffer release and release points depend on a later render plan visiting the surface
- `src/drm.rs:8659` and `8700`: `retired_candidates.extend(surface_obj.take_retired_buffers());` are the only production callers. Retirement happens at `src/wayland_objects/wl_surface.rs:4318-4325`.
- Scenario: a surface that is in no output's plan (hidden workspace, output powered off, VT switched away) and keeps committing never gets `wl_buffer.release`, and its syncobj release point is never signalled. Clients that do not wait for frame callbacks (swap interval 0, video players) block once their buffer pool is exhausted.
- Assumed, not verified: `compose_output_view` omits hidden surfaces.
- Related (minor): the first output whose plan takes a retired buffer releases it at its own flip or `NoPresent`, even if another output's in-flight frame is still sampling it.
- Fix direction: release immediately when the surface is in no in-flight or displayed frame; otherwise track per-output usage.

### 8. MINOR (high on code, low on frequency) — timer is disarmed when the deadline has just passed
- `src/scheduler/output_scheduler.rs:270-273` and `285-288`: `if deadline <= now { Expiration::OneShot(Duration::ZERO.into()) }`.
- A zero `it_value` disarms a timerfd; `idle_scheduler.rs:128-130` documents exactly this.
- Scenario A: `try_dispatch_render` gets `WaitUntil(t)` with `now1 < t`, then `arm_from_clock` reads `now2 >= t`. The timer is disarmed with `pending_work` set, and the output stalls until an unrelated scheduler action arrives. A client waiting on its frame callback will not provide one. This is currently masked by finding 5.
- Scenario B: `PipelineBlocked` arrives with a watchdog deadline already in the past (it is computed before the render). The watchdog never fires.
- Fix direction: use a 1 ns minimum (as `commit_gate.rs:400-402` does) or act immediately.

### 9. MINOR (medium) — `RenderAttempted{started:false}` can leave the scheduler blocked with nothing to unblock it
- `src/scheduler/output_scheduler.rs:364-366`: `self.blocked_on_pipeline = true;` with no watchdog.
- `src/drm.rs:7262-7268`: the `!output_lit` case sends `started: false`.
- `src/scheduler/output_scheduler.rs:311-319`: `Restored` is a no-op when `self.session_active` is already true.
- Scenario: queue order is [power off, RenderFrame, power on (for example `wake_on_input`)]. RenderFrame sees the output unpowered and blocks the scheduler. Both `SyncPower` actions then see `want_on == crtc_powered` and take `ResumeClock` → `Restored`, which returns early. `blocked_on_pipeline` stays true with no flip in flight, and the output is frozen.
- Also `src/drm.rs:7269-7271`: `let Some(drm_crtc_id) = … else { return; };` returns without any `RenderAttempted`, leaving `render_dispatched` true forever. This is only reachable if the output is gone from `state.outputs`.
- Fix direction: carry a reason in `RenderAttempted`, and have `Restored`/`SyncPower` clear `blocked_on_pipeline` when no flip is in flight.

### 10. MINOR (medium) — an animated software cursor stops animating on a static screen
- `src/drm.rs:8074-8077`: `ScheduleAnimation { delay_msec: cursor_animation_delay_msec }` is dispatched only from `handle_flip_complete`.
- `src/scheduler/output_scheduler.rs:249-257`: the wake target is `now + delay`, and the render starts `render_budget + submit_budget + safety` earlier.
- Scenario: the wake renders a little before the cursor frame boundary, so the cursor image is unchanged. With a software cursor that means no damage and `NoPresent`, and nothing reschedules, so the cursor freezes until another frame happens. With a hardware cursor each step costs an extra flip.
- Timing argued from the budget formula, not measured.
- Fix direction: reschedule from the `NoPresent` path too, and aim the wake at the boundary plus budgets.

### 11. MINOR (high) — no cursor of any kind while the session is locked
- `src/drm/render_planner.rs:37-46` and `268-278`: the protected plan passes `Vec::new()` for software cursor items and `None` for the cursor plane.
- `SessionLock::blank()` is `Some` for the whole Locking/Locked/Abandoned phase (`session_lock.rs:232-238`).
- Scenario: a lock client with pointer-driven UI gets pointer events but its `set_cursor` is never shown. The comment at `drm.rs:7380-7381` suggests this is deliberate for the desktop cursor; it also removes the lock client's own cursor.
- Fix direction: draw seat0's cursor when the pointer focus is a lock surface.

### 12. MINOR (medium) — explicit-sync details
- `src/sync.rs:126-133` and `175-177`: readiness and the eventfd both pass `wait_available = true` (I checked the drm-rs fork: this is `DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE`). The commit is applied when the fence materialises, not when it signals. The real wait happens in the compositor's GPU queue (`render/gles/context.rs:313`, `wait_sync_khr`), so one slow client delays the output's flip; this is one trigger for finding 3. Fix direction: wait for signalled (flag 0) in the commit queue.
- `src/sync.rs:279-298`: `wait_sync_file_cpu` uses `poll(…, -1)` on the main thread with no timeout. It is reached from the GLES and Vulkan fallbacks and `wait_fence_dup`; a fence that never signals hangs the compositor.
- `src/render/gles/context.rs:306-312`: `fence_fd.into_raw_fd()` followed by `create_sync_khr(...)?` leaks the fd when creation fails, per item per frame.
- `src/drm.rs:7965-7968` and `8085-8094`: on submit failure and on watchdog, releases are resolved although the retired buffer may still be the one on scanout.

### 13. MINOR (medium) — frame callbacks are not tied to the output or the commit that was rendered
- `src/drm.rs:8973-8998` puts every surface in the output's scene into the callback list; `src/clients.rs:2734-2739` (`surface.take_frame_callbacks()`) takes all callbacks present when the action runs.
- Scenario A: a surface spanning two outputs gets callbacks from both, up to the sum of the refresh rates.
- Scenario B: a commit processed between `RenderFrame` and `CompleteSurfaceFrameCallbacks` has its callback fired for a frame that did not contain it.
- Fix direction: fire only from the surface's `active_output_id()`, and capture the callback ids at plan time.

### 14. MINOR (medium) — VRR cadence uses the previous frame interval
- `src/scheduler/frame_clock.rs:461-473`: `FrameClockMode::Variable => self.recent_present_interval_hint()`.
- Scenario: content speeding up (20 ms to 10 ms frames) is held until `last_present + 20 ms - budgets`, and converges only by the budget slack per frame. Under VRR a new frame should be presentable from `last + min_interval`.
- Every frame after an idle period is also counted as `MissedTarget` (`frame_clock.rs:337-341`), which pollutes `missed_frames` and `last_predicted_present`.

### 15. MINOR (high) — pipeline cursor-slot bookkeeping after a discard
- `src/drm/output_pipeline.rs:380`: `self.retiring_cursor_slot = self.displayed_cursor_slot.take();`. The discard path (`432-441`) and `mark_render_failed` (`275-281`) never restore it.
- Scenario: after a watchdog or session reset, `displayed_cursor_slot` is `None` while KMS still shows slot X. `select_cursor_upload_slot(None, …)` picks slot 0, which may be the buffer being scanned out, so the next cursor image is rendered into the live buffer.
- Fix direction: restore `displayed_*` from `retiring_*` on discard.

### 16. MINOR — smaller items
- `src/scheduler/presentation.rs:195-221`: `surface_sequences` is never pruned; one entry per surface that ever used presentation feedback stays forever.
- `src/scheduler/idle_scheduler.rs:125`: `self.fired.extend(…)` is only read in tests, so it grows by one id per expired idle deadline.
- `src/drm.rs:6242-6247`: `ReadError` (which also carries poll failures) only logs. Nothing re-arms the poll or read, so after one error no flip event is ever read again for that device.
- `src/drm.rs:6192-6196`: a stale-generation `ReadChunk` clears `read_op_id` even if a new-generation read is in flight, allowing two concurrent reads.
- `src/drm.rs:7517-7536`: if direct scanout fails and `software_cursor_items` is empty, the plan is not rebuilt. With empty damage and a `cursor_plane` that was `Some`, the frame can take the `NoPresent` path and its presentation feedbacks are dropped, neither presented nor discarded. Narrow; low confidence.
- `src/drm.rs:1722-1736`: tearing on/off is logged at `info` on every toggle. With a visible cursor moving over a tearing surface, the cursor gate flips it per frame, flooding the log.
- `src/cursor.rs:252`: `Box::leak(name.into_boxed_str())` on every theme change with a named cursor.

## Checked and found sound
- VRR clamp (`frame_clock.rs:443`) cannot panic: `output_vrr_range` (`drm.rs:2454`) guarantees `0 < min <= max`.
- No division by zero on refresh 0 in the files read.
- Fifo barrier sequence numbers, soft/hard latch and fallback deadlines.
- `ready_at_with_now` arithmetic.
- Async-flip gate and sync fallback; committed cursor, geometry and VRR state are recorded only after a successful commit.
- Timeline-point acquires are excluded from direct scanout (`drm.rs:9320-9327`).
- Timers and reads are cancelled on `Stop` in all four timer models.

## Not read
- `ARCHITECTURE.md`.
- Test modules of `idle_scheduler.rs` (330 onward), `commit_gate.rs` (620 onward), `content_type_timer.rs` (170 onward), `track.rs` (530 onward).
- `drm/kms_submit.rs` (assumed to be thin wrappers around the `Drm::submit_*` functions I read).
- `drm.rs:552-612` (`DrmOutput` fields) and `2383-2393` (`forget_seat_cursor`).
- `visual_animation/{window,workspace,closing}.rs` and `State::advance_visual_animations*`, so animation timing was checked only at the pump and track level.
- `State::compose_output_view`, `output_tearing_candidate`, `classify_tearing_candidate`.
- The io_uring model (how `Read` on a non-blocking timerfd and multishot `Poll` behave).
- The `wp_fifo` and `wp_commit_timing` protocol objects.
- Bodies of `monotonic_time_msec` in `seat.rs` and `wl_display.rs`.

Outside the slice, I read `render_frame`, `handle_flip_complete`, `handle_flip_watchdog`, `sync_power` (`drm.rs:7249-8211`), `drm/output_pipeline.rs`, and parts of `drm/render_planner.rs`, `wl_surface.rs`, `wl_surface/commit_queue.rs` and `clients.rs`, because the scheduler findings depend on them.
