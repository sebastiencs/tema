---
name: Vulkan foreign ownership
overview: "Enable VK_EXT_queue_family_foreign and hand every imported dma-buf (KMS scanout and cursor targets, client textures) to and from the foreign queue the way Jay and wlroots do. The plan also fixes the other gaps found in the comparison: no implicit-sync bridging, an unsafe texture lifetime, the wait-stage mask, XRGB alpha, and the IN_FENCE_FD fallback in drm.rs."
todos:
  - id: p1-extension
    content: "Phase 1: Require VK_EXT_queue_family_foreign, add image_ownership_barrier and tested foreign_acquire/foreign_release helpers"
    status: completed
  - id: p2-output-targets
    content: "Phase 2: Foreign acquire/release for OutputTarget in paint, readback, copy_from; GENERAL layout tracking; preserve-across-frames test; user AMD check"
    status: completed
  - id: p3-client-textures
    content: "Phase 3: Per-frame foreign acquire/release for client dma-buf textures, drop import-time UNDEFINED transition, keep textures alive in PendingFrame"
    status: completed
  - id: p4-implicit-sync
    content: "Phase 4: DMA_BUF EXPORT/IMPORT_SYNC_FILE bridging for sampled dma-bufs with poll fallback"
    status: completed
  - id: p5-sync-hygiene
    content: "Phase 5: ALL_COMMANDS wait stage; CPU-wait fallback when wait_acquire export/import fails"
    status: completed
  - id: p6-xrgb-alpha
    content: "Phase 6: A=ONE swizzle for sampled XRGB8888 views plus test"
    status: completed
  - id: p7-in-fence-fallback
    content: "Phase 7: drm.rs CPU-wait render fence on no-IN_FENCE_FD retry and switch output to blocking sync mode"
    status: completed
  - id: p8-verify
    content: "Phase 8: Automated checks and AMD manual validation (Vulkan with validation layers, then OpenGL regression)"
    status: pending
isProject: false
---

# Vulkan foreign queue ownership and related fixes

## Why

In the Vulkan run, the hardware cursor kept moving and input reached the compositor, but the screen most likely stopped updating. Tema imports KMS scanout buffers (the primary plane uses an AMD DCC modifier) and client dma-bufs as `VkImage`s, but it never transfers them to or from `VK_QUEUE_FAMILY_FOREIGN_EXT`. Every barrier uses `QUEUE_FAMILY_IGNORED` ([src/render/vulkan/command.rs](src/render/vulkan/command.rs) lines 41-42). After the first frame, the output image stays in `COLOR_ATTACHMENT_OPTIMAL` with no release barrier ([src/render/vulkan/draw.rs](src/render/vulkan/draw.rs) lines 147-232). On RADV, that release is where DCC and compression become readable by the display engine. Jay (`src/gfx_apis/vulkan/renderer.rs` 1339-1361, 1855-1905) and wlroots (`render/vulkan/pass.c` 362-531) both require the extension and do an acquire and a release around every use.

The comparison also found these gaps:

- Client dma-bufs get a single `UNDEFINED -> SHADER_READ_ONLY_OPTIMAL` transition when they are imported ([src/render/vulkan/texture.rs](src/render/vulkan/texture.rs) `transition_sampled`, line 564). Because the old layout is `UNDEFINED`, the driver may discard the contents. The image is then cached per `DmaBufId` and never acquired again, even when the client writes to it later.
- There is no implicit-sync bridge (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE` / `IMPORT_SYNC_FILE`). OpenGL gets implicit sync from Mesa; Vulkan does not.
- `PendingFrame` does not keep the sampled textures alive ([src/render/vulkan/draw.rs](src/render/vulkan/draw.rs) line 238), and `VulkanTexture::drop` frees the image right away.
- Acquire semaphores are waited with `TOP_OF_PIPE` ([src/render/vulkan/device.rs](src/render/vulkan/device.rs) line 378). With synchronization1, `TOP_OF_PIPE` in the destination scope covers no stage, so the wait does not formally block anything. wlroots waits with `ALL_COMMANDS`.
- XRGB8888 is sampled as `B8G8R8A8_UNORM` with an identity swizzle, so the padding byte is read as alpha. Jay forces `A = ONE` on the texture view.
- When KMS rejects `IN_FENCE_FD`, [src/drm.rs](src/drm.rs) (around lines 2269-2361) retries the commit without the fence. It does not wait for the render on the CPU first, and later frames stay in `ExplicitInFence` mode.

## Target per-frame flow

```mermaid
sequenceDiagram
    participant Foreign as ForeignQueue
    participant Gfx as GraphicsQueue
    participant Kms as KMS
    Note over Gfx: wait client sync files at ALL_COMMANDS
    Foreign->>Gfx: acquire output target, UNDEFINED first use else GENERAL, to COLOR_ATTACHMENT_OPTIMAL
    Foreign->>Gfx: acquire each sampled dma-buf, GENERAL to SHADER_READ_ONLY_OPTIMAL
    Note over Gfx: render pass, blur, draws
    Gfx->>Foreign: release sampled dma-bufs, SHADER_READ_ONLY_OPTIMAL to GENERAL
    Gfx->>Foreign: release output target, COLOR_ATTACHMENT_OPTIMAL to GENERAL
    Gfx->>Kms: sync file as IN_FENCE_FD
    Note over Gfx: IMPORT_SYNC_FILE READ on sampled dma-bufs
```

## Constraints for the implementer

- Leave primary modifier negotiation, `TEMA_GPU_DIAGNOSTICS`, and the cursor BO allocation as they are. Do not add a global forced-linear workaround, and do not change which modifiers [src/render/vulkan/format.rs](src/render/vulkan/format.rs) advertises.
- Keep synchronization1 (`vkCmdPipelineBarrier`, `vkQueueSubmit`). Moving to sync2 is not part of this work.
- Do not touch the GLES backend, except in Phase 7, which only changes `drm.rs`.
- Leave the pre-existing warnings in place. Do not commit unless the user asks.
- For every new piece of code, compare against Jay and wlroots (workspace rule) and cite the reference lines in the PR description.
- After each phase, run `cargo fmt --check`, `cargo check --offline --bin tema`, and `cargo test --offline --bin tema vulkan` (cargo needs full permissions).

## Phase 1: Require the extension and add an ownership barrier helper

There is no behavior change in this phase.

- In [src/render/vulkan/device.rs](src/render/vulkan/device.rs), add `vk::EXT_QUEUE_FAMILY_FOREIGN_NAME` to `REQUIRED_EXTENSIONS` (line 700). `create_device` already enables everything in that list. If the extension is missing, `VulkanDevice::open` fails with "vulkan device is missing ...", and tema falls back to whatever path already handles a Vulkan init failure.
- In [src/render/vulkan/command.rs](src/render/vulkan/command.rs), add `image_ownership_barrier(..., src_family: u32, dst_family: u32)`. It takes the same parameters as `image_barrier`, and `image_barrier` becomes a wrapper that passes `QUEUE_FAMILY_IGNORED` twice.
- Add two pure helpers that return a small `BarrierSpec` struct (old/new layout, families, stages, access masks), so the barriers can be unit-tested without a GPU:
  - `foreign_acquire(first_use: bool, new_layout, dst_stage, dst_access, graphics_family)`: the old layout is `UNDEFINED` when `first_use` is true, otherwise `GENERAL`. The source family is `QUEUE_FAMILY_FOREIGN_EXT`, the source stage is `TOP_OF_PIPE`, and the source access is empty.
  - `foreign_release(old_layout, src_stage, src_access, graphics_family)`: the new layout is `GENERAL`, the destination family is `QUEUE_FAMILY_FOREIGN_EXT`, the destination stage is `BOTTOM_OF_PIPE`, and the destination access is empty.
- Add unit tests for both helpers.

## Phase 2: Hand KMS output and cursor targets to and from the foreign queue

This phase fixes the reported problem. Ask the user to run it on AMD before moving on.

- In [src/render/vulkan/resources.rs](src/render/vulkan/resources.rs), add `fn external(&self) -> bool` to `PaintedTarget` (line 274). `OutputTarget` returns `true` and `OffscreenImage` returns `false`. Document the meaning of the layout cell for external targets: `UNDEFINED` means never rendered, and `GENERAL` means released to the foreign queue.
- In `draw::paint` ([src/render/vulkan/draw.rs](src/render/vulkan/draw.rs) lines 147-232), for external targets:
  - Replace the pre-pass barrier with `foreign_acquire(layout == UNDEFINED, COLOR_ATTACHMENT_OPTIMAL, COLOR_ATTACHMENT_OUTPUT, COLOR_ATTACHMENT_READ | WRITE)`.
  - After the last `cmd_end_render_pass`, record `foreign_release(COLOR_ATTACHMENT_OPTIMAL, COLOR_ATTACHMENT_OUTPUT, COLOR_ATTACHMENT_WRITE)`.
  - Set the layout cell to `GENERAL` instead of `COLOR_ATTACHMENT_OPTIMAL`.
  - Leave offscreen targets on the current path.
  - Blur (`job.record`, effects.rs) runs between the acquire and the release, so it needs no change.
- Readback for external targets ([src/render/vulkan/readback.rs](src/render/vulkan/readback.rs) lines 55-105):
  - Acquire from the foreign queue into `TRANSFER_SRC_OPTIMAL`, with destination `TRANSFER` / `TRANSFER_READ`.
  - Copy, then release `TRANSFER_SRC_OPTIMAL -> GENERAL` to the foreign queue, and set the cell to `GENERAL`.
  - Fix the source stage for a target that is still `UNDEFINED` (use `TOP_OF_PIPE` with no access, as `copy_from` does).
  - Fix the wrong comment at lines 5-6: output targets are imported with `TRANSFER_SRC`.
- Apply the same external handling to `VulkanTexture::copy_from` ([src/render/vulkan/texture.rs](src/render/vulkan/texture.rs) line 420) on its source side.
- Tests in [src/render/vulkan/compare.rs](src/render/vulkan/compare.rs):
  - The existing tests must still pass, including `vulkan_cursor_target_keeps_top_left_and_clears_the_rest`.
  - Add `vulkan_output_target_preserves_contents_across_frames`: render the whole imported GBM target red, then render a second frame with `preserve_contents: true` and green damage covering a small rectangle. Read back and check that the pixels outside the damage are still red. This exercises the `GENERAL` round trip.

## Phase 3: Acquire and release client dma-bufs on every frame, and keep them alive

- In `VulkanTexture` ([src/render/vulkan/texture.rs](src/render/vulkan/texture.rs)), add `fn foreign(&self) -> bool`. It is true when the memory is `TextureMemory::Imported`.
  - Remove the call to `transition_sampled` from `import_dmabuf` (line 195).
  - SHM and RGBA uploads keep their own transitions.
- In `draw::paint`, collect the distinct foreign textures from the recipe's `FrameElement::Texture` entries, keyed by `vk::Image`. The texture is obtained through `prepare_texture` / `sampled_texture` (line 255).
  - Before the first render pass, record `foreign_acquire(false, SHADER_READ_ONLY_OPTIMAL, FRAGMENT_SHADER, SHADER_READ)` for each one.
  - After the last render pass, record `foreign_release(SHADER_READ_ONLY_OPTIMAL, FRAGMENT_SHADER, SHADER_READ)` for each one.
  - Jay and wlroots always acquire these from `GENERAL`, never from `UNDEFINED`.
- Keep the sampled `Rc<dyn Texture>` (from `TextureElement::texture`, [src/render/recipe.rs](src/render/recipe.rs) line 25) in the `PendingFrame` resources. Store a tuple `(ops, textures)` in `detached.into_frame(..., Box::new(...))`. In blocking mode, the submit has already finished, so nothing needs to be kept.
- Test in `compare.rs`: import a GBM BO as a client texture and sample it in two consecutive frames. Write new contents into the BO between the frames, either through the GL renderer or by rendering into it as an output target. The second frame must show the new contents.

## Phase 4: Bridge implicit sync for client dma-bufs

- In [src/dmabuf.rs](src/dmabuf.rs), add `export_sync_file(fd, flags) -> io::Result<OwnedFd>` and `import_sync_file(fd, flags, sync_file) -> io::Result<()>`.
  - Use `nix::ioctl_readwrite!` for `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (`'b'`, 2, `struct { flags: u32, fd: i32 }`) and `nix::ioctl_write_ptr!` for `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` (`'b'`, 3). Follow the pattern in [src/render/vulkan/mod.rs](src/render/vulkan/mod.rs) line 454.
  - Add the constants `DMA_BUF_SYNC_READ = 1` and `DMA_BUF_SYNC_WRITE = 2`.
  - The reference implementation is wlroots `render/dmabuf_linux.c` 53-74.
- When a client texture is imported, have `VulkanTexture` keep a dup of each distinct plane fd. Reuse the inode comparison from `planes_are_disjoint` ([src/render/vulkan/resources.rs](src/render/vulkan/resources.rs) line 452).
- In `draw::paint`, for each foreign texture: `export_sync_file(plane, READ)`, then import the result with `sync::import_sync_file` into a temporary semaphore and add it to the submit waits. This matches Jay's `renderer.rs` lines 1959-1968 and wlroots' `renderer.c` lines 971-1016.
  - Explicit-sync clients pay one extra ioctl, which returns an already-signaled fence. That is acceptable and simpler than threading the acquire kind through `TextureElement`.
- After an explicit submit (`RenderedSubmit::Explicit`), dup the exported render sync file and `import_sync_file(plane, READ, fd)` on each foreign texture plane, so the client's next write waits for our read (wlroots `renderer.c` lines 1075-1084). Blocking submits skip this step.
- If an ioctl returns `ENOTTY` or `EINVAL` (kernel older than 5.20), log one warning, disable the feature on the device with a `Cell<bool>`, and wait with `poll` on the plane fds (1000 ms max), as wlroots does in `renderer.c` lines 971-1011.
- Test: on a fresh GBM BO, the export returns a sync file that is already ready. After an explicit render that samples the BO, exporting `WRITE` returns a fence that becomes ready once the render fence signals.

## Phase 5: Synchronization fixes

- In `queue_submit` ([src/render/vulkan/device.rs](src/render/vulkan/device.rs) line 378), change the wait stages from `TOP_OF_PIPE` to `ALL_COMMANDS`, as wlroots does in `pass.c` lines 171-175.
- In `VulkanRenderer::wait_acquire` ([src/render/vulkan/mod.rs](src/render/vulkan/mod.rs) lines 248-267), stop turning failures into silent success:
  - If the semaphore import fails, CPU-wait the fd with `crate::sync::wait_sync_file_cpu`.
  - If the export fails for a `TimelinePoint`, CPU-wait the point with `syncobj_timeline_wait` and a bounded timeout.
  - Log in both cases.

## Phase 6: Force opaque alpha for XRGB8888 sampled views

- Give `create_view` ([src/render/vulkan/resources.rs](src/render/vulkan/resources.rs) line 518) a component-mapping parameter.
- Sampled XRGB8888 textures, both dma-buf and SHM, use `a: ComponentSwizzle::ONE`. Output targets and RGBA uploads keep the identity mapping. This matches Jay's `image.rs` lines 270-294.
- Test in `compare.rs`: an XRGB8888 SHM texture with alpha byte 0, drawn with blending, must come out opaque.

## Phase 7: Fall back safely when KMS rejects IN_FENCE_FD (drm.rs)

- In the commit loop of `submit_render_buffer` ([src/drm.rs](src/drm.rs) lines 2269-2361): before the first attempt that has `use_in_fence == false` while `render_completion.in_fence_fd` is `Some`, CPU-wait that fence once with `renderer.wait_fence` on a dup.
- When the fallback attempt succeeds, also set `output.render_sync_mode = RenderSyncMode::BlockingFinishFallback`, next to `allow_in_fence_fd = false` (line 2361).
  - Check that `append_cursor_plane_changes` does not keep setting a cursor `IN_FENCE_FD` on the attempt without a fence. If it does, wait the cursor fence with `wait_cursor_render` as well.
  - `cursor_plane_sync_mode` (line 2211) already reads `allow_in_fence_fd`.
- Add a unit test around `optional_plane_attempts` or the new decision helper.

## Phase 8: Verification on AMD

- Automated: run `cargo fmt --check`, `cargo check --offline --bin tema`, then the vulkan, compare, cursor, and gles test filters.
- Manual, with `renderer = "vulkan"` and a validation run using `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation` (no code change needed). Check:
  - typing in Alacritty updates the screen
  - a GL client and a Vulkan client (for example `vkcube`) both animate without tearing or stale frames
  - the hardware cursor shape changes
  - there are no validation errors about queue family ownership or layouts
  - there are no amdgpu reset messages in the kernel log
- Then repeat the same session with `renderer = "opengl"` to check for regressions.

## Not in this plan

- dmabuf feedback v4 and `wl_drm`. Clients fall back to `wl_shm` in both renderers.
- Moving to synchronization2, timeline semaphores, or dynamic rendering.
- Requiring `COLOR_ATTACHMENT_BLEND` in the render modifier filter. This would change the advertised modifiers and so touches modifier negotiation.
- Jay's optimal bridge image for linear targets that can't be rendered to. RADV renders to linear cursor targets directly.
- XRGB alpha in the GLES SHM upload path.