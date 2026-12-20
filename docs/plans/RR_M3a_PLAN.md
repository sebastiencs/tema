# Render Review — Milestone M3a Implementation Plan

**Summary:** Harden KMS frame submission, flip ownership, watchdog/quiesce safety, cursor plane recovery, property blob cleanup, and mode re-staging/rollback in `src/drm.rs`, `src/drm/output_pipeline.rs`, and `src/udev.rs`. After this milestone, every `PAGE_FLIP_EVENT` commit carries a monotonic `submission_token` in the atomic ioctl `user_data` and matches flips by `(crtc, submission_token)`; flip watchdogs and quiesce never `RMFB` live scanout buffers or lose cursor slots; failed renders abort cleanly without committing stale framebuffers and route `RendererError::DeviceLost` to `Udev::remove_drm_backend`; transient cursor commit/upload failures recover across backoff instead of permanently disabling the hardware cursor; all temporary KMS property blobs are RAII-owned; and re-staged or failed modesets preserve live mode-A buffers and roll back cleanly.

**Prerequisites:**
- Branch `render-review` at Milestone M2d HEAD (or M2c HEAD for planning; M3a only depends on M1 `DrmReader` recovery and M2a `RendererError::DeviceLost`, which are already landed on `render-review`).
- Worktree: `/home/sebastien/travaux/tema/.claude/worktrees/render-review`.

**Read first:**
- `RENDER_REVIEW_DESIGN.md` — §3 (KMS Submission, Flip Tracking & Cursor Recovery), Decisions D12 & D13, Milestone M3a.
- `RENDER_REVIEW/1-frame-submission.md` — findings `#2`, `#3`, `#4`, `#7`, `#9`, `#11`.
- `RENDER_REVIEW/5-scheduling-cursor.md` — findings `#3`, `#6`, `#12d`, `#15`.
- `src/drm/output_pipeline.rs` — full file (628 lines).
- `src/drm.rs` — `Drm` & `DrmOutput` structs (`602-720`), `PreparedOutputMode` & `PendingColorBlobs` (`828-887`), `SubmittedFrame` & `SubmittedFrameRegistration` (`1888-2093`), `DrmFd::try_create_lease` (`2132-2157`), color/blob helpers (`2822-3070`), `drop_unplugged_output`/`deactivate_output_crtc`/`stage_output_mode`/`install_staged_mode` (`3245-3630`), `render_output`/`collect_cursor_plane_candidate` (`3977-4080`), `commit_async_primary_plane`/`submit_render_buffer`/`submit_direct_scanout` (`4287-4985`), `initialize_cursor_plane_slots`/`upload_cursor_plane_slot` (`4986-5190`), `DrmBuffer`/`DrmReader`/`DrmAction` (`6506-6875`), `discard_backend_presentation_feedbacks` (`7097-7124`), `DrmOutputModel::render_frame`/`handle_flip_complete`/`handle_flip_watchdog` (`7768-8640`), `flip_watchdog_deadline_for_output` (`9328-9339`).
- `src/udev.rs` — `UdevAction` (`114-153`), `Udev::process` (`160-250`), `remove_drm_backend` (`638-681`), `fatal_if_no_output` (`1046-1059`).

**What it is, and what it is not:**
- **In scope:** `1-#2`, `1-#3`, `1-#4`, `1-#7`, `1-#9`, `1-#11`, `3-#14` (DRM/Udev side), `5-#3`, `5-#6`, `5-#12d`, `5-#15`.
- **Out of scope:** Frame scheduler cadence, 1 ns timerfd floor, commit-cost budget, exponential commit backoff, animated software cursors (M3b); refcounted output-independent buffer release, per-output frame callbacks, lock cursor (M3c); partial damage re-enablement (M4a); KMS discovery/per-format modifiers/VT restore (M5a/b); HDR blob invalidation on payload change & 10-bit gating (M6b); structural split of `src/drm.rs` (D2).

**Decisions this plan relies on:**
| ID | Summary |
|---|---|
| D2 | Keep `src/drm.rs` monolithic during behavioral fixes (no submodule split here). |
| D12 | Local `TaggedAtomicModeReq` + `nix::ioctl_readwrite!` atomic commit wrapper passing `user_data` instead of patching forked `drm-rs`/`drm-ffi`. |
| D13 | Handle `RendererError::DeviceLost` by halting retries on that DRM backend and dispatching `UdevAction::DrmDeviceLost { drm_id }` into `Udev::remove_drm_backend` + `fatal_if_no_output`. |

**Versions:** No new crate dependencies. Uses existing `drm-ffi = "0.7.1"`, `drm-sys = "0.6.1"`, `nix = "0.31.3"` (`ioctl` feature already enabled).

**Dependency Graph & File Touch Map:**
All 5 phases touch `src/drm.rs` and run **sequentially**:
```text
M3a-P1 (Tagged Atomic Commit & Flip Token Matching)
  │   Files: src/drm.rs, src/drm/output_pipeline.rs
  ▼
M3a-P2 (Non-Destructive Watchdog, Quiesce & Release Retention)
  │   Files: src/drm.rs, src/drm/output_pipeline.rs
  ▼
M3a-P3 (Failed Render Abort & DRM DeviceLost -> Udev Removal)
  │   Files: src/drm.rs, src/udev.rs
  ▼
M3a-P4 (Recoverable Hardware Cursor Plane & PropertyBlobGuard RAII)
  │   Files: src/drm.rs
  ▼
M3a-P5 (Safe Mode Re-Staging & Failed Modeset Rollback)
      Files: src/drm.rs
```

---

## Phase M3a-P1: Submission-Tagged Atomic Commits & `(crtc, submission_token)` Flip Matching

**Goal:** Pass a monotonic non-zero `submission_token` in the kernel `DRM_IOCTL_MODE_ATOMIC` `user_data` field for every `PAGE_FLIP_EVENT` commit and verify `(crtc_id, submission_token)` before mutating pipeline state or resolving releases on flip completion.

**Edit:**
- `src/drm/output_pipeline.rs`
- `src/drm.rs`

**Contracts:**

In `src/drm.rs` (local tagged atomic commit wrapper replacing `control::atomic::AtomicModeReq`):
```rust
#[derive(Clone, Debug, Default)]
struct TaggedAtomicModeReq {
    objects: Vec<u32>,
    count_props_per_object: Vec<u32>,
    props: Vec<u32>,
    values: Vec<u64>,
}

impl TaggedAtomicModeReq {
    fn new() -> Self {
        Self::default()
    }

    fn add_raw_property(&mut self, obj_id: u32, prop_id: u32, value: u64) {
        if let Some(pos) = self.objects.iter().position(|&id| id == obj_id) {
            let prop_offset: usize = self.count_props_per_object[..=pos]
                .iter()
                .map(|&c| c as usize)
                .sum();
            let start = prop_offset - self.count_props_per_object[pos] as usize;
            if let Some(existing) = self.props[start..prop_offset]
                .iter()
                .position(|&p| p == prop_id)
            {
                self.values[start + existing] = value;
                return;
            }
            self.props.insert(prop_offset, prop_id);
            self.values.insert(prop_offset, value);
            self.count_props_per_object[pos] += 1;
        } else {
            self.objects.push(obj_id);
            self.count_props_per_object.push(1);
            self.props.push(prop_id);
            self.values.push(value);
        }
    }

    fn add_property<H: control::ResourceHandle>(
        &mut self,
        handle: H,
        property: control::property::Handle,
        value: control::property::Value<'_>,
    ) {
        self.add_raw_property(handle.into(), property.into(), value.into());
    }

    fn as_ioctl_arg(&mut self, flags: u32, user_data: u64) -> drm_ffi::drm_mode_atomic {
        drm_ffi::drm_mode_atomic {
            flags,
            count_objs: self.objects.len() as u32,
            objs_ptr: self.objects.as_mut_ptr() as u64,
            count_props_ptr: self.count_props_per_object.as_mut_ptr() as u64,
            props_ptr: self.props.as_mut_ptr() as u64,
            prop_values_ptr: self.values.as_mut_ptr() as u64,
            reserved: 0,
            user_data,
        }
    }
}
```

In `DrmFd` (`src/drm.rs`, alongside `try_create_lease`):
```rust
fn atomic_commit_tagged(
    &self,
    flags: control::AtomicCommitFlags,
    mut req: TaggedAtomicModeReq,
    user_data: u64,
) -> std::io::Result<()> {
    const DRM_IOCTL_MODE_ATOMIC: usize = 0xBC;
    nix::ioctl_readwrite!(
        drm_mode_atomic_ioctl,
        drm_ffi::DRM_IOCTL_BASE,
        DRM_IOCTL_MODE_ATOMIC,
        drm_ffi::drm_mode_atomic
    );
    let mut params = req.as_ioctl_arg(flags.bits(), user_data);
    unsafe {
        drm_mode_atomic_ioctl(self.fd.as_raw_fd(), &mut params)?;
    }
    Ok(())
}
```

In `src/drm/output_pipeline.rs` (bodies live on `OutputPipelineCore`, with thin delegators on `OutputPipeline` and `DrmOutput`):
- `OutputPipelineCore::allocate_submission_id(&mut self) -> u64` (delegated by `OutputPipeline::allocate_submission_id` and `DrmOutput::allocate_submission_id`):
  ```rust
  fn allocate_submission_id(&mut self) -> u64 {
      let id = if self.next_submission_id == 0 {
          1
      } else {
          self.next_submission_id
      };
      self.next_submission_id = id.wrapping_add(1);
      if self.next_submission_id == 0 {
          self.next_submission_id = 1;
      }
      id
  }
  ```
- Change `OutputPipeline::allocate_submission(...)` to `build_submission(&self, id: u64, ...)` (removing the internal `next_submission_id` increment), and mirror `DrmOutput::build_submission(&self, id: u64, ...)`.
- Add `OutputPipelineCore::in_flight_submission_id(&self) -> Option<u64>` (delegated by `OutputPipeline::in_flight_submission_id` and `DrmOutput::in_flight_submission_id`):
  ```rust
  fn in_flight_submission_id(&self) -> Option<u64> {
      if !matches!(self.phase, PipelinePhase::WaitingForFlip) {
          return None;
      }
      self.in_flight_frame.as_ref().map(|frame| match frame {
          SubmittedFrame::Composited { submission, .. }
          | SubmittedFrame::DirectScanout { submission, .. } => submission.id,
      })
  }
  ```
- Change `OutputPipeline::finish_page_flip(&mut self, submission_token: u64) -> Option<CompletedSubmission>` and `OutputPipelineCore::finish_page_flip(&mut self, submission_token: u64) -> Option<CompletedSubmission>`:
  - Return `None` immediately (without modifying `phase`, `in_flight_frame`, `displayed_*`, or `retiring_*`) unless `self.in_flight_submission_id() == Some(submission_token)`.
- Mirror `DrmOutput::finish_page_flip(&mut self, submission_token: u64) -> Option<CompletedSubmission>`.

In `src/drm.rs` event types:
```rust
#[derive(Debug)]
enum ParsedDrmEvent {
    FlipComplete {
        len: usize,
        sequence: u32,
        tv_sec: u32,
        tv_usec: u32,
        crtc_id: u32,
        user_data: u64,
    },
    Ignored { len: usize, type_: u32 },
}
```
and
```rust
DrmAction::FlipComplete {
    sequence: u32,
    tv_sec: u32,
    tv_usec: u32,
    crtc_id: u32,
    submission_token: u64,
    generation: u64,
}
```

**Steps:**
1. In `src/drm/output_pipeline.rs`, add `allocate_submission_id`, `in_flight_submission_id`, update `allocate_submission` -> `build_submission` taking explicit `id: u64`, and update `finish_page_flip(&mut self, submission_token: u64)` to reject mismatched tokens without mutating state. Update existing unit tests in `src/drm/output_pipeline.rs` (`557`, `589`, `600`) to pass the matching token `1`.
2. In `src/drm.rs`, add `TaggedAtomicModeReq` and `DrmFd::atomic_commit_tagged`. Verify `drm::control::Device::atomic_commit` is no longer called anywhere in `src/drm.rs`: replace all 18 `control::atomic::AtomicModeReq` type/constructor sites and all `atomic_commit` calls in `src/drm.rs` with `TaggedAtomicModeReq` and `atomic_commit_tagged`.
   - For all non-page-flip commits (`disable_output`, `power_off_output`, `prepare_output_mode`, `test_crtc_restore`, startup `TEST_ONLY` and `ALLOW_MODESET` commits at lines `3314`, `3344`, `3530`, `3639`, `5709`, `5976`), pass `user_data: 0`.
   - For `commit_async_primary_plane` (`4287`), add parameter `submission_id: u64` and pass it as `user_data` to `self.fd.atomic_commit_tagged(async_page_flip_flags(), changes, submission_id)`.
   - In `submit_render_buffer` async path (`4453`), allocate `let submission_id = self.output_mut(drm_crtc_id).unwrap().allocate_submission_id();` right before calling `commit_async_primary_plane`, and pass `submission_id` into `build_submission` on `Ok`.
   - In `submit_render_buffer` sync attempt loop (`4645`), allocate `let submission_id = self.output_mut(drm_crtc_id).unwrap().allocate_submission_id();` inside the loop right before `self.fd.atomic_commit_tagged(commit_flags, changes, submission_id)` (so every retry attempt gets a distinct non-zero token), and pass `submission_id` into `build_submission` on `Ok`.
   - In `submit_direct_scanout` async path (`4822`), allocate `submission_id` right before `commit_async_primary_plane`, and in the sync path (`4940`), allocate `submission_id` right before `self.fd.atomic_commit_tagged(scanout_flags, changes, submission_id)` and pass it into `build_submission`.
   - Verify any existing tests in `src/drm.rs` calling `build_async_flip_request`, `append_primary_plane_geometry`, `output_disable_request`, etc. still compile cleanly (and update any test asserting on `AtomicModeReq` internals if present).
3. In `src/drm.rs`, add `user_data: event.user_data` to `ParsedDrmEvent::FlipComplete` in `DrmBuffer::next_event` (`6579`), propagate it as `submission_token: user_data` in `DrmReader::process` (`6722-6739`) into `DrmAction::FlipComplete`, and pass `submission_token` from `DrmOutputModel::process` (`7321-7330`) to `handle_flip_complete`.
4. In `DrmOutputModel::handle_flip_complete` (`8498-8598`), **before** taking `in_flight_releases` or calling `complete_frame_for_timeline`:
   - Check `let matches_in_flight = state.drm.try_get(self.drm_id).and_then(|drm| drm.output(drm_crtc_id)).and_then(|o| o.in_flight_submission_id()) == Some(submission_token);`.
   - If `!matches_in_flight`, log at `log::debug!` (including `self.output_id`, `crtc_id`, `submission_token`, and expected token) and `return;` immediately — do NOT take releases, do NOT call `complete_frame_for_timeline`, do NOT notify scheduler/presentation/animations/power.
   - Inside `complete_frame_for_timeline`'s closure (`8554`), call `drm.output_mut(drm_crtc_id).unwrap().finish_page_flip(submission_token)`.
5. Update `drm_event_tests` in `src/drm.rs` (`12031-12340`) for the new `user_data` / `submission_token` fields.

**Tests:**
- `src/drm.rs`:
  - `tagged_atomic_mode_req_groups_and_deduplicates_properties_with_user_data`: adds properties across two objects including overwriting an existing property on object 1; verifies `objects`, `count_props_per_object`, `props`, `values`, and `as_ioctl_arg(flags, 0xdeadbeef).user_data == 0xdeadbeef`.
  - `drm_buffer_parses_flip_complete_user_data`: encodes `drm_event_vblank` with non-zero `user_data = 42` and verifies `ParsedDrmEvent::FlipComplete { user_data: 42, .. }`.
  - `drm_reader_forwards_flip_user_data_as_submission_token`: feeds a flip event with `user_data = 99` to `DrmReader` and asserts dispatched `DrmAction::FlipComplete { submission_token: 99, .. }`.
- `src/drm/output_pipeline.rs`:
  - `allocate_submission_id_is_monotonic_and_never_zero`: verifies `1`, `2`, and wrapping from `u64::MAX` skips `0` to `1`.
  - `finish_page_flip_ignores_mismatched_submission_token`: submits token `7`, calls `finish_page_flip(6)` and `finish_page_flip(0)` -> both return `None` and leave `phase == WaitingForFlip` and `in_flight_submission_id() == Some(7)`; then `finish_page_flip(7)` returns `Some(...)` and transitions to `Idle`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- output_pipeline drm_event_tests tagged_atomic_mode_req`

**Commit:** `Tag KMS atomic commits with submission tokens and match page flips by token`

---

## Phase M3a-P2: Non-Destructive Flip Watchdog, Quiesce & Deferred Release Retention

**Goal:** Keep kernel-owned scanout framebuffers, cursor slots, and deferred client buffer releases intact across flip watchdog timeouts, quiesce/resume, and failed commits, and compute the watchdog deadline after commit succeeds with a modeset-aware floor.

**Edit:**
- `src/drm/output_pipeline.rs`
- `src/drm.rs`

**Contracts:**

In `src/drm.rs`:
- Extend `SubmittedFrameRegistration` (`1911`) with `is_modeset: bool`:
  - `true` in sync `submit_render_buffer` when `commit_flags.contains(control::AtomicCommitFlags::ALLOW_MODESET)` and in sync `submit_direct_scanout` when `scanout_flags.contains(control::AtomicCommitFlags::ALLOW_MODESET)`.
  - `false` in async flip paths.
- Update `flip_watchdog_deadline_for_output` to take `&crate::indexmap::IndexMap<OutputId, crate::state::Output>` (`&state.outputs`, instead of `&State` — this avoids borrow-checker `E0502` when called while `let drm = state.drm.get_mut(self.drm_id)` is live in `render_frame`!) and `is_modeset: bool`:
  ```rust
  const MODESET_FLIP_WATCHDOG_FLOOR: Duration = Duration::from_millis(2_000);

  fn flip_watchdog_duration(refresh_millihz: u64, is_modeset: bool) -> Duration {
      let interval_ns =
          if refresh_millihz == 0 { 16_666_667 } else { 1_000_000_000_000u64 / refresh_millihz };
      let base = Duration::from_nanos(interval_ns.saturating_mul(4)).max(Duration::from_millis(50));
      if is_modeset {
          base.max(MODESET_FLIP_WATCHDOG_FLOOR)
      } else {
          base
      }
  }

  fn flip_watchdog_deadline_for_output(
      outputs: &crate::indexmap::IndexMap<OutputId, crate::state::Output>,
      output_id: OutputId,
      is_modeset: bool,
  ) -> Instant {
      let refresh_millihz = outputs
          .try_get(output_id)
          .map(|output| output.current_mode.refresh_millihz.max(0) as u64)
          .unwrap_or(60_000);
      Instant::now() + flip_watchdog_duration(refresh_millihz, is_modeset)
  }
  ```
- In `src/drm/output_pipeline.rs`:
  - Move `extend_in_flight_releases(&mut self, releases: Vec<DeferredRelease>)` (using `self.in_flight_releases.extend(releases)`) and `take_in_flight_releases(&mut self) -> Vec<DeferredRelease>` onto `OutputPipelineCore`, with thin delegators on `OutputPipeline` (replacing `OutputPipeline::set_in_flight_releases`), so `OutputPipelineCore` unit tests can exercise release accumulation directly.
  - In `OutputPipelineCore::take_in_flight_presentation_feedbacks_for_discard(&mut self)`:
    ```rust
    fn take_in_flight_presentation_feedbacks_for_discard(
        &mut self,
    ) -> (Vec<SubmissionPresentationFeedback>, Option<u64>) {
        self.phase = PipelinePhase::Idle;
        self.waiting_for_flip_since = None;
        let Some(in_flight) = self.in_flight_frame.take() else {
            if self.displayed_cursor_slot.is_none() {
                self.displayed_cursor_slot = self.retiring_cursor_slot.take();
            }
            return (Vec::new(), None);
        };
        match in_flight {
            SubmittedFrame::Composited { submission, damage_blob, cursor_slot, .. } => {
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
                (submission.presentation_feedbacks, damage_blob)
            }
            SubmittedFrame::DirectScanout { submission, framebuffer, cursor_slot } => {
                // Park the in-flight scanout fb so we never RMFB a framebuffer KMS may
                // still be scanning out across VT quiesce or resume.
                self.displayed_external_fb = Some(framebuffer);
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
                (submission.presentation_feedbacks, None)
            }
        }
    }
    ```
  - In `OutputPipelineCore::mark_render_failed(&mut self)`:
    - Handle `self.in_flight_frame.take()` symmetrically for both variants before setting `phase = Idle`:
      - If `Some(SubmittedFrame::DirectScanout { framebuffer, cursor_slot, .. })`, park `self.displayed_external_fb = Some(framebuffer)` and restore `if self.displayed_cursor_slot.is_none() { self.displayed_cursor_slot = cursor_slot.or_else(|| self.retiring_cursor_slot.take()); }`.
      - If `Some(SubmittedFrame::Composited { cursor_slot, .. })`, restore `if self.displayed_cursor_slot.is_none() { self.displayed_cursor_slot = cursor_slot.or_else(|| self.retiring_cursor_slot.take()); }`.
      - If `None`, restore `if self.displayed_cursor_slot.is_none() { self.displayed_cursor_slot = self.retiring_cursor_slot.take(); }`.

**Steps:**
1. In `src/drm/output_pipeline.rs`:
   - Move `extend_in_flight_releases` and `take_in_flight_releases` onto `OutputPipelineCore` with delegators on `OutputPipeline` (replacing `set_in_flight_releases`).
   - Update `take_in_flight_presentation_feedbacks_for_discard` and `mark_render_failed` per the contract above.
2. In `src/drm.rs`:
   - Delete the now-unused `submitted_frame_feedbacks_for_discard` (`2081-2092`), its test import (`14710`), its obsolete test `submitted_frame_discard_helper_returns_feedbacks` (`14827-14853`), and the now-unused test-module items (`OutputSubmission` at `14713`, `SubmittedFrame` at `14715`, and `fn submission_feedback` at `14739-14749`) — coverage is replaced by `OutputPipelineCore::take_in_flight_presentation_feedbacks_for_discard` tests in `src/drm/output_pipeline.rs`.
   - Add `is_modeset: bool` to `SubmittedFrameRegistration` and populate it in all 4 return paths (`submit_render_buffer` async/sync, `submit_direct_scanout` async/sync).
   - Remove the early `let watchdog_deadline = ...` at `drm.rs:7815`. Instead compute `let watchdog_deadline = flip_watchdog_deadline_for_output(&state.outputs, self.output_id, registration.is_modeset);` right before each of the 3 `OutputSchedulerAction::PipelineBlocked { watchdog_deadline }` dispatches (`8004`, `8293`, `8477`), i.e. *after* the atomic commit has succeeded.
   - Replace `set_in_flight_releases(deferred_releases)` at `drm.rs:7935` with `extend_in_flight_releases(deferred_releases)`.
   - On the 3 submit-failure branches in `render_frame` (`8308-8312`, `8363-8367`, `8403-8407`), **do NOT** call `take_in_flight_releases()` or return `Some(failed_releases)` — return `None` so deferred releases stay queued in `pipeline.in_flight_releases` until the next successful flip (or `NoPresent` / `quiesce` / backend removal).
   - In `discard_backend_presentation_feedbacks` (`drm.rs:7097-7124`), collect both `damage_blobs` AND `in_flight_releases` (`output.pipeline.take_in_flight_releases()`) across all outputs on `drm_id`. **Resolve all collected `in_flight_releases` BEFORE checking `if !discarded_feedbacks.is_empty()`** (replace the early `if discarded_feedbacks.is_empty() { return; }` at `7120` with `if !discarded_feedbacks.is_empty() { PresentationSubsystem::dispatch_discarded(...); }`) so deferred releases are never skipped when presentation feedbacks are empty!
   - Rewrite `DrmOutputModel::handle_flip_watchdog` (`drm.rs:8600-8635`) to be **non-destructive**:
     - Look up `drm_crtc_id = state.output_crtc_id(self.output_id)` and check `state.drm.try_get(self.drm_id).and_then(|d| d.output(drm_crtc_id))`.
     - If the output is not `WaitingForFlip` (e.g., flip already arrived or quiesced), return early.
     - Read `submission_id = output.in_flight_submission_id()` and `elapsed = output.pipeline.waiting_for_flip_since().map(|t| t.elapsed())`.
     - Log a `log::warn!` with `self.output_id`, `submission_id`, and `elapsed` stating the flip is still pending and the pipeline remains blocked waiting for KMS completion (without dropping scanout buffers or releases).
     - Re-arm the scheduler watchdog with `OutputSchedulerAction::PipelineBlocked { watchdog_deadline: Instant::now() + MODESET_FLIP_WATCHDOG_FLOOR }` so the scheduler continues waiting without resetting to `Idle` or retrying into the in-flight buffer.
     - Do **not** take releases, do **not** discard `in_flight_frame` or `damage_blob` or presentation feedbacks, and do **not** dispatch `FrameCompleted(Discarded)`.

**Tests:**
- `src/drm/output_pipeline.rs`:
  - `discard_in_flight_preserves_displayed_cursor_slot_from_in_flight_and_retiring`: tests both when `in_flight` had `cursor_slot: Some(1)` (restores `Some(1)`) and when `in_flight` had `cursor_slot: None` while `retiring_cursor_slot` was `Some(0)` (restores `Some(0)`).
  - `extend_in_flight_releases_accumulates_across_failed_attempts`: verifies two calls to `extend_in_flight_releases` preserve all entries until `take_in_flight_releases`.
  - `mark_render_failed_restores_retiring_cursor_slot_when_displayed_is_none`: verifies `displayed_cursor_slot` is never lost.
- `src/drm.rs`:
  - `flip_watchdog_duration_respects_modeset_floor`: asserts normal 60Hz is ~66ms (`>= 50ms`) and `is_modeset = true` is `>= 2_000ms`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- output_pipeline flip_watchdog`

**Commit:** `Keep scanout buffers, cursor slots, and releases intact across watchdog, quiesce, and submit failures`

---

## Phase M3a-P3: Failed Render Abort & DRM-Side `RendererError::DeviceLost`

**Goal:** Abort frame submission cleanly on render failure (preserving `force_full_redraw` and skipping capture/commit/callbacks/releases), and on `RendererError::DeviceLost` halt retries on that DRM backend and dispatch `UdevAction::DrmDeviceLost { drm_id }` to remove the lost backend cleanly.

**Edit:**
- `src/drm.rs`
- `src/udev.rs`

**Contracts:**

In `src/udev.rs`:
- Add variant to `UdevAction` (`114-153`):
  ```rust
  /// A DRM backend's GPU renderer reported unrecoverable device loss.
  DrmDeviceLost {
      drm_id: DrmId,
  },
  ```
- Handle in `Udev::process`:
  ```rust
  UdevAction::DrmDeviceLost { drm_id } => {
      log::error!("DRM backend {:?} reported unrecoverable device loss; removing backend", drm_id);
      self.remove_drm_backend(drm_id, state, dispatcher);
      self.fatal_if_no_output(state)?;
  }
  ```
- In `Udev::remove_drm_backend` (`src/udev.rs:644-672`):
  - Allow cleanup when `state.drm.try_get(drm_id).is_some() || !state.output_ids_for_backend(BackendOutputRef::new(drm_id)).is_empty()` (returning early only when BOTH are absent, preserving idempotency!), and guard `discard_backend_presentation_feedbacks` at line `672` with `if state.drm.try_get(drm_id).is_some() { discard_backend_presentation_feedbacks(state, drm_id, dispatcher); }`. This both hardens cleanup against partially-removed backends AND makes `UdevAction::DrmDeviceLost` directly unit-testable in `src/udev.rs` without requiring a live KMS `Drm` instance!

In `src/drm.rs`:
- Add field `device_lost: bool` (initialized to `false`) on `struct Drm` (`603-628`).
- Change `Drm::render_output(...)` (`3977-4011`) signature and error branch:
  ```rust
  fn render_output(
      &mut self,
      drm_crtc_id: u32,
      recipe: &OutputFrameRecipe,
      damage: &DamageRegion,
      preserve_contents: bool,
      linear_blend: Option<crate::color::TransferFunction>,
  ) -> Result<crate::render::RenderCompletion, crate::render::RendererError>
  ```
  On `Err(error)`, log `log::error!("output render failed: {error}");` and return `Err(error)`.
- Add pure helper `render_output_failure_decision` in `src/drm.rs` (unit-tested directly):
  ```rust
  #[derive(Clone, Copy, Debug, Eq, PartialEq)]
  enum RenderFailureAction {
      DiscardAndRetry,
      DeviceLostRemoveBackend,
  }

  fn render_output_failure_decision(error: &crate::render::RendererError) -> RenderFailureAction {
      if matches!(error, crate::render::RendererError::DeviceLost) {
          RenderFailureAction::DeviceLostRemoveBackend
      } else {
          RenderFailureAction::DiscardAndRetry
      }
  }
  ```
- Leave `Drm::import_cursor_texture` unchanged: if a cursor texture upload/render hits `DeviceLost`, `collect_cursor_plane_candidate` returns `None`, falling back to software cursor composition on the exact same frame, where `render_output` immediately returns `Err(RendererError::DeviceLost)` -> `handle_device_lost`.

**Steps:**
1. In `src/udev.rs`, add `UdevAction::DrmDeviceLost { drm_id: DrmId }`, handle it in `Udev::process` by calling `self.remove_drm_backend(drm_id, state, dispatcher); self.fatal_if_no_output(state)?;`, and update `remove_drm_backend`'s entry guard + `discard_backend_presentation_feedbacks` guard per the contract above.
2. In `src/drm.rs`, add `device_lost: bool` to `Drm` (initialized to `false` in `create_drm` and any test constructors — grep for `Drm {` to catch all of them).
3. At the top of `DrmOutputModel::render_frame` (`7774`), before `begin_render`: if `state.drm.try_get(self.drm_id).is_none_or(|drm| drm.device_lost)`, return immediately (do not dispatch `RenderAttempted { started: false }` or schedule retries).
4. Add helper `DrmOutputModel::handle_device_lost(&self, state: &mut State, dispatcher: &mut Dispatcher)`:
   - Collect all `output_ids = state.output_ids_for_backend(BackendOutputRef::new(self.drm_id))`.
   - For each `out_id` in `&output_ids`, dispatch `OutputSchedulerAction::Disarm` to `output_scheduler_id(*out_id)`.
   - Extract `already_lost`, all quiesced `releases`, `damage_blobs`, and `drm_fd` from `state.drm.try_get_mut(self.drm_id)`:
     - Set `let already_lost = std::mem::replace(&mut drm.device_lost, true);`.
     - For every `output` in `drm.outputs.values_mut()`, call `let (r, _, b) = output.pipeline.quiesce();` and collect all `r` and `b`.
   - Outside the `drm` borrow:
     - Resolve **every** collected `DeferredRelease` (`for release in releases { release.resolve(state, dispatcher); }`) so zero client buffers or explicit-sync release points are leaked!
     - Destroy every collected `damage_blob` via `drm_fd.destroy_property_blob(blob)`.
     - Discard all registered in-flight presentation timelines via `state.presentation.discard_timeline(out_id)` for each `out_id` in `&output_ids` and dispatch via `PresentationSubsystem::dispatch_discarded` (WITHOUT dispatching `FrameCompletionOutcome::Discarded`, so no scheduler retries and no duplicate dispatches).
   - If `!already_lost`, dispatch `crate::udev::UdevAction::DrmDeviceLost { drm_id: self.drm_id }`.
5. Change `Drm::render_output` to return `Result<crate::render::RenderCompletion, crate::render::RendererError>` and add `RenderFailureAction` / `render_output_failure_decision`.
6. Update both callers of `drm.render_output(...)` in `DrmOutputModel::render_frame`:
   - **Primary composited path (`8093`):** match `drm.render_output(...)`:
     - `Ok(completion)` -> continue to output capture and `submit_render_buffer` as before.
     - `Err(error)` -> call `drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();` (leaving `in_flight_releases` intact and `force_full_redraw = true`).
       - Match `render_output_failure_decision(&error)`:
         - `RenderFailureAction::DeviceLostRemoveBackend`:
           - Drop `cursor_plane` without waiting on a dead GPU fence; discard `presentation_feedbacks` directly via `PresentationSubsystem::dispatch_discarded` (WITHOUT dispatching `FrameCompletionOutcome::Discarded`).
           - Call `self.handle_device_lost(state, dispatcher);` and `return;` immediately (skipping `sample_pending_toplevel_captures` and capture publish).
         - `RenderFailureAction::DiscardAndRetry`:
           - Call `drm.wait_cursor_render_from(cursor_plane.take());` so any uploaded cursor fence completes before slot reuse.
           - Call `discard_frame_for_timeline` with `presentation_feedbacks` to discard feedback and dispatch `OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Discarded)`.
           - `return;` immediately (skipping capture, `submit_render_buffer`, and `sample_pending_toplevel_captures`).
   - **Software-cursor fallback path (`8222`):** match `drm.render_output(...)`:
     - `Ok(completion)` -> continue to fallback `submit_render_buffer`.
     - `Err(error)` -> call `drm.output_mut(drm_crtc_id).unwrap().mark_render_failed();` and `drm.output_mut(drm_crtc_id).unwrap().note_cursor_plane_failure();`.
       - Match `render_output_failure_decision(&error)`:
         - `RenderFailureAction::DeviceLostRemoveBackend`: discard `fallback_plan.presentation_feedbacks` via `PresentationSubsystem::dispatch_discarded`, call `self.handle_device_lost(state, dispatcher);`, and `return;`.
         - `RenderFailureAction::DiscardAndRetry`: call `discard_frame_for_timeline` with `fallback_plan.presentation_feedbacks` and dispatch `FrameCompleted(Discarded)`, then `return;`.
7. On the 3 submit-failure `drm.renderer.wait_fence(in_fence_fd)` sites (`8332`, `8384`, `8424`), move the `wait_fence` check *before* `discard_frame_for_timeline` in each branch: if `matches!(wait_error, crate::render::RendererError::DeviceLost)`, discard the branch's presentation feedbacks via `PresentationSubsystem::dispatch_discarded`, call `self.handle_device_lost(state, dispatcher);`, and `return;` (WITHOUT dispatching `FrameCompleted(Discarded)`).

**Tests:**
- `src/udev.rs`:
  - `drm_device_lost_removes_lost_backend_and_keeps_surviving_gpu`: inserts two backend outputs on distinct `DrmId`s into `state.outputs`, dispatches `UdevAction::DrmDeviceLost { drm_id: lost }`, asserts `Ok(())`, `FinalizeBackendRemoval { drm_id: lost }` dispatched, lost output removed, and surviving output remains in `state.outputs`.
  - `drm_device_lost_shuts_down_gracefully_when_last_output_lost`: single output on `drm_id` in `state.outputs`, dispatches `UdevAction::DrmDeviceLost { drm_id }`, asserts `Err(ModelFailure::Shutdown(ShutdownReason::Fatal { source: "drm", message }))` with `message == "no usable output"` (matching `src/udev.rs:1311-1314`).
- `src/drm.rs`:
  - `render_output_failure_decision_maps_device_lost_vs_recoverable`: unit tests `render_output_failure_decision(&RendererError::DeviceLost) == RenderFailureAction::DeviceLostRemoveBackend` and `render_output_failure_decision(&RendererError::RenderFailed) == RenderFailureAction::DiscardAndRetry`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm_device_lost render_output_failure udev::tests`

**Commit:** `Abort submission on render failure and remove DRM backend on DeviceLost`

---

## Phase M3a-P4: Recoverable Hardware Cursor Plane & `PropertyBlobGuard` RAII

**Goal:** Preserve hardware cursor plane slots across transient commit/upload failures with lazy slot recreation after backoff, and wrap all temporary KMS property blobs (`FB_DAMAGE_CLIPS`, gamma LUT, CTM, HDR metadata) in an RAII drop guard so no error or missing-output path can leak a blob.

**Edit:**
- `src/drm.rs`

**Contracts:**

1. **Property blob RAII guard (`src/drm.rs`):**
```rust
#[derive(Debug)]
struct PropertyBlobGuard {
    fd: DrmFd,
    id: Option<u64>,
}

impl PropertyBlobGuard {
    fn new(fd: DrmFd, id: u64) -> Self {
        Self { fd, id: Some(id) }
    }

    #[cfg(test)]
    fn id(&self) -> Option<u64> {
        self.id
    }

    fn disarm(&mut self) -> Option<u64> {
        self.id.take()
    }
}

impl Drop for PropertyBlobGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = self.fd.destroy_property_blob(id);
        }
    }
}
```

Update `PendingColorBlobs` (`src/drm.rs:878`):
```rust
#[derive(Debug, Default)]
struct PendingColorBlobs {
    gamma_blob: Option<PropertyBlobGuard>,
    ctm_blob: Option<PropertyBlobGuard>,
    /// Created for this commit. Destroyed automatically on drop if the commit fails.
    new_hdr_blob: Option<PropertyBlobGuard>,
    hdr_applied: Option<ProgrammedHdr>,
    /// The `content type` value this commit writes, if any.
    content_type_applied: Option<u64>,
}
```
Delete `Drm::destroy_pending_color_blobs` (`3008-3018`) — dropping `PendingColorBlobs` now destroys every temporary blob automatically!

2. **Cursor plane recovery (`src/drm.rs`):**
- Add `cursor_plane_supported: bool` (default `true` when created; set to `false` inside `initialize_cursor_plane_slots` ONLY when `cursor_plane_format(drm_crtc_id)` returns `None`, i.e., permanent hardware incompatibility: no cursor plane, no `ARGB8888`, or no shared linear/implicit modifier) on `DrmOutput`.
- Fix exponential backoff growth in `advance_cursor_plane_state` (`src/drm.rs:9359-9375`): when `remaining_frames == 0`, return `(CursorPlaneState::Backoff { remaining_frames: 0, consecutive_failures }, true)` instead of resetting to `Ready`! That way `consecutive_failures` grows exponentially (`1 -> 2 -> 4 -> 8 -> 16 -> 32` frames) on repeated failures and resets to `Ready` ONLY via `note_cursor_plane_success()`. Update the existing test `cursor_plane_backoff_skips_frames_then_recovers` (`src/drm.rs:13777-13794`) to assert `(Backoff { remaining_frames: 0, consecutive_failures: 1 }, true)` followed by `next_cursor_plane_backoff_state` growing to `remaining_frames: 2, consecutive_failures: 2`.
- Keep `clear_cursor_plane_slots` ONLY for `initialize_cursor_plane_slots` allocation failure (`4994`, `5025`), where slots are not yet displayed.
- Remove ALL 7 transient `clear_cursor_plane_slots` calls:
  - `upload_cursor_plane_slot`: lines `5099`, `5106`, `5157`.
  - `render_frame`: lines `8029`, `8271`, `8306`, `8358`.
- In `upload_cursor_plane_slot`:
  - At `5098-5100` (`cursor_target_damage` None): log warning, call `self.output_mut(drm_crtc_id).unwrap().note_cursor_plane_failure()`, return `None`.
  - At `5104-5108` (`import_cursor_texture` Err): log warning, call `self.output_mut(drm_crtc_id).unwrap().note_cursor_plane_failure()`, return `None`.
  - At `5155-5159` (`renderer.render` Err): log warning, clear `cached.content_key = None` on `output.cursor_slots[slot]` so partial pixels are never reused, call `output.note_cursor_plane_failure()`, return `None`.
- In `render_frame` at `8306` (composited fail -> software cursor fallback also failed): replace `drm.clear_cursor_plane_slots(drm_crtc_id)` with `drm.output_mut(drm_crtc_id).unwrap().note_cursor_plane_failure()`.
- In `collect_cursor_plane_candidate` (`4013-4078`):
  - Before `cursor_slot_index_for_content_key` / `preferred_upload_cursor_slot`: if `self.output(drm_crtc_id)?.cursor_plane_supported && self.output(drm_crtc_id)?.cursor_slots.iter().all(Option::is_none)`:
    - Call `self.initialize_cursor_plane_slots(drm_crtc_id);`.
    - If `self.output(drm_crtc_id)?.cursor_slots.iter().all(Option::is_none)` (transient allocation failed; note permanent incompatibility set `cursor_plane_supported = false`), call `self.output_mut(drm_crtc_id).unwrap().note_cursor_plane_failure()` and return `None` (exponential backoff instead of retrying every frame).

3. **Pure helper on `OutputColorState` for blob-commit unit testing (`src/drm.rs`):**
```rust
impl OutputColorState {
    fn apply_committed_color_blobs(
        &mut self,
        new_gamma_blob: Option<u64>,
        new_ctm_blob: Option<u64>,
    ) -> (Option<u64>, Option<u64>) {
        let old_gamma = if self.gamma_dirty || new_gamma_blob.is_some() {
            self.gamma_dirty = false;
            std::mem::replace(&mut self.gamma_blob_id, new_gamma_blob)
        } else {
            None
        };
        let old_ctm = if self.ctm_dirty || new_ctm_blob.is_some() {
            self.ctm_dirty = false;
            std::mem::replace(&mut self.ctm_blob_id, new_ctm_blob)
        } else {
            None
        };
        (old_gamma, old_ctm)
    }
}
```

**Steps:**
1. Implement `PropertyBlobGuard`, `OutputColorState::apply_committed_color_blobs`, and refactor `PendingColorBlobs` to hold `Option<PropertyBlobGuard>` for `gamma_blob`, `ctm_blob`, `new_hdr_blob`.
2. Update `append_output_color_changes` (`2822-2919`) and `append_hdr_metadata` (`2924-2987`) to wrap newly created blob ids immediately in `PropertyBlobGuard::new(self.fd.clone(), blob_id)`.
3. Update `finish_output_color_commit(&mut self, drm_crtc_id: u32, mut blobs: PendingColorBlobs)` (`3020-3069`):
   - If `self.output(drm_crtc_id)` is `None`, simply `return;` (`blobs` drops and destroys all 3 guards automatically!).
   - Disarm `let new_gamma = blobs.gamma_blob.as_mut().and_then(PropertyBlobGuard::disarm);` and `let new_ctm = blobs.ctm_blob.as_mut().and_then(PropertyBlobGuard::disarm);` and call `output.color_state.apply_committed_color_blobs(new_gamma, new_ctm)` (fixing the `ctm_dirty == false && ctm_blob_id.is_none()` leak!).
   - For HDR: when `ProgrammedHdr::On(_)` consumes `blobs.new_hdr_blob`, disarm via `blobs.new_hdr_blob.as_mut().and_then(PropertyBlobGuard::disarm)` and store into `output.held_hdr_blob` (destroying replaced old blob). Any unconsumed guard in `blobs` drops cleanly at end of function.
4. Wrap `damage_blob` in `PropertyBlobGuard` inside `commit_async_primary_plane` (`4313-4328`) and `submit_render_buffer` (`4598-4646`), disarming with `.disarm()` ONLY after `atomic_commit_tagged` returns `Ok(())` (remove manual `destroy_property_blob` on error paths since drop handles every error/retry/`?` automatically).
5. In `Drm::drop` (`641-648`) destroy `color_state.gamma_blob_id`, `color_state.ctm_blob_id`, `in_use.crtc.owned_mode_blob_id`, `pending_modeset` `mode_blob_id`, and any `staged_mode`/`tested_mode` `mode_blob_id` alongside `held_hdr_blob`. In `Drm::drop_unplugged_output` (`3260-3267`, which already handles `staged_mode` via `discard_prepared_mode` at `3250-3255`), also destroy `tested_mode` (via `discard_prepared_mode`), `pending_modeset` `mode_blob_id`, and `in_use.crtc.owned_mode_blob_id`.
6. Apply the cursor plane recovery changes across `DrmOutput`, `advance_cursor_plane_state`, `initialize_cursor_plane_slots`, `upload_cursor_plane_slot`, `collect_cursor_plane_candidate`, and `render_frame` (`8029`, `8271`, `8306`, `8358`). Update the warning log messages to say `"Hardware cursor failed (...); backing off to software cursor"` instead of `"Disabling hardware cursor"` on transient failures.

**Tests:**
- `src/drm.rs`:
  - `property_blob_guard_disarm_clears_id_without_double_drop`: constructs a `PropertyBlobGuard` (using a dummy `OwnedFd`, e.g., a pipe fd via `nix::unistd::pipe()`), verifies `guard.id() == Some(123)`, calls `assert_eq!(guard.disarm(), Some(123))`, asserts `guard.id() == None`, and asserts a second `guard.disarm()` returns `None` (so `Drop` is a no-op and makes no ioctl).
  - `output_color_state_apply_committed_blobs_stores_ctm_even_when_not_dirty`: directly tests `OutputColorState::apply_committed_color_blobs` when `ctm_dirty == false && ctm_blob_id.is_none()`, verifying `Some(42)` is stored in `ctm_blob_id` instead of leaking, and when a subsequent commit replaces it with `Some(43)`, `old_ctm == Some(42)`.
  - Update `cursor_plane_backoff_skips_frames_then_recovers` (`13777-13794`) and add `cursor_plane_backoff_grows_across_retry_cycles`: verifies `advance_cursor_plane_state` preserves `consecutive_failures` when `remaining_frames` hits `0` so a second failure grows backoff to `remaining_frames: 2, consecutive_failures: 2`, and `CursorPlaneState::Ready` is restored on success.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- cursor_plane property_blob output_color_state_apply_committed_blobs`

**Commit:** `Preserve hardware cursor slots across backoff and wrap KMS property blobs in RAII guards`

---

## Phase M3a-P5: Safe Mode Re-Staging & Rollback on Failed Modeset

**Goal:** Preserve mode A's still-live scanout buffers and mode metadata across A → B → C mode re-staging and across `NONBLOCK` modeset flight until flip completion, and roll back to mode A on non-transient modeset commit failure.

**Edit:**
- `src/drm.rs`

**Contracts:**

In `src/drm.rs`:
```rust
#[derive(Debug)]
struct RetiredOutputMode {
    buffers: [RenderBuffer; 2],
    drm_mode: control::Mode,
    configured_mode: OutputMode,
    geometry: Option<PrimaryPlaneGeometry>,
}
```

On `struct DrmOutput` (`668-680`):
- Add:
  - `committed_drm_mode: control::Mode` (initialized to `drm_mode` at output creation)
  - `committed_configured_mode: OutputMode` (initialized to `configured_mode.clone()` at output creation)
  - `retiring_mode_buffers: Option<[RenderBuffer; 2]>` (initialized to `None`; holds previous mode's scanout buffers while a `NONBLOCK` modeset flip is in flight, dropped on flip completion / `deactivate_output_crtc` / `Drm::drop`)
- Replace `retired_buffers: Option<[RenderBuffer; 2]>` with `retired_mode: Option<RetiredOutputMode>`.

Helper predicate for transient vs non-transient modeset commit errors:
```rust
fn is_transient_modeset_commit_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EACCES | libc::EBUSY | libc::EAGAIN | libc::EINTR)
    )
}
```

Pure generic helpers for mode re-staging and rollback (called by `install_staged_mode` and `rollback_failed_modeset`, and directly unit-tested without live `RenderBuffer`s):
```rust
/// Update `retired_mode` when installing a newly staged mode.
/// If a prior live mode A is already retired (uncommitted intermediate mode B is being
/// replaced by mode C), preserve mode A in `retired_mode` and return intermediate buffers
/// `old_buffers` to drop. Otherwise retire mode A with `old_buffers` and return `None`.
fn select_retired_mode_on_install<B, M>(
    retired_mode: &mut Option<M>,
    old_buffers: B,
    make_retired: impl FnOnce(B) -> M,
) -> Option<B> {
    if retired_mode.is_some() {
        Some(old_buffers)
    } else {
        *retired_mode = Some(make_retired(old_buffers));
        None
    }
}

/// Decide whether a failed modeset commit may roll back to `retired_mode`.
/// Requires an active CRTC (never roll back an inactive/deactivated CRTC restore),
/// no newer `staged_mode` already queued, and a stored `retired_mode`.
fn take_retired_mode_for_rollback<M>(
    crtc_active: bool,
    has_staged_mode: bool,
    retired_mode: &mut Option<M>,
) -> Option<M> {
    if !crtc_active || has_staged_mode {
        return None;
    }
    retired_mode.take()
}
```

`Drm::rollback_failed_modeset(&mut self, drm_crtc_id: u32) -> bool`:
- Calls `take_retired_mode_for_rollback(output.in_use.crtc.active, output.staged_mode.is_some(), &mut output.retired_mode)`. Returns `false` if output is missing or `None` is returned (so inactive CRTC restores and re-staged outputs never drop `pending_modeset` prematurely!).
- Otherwise, with the returned `retired: RetiredOutputMode`:
  - Swaps `let failed_buffers = output.pipeline.replace_buffers(retired.buffers);`.
  - Restores `output.drm_mode = retired.drm_mode`, `output.configured_mode = retired.configured_mode`, `output.committed_primary_geometry = retired.geometry`.
  - Takes `pending_blob = output.pending_modeset.take().and_then(|p| p.crtc).map(|c| c.mode_blob_id)`.
  - Sets `output.pipeline.set_force_full_redraw(true)`.
  - Calls `self.renderer.make_current(); drop(failed_buffers);`.
  - If `let Some(blob) = pending_blob { let _ = self.fd.destroy_property_blob(blob); }`.
  - Sets `self.scanout_feedback_dirty = true`.
  - Returns `true`.

**Steps:**
1. Add `RetiredOutputMode`, `committed_drm_mode`, `committed_configured_mode`, `retiring_mode_buffers`, and replace `retired_buffers` with `retired_mode` on `DrmOutput` (initializing them at line `5583` and any test constructors).
2. Add `select_retired_mode_on_install` and `take_retired_mode_for_rollback`, and update `Drm::install_staged_mode` (`3581-3606`):
   - Swap `let old = output.pipeline.replace_buffers(buffers);`.
   - Call `let to_drop = select_retired_mode_on_install(&mut output.retired_mode, old, |buffers| RetiredOutputMode { buffers, drm_mode: output.committed_drm_mode, configured_mode: output.committed_configured_mode.clone(), geometry: output.committed_primary_geometry });`.
   - If `to_drop.is_some()`, call `self.renderer.make_current(); drop(to_drop);`.
   - Destroy `previous_blob` as before.
3. Update modeset commit success in `submit_render_buffer` (`4675-4698`):
   - Update `output.committed_drm_mode = output.drm_mode;` and `output.committed_configured_mode = output.configured_mode.clone();`.
   - Instead of immediately dropping `retired_mode.buffers` while the `NONBLOCK` modeset flip is still in flight, when `if let Some(retired) = output.retired_mode.take()`, store via `let prior_retiring = output.retiring_mode_buffers.replace(retired.buffers);` (dropping any `prior_retiring` with `self.renderer.make_current()`) — do NOT overwrite `retiring_mode_buffers` when `retired_mode` is `None` (e.g. a post-quiesce VT-resume commit).
4. In `DrmOutputModel::handle_flip_complete` (right after `complete_frame_for_timeline` succeeds on a matching flip):
   - Take `retiring = drm.output_mut(drm_crtc_id).and_then(|o| o.retiring_mode_buffers.take())`. If `retiring.is_some()`, call `drm.renderer.make_current(); drop(retiring);`.
5. In `Drm::deactivate_output_crtc` (`3375`) and `Drm::drop` / `drop_unplugged_output`, take and drop both `retired_mode` and `retiring_mode_buffers` after `self.renderer.make_current()`.
6. Add `Drm::rollback_failed_modeset` and `is_transient_modeset_commit_error`.
7. In `DrmOutputModel::render_frame`, on all 3 composited submit-failure branches (`8300`, `8349`, `8396`):
   - **After** `mark_render_failed()` and the `wait_fence` `DeviceLost` early-return (so we never roll back on a lost device and `drm` is no longer needed afterward in that branch), check `let rolled_back = !is_transient_modeset_commit_error(&err) && drm.rollback_failed_modeset(drm_crtc_id);` (using `fallback_error` in the fallback branch and `error` in the other two).
   - Drop the `drm` borrow (via `let rolled_back` returned from the inner block or explicit scope end before touching `state`), and when `rolled_back` is `true`:
     - Log a warning (`"rolled back failed modeset on output {:?}"`).
     - Call `let changed_outputs = sync_output_nodes_for_backend(state, self.drm_id);`.
     - For every `changed_output_id` in `changed_outputs`, notify the scheduler and Wayland clients (matching `src/udev.rs:449-455`):
       ```rust
       dispatcher.dispatch_to(
           output_scheduler_id(changed_output_id),
           OutputSchedulerAction::ModeUpdated,
       );
       dispatcher.dispatch(ClientManagerAction::OutputStateChanged {
           output_id: changed_output_id,
       });
       ```

**Tests:**
- `src/drm.rs`:
  - `is_transient_modeset_commit_error_classifies_errno`: asserts `EACCES`, `EBUSY`, `EAGAIN`, `EINTR` are transient (`true`), while `EINVAL`, `ENOMEM`, `ENOSPC` are non-transient (`false`).
  - `retired_mode_restaging_keeps_live_mode_a_and_drops_intermediate_mode_b`: calls `select_retired_mode_on_install` for A -> B (returns `None`, stores `"mode_a"`), then B -> C (returns `Some("mode_b")`, keeps `"mode_a"` in `retired_mode`).
  - `rollback_failed_modeset_gates_on_active_crtc_and_staged_mode`: calls `take_retired_mode_for_rollback` verifying: returns `None` when `crtc_active == false` (preserving `retired_mode`), returns `None` when `has_staged_mode == true` (preserving `retired_mode`), and returns `Some(mode_a)` (clearing `retired_mode`) when `crtc_active == true && !has_staged_mode`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- modeset retired_mode drm_event_tests output_pipeline`
- Full suite after M3a-P5: `cargo test`

**Commit:** `Preserve live buffers across mode re-staging and roll back failed modesets`
