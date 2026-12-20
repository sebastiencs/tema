# Milestone 5 Plan: YUV Sampling, Full Color Management Pipeline, and Linear FP16 Blending

## Summary

Complete Milestone 5 of the direct AMDGPU (GFX1100) renderer: two-plane linear YUV (`NV12` / `P010`) `dma-buf` import and sampling (with chroma siting and CPU-baked YUV-to-RGB matrix), an on-demand pure-Rust GFX1100 specialized color/YUV shader compiler and cache covering all 11 admitted transfer functions, 3×4 color matrices, all 3 alpha modes, and perceptual ICtCp tonemapping (branchless to keep VGPR occupancy well within 256), and the FP16 linear-blend intermediate pass reusing `crate::render::blend` (including format-aware FP16 blur inside the linear-blend pass and premultiplied linear-to-output encoding). Verified live on Navi 31 against both `VulkanRenderer` and CPU reference math across YUV, HDR/scRGB/PQ, all 11 TFs, all 3 alpha modes, and `linear_blend`.

## Prerequisites

- Base commit: `amdgpu-renderer` branch with M1, M2, M3a, M3b, and M4 merged and passing (`61/61` `render::amdgpu` tests, `config`, `factory`, `gbm` tests, 0 warnings on `cargo check --bin tema`).
- Zero `amdgpu_isa` IR or encoder changes required: `ImageSampleLz` (`dmask = 0x1` / `0x3` / `0xF`), `pow_safe`, `div_f32`, `sign_f32`, `vlog2_f32`, `vexp2_f32`, `vselect`, `dot3`, `dot4`, `clamp_f32`, and GFX11 `R8Unorm`/`Rg88Unorm`/`R16Unorm`/`Rg1616Unorm`/`Abgr16161616F` descriptors are already implemented and tested.

## Read First

- `AMDGPU_RENDERER_DESIGN.md` (`§2 Public API & Integration Contracts` items 1–5, `§4.1`, `§5 M5`)
- `src/render/shaders_common/color.glsl`
- `src/render/color_pipeline.rs` (`TexturePipelineKey`, `ColorUniforms`, `color_uniforms`, TF/alpha/YUV constants)
- `src/render/blend.rs` (`create_regions`, `intersect_damage`, `retarget_elements`, `encode_from_linear`, `premul_color`, `shadow_coverage`)
- `src/color/{mod.rs, tf.rs, tonemap.rs, yuv.rs}`
- `src/render/vulkan/{draw.rs, texture.rs, compare.rs}`
- `src/render/amdgpu/{mod.rs, resources.rs, renderer.rs, effects.rs, shaders_effects.rs, descriptors.rs, ioctl.rs}`

## What It Is, and What It Is Not

**What works when M5 is done:**
- Two-plane linear `NV12` and `P010` `DmaBuf` import (both shared-BO and disjoint 2-BO) with 256-byte linear offset/stride alignment validation, advertised in `RendererCapabilities::sample_formats` with `Modifier::LINEAR`, plus full chroma siting and YUV-to-RGB matrix conversion.
- On-demand specialized GFX1100 Wave32 shader compilation and caching (`ColorShaderCache`) for every admitted `TexturePipelineKey` (all 11 transfer functions, 3×4 color matrices, all 3 alpha modes, ICtCp perceptual tonemapping, optional YUV sampling, optional rounded-rect mask modes 0–4).
- Full `RenderFrame::linear_blend` FP16 intermediate pass (`Abgr16161616F`) with opaque-region elision, element retargeting, decoded border/shadow colors, format-aware FP16 blur inside the linear pass, and premultiplied linear-to-output transfer pass (working identically under both `OutputPresentationTransform::FlipY` and `OutputPresentationTransform::Normal`).
- Zero remaining `RendererError::NotImplemented` paths in `AmdGpuRenderer`.
- Live Navi 31 pixel-comparison suite against `VulkanRenderer` and CPU reference math across YUV (`NV12`, `P010`, BT.601/BT.709/BT.2020, chroma siting, disjoint 2-BO), all 11 TFs, scRGB/PQ/P3 matrices & ICtCp tonemapping, all 3 alpha modes, and `linear_blend` (including effects + blur inside `linear_blend`).

**Out of scope (deferred to M6):**
- GFX11 64 KiB / 256 KiB tiled and DCC modifiers (M6).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | P010 10-bit-in-high-bits scaling (`65535.0 / 64.0`) is already baked on CPU into `yuv_row0..2` by `src/color/yuv.rs`; `YUV_BT709_LIMITED_8` and `YUV_BT709_LIMITED_10` share identical shader code (`has_yuv: bool`). |
| D2 | All 11 TF decode/encode helpers and `tonemap_ictcp` are lowered branchlessly using `vselect` with explicit NaN/div-by-zero guards on every unselected branch — never wrapping multi-PQ/BT1886 paths inside `If`/`Else` — so `regalloc.rs`'s `extended_interval` keeps VGPR usage well under 256 even on the heaviest combined `YUV + Mask + PQ + Matrix + ICtCp + BT1886` shader. |
| D3 | The chroma `SQ_IMG_RSRC` (`[u32; 8]`) is stored at 32-byte-aligned offset `320` inside `ColorTexturePsUniforms` (`352` bytes) and loaded via `sload_group(ubo_ptr, 320, 8)` when `has_yuv == true`, keeping PS user SGPRs at `14` (`s[0:7]` luma/RGB descriptor, `s[8:11]` sampler, `s[12:13]` UBO pointer, `s14` `prim_mask`). |
| D4 | Linear YUV `DmaBuf`s require `Modifier::LINEAR`, `planes.len() == 2`, even dimensions (`w % 2 == 0 && h % 2 == 0`), and 256-byte aligned `offset` and `stride` on both planes (returning `RendererError::UnsupportedFormat` on violation, Design `§4.1`). |
| D5 | In `linear_blend` Pass 2, the FP16 linear-to-output transfer pass draws `blend_target` onto the output target with **`BlendMode::Premultiplied`** and **`QuadVertexUniforms::fullscreen()`** (exact 1:1 framebuffer copy under both `FlipY` and `Normal`), using `encode_from_linear(output_tf)` and clipped to `blend_clear_scissors`. |
| D6 | `ColorShaderCache` and cached `BlendTarget` sit **after `ctx`** on `AmdGpuRenderer` so `Drop::drop` drains `pending_frames` and frees any USERQ before cached shader/blend BOs drop. |
| D7 | For `linear_blend` Pass 1 and Pass 2, synthesize per-pass `RenderFrame` values (`blend_frame` with `damage: &blend_damage`, `linear_blend: Some(output_tf)` and `direct_frame` with `damage: &direct_damage`, `linear_blend: None`, mirroring `src/render/vulkan/draw.rs:200-235`) so `prepare_effect` and all 5 effect helpers clip strictly to their pass's damage region and decode effect colors automatically without modifying `prepare_effect`'s signature. |

## Versions

No new external crates are added.

## Phase Dependency Graph

```text
Phase 5.1 (Two-plane linear NV12/P010 DmaBuf import, AmdGpuTexture, test YUV dma-buf helper)
    │
    ▼
Phase 5.2 (Pure-Rust GFX1100 specialized Color + YUV shader compiler & ColorShaderCache + llvm-mc tests)
    │
    ▼
Phase 5.3 (Wire YUV, full color pipeline, and FP16 linear_blend intermediate into AmdGpuRenderer)
    │
    ▼
Phase 5.4 (Live Navi 31 YUV, HDR/color/11-TF, alpha-mode, and linear_blend Vulkan comparison suite)
```

---

## Phase 5.1 — Two-Plane Linear YUV (`NV12` / `P010`) `DmaBuf` Import

**Goal:** Extend `AmdGpuTexture` and `import_dmabuf_texture` in `src/render/amdgpu/resources.rs` to import two-plane linear `NV12` and `P010` `DmaBuf`s (shared-BO or disjoint 2-BO) with strict 256-byte linear alignment validation, plus a reusable test helper for creating exportable linear YUV `dma-buf`s on `/dev/dri/renderD*`.

**Edit:**
- `src/render/amdgpu/resources.rs`
- `src/render/amdgpu/renderer.rs` (populate new `AmdGpuTexture` fields in `capture_transparent`)

**Contracts:**

1. Extend `AmdGpuTexture` in `src/render/amdgpu/resources.rs`:
   ```rust
   #[derive(Clone)]
   pub(crate) struct AmdGpuTexture {
       pub device_id: RenderDeviceId,
       pub bo: Rc<GpuBo>,
       pub chroma_bo: Option<Rc<GpuBo>>,
       pub surface: LinearSurfaceDesc,
       pub format: LinearColorFormat, // Argb8888 placeholder for YUV (unused when yuv_mode != 0)
       pub img_rsrc: [u32; 8],
       pub chroma_img_rsrc: Option<[u32; 8]>,
       pub is_opaque_format: bool,
       pub yuv_mode: u32,
       pub yuv_size: [f32; 2],
       /// Deduplicated foreign dma-buf plane fds (empty for SHM/RGBA uploads).
       pub dmabuf_fds: Rc<Vec<OwnedFd>>,
   }
   ```
   - Update `fmt::Debug for AmdGpuTexture` to also log `yuv_mode`, `yuv_size`, and `chroma_bo_handle` (`self.chroma_bo.as_ref().map(|b| b.handle())`).
   - Update `Texture` impl for `AmdGpuTexture`:
     ```rust
     impl Texture for AmdGpuTexture {
         fn yuv_mode(&self) -> u32 {
             self.yuv_mode
         }

         fn yuv_size(&self) -> [f32; 2] {
             self.yuv_size
         }
     }
     ```
   - Update all existing RGB `AmdGpuTexture` constructions (`import_dmabuf_texture` and `upload_linear_texture` in `resources.rs`, plus `capture_transparent` in `renderer.rs`) to initialize `chroma_bo: None`, `chroma_img_rsrc: None`, `yuv_mode: 0`, `yuv_size: [0.0, 0.0]`.

2. Two-plane linear YUV import in `import_dmabuf_texture`:
   - Match `source.format.drm`:
     - `DrmFourcc::Nv12` → `(YUV_BT709_LIMITED_8, LinearTexFormat::R8Unorm, LinearTexFormat::Rg88Unorm)` (plane 0 bpp = `1`, plane 1 bpp = `2`).
     - `DrmFourcc::P010` → `(YUV_BT709_LIMITED_10, LinearTexFormat::R16Unorm, LinearTexFormat::Rg1616Unorm)` (plane 0 bpp = `2`, plane 1 bpp = `4`).
   - Validate in order:
     - `if source.width <= 0 || source.height <= 0 || source.planes.is_empty()` → `Err(RendererError::ImportFailed)`.
     - `if source.modifier != Modifier::LINEAR` → `Err(RendererError::UnsupportedFormat)`.
     - `if source.planes.len() != 2` → `Err(RendererError::UnsupportedFormat)`.
     - `let w = source.width as u32; let h = source.height as u32;`
     - `if w % 2 != 0 || h % 2 != 0 || w > GFX11_MAX_DIM || h > GFX11_MAX_DIM` → `Err(RendererError::UnsupportedFormat)`.
   - Chroma dimensions: `cw = w / 2`, `ch = h / 2`.
   - For plane `0` `(w, h, luma_fmt, luma_bpp)` and plane `1` `(cw, ch, chroma_fmt, chroma_bpp)`:
     - Check `u64::from(plane.offset) % GFX11_LINEAR_ALIGN_BYTES == 0`, `u64::from(plane.stride) % GFX11_LINEAR_ALIGN_BYTES == 0`, `plane.stride % bpp == 0`, `plane.stride / bpp >= pw`, `plane.stride / bpp <= GFX11_MAX_DIM` → else `Err(RendererError::UnsupportedFormat)`.
     - Compute `min_size = u64::from(plane.offset).checked_add(u64::from(plane.stride).checked_mul(u64::from(ph)).ok_or(RendererError::ImportFailed)?).ok_or(RendererError::ImportFailed)?`.
     - Import via `device.import_dmabuf_bo(plane.fd.as_fd(), min_size).map_err(|_| RendererError::ImportFailed)?` (automatically shares GEM handle + VA when planes refer to the same kernel `dma_buf`, and maps distinct VAs when disjoint).
     - Build `surface_va = bo.va().ok_or(RendererError::ImportFailed)?.checked_add(u64::from(plane.offset)).ok_or(RendererError::ImportFailed)?`, `LinearSurfaceDesc { va: surface_va, width: pw, height: ph, stride_bytes: plane.stride }`, and `build_sq_img_rsrc_linear(surface, tex_fmt).map_err(|_| RendererError::UnsupportedFormat)?`.
   - Collect `dmabuf_fds = Rc::new(distinct_plane_fds(&source.planes).map_err(|_| RendererError::ImportFailed)?)`.
   - Construct `AmdGpuTexture` with:
     - `device_id: device.device_id()`,
     - `bo: Rc::new(luma_bo)`,
     - `chroma_bo: Some(Rc::new(chroma_bo))`,
     - `surface: luma_surface`,
     - `format: LinearColorFormat::Argb8888` (placeholder unused when `yuv_mode != 0`),
     - `img_rsrc: luma_img_rsrc`,
     - `chroma_img_rsrc: Some(chroma_img_rsrc)`,
     - `is_opaque_format: true`,
     - `yuv_mode`,
     - `yuv_size: [w as f32, h as f32]`,
     - `dmabuf_fds`.

3. Test helper `#[cfg(test)] pub(crate) fn make_test_linear_yuv_dmabuf(drm_fd: RawFd, fourcc: DrmFourcc, width: u32, height: u32, luma_rows: &[u8], chroma_rows: &[u8], disjoint: bool) -> Result<DmaBuf, String>` in `src/render/amdgpu/resources.rs` (reused by Phase 5.1 and Phase 5.4; accepts `dev.raw_fd()` or `rig.drm.as_raw_fd()` directly):
   - Note: GBM on Navi 31 rejects `NV12`/`P010`, `AmdGpuDevice::alloc_bo` sets `AMDGPU_GEM_CREATE_VM_ALWAYS_VALID` (which rejects `PRIME_HANDLE_TO_FD` with `-EPERM`), and `DRM_IOCTL_MODE_CREATE_DUMB` requires `/dev/dri/card*`.
   - Callers pass raw byte slices (`luma_rows`: `h` tightly-packed rows of `w * luma_bpp` bytes; `chroma_rows`: `(h / 2)` tightly-packed rows of `(w / 2) * chroma_bpp` bytes; for `P010` each `u16` sample is already shifted into the high 10 bits, e.g. `(val << 6).to_le_bytes()`).
   - Compute 256-byte aligned strides `luma_stride = (w * luma_bpp).next_multiple_of(256)` and `chroma_stride = ((w / 2) * chroma_bpp).next_multiple_of(256)`, and round every GEM `bo_size` up to `4096` (`raw_size.next_multiple_of(4096)`) with `alignment = 4096` so `import_dmabuf_bo`'s `bo_size % page_size == 0` check passes.
   - Allocate exportable linear GTT BO(s) directly on `drm_fd` (`/dev/dri/renderD*`) using `ioctl::gem_create(drm_fd, bo_size, 4096, AMDGPU_GEM_DOMAIN_GTT, AMDGPU_GEM_CREATE_CPU_GTT_USWC)` (no `VM_ALWAYS_VALID`), map via `ioctl::gem_mmap_offset` + `libc::mmap`, copy plane rows into the 256B-strided buffer, unmap, export `dma-buf` fd via `drm_ffi::gem::handle_to_fd(BorrowedFd::borrow_raw(drm_fd), handle, libc::O_CLOEXEC as u32)`, and immediately close the temporary GEM handle with `ioctl::gem_close`.
   - Support both `disjoint: false` (one BO: luma at offset `0`, chroma at offset `(luma_stride * h).next_multiple_of(256)`, dup'd fd) and `disjoint: true` (two independent BOs, each at offset `0`, with distinct fds).

**Steps:**
1. Extend `AmdGpuTexture`, `Debug`, `Texture` impl, and existing RGB constructors in `src/render/amdgpu/resources.rs`, and update `capture_transparent` in `src/render/amdgpu/renderer.rs`.
2. Implement two-plane linear `NV12` / `P010` import in `import_dmabuf_texture`.
3. Add `#[cfg(test)] pub(crate) fn make_test_linear_yuv_dmabuf(...)` in `src/render/amdgpu/resources.rs`.
4. Update `resources_reject_unaligned_dmabuf_nonlinear_and_foreign_device` (replace the M3b "NV12 rejected as unsupported" check with odd-dimension, 1-plane NV12, unaligned chroma offset, and unaligned chroma stride rejection checks) and add `live_import_linear_nv12_and_p010_dmabuf_on_navi31`.

**Tests:**
- `resources_reject_unaligned_dmabuf_nonlinear_and_foreign_device` (verifies rejection of odd-dimension NV12, 1-plane NV12, unaligned chroma offset, and unaligned chroma stride).
- `live_import_linear_nv12_and_p010_dmabuf_on_navi31` (imports both shared-BO and disjoint 2-BO linear `NV12` and `P010` `dma-buf`s on live Navi 31, verifying `yuv_mode()`, `yuv_size()`, `is_opaque_format`, `dmabuf_fds.len()` (1 for shared, 2 for disjoint), and valid luma + chroma `SQ_IMG_RSRC`s).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add two-plane linear NV12 and P010 dma-buf import to AmdGpuTexture`

---

## Phase 5.2 — Pure-Rust GFX1100 Specialized Color & YUV Shader Compiler and Cache

**Goal:** Implement the pure-Rust GFX1100 Wave32 specialized color/YUV pixel shader compiler (`ColorShaderKey`, `ColorTexturePsUniforms`, all 11 TFs, 3×4 matrix, 3 alpha modes, branchless ICtCp tonemapping, two-plane YUV sampling with chroma siting, optional rounded-rect mask modes 0–4) and `ColorShaderCache`, verified via `llvm-mc`.

**Edit:**
- `src/render/amdgpu/shaders_color.rs` (create)
- `src/render/amdgpu/mod.rs` (export `pub mod shaders_color;`)

*(Note: `emit_rounded_rect_coverage`, `emit_rounded_rect_coverage_grown`, and `emit_point_in_rect` in `shaders_effects.rs` are already `pub fn`; `shaders_effects.rs` needs no edits.)*

**Contracts:**

In `src/render/amdgpu/shaders_color.rs`:

1. **`ColorShaderKey`:**
   ```rust
   #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
   pub struct ColorShaderKey {
       pub src_tf: u32,
       pub dst_tf: u32,
       pub has_matrix: bool,
       pub alpha_mode: u32,
       pub has_yuv: bool,
       pub tonemap: bool,
       pub has_mask: bool,
   }
   ```
   - `pub fn from_pipeline_key(key: TexturePipelineKey, has_mask: bool) -> Result<Self, String>`:
     - Reject `!key.is_admitted()` with `Err(...)`.
     - Sets `has_yuv: key.yuv_mode != YUV_NONE`.

2. **`ColorTexturePsUniforms` (`#[repr(C, align(16))]`, 352 bytes, zero-`unsafe` `pub fn to_le_bytes(&self) -> [u8; 352]`):**
   - Offset `0`: `outer_rect: [f32; 4]`
   - Offset `16`: `inner_rect: [f32; 4]`
   - Offset `32`: `radii_powers: [f32; 4]`
   - Offset `48`: `alpha_pad: [f32; 4]` (`[alpha, 0.0, 0.0, 0.0]`)
   - Offset `64`: `clip_mode_pad: [u32; 4]` (`[clip_mode, 0, 0, 0]`)
   - Offset `80`: `color_matrix: [[f32; 4]; 3]` (48 bytes; rows at offsets `80`, `96`, `112`)
   - Offset `128`: `tf_params: [f32; 4]` (`[src_bt1886_lb_over_lw, dst_bt1886_lb_over_lw, src_power_exponent, dst_power_exponent]`; scalar `sload32` offsets `128`, `132`, `136`, `140`)
   - Offset `144`: `tonemap_params: [f32; 4]` (`[tonemap_max, tonemap_dst_max, tonemap_dst_min, tonemap_dst_ref]`; offsets `144`, `148`, `152`, `156`)
   - Offset `160`: `tonemap_to_lms: [[f32; 4]; 3]` (48 bytes; rows at offsets `160`, `176`, `192`)
   - Offset `208`: `tonemap_from_lms: [[f32; 4]; 3]` (48 bytes; rows at offsets `208`, `224`, `240`)
   - Offset `256`: `yuv_size_site: [f32; 4]` (`[yuv_w, yuv_h, yuv_site_x, yuv_site_y]`)
   - Offset `272`: `yuv_rows: [[f32; 4]; 3]` (48 bytes; rows at offsets `272`, `288`, `304`)
   - Offset `320`: `chroma_img_rsrc: [u32; 8]` (32 bytes, 32-byte aligned inside UBO)
   - `const _: () = assert!(core::mem::size_of::<ColorTexturePsUniforms>() == 352);`

3. **`build_color_texture_ps(key: ColorShaderKey) -> Result<CompiledShader, CompileError>`:**
   - Validate `key` upfront: if `key.src_tf` or `key.dst_tf` is not one of the 11 admitted TF IDs, or `key.alpha_mode > ALPHA_STRAIGHT`, return `Err(CompileError::InvalidOperand(...))` (never panic or silently fall through).
   - `ShaderStage::Ps { user_sgpr_count: 14, num_params: 1, col_format_fp16_packed: true }`.
   - User data ABI:
     - `s[0:7]`: primary `SQ_IMG_RSRC` (`[u32; 8]`, luma for YUV or RGBA texture)
     - `s[8:11]`: `SQ_IMG_SAMP` (`[u32; 4]`)
     - `s[12:13]`: 64-bit GPU VA of `ColorTexturePsUniforms`
     - *(Hardware `prim_mask` arrives in `s14`.)*
   - **Live-range / VGPR discipline:** Do NOT interpolate `u, v` or load color/tonemap/YUV/alpha uniforms before the mask `discard_if`. Interpolate `u, v` after the mask block, and load each stage's UBO fields lazily inside that stage so `regalloc.rs`'s `extended_interval` never extends color/sampling temporaries across the mask `If..EndIf` blocks.
   - Exact lowering stages (matching `src/render/vulkan/shaders/texture.frag` and `src/render/shaders_common/color.glsl` verbatim):
     1. **Mask (only emitted when `key.has_mask == true`):** interpolate `lx = interp_param(0, 2)`, `ly = interp_param(0, 3)`, run the exact flat two-pass rounded-rect coverage from `shaders_effects.rs` (reusing `emit_rounded_rect_coverage`, `emit_rounded_rect_coverage_grown`, `emit_point_in_rect`), then `b.discard_if(coverage <= 0.0)`. When `key.has_mask == false`, omit mask code and set `coverage = 1.0`.
     2. **Sampling (after mask `discard_if`):** interpolate `u = interp_param(0, 0)`, `v = interp_param(0, 1)`.
        - If `key.has_yuv == true`:
          - Load `yuv_size_site` (offset `256`), `yuv_rows[0..3]` (offsets `272`, `288`, `304`), and `chroma_desc = b.sload_group(ubo_ptr, 320, 8)`.
          - Compute `luma_x = u * yuv_w - 0.5`, `luma_y = v * yuv_h - 0.5`; `chroma_x = (luma_x - site_x) * 0.5`, `chroma_y = (luma_y - site_y) * 0.5`; `chroma_u = b.div_f32(chroma_x + 0.5, vmax(yuv_w * 0.5, 1.0))`, `chroma_v = b.div_f32(chroma_y + 0.5, vmax(yuv_h * 0.5, 1.0))`.
          - Build `luma_uv = b.vgroup_from(&[u, v])`, sample `y_grp = b.image_sample_lz(luma_uv, primary_desc, samp_desc, 0x1)` (`dmask = 0x1` → 1 VGPR); build `chroma_uv = b.vgroup_from(&[chroma_u, chroma_v])`, sample `cbcr_grp = b.image_sample_lz(chroma_uv, chroma_desc, samp_desc, 0x3)` (`dmask = 0x3` → 2 VGPRs).
          - Compute `r = dot4(row0, [y, cb, cr, 1.0])`, `g = dot4(row1, ...)`, `b = dot4(row2, ...)`, `a = 1.0`.
        - Else (`key.has_yuv == false`):
          - Build `uv = b.vgroup_from(&[u, v])`, sample `rgba = b.image_sample_lz(uv, primary_desc, samp_desc, 0xF)` → `[r, g, b, a]`.
     3. **Color Pipeline (`needs_color_path = key.src_tf != key.dst_tf || key.has_matrix || key.alpha_mode != ALPHA_PREMUL_ELECTRICAL || key.tonemap`):**
        - When `needs_color_path`:
          - Always run the full `color.glsl:356-375` sequence (no unsafe `ALPHA_STRAIGHT` identity shortcut, because `TF_POWER`, `TF_BT1886`, `TF_LOG100`, and `TF_LOG316` are not identities under `encode_tf(tf, decode_tf(tf, x))`):
            - `safe_a = vmax(a, 0.0001)` (`COLOR_ALPHA_EPS`).
            - If `key.alpha_mode == ALPHA_PREMUL_ELECTRICAL`: `rgb = div_f32(rgb, safe_a)`.
            - Decode `rgb` via branchless `emit_decode_tf(b, key.src_tf, rgb, ubo_ptr)` (loading `sload32(ubo_ptr, 128)` for `TF_BT1886` or `sload32(ubo_ptr, 136)` for `TF_POWER`).
            - If `key.alpha_mode == ALPHA_PREMUL_OPTICAL`: `rgb = div_f32(rgb, safe_a)`.
            - If `key.has_matrix`: load `color_matrix` (offsets `80`, `96`, `112`), compute `dot4(row, [r, g, b, 1.0])`.
            - If `key.tonemap`: load `tonemap_params` (offset `144`), `tonemap_to_lms` (offsets `160`, `176`, `192`), `tonemap_from_lms` (offsets `208`, `224`, `240`); run branchless `emit_tonemap_ictcp` (matching `color.glsl:306-342`, guarding `span = vmax(dst_max - dst_min, 1e-6)`, `dst_ref_safe = vmax(dst_ref, 1e-6)`, `src_scale_safe = vmax(src_scale, 1e-6)`, blending shoulder result vs clamped result via `vselect(tonemap_max < dst_max * 1.01, clamped, shoulder)`).
            - Encode `rgb` via branchless `emit_encode_tf(b, key.dst_tf, rgb, ubo_ptr)` (loading `sload32(ubo_ptr, 132)` for `TF_BT1886` or `sload32(ubo_ptr, 140)` for `TF_POWER`).
            - Re-premultiply: `rgb *= a`.
     4. **Branchless NaN / div-by-zero guard contracts for all 11 TFs (mandatory under D2):**
        - `signed_pow(v, exp)`: `sign_f32(v) * pow_safe(vabs_f32(v), exp)` (matches `color.glsl:64-66`).
        - `TF_GAMMA22`: decode `signed_pow(v, 2.2)`, encode `signed_pow(v, 1.0 / 2.2)`.
        - `TF_GAMMA28`: decode `signed_pow(v, 2.8)`, encode `signed_pow(v, 1.0 / 2.8)`.
        - `TF_EXT_LINEAR`: identity.
        - `TF_ST428`: decode `signed_pow(v, 2.6) * (52.37 / 48.0)`, encode `signed_pow(v * (48.0 / 52.37), 1.0 / 2.6)`.
        - `TF_POWER`: decode `signed_pow(v, src_power_exp)`; encode `signed_pow(v, div_f32(1.0, vmax(dst_power_exp, 1e-6)))`.
        - `TF_COMPOUND_POWER_2_4` (comparison operator **`CmpOp::Le`**):
          - Decode: `vselect(v <= 0.04045, v * (1.0 / 12.92), pow_safe(vmax((v + 0.055) * (1.0 / 1.055), 0.0), 2.4))`.
          - Encode: `vselect(v <= 0.0031308, v * 12.92, 1.055 * pow_safe(vmax(v, 0.0), 1.0 / 2.4) - 0.055)`.
        - `TF_ST240` (comparison operator **`CmpOp::Lt`**):
          - Decode: `vselect(v < 0.0913, v * 0.25, pow_safe(vmax((v + 0.1115) * (1.0 / 1.1115), 0.0), 1.0 / 0.45))`.
          - Encode: `vselect(v < 0.0913 * 0.25, v * 4.0, 1.1115 * pow_safe(vmax(v, 0.0), 0.45) - 0.1115)`.
        - `TF_BT1886`:
          - Let `lb = load_f32` (`128` for decode, `132` for encode), `lb_pos = vmax(lb, 0.0)`, `lb_pow = pow_safe(lb_pos, 1.0 / 2.4)`.
          - Decode: `signed = signed_pow(v, 2.4)`; `a1 = div_f32(1.0, vmax(1.0 - lb_pos, 1e-6))`; `a2 = 1.0 - lb_pow`; `lifted = vmax(a2 * v + lb_pow, 0.0)`; `black = a1 * (pow_safe(lifted, 2.4) - lb_pos)`; select `vselect(lb <= 0.0, signed, black)`.
          - Encode: `signed = signed_pow(v, 1.0 / 2.4)`; `a1 = div_f32(1.0, vmax(1.0 - lb_pow, 1e-6))`; `a2 = 1.0 - lb_pos`; `lifted = vmax(a2 * v + lb_pos, 0.0)`; `black = a1 * (pow_safe(lifted, 1.0 / 2.4) - lb_pow)`; select `vselect(lb <= 0.0, signed, black)`.
        - `TF_LOG100`:
          - Decode: `vselect(v <= 0.0, 0.0, vexp2_f32((v - 1.0) * (2.0 * LOG2_10)))`.
          - Encode: `vselect(v < 0.01, 0.0, 1.0 + vlog2_f32(vmax(v, 0.01)) * (1.0 / (2.0 * LOG2_10)))`.
        - `TF_LOG316`:
          - Threshold `LOG316_MIN = 10.0_f32.sqrt() / 1000.0`.
          - Decode: `vselect(v <= 0.0, 0.0, vexp2_f32((v - 1.0) * (2.5 * LOG2_10)))`.
          - Encode: `vselect(v < LOG316_MIN, 0.0, 1.0 + vlog2_f32(vmax(v, LOG316_MIN)) * (1.0 / (2.5 * LOG2_10)))`.
        - `TF_ST2084_PQ`:
          - Decode channel: `p = pow_safe(vmax(v, 0.0), 1.0 / 78.84375)`; `num = vmax(p - 0.8359375, 0.0)`; `den = vmax(18.8515625 - 18.6875 * p, 1e-6)`; `out = pow_safe(div_f32(num, den), 1.0 / 0.1593017578125)`; `vselect(v <= 0.0, 0.0, out)`.
          - Encode channel: `y = pow_safe(vmax(v, 0.0), 0.1593017578125)`; `pow_safe(div_f32(0.8359375 + 18.8515625 * y, 1.0 + 18.6875 * y), 78.84375)`.
     5. **Window opacity & coverage:** load `alpha` (`sload32(ubo_ptr, 48)`); `scale = alpha * coverage`; output `[r * scale, g * scale, b * scale, a * scale]` via `export_mrt0`.

4. **`ColorShaderCache`:**
   ```rust
   pub struct ColorShaderCache {
       device: Rc<AmdGpuDevice>,
       shaders: HashMap<ColorShaderKey, Rc<GpuShader>>,
   }
   impl ColorShaderCache {
       pub fn new(device: Rc<AmdGpuDevice>) -> Self;
       pub fn get_or_compile(&mut self, key: ColorShaderKey) -> Result<Rc<GpuShader>, String>;
   }
   ```

**Steps:**
1. Create `src/render/amdgpu/shaders_color.rs` with `ColorShaderKey`, `ColorTexturePsUniforms`, all 11 branchless TF decode/encode helpers, branchless `emit_tonemap_ictcp`, two-plane YUV sampling, `build_color_texture_ps`, and `ColorShaderCache`.
2. Export `pub mod shaders_color;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `all_11_tfs_yuv_tonemap_and_heaviest_color_shader_compile_and_disassemble`: compiles every single one of the 11 TFs as `src_tf -> ExtLinear` and `ExtLinear -> dst_tf`, all 3 alpha modes, YUV, AND the heaviest combined shader `has_yuv=true, has_mask=true, src_tf=TF_ST2084_PQ, dst_tf=TF_BT1886, has_matrix=true, tonemap=true, alpha_mode=1`, asserting `num_vgprs <= 256`, `num_sgprs <= 106`, and clean `llvm-mc -mcpu=gfx1100` disassembly.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add pure-Rust GFX1100 color pipeline and YUV specialized shader compiler`

---

## Phase 5.3 — Wire YUV, Full Color Pipeline, and FP16 `linear_blend` into `AmdGpuRenderer`

**Goal:** Advertise `NV12`/`P010` in `AmdGpuRenderer::capabilities`, execute YUV and color-managed texture draws via `ColorShaderCache`, and implement the full FP16 `linear_blend` intermediate pass (including format-aware FP16 blur and premultiplied linear-to-output encoding), removing all remaining `RendererError::NotImplemented` paths.

**Edit:**
- `src/render/amdgpu/effects.rs` (add `PreparedColorTexturedDraw` and `RenderOp::ColorTextured(PreparedColorTexturedDraw)`)
- `src/render/amdgpu/renderer.rs` (add `Nv12`/`P010` to `capabilities.sample_formats`, hold `color_shaders: ColorShaderCache` and `blend_target: Option<BlendTarget>` after `ctx`, implement color/YUV draw prep and two-pass `linear_blend`, remove M5 `NotImplemented` guards, update `renderer.rs` tests)

**Contracts:**

1. **`effects.rs` additions (keeping `prepare_effect` signature unchanged per D7; import `GpuShader` from `super::pipeline`):**
   ```rust
   pub(super) struct PreparedColorTexturedDraw {
       pub shader: Rc<GpuShader>,
       pub quad_ubo_va: u64,
       pub ps_ubo_va: u64,
       pub img_rsrc: [u32; 8],
       pub scissors: Vec<ScissorRect>,
   }
   ```
   Add `ColorTextured(PreparedColorTexturedDraw)` to `pub(super) enum RenderOp`.

2. **`AmdGpuRenderer` capabilities, fields & lifetime safety:**
   - `capabilities.sample_formats`: all 10 `CLIENT_FORMATS` (`Argb8888`, `Xrgb8888`, `Argb2101010`, `Xrgb2101010`, `Abgr2101010`, `Xbgr2101010`, `Abgr16161616f`, `Xbgr16161616f`, `Nv12`, `P010`), each with `vec![Modifier::LINEAR.as_u64()]`.
   - Field drop order: `pending_frames` → ... → `ctx` → `effect_shaders` → `color_shaders` → `blend_target: Option<BlendTarget>` (`BlendTarget { bo: Rc<GpuBo>, surface: LinearSurfaceDesc, cb_regs: CbColorTargetRegs, img_rsrc: [u32; 8] }`, linear VRAM `Abgr16161616F`, `stride = (w * 8).next_multiple_of(256)`).
   - Remove all M5 `RendererError::NotImplemented` checks (`AmdGpuRenderer` now implements 100% of `Renderer`).
   - **Owned foreign `dma-buf` fd tracking across passes:** Replace `sampled_fd_refs: Vec<&OwnedFd>` with `sampled_dmabuf_fds: Vec<Rc<Vec<OwnedFd>>>` (pushing `Rc::clone(&tex.dmabuf_fds)` whenever a texture contributes new raw fds, deduplicating via `seen_raw_fds: HashSet<RawFd>`). Right before `export_implicit_read_waits` and `attach_implicit_fence`, build `sampled_fd_refs: Vec<&OwnedFd>` (deduplicated by `RawFd`) borrowing from `sampled_dmabuf_fds`. This works cleanly across Pass 1's local `retargeted` `Vec<FrameElement>` and Pass 2 without lifetime conflicts.
   - **BO retention:** Push `Rc::clone(&bt.bo)` into `sampled_bos: Vec<Rc<GpuBo>>` (NOT `scratch_bos: Vec<GpuBo>`) so `BlendTarget`'s VRAM BO stays alive for the submitted frame without type mismatch.

3. **Texture element dispatch & PM4 emission:**
   - Compute `let mut key = TexturePipelineKey::from_color(element.color.as_deref(), true);`
   - `key.yuv_mode = tex.yuv_mode;`
   - `if !tex.is_opaque_format { key.alpha_mode = element.alpha_mode; }`
   - Validate `if !key.is_admitted() { return Err(RendererError::RenderFailed); }`.
   - If `key.selects_current_shader()` (identity RGBA, `yuv_mode == 0`, `alpha_mode == 0`, no matrix/TF/tonemap): use fast M3b/M4 path (`RenderOp::Textured`).
   - Else:
     - `let color_key = ColorShaderKey::from_pipeline_key(key, element.mask != TextureMask::None).map_err(|e| { log::warn!("amdgpu invalid color shader key: {e}"); RendererError::RenderFailed })?;`
     - `let shader = color_shaders.get_or_compile(color_key).map_err(|e| { log::warn!("amdgpu color shader compile failed: {e}"); RendererError::RenderFailed })?;`
     - Build `ColorTexturePsUniforms` from `masked_texture_ps_uniforms(&element.mask, effective_alpha)`, `color_uniforms(element.color.as_deref())`, `yuv_conversion = element.yuv.unwrap_or_else(|| ColorRepresentation::default().yuv_conversion(tex.yuv_mode == YUV_BT709_LIMITED_10))`, `tex.yuv_size`, and `tex.chroma_img_rsrc.unwrap_or([0; 8])`, upload via `upload_ubo_bytes_with_va`, and emit `RenderOp::ColorTextured(PreparedColorTexturedDraw { shader, quad_ubo_va, ps_ubo_va, img_rsrc: tex.img_rsrc, scissors })`.
   - Retain `Rc::clone(&tex.bo)` AND (if `Some(ref chroma_bo) = tex.chroma_bo`) `Rc::clone(chroma_bo)` in `sampled_bos`, push `tex.bo.handle()` (if `tex.bo.is_foreign()`) and `chroma_bo.handle()` (if `chroma_bo.is_foreign()`) to `foreign_read_bos`, and track `tex.dmabuf_fds` in `sampled_dmabuf_fds`.
   - PM4 emission for `RenderOp::ColorTextured(draw)`:
     - `emit_bind_shaders(&mut pm4, &ctx.gs_1_param, &draw.shader);`
     - `emit_blend_mode(&mut pm4, BlendMode::Premultiplied);`
     - `emit_gs_user_data_ubo(&mut pm4, &attr_rsrc, draw.quad_ubo_va);`
     - `emit_ps_img_ubo_user_data(&mut pm4, &draw.img_rsrc, &samp_linear, draw.ps_ubo_va);`
     - For `&scissor` in `&draw.scissors`: `emit_scissor(&mut pm4, scissor); emit_draw_quad(&mut pm4);`.

4. **Two-pass `RenderFrame::linear_blend` inside the same PM4 IB:**
   - Extract a free/associated helper `prepare_and_emit_pass(...)` taking split borrows (`ctx: &Basic3dContext`, `effect_shaders: &EffectShaders`, `color_shaders: &mut ColorShaderCache`, `pm4: &mut Pm4Builder`, `target_view: &TargetView`, `pass_frame: &RenderFrame<'_>`, `clear_scissors: &[ScissorRect]`, `clear_color: [f32; 4]`, `ubo_bos: &mut Vec<GpuBo>`, `scratch_bos: &mut Vec<GpuBo>`, `sampled_bos: &mut Vec<Rc<GpuBo>>`, `foreign_read_bos: &mut Vec<u32>`, `sampled_dmabuf_fds: &mut Vec<Rc<Vec<OwnedFd>>>`, `seen_raw_fds: &mut HashSet<RawFd>`) — avoiding `&mut self` borrow conflicts against `target_view` / `blend_target`.
   - Inside `prepare_and_emit_pass`:
     - Resolves textures from `pass_frame.recipe.elements` via `downcast_texture(element.texture.as_ref(), device_id)` (which logs `log::error!` and skips foreign/cross-device textures, matching Design `§2` item 2 and M3b), prepares `RenderOp`s clipped strictly to `pass_frame.damage`, calls `prepare_effect(ctx, target_view, projection, pass_frame, element, ubo_bos, scratch_bos)?` (so all 5 effects automatically use `pass_frame.damage` and `pass_frame.linear_blend`!), binds `target_view.cb_regs`, emits clear quads for `clear_scissors`, and emits all `RenderOp`s (including `RenderOp::ColorTextured` and format-aware `RenderOp::Blur`).
   - In `render()`:
     - Resolve `target_view` via `resolve_target(target, self.ctx.device.device_id(), RendererError::RenderFailed)?` (foreign/cross-device `RenderTarget` fails closed; foreign/cross-device `Texture` elements are logged and skipped inside `prepare_and_emit_pass`).
     - `let use_linear_blend = matches!(frame.linear_blend, Some(tf) if tf != TransferFunction::ExtLinear);`
     - If `use_linear_blend`:
       - `let output_tf = frame.linear_blend.unwrap();`
       - `let regions = crate::render::blend::create_regions(&frame.recipe.elements, output_bounds, true);`
       - `let blend_damage = crate::render::blend::intersect_damage(&regions.blend, frame.damage);`
       - If `!blend_damage.is_empty()`:
         - Ensure `self.blend_target` matches `(w, h)` (linear VRAM `Abgr16161616F`). Build a value `blend_view = TargetView { bo: Rc::clone(&bt.bo), surface: bt.surface, format: LinearColorFormat::Abgr16161616F, cb_regs: bt.cb_regs, is_external: false, default_clear_color: [0.0; 4], dmabuf_fds: None }`, copy `blend_img_rsrc = bt.img_rsrc`, and push `Rc::clone(&bt.bo)` into `sampled_bos`.
         - **Pass 1 (into `blend_view`):**
           - Compute `blend_clear_scissors` = `blend_damage` rects intersected with `output_bounds`, mapped via `framebuffer_rect` + `amdgpu_scissor`.
           - `let retargeted = crate::render::blend::retarget_elements(&frame.recipe.elements, output_tf);`
           - `let blend_recipe = OutputFrameRecipe { elements: retargeted };`
           - Synthesize `blend_frame = RenderFrame { recipe: &blend_recipe, damage: &blend_damage, preserve_contents: true, presentation_transform: frame.presentation_transform, sync_mode: frame.sync_mode, clear_color: Some([0.0, 0.0, 0.0, 0.0]), blur_reference: frame.blur_reference, linear_blend: Some(output_tf) }`.
           - Call `prepare_and_emit_pass(..., &blend_view, &blend_frame, &blend_clear_scissors, [0.0, 0.0, 0.0, 0.0], ...)?;`.
           - Emit `pm4.pws_cb_flush_and_wait(false, false);`.
         - **Pass 2 (into `target_view`):**
           - `let direct_damage = crate::render::blend::intersect_damage(&regions.direct, frame.damage);`
           - Synthesize `direct_frame = RenderFrame { recipe: frame.recipe, damage: &direct_damage, preserve_contents: frame.preserve_contents, presentation_transform: frame.presentation_transform, sync_mode: frame.sync_mode, clear_color: frame.clear_color, blur_reference: frame.blur_reference, linear_blend: None }`.
           - Call `prepare_and_emit_pass(..., &target_view, &direct_frame, &clear_scissors, clear_color, ...)?;`.
           - **Linear-to-output transfer draw (onto `target_view`, already bound):**
             - `let encode_ct = crate::render::blend::encode_from_linear(output_tf);`
             - `let mut transfer_pk = TexturePipelineKey::from_color(Some(&encode_ct), true);`
             - `transfer_pk.alpha_mode = ALPHA_PREMUL_ELECTRICAL;`
             - `let transfer_key = ColorShaderKey::from_pipeline_key(transfer_pk, false).map_err(|e| { log::warn!("amdgpu transfer key failed: {e}"); RendererError::RenderFailed })?;`
             - `let transfer_shader = self.color_shaders.get_or_compile(transfer_key).map_err(|e| { log::warn!("amdgpu transfer shader failed: {e}"); RendererError::RenderFailed })?;`
             - Upload **`QuadVertexUniforms::fullscreen()`** (exact 1:1 framebuffer copy for both `FlipY` and `Normal` per D5) and `ColorTexturePsUniforms` populated from `color_uniforms(Some(&encode_ct))` (`alpha = 1.0`, `clip_mode = 0`).
             - Emit `emit_bind_shaders(&mut pm4, &self.ctx.gs_1_param, &transfer_shader)`, **`emit_blend_mode(&mut pm4, BlendMode::Premultiplied)`**, `emit_gs_user_data_ubo`, `emit_ps_img_ubo_user_data(&mut pm4, &blend_img_rsrc, &samp_linear, transfer_ps_ubo_va)`, and for each `&scissor` in `&blend_clear_scissors`: `emit_scissor(&mut pm4, scissor); emit_draw_quad(&mut pm4);`.
       - Else (`blend_damage.is_empty()` — opaque elision): call `prepare_and_emit_pass` once directly on `target_view` with `&frame` (with `linear_blend: None`).
     - Else (`!use_linear_blend`): call `prepare_and_emit_pass` once directly on `target_view` with `&frame`.
   - Finish IB with `pm4.pws_cb_flush_and_wait(false, false)`, build `sampled_fd_refs` from `sampled_dmabuf_fds`, and submit with all retained BOs (`ubo_bos`, `scratch_bos`, `sampled_bos`, `target_view.bo`, `wait_objs`).

**Steps:**
1. Add `PreparedColorTexturedDraw` and `RenderOp::ColorTextured` to `src/render/amdgpu/effects.rs`.
2. Update `src/render/amdgpu/renderer.rs` (`capabilities` with `Nv12`/`P010`, `color_shaders`, `blend_target`, `prepare_and_emit_pass`, two-pass `linear_blend`, remove M5 `NotImplemented` checks, update capability unit test).

**Tests:**
- Update `amdgpu_renderer_capabilities_api_and_not_implemented_guards` → `amdgpu_renderer_capabilities_api_and_all_formats_advertised`, verifying all 10 `CLIENT_FORMATS` and 4 `OUTPUT_FORMATS` with `Modifier::LINEAR`, plus `capture_transparent` invalid-size rejection.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Wire YUV, full color pipeline, and FP16 linear_blend into AmdGpuRenderer`

---

## Phase 5.4 — Live Navi 31 YUV, Color Management, HDR, and Linear-Blend Comparison Suite

**Goal:** Verify pixel-exact parity between `AmdGpuRenderer`, `VulkanRenderer`, and CPU color math on live Navi 31 across `NV12`/`P010` YUV, all 11 transfer functions, color matrices, ICtCp tonemapping, all 3 alpha modes, and `linear_blend` (including effects, blur, and both `FlipY` and `Normal` transforms).

**Edit:**
- `src/render/amdgpu/compare_tests.rs` (add 4 M5 live Navi 31 comparison test suites)

**Tests (all skipping gracefully if no Navi 31 render node is present):**
1. `live_compare_vulkan_nv12_p010_and_chroma_siting`:
   - Uses `super::resources::make_test_linear_yuv_dmabuf` (exportable linear GTT BOs on `/dev/dri/renderD*`, 256B-aligned stride and offset, works on both `AmdGpuRenderer` and `VulkanRenderer`).
   - Flat `NV12` (`Y=126, Cb=64, Cr=192`, `element.yuv = None` → BT.709 limited 8-bit) vs `VulkanRenderer` & CPU `bt709_limited_rgb` (tol `<= 1`).
   - Flat `P010` (`Y=470<<6, Cb=256<<6, Cr=768<<6`, `element.yuv = None` → BT.709 limited 10-bit) vs `VulkanRenderer` (tol `<= 1`).
   - Explicit `BT.601` limited & `BT.2020` full-range `NV12` vs `VulkanRenderer` (tol `<= 1`).
   - `4x4` `NV12` 2×2 chroma checker verifying Type-0 chroma siting vs `VulkanRenderer` (tol `<= 2`).
   - Disjoint 2-BO `NV12` (`disjoint = true`) matching shared-BO `NV12` (`disjoint = false`) pixel-for-pixel (tol `== 0`).
2. `live_compare_vulkan_color_transforms_scrgb_pq_and_all_11_tfs`:
   - `Abgr16161616f` & `Xbgr16161616f` Windows scRGB → sRGB Gamma22 with ICtCp tonemap (`1.0`, `2.0`, `203/80`) vs `VulkanRenderer` & CPU `ColorTransform::map_rgb` (tol `<= 1`).
   - sRGB → Display P3 primaries matrix, PQ 203-nit → sRGB, and scRGB → sRGB vs `VulkanRenderer` (tol `<= 1`).
   - Decode + encode sweep across **all 11 admitted `TransferFunction`s** (`Bt1886` with both `lb = 0` and `lb > 0`, `Gamma22`, `Gamma28`, `St240`, `ExtLinear`, `Log100`, `Log316`, `St2084Pq`, `St428`, `CompoundPower24`, `Power` via `Power(1.8) -> ExtLinear`, `ExtLinear -> Power(2.4)`, and `Power(2.2) <-> ExtLinear` so `src_tf != dst_tf` exercises the color path under `alpha_mode = 0`) using representative non-clipped per-TF input values (e.g. `0.65` for PQ so decoded linear is well above 8-bit quantization noise, `0.6` for `St428` so `52.37/48.0 * 0.6^2.6 < 1.0`, `0.002` in FP16 for `Log316` encode below-knee since `sqrt(10)/1000 ≈ 0.00316 < 1/255`, and both above-knee and below-knee values for `Log100`), comparing `AmdGpuRenderer` vs `VulkanRenderer` AND CPU `ColorTransform::map_rgb` (tol `<= 2`).
3. `live_compare_vulkan_alpha_modes`:
   - `ARGB8888` `alpha_mode = 0` (premul electrical), `alpha_mode = 1` (premul optical on Gamma22), and `alpha_mode = 2` (straight alpha, including both `Gamma22 -> Gamma22` and `Power(1.8) -> Power(2.4)`) vs `VulkanRenderer` & CPU reference formula (tol `<= 1` / `<= 2`).
4. `live_compare_vulkan_linear_blend_hdr_and_effects`:
   - `St2084Pq` `linear_blend = Some(TransferFunction::St2084Pq)` full-frame opaque bottom + translucent top under BOTH `OutputPresentationTransform::FlipY` and `OutputPresentationTransform::Normal` vs `VulkanRenderer` & CPU PQ linear-blend formula (tol `<= 1`), asserting it differs from `linear_blend = None` and that a single opaque layer elides the intermediate cleanly. Plus a spatially asymmetric top/bottom half placement under `OutputPresentationTransform::Normal` verified against CPU reference math (confirming D5's `QuadVertexUniforms::fullscreen()` 1:1 copy does not double-flip Y; note `VulkanRenderer::prepare_blend_copy` currently double-flips `Normal` so this asymmetric `Normal` check compares against CPU math, not Vulkan).
   - `WindowBorder`, `WindowShadow`, `DimOverlay`, and `WindowBlurBackdrop` rendered with `linear_blend = Some(TransferFunction::Gamma22)` verifying decoded effect colors, non-double-rendered damage clipping, and format-aware FP16 blur inside the linear intermediate pass (comparing border/shadow/dim against `VulkanRenderer` within tol `<= 2`, and verifying FP16 blur produces clean blurred output over Gamma22 background).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings (including all 4 new M5 live Navi 31 comparison suites).

**Commit:** `Add M5 live Navi 31 YUV, color pipeline, and linear_blend Vulkan comparison tests`
