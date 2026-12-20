# wlr-screencopy DMA-BUF (v3 `linux_dmabuf`) — implementation plan

## Goal

`zwlr_screencopy_frame_v1` (tema advertises the manager at version 3) offers only SHM today:
`advertise` sends one `buffer` event per 8-bit SHM format and `buffer_done`, and its doc says
"DMA-BUF stays deferred". After this plan a v3 frame also sends one
`linux_dmabuf(format, width, height)` before `buffer_done`, and `copy` / `copy_with_damage`
accept a dma-buf `wl_buffer` of that size, drawn on the GPU by the core from
`CAPTURE_DMABUF_PLAN.md` (GLES and Vulkan). SHM is unchanged.

Spec: `/usr/share/wlr-protocols/unstable/wlr-screencopy-unstable-v1.xml` (inside the toolbox:
`/run/host/usr/share/wlr-protocols/unstable/…`).

Prerequisite: **all seven phases of `CAPTURE_DMABUF_PLAN.md` are committed** on
`plan/r3-capture`. This plan uses these symbols from it, exactly as named there:
- `crate::capture_dmabuf::{dmabuf_constraints, validate_capture_dmabuf,
  CaptureDmabufConstraints, CaptureDmabufFormat, CaptureDmabufError, test_constraints}`;
- `crate::capture::{CaptureQueueError::Dmabuf, CaptureTarget, output_dmabuf_jobs,
  apply_dmabuf_output_copies, DmabufCopyResult, publish_screencopy, finish_dmabuf_capture,
  CaptureCursor}`;
- the `capture.rs` test helpers `insert_dmabuf_buffer`, `pipe_pair`, `xrgb_constraints`, and
  the test field `State::capture_dmabuf_override`.
The GPU copy, the cursor overlay, the fence wait and `ready` timing are already done by the
output path of that plan (`drm.rs` `copy_output_capture_dmabufs`, called for every queued
dma-buf output job, whichever protocol queued it). This plan only touches the protocol side.

Three phases, in order, one commit each, tree green after each (`cargo fmt`, then `cargo build`
with no new warnings, `cargo test`). If the code does not match what this plan describes, **stop
and report**. Line numbers are hints taken at `0e9c9eb`, before `CAPTURE_DMABUF_PLAN.md`; search
for the named symbol. `src/main.rs` allows dead code crate-wide; only `unused_imports` can warn.

Reference behavior:
- jay `src/ifs/zwlr_screencopy_manager_v1.rs` (v3: `send_buffer`, then `send_linux_dmabuf`, then
  `send_buffer_done`) and `src/ifs/zwlr_screencopy_frame_v1.rs` `send_linux_dmabuf` (one event,
  `XRGB8888`, the frame rect size).
- Hyprland `src/protocols/Screencopy.cpp` (~:93-99: `sendBuffer` for SHM, then
  `sendLinuxDmabuf(format, size)` once, then `sendBufferDone`).
- wlroots `types/wlr_screencopy_v1.c` `frame_handle_copy` (a buffer of the wrong size, or not in
  the advertised format, is the `invalid_buffer` protocol error).

---

## Generated names (verify in `src/protocol_generated.rs`)

- `zwlr_screencopy_frame_v1::Event` (opcode in brackets): `Buffer { format, width, height,
  stride }` (0), `Flags { flags }` (1), `Ready { tv_sec_hi, tv_sec_lo, tv_nsec }` (2),
  `Failed` (3), `Damage { x, y, width, height }` (4), `LinuxDmabuf { format: u32, width: u32,
  height: u32 }` (5), `BufferDone` (6).
- `zwlr_screencopy_frame_v1::LINUX_DMABUF_SINCE == 3`, `BUFFER_DONE_SINCE == 3`.
- Requests: frame `Copy { buffer }` (0), `Destroy` (1), `CopyWithDamage { buffer }` (2);
  manager `CaptureOutput { frame, overlay_cursor, output }` (0; wire order: new frame id,
  `overlay_cursor` int, output object id), `CaptureOutputRegion { frame, overlay_cursor, output,
  x, y, width, height }` (1).
- `zwlr_screencopy_frame_v1::Error::InvalidBuffer`.

If one differs, stop and report.

---

## Decisions (settled, do not revisit)

- **One `linux_dmabuf` event per frame, v3 only**, after the SHM `buffer` events and before
  `buffer_done`, like jay and Hyprland. The spec says "sent once … if linux-dmabuf buffers are
  supported". Its size is the frame's buffer size (the clipped region in render-buffer pixels,
  `capture::output_capture_rect`, the same as the SHM `buffer` events).
- **Format:** `XRGB8888` when the output's dma-buf constraints
  (`capture_dmabuf::dmabuf_constraints(state, CaptureTarget::Output(id))`) contain it, else the
  first format of those constraints (`ARGB8888` before the 10-bit ones). An 8-bit format is
  preferred over the output's 10-bit one because screencopy clients (wf-recorder, wl-screenrec,
  OBS wlrobs) mostly expect 8-bit; jay always sends `XRGB8888`.
- **No `linux_dmabuf` (SHM only)** when there are no constraints (no device, no format, or the
  output buffer cannot be sampled), **or when the output's device is not the linux-dmabuf main
  device** (`constraints.device != capture_dmabuf::linux_dmabuf_main_device(state)`, i.e. not the
  first device of `dmabuf_feedback::collect_devices`, the one default feedback names first).
  This protocol has no device event: clients allocate on the main device, so a buffer for an
  output on another GPU would fail to import. They fall back to SHM instead.
- **No modifier list exists in this protocol**: the client allocates with any modifier it likes
  (or none: `DRM_FORMAT_MOD_INVALID`, e.g. plain `gbm_bo_create`). So `copy` checks **size and
  format only** (`validate_capture_dmabuf(.., check_modifier = false)`). A modifier the GPU
  cannot render shows up as an import failure: the frame gets `failed`, the client is not
  disconnected. Known consequence: on Vulkan, which never renders `DRM_FORMAT_MOD_INVALID`, a
  client that allocates without a modifier gets `failed` on every dma-buf frame (GLES accepts
  it).
- **Errors:**
  - Size: a dma-buf whose size is not the frame size is the protocol error `invalid_buffer`, as
    in wlroots and exactly like a wrong SHM buffer today.
  - Format: tema is deliberately **more lenient** than wlroots and jay (which require the
    advertised format): any format of the output's constraints is accepted (e.g. `ARGB8888` when
    `XRGB8888` was advertised). A format outside the constraints is `invalid_buffer`.
  - A dma-buf sent when no `linux_dmabuf` was advertised (no constraints, or not the main
    device) is `invalid_buffer`.
  - A dma-buf created with `create_immed` that failed the linux-dmabuf import test
    (`BufferContent::import_rejected()`) fails the frame (`failed`, no disconnect): the client
    already got `failed`-like treatment for that buffer elsewhere and the buffer object is
    valid protocol-wise.
  - `CaptureQueueError::Dmabuf(CaptureDmabufError::NoDevice)` from `submit_capture` is
    defensive: `copy` already checked the constraints in the same request, so it cannot
    happen today; if it ever does, the frame fails.
- **`flags`**: always 0. tema writes the first row at the top in both paths; the
  `zwp_linux_buffer_params_v1.y_invert` flag of the destination buffer is ignored (as decided in
  `CAPTURE_DMABUF_PLAN.md`).
- **`overlay_cursor`**: already maps to `CaptureCursor::Painted`; for a dma-buf job the core
  draws the cursor texture on the GPU. Nothing to add.
- **`copy_with_damage`**: unchanged rules. The job is held until the output renders (as for
  SHM); damage is computed by `take_capture_damage` inside `apply_dmabuf_output_copies`.
- **`ready` timing**: `flags`, `damage`, `ready` are sent when the job reaches `Written`, i.e.
  after the copy's fence signaled (`CaptureFenceWaiter`) or at once after a blocking render.
  This relies on `publish_screencopy` skipping `Rendering` jobs (`CAPTURE_DMABUF_PLAN.md`
  Phase 2 step 7).

---

## Phase 1 — Advertise `linux_dmabuf`

**Goal:** a v3 frame sends one `linux_dmabuf` when the output's device is the main device and
can draw a capture.

1. **`src/state.rs`**: right after the `capture_dmabuf_override` field added by
   `CAPTURE_DMABUF_PLAN.md` Phase 1 add
   ```rust
   /// Replaces the linux-dmabuf main device lookup in capture tests.
   #[cfg(test)]
   pub(crate) dmabuf_main_device_override: Option<libc::dev_t>,
   ```
   and in `State::new`, right after `capture_dmabuf_override: None,` (with its
   `#[cfg(test)]`):
   ```rust
   #[cfg(test)]
   dmabuf_main_device_override: None,
   ```

2. **`src/capture_dmabuf.rs`**: after `session_dmabuf_constraints` add
   ```rust
   /// linux-dmabuf's main device: the first device of the feedback table. wlr-screencopy
   /// clients allocate there because the protocol names no device.
   pub(crate) fn linux_dmabuf_main_device(state: &State) -> Option<libc::dev_t> {
       #[cfg(test)]
       if let Some(device) = state.dmabuf_main_device_override {
           return Some(device);
       }
       crate::dmabuf_feedback::collect_devices(state)
           .first()
           .map(|device| device.dev)
   }

   /// The one `linux_dmabuf` format wlr-screencopy offers for an output: XRGB8888 when the
   /// device renders it, else the first capture format. `None` keeps the frame SHM-only, also
   /// when the output's device is not the main device.
   pub(crate) fn screencopy_dmabuf_format(
       state: &State,
       output_id: crate::state::OutputId,
   ) -> Option<u32> {
       let constraints = dmabuf_constraints(state, CaptureTarget::Output(output_id))?;
       if Some(constraints.device) != linux_dmabuf_main_device(state) {
           return None;
       }
       let fourcc = constraints
           .formats
           .iter()
           .map(|format| format.fourcc)
           .find(|fourcc| *fourcc == DrmFourcc::Xrgb8888)
           .or_else(|| constraints.formats.first().map(|format| format.fourcc))?;
       Some(fourcc as u32)
   }
   ```
   No new import is needed (`State`, `CaptureTarget`, `DrmFourcc` are already imported).
   Tests, in the existing `mod tests` of that file (which has `use super::*;`). Each sets
   `state.dmabuf_main_device_override = Some(0xe280)` (the `test_constraints` device) unless said
   otherwise; the output id is `crate::state::OutputId::from(0usize)` (`From<usize>` exists
   under `cfg(test)`, the override ignores the id):
   - `screencopy_prefers_xrgb8888`: `state.capture_dmabuf_override =
     Some(test_constraints(&[(DrmFourcc::Argb8888, &[0]), (DrmFourcc::Xrgb8888, &[0])]))` →
     `Some(DrmFourcc::Xrgb8888 as u32)`.
   - `screencopy_falls_back_to_the_first_format`: override with only `ARGB8888` →
     `Some(DrmFourcc::Argb8888 as u32)`.
   - `screencopy_without_constraints_offers_no_dmabuf`: no constraints override → `None`.
   - `screencopy_on_another_gpu_offers_no_dmabuf`: constraints as in the first test,
     `dmabuf_main_device_override = Some(0x1234)` → `None`.

3. **`src/wayland_objects/zwlr_screencopy_frame_v1.rs`**:
   - Replace the module doc's first line with this exact line:
     ```rust
     //! One `zwlr_screencopy_frame_v1`. Copy (SHM or dma-buf) is accepted once and queued on the shared capture backend.
     ```
   - Replace `advertise` and its doc comment (~:65) with:
     ```rust
     /// wlroots sends one preferred SHM format. The 8-bit formats this compositor writes are
     /// advertised, ARGB8888 first. At version 3 one `linux_dmabuf` follows when the output's
     /// device can draw the copy (`capture_dmabuf::screencopy_dmabuf_format`), then
     /// `buffer_done`. A 10-bit scanout is converted to the SHM pixels.
     pub(crate) fn advertise(
         &mut self,
         width: i32,
         height: i32,
         dmabuf_format: Option<u32>,
         dispatcher: &mut ClientDispatcher,
     ) {
         let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
             self.fail(dispatcher);
             return;
         };
         let stride = width.saturating_mul(4);
         for format in crate::drm::shm_capture_formats().filter_map(|format| format.wayland_shm_id) {
             self.send_event(
                 zwlr_screencopy_frame_v1::Event::Buffer { format, width, height, stride },
                 dispatcher,
             );
         }
         let dmabuf_format = dmabuf_format
             .filter(|_| self.version >= zwlr_screencopy_frame_v1::LINUX_DMABUF_SINCE);
         if let Some(format) = dmabuf_format {
             self.send_event(
                 zwlr_screencopy_frame_v1::Event::LinuxDmabuf { format, width, height },
                 dispatcher,
             );
         }
         if self.version >= zwlr_screencopy_frame_v1::BUFFER_DONE_SINCE {
             self.send_event(zwlr_screencopy_frame_v1::Event::BufferDone, dispatcher);
         }
     }
     ```

4. **`src/wayland_objects/zwlr_screencopy_manager_v1.rs`**:
   - Replace the second module-doc line, which reads
     ```rust
     //! A new frame advertises SHM buffers immediately. `ready` follows the shared capture queue.
     ```
     with this exact line:
     ```rust
     //! A new frame advertises SHM and, at version 3, one dma-buf format immediately. `ready` follows the shared capture queue.
     ```
   - In `start_frame` (~:120), right before `let Some(frame) = resolved.try_ref_mut(state) else {`
     add
     ```rust
     let dmabuf_format = crate::capture_dmabuf::screencopy_dmabuf_format(state, output_id);
     ```
     and change `frame.advertise(rect.width, rect.height, dispatcher);` to
     `frame.advertise(rect.width, rect.height, dmabuf_format, dispatcher);`.
   - This is the only caller of `advertise` (`grep -rn "\.advertise(" src` must print exactly
     this line; if it prints more, stop and report).

5. **Tests** in `src/capture.rs` `mod tests`. Add a helper next to `xrgb_constraints`:
   ```rust
   fn screencopy_device(
       state: &mut State,
       constraints: crate::capture_dmabuf::CaptureDmabufConstraints,
   ) {
       state.dmabuf_main_device_override = Some(constraints.device);
       state.capture_dmabuf_override = Some(constraints);
   }
   ```
   Setup as `screencopy_advertises_shm_and_completes_in_protocol_order`: `insert_output`
   (640x480), manager 8, frame 9 via `capture_output_region` 0,0,2,2.
   - `screencopy_v3_offers_one_linux_dmabuf_before_buffer_done`:
     `screencopy_device(&mut state, xrgb_constraints(&[0]))` before the request;
     `test_sent_opcodes(&dispatcher, 9) == vec![0, 0, 5, 6]`;
     `test_sent_arg(&dispatcher, 9, 5, drm::buffer::DrmFourcc::Xrgb8888 as u32)`.
   - `screencopy_v2_never_offers_linux_dmabuf`: same with the manager created at version 2
     (`ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 2)`) →
     `test_sent_opcodes(&dispatcher, 9) == vec![0, 0]`.
   - `screencopy_for_an_output_on_another_gpu_stays_shm`: `state.capture_dmabuf_override =
     Some(xrgb_constraints(&[0]))`, `state.dmabuf_main_device_override = Some(0x1234)` →
     `test_sent_opcodes(&dispatcher, 9) == vec![0, 0, 6]`.
   - The existing `screencopy_advertises_shm_and_completes_in_protocol_order` (no override) still
     asserts `!test_sent(&dispatcher, 9, 5)`.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage `src/state.rs`, `src/capture_dmabuf.rs`, `src/capture.rs`,
`src/wayland_objects/zwlr_screencopy_frame_v1.rs`,
`src/wayland_objects/zwlr_screencopy_manager_v1.rs`; message exactly):
```
Offer a dma-buf format in wlr-screencopy

A version 3 frame sends one linux_dmabuf event after the SHM buffer
events and before buffer_done: XRGB8888 when the output's device can
render it into a client buffer, else the first capture format. Without
a capable device, or when the output's GPU is not the linux-dmabuf main
device clients allocate on, the frame stays SHM-only.
```

---

## Phase 2 — Accept dma-bufs in `copy` and `copy_with_damage`

**Goal:** a dma-buf of the frame size and a capture format is queued on the shared core and
completes with `flags`, `damage`, `ready` after the GPU copy.

1. **`src/wayland_objects/zwlr_screencopy_frame_v1.rs` `copy`** (~:139):
   - Replace the block
     ```rust
     let stride_matches = {
         match buffer_ref
             .content()
             .begin_capture_write(rect.width, rect.height)
         {
             Ok(write) => write.stride_bytes() == rect.width as usize * 4,
             Err(_) => false,
         }
     };
     if !stride_matches {
     ```
     with
     ```rust
     let content = buffer_ref.content().clone();
     if content.dmabuf().is_some() && content.import_rejected() {
         self.used = true;
         self.fail(dispatcher);
         return;
     }
     let buffer_matches = if content.dmabuf().is_some() {
         crate::capture_dmabuf::screencopy_dmabuf_format(state, self.output_id).is_some()
             && crate::capture_dmabuf::dmabuf_constraints(
                 state,
                 capture::CaptureTarget::Output(self.output_id),
             )
             .is_some_and(|constraints| {
                 crate::capture_dmabuf::validate_capture_dmabuf(
                     &content,
                     rect.width,
                     rect.height,
                     &constraints,
                     false,
                 )
                 .is_ok()
             })
     } else {
         match content.begin_capture_write(rect.width, rect.height) {
             Ok(write) => write.stride_bytes() == rect.width as usize * 4,
             Err(_) => false,
         }
     };
     if !buffer_matches {
     ```
     (the body of that `if`, the `invalid_buffer` protocol error, stays as it is).
   - In the `match capture::submit_output_capture(…)`, replace the arm added by
     `CAPTURE_DMABUF_PLAN.md` Phase 2,
     `Err(CaptureQueueError::Buffer(_) | CaptureQueueError::BufferGone | CaptureQueueError::Dmabuf(_))`,
     by two arms, in this order:
     ```rust
     // Defensive: `copy` checked the constraints above, in this same request.
     Err(CaptureQueueError::Dmabuf(crate::capture_dmabuf::CaptureDmabufError::NoDevice)) => {
         self.used = true;
         self.fail(dispatcher);
     }
     Err(
         CaptureQueueError::Buffer(_)
         | CaptureQueueError::BufferGone
         | CaptureQueueError::Dmabuf(_),
     ) => {
     ```
     where the second arm keeps the existing `invalid_buffer` body.

2. **Tests** in `src/capture.rs` `mod tests`. Add a helper next to `test_sent_opcodes` usage
   (inside `mod tests`) that returns the argument words of each matching event (the existing
   helpers assume one message per `Sendmsg`; so does this one):
   ```rust
   fn sent_args(dispatcher: &Dispatcher, object: u32, opcode: u32) -> Vec<Vec<u32>> {
       use crate::io_uring::model::IoUringAction;
       let mut found = Vec::new();
       dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
           let IoUringAction::Sendmsg { buffer, .. } = action else {
               return;
           };
           if buffer.len() < 8 {
               return;
           }
           let header = u32::from_ne_bytes(buffer[4..8].try_into().unwrap());
           if u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) != object
               || header & 0xffff != opcode
           {
               return;
           }
           let end = ((header >> 16) as usize).min(buffer.len());
           found.push(
               buffer[8..end]
                   .chunks_exact(4)
                   .map(|word| u32::from_ne_bytes(word.try_into().unwrap()))
                   .collect(),
           );
       });
       found
   }
   ```
   Common setup unless said otherwise: `client_state()`, `insert_output` (640x480),
   `screencopy_device(&mut state, xrgb_constraints(&[0]))`, manager 8 at version 3, frame 9
   via **`capture_output`**: `let mut event = test_request(8, 0, 3); event.id(ZwlrScreencopyFrameV1Id::from(9)); event.int(overlay_cursor); event.id(WlOutputId::from(OUTPUT_OBJECT));`
   (wire order: frame id, `overlay_cursor` int, output id), so the frame is the whole 640x480
   output.
   - `screencopy_copies_into_a_dmabuf_with_the_cursor_overlay`: `overlay_cursor = 1`;
     `insert_dmabuf_buffer(.., 40, 640, 480, crate::drm::XRGB8888, crate::drm::Modifier::LINEAR)`;
     `copy` (`with_id(test_request(9, 0, 1), WlBufferId::from(40))`) → `!test_closed`.
     `output_copy_specs(..)` is empty; `let jobs = output_dmabuf_jobs(&state.capture,
     &state.objects, output_id);` has one job with `cursor == CaptureCursor::Painted` and
     `rect == CapturePixelRect { x: 0, y: 0, width: 640, height: 480 }`.
     `apply_dmabuf_output_copies(&mut state.capture, output_id, 640, 480,
     crate::state::FractionalScale::ONE, 0, &[], vec![DmabufCopyResult { job_id: jobs[0].job_id,
     result: Ok(None) }], CaptureTimestamp { sec: 5, nsec: 7 })`; `publish_screencopy`;
     `test_deliver` → `test_sent_arg(&dispatcher, 9, 1, 0)` (flags 0), `test_sent(&dispatcher,
     9, 2)` (ready), `!test_sent(&dispatcher, 9, 4)` (plain `copy`: no damage).
   - `screencopy_dmabuf_ready_waits_for_the_copy_fence`: as above with `overlay_cursor = 0` and
     `result: Ok(Some(read))` (from `pipe_pair`, keep `write`); after `publish_screencopy` +
     `test_deliver`: `!test_sent(&dispatcher, 9, 2)` (this relies on `publish_screencopy`
     skipping `Rendering` jobs); then
     `finish_dmabuf_capture(&mut state, &mut dispatcher, jobs[0].job_id, true)` + `test_deliver`
     → `test_sent(&dispatcher, 9, 2)`.
   - `screencopy_copy_with_damage_on_a_dmabuf_reports_full_damage_first`: `copy_with_damage`
     (`with_id(test_request(9, 2, 1), WlBufferId::from(40))`); apply with
     `&[CapturePixelRect { x: 0, y: 0, width: 640, height: 480 }]` and `Ok(None)`; publish,
     deliver → `sent_args(&dispatcher, 9, 4) == vec![vec![0, 0, 640, 480]]` and
     `test_sent(&dispatcher, 9, 2)`.
   - `screencopy_accepts_any_capture_format_and_modifier`:
     `screencopy_device(&mut state, crate::capture_dmabuf::test_constraints(&[(drm::buffer::DrmFourcc::Argb8888, &[0]), (drm::buffer::DrmFourcc::Xrgb8888, &[0])]))`;
     an `crate::drm::ARGB8888` dma-buf with modifier
     `crate::drm::Modifier(0x0100_0000_0000_0001)` → `copy` is accepted (`!test_closed`, one
     `output_dmabuf_jobs` entry). Apply `Err(crate::render::RendererError::ImportFailed)`;
     publish; deliver → `test_sent(&dispatcher, 9, 3)` (failed) and still `!test_closed`.
   - `screencopy_accepts_a_dmabuf_without_a_modifier`: an `XRGB8888` 640x480 dma-buf with
     `crate::drm::Modifier::INVALID` → `copy` accepted (`!test_closed`, one job). (Whether the
     GPU can use it is the renderer's business: GLES can, Vulkan reports `failed`.)
   - `screencopy_fails_a_rejected_dmabuf_without_disconnecting`: build the buffer inline like
     `insert_dmabuf_buffer` (id 40, 640x480, `XRGB8888`, LINEAR) but with
     `import_rejected: true` in `NewDmabufWlBufferParams`; `copy` → `test_sent(&dispatcher, 9,
     3)`, `!test_closed`, and `output_dmabuf_jobs(..)` is empty.
   - `screencopy_rejects_a_dmabuf_of_the_wrong_size_or_format`: three fresh setups, each ends
     with `test_closed(&dispatcher, &client)`: (a) dma-buf 320x240 `XRGB8888`; (b) dma-buf
     640x480 `crate::drm::ARGB2101010` (not in the constraints); (c) no `screencopy_device` call
     at all — the test state has no DRM device, so no constraints and no `linux_dmabuf` — and a
     640x480 `XRGB8888` dma-buf.
   - `screencopy_rejects_a_dmabuf_for_an_output_on_another_gpu`: `state.capture_dmabuf_override
     = Some(xrgb_constraints(&[0]))`, `state.dmabuf_main_device_override = Some(0x1234)`; a
     640x480 `XRGB8888` dma-buf → `test_closed` (no `linux_dmabuf` was advertised).
   - `a_region_screencopy_into_a_dmabuf_uses_the_region_size`: frame via `capture_output_region`
     0,0,2,2 (as the SHM test), dma-buf 2x2 `XRGB8888` → accepted; the job's
     `rect == CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }`.

**Done when:** `cargo fmt`, then `cargo build` with no new warnings and `cargo test` pass.
Manual, on hardware with `renderer = "opengl"` and again with `renderer = "vulkan"`:
`wf-recorder` with a GPU encoder (e.g. `wf-recorder -c h264_vaapi -d /dev/dri/renderD128 -f
out.mp4`, which uses dma-buf) records a clip with the moving cursor; `wf-recorder -g "$(slurp)"`
records a region; `wl-screenrec` works; `grim` (SHM) still works. If on Vulkan a client gets
`failed` on every frame and the log shows an import failure for modifier
`0xffffffffffffff` (`DRM_FORMAT_MOD_INVALID`), **report it; do not fix it** (open question 3).

**Commit** (stage `src/wayland_objects/zwlr_screencopy_frame_v1.rs`, `src/capture.rs`; message
exactly):
```
Accept dma-buf buffers in wlr-screencopy copies

copy and copy_with_damage take a dma-buf of the frame size in any
capture format of the output's device; the shared GPU path draws the
frame and, with overlay_cursor, the cursor into it and sends ready once
the copy's fence signaled. A wrong size or format is invalid_buffer as
for SHM; a buffer the GPU cannot use, or one linux-dmabuf rejected,
fails the frame.
```

---

## Phase 3 — Documentation

1. **`ARCHITECTURE.md`**, section `## 5.8 DMA-BUF capture` (added by
   `CAPTURE_DMABUF_PLAN.md` Phase 7): append this paragraph at the end of the section, i.e. right
   before the line `## 6. Linux Graphics Stack: The Lower Half`:
   ```markdown
   wlr-screencopy v3 sends one `linux_dmabuf` per frame, after the SHM `buffer` events and before `buffer_done`: XRGB8888 when the output's device renders it, else the first capture format, at the frame's buffer size. It is only sent when the output's device is the linux-dmabuf main device, because the protocol names no device. There is no modifier list, so `copy` checks size and format only; a wrong size, or a format outside the output's capture formats, is `invalid_buffer` as for SHM, while a modifier the GPU cannot use (or a buffer linux-dmabuf rejected) fails the frame. `flags` stays 0 (rows are written top first) and `overlay_cursor` draws the cursor on the GPU.
   ```
2. Check that no comment in `src/` still says DMA-BUF capture is deferred:
   `grep -rn "DMA-BUF stays deferred\|DMA-BUF is deferred" src` prints nothing. If it prints a
   line, stop and report.

**Done when:** `cargo fmt`, then `cargo build` and `cargo test` pass; the diff touches only
`ARCHITECTURE.md`.

**Commit** (stage `ARCHITECTURE.md`; message exactly):
```
Document dma-buf screencopy

ARCHITECTURE.md 5.8 describes the linux_dmabuf event, the size and
format checks and the cursor and flags behavior of wlr-screencopy.
```

---

## Open questions (DEFAULTs taken, the user may override)

1. `linux_dmabuf` format for a 10-bit output: XRGB8888 (8-bit) even when the output renders
   10-bit. DEFAULT: XRGB8888 (client compatibility, as jay). wlroots sends the output's render
   format instead.
2. Multi-GPU: an output on a GPU other than the linux-dmabuf main device stays SHM-only in
   screencopy. DEFAULT: accept; a cross-device copy is out of scope.
3. A client allocating without a modifier (`DRM_FORMAT_MOD_INVALID`) gets `failed` on Vulkan
   (Vulkan cannot import implicit-modifier buffers), while GLES works. DEFAULT: accept; a fix
   would need an implicit-modifier import path in the Vulkan renderer or a GLES-side copy.
4. A dma-buf in a capture format other than the advertised one is accepted (ARGB8888 when
   XRGB8888 was advertised). DEFAULT: accept (stricter wlroots/jay-style rejection would
   disconnect clients that work).
