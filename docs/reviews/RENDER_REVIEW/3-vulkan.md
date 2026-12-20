## Structure

`VulkanRenderer` (`src/render/vulkan/mod.rs`) owns an `Rc<VulkanDevice>` (one logical device, one graphics queue, one command pool with a free list, gpu-alloc behind an `UnsafeCell`), a `DrawState` (pipelines per attachment format, one immutable LINEAR sampler, one descriptor pool, an optional FP16 "blend image"), a weak dma-buf texture cache, stashed acquire semaphores and a list of `PendingFrame`s. `draw::paint` builds a list of `FrameOp`s on the CPU (one uniform buffer and one descriptor set per quad; a `BlurJob` with three images per blur), then records one command buffer: foreign acquire of the target and all dma-buf textures, optional FP16 linear blend pass, output pass (LOAD plus `vkCmdClearAttachments`), foreign release. Blocking mode waits on a fence. Explicit mode exports a SYNC_FD semaphore and parks the ops, textures, descriptor pool and semaphores in a `PendingFrame` until the fence signals. SHM, readback and capture each use their own blocking submit.

Nothing was built or run; every finding is from reading the code.

## Findings

### 1. Linear-blend pass resources are destroyed while the explicit frame is in flight
- **Severity / confidence:** major / high.
- **Where:** `src/render/vulkan/draw.rs:477-486`, `561-563`, `663-671`.
- **Code:** `Box::new((ops, kept_textures))` — `blend_pass` is only borrowed by the record closure and is not moved into the `PendingFrame`.
- **Scenario:** `frame.linear_blend = Some(PQ…)` with `RenderSyncMode::ExplicitInFence`. `paint` returns and drops `blend_pass.ops`. `AllocatedBuffer::drop` (`allocator.rs:124-128`) calls `destroy_buffer` and frees the memory at once; `BlurImage::drop` (`effects.rs:156-171`) destroys the images and framebuffers. The submitted command buffer still references all of them (VUID-vkDestroyBuffer-buffer-00922, VUID-vkDestroyImage-image-01000).
- **Fix:** move the `BlendPass` (its `ops`) into the parked resources alongside `ops`.

### 2. The FP16 blend image is replaced without waiting for in-flight users
- **Severity / confidence:** major / medium.
- **Where:** `pipeline.rs:192-208`; `resources.rs:375-385`.
- **Code:** `if stale { self.blend_image = Some(resources::BlendImage::new(...)) }`; `BlendImage::drop` has no wait (unlike `OutputTarget` and `OffscreenImage`).
- **Scenario:** two outputs of different sizes both using `linear_blend` in explicit mode. Each frame reallocates the image and destroys the previous one, framebuffer, view and memory included, while the other output's pending command buffer may still use it. It is also a full FP16 reallocation per frame.
- **Assumed, not verified:** that the caller can set `linear_blend` on two differently sized outputs of one device.
- **Fix:** key blend images by size (or per target) and retire old ones through the pending-frame list.

### 3. Blur assumes a B8G8R8A8 source and target
- **Severity / confidence:** major / high on the code, medium on reachability.
- **Where:** `effects.rs:67`, `324-344`, `383-387`; `draw.rs:398-401`; `resources.rs:306`; `pipeline.rs:343-345`.
- **Code:** `let format = vk::Format::B8G8R8A8_UNORM;` then `cmd_copy_image(target → self.input)`.
- **Scenario (a), blur inside the linear blend pass:** `retarget_elements` keeps effect elements, and effects are never opaque, so they land in the blend region. `job.record(..., pass.image, ...)` then copies from the R16G16B16A16_SFLOAT blend image, which was created with only `COLOR_ATTACHMENT | SAMPLED` (VUID-vkCmdCopyImage-srcImage-00126), into a BGRA8 image that is not size-compatible (VUID-vkCmdCopyImage-srcImage-01548).
- **Scenario (b), 10-bit output (`Xrgb2101010` / `Xbgr2101010` are in `OUTPUT_FORMATS`):** the copy is a raw bit reinterpretation of A2R10G10B10 into BGRA8, so the blurred backdrop has wrong colours.
- **Scenario (c):** `draw.blur_pipeline()` resolves through `active_effects()`, i.e. the pipeline built against the output format's render pass, but it is used inside `BlurImage`'s own B8G8R8A8 render pass. That is incompatible whenever the output is not BGRA8 (VUID-vkCmdDraw-renderPass-02684).
- **Fix:** create blur images in the source attachment's format, use the blur pipeline for that format, and give the blend image `TRANSFER_SRC` (or sample it instead of copying).

### 4. Every SHM import is a full re-upload with a blocking submit
- **Severity / confidence:** major (performance and latency) / high for the Vulkan side.
- **Where:** `mod.rs:130-134`; `texture.rs:396-531`; `device.rs:372-380`.
- **Code:** `device.submit(failed, |device, command| { ... cmd_copy_buffer_to_image ... })` followed by `wait_for_fences(.., u64::MAX)`.
- **Scenario:** `import_shm` has no cache, no damage and no reuse. Each call creates an image, an allocation, a full-size staging buffer and a view, copies the whole buffer, submits and blocks the main thread. The caller `import_client_texture` (`src/drm.rs:9171-9216`, called from `collect_render_items` at `drm.rs:9300`) showed no caching layer for SHM, so this appears to run per visible SHM surface per frame.
- **Assumed, not verified:** that nothing above `import_client_texture` caches the texture.
- **Fix:** cache one texture per `wl_buffer` or surface, upload only damaged rows (the stride is already handled via `buffer_row_length`), and record uploads into the frame's command buffer instead of a separate blocking submit.

### 5. Blocking waits are unbounded and queue behind client acquire fences
- **Severity / confidence:** major / medium.
- **Where:** `device.rs:377-380` (`wait_for_fences(.., true, u64::MAX)`); `device.rs:401` (waits at `ALL_COMMANDS`); `resources.rs:556`, `576`; `pipeline.rs:375`; `mod.rs:65` (`device_wait_idle`).
- **Scenario:** an explicit frame is submitted with a client acquire semaphore, either from `wait_acquire` or from an implicit dma-buf read fence. Any later blocking submit on the same queue (SHM upload, readback, `capture_transparent`, a `BlockingFinishFallback` frame) and any `OutputTarget` / `OffscreenImage` drop then stalls the compositor main thread until that client's GPU job finishes, with no timeout.
- **Assumed, not verified:** that the driver runs a queue's submissions in order, so a job blocked on an in-fence blocks later jobs (true of Mesa as far as I know).
- **Fix:** bound the waits, and avoid the dependency: wait client fences via the event loop before submitting, or retire targets through the pending-frame list instead of `device_wait_idle`.

### 6. The duplicated dma-buf fd leaks when the memory import fails
- **Severity / confidence:** minor to major (client-triggerable fd exhaustion) / high on the leak, medium on reachability.
- **Where:** `memory.rs:35-52`.
- **Code:** `let raw_fd = duplicated.into_raw_fd(); ... Err(error) => { log::error!(...); Err(RendererError::ImportFailed) }`.
- **Scenario:** Vulkan takes ownership of the fd only on success. A client that repeatedly creates dma-bufs the driver refuses (for example a buffer too small for the declared size, which reaches this path through `test_import_dmabuf`) leaks one fd per attempt.
- **Fix:** keep the `OwnedFd` and `mem::forget` or `into_raw_fd` it only after `allocate_memory` returns `Ok`.

### 7. The sync-file fd leaks when the semaphore import fails
- **Severity / confidence:** minor / high.
- **Where:** `sync.rs:123-133`.
- **Code:** the comment "`vkImportSemaphoreFdKHR` closes the fd on both success and failure" is wrong; ownership transfers only on success.
- **Scenario:** each failed import leaks one fd (`into_raw_fd` at line 124).
- **Fix:** close the fd on the error path.

### 8. Dedicated allocation info is attached to disjoint images
- **Severity / confidence:** minor / high on the spec rule.
- **Where:** `memory.rs:37-45`, called per plane from `texture.rs:197-199` and `resources.rs:130-137`.
- **Code:** `vk::MemoryDedicatedAllocateInfo::default().image(image)`.
- **Scenario:** for a disjoint import this violates VUID-VkMemoryDedicatedAllocateInfo-image-01797 (the image must not be created with `DISJOINT`).
- **Fix:** omit the dedicated info when `plane_aspect.is_some()`.

### 9. Per-plane barrier aspects are used on non-disjoint NV12/P010 images
- **Severity / confidence:** minor / medium.
- **Where:** `command.rs:96-105`; used at `draw.rs:555-557` and `633-634`.
- **Code:** `record_barrier_aspect(..., PLANE_0)` and `(..., PLANE_1)`, chosen by `texture.yuv_mode() != 0` rather than by disjointness.
- **Scenario:** a single-fd NV12 buffer is not created `DISJOINT`. For a non-disjoint multi-planar image the barrier `aspectMask` must be `COLOR` (VUID-VkImageMemoryBarrier-image-01671). The comment "`COLOR` is not valid on a disjoint image" is also wrong; `COLOR` is allowed there.
- **Fix:** always use `COLOR`.

### 10. SHM image extent and format are not checked against device limits
- **Severity / confidence:** minor to major / medium.
- **Where:** `texture.rs:362-394`, `407-418`.
- **Code:** `.extent(vk::Extent3D { width: width as u32, height: height as u32, depth: 1 })` after `checked_rows`, which validates only bytes and stride.
- **Scenario:** a `wl_shm` buffer of, say, 40000x1 passes `checked_rows`, and `vkCreateImage` is then called beyond `maxImageDimension2D`. That is a VkImageCreateInfo valid-usage violation (extent exceeds the supported maximum), not a guaranteed error return. Likewise A2R10G10B10 with OPTIMAL tiling is never queried, although `accepts_shm_format` advertises it.
- **Assumed, not verified:** that nothing caps the size upstream; a quick search outside `render/` found no such cap.
- **Fix:** query `get_physical_device_image_format_properties` once per SHM format and reject oversize or unsupported buffers.

### 11. Linear filtering is used without checking the format feature
- **Severity / confidence:** minor / medium.
- **Where:** `format.rs:74-81`; `pipeline.rs:35-43`.
- **Code:** `sample_max` requires only `FormatFeatureFlags::SAMPLED_IMAGE`, while every texture is sampled with the single `Filter::LINEAR` sampler.
- **Scenario:** a format/modifier pair without `SAMPLED_IMAGE_FILTER_LINEAR` is advertised and then sampled linearly (VUID-vkCmdDraw-magFilter-04553).
- **Fix:** require the linear-filter feature for `sample_max`, or fall back to a NEAREST sampler.

### 12. The fixed-size descriptor pool makes large scenes fail every frame
- **Severity / confidence:** minor / high.
- **Where:** `pipeline.rs:428-444` (`max_sets(1024)`, 1024 UBOs); `draw.rs:845-848`.
- **Scenario:** more than 1024 quads in a frame (each element counts twice when the linear blend pass is active, plus `2 × passes` per blur) makes `allocate_set` fail. For textures this propagates as `RendererError::RenderFailed` for the whole frame, on every frame, so the output freezes.
- **Fix:** chain additional pools on `ERROR_OUT_OF_POOL_MEMORY`.

### 13. Per-frame object churn on the hot path
- **Severity / confidence:** minor / high.
- **Uniform buffers:** one `vk::Buffer` plus one gpu-alloc allocation per quad per frame (`draw.rs:1033-1045`, `effects.rs:473-485`).
- **Blur:** three images, two render passes, two framebuffers and three allocations per blur per frame (`effects.rs:203-230`, and `color_render_pass` per `BlurImage` at line 106).
- **Explicit frames:** a new descriptor pool each frame, because `park_pool` hands the old one away (`pipeline.rs:367-369`); a new fence and export semaphore per submit (`device.rs:295-322`).
- **Implicit sync:** one export ioctl, one semaphore and one import per dma-buf plane per frame, even for explicit-sync clients (`sync.rs:142-173`).
- **Texture cache:** `dmabuf_textures.retain` scans the whole map on every `import_dmabuf` (`mod.rs:113-115`).
- **Scissors:** `draw_quad` issues one draw per scissor rect.
- **Fix:** a per-frame bump-allocated UBO with dynamic offsets, pooled blur targets, recycled descriptor pools and fences.

### 14. No device-lost handling
- **Severity / confidence:** minor / high.
- **Where:** `device.rs:69-77`.
- **Code:** `Err(error) => { log::warn!(...); false }`.
- **Scenario:** after `VK_ERROR_DEVICE_LOST`, `signaled()` is false forever. `pending_frames` (and the textures and buffers they hold) is never reaped, the warning is logged on every renderer call, and nothing tells the caller to rebuild the renderer.
- **Fix:** treat `DEVICE_LOST` as a terminal state and surface a distinct `RendererError`.

### 15. The blend-image layout cell is updated at record time
- **Severity / confidence:** minor / low.
- **Where:** `draw.rs:433-435`.
- **Scenario:** if `queue_submit` then fails, the cell says `SHADER_READ_ONLY_OPTIMAL` for an image still in `UNDEFINED`, so the next frame's barrier uses the wrong `oldLayout`.
- **Fix:** set it after a successful submit, as is done for `target.layout()`.

### 16. Client surface blur snapshots an unpadded region
- **Severity / confidence:** minor / low.
- **Where:** `draw.rs:1280-1282`.
- **Code:** `let bounds = region.bounds.intersection(output)?;`.
- **Scenario:** window blur pads by `radius × passes × 4` (`blur_snapshot_bounds`), and `blend.rs:158-160` treats the surface blur as padded, but the snapshot is unpadded. Taps near the region edge clamp to the edge texel and smear it.
- **Fix:** snapshot `padded_blur_rect(region.bounds)` and offset `blur_source_transform`.

### 17. Blur is vertically flipped under `OutputPresentationTransform::Normal` (latent)
- **Severity / confidence:** minor / low.
- **Where:** `effects.rs:231-234`; `draw.rs:1256-1267`.
- **Scenario:** the snapshot's row 0 is the logical bottom row under `Normal`, the two-pass ping-pong keeps that orientation, and the final quad samples with an identity `tex_transform`.
- **Reachability:** every production caller found passes `FlipY`, so this is not currently reachable.

### 18. SHM strides that are not a multiple of the pixel size are rejected
- **Severity / confidence:** minor / medium.
- **Where:** `texture.rs:379`.
- **Code:** `stride % bytes_per_pixel != 0`.
- **Scenario:** such strides are legal in `wl_shm`; the surface is silently not drawn.
- **Fix:** copy row by row into a tightly packed staging buffer.

## Checked and found consistent

- Foreign acquire and release of client textures (`GENERAL` ↔ `SHADER_READ_ONLY`, FOREIGN ↔ graphics family) and of scanout targets (`UNDEFINED` on first use, `GENERAL` afterwards) are consistent across `paint`, `readback` and `copy_from`.
- Explicit plane layouts use `size = 0`, and the plane count is checked against the modifier.
- Scissor and clear rects are clamped to the target before the y-flip.
- Temporary SYNC_FD imports are each waited exactly once.
- The export semaphore is exported after submit, and the `-1` "already signaled" return is handled.
- Explicit frames keep their textures, uniform buffers, descriptor pool and semaphores alive (except finding 1).
- Stale blur sampling outside damage is avoided: the caller forces `preserve_contents = false` when the recipe has effects (`src/drm/render_planner.rs:217-220`).
- X8 formats get alpha = ONE through the view swizzle.

## Not verified

- Whether the caller attaches the render fence as a write fence on client-provided capture dma-bufs (`capture_dmabuf.rs`).
- Whether the compositor validates dma-buf offset and stride against the buffer size before import.
- The GLES side of any shared behaviour.

## Not read

- `src/render/vulkan/compare.rs` — not read at all (test harness).
- `src/render/shaders_common/color.glsl` — only outlined (`apply_color` signature and alpha branches); transfer functions, tonemapping and YUV helpers were not reviewed.
- `src/render/color_pipeline.rs` (`TexturePipelineKey`, `color_uniforms`) and `src/render/visual.rs` (`shadow_geometry`, `blur_source_transform`) — outside the slice and not read; the shadow and uniform maths were checked only on the Vulkan side.
- `src/render/vulkan/descriptor.rs` is a one-line file per the line count; not opened.
