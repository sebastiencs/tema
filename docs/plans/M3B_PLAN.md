# Milestone 3b Plan: Linear `AmdGpuRenderer` Integration, All RGB/10-bit/FP16 Formats, and Sync Parity

## Summary

Implement `GraphicsApi::AmdGpu`, fix `GbmDevice::allocate_bo_ptr` so `[Modifier::LINEAR]` produces real linear scanout BOs on Navi 31, and build the full linear `AmdGpuRenderer` (`Renderer`, `Texture`, `RenderTarget`, `OffscreenTarget`) over M1–M3a across all 8 RGB/10-bit/FP16 client formats and all 4 output formats. Includes `DmaBuf` import with `DmaBufId` weak caching and deduplicated plane fds, `ShmImage` and `upload_rgba` uploads, offscreen targets, top-left `ARGB8888` 3D copy readback (preserving raw byte-3 on `XRGB8888`/`ARGB8888` and forcing `A = 255` on 10-bit `XRGB2101010`/`XBGR2101010`), explicit `sync_file`/timeline acquire waits and exported completion fences, implicit `dma-buf` read/write fence tracking, strict `RenderDeviceId` ownership guards, explicit `RendererError::NotImplemented` for M4/M5 features, and a live Navi 31 conformance + `VulkanRenderer` pixel-comparison suite.

## Prerequisites

- Base commit: `amdgpu-renderer` branch with M1, M2, and M3a merged and passing (`47/47` tests, 0 warnings on `cargo check --bin tema`).
- Verified GFX1100 hardware contracts from M3a:
  - All 9 `LinearColorFormat`s render cleanly using `SPI_SHADER_COL_FORMAT_FP16_ABGR (4)` (`fp16_packed_export = true`, 0/256 8-bit error, 0/1024 10-bit error, working hardware `BlendMode::Premultiplied`/`SrcOver`).
  - `NggGs` prologue emits `s_mov_b32 exec_lo, -1` automatically in `compile_shader`.
  - IB BOs require `executable = true`, `align = 32`, `pm4.pad_to_dwords(8)`, and `vm_timeline_point = self.device.latest_vm_timeline_point()`.

## Read First

- `AMDGPU_RENDERER_DESIGN.md` (Sections 2.3, 2.4, 2.5, 4, 5 M3b)
- `src/render/backend.rs` (full `Renderer`, `Texture`, `RenderTarget`, `OffscreenTarget`, `RenderFrame`, `RenderCompletion`, `RendererError`)
- `src/render/recipe.rs` (`OutputFrameRecipe`, `FrameElement`, `TextureElement`, `TextureMask`, `effective_alpha`)
- `src/gbm/gbm.rs` (lines 238–323: `allocate_bo_ptr`, `try_create_bo_with_modifiers`)
- `src/dmabuf.rs` (`DmaBuf`, `DmaBufId`, `export_sync_file`, `import_sync_file`, `sync_file_export_unsupported`)
- `src/sync.rs` (`AcquireSync::prepare_wait_fd`, `wait_sync_file_cpu`)
- `src/render/vulkan/{mod.rs, draw.rs, sync.rs, readback.rs, compare.rs}`
- `src/render/amdgpu/{device.rs, memory.rs, sync.rs, pm4.rs, submit.rs, descriptors.rs, pipeline.rs, shaders_basic.rs}`

## What It Is, and What It Is Not

**What works when M3b is done:**
- `GraphicsApi::AmdGpu` variant on `GraphicsApi`.
- `GbmDevice::allocate_bo_ptr` allocates genuine `DRM_FORMAT_MOD_LINEAR` BOs whenever `modifiers` requests linear (`[Modifier::LINEAR]` / `[Modifier::ZERO]`).
- `AmdGpuRenderer::from_drm(drm: &impl AsFd) -> Result<Self, String>` implementing the full `Renderer` trait for linear RGB8/10-bit/FP16 surfaces:
  - `sample_formats`: `ARGB8888`, `XRGB8888`, `ARGB2101010`, `XRGB2101010`, `ABGR2101010`, `XBGR2101010`, `ABGR16161616F`, `XBGR16161616F` (each with `[DRM_FORMAT_MOD_LINEAR]`).
  - `render_formats`: `ARGB8888`, `XRGB8888`, `XRGB2101010`, `XBGR2101010` (each with `[DRM_FORMAT_MOD_LINEAR]`).
  - `explicit_sync: true`.
  - `import_dmabuf` (with `DmaBufId` weak cache, multi-plane fd dedup by `(st_dev, st_ino)`, strict 256-byte linear VA/stride/offset validation returning `RendererError::UnsupportedFormat` on unaligned linear buffers or non-linear modifiers).
  - `import_shm` (all 8 RGB/10-bit/FP16 formats) and `upload_rgba` (tight RGBA8).
  - `import_output_target` (linear `OUTPUT_FORMATS`) and `create_offscreen_target` (linear VRAM `ARGB8888`).
  - `render` (damage clearing with `framebuffer_rect` Y-flipping, `preserve_contents`, default clear colors, `TextureElement` rendering with `output_projection`/`project_box`/`tex_transform`/`effective_alpha`/`BlendMode::Premultiplied`, foreign `Texture` skip, cross-device `RenderTarget` -> `RenderFailed`, explicit/blocking sync, `wait_acquire`, implicit `dma-buf` read/write fences, safe `Drop` frame draining).
  - `readback` (strict bounds checks, 3D copy into `GttCacheable` linear `Argb8888` staging BO, raw byte-3 preservation on `ARGB8888`/`XRGB8888`, `A = 255` on 10-bit `XRGB2101010`/`XBGR2101010`).
- Live Navi 31 conformance and `VulkanRenderer` pixel-comparison tests passing pixel-exact (within `<= 1` LSB where blending/10-bit rounding applies).

**Out of scope (deferred to later milestones):**
- `capture_transparent`, `FrameElement::Effect`, non-`TextureMask::None` masks, `RendererSelection::AmdGpu` + `config.toml` + `factory.rs` wiring (M4 — return `RendererError::NotImplemented` in M3b).
- YUV (`NV12`/`P010`), non-identity `element.color`, non-zero `element.alpha_mode` on non-opaque textures, `element.yuv`, and `frame.linear_blend` (M5 — return `RendererError::NotImplemented` or `RendererError::UnsupportedFormat` as specified below).
- Tiled/DCC modifiers (M6).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | `GraphicsApi::AmdGpu` is added in M3b; `RendererSelection::AmdGpu` and `factory.rs` / `config.toml` wiring stay deferred to M4. |
| D2 | `GbmDevice::allocate_bo_ptr` keeps plain `gbm_bo_create` ONLY for `modifiers.is_empty() \|\| modifiers == [Modifier::INVALID]`. For explicit linear modifiers (`all(LINEAR \| ZERO)`), it calls `gbm_bo_create_with_modifiers2` with `flags & !UseFlags::LINEAR` and falls back to `gbm_bo_create(..., flags \| UseFlags::LINEAR)` if null. |
| D3 | Unaligned foreign linear `dma-buf`s (offset or stride not 256-byte aligned, or non-linear modifier, or unsupported format like YUV in M3b) return `RendererError::UnsupportedFormat` (Design §4.1). |
| D4 | Unimplemented M4/M5 render features (`capture_transparent`, `FrameElement::Effect`, `mask != TextureMask::None`, `element.color.is_some()`, `element.alpha_mode != 0 && !texture.is_opaque_format`, `element.yuv.is_some()`, `frame.linear_blend.is_some()`) return `RendererError::NotImplemented`. |
| D5 | All `TextureElement` draws use `BlendMode::Premultiplied` (`ONE, ONE_MINUS_SRC_ALPHA`, matching `VulkanRenderer` `draw.rs:711`) and `ps_tex_fp16` (`SPI_SHADER_COL_FORMAT_FP16_ABGR = 4`). |
| D6 | `AmdGpuRenderer::readback` samples `ARGB8888`/`XRGB8888` targets with `LinearColorFormat::Argb8888` (`dst_sel = 0xF2E`, preserving raw byte-3 identically to `VulkanRenderer`), and samples `XRGB2101010`/`XBGR2101010` targets with `Xrgb2101010`/`Xbgr2101010` (`dst_sel` forcing `A = 255`), rendering into a `GttCacheable` linear `Argb8888` staging BO. |
| D7 | Both `AmdGpuOutputTarget` and `AmdGpuOffscreenTarget` store `device_id: RenderDeviceId`, validated against `self.device.device_id()` in `render()` (`RenderFailed`) and `readback()` (`ReadbackFailed`). Foreign/cross-device `Texture`s log an error and are skipped without failing the frame (matching GLES/Vulkan). |
| D8 | `AmdGpuRenderer` drains all `pending_frames` in `Drop` (waiting on each `PendingFrame`) BEFORE dropping `ctx` (`submitter`, `attr_ring`, shader BOs) so in-flight GPU IBs never reference freed BOs under `AMDGPU_CS` or `AMDGPU_USERQ`. |

## Versions

No new external crates are added.

## Phase Dependency Graph

```text
Phase 3b.1 (GraphicsApi::AmdGpu + GbmDevice::allocate_bo_ptr linear scanout fix)
    │
    ▼
Phase 3b.2 (AmdGpuTexture, AmdGpuOutputTarget, AmdGpuOffscreenTarget, SHM/RGBA/DmaBuf import + sync helpers)
    │
    ▼
Phase 3b.3 (AmdGpuRenderer full Renderer impl: render, readback, explicit/implicit sync, Drop drain)
    │
    ▼
Phase 3b.4 (Live Navi 31 conformance & VulkanRenderer pixel-comparison test suite)
```

---

## Phase 3b.1 — `GraphicsApi::AmdGpu` and `GbmDevice` Linear Scanout Fix

**Goal:** Add `GraphicsApi::AmdGpu` to `src/render/backend.rs` and fix `GbmDevice::allocate_bo_ptr` so explicit linear modifier requests produce real `Modifier::LINEAR` scanout BOs on Navi 31.

**Edit:**
- `src/render/backend.rs` (add `AmdGpu` variant to `GraphicsApi`)
- `src/gbm/gbm.rs` (fix `allocate_bo_ptr` for `[Modifier::LINEAR]` and add live linear scanout test)

**Contracts:**

1. In `src/render/backend.rs`:
   ```rust
   #[derive(Clone, Copy, Debug, Eq, PartialEq)]
   pub enum GraphicsApi {
       OpenGl,
       Vulkan,
       AmdGpu,
   }
   ```
   *(Verified: 0 exhaustive matches on `GraphicsApi` across `src/`.)*

2. In `src/gbm/gbm.rs` (`GbmDevice::allocate_bo_ptr`, lines 286–322):
   - Replace `use_plain_create` with:
     ```rust
     let use_plain_create = modifiers.is_empty() || modifiers == [Modifier::INVALID];
     let linear_only = !use_plain_create
         && modifiers
             .iter()
             .all(|m| *m == Modifier::LINEAR || *m == Modifier::ZERO);
     ```
   - If `use_plain_create`: call `sys::gbm_bo_create(self.gbm_device, width, height, format, flags.bits())` (unchanged behavior for empty / `INVALID` modifiers).
   - Else: strip `UseFlags::LINEAR` (`let mod_flags = flags & !UseFlags::LINEAR;`, removing the unused `mut` on `flags` at line 282) and call `sys::gbm_bo_create_with_modifiers2(self.gbm_device, width, height, format, utils::ptr_or_null(modifiers) as _, modifiers.len() as _, mod_flags.bits())`.
   - If that returns null **and** `linear_only` is true: fall back to `sys::gbm_bo_create(self.gbm_device, width, height, format, (flags | UseFlags::LINEAR).bits())` so drivers without `create_with_modifiers2` still guarantee a linear allocation.

**Steps:**
1. Add `GraphicsApi::AmdGpu` in `src/render/backend.rs`.
2. Update `GbmDevice::allocate_bo_ptr` in `src/gbm/gbm.rs` as above.
3. Add a live Navi 31 test `gbm_linear_modifier_allocates_linear_scanout_bo` in `src/gbm/gbm.rs` following the exact existing Navi 31 test pattern (`let Some(dev) = crate::render::amdgpu::open_test_navi31() else { return; };`, `let gbm_fd = crate::drm::node::open_matching_render_node(dev.raw_fd()).expect(...);`, `let gbm = GbmDevice::new(&DrmFd::from_owned(gbm_fd)).expect(...);`) that calls `gbm.create_bo_with_size(64, 64, DrmFourcc::Xrgb8888, UseFlags::RENDERING | UseFlags::SCANOUT, &[Modifier::LINEAR])`, inspects `let dmabuf = bo.dmabuf().expect("linear scanout BO exports dmabuf");`, and asserts `dmabuf.modifier == Modifier::LINEAR` and `dmabuf.planes[0].stride % 256 == 0`.

**Tests:**
- `gbm_linear_modifier_allocates_linear_scanout_bo` (live Navi 31 verification that `RENDERING | SCANOUT` with `[Modifier::LINEAR]` produces `Modifier::LINEAR` and 256-byte-aligned stride).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema gbm::gbm::tests` and `cargo test --bin tema render::amdgpu` pass with 0 warnings.

**Commit:** `Add GraphicsApi::AmdGpu and fix GbmDevice linear scanout allocation`

---

## Phase 3b.2 — `AmdGpuTexture`, Render Targets, Resource Import, and Sync Helpers

**Goal:** Implement `AmdGpuTexture`, `AmdGpuOutputTarget`, `AmdGpuOffscreenTarget`, linear `DmaBuf`/`ShmImage`/`upload_rgba` importers with strict alignment/size validation and deduplicated plane fds, and implicit/explicit sync helpers.

**Edit:**
- `src/render/amdgpu/resources.rs` (create with `#![allow(dead_code)]`)
- `src/render/amdgpu/mod.rs` (export `pub mod resources;`)

**Contracts:**

In `src/render/amdgpu/resources.rs`:
```rust
#[derive(Clone)]
pub(crate) struct AmdGpuTexture {
    pub device_id: RenderDeviceId,
    pub bo: Rc<GpuBo>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat,
    pub img_rsrc: [u32; 8],
    pub is_opaque_format: bool,
    /// Deduplicated foreign dma-buf plane fds (empty for SHM/RGBA uploads).
    pub dmabuf_fds: Rc<Vec<OwnedFd>>,
}

pub(crate) struct AmdGpuOutputTarget {
    pub device_id: RenderDeviceId,
    pub bo: Rc<GpuBo>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat,
    pub cb_regs: CbColorTargetRegs,
    pub dmabuf_fds: Rc<Vec<OwnedFd>>,
}

pub(crate) struct AmdGpuOffscreenTarget {
    pub device_id: RenderDeviceId,
    pub bo: Rc<GpuBo>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat, // LinearColorFormat::Argb8888
    pub cb_regs: CbColorTargetRegs,
}
```
*(Implement `fmt::Debug` manually for `AmdGpuTexture` formatting `device_id`, `surface`, `format`, `is_opaque_format`, `bo.handle()`, `bo.va()`, since `GpuBo` does not implement `Debug`.)*
Exact rules & implementations:
1. **`Texture` impl for `AmdGpuTexture`:**
   - All default methods (`requires_device_context_on_drop = false`, `samples_as_opaque = false` because `img_rsrc` already swizzles alpha to `1.0` for `X*` formats, `yuv_mode = 0`, `yuv_size = [0.0, 0.0]`).
   - Helper `pub(crate) fn downcast_texture(tex: &dyn Texture, expected_device: RenderDeviceId) -> Option<&AmdGpuTexture>`: downcasts via `(tex as &dyn Any).downcast_ref::<AmdGpuTexture>()`, checks `t.device_id == expected_device`; on backend or device mismatch, logs `log::error!(...)` and returns `None` (caller skips element without failing frame).
2. **`RenderTarget` / `OffscreenTarget` impls & internal target view:**
   - Implement `fmt::Debug`, `RenderTarget` (`as_any`, `as_any_mut`, `width`, `height`) for both `AmdGpuOutputTarget` and `AmdGpuOffscreenTarget`, plus `OffscreenTarget` for `AmdGpuOffscreenTarget`.
   - Internal struct `TargetView`:
     ```rust
     pub(crate) struct TargetView {
         pub bo: Rc<GpuBo>,
         pub surface: LinearSurfaceDesc,
         pub format: LinearColorFormat,
         pub cb_regs: CbColorTargetRegs,
         pub default_clear_color: [f32; 4],
         pub dmabuf_fds: Option<Rc<Vec<OwnedFd>>>,
         pub is_external: bool,
     }
     ```
   - `pub(crate) fn resolve_target(target: &dyn RenderTarget, expected_device: RenderDeviceId, err: RendererError) -> Result<TargetView, RendererError>`:
     - Downcasts to `AmdGpuOutputTarget` (`default_clear_color = crate::render::OUTPUT_BACKGROUND`, `is_external = true`) or `AmdGpuOffscreenTarget` (`default_clear_color = [0.0, 0.0, 0.0, 0.0]`, `is_external = false`).
     - Verifies `target_device_id == expected_device`; on wrong backend or wrong device, logs error and returns `Err(err)` (`RendererError::RenderFailed` for `render`, `RendererError::ReadbackFailed` for `readback`).
3. **Deduplicated plane fds (`distinct_plane_fds`):**
   - `pub(crate) fn distinct_plane_fds(planes: &[DmaBufPlane]) -> Result<Vec<OwnedFd>, String>`:
     - Uses `nix::sys::stat::fstat(plane.fd.as_fd())` to key by `(stat.st_dev, stat.st_ino)` and `plane.fd.try_clone()` to keep one duped `OwnedFd` per distinct underlying `dma-buf`.
4. **Linear `DmaBuf` import (`import_dmabuf_texture`, `import_dmabuf_output_target`):**
   - Let `err_kind = RendererError::ImportFailed` for `import_dmabuf_texture` and `RendererError::TargetFailed` for `import_dmabuf_output_target`.
   - Validate `source.width > 0 && source.height > 0 && !source.planes.is_empty()`, else return `Err(err_kind)`.
   - If `source.modifier != Modifier::LINEAR`, return `Err(RendererError::UnsupportedFormat)`.
   - Match `source.format.drm` explicitly:
     - For `import_dmabuf_texture`: must be one of the 8 M3b client formats (`DrmFourcc::{Argb8888, Xrgb8888, Argb2101010, Xrgb2101010, Abgr2101010, Xbgr2101010, Abgr16161616f, Xbgr16161616f}`). Any other format (including `Abgr8888`, `Nv12`, `P010` in M3b) returns `Err(RendererError::UnsupportedFormat)`.
     - For `import_dmabuf_output_target`: must be one of the 4 `OUTPUT_FORMATS` (`DrmFourcc::{Argb8888, Xrgb8888, Xrgb2101010, Xbgr2101010}`), else `Err(RendererError::UnsupportedFormat)`.
   - If `source.planes.len() != 1`, return `Err(RendererError::UnsupportedFormat)`.
   - Check `plane = &source.planes[0]`, `w = source.width as u32`, `h = source.height as u32`, `bpp = format.bytes_per_pixel()`:
     - Validate `u64::from(plane.offset) % GFX11_LINEAR_ALIGN_BYTES == 0`, `u64::from(plane.stride) % GFX11_LINEAR_ALIGN_BYTES == 0`, `plane.stride % bpp == 0`, `plane.stride / bpp >= w`, `w <= GFX11_MAX_DIM`, `h <= GFX11_MAX_DIM`, and `plane.stride / bpp <= GFX11_MAX_DIM` — if any linear alignment/dimension rule fails, return **`Err(RendererError::UnsupportedFormat)`** (Design §4.1!).
   - Compute `min_size = u64::from(plane.offset).checked_add(u64::from(plane.stride).checked_mul(u64::from(h)).ok_or(err_kind)?).ok_or(err_kind)?`.
   - Call `let bo = device.import_dmabuf_bo(plane.fd.as_fd(), min_size).map_err(|_| err_kind)?;`, unwrap `let base_va = bo.va().ok_or(err_kind)?;`, compute `let surface_va = base_va.checked_add(u64::from(plane.offset)).ok_or(err_kind)?;`, build `LinearSurfaceDesc { va: surface_va, width: w, height: h, stride_bytes: plane.stride }`.
   - For texture: `img_rsrc = build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(format)).map_err(|_| RendererError::UnsupportedFormat)?`.
   - For output target: build `cb_regs` using `cb_format = if format == LinearColorFormat::Xrgb8888 { LinearColorFormat::Argb8888 } else { format }` via `build_cb_color0_linear(surface, cb_format).map_err(|_| RendererError::UnsupportedFormat)?` — keeping `FORCE_DST_ALPHA_1 = 0` on `Xrgb8888` matches `VulkanRenderer`'s `B8G8R8A8_UNORM` rendering & raw byte-3 parity under both `BlendMode::None` and `BlendMode::Premultiplied` (while storing `format = LinearColorFormat::Xrgb8888` on `AmdGpuOutputTarget` and ignoring byte 3 on KMS scanout).
   - Collect `dmabuf_fds = Rc::new(distinct_plane_fds(&source.planes).map_err(|_| err_kind)?)`.
   - `is_opaque_format = !source.format.has_alpha`.
5. **SHM & RGBA8 uploads (`import_shm_texture`, `upload_rgba_texture`):**
   - Helper `checked_rows(width: i32, height: i32, stride: usize, bpp: usize, bytes_len: usize) -> Result<(u32, u32, usize), RendererError>` (matching `src/render/vulkan/texture.rs:362-394`):
     1. Reject `width <= 0 || height <= 0 || bpp == 0` -> `Err(RendererError::UploadFailed)`.
     2. Let `w = width as u32`, `h = height as u32`; reject `w > GFX11_MAX_DIM || h > GFX11_MAX_DIM` -> `Err(RendererError::UploadFailed)`.
     3. Compute `row_bytes = (w as usize).checked_mul(bpp).ok_or(RendererError::UploadFailed)?`.
     4. Reject `stride < row_bytes || stride % bpp != 0` -> `Err(RendererError::UploadFailed)`.
     5. Compute `needed = (h as usize).checked_mul(stride).ok_or(RendererError::UploadFailed)?`; reject `bytes_len < needed` -> `Err(RendererError::UploadFailed)`.
     6. Return `Ok((w, h, row_bytes))`.
   - `import_shm_texture(device: &Rc<AmdGpuDevice>, image: ShmImage<'_>) -> Result<AmdGpuTexture, RendererError>`:
     - Explicitly match `image.fourcc` against the 8 M3b SHM formats (`DrmFourcc::{Argb8888, Xrgb8888, Argb2101010, Xrgb2101010, Abgr2101010, Xbgr2101010, Abgr16161616f, Xbgr16161616f}`) -> `(format, is_opaque_format)` (explicitly rejecting `DrmFourcc::Abgr8888`, `Nv12`, `P010`, etc. with `Err(RendererError::UnsupportedFormat)`!).
     - Call `(w, h, row_bytes) = checked_rows(image.width, image.height, image.stride, format.bytes_per_pixel() as usize, image.bytes.len())?`.
     - Compute `gpu_stride = (row_bytes as u64).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES) as u32`; allocate `BoDomain::GttWriteCombined`, `VaZone::Main`, `size = (u64::from(gpu_stride) * u64::from(h)).max(4096)`, `align = 256`, `map_cpu = true`, `executable = false` (mapping errors to `UploadFailed`); copy each row `0..h as usize` (`image.bytes[y * image.stride .. y * image.stride + row_bytes]` into `dst[y * gpu_stride as usize .. y * gpu_stride as usize + row_bytes]`).
     - Build `img_rsrc = build_sq_img_rsrc_linear(...).map_err(|_| RendererError::UploadFailed)?`.
   - `upload_rgba_texture(device: &Rc<AmdGpuDevice>, pixels: &[u8], width: i32, height: i32) -> Result<AmdGpuTexture, RendererError>`:
     - Validate `let row_bytes = usize::try_from(width).ok().and_then(|w| w.checked_mul(4)).ok_or(RendererError::UploadFailed)?;` and call `(w, h, row_bytes) = checked_rows(width, height, row_bytes, 4, pixels.len())?`.
     - Allocate `BoDomain::GttWriteCombined` with `gpu_stride = (row_bytes as u64).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES) as u32` and `LinearColorFormat::Abgr8888` (`R, G, B, A` in little-endian memory!), copy rows, build `img_rsrc` (mapping errors to `UploadFailed`), `is_opaque_format = false`.
6. **Offscreen target (`create_offscreen_target`):**
   - Validate `width > 0 && height > 0 && width as u32 <= GFX11_MAX_DIM && height as u32 <= GFX11_MAX_DIM` (else `TargetFailed`).
   - `gpu_stride = ((width as u64) * 4).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES) as u32`.
   - Allocate `BoDomain::Vram`, `VaZone::Main`, `size = (u64::from(gpu_stride) * height as u64).max(4096)`, `align = 256`, `map_cpu = false`, `executable = false` (mapping errors to `TargetFailed`).
   - Format `LinearColorFormat::Argb8888`, build `cb_regs = build_cb_color0_linear(...).map_err(|_| RendererError::TargetFailed)?`.
7. **Implicit sync helpers:**
   - `pub(crate) fn export_implicit_read_waits(device: &Rc<AmdGpuDevice>, fds: &[&OwnedFd], implicit_sync_supported: &mut bool, err: RendererError) -> Result<Vec<SyncObj>, RendererError>`:
     - When `*implicit_sync_supported`: for each fd, call `crate::dmabuf::export_sync_file(fd, DMA_BUF_SYNC_READ)`.
       - On `Ok(sync_file)`: `SyncObj::from_sync_file(device, sync_file.as_fd())` (falling back to `wait_sync_file_cpu(sync_file.as_fd()).map_err(|_| err)?` on import error).
       - On `Err(io_err)` if `sync_file_export_unsupported(&io_err)`: latch `*implicit_sync_supported = false`, fall back to `poll_dmabuf_fd(fd, err)?` (`libc::poll` `POLLIN`, 1000 ms timeout) for this and remaining fds.
       - On other error: log and return `Err(err)`.
     - When `!*implicit_sync_supported`: `poll_dmabuf_fd(fd, err)?` for each fd.
   - `pub(crate) fn attach_implicit_fence(fds: &[&OwnedFd], flags: u32, sync_file: &OwnedFd, implicit_sync_supported: &mut bool)`:
     - If `!*implicit_sync_supported`, return early.
     - For each fd: call `crate::dmabuf::import_sync_file(fd, flags, sync_file)`; if `Err(err)` and `sync_file_export_unsupported(&err)`, latch `*implicit_sync_supported = false` and break; else log warning.

**Steps:**
1. Create `src/render/amdgpu/resources.rs` implementing textures, targets, `DmaBuf`/SHM/RGBA/offscreen creation, `RenderDeviceId` validation, and implicit sync helpers.
2. Export `pub mod resources;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `resources_reject_unaligned_dmabuf_nonlinear_and_foreign_device` (verifies `UnsupportedFormat` on non-linear modifier, unaligned stride/offset, YUV `NV12` in M3b; verifies `UploadFailed` on invalid SHM/RGBA sizes; verifies `downcast_texture` skips wrong device and `resolve_target` fails with `RenderFailed`/`ReadbackFailed` on wrong device or wrong backend).
- `live_import_shm_rgba_dmabuf_and_offscreen_on_navi31` (on Navi 31: imports all 8 SHM formats, `upload_rgba`, linear GBM `DmaBuf` texture & output target, and offscreen target, asserting valid 256B-aligned VAs and descriptors).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add AMDGPU linear textures, render targets, and sync resource helpers`

---

## Phase 3b.3 — Full `AmdGpuRenderer` (`Renderer` Trait Implementation)

**Goal:** Implement `AmdGpuRenderer` implementing `crate::render::Renderer` with full linear compositing, damage preservation, explicit & implicit sync, 3D copy-to-GTT readback, `DmaBufId` weak caching, and safe `Drop` frame draining.

**Edit:**
- `src/render/amdgpu/renderer.rs` (create)
- `src/render/amdgpu/mod.rs` (export `pub mod renderer; pub use renderer::AmdGpuRenderer;`)

**Contracts:**

In `src/render/amdgpu/renderer.rs`:
```rust
pub struct AmdGpuRenderer {
    // Field order matters for Drop! `pending_frames` drops BEFORE `ctx` (and we also drain in Drop::drop).
    pending_frames: Vec<PendingFrame>,
    pending_acquires: Vec<SyncObj>,
    dmabuf_textures: HashMap<DmaBufId, Weak<dyn Texture>>,
    capabilities: RendererCapabilities,
    implicit_sync_supported: bool,
    ctx: Basic3dContext,
}
```
Exact methods & behavior:
1. **`AmdGpuRenderer::from_drm(drm: &impl AsFd) -> Result<Self, String>`:**
   - Opens isolated render node via `let device = AmdGpuDevice::open_from_drm(drm.as_fd().as_raw_fd())?;`.
   - Builds `ctx = Basic3dContext::new(device)?`.
   - Builds `capabilities`:
     - `sample_formats`: `[DrmFourcc::Argb8888, DrmFourcc::Xrgb8888, DrmFourcc::Argb2101010, DrmFourcc::Xrgb2101010, DrmFourcc::Abgr2101010, DrmFourcc::Xbgr2101010, DrmFourcc::Abgr16161616f, DrmFourcc::Xbgr16161616f]`, each with `modifiers: vec![Modifier::LINEAR.as_u64()]`.
     - `render_formats`: `[DrmFourcc::Argb8888, DrmFourcc::Xrgb8888, DrmFourcc::Xrgb2101010, DrmFourcc::Xbgr2101010]`, each with `modifiers: vec![Modifier::LINEAR.as_u64()]`.
     - `explicit_sync: true`.
   - `implicit_sync_supported: true`.
2. **`Drop` for `AmdGpuRenderer`:**
   - Drains `self.pending_frames` via `for frame in self.pending_frames.drain(..) { if let Err(e) = frame.wait_cpu(Duration::from_secs(2)) { log::warn!("amdgpu renderer drop wait failed: {e}"); } }` BEFORE `ctx` (submitter, `attr_ring`, shader BOs) drops!
3. **`reap(&mut self)`:**
   - `self.pending_frames.retain(|frame| !frame.is_signaled());` — called at entry of `import_dmabuf`, `import_shm`, `upload_rgba`, `import_output_target`, `create_offscreen_target`, `render`, `readback`.
4. **`fmt::Debug` for `AmdGpuRenderer`** (matching `VulkanRenderer`).
5. **`Renderer` trait methods:**
   - `api(&self)` -> `GraphicsApi::AmdGpu`.
   - `capabilities(&self)` -> `&self.capabilities`.
   - `import_dmabuf(&mut self, source: &DmaBuf)`:
     - `self.reap();`
     - `self.dmabuf_textures.retain(|_, w| w.strong_count() > 0);`
     - If `let Some(existing) = self.dmabuf_textures.get(&source.id).and_then(Weak::upgrade)`: return `Ok(existing)`.
     - Call `import_dmabuf_texture(&self.ctx.device, source)?`, wrap in `Rc<dyn Texture>`, insert `Rc::downgrade(&tex)` into `self.dmabuf_textures`, return `Ok(tex)`.
   - `import_shm`, `upload_rgba`, `import_output_target`, `create_offscreen_target`: reap + delegate to `resources.rs`.
   - `wait_acquire(&mut self, acquire: &AcquireSync)`:
     - Match `acquire.prepare_wait_fd()`:
       - `Ok(None)` -> `Ok(())`.
       - `Ok(Some(sync_file))` -> try `SyncObj::from_sync_file(&self.ctx.device, sync_file.as_fd())`:
         - `Ok(obj)` -> push to `self.pending_acquires`, return `Ok(())`.
         - `Err(_)` -> fall back to `crate::sync::wait_sync_file_cpu(sync_file.as_fd()).map_err(|_| RendererError::FenceWaitFailed)`.
       - `Err(_)` -> CPU fallback (`wait_acquire_on_cpu`, matching `VulkanRenderer` `vulkan/mod.rs:299-318`; import `drm::control::Device` and reuse `crate::render::amdgpu::ioctl::monotonic_deadline_nsec(Duration::from_secs(1))` mapping errors to `RendererError::FenceWaitFailed`: `SyncFile` -> `wait_sync_file_cpu`, `TimelinePoint` -> `timeline.drm().syncobj_timeline_wait(&[handle], &[point], deadline, true, true, false)`).
   - `make_current(&self)` -> no-op.
   - `wait_fence(&mut self, fence: OwnedFd)` -> `crate::sync::wait_sync_file_cpu(fence.as_fd()).map_err(|_| RendererError::FenceWaitFailed)`.
   - `capture_transparent(...)` -> `Err(RendererError::NotImplemented("amdgpu capture_transparent"))`.
   - Internal helper `submit_pm4_with_sync(&mut self, pm4: &mut Pm4Builder, foreign_read_bos: &[u32], foreign_write_bos: &[u32], wait_syncobjs: &[u32], retained: Box<dyn std::any::Any>, err: RendererError) -> Result<PendingFrame, RendererError>`:
     - Pads `pm4.pad_to_dwords(8)`, allocates IB BO (`BoDomain::GttWriteCombined`, `VaZone::Main`, `align = 32`, `executable = true`), copies dwords, submits via `self.ctx.submitter.submit(&SubmitRequest { ib_va, ib_dwords, foreign_read_bos, foreign_write_bos, wait_syncobjs, vm_timeline_point: self.ctx.device.latest_vm_timeline_point() }, Box::new((ib_bo, retained)))` mapping errors to `err`.
   - `render(&mut self, target: &mut dyn RenderTarget, frame: RenderFrame<'_>) -> Result<RenderCompletion, RendererError>`:
     1. `self.reap();`
     2. **Drain `let mut wait_objs = std::mem::take(&mut self.pending_acquires);` immediately** (matching `VulkanRenderer` `vulkan/mod.rs:170`, so an early error never leaves stale acquires blocking a later unrelated frame!).
     3. Resolve target via `resolve_target(target, self.ctx.device.device_id(), RendererError::RenderFailed)?`.
     4. Validate unsupported M4/M5 features and downcast `TextureElement`s in a **single pass** (avoiding duplicate `log::error!` on foreign textures):
        - If `frame.linear_blend.is_some()` -> `Err(RendererError::NotImplemented("amdgpu linear_blend"))`.
        - Collect `resolved_elements: Vec<(&TextureElement, &AmdGpuTexture)>`:
          - `FrameElement::Effect { .. }` -> `Err(RendererError::NotImplemented("amdgpu effects"))`.
          - `FrameElement::Texture { element, .. }`:
            - Check `element.mask != TextureMask::None` -> `Err(RendererError::NotImplemented("amdgpu texture mask"))`.
            - Check `element.color.is_some()` -> `Err(RendererError::NotImplemented("amdgpu color transform"))`.
            - Check `element.yuv.is_some()` -> `Err(RendererError::NotImplemented("amdgpu yuv"))`.
            - Call `downcast_texture(element.texture.as_ref(), self.ctx.device.device_id())` once: if `None`, skip cleanly; if `Some(tex)`: if `!tex.is_opaque_format && element.alpha_mode != 0` -> `Err(RendererError::NotImplemented("amdgpu alpha_mode"))`, else push `(element, tex)`.
     5. Prepare draws & collect sampled foreign textures + UBO BOs:
        - Compute clear scissor rects using the exact `framebuffer_rect(target_height, rect, frame.presentation_transform)` logic from `src/render/vulkan/draw.rs:982-1021`:
          - Intersect `frame.damage` with target bounds `0..w, 0..h`.
          - If `!frame.preserve_contents || clipped.extents() == Some(bounds)`: single fullscreen scissor `(0, 0, w, h)`.
          - Else: each rect in `clipped.rects()` mapped through `framebuffer_rect`.
        - Clear color = `frame.clear_color.unwrap_or(target_view.default_clear_color)`.
        - For each `(element, tex)` in `resolved_elements`:
          - Compute clipped element damage = `frame.damage ∩ output_bounds ∩ item_bounds ∩ element.damage.extents().unwrap_or(item_bounds)` (matching `vulkan/draw.rs:771-786`); if empty, skip.
          - Map each rect via `framebuffer_rect` -> `ScissorRect` list.
          - Compute `projection = crate::transform::output_projection(w as f32, h as f32, frame.presentation_transform)`, `proj_box = crate::transform::project_box(x, y, ew, eh, projection)`, convert `proj_box.to_gl_array()` and `element.tex_transform.to_gl_array()` into `QuadVertexUniforms` (`item_size = [ew, eh, 0.0, 0.0]`), upload via `self.ctx.upload_quad_ubo(&ubo)?` and store in `ubo_bos`.
          - Compute `alpha = crate::render::effective_alpha(element.alpha, element.alpha_multiplier)`.
          - Retain `Rc::clone(&tex.bo)`, record foreign BO handle (if `tex.bo.is_foreign()`), and collect distinct sampled `dmabuf_fds` (deduplicated by `fd.as_raw_fd()` across repeated textures!).
     6. Build PM4 IB:
        - `emit_3d_preamble(&mut pm4, &self.ctx.attr_ring)`.
        - `emit_bind_color_target(&mut pm4, &target_view.cb_regs, w, h)`.
        - If `!clear_scissors.is_empty()`:
          - Upload fullscreen `QuadVertexUniforms` via `self.ctx.upload_quad_ubo(&QuadVertexUniforms::fullscreen())?`, **push it into `ubo_bos`**, bind `gs_no_param` + `ps_solid_fp16`, `emit_blend_mode(BlendMode::None)`, bind GS user data (`attr_ring` + fullscreen UBO VA), bind PS user data (`clear_color` f32 bits), and for each scissor: `emit_scissor`, `emit_draw_quad`.
        - If `!tex_draws.is_empty()`:
          - Bind `gs_1_param` + `ps_tex_fp16`, `emit_blend_mode(BlendMode::Premultiplied)` (matching `VulkanRenderer`!), and for each prepared texture draw:
            - Bind GS user data (`attr_ring` + draw UBO VA).
            - Bind PS user data (`tex.img_rsrc` 8 dw, `build_sq_img_samp_2d(SamplerFilter::Linear)` 4 dw matching `VulkanRenderer`, `alpha.to_bits()`, `0u32`).
            - For each scissor: `emit_scissor`, `emit_draw_quad`.
        - Emit `pm4.pws_cb_flush_and_wait(false, false)` (ensures CB writes are flushed to GL2/memory for subsequent readback or KMS scanout!).
     7. Gather implicit waits & submit:
        - Export implicit `DMA_BUF_SYNC_READ` waits for deduplicated sampled foreign `dmabuf_fds` via `export_implicit_read_waits(&self.ctx.device, &sampled_fd_refs, &mut self.implicit_sync_supported, RendererError::RenderFailed)?`, appending to `wait_objs`.
        - Collect `wait_handles: Vec<u32>`, `foreign_read_bos` (sampled foreign BO handles), and `foreign_write_bos` (`&[target_view.bo.handle()]` if `target_view.bo.is_foreign()` else `&[]`).
        - Submit via `self.submit_pm4_with_sync(&mut pm4, &foreign_read_bos, foreign_write_bos, &wait_handles, Box::new((ubo_bos, sampled_bos, target_view.bo, wait_objs)), RendererError::RenderFailed)?`.
     8. Completion & implicit fence attachment:
        - If `frame.sync_mode == RenderSyncMode::BlockingFinishFallback`:
          - `pending.wait_cpu(Duration::from_secs(5)).map_err(|_| RendererError::RenderFailed)?;`
          - Return `Ok(RenderCompletion::blocking_fallback())`.
        - If `frame.sync_mode == RenderSyncMode::ExplicitInFence`:
          - Try `pending.export_sync_file()`:
            - `Ok(sync_fd)`:
              - Attach `DMA_BUF_SYNC_READ` onto deduplicated sampled foreign `dmabuf_fds`.
              - If `let Some(ref target_fds) = target_view.dmabuf_fds`: attach `DMA_BUF_SYNC_WRITE` onto target's distinct `dmabuf_fds`.
              - Push `pending` into `self.pending_frames`.
              - Return `Ok(RenderCompletion::explicit(sync_fd))`.
            - `Err(err)`:
              - Log warning, fall back to `pending.wait_cpu(Duration::from_secs(5)).map_err(|_| RendererError::RenderFailed)?;`, return `Ok(RenderCompletion::blocking_fallback())`.
   - `readback(&mut self, target: &dyn RenderTarget, rect: RectI, stride: usize, dst: &mut [u8]) -> Result<(), RendererError>`:
     1. `self.reap();`
     2. Resolve target via `resolve_target(target, self.ctx.device.device_id(), RendererError::ReadbackFailed)?`.
     3. Validate bounds identically to `src/render/vulkan/readback.rs:27-44`: reject `rect.width <= 0`, `rect.height <= 0`, `stride < (rect.width as usize).saturating_mul(4)`, overflow in `stride.checked_mul(rect.height as usize)`, `dst.len() < needed`, `rect.x < 0`, `rect.y < 0`, `rect.x.saturating_add(rect.width) > tw`, `rect.y.saturating_add(rect.height) > th` with `RendererError::ReadbackFailed`.
     4. Sync policy: submissions on the same `QueueSubmitter` execute in FIFO order after any earlier `render()` on `self`; when `target_view.is_external` (`let Some(ref target_fds) = target_view.dmabuf_fds`), also export implicit `DMA_BUF_SYNC_READ` waits via `export_implicit_read_waits(&self.ctx.device, &fd_refs, &mut self.implicit_sync_supported, RendererError::ReadbackFailed)?` so any external writer completes before readback.
     5. Choose sampling format for `target_view.format`:
        - `LinearColorFormat::Argb8888 | LinearColorFormat::Xrgb8888` -> `LinearColorFormat::Argb8888` (`dst_sel = 0xF2E`, **preserves raw byte 3**!).
        - `LinearColorFormat::Xrgb2101010` -> `LinearColorFormat::Xrgb2101010` (`dst_sel = 0x32E`, forces `A = 255`!).
        - `LinearColorFormat::Xbgr2101010` -> `LinearColorFormat::Xbgr2101010` (`dst_sel = 0x3AC`, forces `A = 255`!).
        - Any other format -> `target_view.format`.
     6. Build `src_img_rsrc = build_sq_img_rsrc_linear(target_view.surface, LinearTexFormat::Color(sample_fmt)).map_err(|_| RendererError::ReadbackFailed)?`.
     7. Allocate `staging_bo` (`BoDomain::GttCacheable`, `VaZone::Main`, `dst_stride = ((rect.width as u64) * 4).next_multiple_of(256) as u32`, `size = (u64::from(dst_stride) * rect.height as u64).max(4096)`, `align = 256`, `map_cpu = true`, `executable = false`) **declared before `pending_frame`** (so `PendingFrame::drop` drains the GPU before `staging_bo` can drop on error/timeout).
     8. Build `QuadVertexUniforms` with fullscreen clip (`transform_c0 = [2.0, 0.0, 0.0, 0.0]`, `transform_c1 = [0.0, 2.0, 0.0, 0.0]`, `transform_c2 = [-1.0, -1.0, 0.0, 0.0]`) and UV sub-rect (`tex_c0 = [rect.width as f32 / tw as f32, 0.0, 0.0, 0.0]`, `tex_c1 = [0.0, rect.height as f32 / th as f32, 0.0, 0.0]`, `tex_c2 = [rect.x as f32 / tw as f32, rect.y as f32 / th as f32, 0.0, 0.0]`, `item_size = [rect.width as f32, rect.height as f32, 0.0, 0.0]`), upload via `self.ctx.upload_quad_ubo(&ubo)?`, and emit 3D copy into `staging_bo` as `LinearColorFormat::Argb8888` (`B, G, R, A` in memory!) using `gs_1_param` + `ps_tex_fp16` + `SamplerFilter::Nearest` + `alpha = 1.0` + `force_opaque = 0` + `BlendMode::None` + `pws_cb_flush_and_wait(false, false)`.
     9. Submit via `self.submit_pm4_with_sync(&mut pm4, foreign_read_bos, &[], &wait_handles, Box::new((ubo_bo, Rc::clone(&target_view.bo), wait_objs)), RendererError::ReadbackFailed)?`, wait via `pending_frame.wait_cpu(Duration::from_secs(5)).map_err(|_| RendererError::ReadbackFailed)?`, and copy `rect.height` rows of `rect.width * 4` bytes from `staging_bo` into `dst` at `y * stride`.

**Steps:**
1. Create `src/render/amdgpu/renderer.rs` implementing `AmdGpuRenderer` and `Renderer`.
2. Export `pub mod renderer;` and `#[allow(unused_imports)] pub use renderer::AmdGpuRenderer;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `amdgpu_renderer_capabilities_api_and_not_implemented_guards` (on Navi 31: checks `api() == GraphicsApi::AmdGpu`, `explicit_sync == true`, exact 8 sample formats & 4 render formats all with `Modifier::LINEAR`, and `NotImplemented` for `capture_transparent`, `Effect`, non-`None` `TextureMask`, `color`, `yuv`, `linear_blend`, non-zero `alpha_mode` on `Argb8888`, while allowing `alpha_mode != 0` on opaque `Xrgb8888`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Implement linear AmdGpuRenderer with full Renderer trait and sync parity`

---

## Phase 3b.4 — Live Navi 31 Conformance & `VulkanRenderer` Pixel-Comparison Test Suite

**Goal:** Prove full M3b conformance and pixel-for-pixel parity between `AmdGpuRenderer` and `VulkanRenderer` on live Navi 31 across all linear formats, transforms, blending, damage preservation, sync modes, and readback.

**Edit:**
- `src/render/vulkan/device.rs` (widen `#[cfg(test)]` `BlockedSyncFile`, `fd`, and `release` visibility from `pub(super)` to `pub(crate)`)
- `src/render/vulkan/mod.rs` (add `#[cfg(test)] pub(crate) use device::BlockedSyncFile;` and `#[cfg(test)] pub(crate) fn open_blocked_sync_file(&self) -> Result<device::BlockedSyncFile, String>`)
- `src/render/amdgpu/compare_tests.rs` (create, `#[cfg(test)]`)
- `src/render/amdgpu/mod.rs` (add `#[cfg(test)] mod compare_tests;`)

**Test helper note:** To test unsignaled `AcquireSync::SyncFile` and `AcquireSync::TimelinePoint` in `compare_tests.rs`, open a `VulkanRenderer` on the same render node, call `vulkan.open_blocked_sync_file()?`, and for `TimelinePoint` create a `SyncTimeline` on the `DrmFd` and import the blocked sync file into a temporary syncobj via `crate::render::amdgpu::ioctl::syncobj_import_sync_file` + `drm.syncobj_timeline_transfer(...)` (mirroring `src/render/vulkan/mod.rs:509, 665-689`).

**Tests (all skipping gracefully via `open_test_navi31()` / `GbmDevice::new` if no Navi 31 render node is present):**
1. `live_conformance_dmabuf_cache_sync_and_ownership_guards`:
   - `DmaBufId` weak cache (`Rc::ptr_eq` while alive, fresh import after drop).
   - `BlockingFinishFallback` (`used_blocking_fallback == true, in_fence_fd.is_none()`) vs `ExplicitInFence` (`used_blocking_fallback == false, in_fence_fd.is_some()` + `wait_fence`).
   - Unsignaled `SyncFile` & `TimelinePoint` `wait_acquire` holds render completion fence until signaled, then matches expected pixel.
   - Implicit sync: sampling an imported `dma-buf` under an unsignaled acquire attaches `DMA_BUF_SYNC_READ` so `export_sync_file(DMA_BUF_SYNC_WRITE)` is unsignaled until render finishes; rendering into an external `OutputTarget` attaches `DMA_BUF_SYNC_WRITE` on the output `dma-buf`.
   - Foreign/cross-device `Texture` (from a second `AmdGpuRenderer` AND `crate::render::inert_texture()`) logs and skips without failing the frame; foreign/cross-device `RenderTarget` returns `Err(RendererError::RenderFailed)` in `render()` and `Err(RendererError::ReadbackFailed)` in `readback()`.
   - Unaligned linear `DmaBuf` returns `Err(RendererError::UnsupportedFormat)`.
   - Dropping `AmdGpuRenderer` while a frame is in flight waits cleanly without hanging or faulting.
2. `live_compare_vulkan_textured_quads_shm_rgba_and_alpha`:
   - Compares `AmdGpuRenderer` vs `VulkanRenderer` pixel-for-pixel on offscreen targets for: `import_shm` (`ARGB8888`, `XRGB8888` opaque sampling), `upload_rgba` (RGBA->BGRA channel order), `alpha < 255`, `alpha_multiplier`, and `tex_transform` (sub-rect crop + 90°/flip transform).
3. `live_compare_vulkan_blending_transforms_and_damage_preservation`:
   - Layered premultiplied blending, `OutputPresentationTransform::Normal` vs `FlipY`, and multi-frame scanout `preserve_contents: true` damage preservation (verifying untouched pixels survive and damaged rects clear to `OUTPUT_BACKGROUND` / `clear_color`).
4. `live_compare_vulkan_10bit_fp16_and_readback_semantics`:
   - All four 10-bit SHM formats (`Xrgb2101010`, `Argb2101010`, `Xbgr2101010`, `Abgr2101010`) and both FP16 SHM formats (`Abgr16161616f`, `Xbgr16161616f`) compared against `VulkanRenderer` (tolerance `<= 1` LSB).
   - 10-bit linear scanout `OutputTarget` (`Xrgb2101010` and `Xbgr2101010`) clear + render + `readback` expanding to `ARGB8888` with `A = 255`, matching `VulkanRenderer`.
   - `Xrgb8888` linear scanout `OutputTarget` `readback` preserving raw byte-3 identically to `VulkanRenderer`, plus linear `ARGB8888` cursor target with `clear_color: Some([0.0; 4])` and live client `dma-buf` write visibility between frames.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings (including all live Navi 31 conformance and `VulkanRenderer` comparison tests!).

**Commit:** `Add M3b conformance and Vulkan pixel-comparison tests for AmdGpuRenderer`
