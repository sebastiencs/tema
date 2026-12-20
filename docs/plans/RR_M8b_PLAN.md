# M8b Plan — Per-Frame GPU Resource Pooling Across GLES, Vulkan & AMDGPU

## Summary

This plan implements **Milestone M8b** (the final milestone of `RENDER_REVIEW_DESIGN.md`), eliminating per-frame GPU allocation and cloning churn across all three renderer backends with **100% disjoint, parallel backend phases**:
- **M8b-P1 (GLES):** Pool blur scratch `TextureFrameBuffer` triples per `(TextureBufferFormat, width, height)` on `GlesPrograms` (with safe context-current teardown and `DeviceLost` clear, `4-#9`), and eliminate per-batch `Vec<RenderItem>` / `TextureElement` / `DamageRegion` cloning and HDR `retarget_elements` full-scene cloning (`4-#15m`).
- **M8b-P2 (Vulkan):** Add a per-frame `UniformArena` backed by pooled UBO slabs (`3-#13`), pool `BlurScratch` image/framebuffer triples per `(vk::Format, width, height)` reusing `draw.active_render_pass()` (`3-#13`), and recycle completed `vk::DescriptorPool`, `vk::Fence`, and wait/export `vk::Semaphore` objects through `VulkanDevice` and `PendingFrame` (`3-#13`).
- **M8b-P3 (AMDGPU):** Add a per-frame `UboArena` backed by pooled `GpuBo` slabs (`3-#13`), pool `BlurScratchTriple`s per `(LinearColorFormat, width, height)` (`3-#13`), replace single-slot `blend_target: Option<BlendTarget>` with a keyed `BlendTargetPool` eliminating multi-output HDR resize thrash (`3-#2`), and pool IB `GpuBo`s and completion `SyncObj`s returned on frame completion (`3-#13`).

## Prerequisites

- Base commit: `render-review` @ `e9fc566` (includes `M1`–`M8a`, `3,173 + 30` tests green).
- Parallel worktrees cut directly from `render-review` (`e9fc566`):
  - `/home/sebastien/travaux/tema/.claude/worktrees/rr-m8b-gles` (branch `rr-m8b-gles`)
  - `/home/sebastien/travaux/tema/.claude/worktrees/rr-m8b-vulkan` (branch `rr-m8b-vulkan`)
  - `/home/sebastien/travaux/tema/.claude/worktrees/rr-m8b-amdgpu` (branch `rr-m8b-amdgpu`)
- Merge the three completed branches one at a time onto `rr-m8b` (or directly into `render-review` after full code review of all 3 phases), removing each temporary worktree after merging.

## Read First

- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/RENDER_REVIEW_DESIGN.md` (Section 6 Milestone M8b).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/3-vulkan.md` (`#2` AMDGPU `blend_target`, `#13` UBO/blur/pool/sync pooling).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/4-gles-gbm.md` (`#9` GLES blur pooling, `#15m` GLES per-batch cloning).
- GLES: `src/render/gles/{offscreen.rs, resources.rs, renderer.rs, pipeline.rs, smoke.rs}`.
- Vulkan: `src/render/vulkan/{allocator.rs, device.rs, sync.rs, pipeline.rs, effects.rs, draw.rs, mod.rs}`.
- AMDGPU: `src/render/amdgpu/{descriptors.rs, submit.rs, effects.rs, renderer.rs}`.

## What It Is, and What It Is Not

**What works when M8b is done:**
- **GLES (`4-#9`, `4-#15m`):** Repeated blurs at the same `(format, width, height)` reuse pooled `TextureFrameBuffer` triples (0 `glGenFramebuffers`/`glGenTextures` churn on steady frames, bounded LRU cap `16`, cleared on `DeviceLost` and `EglContext::drop`); contiguous texture batches iterate `&[FrameElement]` without cloning `RenderItem` or allocating `Vec<RenderItem>`; HDR linear-blend computes `retarget_color` on the stack without `retarget_elements` scene cloning; border/shadow/blur/dim/blend-copy paths avoid per-item `DamageRegion::clone()` and `Rc<ColorTransform>` allocations.
- **Vulkan (`3-#13`):** Steady-state composited frames allocate 0 per-quad `AllocatedBuffer`s (using pooled 64 KiB UBO arena slabs aligned to `min_uniform_buffer_offset_alignment`), 0 per-blur `OffscreenImage`/`vk::RenderPass` objects (using pooled `BlurScratch` triples sharing `draw.active_render_pass()`), and recycle completed `vk::DescriptorPool`, `vk::Fence`, and `vk::Semaphore` handles on frame completion while preserving safe drop ordering and `DeviceLost` teardown.
- **AMDGPU (`3-#13`, `3-#2`):** Steady-state frames allocate 0 per-quad UBO `GpuBo`s (using pooled 64 KiB `UboArena` slabs), 0 per-blur VRAM scratch BOs (using pooled `BlurScratchTriple`s), 0 per-submit IB `GpuBo`s or completion `SyncObj`s (using recycled pools), and multi-output HDR outputs of differing sizes keep distinct cached `BlendTarget`s in `BlendTargetPool` with zero resize thrashing or in-flight aliasing.

**What is out of scope:**
- All other `RENDER_REVIEW` items are already merged in `M1`–`M8a`.
- Structural DRM module split (deferred per D2).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D4** | Apply shared renderer pooling optimizations uniformly across GLES, Vulkan, and AMDGPU. |
| **D15** | GLES pooled `TextureFrameBuffer`s drop while the owning EGL context is current (`GlesPrograms::destroy_gl` inside `EglContext::drop` and `clear_caches` on `DeviceLost`). |

## Versions

No new dependencies.

## Phase Dependency Graph

```text
                       render-review @ e9fc566
          ┌───────────────────────┼───────────────────────┐
          ▼                       ▼                       ▼
   M8b-P1 (GLES)           M8b-P2 (Vulkan)         M8b-P3 (AMDGPU)
   gles/{offscreen,        vulkan/{allocator,      amdgpu/{descriptors,
    resources, renderer,    device, sync,           submit, effects,
    pipeline, smoke}.rs     pipeline, effects,      renderer}.rs
                            draw, mod}.rs
                     [ALL 3 PARALLEL — 100% disjoint Edit lists]
```

---

## Phase M8b-P1 [PARALLEL] — GLES Blur Scratch Pooling & Zero-Clone Batching

**Goal:** Pool GLES blur `TextureFrameBuffer` triples per `(TextureBufferFormat, width, height)` and eliminate per-batch `RenderItem`, `DamageRegion`, and HDR `retarget_elements` cloning in `src/render/gles/pipeline.rs`.

**Edit (100% disjoint from P2 and P3):**
- `src/render/gles/offscreen.rs`
- `src/render/gles/resources.rs`
- `src/render/gles/renderer.rs`
- `src/render/gles/pipeline.rs`
- `src/render/gles/smoke.rs`

**Contracts:**

```rust
// src/render/gles/offscreen.rs — add `Hash` derive to TextureBufferFormat:
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum TextureBufferFormat { ... }

// src/render/gles/resources.rs:
pub(super) const MAX_GLES_BLUR_POOL_ENTRIES: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct BlurScratchKey {
    pub(super) format: super::offscreen::TextureBufferFormat,
    pub(super) width: i32,
    pub(super) height: i32,
}

#[derive(Debug)]
pub(super) struct BlurScratchTriple {
    pub(super) input: super::offscreen::TextureFrameBuffer,
    pub(super) scratch_a: super::offscreen::TextureFrameBuffer,
    pub(super) scratch_b: super::offscreen::TextureFrameBuffer,
}

// On GlesPrograms:
pub(super) blur_targets: RefCell<crate::render::BoundedLruCache<BlurScratchKey, BlurScratchTriple>>,
// Helpers on GlesPrograms:
pub(super) fn take_blur_scratch(&self, key: BlurScratchKey) -> Option<BlurScratchTriple>
pub(super) fn return_blur_scratch(&self, key: BlurScratchKey, triple: BlurScratchTriple)
pub(super) fn clear_blur_targets(&self)
```

```rust
// src/render/gles/pipeline.rs — zero-clone borrowed draw descriptor for texture passes:
struct TextureDrawRef<'a> {
    texture: &'a dyn crate::render::Texture,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    tex_transform: Mat3,
    /// `None` means the draw is clipped only by `frame_damage ∩ output_bounds ∩ item_bounds`
    /// (used for synthetic blend-copy, blur, and dim draws with zero `DamageRegion` clone).
    item_damage: Option<&'a DamageRegion>,
    blend: bool,
    alpha: u8,
    alpha_multiplier: u32,
    color: Option<crate::color::ColorTransform>,
    alpha_mode: u32,
    yuv: Option<crate::color::YuvConversion>,
    mask: crate::render::TextureMask,
}
```

**Steps:**
1. **`src/render/gles/offscreen.rs`:**
   - Add `Hash` to `#[derive(...)]` on `TextureBufferFormat` (`offscreen.rs:10`).
2. **`src/render/gles/resources.rs` & `src/render/gles/renderer.rs` (`4-#9`):**
   - Add `MAX_GLES_BLUR_POOL_ENTRIES`, `BlurScratchKey`, `BlurScratchTriple`, and `blur_targets: RefCell<BoundedLruCache<BlurScratchKey, BlurScratchTriple>>` to `GlesPrograms`.
   - Implement `take_blur_scratch`, `return_blur_scratch`, and `clear_blur_targets` on `GlesPrograms`.
   - In `GlesPrograms::destroy_gl()` (`resources.rs:318–334`): call `self.clear_blur_targets();` while the owning EGL context is current (inside `EglContext::drop`).
   - In `GlesRenderer::clear_caches(&mut self)` (`renderer.rs:88–91`): also call `self.context.programs.clear_blur_targets();` so `DeviceLost` drops cached blur FBOs immediately.
3. **`src/render/gles/pipeline.rs` (`4-#9` blur pooling):**
   - Keep `self.build_blurred_backdrop(...)` name and `gl::CopyTexSubImage2D(` / `framebuffer_rect_for_target(target_height, blur_bounds, output_transform)` intact (required by source-inspection test `blur_backdrop_is_built_from_in_stream_framebuffer_snapshot` at `pipeline.rs:1998`).
   - Change `build_blurred_backdrop` (`pipeline.rs:869–917`) to return `Option<(BlurScratchKey, BlurScratchTriple, RectI)>`:
     - Build `let key = BlurScratchKey { format: self.blur_format, width: blur_bounds.width, height: blur_bounds.height };`.
     - Check out `let mut triple = match self.programs.take_blur_scratch(key) { Some(triple) => triple, None => BlurScratchTriple { input: self.allocate_blur_buffer(...)?, scratch_a: self.allocate_blur_buffer(...)?, scratch_b: self.allocate_blur_buffer(...)? } };`.
     - Run `gl::CopyTexSubImage2D` into `triple.input.texture` (using `triple.input.texture` directly; if `CopyTexSubImage2D` reports a GL error, drop `triple` rather than returning a potentially invalid FBO to the pool, and return `None`).
     - Run `self.blur_texture(triple.input.texture, &mut triple.scratch_a, &mut triple.scratch_b, ...)` (so `triple.scratch_a` holds the final blurred result after `blur_texture`'s swap).
     - Return `Some((key, triple, blur_bounds))`.
   - At BOTH call sites (`WindowBlurBackdrop` at `:1166`, `SurfaceBlurBackdrop` at `:1290`): construct a stack `let borrowed = self.borrowed_texture(triple.scratch_a.texture);` (see step 4), pass `&borrowed` during `render_texture_draw_items`, then call `self.programs.return_blur_scratch(key, triple)` immediately afterward!
4. **`src/render/gles/pipeline.rs` (`4-#15m` zero-clone batching, damage & HDR retargeting):**
   - Change private `GlesDraw::borrowed_texture(&self, name: gl::Uint) -> GlTexture` (`pipeline.rs:475`) to return `GlTexture` by value on the stack instead of `Rc<dyn Texture>` (eliminating heap `Rc` allocations at `:337`, `:1177`, `:1295`; `&borrowed` coerces directly to `&dyn Texture` for `TextureDrawRef`).
   - Replace `render_texture_elements_to_target` (`pipeline.rs:489`, which has 0 external or test callers) with `render_texture_draw_items<'b>(&self, framebuffer_object: gl::GLuint, target_width: i32, target_height: i32, items: impl IntoIterator<Item = TextureDrawRef<'b>>, projection: Mat3, damage: &DamageRegion, output_transform: OutputPresentationTransform)` and remove the now-unused `RenderItem` and `TextureSource` imports from `pipeline.rs:20, 27`:
     - Bind `let Some(output_bounds) = RectI::new(0, 0, target_width, target_height) else { return; };` and `let mut items = items.into_iter().peekable(); if items.peek().is_none() { return; }` before setting up GL state, so empty iterators or invalid target dimensions return early just like before.
     - For damage clipping of each `TextureDrawRef` **BEFORE** calling `gl_texture_binding`, compiling variant shaders, or uploading uniforms (`pipeline.rs:536–538`):
       - When `item.item_damage` is `None`: first check `if !damage.rects().iter().any(|r| r.intersection(output_bounds).and_then(|r| r.intersection(item_bounds)).is_some()) { continue; }`; then draw using the same zero-alloc stack iterator `damage.rects().iter().filter_map(|r| r.intersection(output_bounds)?.intersection(item_bounds))`.
       - When `item.item_damage` is `Some(d)` and `d.is_empty()`: `continue` immediately (preserving `4-#11` occluded-item skip!).
       - When `item.item_damage` is `Some(d)` with `d.rects().len() == 1`: let `item_rect = d.rects()[0];`; first check `if !damage.rects().iter().any(|r| r.intersection(output_bounds).and_then(|r| r.intersection(item_bounds)).and_then(|r| r.intersection(item_rect)).is_some()) { continue; }`; then draw using that same zero-alloc stack iterator (ZERO `DamageRegion` clone for the 99% single-rect case!).
       - When `item.item_damage` is `Some(d)` with `d.rects().len() > 1`: compute `let clipped_damage = crate::render::clipped_element_damage(damage, Some(output_bounds), item_bounds, d); if clipped_damage.is_empty() { continue; }`.
   - In `render_frame_elements_to_target` (`pipeline.rs:1115–1130`):
     - Do **NOT** allocate `let mut batch: Vec<RenderItem> = Vec::new()` or clone `element.clone()`!
     - Find the contiguous slice `elements[index..batch_end]` of `FrameElement::Texture`, and pass an iterator yielding `TextureDrawRef` directly into `render_texture_draw_items`, computing `color = match self.linear_blend { Some(output_tf) => crate::render::blend::retarget_color(element.color.as_deref().copied(), output_tf), None => element.color.as_deref().copied() }` on the stack (ZERO `Rc<ColorTransform>` allocation and ZERO `TextureElement` clone!).
   - In `render_linear_blend` (`pipeline.rs:315–365`):
     - Remove `let elements = crate::render::blend::retarget_elements(&recipe.elements, output_tf);` — pass `&recipe.elements` directly to `draw(Some(output_tf), TextureBufferFormat::Rgba16f, false).render_frame_elements_to_target(...)`!
     - Because `WindowBlurBackdrop`, `SurfaceBlurBackdrop`, and `DimOverlay` construct `TextureDrawRef` directly with `color: None` (bypassing `self.linear_blend` texture retargeting), they stay 100% bit-exact with `retarget_elements` (which only retargeted `FrameElement::Texture`).
     - Replace the synthetic `copy = RenderItem { damage: blend_damage.clone(), color: Some(Rc::new(encode_from_linear(output_tf))), ... }` (`pipeline.rs:338–364`) with a stack `let copy_texture = copy_draw.borrowed_texture(blend_texture);` and `std::iter::once(TextureDrawRef { texture: &copy_texture, ..., item_damage: None, color: Some(crate::render::blend::encode_from_linear(output_tf)), ... })`!
   - In `WindowBlurBackdrop` (`:1156`) and `SurfaceBlurBackdrop` (`:1269`): replace `crate::render::clipped_element_damage(damage, Some(target_bounds), rect, &DamageRegion::from_rect(rect)).is_empty()` with zero-alloc `!damage.rects().iter().any(|d| d.intersection(target_bounds).and_then(|r| r.intersection(rect)).is_some())`.
   - Replace synthetic `RenderItem` + `damage.clone()` in `WindowBlurBackdrop` (`:1174`), `SurfaceBlurBackdrop` (`:1296`), and `DimOverlay` (`:1331`) with `TextureDrawRef` using `item_damage: None` for all three (`SurfaceBlurBackdrop` maps `&surviving` directly to an iterator of `TextureDrawRef { texture: &blurred_texture, x: rect.x, y: rect.y, width: rect.width, height: rect.height, item_damage: None, ... }` without collecting a `Vec<RenderItem>`, since `item_bounds` already equals `rect`!).
   - In `render_border_element_to_target` (`:1393`) and `render_shadow_element_to_target` (`:1508`): replace `let mut clipped_damage = damage.clone(); ...` with zero-alloc iteration over `damage.rects().iter().filter_map(|r| r.intersection(output_bounds)?.intersection(bounds))` (checking `.any(...)` first before binding GL state!).
5. **`src/render/gles/smoke.rs`:**
   - Add a GPU smoke test (gracefully skipping if no headless EGL/GBM node) verifying two consecutive blurred frames reuse the pooled `BlurScratchTriple` (pool length == 1 after frame 1 and stays 1 after frame 2, rendered pixels identical), and `clear_blur_targets` empties the pool cleanly.

**Tests:**
- `src/render/gles/resources.rs`: `blur_scratch_key_distinguishes_format_and_dimensions` (verifies `BlurScratchKey` equality/hashing across `Rgba8`/`Rgb10A2`/`Rgba16f` and sizes).
- `src/render/gles/smoke.rs`: `gles_blur_pool_reuses_scratch_targets_and_renders_identically`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- render::gles`

**Commit:** `Pool GLES blur scratch targets and eliminate per-batch element, damage, and HDR cloning`

---

## Phase M8b-P2 [PARALLEL] — Vulkan UBO Arena, Blur Scratch Pool & Descriptor/Sync Pooling

**Goal:** Replace per-quad Vulkan UBO allocations with a pooled bump arena, pool `BlurScratch` targets sharing `draw.active_render_pass()`, and recycle completed descriptor pools, fences, and semaphores.

**Edit (100% disjoint from P1 and P3):**
- `src/render/vulkan/allocator.rs`
- `src/render/vulkan/device.rs`
- `src/render/vulkan/sync.rs`
- `src/render/vulkan/pipeline.rs`
- `src/render/vulkan/effects.rs`
- `src/render/vulkan/draw.rs`
- `src/render/vulkan/mod.rs`

**Contracts:**

```rust
// src/render/vulkan/allocator.rs — add size field & getter on AllocatedBuffer:
impl AllocatedBuffer {
    pub(super) fn size(&self) -> u64 { self.size }
}

// src/render/vulkan/device.rs:
pub(super) const MAX_FREE_FENCES: usize = 16;
pub(super) const MAX_FREE_WAIT_SEMAPHORES: usize = 32;
pub(super) const MAX_FREE_EXPORT_SEMAPHORES: usize = 16;
pub(super) const MAX_FREE_DESCRIPTOR_POOLS: usize = 16;

// New field on VulkanDevice:
pub(super) min_uniform_buffer_offset_alignment: u64,
free_fences: RefCell<Vec<vk::Fence>>,
free_wait_semaphores: RefCell<Vec<vk::Semaphore>>,
free_export_semaphores: RefCell<Vec<vk::Semaphore>>,
free_descriptor_pools: RefCell<Vec<vk::DescriptorPool>>,

// Helpers on VulkanDevice:
pub(super) fn checkout_fence(&self) -> Result<vk::Fence, String>
pub(super) fn recycle_fence(&self, fence: vk::Fence)
pub(super) fn checkout_wait_semaphore(&self) -> Result<vk::Semaphore, String>
pub(super) fn recycle_wait_semaphore(&self, semaphore: vk::Semaphore)
pub(super) fn checkout_export_semaphore(&self) -> Result<vk::Semaphore, String>
pub(super) fn recycle_export_semaphore(&self, semaphore: vk::Semaphore)
pub(super) fn checkout_descriptor_pool(&self, create: impl FnOnce() -> Result<vk::DescriptorPool, String>) -> Result<vk::DescriptorPool, String>
pub(super) fn recycle_descriptor_pool(&self, pool: vk::DescriptorPool)
pub(super) fn clear_free_pools(&self)
#[cfg(test)]
pub(super) fn free_fences_len(&self) -> usize
#[cfg(test)]
pub(super) fn free_export_semaphores_len(&self) -> usize
#[cfg(test)]
pub(super) fn free_descriptor_pools_len(&self) -> usize

// Updated PendingFrame (splits wait vs export signal semaphore + carries recyclable frame resources):
pub(super) struct PendingFrame {
    device: Rc<VulkanDevice>,
    resources: Option<Box<dyn Any>>,
    recyclable: Option<Box<dyn Any>>,
    fence: vk::Fence,
    fence_completed: Cell<bool>,
    wait_semaphores: Vec<vk::Semaphore>,
    signal_semaphore: Option<vk::Semaphore>,
    descriptor_pools: Vec<vk::DescriptorPool>,
    command: vk::CommandBuffer,
}
impl PendingFrame {
    pub(super) fn take_recyclable(&mut self) -> Option<Box<dyn Any>> { self.recyclable.take() }
}
```

```rust
// src/render/vulkan/pipeline.rs:
pub(super) const UBO_SLAB_BYTES: u64 = 64 * 1024;
pub(super) const MAX_FREE_UBO_SLABS: usize = 16;
pub(super) const MAX_BLUR_POOL_ENTRIES: usize = 16;

pub(super) type BlurScratchKey = (vk::Format, u32, u32);

pub(super) struct FrameRecycle {
    pub(super) ubo_buffers: Vec<super::allocator::AllocatedBuffer>,
    pub(super) blur_scratches: Vec<super::effects::BlurScratch>,
}

// Pure alignment helper (unit-testable without Vulkan device):
pub(super) fn align_ubo_offset(cursor: usize, alignment: u64) -> Option<usize>

// Per-frame bump arena writing into CPU Vec<u8> slabs, flushed once per slab right before submit:
pub(super) struct UniformArena {
    alignment: u64,
    slabs: Vec<(super::allocator::AllocatedBuffer, Vec<u8>)>,
}
impl UniformArena {
    pub(super) fn new(alignment: u64) -> Self
    pub(super) fn alloc_bytes(&mut self, draw: &mut DrawState, bytes: &[u8]) -> Result<(vk::Buffer, u64, u64), RendererError>
    pub(super) fn flush(&self) -> Result<(), String>
    pub(super) fn into_buffers(self) -> Vec<super::allocator::AllocatedBuffer>
}
// Test-only inspection getters on DrawState:
#[cfg(test)]
pub(super) fn free_ubo_slabs_len(&self) -> usize
#[cfg(test)]
pub(super) fn blur_pool_len(&self) -> usize
```

```rust
// src/render/vulkan/effects.rs (`BlurImage` stays private; only `key` is `pub(super)`):
pub(super) struct BlurScratch {
    pub(super) key: super::pipeline::BlurScratchKey,
    input: BlurImage,
    scratch_a: BlurImage,
    scratch_b: BlurImage,
}
```

**Steps:**
1. **`src/render/vulkan/allocator.rs`:**
   - Store `size: u64` on `AllocatedBuffer` (`allocator.rs:73`) and add `pub(super) fn size(&self) -> u64 { self.size }`.
2. **`src/render/vulkan/device.rs` & `src/render/vulkan/sync.rs` (descriptor pool, fence, semaphore pooling):**
   - In `VulkanDevice::open` (`device.rs:207–272`): query `let properties = unsafe { instance.instance.get_physical_device_properties(physical) };` (or return `vk::PhysicalDeviceProperties` from `require_api_version` at `device.rs:867`) and store `min_uniform_buffer_offset_alignment: properties.limits.min_uniform_buffer_offset_alignment.max(1)`.
   - Initialize `free_fences`, `free_wait_semaphores`, `free_export_semaphores`, `free_descriptor_pools` on `VulkanDevice`, and add `#[cfg(test)]` getters `free_fences_len`, `free_export_semaphores_len`, `free_descriptor_pools_len`.
   - Implement `checkout_*`, `recycle_*`, and `clear_free_pools`:
     - `recycle_fence`: if `!self.is_lost() && self.free_fences.borrow().len() < MAX_FREE_FENCES`, call `vkResetFences(&[fence])`; on `Ok(())`, push to `free_fences`; on `Err(error)`, call `self.note_vk_error(error)` and destroy `fence`; otherwise destroy `fence`.
     - `recycle_wait_semaphore` / `recycle_export_semaphore`: if `!self.is_lost() && len < cap`, push; else destroy.
     - `recycle_descriptor_pool`: ignore null; if `!self.is_lost() && len < MAX_FREE_DESCRIPTOR_POOLS`, call `reset_descriptor_pool(pool, empty())`; on `Ok(())`, push to `free_descriptor_pools`; on `Err(error)`, call `self.note_vk_error(error)` and destroy `pool`; otherwise destroy `pool`.
     - `clear_free_pools`: destroy all handles in all 4 `free_*` lists. Call `clear_free_pools()` in `VulkanDevice::drop` (`device.rs:180–204`) alongside `orphaned_*` destruction!
   - Update `record_submit` / `submit_rendered` / `wait_fence_and_recycle` (`device.rs`):
     - Check out `fence` via `self.checkout_fence()`, and for explicit submits check out `signal` via `self.checkout_export_semaphore()`.
     - In `wait_fence_and_recycle` (blocking submits): when `wait_for_fences` returns `Ok(())`, recycle `fence` via `self.recycle_fence(fence)` (instead of destroying). On timeout / error / lost, orphan or destroy as before.
     - In `finish_blocked`: destroy `signal` (do NOT recycle on `export_sync_fd` `Ok(None)` or `Err`, since payload state may still be signaled).
   - Update `PendingFrame` (`device.rs:65–140`) & `DetachedSubmit::into_frame` (`device.rs:154`):
     - Split `semaphores` into `wait_semaphores: Vec<vk::Semaphore>` and `signal_semaphore: Option<vk::Semaphore>`, and add `recyclable: Option<Box<dyn Any>>`.
     - In `PendingFrame::drop`: drop `self.resources.take()` and `self.recyclable.take()` first; then determine completion explicitly:
       ```rust
       let completed = if self.fence_completed.get() {
           true
       } else {
           match unsafe { self.device.device.get_fence_status(self.fence) } {
               Ok(true) => true,
               Err(vk::Result::ERROR_DEVICE_LOST) => {
                   self.device.note_vk_error(vk::Result::ERROR_DEVICE_LOST);
                   true
               }
               Ok(false) | Err(_) => false,
           }
       };
       ```
       Calling `note_vk_error(ERROR_DEVICE_LOST)` ensures that even if `PendingFrame::drop` is the first caller to observe `ERROR_DEVICE_LOST`, `self.device.is_lost()` becomes `true` and it ALWAYS takes the destroy path (never recycling handles into a lost device!).
     - If `completed`:
       - If `!self.device.is_lost()`: recycle `self.fence` via `recycle_fence`, every `s` in `wait_semaphores` via `recycle_wait_semaphore`, `signal_semaphore` via `recycle_export_semaphore`, every `pool` in `descriptor_pools` via `recycle_descriptor_pool`, and `command` via `recycle_command`.
       - Else (`device.is_lost()`): destroy `fence`, `wait_semaphores`, `signal_semaphore`, `descriptor_pools` (never push into free pools on a lost device!).
     - If `!completed`: orphan `fence`, `wait_semaphores`, `signal_semaphore`, `descriptor_pools` as before (never recycle in-flight handles!).
   - Update `sync::import_sync_file` (`sync.rs:118–146`): use `device.checkout_wait_semaphore()` instead of `create_semaphore` directly. On `import_semaphore_fd` error, destroy the semaphore (do not recycle).
   - Add `pub(super) fn recycle_into(mut self, device: &VulkanDevice)` on `OwnedSemaphores` in `src/render/vulkan/sync.rs` (where `OwnedSemaphores` and private `handles` live at `sync.rs:78–101`): drain `self.handles` into `device.recycle_wait_semaphore(sem)`. Call `waits.recycle_into(device)` on `RenderedSubmit::Blocked` completion when `!device.is_lost()`. (Unsubmitted `OwnedSemaphores` / `StashedSemaphore` still destroy on `Drop`.)
3. **`src/render/vulkan/pipeline.rs` (`UniformArena`, `BlurScratch` pool, descriptor pool checkout):**
   - Add `free_ubo_buffers: Vec<AllocatedBuffer>` and `blur_pool: HashMap<BlurScratchKey, Vec<BlurScratch>>` + `blur_pool_count: usize` to `DrawState`, plus `#[cfg(test)]` getters `free_ubo_slabs_len` and `blur_pool_len`.
   - Add `take_ubo_slab(&mut self, min_bytes: u64) -> Result<AllocatedBuffer, String>` (pops a recycled slab with `buf.size() >= min_bytes` or allocates `AllocatedBuffer::create(&self.device, min_bytes.max(UBO_SLAB_BYTES), UNIFORM_BUFFER, UPLOAD | TRANSIENT)`).
   - Add `take_blur_scratch(&mut self, key: BlurScratchKey) -> Option<BlurScratch>` (pops from `blur_pool.get_mut(&key)`, removes the key from `blur_pool` if its `Vec` becomes empty, and decrements `blur_pool_count`) and `recycle_frame(&mut self, recycle: FrameRecycle)`:
     - Returns `ubo_buffers` while `self.free_ubo_buffers.len() < MAX_FREE_UBO_SLABS` (dropping any excess).
     - For each `scratch` in `recycle.blur_scratches`: while `self.blur_pool_count >= MAX_BLUR_POOL_ENTRIES`, evict one existing entry from `blur_pool` (removing its key if that bucket becomes empty) and decrement `blur_pool_count`; then push `scratch` under `scratch.key` and increment `blur_pool_count` (ensuring newly-used sizes replace stale sizes instead of thrashing when the pool is full!).
   - Add `clear_pools(&mut self)` clearing `blur_pool` (resetting `blur_pool_count = 0`) and `free_ubo_buffers`. Call `self.clear_pools()` at the very top of `DrawState::drop` (`pipeline.rs:401`, right alongside `self.blend_images.clear()`, strictly BEFORE destroying `self.render_pass` and `self.extra`!).
   - Update `DrawState::reset_descriptors` (`pipeline.rs:372–389`) and `allocate_set_for` (`pipeline.rs:297–330`) to obtain pools via `self.device.checkout_descriptor_pool(|| descriptor_pool(&self.device))` and return extra pools via `self.device.recycle_descriptor_pool(pool)`.
   - Implement `align_ubo_offset` and `UniformArena` (`alloc_bytes` using `&draw.device`, `flush` guarding `if !bytes.is_empty()` before `buffer.write(bytes)` to avoid `vkMapMemory(size = 0)`, and `into_buffers`).
4. **`src/render/vulkan/effects.rs` (pooled `BlurScratch` + shared `render_pass` + `UniformArena`):**
   - Update `BlurImage::new` (`effects.rs:60–131`) to accept `render_pass: Option<vk::RenderPass>` (instead of calling `resources::color_render_pass`). Store `render_pass: vk::RenderPass` (non-owning!) in `BlurRender`; in `Drop for BlurImage`, destroy `framebuffer`, `view`, `image` — do **NOT** destroy `render_pass`!
   - Wrap the 3 `BlurImage`s in `BlurScratch { key, input, scratch_a, scratch_b }`.
   - Update `BlurJob` to own `scratch: Option<BlurScratch>` (with `pub(super) fn take_scratch(&mut self) -> Option<BlurScratch> { self.scratch.take() }`) and remove `_uniform: AllocatedBuffer` from `BlurPass` (`effects.rs:42`).
   - Update `BlurJob::new` to take `arena: &mut UniformArena`, check out `BlurScratch` from `draw.take_blur_scratch((format, w, h))` (or allocate 3 `BlurImage`s using `Some(draw.active_render_pass())` for `scratch_a`/`scratch_b`), and allocate each pass's `BlurUniforms` from `arena.alloc_bytes(draw, ...)` passing `(buffer, offset, range)` to `write_blur_set`!
   - Remove the now-dead `uniform_buffer` helper in `effects.rs:486` and any unused `AllocatedBuffer` import.
5. **`src/render/vulkan/draw.rs` & `src/render/vulkan/mod.rs`:**
   - Remove `_uniform: AllocatedBuffer` from `QuadDraw` (`draw.rs:95`), remove the now-dead `uniform_buffer` helper (`draw.rs:1147`), and clean up unused imports (`AllocatedBuffer`, `UsageFlags`, etc.).
   - Create `let mut ubo_arena = UniformArena::new(device.min_uniform_buffer_offset_alignment);` at the start of `draw::paint` (`draw.rs:477`), bind `let mut blend_pass = prepare_linear_pass(...)` (`draw.rs:508`), and thread `&mut ubo_arena` through `prepare_linear_pass`, `prepare_blend_copy`, `append_elements`, `prepare_texture`, `prepare_sampled`, `prepare_effect`, `prepare_border`, `prepare_shadow`, `prepare_dim`, `prepare_blur`, `prepare_surface_blur`, `blur_framebuffer_rect`, `blur_quad`, `solid_quad`, and `BlurJob::new`.
   - Update `write_set` (`draw.rs:982`) and `solid_quad` (`draw.rs:1578`) to take `(buffer: vk::Buffer, offset: u64, range: u64)` in `vk::DescriptorBufferInfo`.
   - Call `ubo_arena.flush().map_err(|e| { log::error!("{e}"); device.map_error(RendererError::RenderFailed) })?;` right after `if blend_pass.is_none() { append_elements(...)?; }` (`draw.rs:530`), strictly **BEFORE** `implicit_read_waits` (`draw.rs:540`) and `std::mem::take(pending_shm_uploads)` (`draw.rs:545`), so a flush error never silently drops deferred SHM uploads!
   - After `submit_rendered` succeeds:
     - Extract `let mut blur_scratches = Vec::new();` from `ops` and `blend_pass` (`collect_blur_scratches(&mut ops, &mut blend_pass, &mut blur_scratches)`), and `let ubo_buffers = ubo_arena.into_buffers();`, forming `let recycle = FrameRecycle { ubo_buffers, blur_scratches };`.
     - On `RenderedSubmit::Blocked`: `if !device.is_lost() { waits.recycle_into(device); draw.recycle_frame(recycle); }` and return `Ok(RenderCompletion::blocking_fallback())`.
     - On `RenderedSubmit::Explicit(detached)`: pass `Some(Box::new(recycle))` as `recyclable` into `detached.into_frame(...)`.
   - In `VulkanRenderer::reap()` (`mod.rs:141–156`):
     - If `self.device.is_lost()`: clear `pending_frames`, `pending_acquires`, `clear_caches()`, `self.draw.clear_pools()`, `self.device.clear_free_pools()`.
     - Otherwise drain `self.pending_frames`: for each `mut frame`, if `frame.signaled()`: if `!self.device.is_lost()`, extract `frame.take_recyclable().and_then(|b| b.downcast::<FrameRecycle>().ok())` and pass `*recycle` to `self.draw.recycle_frame(*recycle)`, then drop `frame` (recycling fence/semaphores/descriptor pools/command into `self.device`); else push `frame` back to `pending`. After loop, if `self.device.is_lost()`, clear remaining `pending`, `pending_acquires`, `clear_caches()`, `self.draw.clear_pools()`, `self.device.clear_free_pools()`.
   - In `VulkanRenderer::drop` (`mod.rs:67–110`): clear `pending_frames`, `pending_acquires`, `clear_caches()`, `self.draw.clear_pools()`, `self.device.clear_free_pools()` before `DrawState` drops.

**Tests:**
- `src/render/vulkan/pipeline.rs`:
  - `align_ubo_offset_rounds_up_to_device_alignment_and_rejects_overflow`: verifies alignment for 1, 16, 64, 256 bytes and overflow rejection.
- `src/render/vulkan/mod.rs`:
  - `vulkan_pools_recycle_ubo_blur_descriptors_and_sync_across_frames`: headless GPU test (skips cleanly if no Vulkan device) rendering 3 explicit-sync frames with textured quads + window blur, waiting & reaping between frames, asserting pooled UBO slab, blur scratch, fence, export semaphore, and descriptor pool counts are populated after reap and rendered pixels match across frames (and remain leak/crash-free on renderer drop).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- render::vulkan`

**Commit:** `Pool Vulkan UBO slabs, blur scratch targets, descriptor pools, fences, and semaphores`

---

## Phase M8b-P3 [PARALLEL] — AMDGPU UBO Arena, Blur/BlendTarget/IB/SyncObj Pooling

**Goal:** Eliminate per-quad UBO allocations, per-blur VRAM scratch allocations, multi-output HDR `BlendTarget` resize thrashing, and per-submit IB BO / `SyncObj` churn in the AMDGPU backend.

**Edit (100% disjoint from P1 and P2):**
- `src/render/amdgpu/descriptors.rs`
- `src/render/amdgpu/submit.rs`
- `src/render/amdgpu/effects.rs`
- `src/render/amdgpu/renderer.rs`

**Contracts:**

```rust
// src/render/amdgpu/descriptors.rs — add `Hash` derive to LinearColorFormat:
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LinearColorFormat { ... }

// src/render/amdgpu/submit.rs:
pub const MAX_FREE_SYNCOBJS: usize = 16;

// Updated PendingFrame:
pub struct PendingFrame {
    completion: Option<SyncObj>,
    resources: Option<Box<dyn Any>>,
    skip_wait_on_drop: bool,
}
impl PendingFrame {
    /// Consume a frame whose completion fence is ALREADY known signaled (`Signaled` or `wait_cpu_typed == Ok(())`).
    /// Disables Drop wait and hands back `(completion, resources)` for pooling.
    pub fn into_completed(mut self) -> (Option<SyncObj>, Option<Box<dyn Any>>) {
        self.skip_wait_on_drop = true;
        (self.completion.take(), self.resources.take())
    }
}

// On QueueSubmitter (stores `device: Rc<AmdGpuDevice>` alongside `inner` and `free_syncobjs: Vec<SyncObj>`):
// Existing `submit_typed` checks out a recycled SyncObj via `checkout_syncobj`, resets it (falling back to `SyncObj::new`), and passes it to `UserqSubmitter::submit_typed` / `CsSubmitter::submit_typed`.
pub fn submit_typed(&mut self, request: &SubmitRequest<'_>, retained: Box<dyn Any>) -> Result<PendingFrame, SubmitError>
pub fn recycle_syncobj(&mut self, syncobj: SyncObj)
pub fn clear_syncobj_pool(&mut self)
#[cfg(test)]
pub fn free_syncobjs_len(&self) -> usize
```

```rust
// src/render/amdgpu/effects.rs:
pub(super) const UBO_SLAB_BYTES: u64 = 64 * 1024;
pub(super) const UBO_ALIGN_BYTES: u64 = 64;
pub(super) const MAX_FREE_UBO_SLABS: usize = 16;
pub(super) const MAX_BLUR_SCRATCH_POOL: usize = 16;

pub(super) fn align_ubo_cursor(cursor: usize) -> Option<usize>

pub(super) struct UboArena {
    slabs: Vec<(GpuBo, u64, usize)>, // (bo, base_va, cursor)
}
impl UboArena {
    pub(super) fn new() -> Self
    pub(super) fn is_empty(&self) -> bool
    pub(super) fn alloc_bytes(&mut self, device: &Rc<AmdGpuDevice>, pool: &mut Vec<GpuBo>, bytes: &[u8], label: &str) -> Result<u64, RendererError>
    pub(super) fn into_slabs(self) -> Vec<GpuBo>
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct BlurScratchKey {
    pub(super) format: LinearColorFormat,
    pub(super) width: u32,
    pub(super) height: u32,
}

// `BlurScratchTarget` stays private in `effects.rs`; only `key` is `pub(super)`:
pub(super) struct BlurScratchTriple {
    pub(super) key: BlurScratchKey,
    input: BlurScratchTarget,
    scratch_a: BlurScratchTarget,
    scratch_b: BlurScratchTarget,
}

// Generic bounded keyed pool (used for both BlurScratchPool and BlendTargetPool, and unit-testable without GPU BOs):
pub(super) struct BoundedKeyedPool<K, V> {
    entries: HashMap<K, Vec<V>>,
    total: usize,
    cap: usize,
}
impl<K: Eq + Hash, V> BoundedKeyedPool<K, V> {
    pub(super) fn new(cap: usize) -> Self
    pub(super) fn take(&mut self, key: &K) -> Option<V>
    pub(super) fn put(&mut self, key: K, value: V)
    pub(super) fn clear(&mut self)
    pub(super) fn len(&self) -> usize
}

pub(super) struct BlurScratchPool(BoundedKeyedPool<BlurScratchKey, BlurScratchTriple>);
impl Default for BlurScratchPool {
    fn default() -> Self { Self(BoundedKeyedPool::new(MAX_BLUR_SCRATCH_POOL)) }
}
impl BlurScratchPool {
    pub(super) fn take(&mut self, key: BlurScratchKey) -> Option<BlurScratchTriple>
    pub(super) fn put(&mut self, triple: BlurScratchTriple)
    pub(super) fn clear(&mut self)
    pub(super) fn len(&self) -> usize
}
```

```rust
// src/render/amdgpu/renderer.rs:
const MAX_IB_POOL_ENTRIES: usize = 8;
const MIN_IB_POOL_BYTES: u64 = 64 * 1024;
const MAX_BLEND_TARGET_POOL: usize = 8;

struct BlendTargetPool(super::effects::BoundedKeyedPool<(u32, u32), BlendTarget>);
impl Default for BlendTargetPool {
    fn default() -> Self { Self(super::effects::BoundedKeyedPool::new(MAX_BLEND_TARGET_POOL)) }
}

struct RetainedSubmitResources {
    ib_bo: Option<GpuBo>,
    ubo_slabs: Vec<GpuBo>,
    blur_scratches: Vec<BlurScratchTriple>,
    blend_target: Option<BlendTarget>,
    _sampled_bos: Vec<Rc<GpuBo>>,
    _target_bo: Rc<GpuBo>,
    _wait_objs: Vec<SyncObj>,
}

// Updated submit_pm4_with_sync signature (sets retained.ib_bo = Some(ib_bo) and boxes retained directly):
fn submit_pm4_with_sync(
    &mut self,
    pm4: &mut Pm4Builder,
    foreign_read_bos: &[u32],
    foreign_write_bos: &[u32],
    wait_syncobjs: &[u32],
    mut retained: RetainedSubmitResources,
    err: RendererError,
) -> Result<PendingFrame, RendererError>
```

**Steps:**
1. **`src/render/amdgpu/descriptors.rs`:**
   - Add `Hash` to `#[derive(...)]` on `LinearColorFormat` (`descriptors.rs:29`).
2. **`src/render/amdgpu/submit.rs` (`SyncObj` pooling & `PendingFrame::into_completed`):**
   - Change `PendingFrame.completion` to `Option<SyncObj>` (safely handling `None` in `Drop` and existing methods — `None` only occurs after `into_completed` sets `skip_wait_on_drop = true` and consumes `self`).
   - Add `PendingFrame::into_completed(mut self) -> (Option<SyncObj>, Option<Box<dyn Any>>)`.
   - On `QueueSubmitter` (`submit.rs:139`): store `device: Rc<AmdGpuDevice>` and `free_syncobjs: Vec<SyncObj>`. Add `checkout_syncobj(&mut self) -> Result<SyncObj, String>` (pops from `free_syncobjs` and calls `syncobj.reset()`; if `reset()` fails, drops it and loops/creates fresh `SyncObj::new(&self.device, false)`), `recycle_syncobj(&mut self, syncobj: SyncObj)` (pushes if `len < MAX_FREE_SYNCOBJS`), `clear_syncobj_pool(&mut self)`, and `#[cfg(test)] pub fn free_syncobjs_len(&self) -> usize`.
   - Call `self.clear_syncobj_pool()` inside `QueueSubmitter::mark_lost(&mut self)` (`submit.rs:179`) as well so any lost submitter immediately drops cached syncobjs.
   - Update `UserqSubmitter::submit_typed` (`submit.rs:586`) and `CsSubmitter::submit_typed` (`submit.rs:731`) to accept `completion: SyncObj` (checked out by `QueueSubmitter::submit_typed` via `self.checkout_syncobj()`, mapping error to `SubmitError::Other`). Keep `UserqSubmitter`/`CsSubmitter` internal tests compiling by passing `SyncObj::new(...)`.
3. **`src/render/amdgpu/effects.rs` (`UboArena`, `BoundedKeyedPool` & `BlurScratchPool`):**
   - Implement `align_ubo_cursor`, `UboArena` (including `pub(super) fn is_empty(&self) -> bool { self.slabs.is_empty() }` for existing tests at `effects.rs:976` and `renderer.rs:1957, 1975`), `BoundedKeyedPool<K, V>`, `BlurScratchKey`, `BlurScratchTriple`, and `BlurScratchPool`:
     - `BoundedKeyedPool::take(&mut self, key: &K) -> Option<V>`: pops from `self.entries.get_mut(key)`, removes `key` from `self.entries` if its `Vec` becomes empty, decrements `self.total`, and returns `Some(v)`.
     - `BoundedKeyedPool::put(&mut self, key: K, value: V)`: if `self.cap == 0`, return; while `self.total >= self.cap`, pick an existing key in `self.entries`, pop one entry from its `Vec` (removing that key if its `Vec` becomes empty), and decrement `self.total`; then push `value` into `self.entries.entry(key).or_default()` and increment `self.total`.
   - Update `upload_ubo_bytes_with_va` and `upload_quad_ubo_with_va` (`effects.rs:232–254`) to allocate from `ubo_arena: &mut UboArena, ubo_pool: &mut Vec<GpuBo>` (taking `&Rc<AmdGpuDevice>` from `ctx.device`) instead of calling `ctx.upload_quad_ubo` / `upload_ubo_bytes`!
   - Update `prepare_blur_common` (`effects.rs:425`) and `prepare_effect` to take `ubo_arena: &mut UboArena`, `ubo_pool: &mut Vec<GpuBo>`, `blur_pool: &mut BlurScratchPool`, and `used_blurs: &mut Vec<BlurScratchTriple>`:
     - Normalize `cb_and_sample_fmt` (`Xrgb8888 -> Argb8888`), build `key = BlurScratchKey { format: cb_and_sample_fmt, width, height }`, check out from `blur_pool.take(key)` or allocate via `allocate_blur_scratch(...)` wrapped in `BlurScratchTriple`, use its `input`/`scratch_a`/`scratch_b` descriptors, and push the owned `BlurScratchTriple` into `used_blurs`!
   - Update the internal unit test in `effects.rs:958–979` to pass `&mut UboArena`, `&mut Vec::new()`, `&mut BlurScratchPool::default()`, `&mut Vec::new()` (asserting `ubo_arena.is_empty()` and `used_blurs.is_empty()`).
4. **`src/render/amdgpu/renderer.rs` (`BlendTargetPool`, IB pool, `UboArena` & completion recycling):**
   - On `AmdGpuRenderer` (`renderer.rs:155–175`), replace `blend_target: Option<BlendTarget>` with pools declared **BEFORE `ctx`** (so every pooled BO drops before `ctx`):
     - `ubo_pool: Vec<GpuBo>`
     - `ib_pool: Vec<GpuBo>`
     - `blur_scratch_pool: BlurScratchPool`
     - `blend_target_pool: BlendTargetPool`
   - Clear ALL pools (`ubo_pool`, `ib_pool`, `blur_scratch_pool`, `blend_target_pool`, `ctx.submitter.clear_syncobj_pool()`) in BOTH `mark_device_lost()` (`renderer.rs:267–279`) and `Drop::drop()` (`renderer.rs:177–197`, after draining `pending_frames`).
   - Implement `BlendTargetPool` wrapping `BoundedKeyedPool<(u32, u32), BlendTarget>`: `take(&mut self, width: u32, height: u32) -> Option<BlendTarget>`, `put(&mut self, target: BlendTarget)`, `clear(&mut self)`, `len(&self) -> usize`.
   - Replace `ensure_blend_target` (`renderer.rs:1087–1134`) with `checkout_blend_target(&mut self, width: u32, height: u32) -> Result<BlendTarget, RendererError>` checking `self.blend_target_pool.take(width, height)` first and allocating a new `BlendTarget` on miss. Store the checked-out `Option<BlendTarget>` for the frame so it transfers into `RetainedSubmitResources.blend_target` (drop the redundant `resources.sampled_bos.push(Rc::clone(&bt.bo))` at `renderer.rs:557` since `RetainedSubmitResources.blend_target` already owns `bt`!).
   - Update `FrameResources` to hold `ubo_arena: UboArena` and `blur_scratches: Vec<BlurScratchTriple>` (removing `ubo_bos` and `scratch_bos`), and pass `&mut self.ubo_pool` and `&mut self.blur_scratch_pool` into `prepare_and_emit_pass` (also allocating the clear quad UBO at `:1352` and linear-blend transfer UBOs at `:634, :648` from `UboArena`, and allocating the readback quad UBO at `:899` from a local `UboArena` preserving `.map_err(|_| RendererError::ReadbackFailed)`!).
   - In `submit_pm4_with_sync` (`renderer.rs:305–359`):
     - Change parameter `retained: Box<dyn Any>` to `mut retained: RetainedSubmitResources`.
     - Check out an IB BO from `self.ib_pool` with `bo.size() >= byte_len` (choosing smallest fitting BO if multiple exist); on miss allocate `BoDomain::GttWriteCombined, VaZone::Main, byte_len.max(MIN_IB_POOL_BYTES), 32, true, true`.
     - Set `retained.ib_bo = Some(ib_bo);` and pass `Box::new(retained)` directly to `self.ctx.submitter.submit_typed(&request, Box::new(retained))`!
     - Update BOTH callers:
       - `render()` (`:723`): pass `RetainedSubmitResources { ib_bo: None, ubo_slabs: resources.ubo_arena.into_slabs(), blur_scratches: resources.blur_scratches, blend_target: frame_blend_target, _sampled_bos: resources.sampled_bos, _target_bo: target_view.bo, _wait_objs: wait_objs }`.
       - `readback()` (`:940`): pass `RetainedSubmitResources { ib_bo: None, ubo_slabs: readback_ubo_arena.into_slabs(), blur_scratches: Vec::new(), blend_target: None, _sampled_bos: Vec::new(), _target_bo: Rc::clone(&target_view.bo), _wait_objs: wait_objs }`.
   - Implement `recycle_completed_frame(&mut self, frame: PendingFrame)`:
     - Calls `let (completion, resources) = frame.into_completed();`.
     - If `self.device_lost`: returns immediately (dropping everything without repopulating pools).
     - If `let Some(syncobj) = completion`: `self.ctx.submitter.recycle_syncobj(syncobj);`.
     - If `let Some(boxed) = resources`: downcast to `RetainedSubmitResources`:
       - If `let Some(ib_bo) = retained.ib_bo` and `self.ib_pool.len() < MAX_IB_POOL_ENTRIES`: push to `self.ib_pool`.
       - Return each slab in `retained.ubo_slabs` to `self.ubo_pool` while `self.ubo_pool.len() < MAX_FREE_UBO_SLABS`.
       - Return each triple in `retained.blur_scratches` to `self.blur_scratch_pool.put(triple)`.
       - If `let Some(bt) = retained.blend_target`: `self.blend_target_pool.put(bt)`.
   - Call `self.recycle_completed_frame(frame)` in:
     1. `reap()` (`renderer.rs:289–303`): drain `self.pending_frames`, recycling `SyncPollStatus::Signaled` frames (unless `self.device_lost`), keeping `Pending` frames, and marking lost on `DeviceLost(errno)`.
     2. `render()` (`renderer.rs:739–753, 777–790`): after `pending.wait_cpu_typed(...) == Ok(())`, call `self.recycle_completed_frame(pending)`.
     3. `readback()` (`renderer.rs:948–960`): after `pending_frame.wait_cpu_typed(...) == Ok(())`, call `self.recycle_completed_frame(pending_frame)`.
   - Update internal unit test `prepare_and_emit_pass_skips_effects_in_hdr_direct_pass` (`renderer.rs:1901–1976`) for the new `prepare_and_emit_pass` parameters (asserting `resources.ubo_arena.is_empty()` and `resources.blur_scratches.is_empty()`).

**Tests:**
- `src/render/amdgpu/effects.rs`:
  - `align_ubo_cursor_rounds_up_to_64_bytes_and_rejects_overflow`
  - `bounded_keyed_pool_respects_key_lookup_and_capacity_bound` (tests `BoundedKeyedPool<BlurScratchKey, usize>` across formats, sizes, reuse, eviction at `cap`, and `clear()`)
- `src/render/amdgpu/renderer.rs`:
  - `amdgpu_pools_recycle_ubo_ib_blur_blend_targets_and_syncobjs`: live GPU test (gracefully skips if no Navi 31 node, matching existing `live_*` tests) rendering:
    1. Two differently-sized HDR `linear_blend` targets (e.g. `16x16` and `32x24`) back-to-back, each containing at least one translucent element (e.g. `blend: true, alpha: 128`) so `blend_damage` is non-empty and the linear-blend pass executes, asserting `blend_target_pool.len() == 2` with zero resize thrashing on repeat frames!
    2. Textured quads + window blur across 2 frames, asserting `ubo_pool`, `ib_pool`, `blur_scratch_pool`, and `ctx.submitter.free_syncobjs_len()` are populated and reused on frame 2 with matching readback pixels!

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- render::amdgpu`

**Commit:** `Pool AMDGPU UBO slabs, blur scratches, multi-output blend targets, IB buffers, and syncobjs`
