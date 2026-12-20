---
name: First frame does the modeset
overview: "At startup tema commits an uncleared scanout buffer before anything has been drawn, so the screen shows white until the first frame (2.3 s later, on the first pointer motion). Request a frame as soon as each output exists, and let that first rendered frame carry the KMS modeset, as wlroots and Weston do. Apply the same deferred commit after a VT switch back."
todos:
  - id: f1-first-frame
    content: "Phase 1: Request a ModeChange frame for every output right after it is created in udev.rs"
    status: completed
  - id: f2-deferred-startup
    content: "Phase 2: init_drm_output only TEST_ONLY-checks the plane state; the first composited commit adds ALLOW_MODESET and the full plane geometry"
    status: completed
  - id: f3-deferred-restore
    content: "Phase 3: VT restore TEST_ONLY-checks the modeset and defers ACTIVE, MODE_ID, connector CRTC_ID and the plane to the first frame after resume"
    status: completed
  - id: f4-verify
    content: "Phase 4: Automated checks, then AMD startup and VT-switch checks with Vulkan and OpenGL"
    status: pending
isProject: false
---

# First frame does the modeset

## Why

The log at `~/tmp/LOG.txt` shows:

- At 0.100 s two 3840x2160 scanout buffers are allocated with the AMD DCC modifier `144115188757659396`.
- `init_drm_output` ([src/drm.rs](src/drm.rs) ~3090-3155) then commits buffer 0 on the primary plane with `ALLOW_MODESET`. Nothing has been rendered into it. The CRTC was showing framebuffer 401 from the previous session; that is replaced by the uncleared buffer, which displays as white.
- No frame is requested at startup. `OutputScheduler` `Start` ([src/scheduler/output_scheduler.rs](src/scheduler/output_scheduler.rs) ~463) only syncs the mode and arms its timer. The first `submit_render_buffer` happens at 2.323 s, on the first pointer motion. That frame clears to `OUTPUT_BACKGROUND` (grey 40/40/40).

How the others do it:

- wlroots: the modeset is part of the first output commit that carries a rendered buffer (`state->modeset` adds `DRM_MODE_ATOMIC_ALLOW_MODESET`, `backend/drm/atomic.c` ~652, `libliftoff.c` ~421). The compositor renders on the output's first `frame` event.
- Weston: `drm_output_repaint` builds a pending state with the rendered buffer; `kms.c` ~1606 adds `ALLOW_MODESET` on that commit.
- Jay: performs the modeset in a transaction once the output has content (`backends/metal/transaction.rs` ~983 TEST_ONLY, ~1008 commit).

Tema should do the same: a TEST_ONLY check when the output is created, a frame requested immediately, and the first composited commit applies the plane (and, after a VT switch, the CRTC/connector) state.

Facts the phases rely on:

- `find_valid_connectors` (~3306) only picks CRTCs that are already `ACTIVE`, and the startup commit sets only primary-plane properties. It does not set `MODE_ID`, `ACTIVE`, or connector `CRTC_ID`. Phase 2 keeps exactly that property set.
- `OutputPipeline::new` ([src/drm/output_pipeline.rs](src/drm/output_pipeline.rs) ~60) starts with `displayed_buffer_index = 0`, `render_buffer_index = 1`, `force_full_redraw = true`. So the first frame renders buffer 1 with full damage and no preserved contents, which is a full clear. Buffer 0 is first drawn on the second frame, also with full damage because its `buffer_age()` is `None`.
- `submit_render_buffer` (~2250) sets only `FB_ID` and `CRTC_ID` on the primary plane, plus the cursor plane, `IN_FENCE_FD`, `FB_DAMAGE_CLIPS`, color, and VRR, with `PAGE_FLIP_EVENT | NONBLOCK`. It relies on the plane geometry the startup commit installed.
- `submit_direct_scanout` (~2480) already sets the full plane geometry, but with the client's buffer size.
- `restore_output` (~1701) runs after a VT switch back. It builds `restore_modeset_request` (~1880) with `ACTIVE=1`, `MODE_ID`, connector `CRTC_ID`, and the plane using `output.render_buffer()`. That is the back buffer, which may never have been drawn, or may be one frame old. It commits with `ALLOW_MODESET` (blocking), swaps `crtc.mode_id` and destroys the previous blob on success, then `reset_after_session_resume`, `resume_commits`, and `queue_pending_damage(bounds)`. `OutputSchedulerAction::Restored` then `maybe_resume_after_restore` requests a `ModeChange` frame (output_scheduler.rs ~303).
- `RequestFrameReason::ModeChange` sets `allow_immediate` (frame_clock.rs ~343), so the first frame renders without waiting for vblank history.
- `ALLOW_MODESET` together with `NONBLOCK | PAGE_FLIP_EVENT` is a valid atomic commit. When the mode does not actually change, the kernel does not do a full modeset (`drm_atomic_crtc_needs_modeset` is false), so the display does not blank.

## Phase 1: Request the first frame at startup

- In [src/udev.rs](src/udev.rs) (~761-776), after the loop that starts each output's scheduler and `DrmOutputModel`, and after `sync_output_nodes_for_backend(state, drm_id)`, call `crate::drm::request_output_frame(state, output_id, RequestFrameReason::ModeChange, dispatcher)` for every output created in that loop. Collect the `output_id`s in the loop.
  - Request it here, not from `OutputSchedulerAction::Start`: both models have been started, and `state.output_crtc_id(output_id)` and the output layout are populated, which `render_frame` (drm.rs ~4801) needs.
  - `request_output_frame` already checks `state.backend_for_output`.
- Check that `render_frame` produces full damage on this frame: `scene_change_damage` returns full bounds when `force_full_redraw` is true (render_planner.rs ~346), and the `damage.is_empty()` early-out (drm.rs ~4994) is not taken.
- After this phase alone the white still shows, but only until the first frame (about one refresh) instead of until the first input event.
- Test: there is no harness for `udev.rs` bring-up. If a unit test is practical, assert that the bring-up path queues an `OutputSchedulerAction::RequestFrame { reason: ModeChange }` for each output. Otherwise rely on Phase 4's log check (first `submit_render_buffer` within a few hundred milliseconds of startup).

## Phase 2: Defer the startup plane commit to the first frame

- Add a field on `DrmOutput` (drm.rs ~189): `pending_modeset: Option<PendingModeset>`.
  - `PendingModeset` holds what the first commit must add. For startup it is the primary-plane geometry only (CRTC_X/Y/W/H = 0,0,hdisplay,vdisplay and SRC_X/Y/W/H = 0,0,hdisplay<<16,vdisplay<<16). Phase 3 extends it with the CRTC/connector state. A struct, not a bool, so Phase 3 can add fields.
- `init_drm_output` (~3090-3155):
  - Keep building the same `changes` (primary-plane `FB_ID` = buffer 0, `CRTC_ID`, geometry).
  - Commit it with `ALLOW_MODESET | TEST_ONLY` instead of applying it. On error keep today's `Err("initial modeset ...")` so a bad connector is still skipped.
  - Set `pending_modeset: Some(...)` on the new `DrmOutput`.
- Extract a helper that appends the full primary-plane geometry for a given width and height. Use it in `init_drm_output`, `submit_direct_scanout` (~2512-2551), `restore_modeset_request`, and the pending path below.
- `submit_render_buffer` (~2250): when `pending_modeset` is `Some`:
  - Add the plane geometry for the render buffer size on every attempt.
  - Commit with `PAGE_FLIP_EVENT | NONBLOCK | ALLOW_MODESET`.
  - On the successful attempt, set `pending_modeset = None` next to the existing `allow_fb_damage_clips` / `allow_in_fence_fd` updates.
  - Failed attempts keep `pending_modeset`. The existing EINVAL retry loop over damage clips and `IN_FENCE_FD` stays unchanged.
- Direct scanout: while `pending_modeset` is `Some`, do not try it. The simplest place is `build_frame_plan` (render_planner.rs ~177), next to the `protected` check, or the `direct_scanout` handling in `render_frame` (~4912). The first commit must be a composited buffer whose size matches the mode.
- `DrmOutput` keeps `displayed_buffer_index = 0` until the first flip. Nothing tema rendered is on screen before that flip; framebuffer 401 from the previous session is. Only `finish_page_flip` updates it, so no change is needed there.
- Tests (drm.rs `presentation_timing_tests`, pure helpers like Phase 7's):
  - A helper that returns the commit flags for `(pending_modeset)`: `PAGE_FLIP_EVENT | NONBLOCK`, plus `ALLOW_MODESET` when pending.
  - A helper that decides direct scanout is skipped while pending.
  - If practical, a test that the geometry helper writes 8 properties with `SRC_*` in 16.16 fixed point.

## Phase 3: Defer the VT-restore modeset to the first frame after resume

- `restore_output` (~1701):
  - Keep `refresh_retained_output` and the mode-blob creation.
  - Build `restore_modeset_request` as today, but commit it with `ALLOW_MODESET | TEST_ONLY`. On error destroy the new blob and return `OutputRestoreError::Modeset` as today, so the caller (`restore_outputs_in_place`, ~5512) still removes only that output.
  - On success do not swap `crtc.mode_id` yet. Store `pending_modeset: Some(PendingModeset { crtc: Some(PendingCrtc { mode_blob_id }), .. })` with the plane geometry, then keep `reset_after_session_resume`, `resume_commits`, and `queue_pending_damage(bounds)`.
  - If a `pending_modeset` with a mode blob was already there (two restores without a frame in between), destroy the older blob first.
- Extend the Phase 2 pending path in `submit_render_buffer`: when `PendingModeset` has CRTC state, also add `ACTIVE=1`, `MODE_ID = mode_blob_id`, and connector `CRTC_ID`, using the same handles `restore_modeset_request` uses (`crtc.active_prop`, `crtc.mode_id_prop`, `connector.crtc_id_prop`).
  - On the successful commit, do the swap that `restore_output` does today: `crtc.mode_id = mode_blob_id`, `crtc.active = true`, and destroy the previous blob if it is nonzero and different.
  - Failed attempts keep the pending state and the blob.
- Remove the now-unused blocking restore commit. `restore_modeset_request` keeps building the request for the TEST_ONLY check. Using `render_buffer()` in that test is fine, because the real commit uses whichever buffer the first frame rendered.
- After this phase the screen keeps whatever the other VT showed until tema's first frame after resume. It never shows the back buffer.
- Session pause: `quiesce` (output_pipeline.rs ~237) is unchanged. If the session pauses while `pending_modeset` is set, the next restore replaces it.
- Tests:
  - A pure helper that decides which extra properties a pending commit needs (`plane only` vs `plane + CRTC + connector`).
  - Restore twice without a frame and assert the first blob would be destroyed. If that needs a real fd, test the decision helper only.

## Phase 4: Verification

- Automated: `cargo fmt --check`, `cargo check --offline --bin tema`, `cargo test --offline --bin tema` for the `drm`, `scheduler`, and `vulkan` filters.
- Manual on AMD, `renderer = "vulkan"`:
  - Start tema without touching the mouse. The screen goes from the previous image straight to grey, with no white. In the log, the first `submit_render_buffer` is within a few hundred milliseconds of `Preallocated DRM cursor plane slot`, not on the first pointer motion.
  - The hardware cursor appears on that first frame.
  - Switch to another VT and back. No white or stale frame; the desktop comes back on the first frame. No `restore` errors in the log.
  - No amdgpu errors in `journalctl -k`.
- Repeat with `renderer = "opengl"`.

## Not in this plan

- Why amdgpu rejects `FB_DAMAGE_CLIPS` on that first commit. The retry already disables the property for the session.
- Setting `MODE_ID` at startup (tema keeps the mode the CRTC already has).
- Hotplug of new connectors. Tema only creates outputs at bring-up.
