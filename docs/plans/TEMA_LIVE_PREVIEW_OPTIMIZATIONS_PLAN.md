# Live Preview Optimizations Plan (Option B)

Eliminate per-frame EGL/GL DMABUF re-import churn in `tema-shell` and idle GPU blits in `tema` while workspace previews or the Alt+Tab window switcher are open. In `tema`, `ext_image_copy_capture_frame_v1` toplevel captures that omit `damage_buffer` will park in `WaitingForDamage` until the target toplevel actually commits new content (0 GPU blits and 0 DRM wakes for idle windows). In `tema-shell`, each `DmabufCaptureBuffer` slot caches its imported `Rc<GlesTexture>` across frames, and live refresh frames after frame 1 omit `damage_buffer`.

## Prerequisites

- Branch `wip` at or after `8963fa5` (`TEMA_SHELL_PREVIEW_NO_BANDS_AND_LIVE_SWITCHER_PLAN.md` implemented and merged).
- No new external dependencies.

## Read first

- `src/capture.rs` (lines 90–145, 290–330, 405–450, 570–645, 760–835, 900–970, 1965–2080, 2315–2455, 2635–2680, 3025–3050)
- `src/wayland_objects/ext_image_copy_capture_session_v1.rs` (lines 1–160)
- `src/wayland_objects/ext_image_copy_capture_frame_v1.rs` (lines 1–220, 330–416)
- `src/wayland_objects/wl_surface.rs` (lines 4695–4715)
- `crates/tema-shell/src/render/scene.rs` (lines 295–335)
- `crates/tema-shell/src/ui/preview.rs` (lines 415–440)
- `crates/tema-shell/src/ui/window_switcher.rs` (lines 895–920)
- `crates/tema-shell/src/wayland/client.rs` (lines 850–895, 3270–3325)
- `crates/tema-shell/src/bin/tema-shell.rs` (lines 470–585, 1245–1270, 2195–2425, 4910–5050, 13840–14040, 14160–14235)

## What it is, and what it is not

**What works when done:**
- When a workspace preview or window switcher is open, idle windows (no surface commits) incur **0 GPU blits and 0 DRM frame wakes** in `tema` after their first frame.
- Active/animating windows (video, terminals, scrolling) wake their parked capture job on surface commit and continue streaming at up to ~20 fps (`LIVE_PREVIEW_REFRESH_INTERVAL = 50 ms`).
- Every DMABUF capture slot imports its `GlesTexture` once (lazily on its first `CaptureFrameReady`) and reuses that `Rc<GlesTexture>` on all subsequent frames until the slot is reallocated on resize or closed.
- Closing a popup or locking the session cleanly cancels/fails any `WaitingForDamage` capture jobs without leaking jobs or leaving buffers `BufferBusy`.

**Out of scope:**
- Damage-gating output captures (`CaptureTarget::Output`) or `zwlr_screencopy_frame_v1` (those keep their existing immediate behavior).
- Partial-rect GPU copies (when a parked toplevel job wakes, `tema` still renders a full-window GPU blit so ping-pong slots A and B always contain complete frames without per-slot buffer-age tracking).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | **Option B (selected by user):** Implement both `Rc<GlesTexture>` slot caching in `tema-shell` and damage-gated `ext_image_copy_capture_frame_v1` toplevel capture in `tema` + omitting `damage_buffer` after frame 1 in `tema-shell`. |
| D2 | Use `Rc<GlesTexture>` (not `Arc<GlesTexture>`), matching `GlesTexture.context: Rc<EglContextHandle>` on the single-threaded EGL event loop. |
| D3 | Track per-toplevel commit generation (`BTreeMap<ToplevelKey, u64>`) in `CaptureRegistry` and per-session `last_captured_generation: Option<u64>` on `ExtImageCopyCaptureSessionV1`. Snapshot the generation when a job enters `Queued` (not on completion) so commits arriving while a job is `Queued`/`Rendering` are never missed. |
| D4 | Reset `session.last_captured_generation = None` in `ExtImageCopyCaptureSessionV1::send_constraints` so any resize/constraint change forces an immediate next capture. Also re-send updated constraints in `Pending::FinishExtFrame` before sending `FailureReason::BufferConstraints` if the session's advertised size/dmabuf constraints became stale while a frame was parked. |
| D5 | Lazy slot texture import on first `CaptureFrameReady` rather than eager import in `try_prepare_dmabuf_capture`, avoiding wasted imports if capture fails or slot 1 is unused. |
| D6 | Only park toplevel captures when `!paint_cursors`: cursor-painted captures (`CaptureCursor::Painted`) must stay immediate because pointer motion does not trigger `WlSurface` commits (`tema-shell` uses `options = 0`, i.e. `paint_cursors = false`). |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (compositor `tema`)  ──┐
                               ├──► Merge & verify
Phase 2 (`tema-shell` Rc tex) ─┼──► Phase 3 (`tema-shell` omit damage_buffer)
```

- **Phase 1** and **Phase 2** touch completely disjoint files and **can run in parallel**.
- **Phase 3** depends on **Phase 2** (both edit `crates/tema-shell/src/bin/tema-shell.rs`).

| Phase | Files touched |
|---|---|
| Phase 1 | `src/capture.rs`, `src/wayland_objects/ext_image_copy_capture_session_v1.rs`, `src/wayland_objects/ext_image_copy_capture_frame_v1.rs`, `src/wayland_objects/wl_surface.rs` |
| Phase 2 | `crates/tema-shell/src/ui/preview.rs`, `crates/tema-shell/src/ui/window_switcher.rs`, `crates/tema-shell/src/bin/tema-shell.rs` |
| Phase 3 | `crates/tema-shell/src/wayland/client.rs`, `crates/tema-shell/src/bin/tema-shell.rs` |

---

## Phase 1: Compositor damage-gated toplevel capture

**Goal:** Park `ext_image_copy_capture_frame_v1` toplevel captures that omit `damage_buffer` when the target toplevel has not committed since the session's last captured generation, and wake them on the next surface commit.

**Edit:**
- `src/capture.rs`
- `src/wayland_objects/ext_image_copy_capture_session_v1.rs`
- `src/wayland_objects/ext_image_copy_capture_frame_v1.rs`
- `src/wayland_objects/wl_surface.rs`

### Contracts

In `src/capture.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaptureJobStatus {
    /// Parked until the target toplevel commits new content.
    WaitingForDamage,
    Queued,
    /// A dma-buf copy is on the GPU. `CaptureJob::fence` signals when it is done.
    Rendering,
    Written,
    Failed,
}
```

Additional field on `CaptureJob` (`src/capture.rs`):
```rust
    /// Toplevel commit generation snapshotted when this job entered `Queued`.
    captured_generation: Option<u64>,
```

Additional field on `CaptureRegistry` (`src/capture.rs`):
```rust
    /// Monotonic commit generation per live toplevel, bumped on `WlSurface::commit` when `changed`.
    toplevel_generations: BTreeMap<ToplevelKey, u64>,
```

New/updated `pub(crate)` functions in `src/capture.rs`:
```rust
/// Current commit generation of a toplevel (0 before any tracked commit).
pub(crate) fn toplevel_generation(capture: &CaptureRegistry, key: ToplevelKey) -> u64

/// Queue a toplevel copy, optionally parking it in `WaitingForDamage` until the
/// toplevel next commits (without requesting DRM output renders while parked).
pub(crate) fn submit_toplevel_capture_gated(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    with_damage: bool,
    wait_for_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError>

/// Bump a toplevel's commit generation and wake any `WaitingForDamage` capture jobs
/// targeting it (requesting their render outputs).
pub(crate) fn note_surface_commit(
    state: &mut State,
    surface: Resolved<crate::protocol_generated::WlSurfaceId>,
    dispatcher: &mut Dispatcher,
)
```

On `ExtImageCopyCaptureSessionV1` (`src/wayland_objects/ext_image_copy_capture_session_v1.rs`):
```rust
    last_captured_generation: Option<u64>,
```
with accessors:
```rust
    pub(crate) fn last_captured_generation(&self) -> Option<u64>
    pub(crate) fn set_last_captured_generation(&mut self, generation: Option<u64>)
```

On `ExtImageCopyCaptureFrameV1` (`src/wayland_objects/ext_image_copy_capture_frame_v1.rs`):
```rust
    has_buffer_damage: bool,
```
with accessor:
```rust
    pub(crate) fn session(&self) -> Resolved<ExtImageCopyCaptureSessionV1Id>
```

### Steps

1. In `src/wayland_objects/ext_image_copy_capture_session_v1.rs`:
   - Add `last_captured_generation: Option<u64>` to `ExtImageCopyCaptureSessionV1` (initialized to `None` in `new`).
   - Add `last_captured_generation(&self) -> Option<u64>` and `set_last_captured_generation(&mut self, generation: Option<u64>)`.
   - In `send_constraints`, reset `self.last_captured_generation = None` right after updating `self.advertised` / `self.advertised_dmabuf`.

2. In `src/wayland_objects/ext_image_copy_capture_frame_v1.rs`:
   - Add `has_buffer_damage: bool` to `ExtImageCopyCaptureFrameV1` (initialized to `false` in `new`).
   - Add `pub(crate) fn session(&self) -> Resolved<ExtImageCopyCaptureSessionV1Id> { self.session }`.
   - In `ExtImageCopyCaptureFrameV1::on` under `DamageBuffer { x, y, width, height }`, after the validation check passes, set `this.ref_mut(state).has_buffer_damage = true;`.
   - In `ExtImageCopyCaptureFrameV1::queue_capture`:
     - Read `has_buffer_damage` alongside `(session_id, buffer)` from `id.rref(state)`.
     - Keep lines 117–121 (`if advertised != size || advertised_dmabuf != dmabuf { session.send_constraints(...); }`) as-is, and read `last_captured_generation` **after** that block (so D4's reset is observed):
       ```rust
       let last_captured_generation = session_id
           .try_ref(state)
           .and_then(|s| s.last_captured_generation());
       ```
     - For `CaptureTarget::Toplevel(key)`: compute
       ```rust
       let current_gen = capture::toplevel_generation(&state.capture, key);
       let wait_for_damage = !paint
           && !has_buffer_damage
           && last_captured_generation == Some(current_gen);
       capture::submit_toplevel_capture_gated(
           state,
           dispatcher,
           key,
           buffer,
           cursor,
           true,
           wait_for_damage,
       )
       ```

3. In `src/capture.rs`:
   - Add `CaptureJobStatus::WaitingForDamage`, `CaptureJob::captured_generation: Option<u64>`, and `CaptureRegistry::toplevel_generations: BTreeMap<ToplevelKey, u64>` (initialized empty in `Default`).
   - Extract a private `submit_capture_inner(state: &mut State, dispatcher: &mut Dispatcher, request: CaptureJobRequest, wait_for_damage: bool) -> Result<CaptureJobId, CaptureQueueError>` and have `submit_capture` delegate to it with `wait_for_damage = false` (keeping all existing test call sites unchanged):
     - In the `BufferBusy` check, include `CaptureJobStatus::WaitingForDamage`:
       `matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering | CaptureJobStatus::WaitingForDamage)`
     - When computing `outputs`:
       - For `(CaptureBufferKind::Dmabuf { device }, CaptureTarget::Toplevel(key))`: resolve `output_id = toplevel_dmabuf_render_output(state, key, device)` as before; call `crate::drm::request_outputs(state, [output_id], dispatcher)` **only if `!wait_for_damage`**.
       - For SHM `CaptureTarget::Toplevel(key)` when `wait_for_damage` is `true`: call `outputs_for_toplevel(state, key)` **without** calling `request_outputs` / `request_active_output`.
       - Otherwise call `schedule_capture(state, dispatcher, request.target)` as before.
     - Set initial `status` to `if wait_for_damage { CaptureJobStatus::WaitingForDamage } else { CaptureJobStatus::Queued }`.
     - Set `captured_generation`: if `!wait_for_damage` and `CaptureTarget::Toplevel(key)` then `Some(toplevel_generation(&state.capture, key))` else `None`.
   - Implement `submit_toplevel_capture_gated(...)` calling `submit_capture_inner(..., wait_for_damage)` and have `submit_toplevel_capture` delegate with `wait_for_damage = false` so all existing callers/tests stay untouched.
   - Update all `CaptureJobStatus` checks for `WaitingForDamage`:
     - `fail_queued_jobs`: `matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::WaitingForDamage) && job.target == target`
     - `publish_screencopy` and `publish_ext_frames`: `if matches!(status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering | CaptureJobStatus::WaitingForDamage) { return None; }`
     - `stop_protected_toplevel_captures`: `matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::WaitingForDamage) && matches!(job.target, CaptureTarget::Toplevel(_))`
     - Leave `forget_ext_frame` as `!matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering)` so destroying a frame whose job is `WaitingForDamage` immediately removes the parked job from `self.jobs` and `self.samples`.
     - Leave `dmabuf_jobs_pending`, `toplevel_job_matches`, `queued_toplevel_job`, `apply_rendered_toplevel`, and `apply_dmabuf_toplevel` checking `Queued` (not `WaitingForDamage`).
   - In `note_window_closed` (where `state.capture.toplevel_damage.retain(...)` runs), also call `state.capture.toplevel_generations.remove(&key);`.
   - In `Pending::FinishExtFrame { frame, job }` (lines 3030–3043):
     - Before removing `job` from `state.capture.jobs`, read `let captured_gen = state.capture.jobs.get(&job).and_then(|j| j.captured_generation);`.
     - Read `let session_id = frame.try_ref(state).map(|f| f.session());` before mutably borrowing `frame`.
     - If `status != Some(CaptureJobStatus::Written)` and `reason == ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints as u32`, refresh stale session constraints **before** sending `frame.fail_reason(reason, dispatcher)`:
       - Using `session_id`, inspect `(target, pointer, advertised, advertised_dmabuf)` from `session_id.and_then(|s| s.try_ref(state))`.
       - Compute `cursor_seat` (same as `ExtImageCopyCaptureFrameV1::queue_capture`), `size = image_copy_buffer_size(state, target, cursor_seat)`, and `dmabuf = crate::capture_dmabuf::session_dmabuf_constraints(state, target, cursor_seat.is_some())`.
       - If `advertised != size || advertised_dmabuf != dmabuf`, call `session.send_constraints(size, dmabuf, dispatcher)` on `session_id.try_ref_mut(state)` so clients waiting on `BufferConstraints` receive the new size/format constraints before the `Failed` event.
     - Then run `if let Some(frame) = frame.try_ref_mut(state)` to send `frame.ready(&sample, dispatcher)` (on `Written` + `Some(sample)`) or `frame.fail_reason(reason, dispatcher)` (otherwise), recording `let succeeded = matches!((status, &sample), (Some(CaptureJobStatus::Written), Some(_)));`.
     - **After** the `if let Some(frame)` block ends (so the mutable borrow of `state` is released), if `succeeded && captured_gen.is_some()`, update `if let Some(session) = session_id.and_then(|s| s.try_ref_mut(state)) { session.set_last_captured_generation(captured_gen); }`.
   - Implement `pub(crate) fn note_surface_commit(state: &mut State, surface: Resolved<WlSurfaceId>, dispatcher: &mut Dispatcher)`:
     - Resolve `let Some(root) = state.root_surface_for_surface(surface) else { return; };`
     - Resolve `let Some(window) = state.window_for_root(root) else { return; };`
     - Resolve `let Some(key) = state.capture.by_window.get(&window).copied() else { return; };`
     - Bump `let new_gen = { let entry = state.capture.toplevel_generations.entry(key).or_insert(0); *entry = entry.wrapping_add(1); *entry };`.
     - Collect the `(job_id, kind)` of all jobs in `state.capture.jobs` with `job.status == CaptureJobStatus::WaitingForDamage && job.target == CaptureTarget::Toplevel(key)`.
     - For each `(job_id, kind)` (recomputing fresh outputs so hot-unplug / DPMS / monitor moves never leave a woken job stuck on a dead output):
       - If `CaptureBufferKind::Dmabuf { device }`: resolve `toplevel_dmabuf_render_output(state, key, device)`.
         - If `Some(out)`: set `job.outputs = vec![out]`, `job.status = CaptureJobStatus::Queued`, `job.captured_generation = Some(new_gen)`, and record `out` in `wake_outputs`.
         - If `None`: set `job.status = CaptureJobStatus::Failed` and `any_failed = true`.
       - If `CaptureBufferKind::Shm`: compute `let outputs = outputs_for_toplevel(state, key);`, track `needs_active_output |= outputs.is_empty()`, add `outputs` to `wake_outputs`, and set `job.outputs = outputs`, `job.status = CaptureJobStatus::Queued`, `job.captured_generation = Some(new_gen)`.
     - After updating all matching jobs:
       - If `!wake_outputs.is_empty()`, call `crate::drm::request_outputs(state, wake_outputs, dispatcher);`.
       - If `needs_active_output`, call `crate::drm::request_active_output(state, dispatcher);`.
       - If `any_failed`, call `publish_ext_frames(state, dispatcher);`.

4. In `src/wayland_objects/wl_surface.rs`:
   - Inside `Resolved<WlSurfaceId>::apply_update` right after `if changed || needs_frame { ... }` (around line 4711), add:
     ```rust
     if changed {
         crate::capture::note_surface_commit(state, self, dispatcher);
     }
     ```

### Tests

Add unit tests in `src/capture.rs`:
1. `gated_toplevel_capture_parks_without_damage_and_wakes_on_surface_commit`:
   - Submit a gated toplevel capture with `wait_for_damage = true` -> assert job status is `WaitingForDamage`, `toplevel_sample_pending` is `false`, and `publish_ext_frames` does not emit `Ready` or `Failed`.
   - Call `note_surface_commit` on the toplevel's root surface -> assert `toplevel_generation` incremented, job status transitioned to `Queued`, and `toplevel_sample_pending` is now `true`.
2. `gated_toplevel_capture_fails_when_window_closes_or_session_locks`:
   - Park a job in `WaitingForDamage`, trigger `fail_queued_jobs` / `stop_protected_toplevel_captures` -> assert status becomes `Failed`.
3. `forget_ext_frame_removes_waiting_for_damage_job`:
   - Bind a `WaitingForDamage` job to an `ExtFrameSlot`, call `forget_ext_frame` -> assert the job is removed from `state.capture.jobs` (so the buffer is no longer `BufferBusy`).
4. `ext_frame_damage_gating_lifecycle_and_resize_resends_constraints`:
   - Protocol-level test through `ExtImageCopyCaptureSessionV1` + `ExtImageCopyCaptureFrameV1`:
     - Frame 1 completes -> `session.last_captured_generation()` is set.
     - Frame 2 without `damage_buffer` parks in `WaitingForDamage`; `note_surface_commit` wakes it to `Queued`.
     - Frame 3 *with* `damage_buffer` does not park (immediately `Queued`).
     - A parked frame whose toplevel resizes before waking receives updated `BufferSize` + `Done` constraints from `Pending::FinishExtFrame` before `Failed { reason: BufferConstraints }`.

### Done when

```bash
cargo fmt -- --check && cargo test --lib capture -- --test-threads=8
```

**Commit:** `capture: gate ext_image_copy_capture toplevel frames on surface commits when damage_buffer is omitted`

---

## Phase 2: Cache `Rc<GlesTexture>` per `DmabufCaptureBuffer` slot

**Goal:** Import each `DmabufCaptureBuffer` slot's `GlesTexture` once (lazily on its first `CaptureFrameReady`) and share it via `Rc<GlesTexture>` across `DmabufCaptureBuffer`, `PreviewSurface`, `WindowSwitcherSurface`, and `preview_texture_cache`.

**Edit:**
- `crates/tema-shell/src/ui/preview.rs`
- `crates/tema-shell/src/ui/window_switcher.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/ui/preview.rs`:
```rust
use std::rc::Rc;

#[allow(clippy::too_many_arguments)]
pub fn build_and_render(
    &mut self,
    config: &ShellConfig,
    workspace_index: u32,
    cards: &[PreviewCardData],
    card_width: u32,
    textures: &HashMap<String, Rc<GlesTexture>>,
    phys_w: f32,
    phys_h: f32,
    scale: f32,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
)
```

In `crates/tema-shell/src/ui/window_switcher.rs`:
```rust
use std::rc::Rc;

#[allow(clippy::too_many_arguments)]
pub fn paint(
    &mut self,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
    config: &ShellConfig,
    cards: &[SwitcherCardData],
    selected_index: usize,
    thumbnails: &HashMap<String, Rc<GlesTexture>>,
    icons: &mut LauncherIconCache,
    phys_w: u32,
    phys_h: u32,
    scale: f32,
    now: Instant,
)
```

In `crates/tema-shell/src/bin/tema-shell.rs`:
```rust
struct DmabufCaptureBuffer {
    // Keep `texture` before `bo` so GL texture / EGLImage drops before the GBM backing buffer.
    texture: Option<Rc<GlesTexture>>,
    bo: GbmBo,
    buffer_id: u32,
    width: u32,
    height: u32,
}
```
And update `PreviewSurface.textures`, `WindowSwitcherSurface.textures`, and `preview_texture_cache` (plus all helper function signatures taking `preview_texture_cache`) from `HashMap<String, GlesTexture>` to `HashMap<String, Rc<GlesTexture>>`.

New helper in `crates/tema-shell/src/bin/tema-shell.rs`:
```rust
fn cached_dmabuf_texture(
    buf: &mut DmabufCaptureBuffer,
    renderer: &GlesRenderer,
) -> Result<Rc<GlesTexture>, tema_shell::render::RenderError> {
    if let Some(tex) = buf.texture.as_ref() {
        return Ok(Rc::clone(tex));
    }
    let tex = Rc::new(renderer.import_dmabuf_texture(&buf.bo)?);
    buf.texture = Some(Rc::clone(&tex));
    Ok(tex)
}
```

### Steps

1. In `crates/tema-shell/src/ui/preview.rs`:
   - Import `std::rc::Rc`.
   - Change `WorkspacePreviewView::build_and_render`'s `textures` parameter from `&HashMap<String, GlesTexture>` to `&HashMap<String, Rc<GlesTexture>>`. (In `draw_texture_uv`, `tex.as_ref()` or `&**tex` derefs cleanly to `&GlesTexture`.)

2. In `crates/tema-shell/src/ui/window_switcher.rs`:
   - Import `std::rc::Rc`.
   - Change `WindowSwitcherView::paint`'s `thumbnails` parameter from `&HashMap<String, GlesTexture>` to `&HashMap<String, Rc<GlesTexture>>`.

3. In `crates/tema-shell/src/bin/tema-shell.rs`:
   - Import `std::rc::Rc` if not already imported.
   - Add `texture: Option<Rc<GlesTexture>>` to `DmabufCaptureBuffer`, initialized to `None` in `try_prepare_dmabuf_capture`.
   - Change `PreviewSurface.textures`, `WindowSwitcherSurface.textures`, and `preview_texture_cache` (and every helper signature taking `preview_texture_cache: &mut HashMap<String, GlesTexture>`) to `HashMap<String, Rc<GlesTexture>>`. Note: `stash_preview_textures<T>` is already generic over `T` and needs no change. Leave `tray_icon_textures` and other unrelated `GlesTexture` fields untouched.
   - Add `cached_dmabuf_texture(buf: &mut DmabufCaptureBuffer, renderer: &GlesRenderer) -> Result<Rc<GlesTexture>, RenderError>`.
   - In `ShellEvent::CaptureFrameReady` for both `preview_popup` and `switcher_popup`:
     - **DMABUF branch:** borrow `let buf = job.dmabuf_slots[active_slot].as_mut().expect("checked");` and call `cached_dmabuf_texture(buf, &gpu_state.renderer)` instead of `gpu_state.renderer.import_dmabuf_texture(&buf.bo)`. Insert the returned `Rc<GlesTexture>` into `preview.textures` / `switcher.textures`.
     - **SHM branch:** wrap `upload_rgba_texture` result in `Rc::new(tex)` when inserting into `preview.textures` / `switcher.textures`.
   - Verify `cleanup_dmabuf_slots` drops each `DmabufCaptureBuffer` (dropping its `Option<Rc<GlesTexture>>`; any stashed `Rc` in `preview_texture_cache` remains valid until overwritten or evicted).

### Tests

- Existing `preview`, `switcher`, and `stash_preview_textures` tests pass with `Rc<GlesTexture>`.
- Verify zero compiler warnings across `tema-shell` lib and bins.

### Done when

```bash
cargo fmt -- --check && cargo test -p tema-shell -- --test-threads=8 && cargo build -p tema-shell --bins
```

**Commit:** `tema-shell: cache Rc<GlesTexture> per DMABUF capture buffer slot`

---

## Phase 3: Omit `damage_buffer` on post-first-frame live DMABUF captures

**Goal:** Allow `WaylandClient::start_capture_frame` to omit `ext_image_copy_capture_frame_v1.damage_buffer` on live refresh frames after frame 1 so `tema` parks idle toplevel captures until commit.

**Edit:**
- `crates/tema-shell/src/wayland/client.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/wayland/client.rs`:
```rust
    pub fn start_capture_frame(
        &mut self,
        session_id: u32,
        buffer_id: u32,
        width: u32,
        height: u32,
        damage_buffer: bool,
    ) -> u32
```

### Steps

1. In `crates/tema-shell/src/wayland/client.rs`:
   - Add `damage_buffer: bool` to `WaylandClient::start_capture_frame`.
   - Guard the `ext_image_copy_capture_frame_v1::damage_buffer(...)` send with `if damage_buffer { ... }`.
   - Update existing test calls in `crates/tema-shell/src/wayland/client.rs` (around lines 3276 and 3307): pass `true` on the first frame, and pass `false` on the second frame (`frame2_id`) and assert that `DAMAGE_BUFFER` is **not** among the messages sent for `frame2_id` while `CREATE_FRAME`, `ATTACH_BUFFER`, and `CAPTURE` **are** sent.

2. In `crates/tema-shell/src/bin/tema-shell.rs`:
   - In `apply_preview_capture_constraints` (both DMABUF slot0 and SHM paths — always frame 1 or post-resize): pass `damage_buffer = true`.
   - In `active_screenshot_capture` (around line 13847 — one-shot screenshot): pass `damage_buffer = true`.
   - In `pump_due_capture_jobs` (around line 2250 — strictly post-frame-1 live DMABUF refreshes): pass `damage_buffer = false`.

### Tests

1. Updated unit test in `crates/tema-shell/src/wayland/client.rs`: verifies `start_capture_frame(..., true)` emits `DAMAGE_BUFFER` and `start_capture_frame(..., false)` omits `DAMAGE_BUFFER` while still emitting `CREATE_FRAME`, `ATTACH_BUFFER`, and `CAPTURE`.

### Done when

```bash
cargo fmt -- --check && cargo test -p tema-shell -- --test-threads=8 && cargo build -p tema-shell --bins
```

**Commit:** `tema-shell: omit damage_buffer on live preview refresh frames after frame 1`
