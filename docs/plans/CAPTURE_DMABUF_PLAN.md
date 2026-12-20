# DMA-BUF capture: shared core and ext-image-copy-capture — implementation plan

## Goal

Screen and window capture clients (xdg-desktop-portal-wlr, OBS, wf-recorder, gpu-screen-recorder)
want to receive frames in a GPU buffer (a dma-buf) instead of a CPU copy. Today both capture
protocols only offer SHM:

- `src/wayland_objects/ext_image_copy_capture_session_v1.rs` `send_constraints` sends only
  `shm_format`, `buffer_size`, `done`.
- `src/wayland_objects/zwlr_screencopy_frame_v1.rs` `advertise` says "DMA-BUF stays deferred".
- `src/capture.rs` is the shared capture registry and SHM queue: every output copy is a CPU
  `readback` of the output's render buffer (`drm.rs` `read_output_capture_copies`), with the
  cursor blended on the CPU (`capture::blend_cursor_into_copy`). Toplevel copies render the
  window into an offscreen target and read it back (`drm.rs` `render_prepared_toplevels`).

After this plan:

1. `ext_image_copy_capture_session_v1` advertises `dmabuf_device` and one `dmabuf_format` per
   format tema can draw into a client buffer, with that format's modifiers.
2. A client may attach a `wl_buffer` created through `zwp_linux_buffer_params_v1`. tema checks it,
   imports it once as a render target (GLES: EGLImage + renderbuffer FBO; Vulkan: VkImage over
   imported dma-buf memory, both already implemented by `Renderer::import_output_target`) and
   draws the capture into it on the GPU, on both the GLES and the Vulkan renderer.
3. The frame becomes `ready` only after the GPU finished writing (explicit render fence polled by
   io_uring). The fence is also attached to the client buffer as an implicit write fence.
4. SHM keeps working exactly as before and stays the fallback.

`SCREENCOPY_DMABUF_PLAN.md` (runs after this plan) wires `zwlr_screencopy_frame_v1` v3
`linux_dmabuf` onto the same core. It names this plan's symbols, so do not rename anything.

Prerequisites: `PROTOCOLS_ROUND3_PLAN.md` Phase 0 is done. Work in the worktree
`../tema-wt-capture` on branch `plan/r3-capture`. In a fresh worktree builds may need
`export SHADERC_LIB_PATH=/usr/lib/x86_64-linux-gnu/libshaderc.so.1` (as in
`IMPLICIT_SYNC_PLAN.md`).

Seven phases, in order, one commit each, tree green after each (`cargo build` with no new
warnings, `cargo test`). Every design choice is made below. If the code does not match what this
plan describes, **stop and report** instead of improvising. Line numbers are hints taken at
`0e9c9eb`; search for the named symbol.

Reference implementations (ideas borrowed, cited where used):
- jay: `src/ifs/ext_image_copy/ext_image_copy_capture_manager_v1.rs` (sends
  `dmabuf_device(drm.dev())` then one `dmabuf_format` per renderer format with its
  `write_modifiers`), `src/ifs/ext_image_copy/ext_image_copy_capture_frame_v1.rs` `try_copy`
  (a dma-buf `wl_buffer` already has a framebuffer; a missing one fails with
  `buffer_constraints`), `src/gfx_api.rs` `copy_texture` and `src/state.rs` `perform_screencopy`
  (the output's framebuffer is a texture; the copy draws that texture into the client's
  framebuffer, then the cursor on top), `src/tree/output.rs` `perform_screencopies`.
- Hyprland: `src/protocols/ImageCopyCapture.cpp` `sendConstraints` (for every allowed format:
  `shm_format`, `dmabuf_format` with `getDRMFormatModifiers(format)`, then `dmabuf_device` of
  the linux-dmabuf main device), `src/managers/screenshare/ScreenshareFrame.cpp` `copyDmabuf`
  (renders the monitor into the client dma-buf and reports the copy from the render-end
  callback, i.e. after the GPU finished) and `copyShm`.

---

## Generated names (verify in `src/protocol_generated.rs`, do not regenerate)

- `ext_image_copy_capture_session_v1::Event` (opcode in brackets): `BufferSize { width: u32,
  height: u32 }` (0), `ShmFormat { format: u32 }` (1), `DmabufDevice { device: Array }` (2),
  `DmabufFormat { format: u32, modifiers: Array }` (3), `Done` (4), `Stopped` (5).
- `ext_image_copy_capture_frame_v1::Event`: `Transform` (0), `Damage` (1), `PresentationTime`
  (2), `Ready` (3), `Failed { reason: u32 }` (4).
  `ext_image_copy_capture_frame_v1::FailureReason::{Unknown = 0, BufferConstraints = 1, Stopped = 2}`.
- `crate::protocol_generated::Array(pub Vec<u8>)`. A `dev_t` is sent as its 8 native-endian
  bytes (same as `zwp_linux_dmabuf_feedback_v1.rs` `dev_t_array`); a modifier list as the
  native-endian bytes of each `u64`.

If one of these differs, stop and report.

---

## Decisions (settled, do not revisit)

**Which device (`dmabuf_device`)**
- The `dev_t` of the DRM device that will draw the copy, computed exactly like linux-dmabuf
  feedback's main device: `crate::dmabuf_feedback::render_dev_t(drm)` (render node of the
  allocator fd; primary node only as fallback).
- Output source: the DRM device of that output (`Output::backend.drm_id`).
- Toplevel source: the DRM device of the toplevel's primary output
  (`State::primary_output_for_rect(toplevel_rendered_bounds, None)`); with no such output, the
  first device in `state.drm`. A dma-buf toplevel job is rendered only by an output of that
  device (`capture::toplevel_dmabuf_render_output`), never by an output on another GPU. That
  output must be enabled **and powered**: `render_frame` returns early for an unlit output
  (`drm.rs` `output_lit`), so a job on a powered-off output would never run.

**Which formats and modifiers (`dmabuf_format`)**
- Formats are the renderer's **render** formats (`RendererCapabilities::render_formats`, the
  same list output buffers are allocated from) intersected with what a capture writes:
  `ARGB8888`, `XRGB8888` always (the same two `crate::drm::shm_capture_formats` gives SHM, same
  order), then `XRGB2101010`, `XBGR2101010` **only for an output whose current render buffer is
  10-bit** (`FormatKind::Rgb10`) **and whose transfer function is not PQ**
  (`Output::color_description.transfer_function() != TransferFunction::St2084Pq`). A toplevel
  capture is drawn by tema's 8-bit recipe path, so it only gets the two 8-bit formats.
- Modifiers are that format's render modifiers **intersected with its sample modifiers**
  (`Renderer::sampleable_formats()`), sorted and deduplicated. The intersection is required:
  `zwp_linux_buffer_params_v1.create` only succeeds when some device can *sample* the buffer
  (`Drm::test_import_client_dmabuf` → `Renderer::test_import_dmabuf`), and Vulkan's sample and
  render lists differ (`render/vulkan/format.rs:233-234`). LINEAR is in it whenever the renderer
  renders and samples LINEAR (Mesa does on every driver tema targets); tema never adds a modifier
  the renderer did not list, because importing it would fail. GLES lists
  `DRM_FORMAT_MOD_INVALID` (implicit modifier) in both lists and it stays; Vulkan never lists it.
- Output source only: the output's current render buffer must be sampleable as a texture,
  because the copy samples it. Each `RenderBuffer` is probed once when it is created
  (`capture_dmabuf::probe_capture_sampleable` → `Renderer::test_import_dmabuf`, stored in
  `RenderBuffer::capture_sampleable`; new buffers after a mode change are probed again). If it is
  not sampleable, the output has no dma-buf constraints (SHM only).
- A format with no modifiers is not advertised. No format at all, or no device: no
  `dmabuf_device` and no `dmabuf_format` (SHM only), exactly as today.
- Pixel values are the output's encoding, like the SHM path ("Screencopy and
  ext-image-copy-capture copy the output framebuffer in the output's encoding and do not convert
  those pixels", `capture.rs` module doc). A 10-bit output copied into an 8-bit buffer is
  quantized by the GPU. A PQ (HDR) output yields PQ-encoded pixels, the same as SHM.

**Checks on the client buffer**
- ext-image-copy (`queue_capture`): the buffer must be a dma-buf, have the advertised size, one of
  the advertised formats and one of that format's advertised modifiers
  (`validate_capture_dmabuf(.., check_modifier = true)`). Otherwise the frame fails with
  `buffer_constraints`. A cursor session never accepts a dma-buf (it is filled on the CPU), so
  it never advertises one either.
- `capture::submit_capture` (shared by both protocols) checks size and format only
  (`check_modifier = false`); a modifier the GPU cannot use shows up as an import failure.
- Constraints are resent **lazily**: `queue_capture` recomputes them and, if they differ from
  what the session last advertised (size or dma-buf device/formats, e.g. after a mode or depth
  change), resends `buffer_size`/`dmabuf_*`/`done` and fails that one frame with
  `buffer_constraints`. A change therefore costs one failed frame. Hyprland resends eagerly on
  every change; tema keeps the existing lazy rule of the SHM path.
- `zwp_linux_buffer_params_v1.y_invert` on a capture destination is ignored: tema always writes
  the first row at the top (`transform` stays `normal`, screencopy `flags` stays 0).

**How pixels get into the client buffer (GPU path chosen)**
- Output capture: **sample the frame tema just rendered**, do not re-render the scene. Reasons:
  the SHM path already copies the composed render buffer after `render_output`
  (`drm.rs` ~7359-7404, `read_output_capture_copies`), so this keeps byte-for-byte the same
  content rules (software cursor, effects, protected frames, color encoding); a region capture is
  a plain crop of buffer pixels (`CaptureJob::pixel_rect` is already in render-buffer pixels,
  oriented); re-rendering would duplicate blur passes and need a cropped projection. jay and
  Hyprland copy the output's framebuffer the same way.
  - The output's current `RenderBuffer` is imported once as a texture
    (`Renderer::import_dmabuf` on the GBM BO's `DmaBuf`) and kept in
    `RenderBuffer::capture_source` until that buffer is dropped.
  - The copy is one `Renderer::render` into the client target with a two-element recipe
    (`capture_dmabuf::output_copy_recipe`): the output texture placed at `(-rect.x, -rect.y)` at
    full buffer size with `blend = false`, then (painted cursor only) the cursor texture with
    `blend = true`. `presentation_transform = FlipY` (what the cursor plane uses for an imported
    dma-buf target, `drm.rs` `cursor_plane_presentation`), `clear_color = Some([0.0; 4])`,
    `preserve_contents = false`, `linear_blend = None`.
  - Before each copy the renderer waits on the output render's fence when there is one
    (`capture_dmabuf::wait_for_source_render`, called by `render_into` after the client buffer
    imported successfully → `Renderer::wait_acquire` with a dup of
    `RenderCompletion::in_fence_fd`): GLES inserts a GPU wait, Vulkan waits on a semaphore in the
    next submit. Each copy gets its own wait (Vulkan submits do not order each other).
  - The cursor: when the job's cursor is `Painted`, the image from `drm::capture_cursor_overlay`
    (the same value the SHM path blends) is rotated on the CPU by the existing `orient_cursor` /
    `cursor_buffer_rect` (new wrapper `capture::oriented_cursor_pixels`) and uploaded with
    `Renderer::import_shm` (`ARGB8888`, premultiplied). The GPU blends it.
- Toplevel capture: render the toplevel's recipe (already built by
  `render_prepared_toplevels`) **directly into the client target** instead of an offscreen
  target + readback, with the same `FlipY`, `clear_color = Some([0.0; 4])`. A painted cursor is
  appended as a texture element (`capture::toplevel_cursor_image` → `oriented_cursor_pixels`).
  The render passes `blur_reference = Some(output render buffer size)`, the same value the SHM
  path passes to its offscreen render. Vulkan already honors it for any target; Phase 3 makes the
  GLES imported-target path (`EglFrameBuffer::render`, which ignored it) honor it too, so both
  renderers match the SHM path. Window blur backdrops are already filtered out of toplevel
  captures.

**Render target cache and cleanup**
- `capture_dmabuf::CaptureTargetCache`, one per `Drm` (field `Drm::capture_targets`), keyed by
  `DmaBufId`. Each entry keeps the target, a `Weak<BufferContent>` of the `wl_buffer`'s pixels,
  and the fence of its last render.
- Pruning drops only **dead** entries: the `BufferContent` is gone (the client destroyed the
  `wl_buffer` and no surface holds it) **and** its last render fence signaled. It runs at every
  cache lookup and at the end of every `render_frame` of that device when the cache is not empty
  (`Drm::prune_capture_targets`, also on the direct-scanout path), skipped while a dma-buf job
  of that device is queued or rendering (`capture::dmabuf_jobs_pending`), so GPU memory is
  released soon after a recording stops without a Vulkan stall during one.
- Note: Vulkan `OutputTarget::drop` calls `device_wait_idle` (`render/vulkan/resources.rs`
  ~:571-577). Dropping a target therefore stalls the GPU queue once; this is why only dead
  entries are pruned. The fence check stays: GLES drops a target without any wait.
- At most 16 entries per device (`CAPTURE_TARGET_CACHE_LIMIT`); past that the oldest entry whose
  fence signaled is dropped (one stall; only reached by a client cycling more than 16 buffers).
  A failed render drops that entry. `Drm::drop` waits for pending fences on the CPU, then clears
  the cache with the device context current.

**Synchronization**
- Capture renders use `RenderSyncMode::ExplicitInFence` when the renderer supports it
  (`capabilities().explicit_sync`), else `BlockingFinishFallback`
  (`capture_dmabuf::capture_sync_mode`).
- Write-after-read on the client buffer: before each render into a client target,
  `render_into` exports the buffer's current fences with
  `crate::dmabuf::export_sync_file(plane.fd, DMA_BUF_SYNC_WRITE)` (all readers and writers a new
  writer must wait for; the kernel returns a signaled file when nothing is pending) and passes
  each one to `Renderer::wait_acquire`. Vulkan's `draw::paint` only waits for the implicit fences
  of *sampled* textures (`draw.rs` ~:503-507), never for its target, so without this a client
  still encoding the previous frame from the buffer could be overwritten. GLES gets the same
  explicit wait (harmless; Mesa also syncs implicitly). An export error that
  `crate::dmabuf::sync_file_export_unsupported` recognizes (kernel < 5.20) is skipped silently;
  any other error is logged at debug and skipped.
- Blocking completion: the job is `Written` at once (same as SHM).
- Explicit fence: the fence is imported into every plane of the client dma-buf as an implicit
  **write** fence (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE` with `DMA_BUF_SYNC_WRITE`, through
  `crate::dmabuf::import_sync_file`; errors such as an old kernel are logged at debug and
  ignored). Vulkan already does the same with a read fence for sampled client buffers
  (`render/vulkan/sync.rs` `attach_implicit_read_fence`). The job becomes the new status
  `CaptureJobStatus::Rendering` and keeps the fence. `capture::start_capture_fence_waiters`
  starts one `capture_dmabuf::CaptureFenceWaiter` model per fence (io_uring poll, copied from
  `sync::AcquireReadyWaiter`). When the fence signals, `capture::finish_dmabuf_capture` marks the
  job `Written` and publishes; `ready` is sent then. A poll error marks it `Failed` (`unknown`).
- `presentation_time`, `damage` and `transform` are computed exactly as on the SHM path
  (`take_capture_damage` / `take_toplevel_damage`, `capture_timestamp_now()` at copy time,
  `transform` 0) and stored in the `CaptureSample` when the copy is submitted.

**Failures**
- No device or no format: no dma-buf constraints; a dma-buf attached anyway fails with
  `buffer_constraints` (ext) — `CaptureQueueError::Dmabuf(CaptureDmabufError::NoDevice)`.
- Import of the client buffer fails, or the imported target has the wrong size
  (`RendererError::ImportFailed | UnsupportedFormat | TargetFailed`): frame fails with
  `buffer_constraints` (new `CaptureJob::buffer_rejected`, read by `ext_failure_reason`).
- The render fails (`RenderFailed`, Vulkan device lost included), or the output buffer's texture
  import fails although the creation-time probe succeeded: frame fails with `unknown`; the
  target is dropped from the cache.
- GPU reset: tema has no reset recovery. A fence the kernel signals with an error status still
  reads as signaled, so the frame is `ready` with undefined pixels. Accepted (open question).
- Output removed or client gone while a copy is on the GPU: `output_removed` already fails and
  forgets the frames; the job finishes later with nobody to tell; the target stays in the cache
  until its fence signals and its buffer is gone.
- `wl_buffer` destroyed while the job is queued: `output_dmabuf_jobs` skips it and the job fails
  as a leftover (same as SHM).
- A copy whose fence poll fails (`CaptureFenceWaiterAction::Failed`) has already taken its damage
  from the per-client accumulator (`take_capture_damage` runs when the copy is submitted). The
  client gets `failed`, and its next `copy_with_damage` frame reports only damage after that
  point, i.e. it under-reports. Accepted: a poll failure is an io_uring error, not a normal
  path, and a client that sees `failed` usually redraws in full.
- A client buffer GLES cannot attach to a framebuffer used to **panic**
  (`assert_eq!(status, FRAMEBUFFER_COMPLETE)` in `render/gles/resources.rs` `make_framebuffer`,
  `.unwrap()` on `image_target_renderbuffer_storage_oes` in `render/gles/context.rs`). Phase 3
  turns both into `Err(RendererError::TargetFailed)`. Vulkan `OutputTarget::import` already
  returns `Err` on every failure (no `unwrap`/`assert` in it).

**Job lifetime**
- Today a finished job and its sample stay in `CaptureRegistry` until the client disconnects
  (nothing else removes them). Phase 2 removes the job and its sample in `capture::deliver`
  right after the `FinishExtFrame` / `FinishScreencopy` event was sent. This is safe for both
  paths: those pending items are the last readers of the job (`ready`/`failed` are sent once);
  `complete_capture` and `fail_capture` already answer `AlreadyFinished` for a missing job; jobs
  not bound to a frame (tests, xwm tests) are never delivered and are unaffected; a fence waiter
  that finishes a removed job does nothing (`finish_dmabuf_capture` returns when the job is
  missing).

**Cursor lookup (for `MULTI_SEAT_PLAN.md`)**
- This plan adds **no** new seat lookup. Output copies use the `capture_cursor` value
  `render_frame` already computes with `drm::capture_cursor_overlay`. Toplevel copies use the new
  `capture::toplevel_cursor_image`, which is the old body of `paint_toplevel_cursor` and reads
  the seat only through `capture::cursor_snapshot`. When the tracks merge, switch
  `cursor_snapshot` and `capture_cursor_overlay` to the multi-seat accessor; nothing in
  `capture_dmabuf.rs` touches `state.seat`.

---

## What already exists (reuse, do not rebuild)

- `Renderer::import_output_target(&DmaBuf) -> Box<dyn RenderTarget>`: GLES
  (`render/gles/renderer.rs`: EGLImage → renderbuffer FBO, cleared on import) and Vulkan
  (`render/vulkan/resources.rs` `OutputTarget::import`: VkImage with
  `DRM_FORMAT_MODIFIER_EXT` tiling over imported dma-buf memory, `COLOR_ATTACHMENT |
  TRANSFER_SRC`, foreign-queue acquire/release in `draw::paint`). The cursor plane already
  renders into such targets.
- `Renderer::import_dmabuf(&DmaBuf) -> Rc<dyn Texture>` (sample a dma-buf), `import_shm`,
  `render`, `wait_acquire`, `make_current`, `capabilities()`.
- `crate::dmabuf::{import_sync_file, DMA_BUF_SYNC_WRITE}`, `crate::sync::{AcquireSync,
  wait_sync_file_cpu}`, `sync::AcquireReadyWaiter` (template for the fence waiter).
- `BufferContent::dmabuf()`, `dimensions()`, `import_rejected()`;
  `WlBuffer::new_dmabuf(NewDmabufWlBufferParams { .. })`.
- `crate::dmabuf_feedback::render_dev_t(&Drm)`.
- `crate::render::mock::MockRenderer` (`import_output_target` honors `fail_output_import_at`
  and `override_target_size`, counts live targets).
- Capture test helpers in `capture.rs` `mod tests`: `client_state`, `insert_output` (640x480 on
  DRM id 1), `insert_buffer`, `output_source`, `with_id`, `shm_capture_buffer`, and the
  `test_request` / `test_dispatch` / `test_sent` / `test_sent_arg` / `test_sent_opcodes` /
  `test_closed` / `test_deliver` helpers above it.

---

## Warnings

`src/main.rs:2` has a crate-level `#![allow(dead_code)]`, so items that get their caller in a
later phase do not warn. Do not add any `allow`. What can still warn is `unused_imports`: every
`use` block below is given verbatim for the phase that writes it; import nothing else. Run
`cargo fmt` before every commit.

---

## Phase 1 — Constraints model

**Goal:** a new module that decides, for a capture source, which device and which formats and
modifiers a dma-buf destination may use, and checks a buffer against that. Nothing calls it yet;
behavior is unchanged.

1. **`src/main.rs`**: add `mod capture_dmabuf;` right after `mod capture;`.

2. **New file `src/capture_dmabuf.rs`**:
   ```rust
   //! DMA-BUF capture: which client dma-bufs a capture accepts, importing them as render
   //! targets, the GPU copy, and waiting for that copy before `ready`.
   //!
   //! An output copy samples the frame tema just rendered and draws the captured rect, then the
   //! cursor, into the client's buffer (jay `gfx_api.rs` `copy_texture`, Hyprland
   //! `ScreenshareFrame.cpp` `copyDmabuf`). A toplevel copy draws the toplevel's recipe straight
   //! into the client's buffer. See ARCHITECTURE.md 5.8.

   use drm::buffer::DrmFourcc;

   use crate::{
       buffer_content::BufferContent,
       capture::{CaptureTarget, ToplevelKey},
       dmabuf::DmaBuf,
       drm::FormatKind,
       protocol_generated::Array,
       render::{FormatSupport, Renderer},
       state::{DrmId, State},
   };

   /// Formats every capture can write, in advertising order. Same pair and order as
   /// `crate::drm::shm_capture_formats`.
   const CAPTURE_FOURCCS_8BIT: [DrmFourcc; 2] = [DrmFourcc::Argb8888, DrmFourcc::Xrgb8888];
   /// Added after the 8-bit pair when the source output renders 10-bit.
   const CAPTURE_FOURCCS_10BIT: [DrmFourcc; 2] = [DrmFourcc::Xrgb2101010, DrmFourcc::Xbgr2101010];

   /// One advertised dma-buf format and the modifiers a client may allocate it with.
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub(crate) struct CaptureDmabufFormat {
       pub fourcc: DrmFourcc,
       /// Sorted, no duplicates, never empty.
       pub modifiers: Vec<u64>,
   }

   /// Where and how a client allocates a dma-buf for one capture source.
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub(crate) struct CaptureDmabufConstraints {
       /// The device that draws the copy.
       pub drm_id: DrmId,
       /// Sent as `dmabuf_device`: the device's render node, like linux-dmabuf `main_device`.
       pub device: libc::dev_t,
       /// Never empty.
       pub formats: Vec<CaptureDmabufFormat>,
   }

   /// Why a dma-buf cannot receive a capture.
   #[derive(Clone, Copy, Debug, Eq, PartialEq)]
   pub enum CaptureDmabufError {
       NotDmabuf,
       /// No DRM device can draw this source, or it renders no capture format.
       NoDevice,
       Size,
       Format,
       Modifier,
   }

   /// Formats a capture can write, with the modifiers the renderer can both draw into and
   /// sample (linux-dmabuf `create` test-imports the buffer for sampling).
   pub(crate) fn capture_dmabuf_formats(
       render_formats: &[FormatSupport],
       sample_formats: &[FormatSupport],
       ten_bit_source: bool,
   ) -> Vec<CaptureDmabufFormat> {
       let mut wanted: Vec<DrmFourcc> = CAPTURE_FOURCCS_8BIT.to_vec();
       if ten_bit_source {
           wanted.extend(CAPTURE_FOURCCS_10BIT);
       }
       wanted
           .into_iter()
           .filter_map(|fourcc| {
               let render = render_formats.iter().find(|format| format.fourcc == fourcc)?;
               let sample = sample_formats.iter().find(|format| format.fourcc == fourcc)?;
               let mut modifiers: Vec<u64> = render
                   .modifiers
                   .iter()
                   .copied()
                   .filter(|modifier| sample.modifiers.contains(modifier))
                   .collect();
               modifiers.sort_unstable();
               modifiers.dedup();
               if modifiers.is_empty() {
                   return None;
               }
               Some(CaptureDmabufFormat { fourcc, modifiers })
           })
           .collect()
   }

   /// Whether `dmabuf` (an output render buffer) can be sampled as a texture. Probed once per
   /// render buffer; an output whose buffer cannot be sampled stays SHM-only. The first failure
   /// is logged at info, later ones (the second buffer, other outputs, mode changes) at debug.
   pub(crate) fn probe_capture_sampleable(renderer: &mut dyn Renderer, dmabuf: &DmaBuf) -> bool {
       static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
       match renderer.test_import_dmabuf(dmabuf) {
           Ok(()) => true,
           Err(error) => {
               if LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                   log::debug!("output buffer cannot be sampled; dma-buf capture is off: {error}");
               } else {
                   log::info!("output buffer cannot be sampled; dma-buf capture is off: {error}");
               }
               false
           }
       }
   }

   /// Device that draws a toplevel capture: the one behind its primary output, else the first.
   pub(crate) fn toplevel_dmabuf_device(state: &State, key: ToplevelKey) -> Option<DrmId> {
       let from_output = crate::capture::toplevel_rendered_bounds(state, key)
           .and_then(|bounds| state.primary_output_for_rect(bounds, None))
           .and_then(|output_id| state.outputs.try_get(output_id))
           .map(|output| output.backend.drm_id);
       from_output.or_else(|| state.drm.iter().next().map(|(drm_id, _)| drm_id))
   }

   /// Dma-buf constraints for a capture source. `None` keeps the source SHM-only.
   pub(crate) fn dmabuf_constraints(
       state: &State,
       target: CaptureTarget,
   ) -> Option<CaptureDmabufConstraints> {
       #[cfg(test)]
       if let Some(constraints) = &state.capture_dmabuf_override {
           return Some(constraints.clone());
       }
       let (drm_id, ten_bit_source) = match target {
           CaptureTarget::Output(output_id) => {
               let output = state.outputs.try_get(output_id)?;
               let drm_id = output.backend.drm_id;
               let drm = state.drm.try_get(drm_id)?;
               if !drm.output_buffer_sampleable(output.drm_crtc_id) {
                   return None;
               }
               let pq = output.color_description.transfer_function()
                   == crate::color::TransferFunction::St2084Pq;
               let ten_bit = !pq
                   && drm
                       .output_render_format(output.drm_crtc_id)
                       .is_some_and(|format| format.kind == FormatKind::Rgb10);
               (drm_id, ten_bit)
           }
           CaptureTarget::Toplevel(key) => (toplevel_dmabuf_device(state, key)?, false),
       };
       let drm = state.drm.try_get(drm_id)?;
       let device = crate::dmabuf_feedback::render_dev_t(drm)?;
       let formats = capture_dmabuf_formats(
           drm.capture_render_formats(),
           drm.capture_sample_formats(),
           ten_bit_source,
       );
       if formats.is_empty() {
           return None;
       }
       Some(CaptureDmabufConstraints { drm_id, device, formats })
   }

   /// Constraints an ext-image-copy session advertises. A cursor session stays SHM-only.
   pub(crate) fn session_dmabuf_constraints(
       state: &State,
       target: CaptureTarget,
       cursor: bool,
   ) -> Option<CaptureDmabufConstraints> {
       if cursor {
           return None;
       }
       dmabuf_constraints(state, target)
   }

   /// Check a destination against `constraints`. `check_modifier` is off for wlr-screencopy,
   /// which never advertises modifiers.
   pub(crate) fn validate_capture_dmabuf(
       content: &BufferContent,
       width: i32,
       height: i32,
       constraints: &CaptureDmabufConstraints,
       check_modifier: bool,
   ) -> Result<(), CaptureDmabufError> {
       let Some(dmabuf) = content.dmabuf() else {
           return Err(CaptureDmabufError::NotDmabuf);
       };
       if content.import_rejected() {
           return Err(CaptureDmabufError::Format);
       }
       if dmabuf.width != width || dmabuf.height != height {
           return Err(CaptureDmabufError::Size);
       }
       let Some(format) = constraints
           .formats
           .iter()
           .find(|format| format.fourcc == dmabuf.format.drm)
       else {
           return Err(CaptureDmabufError::Format);
       };
       if check_modifier && !format.modifiers.contains(&dmabuf.modifier.0) {
           return Err(CaptureDmabufError::Modifier);
       }
       Ok(())
   }

   /// `dmabuf_device` payload: the `dev_t` in native byte order.
   pub(crate) fn device_array(device: libc::dev_t) -> Array {
       Array(device.to_ne_bytes().to_vec())
   }

   /// `dmabuf_format` modifiers payload: each `u64` in native byte order.
   pub(crate) fn modifier_array(modifiers: &[u64]) -> Array {
       Array(modifiers.iter().flat_map(|modifier| modifier.to_ne_bytes()).collect())
   }

   /// Constraints for tests: DRM id 1 (the device of `test_output_drm1`), dev_t `0xe280`.
   #[cfg(test)]
   pub(crate) fn test_constraints(formats: &[(DrmFourcc, &[u64])]) -> CaptureDmabufConstraints {
       CaptureDmabufConstraints {
           drm_id: DrmId::from(1usize),
           device: 0xe280,
           formats: formats
               .iter()
               .map(|(fourcc, modifiers)| CaptureDmabufFormat {
                   fourcc: *fourcc,
                   modifiers: modifiers.to_vec(),
               })
               .collect(),
       }
   }
   ```
   Tests: a module at the end of the file, opened exactly like this (every later test in this
   file goes in the same module and relies on `use super::*;`):
   ```rust
   #[cfg(test)]
   mod tests {
       use super::*;
   ```
   - `capture_formats_follow_the_renderer_and_the_source_depth`: `render_formats =
     vec![FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![5, 0, 5] },
     FormatSupport { fourcc: DrmFourcc::Argb8888, modifiers: vec![] }, FormatSupport { fourcc:
     DrmFourcc::Xrgb2101010, modifiers: vec![0] }]`; `sample_formats = render_formats.clone()`.
     `capture_dmabuf_formats(&render_formats, &sample_formats, false)` ==
     `vec![CaptureDmabufFormat { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![0, 5] }]`;
     `capture_dmabuf_formats(&render_formats, &sample_formats, true)` == that plus
     `CaptureDmabufFormat { fourcc: DrmFourcc::Xrgb2101010, modifiers: vec![0] }`.
   - `a_render_only_modifier_is_not_advertised`: same `render_formats`; `sample_formats =
     vec![FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![0] }]` →
     `capture_dmabuf_formats(&render_formats, &sample_formats, true) ==
     vec![CaptureDmabufFormat { fourcc: DrmFourcc::Xrgb8888, modifiers: vec![0] }]` (modifier 5
     and the unsampleable `Xrgb2101010` are dropped).
   - `an_unsampleable_output_buffer_is_detected`: with the `content` helper below,
     `let c = content(4, 2, crate::drm::XRGB8888, 0);`
     `probe_capture_sampleable(&mut crate::render::mock::MockRenderer::default(), c.dmabuf().unwrap())`
     is `true`; with a renderer on which `fail_dmabuf_import()` was called it is `false`.
   - `a_dmabuf_is_checked_for_size_format_and_modifier`: helper
     ```rust
     fn content(width: i32, height: i32, format: &'static crate::drm::Format, modifier: u64)
         -> std::rc::Rc<BufferContent>
     {
         let fd = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
         BufferContent::new_dmabuf(
             crate::dmabuf::DmaBuf {
                 id: crate::dmabuf::DmaBufId::next(),
                 width,
                 height,
                 format,
                 modifier: crate::drm::Modifier(modifier),
                 planes: Box::new([crate::dmabuf::DmaBufPlane {
                     offset: 0,
                     stride: (width as u32) * 4,
                     fd,
                 }]),
                 sampling_device: None,
             },
             false,
             false,
         )
     }
     ```
     With `let c = test_constraints(&[(DrmFourcc::Xrgb8888, &[0])]);`:
     `validate_capture_dmabuf(&content(4, 2, crate::drm::XRGB8888, 0), 4, 2, &c, true) == Ok(())`;
     size 4x3 asked → `Err(CaptureDmabufError::Size)`; `crate::drm::ARGB8888` buffer →
     `Err(Format)`; modifier `0x0100_0000_0000_0001` → `Err(Modifier)` with
     `check_modifier = true` and `Ok(())` with `false`. A SHM content
     (`BufferContent::new_single_pixel(0, 0, 0, u32::MAX)`) → `Err(NotDmabuf)`.
   - `no_device_and_no_override_means_shm_only`: `let state =
     crate::test_support::state_for_tests();` `dmabuf_constraints(&state,
     CaptureTarget::Output(crate::state::OutputId::from(0usize)))` is `None`
     (`From<usize>` exists for ids under `cfg(test)`, `src/main.rs` ~:99-104).
   - `the_test_override_replaces_the_drm_lookup`: set `state.capture_dmabuf_override =
     Some(test_constraints(&[(DrmFourcc::Argb8888, &[0])]))`; `dmabuf_constraints` returns it;
     `session_dmabuf_constraints(&state, target, true)` is `None`, with `false` it is `Some`.
   - `arrays_are_native_endian`: `device_array(0x0102).0 == 0x0102u64.to_ne_bytes().to_vec()`;
     `modifier_array(&[1, 2]).0.len() == 16` and its first 8 bytes are `1u64.to_ne_bytes()`.

3. **`src/state.rs`**:
   - In `pub struct State`, right after the field
     `pub(crate) dmabuf_importers: Option<Vec<crate::render::mock::MockDmabufImporter>>,` (and
     its `#[cfg(test)]`, ~:1236) add:
     ```rust
     /// Replaces the DRM lookup of `capture_dmabuf::dmabuf_constraints` in capture tests.
     #[cfg(test)]
     pub(crate) capture_dmabuf_override: Option<crate::capture_dmabuf::CaptureDmabufConstraints>,
     ```
   - In `State::new`, right after `dmabuf_importers: None,` (and its `#[cfg(test)]`, ~:1396) add
     ```rust
     #[cfg(test)]
     capture_dmabuf_override: None,
     ```
   If `State` is built by struct literal anywhere else (`grep -rn "dmabuf_importers:" src`),
   add the same two lines there.

4. **`src/drm.rs`**, inside `impl Drm` right after `pub fn supported_dmabuf_read_formats`
   (~:3597), add:
   ```rust
   /// Formats and modifiers this device's renderer can draw into. Capture destinations use them.
   pub(crate) fn capture_render_formats(&self) -> &[crate::render::FormatSupport] {
       &self.renderer.capabilities().render_formats
   }

   /// Formats and modifiers this device's renderer can sample. A client capture buffer must
   /// also pass linux-dmabuf's sampling test, so constraints intersect with these.
   pub(crate) fn capture_sample_formats(&self) -> &[crate::render::FormatSupport] {
       self.renderer.sampleable_formats()
   }

   /// Format of the buffer this output renders into now. `None` for an unknown CRTC.
   pub(crate) fn output_render_format(&self, drm_crtc_id: u32) -> Option<&'static Format> {
       self.output(drm_crtc_id)?
           .render_buffer()
           .bo
           .dmabuf()
           .map(|dmabuf| dmabuf.format)
   }

   /// The output's current render buffer can be sampled as a texture (probed at creation).
   pub(crate) fn output_buffer_sampleable(&self, drm_crtc_id: u32) -> bool {
       self.output(drm_crtc_id)
           .is_some_and(|output| output.render_buffer().capture_sampleable)
   }
   ```

5. **`src/drm.rs` `struct RenderBuffer`** (~:5921): add a field after `height: i32,`:
   ```rust
   /// This buffer imports as a sampled texture, so dma-buf captures can copy from it.
   capture_sampleable: bool,
   ```
   In the only literal `Ok(RenderBuffer {` (~:5365, in `make_render_buffer`, whose
   `renderer` parameter is `&mut dyn Renderer`), compute it right after the existing
   `let target = renderer.import_output_target(dmabuf).map_err(…)?;` statement:
   ```rust
   let capture_sampleable =
       !is_cursor && crate::capture_dmabuf::probe_capture_sampleable(renderer, dmabuf);
   ```
   and add `capture_sampleable,` to the literal after `height,`. The `!is_cursor` guard is
   defensive: every current caller passes `is_cursor = false` (`drm.rs` ~:3163-3181,
   ~:5222-5224), but a cursor buffer is never captured, so it must not be probed. Buffers created for a new mode go through the same
   function, so they are probed again. If `make_render_buffer` is not the
   function that builds the literal, or `renderer` has another type there, stop and report.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage only `src/main.rs`, `src/capture_dmabuf.rs`, `src/state.rs`, `src/drm.rs`;
message exactly):
```
Decide which dma-bufs a capture may use

capture_dmabuf computes, for an output or toplevel source, the DRM device
(render node, as linux-dmabuf feedback) and the formats a client may
allocate: ARGB8888 and XRGB8888, plus XRGB2101010 and XBGR2101010 for
a 10-bit non-PQ output, each with the modifiers the renderer can both
render and sample. An output whose render buffer cannot be sampled
(probed once per buffer) stays SHM-only. validate_capture_dmabuf checks
a buffer against them. Nothing uses it yet.
```

---

## Phase 2 — Capture jobs accept dma-bufs and wait for a fence

**Goal:** the shared queue can hold a dma-buf job, knows a "GPU copy submitted, fence pending"
state, and completes it from an io_uring fence poll. Production code still never creates a
dma-buf job (both protocols reject dma-bufs before `submit_capture`), so behavior is unchanged.

1. **`src/capture.rs` imports**: below `use std::collections::{BTreeMap, BTreeSet};` add
   ```rust
   use std::{os::fd::OwnedFd, rc::Rc};
   ```
   and add `DrmId` to the `state::{OutputId, State}` import: `state::{DrmId, OutputId, State},`.

2. **`CaptureJobStatus`** (~:95): add a variant between `Queued` and `Written`:
   ```rust
   /// A dma-buf copy is on the GPU. `CaptureJob::fence` signals when it is done.
   Rendering,
   ```

3. After the `CaptureJobStatus` enum add:
   ```rust
   /// Where a job's pixels go.
   #[derive(Clone, Copy, Debug, Eq, PartialEq)]
   pub(crate) enum CaptureBufferKind {
       /// Written on the CPU from a readback.
       Shm,
       /// Drawn on the GPU by the device that advertised the constraints.
       Dmabuf { device: DrmId },
   }
   ```

4. **`struct CaptureJob`** (~:102): after `with_damage: bool,` add
   ```rust
   kind: CaptureBufferKind,
   /// Fence of a dma-buf copy still on the GPU. `start_capture_fence_waiters` takes it.
   fence: Option<Rc<OwnedFd>>,
   /// The dma-buf could not be used as a render target: ext-image-copy reports
   /// `buffer_constraints`.
   buffer_rejected: bool,
   ```

5. **`CaptureQueueError`** (~:492): add a variant after `Protected`:
   ```rust
   /// The dma-buf does not fit this source's constraints, or no device can draw it.
   Dmabuf(crate::capture_dmabuf::CaptureDmabufError),
   ```

6. **`submit_capture`** (~:514): replace the whole body with:
   ```rust
   if !target_is_live(state, request.target) {
       return Err(CaptureQueueError::SourceGone);
   }
   if state.capture.jobs.values().any(|job| {
       matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering)
           && job.buffer == request.buffer
   }) {
       return Err(CaptureQueueError::BufferBusy);
   }
   let Some(buffer) = request.buffer.try_ref(state) else {
       return Err(CaptureQueueError::BufferGone);
   };
   let content = buffer.content().clone();
   let kind = if content.dmabuf().is_some() {
       let Some(constraints) = crate::capture_dmabuf::dmabuf_constraints(state, request.target)
       else {
           return Err(CaptureQueueError::Dmabuf(
               crate::capture_dmabuf::CaptureDmabufError::NoDevice,
           ));
       };
       crate::capture_dmabuf::validate_capture_dmabuf(
           &content,
           request.width,
           request.height,
           &constraints,
           false,
       )
       .map_err(CaptureQueueError::Dmabuf)?;
       CaptureBufferKind::Dmabuf { device: constraints.drm_id }
   } else {
       content
           .begin_capture_write(request.width, request.height)
           .map_err(CaptureQueueError::Buffer)?;
       CaptureBufferKind::Shm
   };
   let outputs = match (kind, request.target) {
       (CaptureBufferKind::Dmabuf { device }, CaptureTarget::Toplevel(key)) => {
           let Some(output_id) = toplevel_dmabuf_render_output(state, key, device) else {
               return Err(CaptureQueueError::Dmabuf(
                   crate::capture_dmabuf::CaptureDmabufError::NoDevice,
               ));
           };
           crate::drm::request_outputs(state, [output_id], dispatcher);
           vec![output_id]
       }
       _ => schedule_capture(state, dispatcher, request.target),
   };
   state.capture.next_job = state.capture.next_job.saturating_add(1);
   let id = CaptureJobId(state.capture.next_job);
   state.capture.jobs.insert(
       id,
       CaptureJob {
           buffer: request.buffer,
           target: request.target,
           width: request.width,
           height: request.height,
           cursor: request.cursor,
           outputs,
           status: CaptureJobStatus::Queued,
           pixel_rect: None,
           logical_region: None,
           with_damage: false,
           kind,
           fence: None,
           buffer_rejected: false,
       },
   );
   Ok(id)
   ```
   Add right after `outputs_for_toplevel` (~:663):
   ```rust
   /// Output that renders a dma-buf toplevel copy: one the toplevel is on, of `device`, else
   /// any enabled and powered output of `device`. Its scanout is never sampled; only the
   /// device matters. Powered matters: `render_frame` does nothing for an unlit output.
   fn toplevel_dmabuf_render_output(
       state: &State,
       key: ToplevelKey,
       device: DrmId,
   ) -> Option<OutputId> {
       outputs_for_toplevel(state, key)
           .into_iter()
           .find(|output_id| {
               state
                   .outputs
                   .try_get(*output_id)
                   .is_some_and(|output| output.powered && output.backend.drm_id == device)
           })
           .or_else(|| {
               state
                   .outputs
                   .iter()
                   .find(|(_, output)| {
                       output.enabled && output.powered && output.backend.drm_id == device
                   })
                   .map(|(output_id, _)| output_id)
           })
   }
   ```

7. **`publish_screencopy`** and **`publish_ext_frames`** (~:737, ~:774): in each `filter_map`
   replace `if status == CaptureJobStatus::Queued {` with
   ```rust
   if matches!(status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering) {
   ```

8. **`ext_failure_reason`** (~:811): right after the `let Some(job) = … else { … };` add
   ```rust
   if job.buffer_rejected {
       return FailureReason::BufferConstraints as u32;
   }
   ```

9. Add after `fail_capture` (~:622):
   ```rust
   /// A dma-buf copy's fence signaled (`ok`) or could not be waited on. Publishes the frame.
   pub(crate) fn finish_dmabuf_capture(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       job_id: CaptureJobId,
       ok: bool,
   ) {
       let Some(job) = state.capture.jobs.get_mut(&job_id) else {
           return;
       };
       if job.status != CaptureJobStatus::Rendering {
           return;
       }
       job.status = if ok { CaptureJobStatus::Written } else { CaptureJobStatus::Failed };
       job.fence = None;
       publish_screencopy(state, dispatcher);
       publish_ext_frames(state, dispatcher);
   }

   /// Start one fence waiter for every dma-buf copy whose fence nobody polls yet.
   pub(crate) fn start_capture_fence_waiters(state: &mut State, dispatcher: &mut Dispatcher) {
       let mut waits = Vec::new();
       for (job_id, job) in state.capture.jobs.iter_mut() {
           if job.status != CaptureJobStatus::Rendering {
               continue;
           }
           let Some(fence) = job.fence.take() else {
               continue;
           };
           match fence.try_clone() {
               Ok(fence) => waits.push((*job_id, fence)),
               Err(error) => {
                   log::warn!("capture fence dup failed ({error}); waiting on the CPU");
                   if let Err(error) = crate::sync::wait_sync_file_cpu(
                       std::os::fd::AsFd::as_fd(&*fence),
                   ) {
                       log::warn!("capture fence CPU wait failed: {error}");
                   }
                   job.status = CaptureJobStatus::Written;
               }
           }
       }
       for (job_id, fence) in waits {
           let waiter_id = crate::capture_dmabuf::fresh_fence_waiter_id();
           dispatcher.start_model(
               waiter_id,
               crate::capture_dmabuf::CaptureFenceWaiter::new(waiter_id, job_id, fence),
           );
       }
   }
   ```
   (A job switched to `Written` in the error branch is published by the caller's
   `publish_*` call that follows, see Phase 4.)

9b. **Forget a job once its frame is answered.** In `pub fn deliver` (~:2469), in the arm
   `Pending::FinishExtFrame { frame, job } => { … }`, add as the last two statements of the arm
   (after the `if let Some(frame) = frame.try_ref_mut(state) { … }` block):
   ```rust
   state.capture.jobs.remove(&job);
   state.capture.samples.remove(&job);
   ```
   Add the same two lines at the end of the `Pending::FinishScreencopy { frame, job } => { … }`
   arm. Nothing reads a job after its finish event: `ready`/`failed` are sent once (the slot is
   `reported`), `complete_capture`/`fail_capture` already return `AlreadyFinished` for a missing
   job, `finish_dmabuf_capture` returns for a missing job, and jobs not bound to a frame are never
   delivered. If an existing test fails because it reads a job or sample after `test_deliver`,
   stop and report.

   Also drop a finished job when its frame object is destroyed before delivery. In
   `CaptureRegistry::forget_ext_frame` (~:388), make the first statements:
   ```rust
   let finished: Vec<CaptureJobId> = self
       .ext_frames
       .iter()
       .filter(|slot| slot.frame == frame)
       .filter_map(|slot| slot.job)
       .filter(|job| {
           self.jobs.get(job).is_some_and(|job| {
               !matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering)
           })
       })
       .collect();
   for job in finished {
       self.jobs.remove(&job);
       self.samples.remove(&job);
   }
   ```
   and the same in `forget_screencopy` (~:393) with `self.screencopy` instead of
   `self.ext_frames`. A job that is still `Queued` or `Rendering` when its frame is destroyed is
   kept: removing it would free its buffer for a new capture while the old one is still pending
   or on the GPU (`destroying_an_ext_frame_allows_another_and_a_second_capture_is_rejected`
   relies on today's behavior). Such a job finishes later with no frame to answer and stays in
   the registry until the client disconnects (`drop_client`). This leak exists today for every
   job; it is noted, not fixed, in this plan.

10. **`src/capture_dmabuf.rs`**: replace the whole `use` section (from `use drm::buffer::DrmFourcc;`
    to the end of the `use crate::{…};` block) with exactly:
    ```rust
    use std::{
        io,
        os::fd::{AsRawFd, OwnedFd},
        sync::atomic::{AtomicU64, Ordering},
    };

    use drm::buffer::DrmFourcc;

    use crate::{
        buffer_content::BufferContent,
        capture::{CaptureJobId, CaptureTarget, ToplevelKey},
        dmabuf::DmaBuf,
        drm::FormatKind,
        io_uring::{model::IoUringAction, ring::RingId},
        protocol_generated::Array,
        render::{FormatSupport, Renderer},
        runner::{Dispatcher, Model, Redispatcher},
        state::{DrmId, State},
    };
    ```
    Then add (template:
    `sync::AcquireReadyWaiter`, sync-file branch):
    ```rust
    model_instance_id!(pub(crate) CaptureFenceWaiterId => CaptureFenceWaiter);

    pub(crate) fn fresh_fence_waiter_id() -> CaptureFenceWaiterId {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        CaptureFenceWaiterId::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Polls the fence of one dma-buf capture copy, then completes the job.
    pub(crate) struct CaptureFenceWaiter {
        waiter_id: CaptureFenceWaiterId,
        job_id: CaptureJobId,
        fence: OwnedFd,
        /// The pending poll.
        op_id: Option<RingId>,
    }

    #[derive(Debug)]
    pub(crate) enum CaptureFenceWaiterAction {
        Start,
        Ready,
        Failed,
        Stop,
    }

    impl CaptureFenceWaiter {
        pub(crate) fn new(
            waiter_id: CaptureFenceWaiterId,
            job_id: CaptureJobId,
            fence: OwnedFd,
        ) -> Self {
            Self { waiter_id, job_id, fence, op_id: None }
        }
    }

    impl Model for CaptureFenceWaiter {
        type Action = CaptureFenceWaiterAction;

        const START: Option<Self::Action> = Some(CaptureFenceWaiterAction::Start);
        const STOP: Option<Self::Action> = Some(CaptureFenceWaiterAction::Stop);

        fn process(
            &mut self,
            state: &mut State,
            action: Self::Action,
            dispatcher: &mut Dispatcher,
        ) -> std::result::Result<(), crate::runner::ModelFailure> {
            match action {
                CaptureFenceWaiterAction::Start => {
                    let op_id = RingId::fresh();
                    self.op_id = Some(op_id);
                    dispatcher.dispatch(IoUringAction::Poll {
                        id: Some(op_id),
                        fd: self.fence.as_raw_fd(),
                        dispatch_to: Redispatcher::to_instance(
                            self.waiter_id,
                            |result: io::Result<crate::io_uring::ring::PollCompleted>| match result {
                                Ok(_) => CaptureFenceWaiterAction::Ready,
                                Err(error) => {
                                    log::warn!("capture fence poll failed: {:?}", error);
                                    CaptureFenceWaiterAction::Failed
                                }
                            },
                        ),
                    });
                }
                CaptureFenceWaiterAction::Ready => {
                    // A poll is multishot: remove it.
                    if let Some(op_id) = self.op_id.take() {
                        dispatcher.dispatch(IoUringAction::PollRemove { target: op_id });
                    }
                    crate::capture::finish_dmabuf_capture(state, dispatcher, self.job_id, true);
                    dispatcher.stop_model(self.waiter_id);
                }
                CaptureFenceWaiterAction::Failed => {
                    self.op_id = None;
                    crate::capture::finish_dmabuf_capture(state, dispatcher, self.job_id, false);
                    dispatcher.stop_model(self.waiter_id);
                }
                CaptureFenceWaiterAction::Stop => {
                    if let Some(op_id) = self.op_id.take() {
                        dispatcher.dispatch(IoUringAction::PollRemove { target: op_id });
                    }
                }
            }
            Ok(())
        }
    }
    ```
    `CaptureJobId` must be nameable from here: it is `pub struct CaptureJobId(u64)` in
    `capture.rs`, already `pub`.

11. **Exhaustive matches on `CaptureQueueError`**:
    - `src/wayland_objects/ext_image_copy_capture_frame_v1.rs` `queue_capture` (~:158): add
      `| CaptureQueueError::Dmabuf(_)` to the arm that fails with `BufferConstraints`
      (the one listing `Buffer(_) | BufferGone | EmptyRegion`).
    - `src/wayland_objects/zwlr_screencopy_frame_v1.rs` `copy` (~:224): change
      `Err(CaptureQueueError::Buffer(_) | CaptureQueueError::BufferGone)` to
      `Err(CaptureQueueError::Buffer(_) | CaptureQueueError::BufferGone | CaptureQueueError::Dmabuf(_))`.
      (`SCREENCOPY_DMABUF_PLAN.md` refines this.)

12. **Tests** in `src/capture.rs` `mod tests`. Add these helpers next to `shm_capture_buffer`:
    ```rust
    fn insert_dmabuf_buffer(
        client: &mut crate::clients::Client,
        state: &mut State,
        id: u32,
        width: i32,
        height: i32,
        format: &'static crate::drm::Format,
        modifier: crate::drm::Modifier,
    ) -> Resolved<WlBufferId> {
        let fd = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width,
            height,
            format,
            modifier,
            planes: Box::new([crate::dmabuf::DmaBufPlane {
                offset: 0,
                stride: (width as u32) * 4,
                fd,
            }]),
            sampling_device: None,
        };
        client
            .insert_object(
                state,
                WlBuffer::new_dmabuf(crate::wayland_objects::wl_buffer::NewDmabufWlBufferParams {
                    id: WlBufferId::from(id),
                    dmabuf,
                    y_inverted: false,
                    import_rejected: false,
                })
                .unwrap(),
            )
            .0
    }

    fn pipe_pair() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            )
        }
    }

    fn xrgb_constraints(modifiers: &[u64]) -> crate::capture_dmabuf::CaptureDmabufConstraints {
        crate::capture_dmabuf::test_constraints(&[(drm::buffer::DrmFourcc::Xrgb8888, modifiers)])
    }
    ```
    Tests:
    - `submit_capture_checks_a_dmabuf_against_the_device`: `client_state()`, `insert_output`
      (640x480, DRM 1), `insert_dmabuf_buffer(.., 40, 640, 480, crate::drm::XRGB8888,
      crate::drm::Modifier::LINEAR)`. `request = CaptureJobRequest { target:
      CaptureTarget::Output(output_id), buffer, width: 640, height: 480, cursor:
      CaptureCursor::Hidden }`.
      1. No override → `Err(CaptureQueueError::Dmabuf(CaptureDmabufError::NoDevice))` (import
         `crate::capture_dmabuf::CaptureDmabufError` in the test).
      2. Override `crate::capture_dmabuf::test_constraints(&[(drm::buffer::DrmFourcc::Argb8888, &[0])])`
         → `Err(CaptureQueueError::Dmabuf(CaptureDmabufError::Format))`.
      3. Override `xrgb_constraints(&[0])`, request with `width: 320` →
         `Err(CaptureQueueError::Dmabuf(CaptureDmabufError::Size))`.
      4. Override `xrgb_constraints(&[0x0100_0000_0000_0001])` (modifier not checked here) →
         `Ok(job)`; `state.capture.jobs[&job].kind == CaptureBufferKind::Dmabuf { device:
         DrmId::from(1usize) }`; a second identical submit → `Err(BufferBusy)`.
    - `a_rendering_dmabuf_job_is_busy_unpublished_and_finished_by_its_fence`: as above with
      override `xrgb_constraints(&[0])`, `Ok(job)`. Set
      `status = CaptureJobStatus::Rendering`, `fence = Some(Rc::new(read))` (from `pipe_pair`,
      keep `write` alive). Second submit → `Err(BufferBusy)`.
      `start_capture_fence_waiters(&mut state, &mut dispatcher)` →
      `dispatcher.test_has_queued_action::<crate::capture_dmabuf::CaptureFenceWaiterAction>(|a|
      matches!(a, crate::capture_dmabuf::CaptureFenceWaiterAction::Start))` and
      `state.capture.jobs[&job].fence.is_none()`. A second `start_capture_fence_waiters` starts
      nothing new (count Start actions with `test_count_queued_action` is 1).
      `finish_dmabuf_capture(&mut state, &mut dispatcher, job, true)` → status `Written`;
      calling it again with `false` keeps `Written`.
    - `a_capture_fence_waiter_polls_and_fails_its_job_on_error`: job set `Rendering` as above
      (no fence). `let id = crate::capture_dmabuf::CaptureFenceWaiterId::from(9u64);`
      `let mut waiter = crate::capture_dmabuf::CaptureFenceWaiter::new(id, job, read);`
      (`Model` is already imported by the test module's `runner::Model`; add it if not.)
      `waiter.process(&mut state, crate::capture_dmabuf::CaptureFenceWaiterAction::Start, &mut dispatcher).unwrap();`
      → `dispatcher.test_has_queued_action::<crate::io_uring::model::IoUringAction>(|a|
      matches!(a, crate::io_uring::model::IoUringAction::Poll { .. }))`;
      `waiter.process(&mut state, crate::capture_dmabuf::CaptureFenceWaiterAction::Failed, &mut dispatcher).unwrap();`
      → status `Failed` and `dispatcher.test_stop_queued(id)`. A second waiter (id `10u64`) on
      another `Rendering` job: `process(&mut state, …::Start, &mut dispatcher)` then
      `process(&mut state, …::Ready, &mut dispatcher)` → an `IoUringAction::PollRemove { .. }` is
      queued and status `Written`.
    - `destroying_a_finished_frame_drops_its_job`: in a copy of the SHM ext test setup, after
      `apply_rendered_output` (job `Written`) and before `publish_ext_frames`, send the frame's
      `destroy` request (`test_dispatch(.., ExtImageCopyCaptureFrameV1Id::from(34),
      test_request(34, 0, 0))`) → `state.capture.jobs.is_empty()`.
    - In the existing test `an_ext_session_advertises_shm_constraints_and_completes_a_frame`,
      add at its end: `assert!(state.capture.jobs.is_empty());` and
      `assert!(state.capture.samples.is_empty());`. In
      `screencopy_advertises_shm_and_completes_in_protocol_order`, right after the first
      `test_deliver`, add the same two assertions.
    - `a_rejected_dmabuf_reports_buffer_constraints`: job from `submit_capture` (override
      `xrgb_constraints(&[0])`, output target); set `status = Failed`, `buffer_rejected = true`;
      `ext_failure_reason(&state, job) ==
      crate::protocol_generated::ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints as u32`.
    - `a_dmabuf_toplevel_job_renders_on_an_output_of_its_device`: `let output_id =
      insert_output(..)`; `let key = announce_toplevel(&mut state, &mut dispatcher, "Terminal",
      "app");` buffer `insert_dmabuf_buffer(.., 41, 1, 1, XRGB8888, LINEAR)`.
      With override `CaptureDmabufConstraints { drm_id: DrmId::from(2usize), ..xrgb_constraints(&[0]) }`
      → `submit_capture(Toplevel(key), 1x1)` is `Err(Dmabuf(NoDevice))`. With
      `xrgb_constraints(&[0])` → `Ok(job)` and `state.capture.jobs[&job].outputs ==
      vec![output_id]`.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage `src/capture.rs`, `src/capture_dmabuf.rs`,
`src/wayland_objects/ext_image_copy_capture_frame_v1.rs`,
`src/wayland_objects/zwlr_screencopy_frame_v1.rs`; message exactly):
```
Let capture jobs hold a dma-buf and wait for its fence

submit_capture accepts a dma-buf whose size and format fit the source's
constraints and records the device that must draw it. A toplevel job is
rendered by an output of that device. A new Rendering status keeps the
job busy and unpublished until CaptureFenceWaiter sees its render fence
signal. Import failures will report buffer_constraints. A job and its
sample are forgotten once the frame got ready or failed. Neither
protocol hands a dma-buf to the queue yet.
```

---

## Phase 3 — GPU copy helpers and the render-target cache

**Goal:** everything that touches the renderer for a dma-buf capture, testable with
`MockRenderer`: the per-device target cache, the copy recipes, the render into a client target
with its fence, and the source wait. `Drm` owns a cache; output render buffers can hand out a
texture of themselves. GLES stops panicking on a client buffer it cannot render into, and
honors `blur_reference` on imported targets. Not called from the frame loop yet.

0. **GLES: an unusable imported target is an error, not a panic.** Today
   `render/gles/resources.rs` `EglRenderBuffer::make_framebuffer` asserts
   `FRAMEBUFFER_COMPLETE` and `render/gles/context.rs` `make_render_buffer_from_image` unwraps
   `image_target_renderbuffer_storage_oes`. Output and cursor buffers are tema's own allocations;
   client capture buffers are not.
   - `src/render/gles/resources.rs`: change the import
     `render::{color_pipeline::TexturePipelineKey, RenderDeviceId},` to
     `render::{color_pipeline::TexturePipelineKey, RenderDeviceId, RendererError},`. Replace
     `make_framebuffer` with:
     ```rust
     pub(super) fn make_framebuffer(
         self,
         programs: Rc<GlesPrograms>,
     ) -> Result<EglFrameBuffer, RendererError> {
         let mut framebuffer_object = 0;
         let status = unsafe {
             gl::GenFramebuffers(1, &mut framebuffer_object);
             gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer_object);
             gl::FramebufferRenderbuffer(
                 gl::FRAMEBUFFER as _,
                 gl::COLOR_ATTACHMENT0 as _,
                 gl::RENDERBUFFER as _,
                 self.renderbuffer_object,
             );
             let status = gl::CheckFramebufferStatus(gl::FRAMEBUFFER as _);
             gl::BindFramebuffer(gl::FRAMEBUFFER as _, 0);
             status
         };
         if status != gl::FRAMEBUFFER_COMPLETE as gl::Enum {
             log::warn!("GLES framebuffer of an imported buffer is incomplete: {status:#x}");
             unsafe { gl::DeleteFramebuffers(1, &framebuffer_object) };
             // `self` is dropped on return and deletes the renderbuffer.
             return Err(RendererError::TargetFailed);
         }

         Ok(EglFrameBuffer {
             egl: self.egl.clone(),
             display: self.display,
             width: self.width,
             height: self.height,
             device_id: self.device_id,
             render_buffer: self,
             framebuffer_object,
             programs,
             linear_blend: RefCell::new(None),
             imported_image: None,
         })
     }
     ```
   - `src/render/gles/context.rs`: replace `make_fb_from_image` and
     `make_render_buffer_from_image` with:
     ```rust
     pub fn make_fb_from_image(
         &self,
         image: &EglImage,
         dmabuf: &DmaBuf,
     ) -> Result<EglFrameBuffer, RendererError> {
         let render_buffer = self.make_render_buffer_from_image(image, dmabuf)?;
         render_buffer.make_framebuffer(Rc::clone(&self.programs))
     }
     ```
     (keep `wait_on_native_fence` between them where it is) and
     ```rust
     pub fn make_render_buffer_from_image(
         &self,
         image: &EglImage,
         dmabuf: &DmaBuf,
     ) -> Result<EglRenderBuffer, RendererError> {
         let mut renderbuffer_object = 0;
         let (storage, gl_error) = unsafe {
             // Bounded: on GL_CONTEXT_LOST `glGetError` may never return NO_ERROR.
             for _ in 0..16 {
                 if gl::GetError() == gl::NO_ERROR as gl::Enum {
                     break;
                 }
             }
             gl::GenRenderbuffers(1, &mut renderbuffer_object);
             gl::BindRenderbuffer(gl::RENDERBUFFER as _, renderbuffer_object);
             let storage = self
                 .egl
                 .image_target_renderbuffer_storage_oes(gl::RENDERBUFFER as _, image.image);
             let gl_error = gl::GetError();
             gl::BindRenderbuffer(gl::RENDERBUFFER as _, 0);
             (storage, gl_error)
         };
         if storage.is_err() || gl_error != gl::NO_ERROR as gl::Enum {
             log::warn!(
                 "GLES renderbuffer storage from an imported buffer failed: egl={storage:?} gl={gl_error:#x}"
             );
             unsafe { gl::DeleteRenderbuffers(1, &renderbuffer_object) };
             return Err(RendererError::TargetFailed);
         }

         Ok(EglRenderBuffer {
             egl: self.egl.clone(),
             display: self.display,
             width: dmabuf.width,
             height: dmabuf.height,
             format: dmabuf.format,
             device_id: self.device_id,
             renderbuffer_object,
         })
     }
     ```
     `RendererError` is already imported in `context.rs`. The error drain follows
     `render/gles/readback.rs:39` but is bounded to 16 reads.
   - `src/render/gles/renderer.rs` `import_output_target` (~:276): change
     `let mut framebuffer = self.context.make_fb_from_image(&image, source);` to
     `let mut framebuffer = self.context.make_fb_from_image(&image, source)?;`.
   - These are the only callers (`grep -rn "make_fb_from_image\|make_render_buffer_from_image\|make_framebuffer" src`
     shows `context.rs` and `renderer.rs` only; if it shows more, stop and report).
   - `import_output_target` has three callers in `drm.rs`, none needs a code change:
     `import_cursor_render_target` (~:1069, `map_err` to a `String`), the cursor allocation loop
     (~:4890, `match`, pushes a failure and `continue`s), and `make_render_buffer` (~:5361,
     `map_err` to `io::Error` and `?`). Behavior change: where GLES used to panic, it now
     returns an error; `make_render_buffer` returns its `io::Error` (the output setup reports it
     as it reports any allocation failure) and the cursor loop tries its next allocation
     method.
   - Vulkan needs nothing: `OutputTarget::import` returns `Err` on every failure.
   - GPU smoke test in `src/render/gles/smoke.rs` (it has a real-device harness, `device()`,
     that skips without a render node). Add, ignored by default because what a driver refuses
     to render varies:
     ```rust
     #[test]
     #[ignore = "needs a GPU; the buffer a driver cannot render into varies"]
     fn an_unrenderable_import_is_an_error_not_a_panic() {
         let Some(mut device) = device() else {
             eprintln!("skipping GLES smoke: no DRM render node");
             return;
         };
         let Some(bo) =
             device
                 .gbm
                 .try_create_bo_with_size(2, 2, DrmFourcc::Nv12, UseFlags::LINEAR)
         else {
             eprintln!("skipping: GBM cannot allocate NV12");
             return;
         };
         let Some(dmabuf) = bo.dmabuf() else {
             eprintln!("skipping: NV12 buffer has no dma-buf");
             return;
         };
         assert!(device.renderer.import_output_target(dmabuf).is_err());
     }
     ```
     Run it by hand with `cargo test an_unrenderable_import -- --ignored` on a machine with a
     GPU; before this step it aborts on the `assert_eq!`/`unwrap`. If `try_create_bo_with_size`
     has another signature, stop and report.

0b. **GLES: honor `blur_reference` on imported targets.** In `src/render/gles/pipeline.rs`,
   `EglFrameBuffer::render` (~:162): add a last parameter `blur_reference: Option<(i32, i32)>,`
   and replace `self.draw().render_frame_elements_to_target(` with
   ```rust
   let mut draw = self.draw();
   if let Some((width, height)) = blur_reference {
       draw.width = width;
       draw.height = height;
   }
   draw.render_frame_elements_to_target(
   ```
   (the arguments that follow stay). `GlesDraw::width/height` are what blur padding is measured
   against (`blur_snapshot_bounds`); the offscreen path already builds its `GlesDraw` from the
   reference size the same way (`renderer.rs` `self.draw(reference_width, reference_height)`).
   In `src/render/gles/renderer.rs` `render`, add `frame.blur_reference,` as the last argument of
   `framebuffer.render(…)`. Output frames pass `blur_reference: None`, so nothing changes for
   them. If `EglFrameBuffer::render` has another caller, stop and report.

1. **`src/capture.rs`**: after `fn orient_cursor` (~:1207) add
   ```rust
   /// The cursor rotated into the capture's buffer orientation, and where it lands in buffer
   /// pixels. `argb` is premultiplied DRM `ARGB8888` bytes.
   pub(crate) struct OrientedCursorPixels {
       pub place: CapturePixelRect,
       pub width: i32,
       pub height: i32,
       pub stride: usize,
       pub argb: Vec<u8>,
   }

   pub(crate) fn oriented_cursor_pixels(cursor: &CaptureCursorImage) -> Option<OrientedCursorPixels> {
       let oriented = orient_cursor(cursor)?;
       let place = cursor_buffer_rect(cursor)?;
       if place.width <= 0 || place.height <= 0 {
           return None;
       }
       Some(OrientedCursorPixels {
           place,
           width: oriented.width,
           height: oriented.height,
           stride: oriented.stride,
           argb: oriented.argb,
       })
   }
   ```

2. **`src/capture_dmabuf.rs`**: replace the whole `use` section with exactly:
   ```rust
   use std::{
       io,
       os::fd::{AsFd, AsRawFd, OwnedFd},
       rc::{Rc, Weak},
       sync::atomic::{AtomicU64, Ordering},
   };

   use drm::buffer::DrmFourcc;

   use crate::{
       buffer_content::BufferContent,
       capture::{CaptureCursorImage, CaptureJobId, CapturePixelRect, CaptureTarget, ToplevelKey},
       dmabuf::{DmaBuf, DmaBufId},
       drm::FormatKind,
       io_uring::{model::IoUringAction, ring::RingId},
       protocol_generated::Array,
       region::{DamageRegion, RectI},
       render::{
           FormatSupport, FrameElement, FramePhase, OutputFrameRecipe, RenderFrame,
           RenderSyncMode, RenderTarget, Renderer, RendererError, ShmImage, Texture,
           TextureElement, TextureMask, TextureSource,
       },
       runner::{Dispatcher, Model, Redispatcher},
       state::{DrmId, State},
       sync::AcquireSync,
       transform::{Mat3, OutputPresentationTransform},
   };
   ```
   Add:
   ```rust
   /// Imported client capture buffers kept per DRM device.
   pub(crate) const CAPTURE_TARGET_CACHE_LIMIT: usize = 16;

   /// One client dma-buf imported as a render target.
   #[derive(Debug)]
   struct CaptureTargetEntry {
       id: DmaBufId,
       content: Weak<BufferContent>,
       target: Box<dyn RenderTarget>,
       /// Fence of the last render into `target`. The entry outlives its buffer until it signals.
       last_fence: Option<Rc<OwnedFd>>,
   }

   /// Client capture buffers of one DRM device, imported once and reused while the
   /// `wl_buffer` lives. Oldest idle entries go first past the limit.
   #[derive(Debug, Default)]
   pub(crate) struct CaptureTargetCache {
       entries: Vec<CaptureTargetEntry>,
   }

   impl CaptureTargetCache {
       pub(crate) fn len(&self) -> usize {
           self.entries.len()
       }

       pub(crate) fn is_empty(&self) -> bool {
           self.entries.is_empty()
       }

       /// Drop entries whose buffer is gone and whose last render finished.
       pub(crate) fn prune(&mut self) {
           self.entries.retain(|entry| {
               entry.content.strong_count() > 0 || !fence_done(entry.last_fence.as_deref())
           });
       }

       /// Wait for every render still on the GPU, then drop every target. The device
       /// context must be current.
       pub(crate) fn clear_blocking(&mut self) {
           for entry in &self.entries {
               if let Some(fence) = entry.last_fence.as_deref() {
                   if let Err(error) = crate::sync::wait_sync_file_cpu(fence.as_fd()) {
                       log::warn!("capture target fence wait failed: {error}");
                   }
               }
           }
           self.entries.clear();
       }

       /// Index of the target for `content`, importing it on first use.
       fn index_for(
           &mut self,
           renderer: &mut dyn Renderer,
           content: &Rc<BufferContent>,
       ) -> Result<usize, RendererError> {
           renderer.make_current();
           self.prune();
           let Some(dmabuf) = content.dmabuf() else {
               return Err(RendererError::ImportFailed);
           };
           if let Some(index) = self.entries.iter().position(|entry| entry.id == dmabuf.id) {
               let entry = self.entries.remove(index);
               self.entries.push(entry);
               return Ok(self.entries.len() - 1);
           }
           let target = renderer.import_output_target(dmabuf)?;
           if target.width() != dmabuf.width || target.height() != dmabuf.height {
               return Err(RendererError::TargetFailed);
           }
           self.evict_to(CAPTURE_TARGET_CACHE_LIMIT - 1);
           self.entries.push(CaptureTargetEntry {
               id: dmabuf.id,
               content: Rc::downgrade(content),
               target,
               last_fence: None,
           });
           Ok(self.entries.len() - 1)
       }

       /// Drop the oldest idle entries until at most `keep` remain. Busy entries stay.
       fn evict_to(&mut self, keep: usize) {
           while self.entries.len() > keep {
               let Some(index) = self
                   .entries
                   .iter()
                   .position(|entry| fence_done(entry.last_fence.as_deref()))
               else {
                   break;
               };
               self.entries.remove(index);
           }
       }
   }

   /// `true` when there is no fence or it already signaled.
   fn fence_done(fence: Option<&OwnedFd>) -> bool {
       let Some(fence) = fence else {
           return true;
       };
       let mut pfd = libc::pollfd { fd: fence.as_raw_fd(), events: libc::POLLIN, revents: 0 };
       let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
       ready > 0 && (pfd.revents & libc::POLLIN) != 0
   }

   /// Explicit fence when the renderer can export one, else a blocking render.
   pub(crate) fn capture_sync_mode(renderer: &dyn Renderer) -> RenderSyncMode {
       if renderer.capabilities().explicit_sync {
           RenderSyncMode::ExplicitInFence
       } else {
           RenderSyncMode::BlockingFinishFallback
       }
   }

   /// Make the next render wait for the output render that produced the copy's source.
   pub(crate) fn wait_for_source_render(renderer: &mut dyn Renderer, fence: Option<&OwnedFd>) {
       let Some(fence) = fence else {
           return;
       };
       let copy = match fence.try_clone() {
           Ok(copy) => copy,
           Err(error) => {
               log::warn!("output fence dup failed ({error}); waiting on the CPU");
               if let Err(error) = crate::sync::wait_sync_file_cpu(fence.as_fd()) {
                   log::warn!("output fence CPU wait failed: {error}");
               }
               return;
           }
       };
       if let Err(error) = renderer.wait_acquire(&AcquireSync::from_sync_file(copy)) {
           log::warn!("capture copy could not wait for the output render: {error}");
       }
   }

   /// One full-alpha textured quad for a capture recipe. `damage` covers the whole target.
   fn copy_element(
       texture: Rc<dyn Texture>,
       x: i32,
       y: i32,
       width: i32,
       height: i32,
       target_width: i32,
       target_height: i32,
       blend: bool,
   ) -> FrameElement {
       let damage = RectI::new(0, 0, target_width.max(1), target_height.max(1))
           .map(DamageRegion::from_rect)
           .unwrap_or_else(DamageRegion::new);
       FrameElement::Texture {
           phase: FramePhase::Content,
           element: TextureElement {
               source: TextureSource::Texture,
               texture,
               x,
               y,
               width,
               height,
               tex_transform: Mat3::identity(),
               damage,
               blend,
               alpha: u8::MAX,
               alpha_multiplier: u32::MAX,
               color: None,
               alpha_mode: 0,
               yuv: None,
               mask: TextureMask::None,
           },
       }
   }

   /// Copy `rect` of an output buffer (`source`, `source_width` x `source_height`) into a
   /// `rect`-sized target, then draw the cursor at `place` (output buffer pixels).
   pub(crate) fn output_copy_recipe(
       source: Rc<dyn Texture>,
       source_width: i32,
       source_height: i32,
       rect: CapturePixelRect,
       cursor: Option<(Rc<dyn Texture>, CapturePixelRect)>,
   ) -> OutputFrameRecipe {
       let mut elements = vec![copy_element(
           source,
           -rect.x,
           -rect.y,
           source_width,
           source_height,
           rect.width,
           rect.height,
           false,
       )];
       if let Some((texture, place)) = cursor {
           elements.push(copy_element(
               texture,
               place.x - rect.x,
               place.y - rect.y,
               place.width,
               place.height,
               rect.width,
               rect.height,
               true,
           ));
       }
       OutputFrameRecipe { elements }
   }

   /// Upload the oriented cursor. `None` (logged) leaves the copy without a cursor.
   fn cursor_texture(
       renderer: &mut dyn Renderer,
       cursor: &CaptureCursorImage,
   ) -> Option<(Rc<dyn Texture>, CapturePixelRect)> {
       let pixels = crate::capture::oriented_cursor_pixels(cursor)?;
       match renderer.import_shm(ShmImage {
           bytes: &pixels.argb,
           width: pixels.width,
           height: pixels.height,
           stride: pixels.stride,
           fourcc: DrmFourcc::Argb8888,
       }) {
           Ok(texture) => Some((texture, pixels.place)),
           Err(error) => {
               log::warn!("capture cursor upload failed: {error}");
               None
           }
       }
   }

   /// Tell implicit-sync readers of the client buffer to wait for our copy.
   fn attach_write_fence(dmabuf: &DmaBuf, fence: &OwnedFd) {
       for plane in dmabuf.planes.iter() {
           if let Err(error) =
               crate::dmabuf::import_sync_file(&plane.fd, crate::dmabuf::DMA_BUF_SYNC_WRITE, fence)
           {
               log::debug!("capture buffer did not take an implicit write fence: {error}");
               return;
           }
       }
   }

   /// Make the next render wait until every earlier reader and writer of the client buffer is
   /// done. Vulkan `draw::paint` waits only for the fences of sampled textures, never for its
   /// target's, and the client may still be reading the previous frame from this buffer.
   fn wait_for_previous_users(renderer: &mut dyn Renderer, dmabuf: &DmaBuf) {
       for plane in dmabuf.planes.iter() {
           match crate::dmabuf::export_sync_file(&plane.fd, crate::dmabuf::DMA_BUF_SYNC_WRITE) {
               Ok(fence) => {
                   if let Err(error) = renderer.wait_acquire(&AcquireSync::from_sync_file(fence)) {
                       log::debug!("capture buffer wait failed: {error}");
                   }
               }
               Err(error) if crate::dmabuf::sync_file_export_unsupported(&error) => return,
               Err(error) => {
                   log::debug!("capture buffer fences could not be exported: {error}");
                   return;
               }
           }
       }
   }

   /// Draw `recipe` into the client buffer behind `content`. `Ok(Some(fence))` while the GPU
   /// still writes, `Ok(None)` when it already finished.
   fn render_into(
       renderer: &mut dyn Renderer,
       cache: &mut CaptureTargetCache,
       content: &Rc<BufferContent>,
       recipe: &OutputFrameRecipe,
       sync_mode: RenderSyncMode,
       blur_reference: Option<(i32, i32)>,
       source_fence: Option<&OwnedFd>,
   ) -> Result<Option<OwnedFd>, RendererError> {
       // Import and size check first: a wait queued before a failure would stay in Vulkan's
       // pending acquires and delay an unrelated later render.
       let index = cache.index_for(renderer, content)?;
       let Some(full) = RectI::new(
           0,
           0,
           cache.entries[index].target.width(),
           cache.entries[index].target.height(),
       ) else {
           return Err(RendererError::RenderFailed);
       };
       let damage = DamageRegion::from_rect(full);
       wait_for_source_render(renderer, source_fence);
       if let Some(dmabuf) = content.dmabuf() {
           wait_for_previous_users(renderer, dmabuf);
       }
       let result = {
           let target: &mut dyn RenderTarget = &mut *cache.entries[index].target;
           renderer.render(
               target,
               RenderFrame {
                   recipe,
                   damage: &damage,
                   preserve_contents: false,
                   presentation_transform: OutputPresentationTransform::FlipY,
                   sync_mode,
                   blur_reference,
                   clear_color: Some([0.0, 0.0, 0.0, 0.0]),
                   linear_blend: None,
               },
           )
       };
       let completion = match result {
           Ok(completion) => completion,
           Err(error) => {
               log::warn!("capture render into a client dma-buf failed: {error}");
               cache.entries.remove(index);
               return Err(error);
           }
       };
       let Some(fence) = completion.in_fence_fd else {
           cache.entries[index].last_fence = None;
           return Ok(None);
       };
       if let Some(dmabuf) = content.dmabuf() {
           attach_write_fence(dmabuf, &fence);
       }
       match fence.try_clone() {
           Ok(copy) => {
               cache.entries[index].last_fence = Some(Rc::new(fence));
               Ok(Some(copy))
           }
           Err(error) => {
               log::warn!("capture fence dup failed ({error}); waiting on the CPU");
               if let Err(error) = crate::sync::wait_sync_file_cpu(fence.as_fd()) {
                   log::warn!("capture fence CPU wait failed: {error}");
               }
               cache.entries[index].last_fence = None;
               Ok(None)
           }
       }
   }

   /// Output capture: copy `rect` of the output buffer `source` into `content`, with the
   /// cursor when `cursor` is given. `source_fence` is the output render's fence; the copy
   /// waits for it once the client buffer is imported.
   pub(crate) fn copy_output_to_dmabuf(
       renderer: &mut dyn Renderer,
       cache: &mut CaptureTargetCache,
       source: Rc<dyn Texture>,
       source_size: (i32, i32),
       content: &Rc<BufferContent>,
       rect: CapturePixelRect,
       cursor: Option<&CaptureCursorImage>,
       sync_mode: RenderSyncMode,
       source_fence: Option<&OwnedFd>,
   ) -> Result<Option<OwnedFd>, RendererError> {
       let cursor = cursor.and_then(|cursor| cursor_texture(renderer, cursor));
       let recipe = output_copy_recipe(source, source_size.0, source_size.1, rect, cursor);
       render_into(renderer, cache, content, &recipe, sync_mode, None, source_fence)
   }

   /// Toplevel capture: draw the toplevel's recipe, then the cursor, into `content`.
   /// `blur_reference` is the output size, as on the SHM path.
   pub(crate) fn render_toplevel_to_dmabuf(
       renderer: &mut dyn Renderer,
       cache: &mut CaptureTargetCache,
       content: &Rc<BufferContent>,
       mut recipe: OutputFrameRecipe,
       cursor: Option<&CaptureCursorImage>,
       sync_mode: RenderSyncMode,
       blur_reference: (i32, i32),
   ) -> Result<Option<OwnedFd>, RendererError> {
       if let Some((texture, place)) = cursor.and_then(|cursor| cursor_texture(renderer, cursor)) {
           let (width, height) = content.dimensions();
           recipe.elements.push(copy_element(
               texture,
               place.x,
               place.y,
               place.width,
               place.height,
               width,
               height,
               true,
           ));
       }
       render_into(renderer, cache, content, &recipe, sync_mode, Some(blur_reference), None)
   }
   ```
   Do not write the word sequence of a GLES type name (see `render/mock.rs`
   `gles_types_stay_inside_the_gles_module`) outside comments in this file.

3. **`src/render/mock.rs`** (`MockRenderer`):
   - New fields after `target_size_override`:
     ```rust
     explicit_fences: bool,
     fail_render: bool,
     rendered_elements: RefCell<Vec<usize>>,
     ```
     In `Default`: `explicit_fences: false, fail_render: false, rendered_elements:
     RefCell::new(Vec::new()),`.
   - New methods in `impl MockRenderer`:
     ```rust
     pub(crate) fn return_explicit_fences(&mut self) {
         self.explicit_fences = true;
     }

     pub(crate) fn fail_render(&mut self) {
         self.fail_render = true;
     }

     /// Element count of each recipe passed to `render`, in call order.
     pub(crate) fn rendered_element_counts(&self) -> Vec<usize> {
         self.rendered_elements.borrow().clone()
     }

     pub(crate) fn wait_acquire_count(&self) -> usize {
         self.calls
             .borrow()
             .iter()
             .filter(|call| **call == Call::WaitAcquire)
             .count()
     }
     ```
   - Replace `fn render` with:
     ```rust
     fn render(
         &mut self,
         _target: &mut dyn RenderTarget,
         frame: RenderFrame<'_>,
     ) -> Result<RenderCompletion, RendererError> {
         self.record(Call::Render);
         self.rendered_elements
             .borrow_mut()
             .push(frame.recipe.elements.len());
         if self.fail_render {
             return Err(RendererError::RenderFailed);
         }
         if self.explicit_fences {
             let fence = OwnedFd::from(std::fs::File::open("/dev/null").expect("dev null"));
             return Ok(RenderCompletion::explicit(fence));
         }
         Ok(RenderCompletion::blocking_fallback())
     }
     ```

4. **`src/drm.rs`**:
   - `pub struct Drm` (~:498): right after `single_pixel_textures: …,` add
     ```rust
     /// Client capture dma-bufs imported as render targets. Dropped before `renderer`.
     capture_targets: crate::capture_dmabuf::CaptureTargetCache,
     ```
     In the constructor literal (`let mut drm_backend = Self {`, ~:2904) after
     `single_pixel_textures: Default::default(),` add `capture_targets: Default::default(),`.
   - `impl Drop for Drm` (~:518): after `self.outputs.clear();` add
     `self.capture_targets.clear_blocking();`.
   - In `impl Drm`, after `output_buffer_sampleable` (Phase 1), add:
     ```rust
     /// Drop imported capture targets whose buffer is gone and whose last copy finished.
     pub(crate) fn prune_capture_targets(&mut self) {
         if self.capture_targets.is_empty() {
             return;
         }
         self.renderer.make_current();
         self.capture_targets.prune();
     }
     ```
     (Phase 4 calls it at the end of every `render_frame`.)
   - `struct RenderBuffer` (~:5921): add a first field
     ```rust
     /// This buffer imported as a texture for capture copies. Dropped first.
     capture_source: Option<Rc<dyn Texture>>,
     ```
     In `impl Drop for RenderBuffer`, make `self.capture_source = None;` the first statement
     of `drop`, before the `unsafe` block. In the only literal `Ok(RenderBuffer {` (~:5365) add
     `capture_source: None,`.
   - After `fn read_output_capture_copies` (~:6741) add:
     ```rust
     /// Texture view of an output render buffer, imported once. Capture copies sample it.
     fn render_buffer_capture_source(
         renderer: &mut dyn Renderer,
         buffer: &mut RenderBuffer,
     ) -> Result<Rc<dyn Texture>, crate::render::RendererError> {
         if let Some(texture) = &buffer.capture_source {
             return Ok(Rc::clone(texture));
         }
         let Some(dmabuf) = buffer.bo.dmabuf() else {
             return Err(crate::render::RendererError::ImportFailed);
         };
         let texture = renderer.import_dmabuf(dmabuf)?;
         buffer.capture_source = Some(Rc::clone(&texture));
         Ok(texture)
     }
     ```
     (`Rc`, `Texture` and `Renderer` are already imported at the top of `drm.rs`.)

5. **Tests** in `src/capture_dmabuf.rs` `mod tests` (reuse the Phase 1 `content` helper; use
   `crate::render::mock::MockRenderer`, `crate::render::inert_texture`):
   - `the_output_copy_recipe_crops_the_source_and_places_the_cursor`:
     `output_copy_recipe(inert_texture(), 640, 480, CapturePixelRect { x: 10, y: 20, width:
     100, height: 50 }, Some((inert_texture(), CapturePixelRect { x: 30, y: 25, width: 24,
     height: 24 })))` has two `FrameElement::Texture` elements; the first has `(x, y, width,
     height) == (-10, -20, 640, 480)` and `blend == false`; the second `(20, 5, 24, 24)` and
     `blend == true`; both `damage.extents() == RectI::new(0, 0, 100, 50)`. Without a cursor:
     one element.
   - `a_capture_target_is_imported_once_and_dropped_with_its_buffer`: `MockRenderer::default()`,
     `CaptureTargetCache::default()`, `let c = content(4, 2, crate::drm::XRGB8888, 0);`. Two
     `copy_output_to_dmabuf(&mut renderer, &mut cache, inert_texture(), (4, 2), &c,
     CapturePixelRect { x: 0, y: 0, width: 4, height: 2 }, None,
     RenderSyncMode::BlockingFinishFallback)` both return `Ok(None)`;
     `renderer.output_import_count() == 1`, `renderer.live_targets() == 1`,
     `renderer.rendered_element_counts() == vec![1, 1]`, `!cache.is_empty()`.
     `drop(c); cache.prune();` → `cache.is_empty()`, `cache.len() == 0`,
     `renderer.live_targets() == 0`.
   - `a_busy_target_outlives_its_buffer_until_the_fence_signals`: as above, one copy; then set
     `cache.entries[0].last_fence = Some(Rc::new(read))` from a pipe (same `pipe2` code as the
     Phase 2 helper); `drop(c); cache.prune();` → `cache.len() == 1`. Write one byte into the
     pipe (`unsafe { libc::write(write.as_raw_fd(), [1u8].as_ptr().cast(), 1) } == 1`);
     `cache.prune();` → `cache.len() == 0`.
   - `the_cache_keeps_at_most_sixteen_idle_targets`: 17 contents (kept in a `Vec`), one copy each
     → `cache.len() == CAPTURE_TARGET_CACHE_LIMIT` and `renderer.live_targets() == 16`.
   - `an_explicit_fence_is_returned_and_kept`: `renderer.return_explicit_fences()`; the copy
     returns `Ok(Some(_))`; `cache.entries[0].last_fence.is_some()`.
   - `a_failed_render_drops_the_target`: `renderer.fail_render()`; the copy returns
     `Err(RendererError::RenderFailed)`; `cache.len() == 0`; `renderer.live_targets() == 0`.
   - `an_import_failure_or_a_size_mismatch_is_reported`: `renderer.fail_output_import_at(0)` →
     `Err(RendererError::TargetFailed)`; a new renderer with `override_target_size(8, 8)` →
     `Err(RendererError::TargetFailed)` and `live_targets() == 0`.
   - `a_painted_copy_uploads_and_draws_the_cursor`: cursor
     `CaptureCursorImage { local_x: 0, local_y: 0, width: 1, height: 1, pixel_width: 1,
     pixel_height: 1, stride: 4, argb: vec![1, 2, 3, 255], mode_width: 4, mode_height: 2,
     scale: crate::state::FractionalScale::ONE, transform: 0 }` (bind it as `cursor`); copy with
     `Some(&cursor)` →
     `rendered_element_counts() == vec![2]` and `shm_import_count() == 1`.
   - Every `copy_output_to_dmabuf` call in these tests passes `None` as the last
     (`source_fence`) argument unless said otherwise.
   - `a_failed_import_queues_no_wait`: `renderer.fail_output_import_at(0)`; a copy with
     `source_fence = Some(&OwnedFd::from(std::fs::File::open("/dev/null").unwrap()))` returns
     `Err(RendererError::TargetFailed)` and `renderer.wait_acquire_count() == 0`. The same copy
     on a fresh renderer succeeds with `wait_acquire_count() == 1`.
   - `the_copy_waits_for_the_output_render_fence`: `wait_for_source_render(&mut renderer,
     None)` → `wait_acquire_count() == 0`; with `Some(&OwnedFd::from(File::open("/dev/null")))`
     → `1`.
   - `toplevel_render_appends_the_cursor`: with the same `cursor` value as the previous test,
     `render_toplevel_to_dmabuf(&mut renderer, &mut cache, &c, OutputFrameRecipe::default(),
     Some(&cursor), RenderSyncMode::BlockingFinishFallback, (4, 2))` → `Ok(None)` and
     `rendered_element_counts() == vec![1]`. Then with `OutputFrameRecipe { elements:
     vec![copy_element(inert_texture(), 0, 0, 4, 2, 4, 2, false)] }` and `None` cursor →
     `rendered_element_counts() == vec![1, 1]`.
   - `the_client_buffer_wait_is_skipped_when_the_kernel_cannot_export`: a `/dev/null` plane
     cannot export a sync file (`ENOTTY`), so after one copy `renderer.wait_acquire_count() == 0`
     (only `wait_for_source_render` adds waits).
   - `capture_sync_mode_follows_the_renderer`: `MockRenderer::default()` (explicit_sync false)
     → `BlockingFinishFallback`.
   `cache.entries` is private to the module; the tests are inside it, so this compiles.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass (including
`render::mock::compositing_waits_before_render_and_readback` and
`gles_types_stay_inside_the_gles_module`).

**Commit** (stage `src/capture.rs`, `src/capture_dmabuf.rs`, `src/render/mock.rs`,
`src/drm.rs`, `src/render/gles/resources.rs`, `src/render/gles/context.rs`,
`src/render/gles/renderer.rs`, `src/render/gles/pipeline.rs`, `src/render/gles/smoke.rs`;
message exactly):
```
Add the GPU copy into client dma-bufs

A per-device cache imports each client capture dma-buf once as a render
target and drops it when the wl_buffer is gone and its last render
fence signaled, keeping at most 16. An output copy draws a crop of the
output's render buffer, sampled as a texture, then the cursor; a
toplevel copy draws the toplevel recipe. An explicit render fence is
returned and attached to the client buffer as an implicit write fence;
each copy first waits for the buffer's earlier users. Output render
buffers can import themselves as a texture. GLES returns TargetFailed
instead of panicking on an unusable imported buffer and honors
blur_reference on imported targets. Not wired in.
```

---

## Phase 4 — Output copies in the frame loop

**Goal:** an output dma-buf job is copied on the GPU right after `render_output`, its sample is
recorded with the same damage and timestamp rules as SHM, and its fence is waited on before the
frame is published.

1. **`src/capture.rs`**:
   - After `pub(crate) struct RenderedOutputCopy` (~:1316) add:
     ```rust
     /// One queued dma-buf output job for the GPU copy.
     #[derive(Clone, Debug)]
     pub(crate) struct DmabufCopyJob {
         pub job_id: CaptureJobId,
         /// Render-buffer pixels to copy; also the destination size.
         pub rect: CapturePixelRect,
         pub cursor: CaptureCursor,
         pub content: Rc<crate::buffer_content::BufferContent>,
     }

     /// What the GPU copy did for one job: `Ok(Some(fence))` still on the GPU.
     #[derive(Debug)]
     pub(crate) struct DmabufCopyResult {
         pub job_id: CaptureJobId,
         pub result: Result<Option<OwnedFd>, crate::render::RendererError>,
     }
     ```
   - In `output_copy_specs` (~:1281), extend the first `if` condition with
     `|| job.kind != CaptureBufferKind::Shm` (so it reads
     `if job.status != CaptureJobStatus::Queued || job.target != CaptureTarget::Output(output_id) || job.kind != CaptureBufferKind::Shm`).
   - In `apply_rendered_output`, in the `leftovers` filter (~:1408), add
     `&& job.kind == CaptureBufferKind::Shm` as the last condition. Also in the copy loop's
     first `if` (~:1341) add `|| job.kind != CaptureBufferKind::Shm`.
   - After `apply_rendered_output` add:
     ```rust
     /// Dma-buf jobs this output's frame must copy on the GPU. A job whose `wl_buffer` is gone
     /// is skipped and fails as a leftover in `apply_dmabuf_output_copies`.
     pub(crate) fn output_dmabuf_jobs(
         capture: &CaptureRegistry,
         objects: &crate::indexmap::IndexMap<crate::state::ObjectId, Box<dyn crate::object::Object>>,
         output_id: OutputId,
     ) -> Vec<DmabufCopyJob> {
         let mut jobs = Vec::new();
         for (job_id, job) in &capture.jobs {
             if job.status != CaptureJobStatus::Queued
                 || job.target != CaptureTarget::Output(output_id)
                 || !matches!(job.kind, CaptureBufferKind::Dmabuf { .. })
             {
                 continue;
             }
             let Some(rect) = job.pixel_rect else {
                 continue;
             };
             let Some(buffer) = objects
                 .try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(job.buffer.object_id())
             else {
                 continue;
             };
             let content = buffer.content().clone();
             if content.dmabuf().is_none() {
                 continue;
             }
             jobs.push(DmabufCopyJob { job_id: *job_id, rect, cursor: job.cursor, content });
         }
         jobs
     }

     /// A dma-buf job of `device` is queued or on the GPU. Target pruning waits until there
     /// is none, so a recording never pays a Vulkan `device_wait_idle` in the middle.
     pub(crate) fn dmabuf_jobs_pending(capture: &CaptureRegistry, device: DrmId) -> bool {
         capture.jobs.values().any(|job| {
             matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering)
                 && job.kind == CaptureBufferKind::Dmabuf { device }
         })
     }

     fn rejects_buffer(error: &crate::render::RendererError) -> bool {
         matches!(
             error,
             crate::render::RendererError::ImportFailed
                 | crate::render::RendererError::UnsupportedFormat
                 | crate::render::RendererError::TargetFailed
         )
     }

     fn mark_failed(capture: &mut CaptureRegistry, job_id: CaptureJobId, buffer_rejected: bool) {
         if let Some(job) = capture.jobs.get_mut(&job_id) {
             job.status = CaptureJobStatus::Failed;
             job.buffer_rejected = buffer_rejected;
         }
     }

     /// Record the sample, then mark the job written, or rendering while its fence is pending.
     fn finish_gpu_job(
         capture: &mut CaptureRegistry,
         job_id: CaptureJobId,
         rect: CapturePixelRect,
         damage: Vec<CapturePixelRect>,
         fence: Option<OwnedFd>,
         timestamp: CaptureTimestamp,
     ) {
         capture.samples.insert(
             job_id,
             CaptureSample {
                 rect,
                 stride: 0,
                 flags: 0,
                 tv_sec_hi: (timestamp.sec >> 32) as u32,
                 tv_sec_lo: timestamp.sec as u32,
                 tv_nsec: timestamp.nsec,
                 damage,
             },
         );
         if let Some(job) = capture.jobs.get_mut(&job_id) {
             match fence {
                 Some(fence) => {
                     job.status = CaptureJobStatus::Rendering;
                     job.fence = Some(Rc::new(fence));
                 }
                 None => job.status = CaptureJobStatus::Written,
             }
         }
     }

     /// Record GPU copies of this output's frame. Same rect and damage rules as
     /// `apply_rendered_output`. Untouched dma-buf jobs of this output fail.
     pub(crate) fn apply_dmabuf_output_copies(
         capture: &mut CaptureRegistry,
         output_id: OutputId,
         mode_width: i32,
         mode_height: i32,
         scale: crate::state::FractionalScale,
         transform: i32,
         frame_damage: &[CapturePixelRect],
         results: Vec<DmabufCopyResult>,
         timestamp: CaptureTimestamp,
     ) {
         let touched: BTreeSet<_> = results.iter().map(|copy| copy.job_id).collect();
         for DmabufCopyResult { job_id, result } in results {
             let Some(job) = capture.jobs.get(&job_id) else {
                 continue;
             };
             if job.status != CaptureJobStatus::Queued
                 || job.target != CaptureTarget::Output(output_id)
                 || job.kind == CaptureBufferKind::Shm
             {
                 continue;
             }
             let Some(stored) = job.pixel_rect else {
                 continue;
             };
             let region = job.logical_region;
             let with_damage = job.with_damage;
             let cursor = job.cursor;
             let client_id = job.buffer.client_id();
             if output_capture_rect(mode_width, mode_height, scale, transform, region) != Some(stored) {
                 mark_failed(capture, job_id, false);
                 continue;
             }
             let fence = match result {
                 Ok(fence) => fence,
                 Err(error) => {
                     mark_failed(capture, job_id, rejects_buffer(&error));
                     continue;
                 }
             };
             let damage = take_capture_damage(
                 capture,
                 client_id,
                 output_id,
                 cursor,
                 stored,
                 with_damage,
                 frame_damage,
             );
             finish_gpu_job(capture, job_id, stored, damage, fence, timestamp);
         }
         let leftovers: Vec<_> = capture
             .jobs
             .iter()
             .filter(|(id, job)| {
                 !touched.contains(id)
                     && job.status == CaptureJobStatus::Queued
                     && job.target == CaptureTarget::Output(output_id)
                     && job.pixel_rect.is_some()
                     && job.kind != CaptureBufferKind::Shm
             })
             .map(|(id, _)| *id)
             .collect();
         for job_id in leftovers {
             mark_failed(capture, job_id, false);
         }
     }
     ```

2. **`src/drm.rs`**:
   - After `render_buffer_capture_source` add:
     ```rust
     /// GPU copies of this frame into client dma-bufs, one result per job.
     fn copy_output_capture_dmabufs(
         drm: &mut Drm,
         drm_crtc_id: u32,
         output_fence: Option<&std::os::fd::OwnedFd>,
         jobs: Vec<crate::capture::DmabufCopyJob>,
         cursor: Option<&crate::capture::CaptureCursorImage>,
     ) -> Vec<crate::capture::DmabufCopyResult> {
         let sync_mode = crate::capture_dmabuf::capture_sync_mode(&*drm.renderer);
         let Drm { renderer, outputs, capture_targets, .. } = drm;
         let renderer: &mut dyn Renderer = &mut **renderer;
         let source = match outputs.get_mut(&drm_crtc_id) {
             Some(output) => {
                 let buffer = output.pipeline.render_buffer_mut();
                 let size = (buffer.width, buffer.height);
                 render_buffer_capture_source(&mut *renderer, buffer).map(|texture| (texture, size))
             }
             None => Err(crate::render::RendererError::RenderFailed),
         };
         if let Err(error) = &source {
             log::warn!("output buffer cannot be sampled for a dma-buf capture: {error}");
         }
         jobs.into_iter()
             .map(|job| {
                 // A source failure is not the client's buffer: report `unknown`.
                 let result = match &source {
                     Ok((texture, size)) => {
                         let cursor = if job.cursor == crate::capture::CaptureCursor::Painted {
                             cursor
                         } else {
                             None
                         };
                         crate::capture_dmabuf::copy_output_to_dmabuf(
                             &mut *renderer,
                             &mut *capture_targets,
                             Rc::clone(texture),
                             *size,
                             &job.content,
                             job.rect,
                             cursor,
                             sync_mode,
                             output_fence,
                         )
                     }
                     Err(_) => Err(crate::render::RendererError::RenderFailed),
                 };
                 crate::capture::DmabufCopyResult { job_id: job.job_id, result }
             })
             .collect()
     }
     ```
   - In `render_frame`, inside `if crate::capture::output_sample_pending(&state.capture,
     self.output_id) {` (~:7359), right after the `crate::capture::apply_rendered_output(…);`
     call and before the closing `}` of that `if`, add:
     ```rust
     let dmabuf_jobs = crate::capture::output_dmabuf_jobs(
         &state.capture,
         &state.objects,
         self.output_id,
     );
     if !dmabuf_jobs.is_empty() {
         let results = copy_output_capture_dmabufs(
             drm,
             drm_crtc_id,
             render_completion.in_fence_fd.as_ref(),
             dmabuf_jobs,
             capture_cursor.as_ref(),
         );
         crate::capture::apply_dmabuf_output_copies(
             &mut state.capture,
             self.output_id,
             mode_width,
             mode_height,
             scale,
             transform,
             &frame_damage,
             results,
             crate::capture::capture_timestamp_now(),
         );
     }
     ```
     `render_completion`, `capture_cursor`, `mode_width`, `mode_height`, `scale`, `transform`,
     `frame_damage` and `drm` are the locals already used by the SHM copy right above. If any
     has a different name there, stop and report.
   - At the end of `render_frame` (~:7720), change
     ```rust
     sample_pending_toplevel_captures(state, self.drm_id, drm_crtc_id, self.output_id);
     crate::capture::publish_screencopy(state, dispatcher);
     crate::capture::publish_ext_frames(state, dispatcher);
     ```
     to
     ```rust
     sample_pending_toplevel_captures(state, self.drm_id, drm_crtc_id, self.output_id);
     crate::capture::start_capture_fence_waiters(state, dispatcher);
     crate::capture::publish_screencopy(state, dispatcher);
     crate::capture::publish_ext_frames(state, dispatcher);
     if !crate::capture::dmabuf_jobs_pending(&state.capture, self.drm_id) {
         state.drm.get_mut(self.drm_id).prune_capture_targets();
     }
     ```
     (`state.drm.get_mut(self.drm_id)` is the same accessor `render_frame` already uses for
     `drm`; `prune_capture_targets` itself returns at once when the cache is empty.) Pruning
     here releases client targets soon after a recording stops instead of at the next capture;
     skipping it while a dma-buf job of this device is pending keeps a Vulkan target drop
     (`device_wait_idle`) out of an active recording.
   - In the direct-scanout success path (~:7276-7282), right after its
     `sample_pending_toplevel_captures(state, self.drm_id, drm_crtc_id, self.output_id);` and
     before its `return;`, add
     ```rust
     crate::capture::start_capture_fence_waiters(state, dispatcher);
     crate::capture::publish_screencopy(state, dispatcher);
     crate::capture::publish_ext_frames(state, dispatcher);
     if !crate::capture::dmabuf_jobs_pending(&state.capture, self.drm_id) {
         state.drm.get_mut(self.drm_id).prune_capture_targets();
     }
     ```
     so a toplevel copy finished in that path is published at once instead of at the next
     frame, and a direct-scanout stream (no composited frames) still releases dead targets.

3. **Tests** in `src/capture.rs` `mod tests`:
   - `the_shm_pass_leaves_dmabuf_jobs_to_the_gpu_copy`: `insert_output` (640x480),
     override `xrgb_constraints(&[0])`, dma-buf 640x480 id 40; `submit_output_capture(&mut
     state, &mut dispatcher, output_id, buffer, CaptureCursor::Painted, None, true)` →
     `Ok(job)`. `output_copy_specs(..)` is empty. `apply_rendered_output(&mut state.capture,
     &state.objects, output_id, 640, 480, FractionalScale::ONE, 0, &[], vec![],
     CaptureTimestamp { sec: 1, nsec: 0 })` leaves the job `Queued`.
     `output_dmabuf_jobs(&state.capture, &state.objects, output_id)` has one entry with
     `rect == CapturePixelRect { x: 0, y: 0, width: 640, height: 480 }` and
     `cursor == CaptureCursor::Painted`.
   - `gpu_copy_results_finish_wait_or_fail_their_jobs`: three dma-buf buffers (ids 40, 41, 42,
     640x480) and three jobs (`with_damage = true`), one more (id 43) left out of the results.
     `apply_dmabuf_output_copies(&mut state.capture, output_id, 640, 480, ONE, 0,
     &[CapturePixelRect { x: 0, y: 0, width: 640, height: 480 }], vec![
     DmabufCopyResult { job_id: a, result: Ok(None) },
     DmabufCopyResult { job_id: b, result: Ok(Some(read)) },
     DmabufCopyResult { job_id: c, result: Err(crate::render::RendererError::ImportFailed) }],
     CaptureTimestamp { sec: 3, nsec: 4 })`. Then: `a` is `Written` and its sample has
     `damage == vec![CapturePixelRect { x: 0, y: 0, width: 640, height: 480 }]` and
     `tv_sec_lo == 3`; `b` is `Rendering` with `fence.is_some()` and a sample; `c` is `Failed`
     with `buffer_rejected`; `d` (left out) is `Failed` without `buffer_rejected`.
     `start_capture_fence_waiters` queues one `CaptureFenceWaiterAction::Start`.
   - `dmabuf_jobs_pending_follows_the_device`: with one queued dma-buf job (override
     `xrgb_constraints(&[0])`, device `DrmId::from(1usize)`),
     `dmabuf_jobs_pending(&state.capture, DrmId::from(1usize))` is `true` and with
     `DrmId::from(2usize)` `false`; after `apply_dmabuf_output_copies` with `Ok(None)` it is
     `false` for both.
   - `a_gpu_copy_for_a_resized_output_fails`: one job, apply with mode `320, 240` and
     `Ok(None)` → `Failed`, no sample.
   - The existing `an_ext_session_advertises_shm_constraints_and_completes_a_frame` and
     `screencopy_advertises_shm_and_completes_in_protocol_order` must still pass unchanged.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass. Manual check is in
Phase 6 (nothing creates an output dma-buf job before it).

**Commit** (stage `src/capture.rs`, `src/drm.rs`; message exactly):
```
Copy output frames into client dma-bufs on the GPU

Right after an output renders, every queued dma-buf job of that output
waits for the render fence, samples the render buffer and draws the
requested rect plus the painted cursor into the client's buffer. The
sample keeps the SHM damage and timestamp rules. A job whose copy is
still on the GPU is published when its fence signals.
```

---

## Phase 5 — Toplevel copies into dma-bufs

**Goal:** a toplevel dma-buf job is rendered straight into the client buffer by an output of its
device, with the painted cursor on the GPU.

1. **`src/capture.rs`**:
   - Split `paint_toplevel_cursor` (~:922). Add above it:
     ```rust
     /// The cursor over a toplevel capture, in toplevel buffer pixels. The seat is read only
     /// through `cursor_snapshot` (MULTI_SEAT_PLAN.md replaces that lookup).
     pub(crate) fn toplevel_cursor_image(
         state: &mut State,
         key: ToplevelKey,
     ) -> Option<CaptureCursorImage> {
         if state.session_lock.input_gated() {
             return None;
         }
         let bounds = toplevel_rendered_bounds(state, key)?;
         let scale = toplevel_capture_scale(state, bounds);
         let (pixel_width, pixel_height) = bounds.capture_pixel_size(scale)?;
         let image = cursor_snapshot(state, scale)?;
         Some(CaptureCursorImage {
             local_x: image.origin_x.saturating_sub(bounds.x),
             local_y: image.origin_y.saturating_sub(bounds.y),
             width: image.logical_width,
             height: image.logical_height,
             pixel_width: image.width,
             pixel_height: image.height,
             stride: image.stride,
             argb: image.argb,
             mode_width: pixel_width,
             mode_height: pixel_height,
             scale,
             transform: 0,
         })
     }
     ```
     and replace the body of `paint_toplevel_cursor` with:
     ```rust
     let Some(cursor) = toplevel_cursor_image(state, key) else {
         return;
     };
     blend_cursor_into_copy(
         bytes,
         stride,
         CapturePixelRect { x: 0, y: 0, width: cursor.mode_width, height: cursor.mode_height },
         &cursor,
     );
     ```
   - After `queued_toplevel_job` (~:1602) add:
     ```rust
     /// The client dma-buf of a dma-buf job, while its `wl_buffer` lives.
     pub(crate) fn job_dmabuf_content(
         state: &State,
         job_id: CaptureJobId,
     ) -> Option<Rc<crate::buffer_content::BufferContent>> {
         let job = state.capture.jobs.get(&job_id)?;
         if job.kind == CaptureBufferKind::Shm {
             return None;
         }
         let content = job.buffer.try_ref(state)?.content().clone();
         content.dmabuf()?;
         Some(content)
     }
     ```
   - After `apply_rendered_toplevel` (~:1847) add:
     ```rust
     /// Record a GPU toplevel copy. Same size and damage rules as `apply_rendered_toplevel`.
     pub(crate) fn apply_dmabuf_toplevel(
         capture: &mut CaptureRegistry,
         key: ToplevelKey,
         bounds_width: i32,
         bounds_height: i32,
         frame_damage: &[CapturePixelRect],
         job_id: CaptureJobId,
         result: Result<Option<OwnedFd>, crate::render::RendererError>,
         timestamp: CaptureTimestamp,
     ) {
         let Some(job) = capture.jobs.get(&job_id) else {
             return;
         };
         if job.status != CaptureJobStatus::Queued || job.target != CaptureTarget::Toplevel(key) {
             return;
         }
         let cursor = job.cursor;
         let with_damage = job.with_damage;
         let client_id = job.buffer.client_id();
         let Some(stored) = job.pixel_rect else {
             return;
         };
         if bounds_width != stored.width || bounds_height != stored.height {
             mark_failed(capture, job_id, false);
             return;
         }
         let fence = match result {
             Ok(fence) => fence,
             Err(error) => {
                 mark_failed(capture, job_id, rejects_buffer(&error));
                 return;
             }
         };
         let damage =
             take_toplevel_damage(capture, client_id, key, cursor, stored, with_damage, frame_damage);
         finish_gpu_job(capture, job_id, stored, damage, fence, timestamp);
     }
     ```

2. **`src/drm.rs`**:
   - `struct PreparedToplevelCapture` (~:6784): add fields
     ```rust
     /// Client dma-buf of a dma-buf job. `None` for SHM.
     dmabuf: Option<Rc<crate::buffer_content::BufferContent>>,
     /// Painted cursor for a dma-buf job. SHM jobs blend it on the CPU later.
     cursor: Option<crate::capture::CaptureCursorImage>,
     ```
   - `struct RenderedToplevelCapture` (~:6795): add field
     ```rust
     /// Result of a GPU copy into a client dma-buf. `None` for the SHM readback path.
     gpu: Option<Result<Option<std::os::fd::OwnedFd>, crate::render::RendererError>>,
     ```
   - In `sample_pending_toplevel_captures`, inside the `for job_id in jobs` loop, after
     `let visual = …;` add
     ```rust
     let dmabuf = crate::capture::job_dmabuf_content(state, job_id);
     let cursor = if dmabuf.is_some()
         && crate::capture::capture_job_cursor(state, job_id)
             == Some(crate::capture::CaptureCursor::Painted)
     {
         crate::capture::toplevel_cursor_image(state, key)
     } else {
         None
     };
     ```
     and add `dmabuf, cursor,` to the `PreparedToplevelCapture { … }` literal.
   - In the same function, make the first statements of the `for mut item in rendered` loop:
     ```rust
     if let Some(gpu) = item.gpu.take() {
         crate::capture::apply_dmabuf_toplevel(
             &mut state.capture,
             item.key,
             item.bounds_width,
             item.bounds_height,
             &item.damage,
             item.copy.job_id,
             gpu,
             timestamp,
         );
         continue;
     }
     ```
   - Add a free function before `render_prepared_toplevels`:
     ```rust
     /// Snapshot damage of a toplevel in its capture buffer pixels.
     fn toplevel_snapshot_damage(
         snapshots: &[crate::wayland_objects::wl_surface::SurfaceRenderState],
         bounds: RectI,
         scale: crate::state::FractionalScale,
     ) -> Vec<crate::capture::CapturePixelRect> {
         snapshots
             .iter()
             .flat_map(|snapshot| snapshot.damage.rects().iter().copied())
             .filter_map(|rect| {
                 let physical = rect.translate(-bounds.x, -bounds.y).scaled_out(scale)?;
                 Some(crate::capture::CapturePixelRect {
                     x: physical.x,
                     y: physical.y,
                     width: physical.width,
                     height: physical.height,
                 })
             })
             .collect()
     }
     ```
     and in `render_prepared_toplevels` replace the existing
     `let damage = item.snapshots.iter() … .collect();` (the `Vec<CapturePixelRect>` built after
     the readback, ~:6997) with
     `let damage = toplevel_snapshot_damage(&item.snapshots, bounds, item.scale);`.
   - In `render_prepared_toplevels`, in the `failed` closure literal add `gpu: None,`, and in the
     final `RenderedToplevelCapture { … }` literal add `gpu: None,`.
   - In `render_prepared_toplevels`, insert the block below right after the statement
     `let (reference_width, reference_height) = drm.output(drm_crtc_id).map(…).unwrap_or((pixel_width, pixel_height));`
     (~:6954-6960, it directly follows `wait_scene_acquires(drm, &items);`) and before
     `let mut target = match drm.renderer.create_offscreen_target(…)`. That way the dma-buf path
     uses the same blur reference as the SHM path:
     ```rust
     if let Some(content) = item.dmabuf.as_ref() {
         let sync_mode = crate::capture_dmabuf::capture_sync_mode(&*drm.renderer);
         let Drm { renderer, capture_targets, .. } = &mut *drm;
         let gpu = crate::capture_dmabuf::render_toplevel_to_dmabuf(
             &mut **renderer,
             &mut *capture_targets,
             content,
             recipe,
             item.cursor.as_ref(),
             sync_mode,
             (reference_width, reference_height),
         );
         return RenderedToplevelCapture {
             key: item.key,
             bounds_width: pixel_width,
             bounds_height: pixel_height,
             damage: toplevel_snapshot_damage(&item.snapshots, bounds, item.scale),
             copy: crate::capture::RenderedOutputCopy {
                 job_id: item.job_id,
                 bytes: Vec::new(),
                 stride: 0,
                 read_ok: gpu.is_ok(),
             },
             gpu: Some(gpu),
         };
     }
     ```
     `recipe` is the `build_output_frame_recipe(…)` value above; it is moved only in this
     returning branch.

3. **Tests** in `src/capture.rs` `mod tests`:
   - `a_toplevel_dmabuf_copy_checks_its_size_and_records_the_sample`: as in the Phase 2 toplevel
     test, get two `Ok(job)`s (buffers 41 and 42, 1x1) and set each
     `pixel_rect = Some(CapturePixelRect { x: 0, y: 0, width: 1, height: 1 })`.
     `apply_dmabuf_toplevel(&mut state.capture, key, 2, 2, &[], a, Ok(None), ts)` → `a` `Failed`.
     `apply_dmabuf_toplevel(.., key, 1, 1, &[], b, Ok(None), ts)` → `b` `Written`, sample present
     with empty damage (`with_damage` false). A third job (buffer 43) with
     `Err(RendererError::TargetFailed)` → `Failed` and `buffer_rejected`.
   - `job_dmabuf_content_is_only_for_dmabuf_jobs`: an SHM job (from `shm_capture_buffer`) → `None`;
     a dma-buf job → `Some`.
   - Existing toplevel and cursor tests (`a_toplevel_capture_uses_the_rendered_tree_without_consuming_it`,
     `a_painted_capture_blends_the_cursor_without_changing_a_hidden_copy`) still pass.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage `src/capture.rs`, `src/drm.rs`; message exactly):
```
Render toplevel captures into client dma-bufs

A dma-buf toplevel job is drawn by an output of the advertised device
straight into the client's buffer, with the painted cursor as a GPU
texture, instead of an offscreen target and a readback. Size, damage
and fence handling match the output copy.
```

---

## Phase 6 — ext-image-copy-capture advertises and accepts dma-bufs

**Goal:** sessions send `dmabuf_device` / `dmabuf_format`; frames accept a matching dma-buf.

1. Constraints are resent **lazily**, as the SHM size already is: nothing pushes new
   constraints when an output changes mode, depth or device. The next `capture` request
   recomputes them (step 4), resends `shm_format`/`dmabuf_*`/`buffer_size`/`done` when they
   differ from what the session last sent, then checks the attached buffer against the **new**
   constraints. A buffer that no longer fits costs one frame failed with `buffer_constraints`;
   one that still fits is captured. Hyprland resends eagerly on change; keeping tema's existing
   lazy rule avoids a new output-change hook in this plan.

2. **`src/wayland_objects/ext_image_copy_capture_session_v1.rs`**:
   - Import `crate::capture_dmabuf::CaptureDmabufConstraints`.
   - Field after `advertised: Option<(i32, i32)>,`:
     `advertised_dmabuf: Option<CaptureDmabufConstraints>,`; in `new` add
     `advertised_dmabuf: None,`.
   - Getter after `advertised_size`:
     ```rust
     pub(crate) fn advertised_dmabuf(&self) -> Option<CaptureDmabufConstraints> {
         self.advertised_dmabuf.clone()
     }
     ```
   - Replace `send_constraints` (doc comment included) with:
     ```rust
     /// SHM formats, then the dma-buf device and formats when a device can draw this source,
     /// then the source size and `done`. A cursor session gets SHM only. A cursor session with
     /// no cursor image waits for one.
     pub(crate) fn send_constraints(
         &mut self,
         size: Option<(i32, i32)>,
         dmabuf: Option<CaptureDmabufConstraints>,
         dispatcher: &mut ClientDispatcher,
     ) {
         let Some((width, height)) = size else {
             if self.pointer.is_none() {
                 self.mark_stopped(dispatcher);
             }
             return;
         };
         let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
             self.mark_stopped(dispatcher);
             return;
         };
         if self.stopped {
             return;
         }
         for format in crate::drm::shm_capture_formats().filter_map(|format| format.wayland_shm_id) {
             self.send_event(
                 ext_image_copy_capture_session_v1::Event::ShmFormat { format },
                 dispatcher,
             );
         }
         if let Some(constraints) = &dmabuf {
             self.send_event(
                 ext_image_copy_capture_session_v1::Event::DmabufDevice {
                     device: crate::capture_dmabuf::device_array(constraints.device),
                 },
                 dispatcher,
             );
             for format in &constraints.formats {
                 self.send_event(
                     ext_image_copy_capture_session_v1::Event::DmabufFormat {
                         format: format.fourcc as u32,
                         modifiers: crate::capture_dmabuf::modifier_array(&format.modifiers),
                     },
                     dispatcher,
                 );
             }
         }
         self.send_event(
             ext_image_copy_capture_session_v1::Event::BufferSize { width, height },
             dispatcher,
         );
         self.send_event(ext_image_copy_capture_session_v1::Event::Done, dispatcher);
         self.advertised = Some((width as i32, height as i32));
         self.advertised_dmabuf = dmabuf;
     }
     ```

3. **Callers of `send_constraints`**:
   - `ext_image_copy_capture_manager_v1.rs` `CreateSession` (~:128): before
     `if let Some(session) = resolved.try_ref_mut(state) {` add
     `let dmabuf = crate::capture_dmabuf::session_dmabuf_constraints(state, target, false);`
     and call `session.send_constraints(size, dmabuf, dispatcher);`.
   - `ext_image_copy_capture_cursor_session_v1.rs` (~:136): call
     `session.send_constraints(size, None, dispatcher);`.

4. **`src/wayland_objects/ext_image_copy_capture_frame_v1.rs` `queue_capture`**:
   - Replace
     ```rust
     let advertised = session.advertised_size();
     let size = capture::image_copy_buffer_size(state, target, cursor_capture);
     if advertised != size {
         if let Some(session) = self.session.try_ref_mut(state) {
             session.send_constraints(size, dispatcher);
         }
     }
     ```
     with
     ```rust
     let advertised = session.advertised_size();
     let advertised_dmabuf = session.advertised_dmabuf();
     let size = capture::image_copy_buffer_size(state, target, cursor_capture);
     let dmabuf =
         crate::capture_dmabuf::session_dmabuf_constraints(state, target, cursor_capture);
     if advertised != size || advertised_dmabuf != dmabuf {
         if let Some(session) = self.session.try_ref_mut(state) {
             session.send_constraints(size, dmabuf.clone(), dispatcher);
         }
     }
     ```
   - Replace the `let matches = { match buffer_ref.content().begin_capture_write(width, height)
     { … } };` block with:
     ```rust
     let content = buffer_ref.content().clone();
     let matches = if content.dmabuf().is_some() {
         !cursor_capture
             && dmabuf.as_ref().is_some_and(|constraints| {
                 crate::capture_dmabuf::validate_capture_dmabuf(
                     &content,
                     width,
                     height,
                     constraints,
                     true,
                 )
                 .is_ok()
             })
     } else {
         match content.begin_capture_write(width, height) {
             Ok(write) => write.stride_bytes() == (width as usize).saturating_mul(4),
             Err(_) => false,
         }
     };
     ```
   - Replace the frame module doc (its first two lines) with exactly:
     ```rust
     //! One `ext_image_copy_capture_frame_v1`. Capture is accepted once after a SHM or
     //! dma-buf buffer is attached. A stopped source fails an in-flight capture with
     //! `failure_reason.stopped`.
     ```
   - In `ext_image_copy_capture_session_v1.rs`, replace the module doc (its first two lines)
     with exactly:
     ```rust
     //! One `ext_image_copy_capture_session_v1`. At most one frame exists at a time.
     //! SHM and dma-buf constraints are sent when the source size is known. `stopped` is sent once.
     ```

5. **Tests** in `src/capture.rs` `mod tests` (copy the session/frame setup of
   `an_ext_session_advertises_shm_constraints_and_completes_a_frame`: output 2x2 via
   `test_output_drm1(0, 0, 2, 2)`, source 31, manager 32, session 33 with options `1`
   (paint cursors), frame 34). Set `state.capture_dmabuf_override =
   Some(xrgb_constraints(&[0]))` **before** creating the session.
   - `an_ext_session_advertises_dmabuf_constraints_in_order`:
     `test_sent_opcodes(&dispatcher, 33) == vec![1, 1, 2, 3, 0, 4]`;
     `test_sent_arg(&dispatcher, 33, 2, 8)` (array length);
     `test_sent_arg(&dispatcher, 33, 3, drm::buffer::DrmFourcc::Xrgb8888 as u32)`.
   - `an_ext_frame_copies_into_a_matching_dmabuf`: dma-buf `insert_dmabuf_buffer(.., BUFFER,
     2, 2, crate::drm::XRGB8888, crate::drm::Modifier::LINEAR)`; attach + capture (requests
     as in the SHM test); `!test_closed`, `!test_sent(&dispatcher, 34, 4)`.
     `let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);` one job with
     `cursor == CaptureCursor::Painted`. `apply_dmabuf_output_copies(&mut state.capture,
     output_id, 2, 2, ONE, 0, &[CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }],
     vec![DmabufCopyResult { job_id: jobs[0].job_id, result: Ok(None) }], CaptureTimestamp {
     sec: 9, nsec: 8 })`; `publish_ext_frames`; `test_deliver` → `test_sent_arg(&dispatcher,
     34, 0, 0)` (transform), `test_sent_arg(&dispatcher, 34, 1, 0)` (damage x),
     `test_sent(&dispatcher, 34, 2)`, `test_sent(&dispatcher, 34, 3)`.
   - `an_ext_frame_is_ready_only_after_the_copy_fence`: same, but `result: Ok(Some(read))`
     (pipe, keep `write`); after `publish_ext_frames` + `test_deliver`, `!test_sent(&dispatcher,
     34, 3)`; then `finish_dmabuf_capture(&mut state, &mut dispatcher, job, true)` +
     `test_deliver` → `test_sent(&dispatcher, 34, 3)`.
   - `an_ext_frame_fails_a_dmabuf_outside_the_constraints`: four sub-cases, each with a fresh
     `client_state()`; each ends with `test_sent_arg(&dispatcher, 34, 4, 1)` and
     `!test_closed`: (a) modifier `crate::drm::Modifier(0x0100_0000_0000_0001)`; (b) size 3x2; (c) format
     `crate::drm::ARGB8888`; (d) no override at all (SHM-only session, dma-buf attached).
   - `an_ext_frame_whose_dmabuf_import_fails_reports_buffer_constraints`: as the matching case,
     apply `Err(crate::render::RendererError::ImportFailed)` → failed reason 1; with
     `Err(RenderFailed)` (fresh state) → reason 0.
   - `a_cursor_session_never_advertises_or_accepts_a_dmabuf`: with the override set, create a
     pointer cursor session as in `a_pointer_cursor_session_copies_the_cursor_image`; its session
     object never gets opcode 2 or 3.
   - `changed_constraints_are_resent_on_the_next_capture`: create the session with the override
     `xrgb_constraints(&[0])`; then set the override to
     `crate::capture_dmabuf::test_constraints(&[(drm::buffer::DrmFourcc::Argb8888, &[0])])`;
     create frame 34, attach a 2x2 `XRGB8888` LINEAR dma-buf, capture →
     `test_sent_opcodes(&dispatcher, 33)` contains opcode `2` twice (constraints resent) and
     `test_sent_arg(&dispatcher, 34, 4, 1)` (the buffer no longer fits).
   - The existing test `an_ext_session_advertises_shm_constraints_and_completes_a_frame` (no
     override) still asserts `!test_sent(&dispatcher, 33, 2)`.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass.
Manual, on hardware, once with `renderer = "opengl"` and once with `renderer = "vulkan"` in the
config: run an ext-image-copy-capture client with `WAYLAND_DEBUG=1` (grim ≥ 1.5, which uses
ext-image-copy-capture when available, or xdg-desktop-portal-wlr with OBS PipeWire capture) and
check that the session receives `dmabuf_device` and `dmabuf_format` before `done`. With
xdg-desktop-portal-wlr/OBS (which allocates dma-bufs) the recording shows the desktop with a
moving cursor, and a single window when a window source is picked; the compositor log shows no
"capture render into a client dma-buf failed". grim (SHM) still produces a correct PNG.

**Commit** (stage `src/capture.rs`,
`src/wayland_objects/ext_image_copy_capture_session_v1.rs`,
`src/wayland_objects/ext_image_copy_capture_manager_v1.rs`,
`src/wayland_objects/ext_image_copy_capture_cursor_session_v1.rs`,
`src/wayland_objects/ext_image_copy_capture_frame_v1.rs`; message exactly):
```
Offer dma-buf capture in ext-image-copy-capture

Sessions send dmabuf_device and one dmabuf_format per capture format
with its modifiers when a DRM device can draw the source, and resend
them when they change. A frame accepts a dma-buf of the advertised size,
format and modifier and fails anything else with buffer_constraints.
Cursor sessions stay SHM-only.
```

---

## Phase 7 — Documentation

**Goal:** the design is written down where the next reader looks.

1. **`ARCHITECTURE.md`**: insert, right before the line `## 6. Linux Graphics Stack: The Lower
   Half` (~:254), a new section. Use the heading `## 5.8` whether or not a `## 5.7` exists
   (`INPUT_TIMESTAMPS_PLAN.md` on the other track adds `## 5.7`); the anchor is the `## 6.` line,
   so the merge of the two tracks only puts the two sections next to each other.
   ```markdown
   ## 5.8 DMA-BUF capture

   Both capture protocols share `capture.rs`. A job's destination is SHM (CPU readback, as before) or a client dma-buf (`CaptureBufferKind::Dmabuf`). `capture_dmabuf::dmabuf_constraints` decides what a dma-buf destination may be: the device that draws the source (the output's DRM device; for a toplevel, the device of its primary output) advertised by its render node like linux-dmabuf `main_device`, and ARGB8888 and XRGB8888, plus XRGB2101010 and XBGR2101010 when the output renders 10-bit and is not PQ, each with the modifiers the renderer can both render and sample. An output whose render buffer cannot be sampled (probed once per buffer) stays SHM-only. ext-image-copy sends the constraints as `dmabuf_device` / `dmabuf_format` and checks size, format and modifier (`buffer_constraints` otherwise); a change is resent on the next capture. Cursor sessions stay SHM.

   An output copy runs right after `render_output`: the output's render buffer is imported once as a texture (`RenderBuffer::capture_source`), the renderer waits on the frame's render fence and on the client buffer's earlier users, and one render draws the requested rect, then the painted cursor (rotated by `oriented_cursor_pixels`), into the client buffer imported as a render target (`import_output_target`; GLES EGLImage + FBO, Vulkan VkImage on imported memory). A toplevel copy draws the toplevel's recipe straight into the client buffer on a powered output of its device, with the output size as blur reference like the SHM path. The pixels are the output's encoding, as with SHM: a PQ output yields PQ-encoded pixels. Imported targets live in `Drm::capture_targets`, at most 16 per device, pruned at the end of every frame once their `wl_buffer` content is gone and their last fence signaled (a Vulkan target's drop waits for the device to be idle).

   With an explicit render fence the job is `Rendering`: the fence is attached to the client buffer as an implicit write fence and `CaptureFenceWaiter` polls it; `ready` is sent when it signals. Without one the render blocked and the frame is published at once. Damage, presentation time and transform follow the SHM rules. A job and its sample are forgotten once the frame got `ready` or `failed`. An import failure reports `buffer_constraints`, any other GPU failure `unknown`. There is no GPU-reset handling: a fence signaled with an error still yields `ready`.

   The cursor comes from `drm::capture_cursor_overlay` (outputs) and `capture::cursor_snapshot` via `toplevel_cursor_image` (toplevels); those are the only seat lookups of the capture path.
   ```
2. **`src/capture.rs`** module doc (lines 1-9): replace the first line
   ```rust
   //! Shared lifecycle and SHM capture queue for both screenshot protocols.
   ```
   with these two lines:
   ```rust
   //! Shared lifecycle and capture queue (SHM readback or GPU copy into a dma-buf) for both
   //! screenshot protocols. The dma-buf side is in `capture_dmabuf` (ARCHITECTURE.md 5.8).
   ```
   Leave the rest of the doc as is.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass;
`git diff --stat` shows only `ARCHITECTURE.md` and `src/capture.rs`.

**Commit** (stage `ARCHITECTURE.md`, `src/capture.rs`; message exactly):
```
Document dma-buf capture

ARCHITECTURE.md 5.8 describes the constraints, the GPU copy paths, the
target cache, fence handling and failure reasons of dma-buf capture.
```

---

## Open questions (DEFAULTs taken, the user may override)

1. LINEAR is advertised only when the renderer lists it as renderable and sampleable; tema never
   forces it. DEFAULT: keep (forcing an unusable modifier would make every such buffer fail).
2. GLES advertises `DRM_FORMAT_MOD_INVALID` (implicit modifier) because both its lists contain
   it. DEFAULT: keep; Vulkan never lists it.
3. 10-bit formats are offered after the 8-bit ones for a 10-bit SDR output, never for PQ.
   DEFAULT: keep; pixels are in the output's encoding, like SHM.
4. No GPU-reset detection: a fence signaled with an error yields `ready` with undefined pixels.
   DEFAULT: accept until tema handles device loss.
5. Constraint changes are resent lazily (one failed frame when the buffer no longer fits).
   DEFAULT: keep; an eager resend on output change can come later.
6. A hidden-cursor output capture still contains the software cursor when the hardware cursor
   plane is not used (same as SHM today). DEFAULT: unchanged.
