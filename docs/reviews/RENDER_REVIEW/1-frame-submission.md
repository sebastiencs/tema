## Review: per-output frame path (`src/drm.rs`, `src/drm/output_pipeline.rs`, `src/drm/kms_submit.rs`)

Read-only review; nothing was built or run. Every finding is from reading the code. Kernel behaviour is stated from memory of DRM semantics and is flagged where it carries the claim.

**Path structure.** `DrmOutputModel::render_frame` (drm.rs:7249) calls `begin_render`, then `render_planner::build_frame_plan` (scene diff + pending damage + buffer-age accumulation). It then takes one of three routes: direct scanout (`submit_direct_scanout`), the idle path (empty damage, no cursor), or `render_output` + `submit_render_buffer` (optional async flip, then a sync attempt loop over damage-clips / in-fence / content-type). `mark_frame_submitted` moves the pipeline to `WaitingForFlip`; `handle_flip_complete` → `finish_page_flip` swaps buffers and records damage history. The scheduler's watchdog, `quiesce`, and `arm_tested_crtc_restore` discard in-flight state.

---

### 1. Damage history stores age-accumulated damage, so every composited frame is a full redraw
- **Severity:** major (performance; output is correct). **Confidence:** high.
- **Where:** `src/drm/render_planner.rs:129-141,213`; `src/drm.rs:4182` and `4417`; `src/drm/output_pipeline.rs:402` and `343-349`.
- **Code:** `base_damage = output.accumulate_damage_from_age(&base_damage);` … `damage: base_damage`; then `SubmittedFrame::Composited { damage: damage.clone(), .. }`; then `self.damage_history.push_front(damage);`.
- **Scenario:** the region pushed into history is already the union with previous history, so the damage for frame N is the union of all earlier frame damage and never shrinks.
  - Frame 1 is full (`force_full_redraw`), so history = [full].
  - Frame 2 has `buffer_age == None`, so it is full.
  - Frame 3 has age 2 and unions `history[0]` (full), so it is full; this repeats forever.
  - Only a direct-scanout flip or `replace_buffers` clears history, and both force a full frame next.
  - Net effect: `ENABLE_DAMAGE` is defeated, with full-output repaint and a full-output `FB_DAMAGE_CLIPS` on every frame.
- **Fix:** store the pre-accumulation frame damage (scene diff ∪ pending snapshot ∪ sample padding) in `SubmittedFrame::Composited.damage`; use the accumulated region only for rendering and clips.

### 2. Hardware cursor is permanently disabled after any commit failure on a frame that had a cursor plane
- **Severity:** major. **Confidence:** high.
- **Where:** `src/drm.rs:4736-4741` (`clear_cursor_plane_slots`); callers at 7510, 7752, 7787, 7839, 4792, 4799, 4850; sole initialiser at 2947.
- **Code:** `output.cursor_slots = [None, None];`. `initialize_cursor_plane_slots` is called only from `create_drm`.
- **Scenario:** any atomic failure while the cursor is on the plane clears both slots. Examples: `EACCES` in the window between logind revoking master and `session_active` going false; `EBUSY` after a watchdog discard; a rejected direct-scanout client buffer; a transient cursor texture import error.
  - Afterwards `preferred_upload_cursor_slot()` returns `None`, so `collect_cursor_plane_candidate` returns `None` forever.
  - The `CursorPlaneState::Backoff` → `Ready` machinery (8792-8820) can never bring the plane back.
  - The software cursor is then a scene item, so `items.len() == 1` fails and direct scanout / tearing are also lost whenever the cursor is visible.
- **Fix:** keep the slot buffers on commit failure (only back off), or re-run `initialize_cursor_plane_slots` when the backoff returns to `Ready`.

### 3. Flip watchdog and quiesce drop state the kernel has already accepted
- **Severity:** major for (a), minor for (b)–(d). **Confidence:** medium (depends on kernel RMFB semantics and on the watchdog firing for a commit that later lands).
- **Where:** `src/drm.rs:8081-8116` (`handle_flip_watchdog`); `src/drm/output_pipeline.rs:432-441` and `250-255`; `src/drm.rs:1972-1983`; deadline at `8761-8772`.
- **Code:** `let (_, damage_blob) = output.take_in_flight_presentation_feedbacks_for_discard();`, which does `self.phase = Idle; … self.in_flight_frame.take()`; `submitted_frame_feedbacks_for_discard` then drops `SubmittedFrame::DirectScanout { framebuffer, .. }`.
- **Scenario:** the watchdog is max(4 refresh intervals, 50 ms), measured from before scene build. An accepted non-blocking commit can legitimately take longer, for example when the `IN_FENCE_FD` (compositor render fence under GPU load, or a client acquire fence on the scanout path) signals late.
  - **(a) Framebuffer removed while in use.** For a direct-scanout frame the `DrmFrameBuffer` is dropped, issuing RMFB on the fb in the primary plane's current atomic state. As I understand the kernel, that makes it disable the plane/CRTC with a blocking commit, which can also stall the compositor behind the pending commit. The same drop happens via `quiesce()` on VT switch and `deactivate_output`.
  - **(b) Rendering into the queued buffer.** For a composited frame, the pipeline returns to `Idle` with `render_buffer_index` unchanged. The retry renders into the buffer the kernel has queued or is scanning out, and its commit gets `EBUSY`, which loops through `Discarded` → `RetryAfterPresent`. When the real flip event arrives, `finish_page_flip` returns `None` (phase is `Idle`), so buffers are not swapped and one more frame is drawn into the front buffer.
  - **(c) Feedback for a frame that is shown.** Presentation feedbacks are sent `discarded` and deferred releases are resolved for a frame that does get presented.
  - **(d) Stale cursor.** `displayed_cursor_slot` was `take()`n at submit and is not restored, so `has_displayed_cursor_slot()` is false. If the cursor then hides with empty damage, the idle path (7539-7541) never detaches the plane and a stale cursor stays on screen.
- **Fix:** on watchdog, keep the in-flight frame (framebuffer, buffer index, cursor slot) and treat it as still pending or as presented; do not reset to `Idle` and re-render. On quiesce, park the in-flight scanout fb in `displayed_external_fb` instead of dropping it.

### 4. A failed render is still committed and recorded as valid buffer content
- **Severity:** major. **Confidence:** high on the code path; what the renderer leaves in the target on error is not verified.
- **Where:** `src/drm.rs:3697-3703`; used at 7574 and 7703.
- **Code:** `Err(error) => { log::error!("output render failed: {error}"); crate::render::RenderCompletion::blocking_fallback() }`.
- **Scenario:** `renderer.render` fails (context loss, OOM, import error). `render_frame` proceeds to `submit_render_buffer`, flips the stale or partial buffer, sends frame callbacks and presentation feedback, and `finish_page_flip` records `rendered_buffer_present_id` / `last_scene` and clears `force_full_redraw`. Capture copies (7581-7655) also read that buffer.
- **Fix:** return `Result` from `Drm::render_output`; on `Err` take the `mark_render_failed` + discard path without committing.

### 5. VT resume does not re-arm HDR or gamma state another master may have changed
- **Severity:** medium. **Confidence:** medium (assumes nothing outside this slice re-pushes these on session resume).
- **Where:** `src/drm.rs:3360-3383` (`arm_tested_crtc_restore`); compare 2633 and 621-632.
- **Code:** only `output.programmed_content_type = None;` is reset, with the comment "Another DRM master may have changed it while tema was away."
- **Scenario:** switch to another KMS client that changes `GAMMA_LUT`, `Colorspace` or `HDR_OUTPUT_METADATA`, then switch back. `gamma_dirty` is false and `hdr_property_update(programmed_hdr, desired_hdr)` returns `None`, so the restore modeset frame does not reprogram them. CTM is rewritten every commit while `ctm.is_some()`, but a `None` CTM is not re-cleared.
- **Fix:** in `arm_tested_crtc_restore`, set `programmed_hdr = None` and mark `gamma_dirty` / `ctm_dirty` when a LUT/CTM is set or was ever programmed.

### 6. `force_full_redraw` set while a flip is in flight is cleared by that flip
- **Severity:** minor today (masked by finding 1), medium once finding 1 is fixed. **Confidence:** high.
- **Where:** `src/drm/output_pipeline.rs:410`; setters via `State::force_output_redraw` (state.rs:5325, 5348, 5482, 5501; config.rs:1836; output_management.rs:292; wp_content_type_v1.rs:147).
- **Code:** `self.force_full_redraw = false;` in the `Composited` arm of `finish_page_flip`.
- **Scenario:** an output colour-description or config change calls `force_output_redraw` while the phase is `WaitingForFlip`. The in-flight frame was planned before the change, and its flip completion clears the flag. The next frame is planned by scene diff only, which sees no key/bounds change, so it repaints partially or idles.
- **Fix:** record at submit whether the frame was planned as full and clear the flag only then, or use a generation counter.

### 7. Property blobs leaked on error returns inside the commit builders
- **Severity:** minor. **Confidence:** high.
- **Where:** `src/drm.rs:4291-4331`; `src/drm.rs:2651-2694`.
- **Code:** `Err(error) => { self.wait_cursor_render_from(cursor_plane.take()); return Err(error); }` after `damage_blob = blob.as_blob();`; and `let blob = self.fd.create_property_blob(&raw)?;` after the gamma blob was already created.
- **Scenario:** `append_output_color_changes` fails (blob creation error, or the `Unsupported` CTM/gamma return) on a frame with damage clips. The `FB_DAMAGE_CLIPS` blob of that attempt, and a gamma blob already stored in `pending`, are never destroyed. Because `gamma_dirty` stays set, the same failure and leak repeat on every retried frame.
- **Fix:** destroy `damage_blob` on those returns and make `append_output_color_changes` destroy `pending` before returning `Err`.

### 8. Direct scanout: per-frame framebuffer churn and no backoff after rejection
- **Severity:** minor (hot path). **Confidence:** high.
- **Where:** `src/drm.rs:9348-9361`; 7421-7537; 9320-9327 vs 4583-4593; 4084 and 4492.
- **Code:** `Drm::add_framebuffer(drm_fd, dmabuf).ok()` inside `push_scene_items_from_snapshots`.
- **Scenario:**
  - Every frame, each opaque dmabuf surface whose bounds equal the output gets PRIME import + `ADDFB2` + `GEM_CLOSE`, then `RMFB` on drop. This happens even when scanout is not used (other items present, effects, capture pending, or `pending_modeset`).
  - If KMS rejects the scanout commit, the failing commit is retried every frame with no memory of the rejection. If a cursor plane was present, it also triggers finding 2.
  - `scanout_sync_ok` checks only `plane.in_fence_fd.is_some()`. After `allow_in_fence_fd` is turned off (4365), a sync-file-acquire surface stays a candidate and fails with `InvalidInput` (4589) every frame.
  - `primary_plane.clone()` deep-clones `Plane.formats` (a `HashMap` of `BTreeSet`s) on every submit.
- **Fix:** cache the KMS framebuffer per client buffer and create it only once the item is the sole fullscreen candidate; remember rejected buffers; include `allow_in_fence_fd` in `scanout_sync_ok`; borrow the plane or copy only its property handles.

### 9. Flip events are matched by CRTC id only
- **Severity:** minor. **Confidence:** medium (narrow race, needs finding 3 first).
- **Where:** `src/drm.rs:6084-6098`, 6802-6810; `src/drm/output_pipeline.rs:383-391`.
- **Code:** `finish_page_flip` completes whatever `in_flight_frame` is present; `event_generation` is bumped only in `resume_drm_backend`.
- **Scenario:** the watchdog discards frame N. N's flip completes in the kernel and its event is queued unread. The retry commit N+1 then succeeds. Event N is processed and completes N+1 with N's timestamp and sequence; the pipeline goes `Idle` while N+1 is still pending, so the next commit gets `EBUSY`, and N+1's own event later completes nothing or the wrong frame.
- **Fix:** tag commits with user_data (submission id) and drop events whose tag is not the in-flight submission.

### 10. `DrmReader` never recovers from an invalid event header
- **Severity:** minor. **Confidence:** high on code; trigger is kernel-controlled and unlikely.
- **Where:** `src/drm.rs:6205-6209` and 6070-6078.
- **Code:** `Err(()) => { log::error!("Invalid DRM event stream"); self.dispatch_read_some(dispatcher); return Ok(()); }`.
- **Scenario:** a header with `length < header_len`, or a short FLIP_COMPLETE, is neither consumed nor cleared. Later reads append behind it, the same header fails on each chunk, and all later flip events for all outputs of that device are lost (outputs then run on watchdog retries).
- **Fix:** call `self.read_buffer.clear()` on the error path.

### 11. Re-staging a mode before the previous staged modeset committed drops the on-screen buffers
- **Severity:** minor. **Confidence:** low-medium.
- **Where:** `src/drm.rs:3283-3295`.
- **Code:** `(output.retired_buffers.replace(old), previous_blob)` … `drop(older);`.
- **Scenario:** mode A is displayed and mode B is installed (`retired_buffers` = A's buffers), but B's commit fails or has not happened. Mode C is then staged and installed, so `older` (A's buffers, still the plane's fb) is dropped, issuing RMFB on the live fb just before the modeset commit. Related: a failed modeset commit is never rolled back; `configured_mode` / `drm_mode` already report the new mode and the frame is retried indefinitely.
- **Fix:** when `retired_buffers` is already `Some`, keep it and drop the never-displayed intermediate buffers instead.

---

### Checked and found sound
- **Pending-damage generations:** snapshot / submit / retire survive render failure, discard and fallback re-plan.
- **GEM handles:** distinct handles are closed once, and the KMS fd is not the GBM fd, so the handle namespaces are separate.
- **Fences:** the render and cursor `OwnedFd`s are borrowed for the commit and dropped once. A CPU wait precedes any attempt without `IN_FENCE_FD`, including the async path.
- **Damage-clip blobs:** destroyed on flip, discard and failed attempts, except as in finding 7.
- **Event parsing:** the `unsafe` reads in `DrmBuffer::next_event` are bounds-checked; the DRM poll is multishot.
- **Unwraps in `render_frame`:** all follow a successful `begin_render` on the same output.

### Assumed, not verified
- Kernel behaviour: RMFB on an fb in the current plane state disables the plane/CRTC with a blocking commit; a non-blocking commit returns `EBUSY` while a flip is pending.
- `renderer.wait_acquire` / `wait_fence` may block without bound on client fences (renderer slice).
- The frame clock rate-limits the idle path (`FrameCompleted(NoPresent)` plus immediate frame callbacks) so a client committing without damage cannot spin the loop.
- No code outside this slice re-pushes gamma/HDR on session resume.
- Startup relies on the CRTC already being active in the preferred mode: `pending_modeset.crtc` is `None` at init (5250), so the first commit carries only plane geometry. I did not check `find_valid_connectors`.
- Hot-unplug: `Drm.outputs` entries are never removed individually; `udev.rs` handling was not read.

### Parts of the slice not read
- Tests from `drm.rs:11451` and the tests in `render_planner.rs` (from line 420) and `output_pipeline.rs` (skimmed only).
- `drm.rs:3130-3240` (`drm_mode_for`, `prepare_output_mode`) and `5097-5120` (`init_drm_outputs`).
- `drm.rs:5495-5912` (connector / CRTC / plane discovery, `get_in_formats`).
- `drm.rs:6607-6786` (VisualAnimationPump), apart from `queue_animation_damage`.
- `drm.rs:8615-8746`, `9418-10530` (effects, client blur, cursor request builders, closing snapshots) and `10695-11450` (overlay / workspace item collection, recipe building); only `collect_render_items_for_output_view` was read there.
- Not read beyond the lines quoted above: renderer internals, `scheduler/frame_clock.rs`, `scheduler/presentation.rs`, `capture*.rs`, `ARCHITECTURE.md`.
