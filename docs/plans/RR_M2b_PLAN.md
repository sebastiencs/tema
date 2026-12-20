# Milestone 2b (`M2b`) Plan — Vulkan Correctness, Async Target Retirement, Validation & Format-Aware Blur

This plan implements **Milestone 2b (`M2b`)** of `RENDER_REVIEW_DESIGN.md` in four sequential, self-compiling phases covering all Vulkan correctness, lifetime, validation, blur, and device-loss findings (`3-#1`, `3-#2`, `3-#3`, `3-#5`, `3-#6`, `3-#7`, `3-#8`, `3-#9`, `3-#10`, `3-#11`, `3-#12`, `3-#14` Vulkan, `3-#15`, `3-#16` Vulkan, `3-#17` Vulkan, `3-#18` Vulkan, and `4-#9` Vulkan).

## Prerequisites
- Branch `render-review` after Milestone 2a (`08ee5da` or later, containing `RendererError::DeviceLost` and shared `crate::render::{effective_frame_damage, should_full_clear, clipped_element_damage}`).
- Baseline checks pass: `cargo fmt -- --check`, `cargo check --bins`, `cargo test` (`3,008 + 30` passing).

## Read first
- `RENDER_REVIEW_DESIGN.md` — Architecture §2, Decisions `D3`, `D4`, `D13`, and Milestone `M2b`.
- `src/render/vulkan/format.rs` (lines 1–120), `src/render/vulkan/memory.rs` (lines 1–94), `src/render/vulkan/sync.rs` (lines 110–175), `src/render/vulkan/texture.rs` (lines 285–510).
- `src/render/vulkan/device.rs` (lines 25–155, 340–430), `src/render/vulkan/resources.rs` (lines 280–420, 540–595), `src/render/vulkan/pipeline.rs` (lines 15–55, 185–225, 295–410), `src/render/vulkan/command.rs` (lines 80–115).
- `src/render/vulkan/effects.rs` (lines 50–110, 210–295, 370–410), `src/render/vulkan/draw.rs` (lines 145–265, 355–445, 540–690, 1235–1420), `src/render/vulkan/mod.rs` (lines 45–125, 250–305).
- `src/render/vulkan/compare.rs` (lines 840–890), `src/render/amdgpu/compare_tests.rs` (lines 2500–2610).

## What it is, and what it is not
- **What works when done:**
  - Zero Vulkan linear-blend / FP16 use-after-free bugs: `BlendPass` (including its `BlurJob`s, UBOs, and `Rc<BlendImage>`) is parked in `PendingFrame`, `DrawState` caches `Rc<BlendImage>` by `(width, height)`, and `blend_image.layout` is updated only after `submit_rendered` succeeds (`3-#1`, `3-#2`, `3-#15`).
  - Zero unbounded main-thread Vulkan waits: `OutputTarget` and `OffscreenImage` retire asynchronously via `Rc` keep-alives parked in `PendingFrame` (no `device_wait_idle()` in `Drop`); `DrawState::drop` removes `device_wait_idle()`; `VulkanDevice::wait_fence_and_recycle` and `VulkanRenderer::drop` use a bounded 2 s `wait_for_fences` timeout (`3-#5`).
  - `VulkanDevice` latches `device_lost` on `VK_ERROR_DEVICE_LOST` or blocking fence timeout, skips `device_wait_idle()` on lost teardown, releases `pending_frames` and `pending_acquires` cleanly, and rejects subsequent `Renderer` calls with `RendererError::DeviceLost` (`3-#14`).
  - Zero fd leaks on Vulkan dma-buf memory import failure (`3-#6`) and sync-file semaphore import failure (`3-#7`).
  - Vulkan validation compliance: disjoint multi-plane imports omit `VkMemoryDedicatedAllocateInfo` (`3-#8`), foreign YUV barriers always use `ImageAspectFlags::COLOR` (`3-#9`), SHM formats/extents are probed at init and validated before `vkCreateImage` (`3-#10`), dma-buf sample formats require `SAMPLED_IMAGE_FILTER_LINEAR` (`3-#11`), descriptor pools grow on `OUT_OF_POOL_MEMORY`/`FRAGMENTED_POOL` (`3-#12`), and legal non-bpp-aligned SHM strides are accepted via packed staging copy (`3-#18`).
  - Format-aware Vulkan blur: `BlendImage` includes `TRANSFER_SRC`, `BlurImage` matches `draw.active_format()`, `BlurJob` captures `draw.blur_pipeline()` at prepare time (`3-#3`), `SurfaceBlurBackdrop` pads and clamps via `blur_snapshot_bounds_for_rect` (`3-#16`), `Normal`-transform blur runs non-flipping ping-pong passes with `normalized_texcoord_flip_y()` on pass 0 (`3-#17`), blur elements gate on damage before allocating GPU scratch targets, and HDR direct passes skip `FrameElement::Effect` (`4-#9`).
  - Cross-backend live tests in `amdgpu/compare_tests.rs` restore full Vulkan-vs-AMDGPU parity for `Normal` blur and padded `SurfaceBlurBackdrop`. (`vulkan/compare.rs::vulkan_matches_gles_region_blur` asserts padded Vulkan > unpadded GLES at `x = 6` until `M2c` pads GLES `3-#16`.)
- **Out of scope (deferred to later milestones):**
  - Vulkan deferred SHM upload staging queue (`3-#4`), dma-buf strong LRU cache (`D17`), and per-frame UBO/blur/pool reuse (`3-#13`, `M8a`/`M8b`).
  - GLES fixes (`M2c`, `M2d`) and DRM-side `DeviceLost` backend removal (`M3a`).
  - Vulkan `prepare_blend_copy` `Normal`-transform double-flip (`compare_tests.rs:3678`) — not a `RENDER_REVIEW` finding; leave untouched unless needed.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D3 | Fix Vulkan blur damage gating and renderer correctness before enabling partial damage in `M4a`. |
| D4 | Keep Vulkan, AMDGPU, and GLES behavior aligned on shared semantics (blur padding, `Normal` orientation, SHM strides, `DeviceLost`). |
| D13 | Vulkan latches `device_lost` on `VK_ERROR_DEVICE_LOST` or persistent fence wait failure, releasing `pending_frames` cleanly without blocking on dead fences. |

No new user answers are required for `M2b`.

## Versions
No new dependencies are added in `M2b`.

## Dependency Graph

```text
  M2b-P1 (fd leaks, disjoint alloc, SHM format/extent/stride, LINEAR filter)
     │
     ▼
  M2b-P2 (async target retirement, bounded waits, DeviceLost, growable pools, BlendImage Rc + post-submit layout, COLOR YUV barriers)
     │
     ▼
  M2b-P3 (format-aware blur, TRANSFER_SRC, padded SurfaceBlur, Normal blur, damage gating + HDR direct effect skip, compare test updates)
     │
     ▼
  M2b-P4 (Vulkan live GPU & unit regression test suite)
```

*(Note: `M2b-P1`..`M2b-P4` run sequentially on `render-review` because `draw.rs`, `pipeline.rs`, `resources.rs`, and `mod.rs` are shared across phases; every phase leaves the build compiling and all targeted Vulkan tests green.)*

| Phase | Files Edited |
|---|---|
| `M2b-P1` | `src/render/vulkan/format.rs`, `src/render/vulkan/memory.rs`, `src/render/vulkan/sync.rs`, `src/render/vulkan/texture.rs`, `src/render/vulkan/mod.rs` |
| `M2b-P2` | `src/render/vulkan/device.rs`, `src/render/vulkan/resources.rs`, `src/render/vulkan/pipeline.rs`, `src/render/vulkan/command.rs`, `src/render/vulkan/draw.rs`, `src/render/vulkan/memory.rs`, `src/render/vulkan/sync.rs`, `src/render/vulkan/mod.rs` |
| `M2b-P3` | `src/render/vulkan/resources.rs`, `src/render/vulkan/pipeline.rs`, `src/render/vulkan/effects.rs`, `src/render/vulkan/draw.rs`, `src/render/vulkan/compare.rs`, `src/render/amdgpu/compare_tests.rs` |
| `M2b-P4` | `src/render/vulkan/mod.rs`, `src/render/vulkan/draw.rs` |

---

## Phase M2b-P1 — Vulkan FD Leak Fixes, Validation Properties & Legal SHM Strides

**Goal:** Eliminate dma-buf and sync-file fd leaks on Vulkan import failure, omit dedicated allocation on disjoint multi-plane imports, require `SAMPLED_IMAGE_FILTER_LINEAR` for sampled formats, probe/enforce SHM format and max-extent limits, and support legal non-bpp-aligned SHM strides.

**Edit:**
- `src/render/vulkan/format.rs`
- `src/render/vulkan/memory.rs`
- `src/render/vulkan/sync.rs`
- `src/render/vulkan/texture.rs`
- `src/render/vulkan/mod.rs`

### Contracts & Steps

1. **Fix dma-buf fd leak & disjoint dedicated allocation (`3-#6`, `3-#8`, `src/render/vulkan/memory.rs`):**
   - In `import_memory` (`memory.rs:35-52`):
     - Keep `duplicated: OwnedFd` alive until `allocate_memory` succeeds (`duplicated.as_raw_fd()` in `ImportMemoryFdInfoKHR::fd(...)`).
     - Make `allocate` mutable and chain `.push_next(&mut dedicated)` **only** when `plane_aspect.is_none()` (disjoint plane imports must not attach `VkMemoryDedicatedAllocateInfo` per `VUID-VkMemoryDedicatedAllocateInfo-image-01797`).
     - Inside `Ok(memory)` arm: call `let _ = duplicated.into_raw_fd();` (ownership transferred to Vulkan only on `VK_SUCCESS`). On `Err(error)`, `duplicated` drops and closes the duplicated fd automatically.

2. **Fix sync-file fd leak on semaphore import failure (`3-#7`, `src/render/vulkan/sync.rs`, `src/render/vulkan/mod.rs`):**
   - Change `sync::import_sync_file` signature to:
     ```rust
     pub(super) fn import_sync_file(
         device: &Rc<VulkanDevice>,
         sync_file: OwnedFd,
     ) -> Result<StashedSemaphore, (String, OwnedFd)>
     ```
   - Pass `sync_file.as_raw_fd()` into `ImportSemaphoreFdInfoKHR::fd(...)`.
   - If `create_semaphore` fails, return `Err((..., sync_file))`.
   - If `import_semaphore_fd` fails, destroy `semaphore` and return `Err((format!("vulkan sync-file import failed: {error}"), sync_file))` (update the incorrect comment at `sync.rs:123`: Vulkan takes fd ownership ONLY on `VK_SUCCESS`).
   - On `Ok(())`, call `let _ = sync_file.into_raw_fd();` and return `Ok(StashedSemaphore { ... })`.
   - Update callers:
     - `sync::implicit_read_waits` (`sync.rs:156`): `.map_err(|(error, _fd)| { log::error!("{error}"); RendererError::RenderFailed })` (`_fd` drops cleanly and closes the fd).
     - `VulkanRenderer::wait_acquire` (`mod.rs:260-281`): on `Err((error, sync_file))`, log warning and wait directly on `crate::sync::wait_sync_file_cpu(sync_file.as_fd())` without re-exporting a second fd!

3. **Require `SAMPLED_IMAGE_FILTER_LINEAR` and probe SHM optimal formats (`3-#11`, `3-#10`, `src/render/vulkan/format.rs`, `src/render/vulkan/mod.rs`):**
   - In `format.rs`:
     - In `query_fourcc` (`format.rs:79`): change `vk::FormatFeatureFlags::SAMPLED_IMAGE` to `vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR`.
     - Add `pub shm_max: HashMap<vk::Format, MaxExtent>` to `FormatSet`.
     - Add helper `query_shm_formats(instance: &VulkanInstance, physical_device: vk::PhysicalDevice) -> Result<HashMap<vk::Format, MaxExtent>, String>` probing `[vk::Format::B8G8R8A8_UNORM, vk::Format::A2R10G10B10_UNORM_PACK32, vk::Format::A2B10G10R10_UNORM_PACK32, vk::Format::R16G16B16A16_SFLOAT, vk::Format::R8G8B8A8_UNORM]`:
       - Call `instance.instance.get_physical_device_format_properties(physical_device, vk_format)`.
       - Require `props.optimal_tiling_features.contains(vk::FormatFeatureFlags::TRANSFER_DST | vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR)`.
       - Call `instance.instance.get_physical_device_image_format_properties(physical_device, vk_format, vk::ImageType::TYPE_2D, vk::ImageTiling::OPTIMAL, vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED, vk::ImageCreateFlags::empty())`:
         - `Ok(img)` if `img.max_extent.width > 0 && img.max_extent.height > 0` -> insert `MaxExtent { width: img.max_extent.width, height: img.max_extent.height }`.
         - `Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED)` -> skip format.
         - Other `Err(error)` -> propagate `Err(format!(...))`.
     - Populate `shm_max` in `query_formats` and return `Ok(FormatSet { by_fourcc, shm_max, capabilities })`.
   - In `src/render/vulkan/mod.rs` (`impl Renderer for VulkanRenderer`):
     - Override `accepts_shm_format(&self, fourcc: DrmFourcc) -> bool`:
       ```rust
       fn accepts_shm_format(&self, fourcc: DrmFourcc) -> bool {
           let Some(format) = crate::drm::client_format(fourcc) else {
               return false;
           };
           if !matches!(
               format.kind,
               crate::drm::FormatKind::Rgb8
                   | crate::drm::FormatKind::Rgb10
                   | crate::drm::FormatKind::Fp16
           ) {
               return false;
           }
           let vk_fmt = format::vk_format(fourcc);
           vk_fmt != vk::Format::UNDEFINED && self.device.formats.shm_max.contains_key(&vk_fmt)
       }
       ```
       (Make `pub(super) fn vk_format` in `format.rs` if it is currently private.)

4. **Validate SHM format/extent & allow non-bpp-aligned SHM strides (`3-#10`, `3-#18`, `src/render/vulkan/texture.rs`):**
   - In `checked_rows` (`texture.rs:362-394`):
     - Change line 379 from `if stride < row_bytes || stride % bytes_per_pixel != 0` to `if stride < row_bytes`.
   - In `import_shm` (`texture.rs:287-317`):
     - After `if format == vk::Format::UNDEFINED`, check `let Some(max) = device.formats.shm_max.get(&format) else { log::warn!("vulkan SHM format {format:?} is not supported"); return Err(RendererError::UnsupportedFormat); };`.
     - After `checked_rows(...)`, check `if (image.width as u32) > max.width || (image.height as u32) > max.height { log::warn!("vulkan SHM image {}x{} exceeds max {}x{}", image.width, image.height, max.width, max.height); return Err(RendererError::UploadFailed); }`.
   - In `upload_rgba` (`texture.rs:319-344`):
     - Check `let Some(max) = device.formats.shm_max.get(&vk::Format::R8G8B8A8_UNORM) else { log::warn!("vulkan RGBA upload format is not supported"); return Err(RendererError::UploadFailed); };`.
     - After `checked_rows(...)`, check `if (width as u32) > max.width || (height as u32) > max.height { log::warn!("vulkan RGBA upload {}x{} exceeds max {}x{}", width, height, max.width, max.height); return Err(RendererError::UploadFailed); }`.
   - In `upload_sampled` (`texture.rs:396-505`):
     - Compute staging layout and optional row packing **before** calling `create_image` (so any early error cannot leak raw `image` / `view`):
       ```rust
       let row_bytes = (width as usize)
           .checked_mul(bytes_per_pixel)
           .ok_or_else(|| failed.clone())?;
       let height_usize = height as usize;
       let direct_row_texels = if stride % bytes_per_pixel == 0 {
           u32::try_from(stride / bytes_per_pixel).ok()
       } else {
           None
       };
       let (copy_bytes, row_texels, packed_storage): (usize, u32, Option<Vec<u8>>) =
           if let Some(row_texels) = direct_row_texels {
               let copy_bytes = stride
                   .checked_mul(height_usize)
                   .ok_or_else(|| failed.clone())?;
               (copy_bytes, row_texels, None)
           } else {
               let copy_bytes = row_bytes
                   .checked_mul(height_usize)
                   .ok_or_else(|| failed.clone())?;
               let mut packed = Vec::with_capacity(copy_bytes);
               for row in 0..height_usize {
                   let start = row * stride;
                   packed.extend_from_slice(&bytes[start..start + row_bytes]);
               }
               (copy_bytes, 0, Some(packed))
           };
       let upload_slice: &[u8] = match &packed_storage {
           Some(packed) => packed.as_slice(),
           None => &bytes[..copy_bytes],
       };
       ```
       Then create `image`, `allocation`, `view`, allocate `staging` with `copy_bytes as u64`, call `staging.write(upload_slice)`, and pass `.buffer_row_length(row_texels)` in `vk::BufferImageCopy`.

### Tests
- Add `#[cfg(test)] mod tests` to `src/render/vulkan/texture.rs`:
  - `render::vulkan::texture::tests::checked_rows_accepts_non_bpp_aligned_stride_and_rejects_short_buffer`: verifies `width=3, height=2, bpp=4, stride=14` succeeds with 28 bytes and fails with 27 bytes; `stride=10 < row_bytes(12)` fails.
- Existing Vulkan tests remain green (confirming `SAMPLED_IMAGE_FILTER_LINEAR` retains NV12/P010 and RGB formats on live GPU).

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::vulkan::texture::tests render::vulkan::compare render::vulkan::tests
```

**Commit:** `Fix Vulkan fd leaks, disjoint allocation, SHM extent/stride validation, and LINEAR filter check`

---

## Phase M2b-P2 — Vulkan Async Target Retirement, Bounded Waits, `DeviceLost`, Growable Pools, `BlendImage` Lifetime & `COLOR` YUV Barriers

**Goal:** Eliminate Vulkan `BlendPass`/`BlendImage` UAFs and pre-submit layout mutation (`3-#1`, `3-#2`, `3-#15`), replace unbounded `device_wait_idle()`/`u64::MAX` waits with async `Rc` target retirement and 2 s bounded fence waits (`3-#5`), implement `VulkanDevice` `device_lost` latch + `pending_frames` release (`3-#14`), support growable descriptor pools (`3-#12`), and use `COLOR` aspect barriers for foreign YUV images (`3-#9`).

**Depends on:** `M2b-P1`.

**Edit:**
- `src/render/vulkan/device.rs`
- `src/render/vulkan/resources.rs`
- `src/render/vulkan/pipeline.rs`
- `src/render/vulkan/command.rs`
- `src/render/vulkan/draw.rs`
- `src/render/vulkan/memory.rs`
- `src/render/vulkan/sync.rs`
- `src/render/vulkan/mod.rs`

### Contracts & Steps

1. **Bounded waits, `DeviceLost` latch & multi-pool `PendingFrame` (`3-#5`, `3-#12`, `3-#14`, `src/render/vulkan/device.rs`, `src/render/vulkan/command.rs`, `src/render/vulkan/memory.rs`, `src/render/vulkan/sync.rs`):**
   - Add `pub(super) const FENCE_WAIT_TIMEOUT_NS: u64 = 2_000_000_000;` (2 s).
   - Add four fields to `VulkanDevice`:
     - `device_lost: Cell<bool>` (initialized `Cell::new(false)`)
     - `orphaned_fences: RefCell<Vec<vk::Fence>>` (initialized `RefCell::new(Vec::new())` — holds timed-out in-flight fences until `VulkanDevice::drop` so we never call `vkDestroyFence` on an unsignaled fence)
     - `orphaned_semaphores: RefCell<Vec<vk::Semaphore>>` (initialized `RefCell::new(Vec::new())` — holds in-flight semaphores whose submission timed out until `VulkanDevice::drop`, avoiding `VUID-vkDestroySemaphore-semaphore-05149`)
     - `orphaned_descriptor_pools: RefCell<Vec<vk::DescriptorPool>>` (initialized `RefCell::new(Vec::new())` — holds descriptor pools of unsignaled in-flight frames dropped after timeout until `VulkanDevice::drop`, avoiding `VUID-vkDestroyDescriptorPool-descriptorPool-00303`)
   - Add helpers on `VulkanDevice`:
     ```rust
     pub(super) fn is_lost(&self) -> bool {
         self.device_lost.get()
     }

     pub(super) fn mark_device_lost(&self, reason: &str) {
         if !self.device_lost.replace(true) {
             log::error!("vulkan renderer device lost: {reason}");
         }
     }

     pub(super) fn note_vk_error(&self, error: vk::Result) -> bool {
         if error == vk::Result::ERROR_DEVICE_LOST {
             self.mark_device_lost("VK_ERROR_DEVICE_LOST");
             true
         } else {
             false
         }
     }

     pub(super) fn check_not_lost(&self) -> Result<(), RendererError> {
         if self.is_lost() {
             Err(RendererError::DeviceLost)
         } else {
             Ok(())
         }
     }

     pub(super) fn map_error(&self, fallback: RendererError) -> RendererError {
         if self.is_lost() {
             RendererError::DeviceLost
         } else {
             fallback
         }
     }

     pub(super) fn orphan_fence(&self, fence: vk::Fence) {
         self.orphaned_fences.borrow_mut().push(fence);
     }

     pub(super) fn orphan_semaphore(&self, semaphore: vk::Semaphore) {
         self.orphaned_semaphores.borrow_mut().push(semaphore);
     }

     pub(super) fn orphan_descriptor_pool(&self, pool: vk::DescriptorPool) {
         if pool != vk::DescriptorPool::null() {
             self.orphaned_descriptor_pools.borrow_mut().push(pool);
         }
     }
     ```
   - Update `PendingFrame`:
     - Replace `descriptor_pool: vk::DescriptorPool` with `descriptor_pools: Vec<vk::DescriptorPool>`.
     - Add `fence_completed: Cell<bool>` (initialized `Cell::new(false)` — set `true` **ONLY** when Vulkan actually reports `Ok(true)`/`Ok(())` or `Err(vk::Result::ERROR_DEVICE_LOST)`, NEVER merely because `device.is_lost()` was latched by a timeout!).
     - Add `pub(super) fn fence(&self) -> vk::Fence { self.fence }` and `pub(super) fn mark_fence_completed(&self) { self.fence_completed.set(true); }`.
     - In `PendingFrame::signaled(&self) -> bool`:
       ```rust
       if self.fence_completed.get() {
           return true;
       }
       match unsafe { self.device.device.get_fence_status(self.fence) } {
           Ok(true) => {
               self.fence_completed.set(true);
               true
           }
           Ok(false) => self.device.is_lost(),
           Err(error) => {
               if self.device.note_vk_error(error) {
                   self.fence_completed.set(true);
                   true
               } else {
                   log::warn!("vulkan fence status failed: {error}");
                   self.device.is_lost()
               }
           }
       }
       ```
       (When `device.is_lost()` was set by a timeout rather than `ERROR_DEVICE_LOST`, `signaled()` returns `true` so `reap()` drops the frame immediately, **without** falsely setting `fence_completed`!)
     - In `Drop for PendingFrame`:
       ```rust
       impl Drop for PendingFrame {
           fn drop(&mut self) {
               self.resources.take();
               let completed = self.fence_completed.get()
                   || matches!(
                       unsafe { self.device.device.get_fence_status(self.fence) },
                       Ok(true) | Err(vk::Result::ERROR_DEVICE_LOST)
                   );
               if completed {
                   unsafe {
                       self.device.device.destroy_fence(self.fence, None);
                       for semaphore in self.semaphores.drain(..) {
                           self.device.device.destroy_semaphore(semaphore, None);
                       }
                       for pool in self.descriptor_pools.drain(..) {
                           if pool != vk::DescriptorPool::null() {
                               self.device.device.destroy_descriptor_pool(pool, None);
                           }
                       }
                   }
                   self.device.recycle_command(self.command);
               } else {
                   // Fence is still unsignaled in flight (e.g. teardown timeout or manual device_lost):
                   // do not destroy in-flight fence/semaphores/descriptor pools or recycle the executing command buffer.
                   self.device.orphan_fence(self.fence);
                   for semaphore in self.semaphores.drain(..) {
                       self.device.orphan_semaphore(semaphore);
                   }
                   for pool in self.descriptor_pools.drain(..) {
                       self.device.orphan_descriptor_pool(pool);
                   }
               }
           }
       }
       ```
     - Update `DetachedSubmit::into_frame` to accept `descriptor_pools: Vec<vk::DescriptorPool>` and initialize `fence_completed: Cell::new(false)`.
   - Update `VulkanDevice::wait_fence_and_recycle` (`device.rs:372-390`) to return `Result<(), (String, bool)>` where the `bool` is `fence_completed` (`true` for `VK_ERROR_DEVICE_LOST`, `false` for `TIMEOUT` or other errors):
     - Wait with `FENCE_WAIT_TIMEOUT_NS` (NOT `u64::MAX`), and **remove** the `device_wait_idle()` call!
     - On `Ok(())`: destroy `fence`, `self.recycle_command(command)`, return `Ok(())`.
     - On `Err(vk::Result::ERROR_DEVICE_LOST)`: `self.mark_device_lost("vulkan fence wait returned VK_ERROR_DEVICE_LOST")`, destroy `fence`, `self.recycle_command(command)`, return `Err((..., true))`.
     - On `Err(vk::Result::TIMEOUT)`: `self.mark_device_lost("vulkan blocking fence wait timed out")`, `self.orphan_fence(fence)` (do NOT destroy `fence` or recycle `command`), return `Err((..., false))`.
     - On other `Err(error)`: log error, `self.mark_device_lost(&format!("vulkan fence wait failed: {error}"))`, `self.orphan_fence(fence)`, return `Err((..., false))`.
   - Update BOTH callers of `wait_fence_and_recycle`:
     - `VulkanDevice::record_submit` (`device.rs:336`): `self.wait_fence_and_recycle(fence, command).map_err(|(error, _)| error)?;`. Also at `device.rs:306-318`, if `create_export_semaphore()` fails and `self.is_lost()`, destroy `fence`, recycle `command`, and return `Err(error)` immediately instead of attempting a fallback `queue_submit`.
     - `VulkanDevice::finish_blocked` (`device.rs:358-370`):
       - If `wait_fence_and_recycle` returns `Ok(())` or `Err((_, true))`, destroy `signal` semaphore; if `Err((_, false))`, call `self.orphan_semaphore(semaphore)` instead of destroying an in-flight semaphore; then return `waited.map_err(|(error, _)| error)?;`.
   - Update `Drop for OwnedSemaphores` (`src/render/vulkan/sync.rs:103-111`): if `self.device.is_lost()`, orphan each remaining semaphore via `self.device.orphan_semaphore(semaphore)` instead of calling `destroy_semaphore` (so unwinding `waits` after a blocking submit timeout in `draw::paint` never violates `VUID-vkDestroySemaphore-semaphore-05149`); otherwise destroy them as before.
   - Propagate `note_vk_error` across all `vk::Result` calls:
     - In `command.rs`: change `command::allocate_command` to return `Result<vk::CommandBuffer, vk::Result>` (returning `Err(vk::Result::ERROR_UNKNOWN)` only if the empty-vec fallback were somehow reached). Update BOTH callers in `device.rs`:
       - `VulkanDevice::open` (`device.rs:169-175`): `.map_err(|error| format!("failed to allocate a vulkan command buffer: {error}"))`
       - `VulkanDevice::checkout` (`device.rs:441`): call `self.note_vk_error(error)` on both `allocate_command` and `reset_command_buffer` failures before formatting to `String`.
     - In `device.rs`: call `self.note_vk_error(error)` on `begin_command_buffer`, `end_command_buffer`, `queue_submit`, `create_fence`, `create_export_semaphore`, and `export_sync_fd`, and in `submit` / `submit_rendered` map failures through `self.map_error(failed)` so `VK_ERROR_DEVICE_LOST` or fence timeout returns `Err(RendererError::DeviceLost)`.
     - In `memory.rs::import_memory`: call `device.note_vk_error(error)` and return `device.map_error(RendererError::ImportFailed)` on BOTH `get_memory_fd_properties` (`memory.rs:19`) and `allocate_memory` (`memory.rs:46`).
     - In `sync.rs::import_sync_file`: call `device.note_vk_error(error)` on both `create_semaphore` and `import_semaphore_fd` failures (keeping its `M2b-P1` return type `Result<StashedSemaphore, (String, OwnedFd)>`).
     - In `sync.rs::implicit_read_waits`: map `Err((error, _fd))` via `device.map_error(RendererError::RenderFailed)`.
     - In `mod.rs::wait_acquire`: on `Err((error, sync_file))` from `sync::import_sync_file`, check `if self.device.is_lost() { self.reap(); return Err(RendererError::DeviceLost); }` BEFORE falling back to `wait_sync_file_cpu`.
   - In `Drop for VulkanDevice` (`device.rs:135-148`):
     - Only call `self.device.device_wait_idle()` when `!self.is_lost()`.
     - Destroy every fence in `self.orphaned_fences.get_mut().drain(..)`, every semaphore in `self.orphaned_semaphores.get_mut().drain(..)`, and every pool in `self.orphaned_descriptor_pools.get_mut().drain(..)` before `destroy_command_pool` and `destroy_device`.

2. **Async `Rc` target retirement without `device_wait_idle()` (`3-#5`, `src/render/vulkan/resources.rs`):**
   - Wrap `OutputTarget`'s owned GPU handles (`device`, `image`, `memories`, `view`, `render_pass`, `framebuffer`, `layout`) in `struct OutputTargetInner`, move `impl Drop for OutputTarget` onto `OutputTargetInner` and **remove** `self.device.device.device_wait_idle()` from `Drop`! Keep lightweight metadata fields (`width`, `height`, `format`, `readback_opaque`, `device_id` if present) on `OutputTarget` (or delegate to `self.inner`), holding `inner: Rc<OutputTargetInner>`.
   - Wrap `OffscreenImage`'s owned GPU handles (`device`, `image`, `allocation`, `view`, `render_pass`, `framebuffer`, `layout`) in `struct OffscreenImageInner`, move `impl Drop for OffscreenImage` onto `OffscreenImageInner` and **remove** `self.device.device.device_wait_idle()` from `Drop`! Hold `inner: Rc<OffscreenImageInner>` on `OffscreenImage`.
   - Add `fn keep_alive(&self) -> Rc<dyn Any>;` to `trait PaintedTarget` (`resources.rs:387-401`):
     - `OutputTarget::keep_alive`: `Rc::clone(&self.inner) as Rc<dyn Any>`
     - `OffscreenImage::keep_alive`: `Rc::clone(&self.inner) as Rc<dyn Any>`
     - Update `draw::tests::TestTarget` to implement `keep_alive(&self) -> Rc<dyn Any> { Rc::new(()) }`.

3. **Growable descriptor pools, `Rc<BlendImage>` cache & lock-free `DrawState::drop` (`3-#2`, `3-#5`, `3-#12`, `src/render/vulkan/pipeline.rs`):**
   - Update `descriptor_pool(device: &VulkanDevice) -> Result<vk::DescriptorPool, String>` so `create_descriptor_pool` failures call `device.note_vk_error(error)`.
   - Replace `pool: vk::DescriptorPool` with `pools: Vec<vk::DescriptorPool>` (initialized with `vec![descriptor_pool(device)?]`).
   - Update `allocate_set_for(&mut self, layout: vk::DescriptorSetLayout) -> Result<vk::DescriptorSet, String>`:
     - If `self.pools.is_empty()`, push `descriptor_pool(&self.device)?`.
     - Try `allocate_descriptor_sets` using `*self.pools.last().unwrap()`.
     - If `Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL)`: push a new `descriptor_pool(&self.device)?` and retry `allocate_descriptor_sets` once on the new pool.
     - On `Err(error)`: call `self.device.note_vk_error(error)` and return `Err(...)`.
   - Update `reset_descriptors(&mut self)`:
     - If `self.pools.is_empty()`, push `descriptor_pool(&self.device)?` and return `Ok(())`.
     - Destroy extra pools `for pool in self.pools.drain(1..) { unsafe { self.device.device.destroy_descriptor_pool(pool, None); } }`.
     - Reset `self.pools[0]`; on `Err(error)`, call `self.device.note_vk_error(error)` and return `Err(...)`.
   - Replace `park_pool(&mut self) -> vk::DescriptorPool` with:
     ```rust
     pub(super) fn park_pools(&mut self) -> Vec<vk::DescriptorPool> {
         std::mem::take(&mut self.pools)
     }
     ```
   - Replace `blend_image: Option<resources::BlendImage>` with `blend_images: HashMap<(i32, i32), Rc<resources::BlendImage>>`:
     - Update `ensure_blend_image(&mut self, width: i32, height: i32) -> Result<Rc<resources::BlendImage>, String>`:
       - Look up `(width, height)` in `self.blend_images`; if present, return `Ok(Rc::clone(existing))`.
       - Otherwise, if `self.blend_images.len() >= 8`, evict entries with `Rc::strong_count(img) == 1` (never evicting an in-flight `BlendImage`).
       - Allocate `Rc::new(resources::BlendImage::new(&self.device, width, height, self.active_render_pass())?)`, insert into `self.blend_images`, and return `Ok(Rc::clone(...))`.
     - Remove `pub(super) fn blend_layout(&self)`.
   - In `Drop for DrawState` (`pipeline.rs:372-399`):
     - **Remove** `self.device.device.device_wait_idle()`.
     - Destroy every pool in `self.pools.drain(..)`.
     - Clear `self.blend_images.clear()` BEFORE destroying `self.extra` / `self.render_pass` (note: `VulkanRenderer::drop` already drops `pending_frames` before `DrawState::drop`).

4. **Remove `record_plane_barriers` & park `blend_pass` + `target.keep_alive()` + post-submit `blend_image.layout` (`3-#1`, `3-#2`, `3-#9`, `3-#15`, `src/render/vulkan/command.rs`, `src/render/vulkan/draw.rs`):**
   - In `command.rs`: delete `pub(super) fn record_plane_barriers` (`command.rs:96-105`).
   - In `draw.rs`:
     - Change `foreign_images` from `Vec<(vk::Image, bool)>` to `Vec<vk::Image>` across `paint`, `prepare_linear_pass`, and `append_elements`. Always call `command::record_barrier` (`ImageAspectFlags::COLOR`, valid for both disjoint and non-disjoint multi-planar images).
     - Change `BlendPass` (`draw.rs:146-154`): replace `image`, `view`, `framebuffer` with `blend_image: Rc<super::resources::BlendImage>`.
     - In `prepare_linear_pass`: get `let blend_image = draw.ensure_blend_image(target.width(), target.height())...` (if either `use_attachment(R16G16B16A16_SFLOAT)` or `ensure_blend_image` fails and `device.is_lost()`, return `Err(RendererError::DeviceLost)` immediately instead of falling back with a warning!), store `blend_image` in `BlendPass`, and update `prepare_blend_copy` (`draw.rs:299-300`) to read `pass.blend_image.view()`.
     - In `record_blend_pass`: read `let old = pass.blend_image.layout.get();` and use `pass.blend_image.image()` / `pass.blend_image.framebuffer()`. **Delete** lines 433–435 (`layout.set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)` inside record closure)!
     - In `paint`:
       - After `let submitted = device.submit_rendered(...)?;` succeeds (right alongside `target.layout().set(...)` at line 665):
         ```rust
         if let Some(pass) = &blend_pass {
             pass.blend_image
                 .layout
                 .set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
         }
         ```
       - In `RenderedSubmit::Explicit(detached)`:
         ```rust
         let pools = draw.park_pools();
         let target_keep_alive = target.keep_alive();
         let (sync_fd, parked) = detached.into_frame(
             device,
             waits.into_handles(),
             pools,
             Box::new((ops, blend_pass, kept_textures, target_keep_alive)),
         );
         ```
       - Map any `draw.reset_descriptors` / `draw.use_attachment` / `prepare_*` errors through `device.map_error(RendererError::RenderFailed)` so a `VK_ERROR_DEVICE_LOST` surfaces as `RendererError::DeviceLost`.

5. **Bounded `VulkanRenderer::drop` & `DeviceLost` guards (`3-#5`, `3-#14`, `src/render/vulkan/mod.rs`):**
   - Update `Drop for VulkanRenderer` (`mod.rs:58-70`):
     ```rust
     impl Drop for VulkanRenderer {
         fn drop(&mut self) {
             if !self.pending_frames.is_empty() && !self.device.is_lost() {
                 log::warn!(
                     "vulkan renderer dropped with {} in-flight frame(s)",
                     self.pending_frames.len()
                 );
                 let fences: Vec<vk::Fence> =
                     self.pending_frames.iter().map(PendingFrame::fence).collect();
                 let waited = unsafe {
                     self.device.device.wait_for_fences(
                         &fences,
                         true,
                         device::FENCE_WAIT_TIMEOUT_NS,
                     )
                 };
                 match waited {
                     Ok(()) => {
                         for frame in &self.pending_frames {
                             frame.mark_fence_completed();
                         }
                     }
                     Err(vk::Result::ERROR_DEVICE_LOST) => {
                         log::error!("vulkan bounded drop wait saw VK_ERROR_DEVICE_LOST");
                         self.device
                             .mark_device_lost("vulkan drop wait saw VK_ERROR_DEVICE_LOST");
                         for frame in &self.pending_frames {
                             frame.mark_fence_completed();
                         }
                     }
                     Err(error) => {
                         log::error!("vulkan bounded drop wait failed: {error}");
                         self.device
                             .mark_device_lost("vulkan drop wait failed or timed out");
                     }
                 }
             }
             // Drop all pending frames and acquires BEFORE `DrawState` drops.
             self.pending_frames.clear();
             self.pending_acquires.clear();
         }
     }
     ```
   - Update `VulkanRenderer::reap(&mut self)`:
     ```rust
     fn reap(&mut self) {
         if self.device.is_lost() {
             self.pending_frames.clear();
             self.pending_acquires.clear();
             return;
         }
         let mut pending = std::mem::take(&mut self.pending_frames);
         pending.retain(|frame| !frame.signaled());
         if self.device.is_lost() {
             pending.clear();
             self.pending_acquires.clear();
         }
         self.pending_frames = pending;
     }
     ```
   - At the entry of `import_dmabuf`, `import_shm`, `upload_rgba`, `import_output_target`, `create_offscreen_target`, `render`, `readback`, `capture_transparent`, `wait_acquire`, and `wait_fence`: call `self.reap(); self.device.check_not_lost()?;`. Whenever ANY of those methods returns `Err(RendererError::DeviceLost)` (or observes `self.device.is_lost()` on an inner failure), call `self.reap();` before returning `Err(RendererError::DeviceLost)` so `pending_frames` and `pending_acquires` are released immediately.

### Tests
- Existing `vulkan::tests::vulkan_drop_waits_for_an_in_flight_frame` and all `vulkan::compare` tests pass cleanly (including explicit-sync linear-blend and YUV tests with `COLOR` barriers).

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::vulkan:: render::amdgpu::compare_tests::live_compare_vulkan_linear_blend_hdr_and_effects
```

**Commit:** `Fix Vulkan BlendPass/BlendImage lifetimes, async target retirement, DeviceLost, pools, and YUV barriers`

---

## Phase M2b-P3 — Format-Aware Vulkan Blur, Padded `SurfaceBlurBackdrop`, `Normal` Blur, Damage Gating & HDR Direct-Pass Skip

**Goal:** Make Vulkan blur format-aware (including FP16 `BlendImage` with `TRANSFER_SRC` and 10-bit targets) with prepare-time blur pipeline capture (`3-#3`), pad `SurfaceBlurBackdrop` (`3-#16`), fix `Normal`-transform blur orientation (`3-#17`), gate blur allocations on damage and skip effects in HDR direct passes (`4-#9`), and update cross-backend comparison tests.

**Depends on:** `M2b-P2`.

**Edit:**
- `src/render/vulkan/resources.rs`
- `src/render/vulkan/pipeline.rs`
- `src/render/vulkan/effects.rs`
- `src/render/vulkan/draw.rs`
- `src/render/vulkan/compare.rs`
- `src/render/amdgpu/compare_tests.rs`

### Contracts & Steps

1. **Add `TRANSFER_SRC` to `BlendImage` (`3-#3`, `src/render/vulkan/resources.rs`):**
   - In `BlendImage::new` (`resources.rs:306`): change `.usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED)` to `.usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)`.

2. **Expose `DrawState::active_format()` (`3-#3`, `src/render/vulkan/pipeline.rs`):**
   - Add:
     ```rust
     pub(super) fn active_format(&self) -> vk::Format {
         self.active
     }
     ```

3. **Format-aware `BlurImage`, prepare-time `blur_pipeline`, & `Normal` blur orientation (`3-#3`, `3-#17`, `src/render/vulkan/effects.rs`):**
   - Update `BlurImage::new` (`effects.rs:60-72`) to take `format: vk::Format` instead of hardcoding `vk::Format::B8G8R8A8_UNORM`.
   - Add `pipeline: vk::Pipeline` field to `BlurJob` (`effects.rs:173-181`).
   - In `BlurJob::new`:
     - Read `let format = draw.active_format();` and `let pipeline = draw.blur_pipeline();`.
     - Pass `format` into all three `BlurImage::new(device, width, height, format, ...)` calls (`input`, `scratch_a`, `scratch_b`).
     - Fix `Normal`-transform orientation (`3-#17`):
       - Compute `let projection = transform::output_projection(width as f32, height as f32, OutputPresentationTransform::FlipY);` (always non-flipping ping-pong).
       - Compute `let first_tex = match presentation { OutputPresentationTransform::FlipY => columns(Mat3::identity()), OutputPresentationTransform::Normal => columns(transform::normalized_texcoord_flip_y()) };` and `let identity_tex = columns(Mat3::identity());`.
       - Inside the pass loop: use `let tex = if recorded.is_empty() { first_tex } else { identity_tex };` (so pass 0 normalizes `input` from bottom-up to top-down when `Normal`, and all subsequent passes keep top-down `v = 0` = logical top!).
     - Store `pipeline` in `BlurJob`.
   - In `BlurJob::record` (`effects.rs:386`): bind `self.pipeline` instead of `draw.blur_pipeline()` (fixing the FP16 render-pass mismatch where `draw.active` was switched back to `output_format` before `record_blend_pass`).

4. **Padded `SurfaceBlurBackdrop`, pre-allocation blur damage gating & HDR direct-pass effect skip (`3-#16`, `4-#9`, `src/render/vulkan/draw.rs`):**
   - Generalize `blur_snapshot_bounds` (`draw.rs:1392-1415`) into `blur_snapshot_bounds_for_rect(target: &dyn PaintedTarget, reference: Option<(i32, i32)>, rect: RectI, style: BlurVisualStyle) -> Option<RectI>` using `crate::render::padded_blur_rect(rect, style)?.intersection(reference_bounds)?.intersection(target_bounds)`. Keep `blur_snapshot_bounds` delegating to `blur_snapshot_bounds_for_rect(..., clip.outer_rect, style)`.
   - In `prepare_blur` (`draw.rs:1237-1279`):
     - Compute `let bounds = blur_snapshot_bounds(target, frame.blur_reference, ring.outer, style)?;`
     - **Before** calling `blur_framebuffer_rect`: check `let visible_outer = ring.outer.outer_rect.intersection(bounds)?; let _ = effect_scissors(target, frame, visible_outer)?;` (if `None`, return `None` without allocating any `BlurImage`s or descriptor sets!).
   - In `prepare_surface_blur` (`draw.rs:1281-1323`):
     - Add helper `surviving_surface_blur_rects(target: &dyn PaintedTarget, frame: &RenderFrame<'_>, region: &crate::render::BlurRegion, style: BlurVisualStyle) -> Option<(RectI, Vec<(RectI, Vec<vk::Rect2D>)>)>`:
       - Compute `let bounds = blur_snapshot_bounds_for_rect(target, frame.blur_reference, region.bounds, style)?;`.
       - Collect `(rect, scissors)` for each `raw_rect` in `region.rects.iter().copied()` where `let Some(rect) = raw_rect.intersection(region.bounds).and_then(|r| r.intersection(bounds))` and `let Some(scissors) = effect_scissors(target, frame, rect)`.
       - Return `None` if `surviving.is_empty()`, else `Some((bounds, surviving))`.
     - In `prepare_surface_blur`: call `let (bounds, surviving) = surviving_surface_blur_rects(target, frame, region, style)?;` **before** calling `blur_framebuffer_rect`! Then build `blur_quad` for each `(rect, scissors)` in `surviving` with `crate::render::blur_source_transform(bounds, rect)` and set `quad.scissors = scissors`.
   - In `append_elements` (`draw.rs:315-355`):
     - Add `include_effects: bool` parameter.
     - Match `FrameElement::Effect { .. } if !include_effects => {}` before the existing `FrameElement::Effect { element, .. }` arm.
     - Pass `include_effects: true` for `blend_frame` (`prepare_linear_pass` line 211) and non-linear-blend frames (`paint` line 493).
     - In `prepare_linear_pass` (line 225–245): skip calling `append_elements` for `direct_frame` when `direct.is_empty()`, and otherwise pass `include_effects: false`!

5. **Update cross-backend blur comparison tests (`src/render/amdgpu/compare_tests.rs`, `src/render/vulkan/compare.rs`):**
   - In `src/render/amdgpu/compare_tests.rs:2524-2607` (`live_compare_vulkan_window_and_surface_blur_backdrops`):
     - Subtest 2 (`Normal`): also render `vk_normal = paint_offscreen_with_blur_ref(&mut rig.vulkan, scene_2pass(Rc::clone(&vk_pat)), 12, 12, OutputPresentationTransform::Normal, None, Some((10, 10)))`, keep the `amd_normal` vs flipped `amd_flipy` check, AND re-enable `assert_pixels_close("WindowBlurBackdrop 2-pass blur_ref Normal", &amd_normal, &vk_normal, 3);`!
     - Subtest 3 (`SurfaceBlurBackdrop`): restore `assert_pixels_close(label, &amd_surface, &vk_surface, 3);` (replacing the temporary `amd_blue > vk_blue` assertion now that Vulkan also pads `SurfaceBlurBackdrop`!).
   - In `src/render/vulkan/compare.rs:843-887` (`vulkan_matches_gles_region_blur`):
     - Because GLES does not pad `SurfaceBlurBackdrop` until `M2c`, temporarily replace `assert_close(&gles, &vulkan, 3)` at line 883 with verifying padded Vulkan pulls `x = 7`'s `[0, 0, 255, 255]` stripe into `x = 6` on byte `[2]` (BGRA red channel) more than unpadded GLES:
       ```rust
       let vk_ch2 = pixel(&vulkan, width, 6, 0)[2];
       let gl_ch2 = pixel(&gles, width, 6, 0)[2];
       assert!(
           vk_ch2 > gl_ch2,
           "expected padded Vulkan x=6 ch[2] ({vk_ch2}) > unpadded GLES ({gl_ch2})"
       );
       ```
       with a clear comment noting full `assert_close(&gles, &vulkan, 3)` parity resumes in `M2c` (`3-#16`). (Keep all other gap/left-rect assertions intact.)

### Tests
- `render::amdgpu::compare_tests::live_compare_vulkan_window_and_surface_blur_backdrops` (verifies full Vulkan-vs-AMDGPU parity on `Normal` blur and padded `SurfaceBlurBackdrop`!).
- `render::vulkan::compare::vulkan_matches_gles_region_blur` and `render::vulkan::compare::vulkan_matches_gles_blur_and_keeps_later_textures_on_top`.
- `render::amdgpu::compare_tests::live_compare_vulkan_linear_blend_hdr_and_effects`.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::vulkan::compare render::amdgpu::compare_tests::live_compare_vulkan_window_and_surface_blur_backdrops render::amdgpu::compare_tests::live_compare_vulkan_linear_blend_hdr_and_effects
```

**Commit:** `Make Vulkan blur format-aware, padded, Normal-safe, and damage-gated`

---

## Phase M2b-P4 — Vulkan Regression Tests (Lifetimes, Async Drop, `DeviceLost`, Pools, SHM & Blur)

**Goal:** Pin every `M2b` Vulkan fix with focused unit and live-GPU regression tests so none can regress.

**Depends on:** `M2b-P3`.

**Edit:**
- `src/render/vulkan/mod.rs`
- `src/render/vulkan/draw.rs`

### Contracts & Steps

1. **Pure unit tests in `src/render/vulkan/draw.rs` (`mod tests`):**
   - `surviving_surface_blur_rects_pads_clamps_and_skips_disjoint_damage`:
     - Using `TestTarget::new(100, 100)`: verifies `region.bounds = (10, 10, 30, 30)` with `BlurVisualStyle { radius: 4, passes: 1 }` (`padding = 16`, so unclipped `(-6, -6)..(56, 56)`) and `blur_reference: Some((55, 50))` produces padded & clamped `bounds = (0, 0, 55, 50)`.
     - With frame damage `(80, 80, 10, 10)` disjoint from `region.rects`: returns `None` (proving pre-allocation skip).

2. **Live-GPU regression tests in `src/render/vulkan/mod.rs` (`mod tests`, using existing `vulkan_device() -> Option<(DrmFd, VulkanRenderer)>`, `setup() -> Option<Setup>`, `BlockedSyncFile` already imported at `mod.rs:522`, and `sync_file_ready` at `mod.rs:542`, auto-skipping cleanly if no Vulkan DRM device is available):**
   - `vulkan_explicit_linear_blend_with_blur_and_resize_succeeds` (`3-#1`, `3-#2`, `3-#3`, `3-#15`): uses `vulkan_device()`, opens a `BlockedSyncFile::open(&renderer.device)`, calls `renderer.wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))` (using existing `dup_fd` at `mod.rs:651`), renders explicit-sync `linear_blend: Some(TransferFunction::St2084Pq)` with a `WindowBlurBackdrop` onto a `16×16` offscreen target (guaranteeing frame 1 is still in flight!), then immediately renders onto a `24×16` offscreen target (forcing `ensure_blend_image(24, 16)` while frame 1's `BlendPass` & `16×16` `BlendImage` are live!), releases `blocked`, waits on both returned sync-file fences, calls `renderer.reap()`, and verifies clean completion.
   - `vulkan_ten_bit_scanout_blur_succeeds` (`3-#3`): uses `setup()`, queries `Xrgb2101010` render modifiers from `renderer.capabilities().render_formats` (skipping cleanly if `Xrgb2101010` is not supported on the host GPU/GBM), allocates a `16×16` `Xrgb2101010` scanout BO via GBM, imports as output target, renders a `WindowBlurBackdrop` onto it, and verifies `Ok`.
   - `vulkan_non_bpp_aligned_shm_stride_uploads_and_reads_back` (`3-#18`): uses `vulkan_device()`, imports a `3×2` `Argb8888` SHM buffer with stride `14` (not a multiple of 4), renders to a `3×2` offscreen target, reads back, and verifies every pixel matches the source rows exactly.
   - `vulkan_oversize_shm_upload_fails_before_image_creation` (`3-#10`): uses `vulkan_device()`, verifies `renderer.accepts_shm_format(DrmFourcc::Argb8888)` is `true` and `renderer.accepts_shm_format(DrmFourcc::Nv12)` is `false`; looks up `max = renderer.device.formats.shm_max[&vk::Format::B8G8R8A8_UNORM]` and (when `max.width <= 65_536`) passes `width = max.width as i32 + 1, height = 1, stride = (max.width as usize + 1) * 4` to `import_shm` and asserts `Err(RendererError::UploadFailed)` (rejected before `vkCreateImage`).
   - `vulkan_descriptor_pool_grows_past_initial_capacity` (`3-#12`): uses `vulkan_device()`, renders a single explicit-sync (`RenderSyncMode::ExplicitInFence`) frame containing `1100` small textured quads (> `1024` initial pool `max_sets`), waits on the returned fence via `renderer.wait_fence(fence)`, calls `renderer.reap()`, and asserts `Ok` (exercising both pool growth and multi-pool parking/destruction in `PendingFrame`).
   - `vulkan_async_target_drop_does_not_block_on_unsignaled_explicit_frame` (`3-#5`): uses `vulkan_device()`, opens `BlockedSyncFile::open(&renderer.device)`, calls `renderer.wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))`, renders an explicit-sync frame onto an `OffscreenImage` target, asserts `!sync_file_ready(&fence)`, immediately calls `drop(target)` and asserts `!sync_file_ready(&fence)` STILL holds (proving `Drop` did not block on `device_wait_idle`), then releases `blocked`, waits on `fence`, and calls `renderer.reap()`.
   - `vulkan_device_lost_latch_releases_pending_frames_and_rejects_calls` (`3-#14`): uses `vulkan_device()`, submits an explicit frame so `renderer.pending_frames.len() == 1`, waits on the returned `in_fence_fd` directly via `crate::sync::wait_sync_file_cpu(fence.as_fd()).expect("wait explicit frame")` (without calling `renderer.wait_fence`, so `renderer.pending_frames.len()` stays `1` while the GPU finishes cleanly before teardown!), calls `renderer.device.mark_device_lost("test loss")`, verifies `upload_rgba` / `create_offscreen_target` / `wait_acquire` return `Err(RendererError::DeviceLost)`, asserts `renderer.pending_frames.is_empty()`, and drops `renderer` cleanly without blocking.
   - `vulkan_import_sync_file_error_closes_fd_without_leaking` (`3-#7`): uses `vulkan_device()`, creates a pipe read fd (invalid as sync_file), calls `sync::import_sync_file(&renderer.device, pipe_fd)`, asserts `Err((_, returned_fd))`, verifies `returned_fd` is still a valid open fd via `nix::fcntl::fcntl(returned_fd.as_fd(), nix::fcntl::FcntlArg::F_GETFD).is_ok()` (proving Vulkan did not close it), and drops it so it closes cleanly.

### Done when
```bash
cargo fmt -- --check
cargo check --bins
cargo test
```

**Commit:** `Add Vulkan regression tests for lifetimes, DeviceLost, pools, blur, and SHM`
