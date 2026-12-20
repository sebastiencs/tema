# Render Review — Milestone M3c Implementation Plan

**Summary:** Replace output-dependent buffer release retirement with refcounted output-independent `BufferReleaseToken`s (`5-#7`), scope and capture frame callbacks at plan time per owning output with rollback on failure (`5-#13`), and render the session-lock client's cursor while locked (`5-#11`, `2-#11a`).

**Prerequisites:**
- Branch `render-review` at Milestone M3b HEAD (`bca7364` or later).
- Worktree: `/home/sebastien/travaux/tema/.claude/worktrees/render-review`.
- Baseline checks green: `cargo fmt -- --check`, `cargo check --bins`, `cargo test` (`3,060 + 30` passing).

**Read first:**
- `RENDER_REVIEW_DESIGN.md` — §4 (Refcounted output-independent buffer release & per-output callbacks, Lock-screen cursor), Open Question #3, Milestone M3c.
- `RENDER_REVIEW/5-scheduling-cursor.md` — findings `#7`, `#11`, `#13`.
- `RENDER_REVIEW/2-scene-planning.md` — finding `#11a`.
- `src/sync.rs` (`80-255`, `460-485`), `src/state.rs` (struct `State`), `src/runner.rs` (`780-815`).
- `src/wayland_objects/wl_surface.rs` (`470-485`, `680-765`, `2545-2660`, `3130-3210`, `3475-3500`, `4185-4530`, `4610-4695`, `10065-10420`, `11650-11680`).
- `src/wayland_objects/wl_surface/content_update.rs` (`125-255`).
- `src/clients.rs` (`1280-1300`, `2945-2985`, `4200-4215`, `4545-4575`).
- `src/drm/output_pipeline.rs` (`25-60`, `180-265`, `280-525`).
- `src/drm/render_planner.rs` (`1-295`).
- `src/drm.rs` (`1020-1055`, `1970-2040`, `3530-3565`, `8200-8650`, `9075-9220`, `9725-10350`, `10865-10915`, `11740-11820`).

**What it is, and what it is not:**
- **In scope:** `5-#7`, `5-#13`, `5-#11`, `2-#11a`.
- **Out of scope:** Partial damage tracking re-enablement & scene damage fixes (M4a); direct scanout culling & framebuffer caching (M4b); KMS discovery/hotplug (M5a–b); color/HDR (M6a–b); animations (M7); SHM/dmabuf caching & GPU pooling (M8a–b).

**Decisions this plan relies on:**
- Per `RENDER_REVIEW_DESIGN.md` §4 & Open Question #3:
  - Per-commit refcounted `BufferReleaseToken` (`Rc<BufferReleaseInner>`) owns `wl_buffer.release`, explicit-sync `ReleasePoint`, and `wl_surface.get_release` callbacks. Each `on_screen` buffer attachment creates one distinct token (never deduplicated by `WlBufferId`), so re-attaching the same `wl_buffer` gets its own release lifecycle.
  - Frame callbacks are captured at plan time from surviving rendered items owned by the output (`active_output_id == Some(output_id) || None || Some(other)` where `!state.output_wants_crtc(other)`), kept separate from `in_frame_surfaces` (required by `commit_gate::note_latched`), and restored onto `WlSurface::on_screen.frame_callbacks` on render/submit failure.
  - Protected lock-screen frames render seat0's cursor on an output only when `session_lock.owner()` is `Some(lock_owner)`, `session_lock.shows_lock_surface(output_id)` is `true`, seat0's pointer focus is on a surface owned by `lock_owner`, and seat0's cursor is visible with owner `Some(lock_owner)` or `None` (compositor default cursor — User Option B). `wl_pointer.set_cursor(valid_serial, None)` hides both client and compositor default cursors, desktop client cursors never leak, and unlocking/cancelling back to `Unlocked` resets seat cursors back to the default cursor and refreshes pointer focus/decoration hover cursors.

**Versions:** No new crate dependencies.

**Dependency Graph & File Touch Map:**
All 3 phases touch `src/drm.rs` and run **sequentially**:
```text
  M3c-P1 (5-#7 Refcounted output-independent BufferReleaseToken lifecycle)
     │   Files: sync.rs, state.rs, runner.rs, clients.rs, wl_surface.rs, content_update.rs,
     │          drm/output_pipeline.rs, drm/render_planner.rs, drm/kms_submit.rs, drm.rs
     ▼
  M3c-P2 (5-#13 Per-output plan-time captured frame callbacks with failure rollback)
     │   Files: clients.rs, wl_surface.rs, drm/output_pipeline.rs, drm/render_planner.rs,
     │          drm/kms_submit.rs, drm.rs
     ▼
  M3c-P3 (5-#11 / 2-#11a Lock-screen cursor rendering on protected frames — Option B)
         Files: cursor.rs, seat.rs, wayland_objects/wl_pointer.rs, wayland_objects/ext_session_lock_v1.rs,
                input/focus.rs, drm/render_planner.rs, drm.rs
```

---

## Phase M3c-P1: Refcounted Output-Independent Buffer Release Tokens (`5-#7`)

**Goal:** Replace `WlSurface::retired_buffers` and `OutputPipeline::in_flight_releases` with refcounted `BufferReleaseToken`s owned by `WlSurface::on_screen` and each output's active `SubmittedFrame` / `displayed_external_fb` / `retiring_external_fb`, so hidden/off-output/VT-away buffers release immediately on replacement/destroy while multi-output buffers stay pinned until the last output finishes scanning them out.

**Edit:**
- `src/sync.rs`
- `src/state.rs`
- `src/runner.rs`
- `src/clients.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/wayland_objects/wl_surface/content_update.rs`
- `src/drm/output_pipeline.rs`
- `src/drm/render_planner.rs`
- `src/drm/kms_submit.rs`
- `src/drm.rs`

**Contracts:**

1. **`BufferReleaseQueue` & `BufferReleaseToken` (`src/sync.rs`):**
```rust
#[derive(Clone, Debug, Default)]
pub struct BufferReleaseQueue {
    pending: Rc<std::cell::RefCell<Vec<DeferredRelease>>>,
}

impl BufferReleaseQueue {
    pub fn push(&self, release: DeferredRelease) {
        self.pending.borrow_mut().push(release);
    }

    pub fn drain_into(&self, dispatcher: &mut Dispatcher) {
        let releases = std::mem::take(&mut *self.pending.borrow_mut());
        for release in releases {
            release.dispatch_client_events(dispatcher);
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.pending.borrow().is_empty()
    }
}

#[derive(Debug)]
struct BufferReleaseInner {
    buffer: Resolved<WlBufferId>,
    release: ReleasePoint,
    release_callbacks: Vec<Resolved<crate::protocol_generated::WlCallbackId>>,
    queue: BufferReleaseQueue,
}

impl Drop for BufferReleaseInner {
    fn drop(&mut self) {
        // Explicit-sync timeline signal runs immediately on drop (even during
        // teardown/unplug), before client Wayland release events are queued.
        self.release.signal();
        let release_callbacks = std::mem::take(&mut self.release_callbacks);
        self.queue.push(DeferredRelease {
            buffer: self.buffer,
            release: ReleasePoint::None,
            release_callbacks,
        });
    }
}

#[derive(Clone, Debug)]
pub struct BufferReleaseToken(Rc<BufferReleaseInner>);

impl BufferReleaseToken {
    pub fn new(
        buffer: Resolved<WlBufferId>,
        release: ReleasePoint,
        release_callbacks: Vec<Resolved<crate::protocol_generated::WlCallbackId>>,
        queue: BufferReleaseQueue,
    ) -> Self {
        Self(Rc::new(BufferReleaseInner { buffer, release, release_callbacks, queue }))
    }

    #[cfg(test)]
    pub fn strong_count(&self) -> usize {
        Rc::strong_count(&self.0)
    }
}
```
- Add `DeferredRelease::dispatch_client_events(self, dispatcher: &mut Dispatcher)` in `src/sync.rs` (dispatches `ClientAction::ReleaseBuffer` and, if non-empty, `ClientAction::CompleteBufferReleaseCallbacks`; keep `DeferredRelease::resolve` delegating to `self.release.signal(); self.dispatch_client_events(dispatcher);` for any existing test callers).

2. **`State` & drain hooks (`src/state.rs`, `src/runner.rs`, `src/clients.rs`):**
- Add `pub pending_buffer_releases: crate::sync::BufferReleaseQueue` (default empty) to `struct State` in `src/state.rs`, plus method:
  ```rust
  pub fn drain_pending_buffer_releases(&self, dispatcher: &mut crate::runner::Dispatcher) {
      self.pending_buffer_releases.drain_into(dispatcher);
  }
  ```
- In `src/runner.rs` (`Runner::post_process`, right after `self.maybe_remove_models(dispatcher)`): call `self.state.drain_pending_buffer_releases(dispatcher);` so every `Model::process` tick in production drains releases immediately!
- In `src/clients.rs`:
  - At the end of `ClientDispatcher::drain_post_actions` (`#[cfg(test)]` at `4202`): after draining `self.post_actions`, call `state.drain_pending_buffer_releases(self.dispatcher);`.
  - Also at the end of `Client::process` (right after the closing `};` of `match action` at line `4925`, before `Ok(())` at `4927`): call `state.drain_pending_buffer_releases(&mut dispatcher);` (passing `&mut dispatcher`, which derefs to `&mut Dispatcher` — note `dispatcher` is shadowed by `ClientDispatcher::make` at line `4350`!) so direct `client.process(...)` unit tests (like `flush_queued_commits` at `wl_surface.rs:10784`) also drain queued releases without needing `Runner`!

3. **`WlSurface` & `ContentUpdate` (`src/wayland_objects/wl_surface.rs`, `content_update.rs`):**
- Remove `retired_buffers: Vec<RetiredBufferCandidate>` from `WlSurface` (`475`) and remove `WlSurface::take_retired_buffers` (`4323`).
- Replace `on_screen.release_callbacks: Vec<Resolved<WlCallbackId>>` with `on_screen.release_token: Option<BufferReleaseToken>` (initialized `None` in `OnScreen::default()`, and update ALL `OnScreen` struct literals — `wl_surface.rs:2375` (`unmap_due_to_parent_loss`, line `2396`), `wl_surface.rs:3142`, and `wl_surface.rs:4398` (`test_map`) — from `release_callbacks: Vec::new()` to `release_token: None`).
- In `WlSurface::activate_mapped_state(&mut self, next: MappedBufferState, release_queue: BufferReleaseQueue)` (`4467`, single production caller at `3196` passes `state.pending_buffer_releases.clone()`, single test caller at `9791` passes `BufferReleaseQueue::default()`):
  - Calls `self.retire_current()` (drops previous `self.on_screen.release_token = None` -> resolves immediately if no output holds a clone, else waits for last output!).
  - Creates `let release_token = Some(BufferReleaseToken::new(next.buffer.object, next.sync.release.clone(), next.release_callbacks, release_queue));` (and stores `SurfaceSyncState { acquire: next.sync.acquire, release: ReleasePoint::None }` on `on_screen.sync` so the `ReleasePoint` is owned exclusively by the token and never signaled twice!).
- In `WlSurface::retire_current(&mut self)` (`4500`):
  - Drops `self.on_screen.buffer = None;` and `self.on_screen.release_token = None;`. Clears `sync`, `logical_size`, `sample_transform`, `damage`.
- In `WlSurface::delete_self` (`4610`):
  - Call `self.retire_current();` **AFTER** `begin_managed_toplevel_close_surface` (`4624`) and `state.surface_scene_bounds_with_ref(object, self)` (`4627`) — specifically right after `self.drop_queued_updates(client, state, dispatcher);` (`4653`) — so closing-snapshot capture and output damage invalidation still see `on_screen.buffer` and `on_screen.logical_size`, and then `retire_current()` drops `on_screen.release_token` so `wl_buffer.release`, `ReleasePoint`, AND `on_screen.release_callbacks` resolve cleanly (immediately if no output holds the token, or after the last output finishes scanning out!).
  - In `complete_release_callbacks_now` (`2632-2655`): remove the `self.on_screen.release_callbacks` line (now owned by `on_screen.release_token`!), keeping `pending_release_callbacks`, `cached_update`, and `queue` (uncommitted callbacks).
- In `WlSurface::merge_cached_update` (`2551`) and `ContentUpdate::merge` (`content_update.rs:125`) and `WlSurface::on_commit` (`3480-3490`):
  - `WlSurface::merge_cached_update(&mut self, update: ContentUpdate) -> (Vec<SurfacePresentationFeedback>, Vec<RetiredBufferCandidate>)` uses a local `let mut retired = Vec::new();` and returns `(discarded, retired)`.
  - At **both** merge sites in `WlSurface::on_commit`:
    1. Line `3480` (`let (discarded, retired) = this.merge_cached_update(update);`)
    2. Line `3486` (`let mut retired = Vec::new(); let discarded = cached.merge(update, &mut retired);`)
    immediately call `crate::sync::resolve_unused_candidate_immediately(state, dispatcher, candidate)` for every `candidate` in `retired` (since merged cached updates were never on screen!). Update unit test callers of `merge_cached_update` (`wl_surface.rs:9395-9491`) for the tuple return.
- Add `pub release_token: Option<crate::sync::BufferReleaseToken>` to `SurfaceRenderState` (`741`), populated by cloning `self.on_screen.release_token.clone()` in `render_state_at` (`4194`) and `take_render_state_at` (`4233`).

4. **DRM pipeline & scanout token retention (`src/drm/output_pipeline.rs`, `src/drm/render_planner.rs`, `src/drm/kms_submit.rs`, `src/drm.rs`):**
- Add `release_token: Option<crate::sync::BufferReleaseToken>` to `SceneItem` (`drm.rs:1021`, wired from `surface_state.release_token` in `push_scene_items_from_snapshots` at `drm.rs:10630`, and `None` for `lock_blank_item`, `collect_named_cursor_render_item`, `append_closing_snapshots`, and test `SceneItem` literals) and `DirectScanoutCandidate` (`drm.rs:1044`, populated when taking `items[0].direct_scanout` in `render_planner.rs:198` via `items[0].release_token.clone()`).
- In `src/drm.rs`:
  - Define private `ExternalScanoutFb` (MUST be private `struct ExternalScanoutFb`, NOT `pub(super)`, because `DrmFrameBuffer` is private in `src/drm.rs` and child modules `output_pipeline.rs`/`render_planner.rs` already have visibility to parent private items!):
    ```rust
    #[derive(Debug)]
    struct ExternalScanoutFb {
        framebuffer: DrmFrameBuffer,
        release_token: Option<crate::sync::BufferReleaseToken>,
    }

    #[cfg(test)]
    impl ExternalScanoutFb {
        fn test_dummy(release_token: Option<crate::sync::BufferReleaseToken>) -> Self {
            let (read_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
            let drm = DrmFd::from_owned(read_fd);
            let handle = control::framebuffer::Handle::from(
                std::num::NonZeroU32::new(1).expect("non-zero"),
            );
            Self { framebuffer: DrmFrameBuffer { drm, handle }, release_token }
        }
    }
    ```
  - Update `SubmittedFrame`:
    - `Composited { buffer_index, damage, submission, damage_blob, cursor_slot, release_tokens: Vec<crate::sync::BufferReleaseToken> }`
    - `DirectScanout { submission, scanout: ExternalScanoutFb, cursor_slot, cursor_release_tokens: Vec<crate::sync::BufferReleaseToken> }` (holding any client cursor surface tokens from `software_cursor_items` until `finish_page_flip`, so an async `ExplicitFence` hardware cursor upload never drops the cursor surface's token at submit time!)
  - Remove `deferred_releases: Vec<DeferredRelease>` from `OutputRenderPlan` (`drm.rs:1971`) and remove `retired_candidates: &mut Vec<RetiredBufferCandidate>` parameter from all scene-collection helpers in `src/drm.rs` (`collect_render_items_for_output_view`, `collect_protected_scene`, `collect_lock_surface_snapshots_bounded`, `collect_surface_snapshots_bounded`, `collect_cursor_surface_snapshots`, `collect_overlay_render_items`, `collect_input_popup_render_items`, `collect_dnd_render_items`, `render_workspace_content`, `render_composed_entry`, `append_secondary_seat_cursors`, `collect_software_cursor_items`, and their test callers).
  - Add `release_tokens: Vec<crate::sync::BufferReleaseToken>` parameter to `kms_submit::submit_render_buffer` (`src/drm/kms_submit.rs:8-39`) and `Drm::submit_render_buffer` (`src/drm.rs`), passing tokens collected from `items.iter().chain(software_cursor_items.iter()).filter_map(|item| item.release_token.clone()).collect()` (so `SubmittedFrame::Composited` holds every rendered client buffer's token until `finish_page_flip`, and drops them automatically on `NoPresent` or after `wait_fence` on submit failure!).
  - Add `cursor_release_tokens: Vec<crate::sync::BufferReleaseToken>` parameter to `kms_submit::submit_direct_scanout` (`src/drm/kms_submit.rs:41-66`) and `Drm::submit_direct_scanout` (`src/drm.rs`), passing tokens collected from `software_cursor_items.iter().filter_map(|item| item.release_token.clone()).collect()`. Wrap `ExternalScanoutFb { framebuffer: candidate.framebuffer, release_token: candidate.release_token }` inside `SubmittedFrame::DirectScanout` -> `scanout` moves to `displayed_external_fb` on `finish_page_flip` (while `cursor_release_tokens` drop at `finish_page_flip`) -> `scanout` moves to `retiring_external_fb` on next `mark_frame_submitted` -> drops on next `finish_page_flip`!
- In `src/drm/output_pipeline.rs`:
  - Remove `in_flight_releases: Vec<DeferredRelease>`, `extend_in_flight_releases`, and `take_in_flight_releases` from `OutputPipeline` and `OutputPipelineCore` (and shrink the return tuple of `reset_after_session_resume`, `quiesce`, `restore_outputs_in_place`, `restore_output`, `arm_crtc_restore`, `arm_tested_crtc_restore`, and `settle_pipeline_reset` in `src/drm.rs` from 3 elements to `(Vec<SubmissionPresentationFeedback>, Option<u64>)`).
  - Change `displayed_external_fb` and `retiring_external_fb` from `Option<DrmFrameBuffer>` to `Option<ExternalScanoutFb>`.
  - Add `fn clear_external_scanout_fbs(&mut self)` on `OutputPipelineCore` (sets `displayed_external_fb = None; retiring_external_fb = None;`) with a `pub(super) fn clear_external_scanout_fbs(&mut self)` delegator on `OutputPipeline`, called in `Drm::power_off_output` (`drm.rs:3530`) and `Drm::deactivate_output_crtc` (`drm.rs:3560`) **after** the blocking `ACTIVE=0` atomic commit succeeds (so turning off or disabling a monitor releases any previously scanned-out client buffer immediately!).
- Drain pending releases after DRM pipeline transitions (`state.drain_pending_buffer_releases(dispatcher)`) at the **start** of `settle_pipeline_reset` (before its early `if feedbacks.is_empty() && damage_blob.is_none() { return; }`!) and at the end of `DrmOutputModel::render_frame`, `handle_flip_complete`, `handle_device_lost`, and `discard_backend_presentation_feedbacks` (and `Runner::post_process` also drains after every model tick).

**Steps:**
1. Implement `BufferReleaseQueue`, `BufferReleaseToken`, and `DeferredRelease::dispatch_client_events` in `src/sync.rs`; add `pending_buffer_releases` + `drain_pending_buffer_releases` on `State` (`src/state.rs`); wire drain in `Runner::post_process` (`src/runner.rs`), `ClientDispatcher::drain_post_actions`, and `Client::process` (`src/clients.rs`).
2. Update `src/wayland_objects/wl_surface.rs` and `src/wayland_objects/wl_surface/content_update.rs`: replace `on_screen.release_callbacks` + `retired_buffers` with `on_screen.release_token`, update `activate_mapped_state`, `retire_current`, `delete_self` (calling `retire_current()` AFTER `drop_queued_updates`), `complete_release_callbacks_now`, both `merge_cached_update` / `cached.merge` sites (`3480` and `3486`, immediately resolving superseded cached candidates), `render_state_at` / `take_render_state_at`, and update the unit tests in `wl_surface.rs` (`BufferLifetime::release_retired`, `reused_buffer_id_gets_its_own_release`, `queued_explicit_sync_updates_are_not_dropped` at `11663`, `merge_cached_update` tests at `9395-9491`).
3. Update `src/drm/output_pipeline.rs`, `src/drm/render_planner.rs`, `src/drm/kms_submit.rs`, and `src/drm.rs` to carry `BufferReleaseToken` through `SceneItem`, `DirectScanoutCandidate`, `SubmittedFrame`, and `ExternalScanoutFb`, remove `in_flight_releases` / `deferred_releases` / `retired_candidates`, clear external fbs after blocking `power_off_output` / `deactivate_output_crtc`, and drain `state.drain_pending_buffer_releases(dispatcher)` at DRM transition points. Update `output_pipeline.rs` unit tests (replacing `extend_in_flight_releases_accumulates_across_failed_attempts` with `composited_and_direct_scanout_tokens_release_only_after_kms_leaves_buffer` using `ExternalScanoutFb::test_dummy`).

**Tests:**
- `src/sync.rs`:
  - `buffer_release_token_queues_release_only_when_last_clone_drops`: clones a token for surface + output A + output B; drops surface (`queue.is_empty()`), drops output A (`queue.is_empty()`), drops output B (release queued and dispatched once!).
- `src/wayland_objects/wl_surface.rs`:
  - `hidden_surface_buffer_replacement_and_destroy_release_without_output_render`: commits buffer 1, replaces with buffer 2 (no DRM render!), asserts `ClientAction::ReleaseBuffer` for buffer 1 is immediately queued; then destroys surface and asserts `ReleaseBuffer` for buffer 2 is immediately queued.
- `src/drm/output_pipeline.rs`:
  - `composited_and_direct_scanout_tokens_release_only_after_kms_leaves_buffer`: verifies composited token drops on `finish_page_flip`, and direct-scanout token stays alive across its own `finish_page_flip` (in `displayed_external_fb`) and across the next submit (in `retiring_external_fb`), releasing only when the next frame's `finish_page_flip` completes (or `clear_external_scanout_fbs()`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- sync:: output_pipeline wl_surface::tests drm::`

**Commit:** `Use refcounted output-independent buffer release tokens across surfaces and outputs`

---

## Phase M3c-P2: Output-Scoped, Plan-Time Captured Frame Callbacks (`5-#13`)

**Goal:** Capture `wl_surface.frame` callbacks at frame-plan time only for surviving rendered surfaces owned by the presenting output, dispatch those exact captured callback IDs via `ClientAction::CompleteFrameCallbacks`, and restore them onto their surfaces if rendering or submission fails.

**Edit:**
- `src/clients.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/drm/output_pipeline.rs`
- `src/drm/render_planner.rs`
- `src/drm/kms_submit.rs`
- `src/drm.rs`

**Contracts:**

1. **`ClientAction::CompleteFrameCallbacks` (`src/clients.rs`):**
- Replace `ClientAction::CompleteSurfaceFrameCallbacks { surfaces: Vec<Resolved<WlSurfaceId>>, time_msec: u32 }` (and dead `Client::complete_surface_frame_callbacks`) with:
  ```rust
  CompleteFrameCallbacks {
      callbacks: Vec<Resolved<crate::protocol_generated::WlCallbackId>>,
      time_msec: u32,
  },
  ```
- Handle in `Client::process` (`src/clients.rs:4566`, using generational `callback.exists(state)` — NEVER `self.contains_object`, which would panic on Wayland ID reuse!):
  ```rust
  CompleteFrameCallbacks { callbacks, time_msec } => {
      use crate::wayland_objects::wl_display::WlDisplay;
      let display = WlDisplay::default();
      for callback in callbacks {
          if !callback.exists(state) {
              continue;
          }
          callback.rref(state).done(time_msec, &mut dispatcher);
          self.delete_id(&display, state, &mut dispatcher, callback.wayland_id().into());
      }
  }
  ```

2. **`WlSurface::restore_frame_callbacks` (`src/wayland_objects/wl_surface.rs`):**
- Keep `take_frame_callbacks(&mut self) -> Vec<Resolved<WlCallbackId>>` (`4190`).
- Add:
  ```rust
  pub fn restore_frame_callbacks(&mut self, callbacks: Vec<Resolved<WlCallbackId>>) {
      if callbacks.is_empty() {
          return;
      }
      self.on_screen.frame_callbacks.splice(0..0, callbacks);
  }
  ```

3. **Output ownership predicate & plan-time capture (`src/drm.rs`, `src/drm/render_planner.rs`):**
- Pure predicate in `src/drm.rs`:
  ```rust
  fn surface_frame_callbacks_owned_by_output(
      active_output: Option<OutputId>,
      presenting_output: OutputId,
      active_output_wants_crtc: bool,
  ) -> bool {
      match active_output {
          Some(active) if active == presenting_output => true,
          None => true,
          Some(_) => !active_output_wants_crtc,
      }
  }
  ```
- Helper `take_plan_frame_callbacks(state: &mut State, output_id: OutputId, in_frame_surfaces: &[SurfaceKey]) -> Vec<(SurfaceKey, Vec<Resolved<WlCallbackId>>)>`:
  - For each `surface_key` in `in_frame_surfaces`:
    - Look up `active_output = surface_key.try_ref(state).and_then(|s| s.active_output_id())`.
    - Compute `active_wants_crtc = active_output.is_some_and(|id| state.output_wants_crtc(id))`.
    - If `surface_frame_callbacks_owned_by_output(active_output, output_id, active_wants_crtc)`:
      - Take `callbacks = surface_key.try_ref_mut(state).map(|s| s.take_frame_callbacks()).unwrap_or_default()`.
      - If `!callbacks.is_empty()`, push `(surface_key, callbacks)`.
- Helper `restore_plan_frame_callbacks(state: &mut State, captured: Vec<(SurfaceKey, Vec<Resolved<WlCallbackId>>)>)`:
  - For each `(surface_key, callbacks)` in `captured`, if `let Some(surface) = surface_key.try_ref_mut(state)` call `surface.restore_frame_callbacks(callbacks)`.
- Update `dispatch_submission_frame_callbacks`:
  ```rust
  fn dispatch_submission_frame_callbacks(
      captured_callbacks: &[(SurfaceKey, Vec<Resolved<WlCallbackId>>)],
      frame_time_msec: u32,
      dispatcher: &mut Dispatcher,
  )
  ```
  Groups callback IDs by `ClientId` (`callback.client_id()`) and dispatches `ClientAction::CompleteFrameCallbacks { callbacks, time_msec: frame_time_msec }`.
- Rename `frame_callback_surfaces` -> `in_frame_surfaces: Vec<SurfaceKey>` on `FramePlan`, `OutputSubmission` (`src/drm.rs`, `src/drm/output_pipeline.rs`), and `kms_submit::submit_*` (`src/drm/kms_submit.rs`), and rename `callback_surfaces` -> `in_frame_surfaces` on `SubmittedFrameRegistration` (`src/drm.rs:2030`) (`in_frame_surfaces` is passed to `commit_gate::note_latched` — unchanged semantics!).
- Store `captured_frame_callbacks: Vec<(SurfaceKey, Vec<Resolved<WlCallbackId>>)>` strictly on **`OutputRenderPlan`** (NOT `FramePlan`, since `build_frame_plan` has no `&mut State`):
  - Call `take_plan_frame_callbacks(state, logical_output_id, &frame.in_frame_surfaces)` in `collect_output_render_plan` AND `collect_protected_output_render_plan` right **after** `build_frame_plan` (so only surviving rendered + software-cursor surfaces are captured, never culled/failed-import surfaces!).
  - In `DrmOutputModel::render_frame`:
    - On direct-scanout `Ok`, `NoPresent`, software-cursor fallback `Ok`, and composited `Ok`: call `dispatch_submission_frame_callbacks(&captured_frame_callbacks, frame_time_msec, dispatcher)`.
    - On direct-scanout `Err` fallback plan rebuild (`8521`) and composited software-cursor fallback rebuild (`8747`): simply keep the already-captured `captured_frame_callbacks` unchanged (no re-capture needed because `collect_submission_metadata(&items, &software_cursor_items)` already included all software cursor surfaces in the initial plan, and avoiding re-borrowing `state` while `drm` is live!).
    - On ALL render-failure and atomic-submit-failure branches (primary `render_output` `Err`, fallback `render_output` `Err`, all 3 submit-failure branches — both `DiscardAndRetry` and `DeviceLost`): call `restore_plan_frame_callbacks(state, captured_frame_callbacks)` BEFORE returning (after ending any `drm` borrow)! (Also on `DeviceLost`, restoring keeps callbacks on the surface so any surviving GPU can still present them!)

**Steps:**
1. Update `src/clients.rs`: replace `ClientAction::CompleteSurfaceFrameCallbacks` with `CompleteFrameCallbacks` (using `callback.exists(state)`) and remove `Client::complete_surface_frame_callbacks`.
2. Add `WlSurface::restore_frame_callbacks` in `src/wayland_objects/wl_surface.rs`.
3. Update `src/drm/output_pipeline.rs`, `src/drm/render_planner.rs`, `src/drm/kms_submit.rs`, and `src/drm.rs` with `surface_frame_callbacks_owned_by_output`, `take_plan_frame_callbacks`, `restore_plan_frame_callbacks`, `in_frame_surfaces` rename, `OutputRenderPlan::captured_frame_callbacks`, and restore on every failure branch in `render_frame`. Update `submission_metadata_*` tests (`src/drm.rs:16494-16575`) and `output_pipeline::tests::test_submission` for `in_frame_surfaces`.

**Tests:**
- `src/drm.rs`:
  - `surface_frame_callbacks_owned_by_output_scopes_spanning_surfaces_and_handles_unlit_primary`: verifies `Some(out_a)` returns `true` for `out_a`, `false` for `out_b` when `out_a` wants CRTC, `true` for `out_b` when `out_a` is powered off/unlit, and `None` returns `true` for presenting output.
  - `plan_time_frame_callbacks_are_not_stolen_by_later_commits_and_restore_on_failure`: attaches callback C1, captures via `take_plan_frame_callbacks`, attaches callback C2 on the same surface -> verifies C1 is captured and C2 remains on surface; then restores C1 via `restore_plan_frame_callbacks` and verifies `[C1, C2]` order is preserved on surface!

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm:: wl_surface::tests commit_gate clients::`

**Commit:** `Scope frame callbacks to owning output and capture them at plan time with failure rollback`

---

## Phase M3c-P3: Lock-Screen Cursor Rendering (`5-#11`, `2-#11a`, User Choice: Option B)

**Goal:** Render seat0's cursor (hardware cursor plane or software cursor fallback, including animated cursor delay) on protected lock-screen frames whenever seat0 has pointer focus on a mapped lock surface owned by the active session-lock client — showing the compositor's default cursor by default unless the lock client sets its own cursor or explicitly hides it via `wl_pointer.set_cursor(serial, None)`, while never leaking desktop cursors or drawing a cursor when abandoned/red-screened or unfocused.

**Edit:**
- `src/cursor.rs`
- `src/seat.rs`
- `src/wayland_objects/wl_pointer.rs`
- `src/wayland_objects/ext_session_lock_v1.rs`
- `src/input/focus.rs`
- `src/drm/render_planner.rs`
- `src/drm.rs`

**Contracts:**

1. **Expose `CursorState::owner_client_id` (`src/cursor.rs:438`) & add `SeatState` helpers (`src/seat.rs`):**
- In `src/cursor.rs`: change `fn owner_client_id(&self) -> Option<ClientId>` to `pub fn owner_client_id(&self) -> Option<ClientId>` (returns `Some(client_id)` for `CursorOwner::Client(client_id)` named cursors and `CursorSource::Surface`, and `None` for `CursorOwner::Compositor` or hidden cursor).
- In `src/seat.rs`:
  - Next to `set_default_cursor` (`src/seat.rs:1588`):
    ```rust
    /// Unconditionally resets the seat cursor to the compositor default icon
    /// (replacing any client cursor or compositor resize/decoration icon).
    pub fn reset_default_cursor(&mut self) -> bool {
        self.cursor.set_default_named_cursor()
    }
    ```
  - Next to `cursor_is_visible` (`src/seat.rs:1664`):
    ```rust
    pub fn cursor_owner_client_id(&self) -> Option<ClientId> {
        self.cursor.owner_client_id()
    }
    ```
  - In `release_seat_input` (`src/seat.rs:2316`): capture `let previous_cursor_owner = state.seats[seat].cursor_owner_client_id();`, call `let changed = state.seats[seat].reset_default_cursor();`, and if `changed`, if `let Some(prev_owner) = previous_cursor_owner`, dispatch `ClientAction::RefreshSurfaceOutputs` to `prev_owner` (matching `wl_pointer.rs` and `update_idle_pointer_cursor` at `seat.rs:2832`) so locking while hovering a window resize border resets a stale compositor resize icon (e.g. `ew-resize`) back to the standard `default`/`left_ptr` cursor and refreshes any displaced client cursor surface outputs.

2. **Allow focused `wl_pointer.set_cursor(serial, None)` to hide the compositor default cursor (`src/wayland_objects/wl_pointer.rs:195-222`):**
- After `pointer_cursor_request_allowed(client.client_id(), serial)` succeeds, `client` is verified to hold pointer focus and a valid enter/press serial.
- Capture `let previous_cursor_owner = state.seats[self.seat].cursor_owner_client_id();` before updating the cursor.
- In the `None` arm (`wl_pointer.rs:196`): replace `state.seats[self.seat].clear_cursor_for_client(client.client_id())` with `state.seats[self.seat].clear_cursor()`, so calling `wl_pointer.set_cursor(valid_serial, None, 0, 0)` hides both client-owned cursors and the compositor default cursor (required for Option B lock clients and Wayland `wl_pointer.set_cursor` compliance). Keep `CursorState::clear_for_client` (still used on client disconnect at `seat.rs:1420`) and `SeatState::clear_cursor_for_client` (covered by unit test `seat.rs:9854`) unchanged.
- When `cursor_changed` is `true`, if `let Some(prev_owner) = previous_cursor_owner` and `prev_owner != client.client_id()`, also dispatch `ClientAction::RefreshSurfaceOutputs` to `prev_owner` (matching `update_idle_pointer_cursor` at `seat.rs:2832`) in addition to `client.client_id()`.

3. **Restore seat cursors & pointer focus on unlock / non-abandoned cancel (`src/wayland_objects/ext_session_lock_v1.rs:207-247`, `src/input/focus.rs:328-340`):**
- In `src/input/focus.rs:334` (`restore_keyboard_focus_after_unlock`): change `refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);` to `crate::seat::refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);` so idle/decoration/split-handle hover cursors also restore immediately upon unlock.
- In `src/wayland_objects/ext_session_lock_v1.rs::release_lock`:
  - Factor a small helper `restore_seats_after_unlock(state: &mut State, dispatcher: &mut ClientDispatcher, saved_seat0_keyboard: Option<SurfaceFocus>)`:
    - For every `seat` in `state.seats.ids()`:
      - Capture `let previous_cursor_owner = state.seats[seat].cursor_owner_client_id();`
      - Call `let changed = state.seats[seat].reset_default_cursor();`
      - If `changed`, if `let Some(prev_owner) = previous_cursor_owner`, dispatch `ClientAction::RefreshSurfaceOutputs` to `prev_owner`.
    - Call `crate::input::focus::restore_keyboard_focus_after_unlock(state, dispatcher, SeatId::SEAT0, saved_seat0_keyboard)`.
    - For every `seat != SeatId::SEAT0`: take `saved = state.seats[seat].pre_lock_keyboard_focus.take()` and call `crate::input::focus::restore_keyboard_focus_after_unlock(state, dispatcher, seat, saved)`.
  - In `if unlock`: call `state.session_lock.unlock();` then `restore_seats_after_unlock(state, dispatcher, saved_focus.keyboard);`.
  - In `else` (`cancel_pending`): call `state.session_lock.cancel_pending();`; if `state.session_lock.phase() == crate::session_lock::SessionLockPhase::Unlocked`, also call `restore_seats_after_unlock(state, dispatcher, saved_focus.keyboard);`. (When `cancel_pending` transitions to `Abandoned` because `replaces_abandoned == true`, do NOT restore desktop focus or cursors!)
- In `ExtSessionLockV1::on_client_disconnect` (`src/wayland_objects/ext_session_lock_v1.rs:129-155`):
  - Harden `owns_session` (line 142) with `&& lock.client_id() == self.client_id` (matching `release_lock` at line 217).
  - Capture `let saved_focus = state.session_lock.pre_lock_focus();` BEFORE `state.session_lock.cancel_pending()`.
  - In the `else` (`!self.locked_notified`) branch right after `state.session_lock.cancel_pending();`:
    ```rust
    if state.session_lock.phase() == crate::session_lock::SessionLockPhase::Unlocked {
        restore_seats_after_unlock(state, dispatcher, saved_focus.keyboard);
    }
    ```
    (Because `reset_default_cursor()` switches the cursor owner to `CursorOwner::Compositor`, the subsequent `seat.remove_client(self.id)` -> `cursor.clear_for_client(self.id)` in `src/clients.rs:4855` preserves the restored default cursor, while `replaces_abandoned == true` stays `Abandoned` and skips restoration.)

4. **Per-output lock-screen cursor gate (`src/drm.rs`):**
```rust
fn lock_cursor_allowed_for_seat(
    lock_owner: Option<ClientId>,
    shows_lock_surface: bool,
    pointer_focus_client: Option<ClientId>,
    cursor_is_visible: bool,
    cursor_owner: Option<ClientId>,
) -> bool {
    let Some(lock_owner) = lock_owner else {
        return false;
    };
    if !shows_lock_surface || pointer_focus_client != Some(lock_owner) {
        return false;
    }
    cursor_is_visible && (cursor_owner == Some(lock_owner) || cursor_owner.is_none())
}

fn seat0_lock_cursor_allowed(state: &State, output_id: OutputId) -> bool {
    let lock_owner = state.session_lock.owner();
    let shows_lock_surface = state.session_lock.shows_lock_surface(output_id);
    let seat0 = &state.seats[SeatId::SEAT0];
    let pointer_focus_client = seat0.pointer_focus.map(|focus| focus.target.surface.client_id());
    let cursor_is_visible = seat0.cursor_is_visible();
    let cursor_owner = seat0.cursor_owner_client_id();
    lock_cursor_allowed_for_seat(
        lock_owner,
        shows_lock_surface,
        pointer_focus_client,
        cursor_is_visible,
        cursor_owner,
    )
}
```
Notice every invariant this enforces:
- `Unlocked` / `Abandoned` (`lock_owner == None`) -> `false` (no cursor on red/blank abandoned screen).
- Unmapped black-blank output on a multi-output lock screen (`shows_lock_surface == false`) -> `false` (no overhanging cursor slice ever draws onto an unmapped black output).
- Pointer not on a mapped lock surface (`pointer_focus_client != Some(lock_owner)`) -> `false`.
- Lock client explicitly hid cursor via `wl_pointer.set_cursor(serial, None)` (`cursor_is_visible == false`) -> `false`.
- Stale desktop client cursor (`cursor_owner == Some(other_client)`) -> `false` (never leaks desktop cursors).
- Compositor default cursor (`cursor_is_visible == true, cursor_owner == None`) over a mapped lock surface (`shows_lock_surface == true && pointer_focus_client == Some(lock_owner)`) -> `true` (Option B default cursor).
- Lock client's own surface or `wp_cursor_shape_device_v1` named cursor (`cursor_is_visible == true, cursor_owner == Some(lock_owner)`) -> `true`.

5. **Protected output render plan with lock cursor (`src/drm/render_planner.rs`, `src/drm.rs`):**
- Pass `frame_time_msec: u32` into `collect_protected_output_render_plan` (`src/drm/render_planner.rs:38, 252`).
- Add `collect_seat0_lock_cursor` in `src/drm.rs` with exact signature:
  ```rust
  fn collect_seat0_lock_cursor(
      state: &mut State,
      drm_id: DrmId,
      drm_crtc_id: u32,
      output_id: OutputId,
      output_bounds: RectI,
      frame_time_msec: u32,
      output_scale: crate::state::FractionalScale,
  ) -> (Vec<SceneItem>, Option<CursorPlaneCandidate>, Option<u32>)
  ```
  Implementation (matching `collect_render_items_for_output_view` at `src/drm.rs:11939-11979`):
  - First check `if !seat0_draws_cursor(state) { return (Vec::new(), None, None); }`.
  - Compute `let output_color = output_color_description(state, output_id);`.
  - Request `seat0_cursor_plane_request(state, output_id, frame_time_msec)`, check `drm.output_mut(drm_crtc_id).is_some_and(DrmOutput::cursor_plane_available)`, and call `drm.collect_cursor_plane_candidate(drm_crtc_id, request)`; record `let mut cursor_animation_delay_msec = if cursor_plane.is_some() { request.next_frame_in_msec } else { None };`.
  - Call `let (software_cursor_items, software_cursor_animation_delay_msec) = collect_software_cursor_items(state, SeatId::SEAT0, drm_id, drm_crtc_id, output_bounds, frame_time_msec, output_scale, &output_color);`.
  - Merge animation delay: `if cursor_animation_delay_msec.is_none() { cursor_animation_delay_msec = software_cursor_animation_delay_msec; }`.
  - Return `(software_cursor_items, cursor_plane, cursor_animation_delay_msec)`.
- In `collect_protected_output_render_plan`:
  - Call `collect_protected_scene(...)` as today (returns `(items, frame_elements)`).
  - If `super::seat0_lock_cursor_allowed(state, logical_output_id)`:
    - Call `super::collect_seat0_lock_cursor(state, drm_id, drm_crtc_id, logical_output_id, global_bounds, frame_time_msec, output_scale)`.
  - Else: `(Vec::new(), None, None)` (ensures any previously displayed desktop hardware cursor plane is cleared).
  - Apply `translate_scene_items(&mut software_cursor_items, -global_bounds.x, -global_bounds.y)` and `scale_scene_items(&mut software_cursor_items, output_scale)` (matching `collect_output_render_plan`).
  - Pass `software_cursor_items`, `cursor_plane`, and `protected = true` into `build_frame_plan`, capture frame callbacks via `take_plan_frame_callbacks`, and populate `cursor_animation_delay_msec` in `OutputRenderPlan`.
  - Keep `capture_cursor_overlay` `None` when `protected == true` (capture stays blocked while locked).

**Steps:**
1. Make `CursorState::owner_client_id` `pub` in `src/cursor.rs`.
2. Add `SeatState::reset_default_cursor` and `SeatState::cursor_owner_client_id` in `src/seat.rs`, and update `release_seat_input` (`src/seat.rs:2316`) to call `reset_default_cursor()`.
3. Update `WlPointer::SetCursor` (`src/wayland_objects/wl_pointer.rs:195-222`) to use `clear_cursor()` on `surface: None` (and dispatch `RefreshSurfaceOutputs` to `previous_cursor_owner` when different from `client.client_id()`).
4. Update `restore_keyboard_focus_after_unlock` (`src/input/focus.rs:334`) to call `crate::seat::refresh_pointer_focus_at`, and update BOTH `release_lock` (`src/wayland_objects/ext_session_lock_v1.rs:207-247`) and `ExtSessionLockV1::on_client_disconnect` (`src/wayland_objects/ext_session_lock_v1.rs:129-155`) to reset seat cursors and restore focus whenever `unlock` or `cancel_pending` transitions to `SessionLockPhase::Unlocked`.
5. Add `lock_cursor_allowed_for_seat`, `seat0_lock_cursor_allowed`, and `collect_seat0_lock_cursor` in `src/drm.rs`.
6. Update `collect_protected_output_render_plan` in `src/drm/render_planner.rs` to accept `frame_time_msec`, collect seat0's lock cursor when allowed for `logical_output_id`, translate/scale `software_cursor_items`, pass into `build_frame_plan`, and forward `cursor_animation_delay_msec`.

**Tests:**
- `src/wayland_objects/wl_pointer.rs`:
  - `set_cursor_none_hides_compositor_default_cursor`: installs the compositor default cursor on `seat0`, gives `client` pointer focus + valid enter serial, sends `SetCursor { serial, surface: None, 0, 0 }`, and verifies `seat0.visible_cursor_source().is_none()` and `seat0.cursor_is_visible() == false`.
  - `set_cursor_none_dispatches_refresh_to_previous_cursor_owner`: sets a surface cursor owned by client 1, gives pointer focus + enter serial to client 2, sends `SetCursor { serial, surface: None, 0, 0 }` from client 2, and verifies `seat0.visible_cursor_source().is_none()` AND `dispatcher` queued `ClientAction::RefreshSurfaceOutputs` for client 1 (and client 2).
- `src/seat.rs` (`mod xdg_seat_tests`):
  - `reset_default_cursor_replaces_compositor_resize_icon_with_default`: caches **both** `"default"` and `"ew-resize"` via `seat.test_cache_cursor_icon(...)` (so the test is deterministic without an on-disk xcursor theme), installs compositor `"ew-resize"`, calls `reset_default_cursor()`, and verifies the visible cursor is now `"default"` with `owner_client_id == None`.
- `src/wayland_objects/ext_session_lock_v1.rs` (add a `#[cfg(test)] mod tests` module):
  - `unlock_after_lock_client_hid_cursor_restores_default_cursor`: seeds `"default"` via `state.seats.seat0.test_cache_cursor_icon("default", ...)` so the test is deterministic without an on-disk xcursor theme, locks the session, hides `seat0`'s cursor via `seat0.clear_cursor()`, unlocks via `unlock_and_destroy`, and verifies `seat0.cursor_is_visible()` is restored to the compositor default cursor — and tests both (a) pending lock destroyed before `locked` returning to `Unlocked` and (b) pending lock client disconnect (`on_client_disconnect`) before `locked` returning to `Unlocked`, while confirming an `Abandoned` replacement does NOT restore cursor/desktop focus.
- `src/drm.rs`:
  - `lock_cursor_allowed_for_option_b_cases`: tests all 8 cases of `lock_cursor_allowed_for_seat` AND a `State`-level `seat0_lock_cursor_allowed(&state, output_id)` check:
    - `lock_owner == None` (`Unlocked` / `Abandoned`) with `shows_lock_surface == true` and visible default cursor -> `false`
    - `lock_owner == Some(1)`, `shows_lock_surface == false` (unmapped black-blank output on multi-output lock) -> `false`
    - `lock_owner == Some(1)`, `shows_lock_surface == true`, `pointer_focus == None` with visible default cursor -> `false`
    - `lock_owner == Some(1)`, `shows_lock_surface == true`, `pointer_focus == Some(2)` (desktop client) -> `false`
    - `lock_owner == Some(1)`, `shows_lock_surface == true`, `pointer_focus == Some(1)`, `cursor_is_visible == false` (hidden via `set_cursor(None)`) -> `false`
    - `lock_owner == Some(1)`, `shows_lock_surface == true`, `pointer_focus == Some(1)`, `cursor_is_visible == true`, `cursor_owner == Some(2)` (stale desktop client cursor) -> `false`
    - `lock_owner == Some(1)`, `shows_lock_surface == true`, `pointer_focus == Some(1)`, `cursor_is_visible == true`, `cursor_owner == None` (compositor default cursor over mapped lock surface) -> `true`
    - `lock_owner == Some(1)`, `shows_lock_surface == true`, `pointer_focus == Some(1)`, `cursor_is_visible == true`, `cursor_owner == Some(1)` (lock client's own cursor) -> `true`
    - Plus `State`-level verification of `seat0_lock_cursor_allowed(&state, mapped_output) == true` and `seat0_lock_cursor_allowed(&state, unmapped_output) == false`.
- Existing tests (`ext_session_lock_surface_v1::*`, `ext_session_lock_v1::*`, `overlay_step_is_skipped_while_session_is_locked`, `clear_for_client_does_not_clear_compositor_default`, `explicit_client_cursor_clear_can_be_followed_by_default_fallback`) remain green.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- lock_cursor wl_pointer::tests cursor:: reset_default_cursor ext_session_lock drm::`
- Full suite after M3c-P3: `cargo test`

**Commit:** `Render default and lock-client cursors on mapped session-lock surfaces`
