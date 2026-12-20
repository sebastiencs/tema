# Milestone 6 Plan: GFX1100 64 KiB / 256 KiB Tiled & DCC Modifier Support

## Summary

Complete Milestone 6 of the direct AMDGPU (GFX1100) renderer: query `GB_ADDR_CONFIG` via `AMDGPU_INFO_READ_MMR_REG` to discover exact hardware `pipe_xor_bits` and `packers` (verified `0x0000_0545` → `pipe_xor_bits = 5, packers = 5` on Navi 31), align foreign `dma-buf` GPU VA mappings to 256 KiB, decode and encode AMD GFX11 64 KiB / 256 KiB tiled and DCC DRM modifiers, validate tiled and 2/3-plane DCC plane layouts, build tiled `CB_COLOR0` and tiled+DCC `SQ_IMG_RSRC` hardware descriptors, advertise best-first GFX11 modifiers in `AmdGpuRenderer::capabilities` (keeping `Modifier::LINEAR` last for cursor planes and fallback), fix tiled target `readback()` and backdrop blur snapshotting, and verify live on Navi 31 against `VulkanRenderer` across tiled client sampling (including real RADV-compressed 2-plane `DCC_PIPE_ALIGN` and 3-plane `DCC_RETILE` buffers) and composited tiled scanout rendering (including cross-import into `VulkanRenderer`).

## Prerequisites

- Base commit: `amdgpu-renderer` branch with M1–M5 merged and passing (`69/69` `render::amdgpu` tests, 0 warnings on `cargo check --bin tema`, `cargo fmt -- --check` clean).
- Zero new external crates required; `AmdGpuInfoReadMmrReg` is already defined in `src/render/amdgpu/ioctl.rs:386`, all 10 `CB_COLOR0_*` registers (`ATTRIB2`, `ATTRIB3`, `FDCC_CONTROL`, `DCC_BASE`, `DCC_BASE_EXT`) are already emitted in `src/render/amdgpu/pipeline.rs:318-327`, and PWS CB/GLM/GL2 flush/invalidate packets are already emitted in `src/render/amdgpu/pm4.rs`.

## Read First

- `AMDGPU_RENDERER_DESIGN.md` (`§2 Public API & Integration Contracts`, `§4 Resolved Policy Decisions` item 1, `§5 M6`)
- `src/render/amdgpu/{ioctl.rs, device.rs, memory.rs, descriptors.rs, resources.rs, effects.rs, renderer.rs, compare_tests.rs}`
- `src/drm.rs` (`make_render_buffer` lines 5351–5437, `add_framebuffer` lines 5439–5490, cursor linear requirement lines 4743–4965)
- `src/gbm/gbm.rs` (`allocate_bo_ptr`, `try_export_dmabuf`)

## What It Is, and What It Is Not

**What works when M6 is done:**
- Live `GB_ADDR_CONFIG` MMR register query (`0x263e`) at device open, computing exact hardware `pipe_xor_bits` and `packers` for GFX11 modifier encoding/validation.
- 256 KiB GPU VA alignment for all imported foreign `dma-buf` BOs in `VaZone::Main`, guaranteeing `va % block_size == 0` for `64K` and `256K` tiled surfaces (`pipe_bank_xor = 0`).
- Full GFX1100 tiled sampling (`sample_formats`):
  - 4-bpp RGB/10-bit (`Argb8888`, `Xrgb8888`, `Argb2101010`, `Xrgb2101010`, `Abgr2101010`, `Xbgr2101010`): `256K_R_X` and `64K_R_X` with 3-plane `DCC_RETILE` (128B and 64B — enabling zero-copy fullscreen direct-scanout tranche negotiation with DCC!), 2-plane `DCC_PIPE_ALIGN` (128B), non-DCC tiled, and `Modifier::LINEAR` (also accepts 2-plane non-pipe-aligned displayable DCC on import if provided).
  - 8-bpp FP16 (`Abgr16161616f`, `Xbgr16161616f`): `256K_R_X`, `64K_R_X`, `64K_D`, and `Modifier::LINEAR`.
  - Two-plane YUV (`Nv12`, `P010`): `256K_R_X`, `64K_R_X`, and `Modifier::LINEAR`.
- Full GFX1100 tiled scanout rendering (`render_formats`):
  - All 4 output formats (`Argb8888`, `Xrgb8888`, `Xrgb2101010`, `Xbgr2101010`): `256K_R_X`, `64K_R_X`, and `Modifier::LINEAR` (last, preserving linear cursor plane allocation and linear fallback).
  - `readback()` and backdrop blur (`prepare_blur_common`) sample tiled output targets via `TargetView::sample_img_rsrc`.
- Live Navi 31 pixel-comparison tests against `VulkanRenderer` proving exact parity for RADV-rendered `256K_R_X`, `64K_R_X`, `64K_D` (FP16), `256K_R_X + DCC_PIPE_ALIGN`, and `256K_R_X`/`64K_R_X + DCC_RETILE` (128B & 64B) client sampling, and `AmdGpuRenderer`-rendered tiled scanout targets (including effects, blur, `linear_blend`, `readback`, and cross-import into `VulkanRenderer`).

**Out of scope:**
- Rendering **to** `DCC_RETILE` scanout targets (requires an `addrlib` compute-shader DCC retile pass before KMS flip; Mesa GBM on Navi 31 rejects non-retile displayable DCC `...3f04`/`...3b04` because GFX11 CB requires `DCC_PIPE_ALIGNED = 1` for compressed writes). `render_formats` therefore advertises `256K_R_X`, `64K_R_X`, and `Modifier::LINEAR`, while `sample_formats` advertises `DCC_RETILE` and `DCC_PIPE_ALIGN` for zero-copy client sampling and direct scanout.
- Non-GFX1100 ASIC generations.

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | Query `regGB_ADDR_CONFIG` via `AMDGPU_INFO_READ_MMR_REG` (`query = 0x15`, `dword_offset = 0x263e`, `count = 1`, `instance = 0xFFFF_FFFF`, `flags = 0`). Extract `pipe_xor_bits = (gb_addr_config & 0x7) as u8` and `packers = ((gb_addr_config >> 8) & 0x7) as u8` (verified `0x0000_0545` → `pipe_xor_bits = 5, packers = 5` on live Navi 31). |
| D2 | Align imported foreign `dma-buf` GPU VA mappings in `memory.rs::import_dmabuf_bo` to `page_size.max(256 * 1024)` (256 KiB) in `VaZone::Main` so `64K` and `256K` tiled surfaces satisfy `va % block_size == 0` with `pipe_bank_xor = 0`, without breaking handle-table re-import refcounting. |
| D3 | GFX1100 tiled `SQ_IMG_RSRC` & `CB_COLOR0` addressing has no independent pitch field (hardware rounds `width` up to `block_w`): validate `plane.offset % block_size == 0` and `plane.stride == width.next_multiple_of(block_w) * bpp` (verified exact across all Mesa GBM allocations from `64x64` to `3840x2160`, with and without DCC), returning `RendererError::UnsupportedFormat` on over-padded or unaligned strides. |
| D4 | GFX1100 `SQ_IMG_RSRC_WORD6` / `WORD7` DCC encoding (verified bit-for-bit against live Mesa Navi 31 `AMDGPU_GEM_METADATA` `data[2..10]`): `w6 = (((dcc_va >> 8) & 0xFF) as u32) << 24 | (2 << 20) | (u32::from(pipe_aligned) << 19) | ((u32::from(max_compressed_block) & 0x3) << 17) | (1 << 16)` (`0x002b_0000` for pipe-aligned 128B, `0x0029_0000` for pipe-aligned 64B), `w7 = (dcc_va >> 16) as u32`. For 3-plane `DCC_RETILE`, bind `plane[2]` (pipe-aligned render DCC, `pipe_aligned = true`, matching Mesa); for 2-plane DCC, bind `plane[1]` (`pipe_aligned = dcc.pipe_aligned`). |
| D5 | Keep `Modifier::LINEAR` as the **last** modifier in both `sample_formats` and `render_formats` (required by `DrmBackend` cursor plane allocation and linear fallback). Order `256K_R_X` before `64K_R_X` when `pipe_xor_bits > 4` (matching kernel `amdgpu_dm_plane_add_gfx11_modifiers`), and `64K_R_X` before `256K_R_X` otherwise. |
| D6 | Precompute `sample_img_rsrc: [u32; 8]` on `AmdGpuOutputTarget`, `AmdGpuOffscreenTarget`, and `TargetView` (using `Argb8888` when `format == Xrgb8888`, `format` otherwise; `BlendTarget` already stores `img_rsrc: [u32; 8]` which populates `blend_view.sample_img_rsrc` in `AmdGpuRenderer::render`) so `readback()` and `prepare_blur_common()` sample linear and tiled targets identically without rebuilding linear descriptors. |

## Versions

No new external crates are added.

## Phase Dependency Graph

```text
Phase 6.1 (GB_ADDR_CONFIG MMR read, 256 KiB foreign VA align, GFX11 modifier codec & tiled/DCC descriptors)
    │
    ▼
Phase 6.2 (Multi-modifier DmaBuf import: tiled RGB/FP16/YUV + 2/3-plane DCC, TargetView::sample_img_rsrc)
    │
    ▼
Phase 6.3 (Advertise GFX11 modifiers in AmdGpuRenderer, wire TargetView::sample_img_rsrc in readback & blur)
    │
    ▼
Phase 6.4 (Live Navi 31 tiled & DCC Vulkan comparison tests: RADV DCC sampling + tiled scanout cross-import)
```

---

## Phase 6.1 — `GB_ADDR_CONFIG` MMR Read, 256 KiB Foreign VA Align, and GFX11 Modifier / Tiled + DCC Descriptors

**Goal:** Query `GB_ADDR_CONFIG` via `AMDGPU_INFO_READ_MMR_REG`, align foreign `dma-buf` GPU VA mappings to 256 KiB, and implement the GFX1100 modifier decoder/encoder, tile/DCC block layout math, and tiled+DCC `CB_COLOR0` / `SQ_IMG_RSRC` descriptor builders.

**Edit:**
- `src/render/amdgpu/ioctl.rs`
- `src/render/amdgpu/device.rs`
- `src/render/amdgpu/memory.rs`
- `src/render/amdgpu/descriptors.rs`

**Contracts:**

1. **`src/render/amdgpu/ioctl.rs`:**
   - Add constants:
     ```rust
     pub const AMDGPU_INFO_READ_MMR_REG: u32 = 0x15;
     pub const GFX1100_REG_GB_ADDR_CONFIG_DWORD_OFFSET: u32 = 0x263e;
     ```
   - Add wrapper (reusing existing `AmdGpuInfoReadMmrReg`, `AmdGpuInfoQuery`, `AmdGpuInfo`, `DRM_IOCTL_AMDGPU_INFO`):
     ```rust
     pub(crate) fn amdgpu_info_read_mmr_reg(fd: RawFd, dword_offset: u32) -> Result<u32, String>
     ```
     Populates `query = AMDGPU_INFO_READ_MMR_REG`, `query_data.read_mmr_reg = AmdGpuInfoReadMmrReg { dword_offset, count: 1, instance: 0xFFFF_FFFF, flags: 0 }`, `return_pointer = (&raw mut out) as u64`, `return_size = 4`.

2. **`src/render/amdgpu/device.rs`:**
   - Extend `Gfx11DeviceInfo` with:
     ```rust
     pub gb_addr_config: u32,
     pub pipe_xor_bits: u8,
     pub packers: u8,
     ```
   - Update `validate_gfx1100(driver_name: &str, dev: &AmdGpuInfoDevice, hw_ip: &AmdGpuInfoHwIp, gb_addr_config: u32) -> Result<Gfx11DeviceInfo, String>`:
     - Extract `pipe_xor_bits = (gb_addr_config & 0x7) as u8`, `packers = ((gb_addr_config >> 8) & 0x7) as u8`.
     - Reject `if pipe_xor_bits == 0` with `Err(...)` (every GFX1100 SKU has at least 2 pipes; `gb_addr_config == 0` indicates an invalid/uninitialized register read).
   - In `AmdGpuDevice::from_owned_fd`: call `let gb_addr_config = amdgpu_info_read_mmr_reg(fd.as_raw_fd(), GFX1100_REG_GB_ADDR_CONFIG_DWORD_OFFSET)?;` and pass to `validate_gfx1100`.
   - Update existing unit tests in `device.rs` (`validate_gfx1100_rejects_wrong_driver_ip_or_no_queues` passing `0x0000_0545` plus testing `gb_addr_config = 0` rejection; `live_open_navi31_render_node` asserting `info.pipe_xor_bits > 0 && info.pipe_xor_bits <= 7` and `info.packers <= 7`).

3. **`src/render/amdgpu/memory.rs`:**
   - Add `pub(crate) const GFX11_FOREIGN_VA_ALIGN_BYTES: u64 = 256 * 1024;` (256 KiB).
   - In `AmdGpuDevice::import_dmabuf_bo`: replace `map_handle_va(self, handle, VaZone::Main, map_size, page_size, va_flags)` with `let va_align = page_size.max(GFX11_FOREIGN_VA_ALIGN_BYTES); map_handle_va(self, handle, VaZone::Main, map_size, va_align, va_flags)`.

4. **`src/render/amdgpu/descriptors.rs`:**
   - Modifier bit constants (from Linux `include/uapi/drm/drm_fourcc.h:1676-1832`):
     ```rust
     pub const DRM_FORMAT_MOD_VENDOR_AMD: u64 = 0x02;
     pub const AMD_FMT_MOD: u64 = DRM_FORMAT_MOD_VENDOR_AMD << 56;
     pub const AMD_FMT_MOD_TILE_VER_GFX11: u8 = 4;
     pub const AMD_FMT_MOD_TILE_GFX9_64K_D: u8 = 10;
     pub const AMD_FMT_MOD_TILE_GFX9_64K_R_X: u8 = 27;
     pub const AMD_FMT_MOD_TILE_GFX11_256K_R_X: u8 = 31;

     pub const AMD_FMT_MOD_DCC_BLOCK_64B: u8 = 0;
     pub const AMD_FMT_MOD_DCC_BLOCK_128B: u8 = 1;
     pub const AMD_FMT_MOD_DCC_BLOCK_256B: u8 = 2;
     ```
   - Core tiled & DCC types:
     ```rust
     #[derive(Clone, Copy, Debug, Eq, PartialEq)]
     pub enum AmdGfx11TileMode {
         Sw64KbD,    // SW_MODE = 10 (64 KiB, non-XOR, cpp >= 8 FP16 only)
         Sw64KbRX,   // SW_MODE = 27 (64 KiB, pipe/packer XOR)
         Sw256KbRX,  // SW_MODE = 31 (256 KiB, pipe/packer XOR)
     }

     impl AmdGfx11TileMode {
         pub const fn sw_mode(self) -> u8;      // 10, 27, 31
         pub const fn block_log2(self) -> u32;  // 16, 16, 18
         pub const fn block_bytes(self) -> u64; // 65536, 65536, 262144
         pub const fn uses_xor(self) -> bool;   // false for Sw64KbD, true for *_R_X
     }

     #[derive(Clone, Copy, Debug, Eq, PartialEq)]
     pub struct DecodedDccModifier {
         pub retile: bool,
         pub pipe_aligned: bool,          // true if DCC_RETILE (plane 2) or DCC_PIPE_ALIGN (plane 1)
         pub independent_64b: bool,
         pub independent_128b: bool,
         pub max_compressed_block: u8,    // 0 = 64B, 1 = 128B, 2 = 256B
     }

     #[derive(Clone, Copy, Debug, Eq, PartialEq)]
     pub enum DecodedAmdModifier {
         Linear,
         Tiled {
             tile: AmdGfx11TileMode,
             dcc: Option<DecodedDccModifier>,
         },
     }

     #[derive(Clone, Copy, Debug, Eq, PartialEq)]
     pub struct DccSurfaceDesc {
         pub dcc_va: u64,
         pub pipe_aligned: bool,
         pub max_compressed_block: u8,
     }
     ```
   - `pub fn decode_amd_gfx11_modifier(modifier: u64, expected_pipe_xor_bits: u8, expected_packers: u8) -> Option<DecodedAmdModifier>`:
     - `0` (`Modifier::LINEAR.as_u64()`) → `Some(DecodedAmdModifier::Linear)`.
     - Check vendor `(modifier >> 56) == DRM_FORMAT_MOD_VENDOR_AMD`, reserved bits `(modifier >> 36) & 0xFFFFF == 0`, GFX9-only fields `BANK_XOR_BITS[26:24] == 0`, `RB[32:30] == 0`, `PIPE[35:33] == 0`, `DCC_CONSTANT_ENCODE[20] == 0`, and `TILE_VERSION[7:0] == AMD_FMT_MOD_TILE_VER_GFX11 (4)`.
     - Decode `TILE[12:8]`: `10 => Sw64KbD`, `27 => Sw64KbRX`, `31 => Sw256KbRX`, else `None`.
     - If `tile.uses_xor()`: require `PIPE_XOR_BITS[23:21] == expected_pipe_xor_bits && PACKERS[29:27] == expected_packers`. Else (`Sw64KbD`): require `PIPE_XOR_BITS == 0 && PACKERS == 0 && DCC == 0`.
     - Decode `DCC[13]`:
       - If `0`: require bits `[19:14] == 0` (`DCC_RETILE`, `DCC_PIPE_ALIGN`, `IND_64B`, `IND_128B`, `MAX_BLK` all 0), return `dcc: None`.
       - If `1`: extract `retile = bit 14`, `pipe_align_flag = bit 15`, `ind_64b = bit 16`, `ind_128b = bit 17`, `max_blk = bits[19:18]`. Reject `retile && pipe_align_flag` (per `drm_fourcc.h:1790-1791`, `DCC_PIPE_ALIGN` must NOT be set when `DCC_RETILE` is set!), reject `max_blk > 2`. Set `pipe_aligned = retile || pipe_align_flag` (when `retile == true`, we bind `plane[2]` which is pipe-aligned!).
   - `pub const fn encode_amd_gfx11_modifier(tile: AmdGfx11TileMode, dcc: Option<DecodedDccModifier>, pipe_xor_bits: u8, packers: u8) -> u64`:
     - Exact inverse of `decode_amd_gfx11_modifier`:
       - When `!tile.uses_xor()` (`Sw64KbD`): encode ONLY `AMD_FMT_MOD | (AMD_FMT_MOD_TILE_VER_GFX11 as u64) | ((tile.sw_mode() as u64) << 8)` (zero `PIPE_XOR_BITS`, zero `PACKERS`, zero `DCC` bits — producing `0x0200000000000a04` regardless of `(pipe_xor_bits, packers)`).
       - When `tile.uses_xor()` (`Sw64KbRX` / `Sw256KbRX`): encode `PIPE_XOR_BITS` (`(pipe_xor_bits & 0x7) << 21`), `PACKERS` (`(packers & 0x7) << 27`), and if `Some(d)`: `DCC = 1`, `DCC_RETILE = d.retile`, `DCC_PIPE_ALIGN = d.pipe_aligned && !d.retile`, `DCC_INDEPENDENT_64B = d.independent_64b`, `DCC_INDEPENDENT_128B = d.independent_128b`, `DCC_MAX_COMPRESSED_BLOCK = d.max_compressed_block & 0x3`.
   - `pub fn gfx11_sample_modifiers(fourcc: DrmFourcc, pipe_xor_bits: u8, packers: u8) -> Vec<u64>` and `pub fn gfx11_render_modifiers(fourcc: DrmFourcc, pipe_xor_bits: u8, packers: u8) -> Vec<u64>`:
     - Tile preference order: if `pipe_xor_bits > 4`, `[Sw256KbRX, Sw64KbRX]`, else `[Sw64KbRX, Sw256KbRX]`.
     - Exact 3 DCC presets for 4-bpp `sample_formats`:
       - `RETILE+128B`: `DecodedDccModifier { retile: true, pipe_aligned: true, independent_64b: false, independent_128b: true, max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B }` (`0x0200000028a67f04` / `...7b04` on Navi 31)
       - `RETILE+64B`: `DecodedDccModifier { retile: true, pipe_aligned: true, independent_64b: true, independent_128b: true, max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_64B }` (`0x0200000028a37f04` / `...7b04` on Navi 31)
       - `PIPE_ALIGN+128B`: `DecodedDccModifier { retile: false, pipe_aligned: true, independent_64b: false, independent_128b: true, max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B }` (`0x0200000028a6bf04` / `...bb04` on Navi 31)
     - `gfx11_sample_modifiers`:
       - 4-bpp RGB/10-bit (`Argb8888`, `Xrgb8888`, `Argb2101010`, `Xrgb2101010`, `Abgr2101010`, `Xbgr2101010`): for each `tile` in preference order, push `RETILE+128B`, `RETILE+64B`, `PIPE_ALIGN+128B`, and `no-DCC`; then push `0` (`Modifier::LINEAR`).
       - 8-bpp FP16 (`Abgr16161616f`, `Xbgr16161616f`): for each `tile` in preference order, push `no-DCC`; push `Sw64KbD`; then push `0` (`Modifier::LINEAR`).
       - YUV (`Nv12`, `P010`): for each `tile` in preference order, push `no-DCC`; then push `0` (`Modifier::LINEAR`).
       - Any other fourcc: `vec![0]`.
     - `gfx11_render_modifiers`:
       - Match `DrmFourcc::Argb8888 | DrmFourcc::Xrgb8888 | DrmFourcc::Xrgb2101010 | DrmFourcc::Xbgr2101010`: for each `tile` in preference order, push `no-DCC`; then push `0` (`Modifier::LINEAR`) last! (No DCC in `render_formats`.)
       - Any other fourcc: `vec![0]`.
   - Block dimension & DCC layout math (exact `amdgpu_display.c:1024-1064` formulas):
     ```rust
     /// Returns `(block_w_pixels, block_h_pixels, block_bytes)` for a GFX11 tiled color/YUV plane.
     pub fn tiled_block_dimensions(tile: AmdGfx11TileMode, bpp: u32) -> Result<(u32, u32, u64), String>
     /// Returns `(block_w_pixels, block_h_pixels, block_bytes)` for a 4-bpp GFX11 DCC metadata plane.
     pub fn dcc_block_layout(pipe_xor_bits: u8, packers: u8, pipe_aligned: bool) -> (u32, u32, u64)
     ```
     - `tiled_block_dimensions`: require `bpp.is_power_of_two() && bpp <= 16`; `pixel_log2 = tile.block_log2() - bpp.trailing_zeros()`; `w_log2 = (pixel_log2 + 1) / 2`; `h_log2 = pixel_log2 - w_log2`; return `(1 << w_log2, 1 << h_log2, tile.block_bytes())`.
     - `dcc_block_layout`: `let mut pipes = u32::from(pipe_xor_bits & 0x7); if pipes > 1 && u32::from(packers & 0x7) == pipes { pipes += 1; }`; `let dcc_block_log2 = if pipe_aligned { (8 + pipes).max(12) } else { 12 };`; `let pixel_log2 = dcc_block_log2 + 6;` (`+ 8 - log2(4)` for 4-bpp); `w_log2 = (pixel_log2 + 1) / 2`; `h_log2 = pixel_log2 - w_log2`; return `(1 << w_log2, 1 << h_log2, 1u64 << dcc_block_log2)`.
   - Tiled descriptor builders:
     ```rust
     /// Validates tiled surface alignment, exact tile-rounded stride, and 48-bit VA bounds.
     /// Returns `surface_bytes` (total tiled plane byte size).
     pub fn validate_tiled_surface(
         desc: LinearSurfaceDesc,
         tile: AmdGfx11TileMode,
         bpp: u32,
     ) -> Result<u64, String>

     pub fn build_cb_color0_tiled(
         surface: LinearSurfaceDesc,
         tile: AmdGfx11TileMode,
         format: LinearColorFormat,
     ) -> Result<CbColorTargetRegs, String>

     pub fn build_sq_img_rsrc_tiled(
         surface: LinearSurfaceDesc,
         tile: AmdGfx11TileMode,
         dcc: Option<DccSurfaceDesc>,
         format: LinearTexFormat,
     ) -> Result<[u32; 8], String>
     ```
     - `validate_tiled_surface`: checks `width/height in 1..=GFX11_MAX_DIM`, `tile != Sw64KbD || bpp >= 8`, `va != 0 && va % block_bytes == 0 && va < (1 << 48)`, `expected_stride = width.next_multiple_of(block_w) * bpp` (checked), `desc.stride_bytes == expected_stride`, `surface_bytes = (expected_stride / (block_w * bpp)) * height.div_ceil(block_h) * block_bytes`, `va.checked_add(surface_bytes) <= (1 << 48)`.
     - `build_cb_color0_tiled`: calls `validate_tiled_surface`, uses same `(info, attrib, spi_col_format, sx_downconvert, fp16_packed_export)` as `build_cb_color0_linear`, sets:
       - `attrib2 = ((surface.height - 1) & 0x3FFF) | (((surface.width - 1) & 0x3FFF) << 14)`
       - `attrib3 = 0x0100_0000 | ((u32::from(tile.sw_mode()) & 0x1F) << 14)`
       - `fdcc_control = 0`, `dcc_base = 0`, `dcc_base_ext = 0`.
     - `build_sq_img_rsrc_tiled`: calls `validate_tiled_surface`, uses same `(gfx11_format, dst_sel_12bit)` as `build_sq_img_rsrc_linear`, sets:
       - `w0`, `w1`, `w2` identical to linear
       - `w3 = (dst_sel_12bit & 0xFFF) | ((u32::from(tile.sw_mode()) & 0x1F) << 20) | (9 << 28)`
       - **`w4 = 0`** (tiled 2D has no pitch field in `WORD4`!)
       - `w5 = 4 << 20`
       - If `Some(dcc)`: validate `format.bytes_per_pixel() == 4`, `dcc.dcc_va != 0 && dcc.dcc_va % 4096 == 0 && dcc.dcc_va < (1 << 48)` (and `% 16384 == 0` if `dcc.pipe_aligned` is checked by caller via `dcc_block_layout`), `dcc.max_compressed_block <= 2`; emit:
         - `w6 = ((((dcc.dcc_va >> 8) & 0xFF) as u32) << 24) | (2 << 20) | (u32::from(dcc.pipe_aligned) << 19) | ((u32::from(dcc.max_compressed_block) & 0x3) << 17) | (1 << 16)`
         - `w7 = (dcc.dcc_va >> 16) as u32`
       - Else (`None`): `w6 = 0`, `w7 = 0`.

**Steps:**
1. Add `AMDGPU_INFO_READ_MMR_REG`, `GFX1100_REG_GB_ADDR_CONFIG_DWORD_OFFSET`, and `amdgpu_info_read_mmr_reg` to `src/render/amdgpu/ioctl.rs`.
2. Add `gb_addr_config`, `pipe_xor_bits`, `packers` to `Gfx11DeviceInfo` and query `GB_ADDR_CONFIG` in `src/render/amdgpu/device.rs`; update `device.rs` unit tests.
3. Update `import_dmabuf_bo` in `src/render/amdgpu/memory.rs` to align foreign VA mappings to `page_size.max(256 * 1024)`.
4. Add GFX11 modifier codec, tile/DCC block layout math, and `build_cb_color0_tiled` / `build_sq_img_rsrc_tiled` + unit tests to `src/render/amdgpu/descriptors.rs`.

**Tests:**
- `device.rs`: `validate_gfx1100_rejects_wrong_driver_ip_or_no_queues` (including `gb_addr_config = 0`), `live_open_navi31_render_node` (asserting live `pipe_xor_bits` and `packers`).
- `descriptors.rs`: `gfx11_modifier_codec_block_layout_and_tiled_dcc_descriptors` verifying exact Navi 31 hex modifier values (`0x0200000028a01f04`, `0x0200000028a01b04`, `0x0200000028a67f04`, `0x0200000028a37f04`, `0x0200000028a6bf04`, `0x0200000028a67b04`, `0x0200000028a37b04`, `0x0200000028a6bb04`, `0x0200000000000a04`), rejection of wrong `pipe_xor_bits`/`packers`/reserved/GFX9 fields/`DCC_RETILE|DCC_PIPE_ALIGN`, exact `tiled_block_dimensions` and `dcc_block_layout` across 1/2/4/8 bpp, `build_cb_color0_tiled` `attrib2`/`attrib3`, and `build_sq_img_rsrc_tiled` matching live Mesa `w4 == 0`, `w6[23:0] == 0x002b_0000` (128B) and `0x0029_0000` (64B).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add GFX11 GB_ADDR_CONFIG query, 256 KiB foreign VA alignment, and tiled+DCC descriptors`

---

## Phase 6.2 — Multi-Modifier `DmaBuf` Import (Tiled RGB/FP16/YUV & 2/3-Plane DCC) and `TargetView::sample_img_rsrc`

**Goal:** Extend `src/render/amdgpu/resources.rs` to import tiled (with and without DCC) `DmaBuf` textures and tiled scanout output targets, and precompute `sample_img_rsrc` on `AmdGpuOutputTarget`, `AmdGpuOffscreenTarget`, and `TargetView`.

**Edit:**
- `src/render/amdgpu/resources.rs`
- `src/render/amdgpu/renderer.rs` (update `AmdGpuTexture` literal in `capture_transparent` with `meta_bo: None`, and `blend_view: TargetView` literal in `AmdGpuRenderer::render` with `sample_img_rsrc: bt.img_rsrc`)

**Contracts:**

1. **Struct updates in `src/render/amdgpu/resources.rs`:**
   - Add `pub meta_bo: Option<Rc<GpuBo>>` to `AmdGpuTexture` (retaining DCC metadata BO if ever distinct from plane 0; `None` for linear/non-DCC; log `meta_bo_handle` in `fmt::Debug`).
   - Add `pub sample_img_rsrc: [u32; 8]` to `AmdGpuOutputTarget`, `AmdGpuOffscreenTarget`, and `TargetView`.
   - Helper `pub(crate) fn target_sample_format(format: LinearColorFormat) -> LinearColorFormat`: returns `LinearColorFormat::Argb8888` when `format == LinearColorFormat::Xrgb8888`, and `format` otherwise (matching both `readback` and `prepare_blur_common`).
   - Populate `sample_img_rsrc` in `import_dmabuf_output_target` (using `build_sq_img_rsrc_linear` or `build_sq_img_rsrc_tiled`) and `create_offscreen_target` (using `build_sq_img_rsrc_linear`), and copy it into `TargetView` inside `resolve_target`.

2. **Tiled & DCC `DmaBuf` texture import (`import_dmabuf_texture`):**
   - Decode `source.modifier.as_u64()` via `decode_amd_gfx11_modifier(source.modifier.as_u64(), info.pipe_xor_bits, info.packers).ok_or(RendererError::UnsupportedFormat)?`.
   - **`DecodedAmdModifier::Linear`:** existing M3b/M5 linear RGB/FP16 & linear YUV paths unchanged (`meta_bo: None`).
   - **`DecodedAmdModifier::Tiled { tile, dcc }`:**
     - **Two-plane YUV (`DrmFourcc::Nv12` / `DrmFourcc::P010`):**
       - Reject if `dcc.is_some()` or `tile == AmdGfx11TileMode::Sw64KbD` or `source.planes.len() != 2` or `w % 2 != 0 || h % 2 != 0` → `RendererError::UnsupportedFormat`.
       - Validate both luma `(w, h, luma_fmt)` and chroma `(w / 2, h / 2, chroma_fmt)` planes using `validate_tiled_plane_layout(plane, pw, ph, tile, plane_bpp, &err_kind)`: reject `pw == 0 || ph == 0 || pw > GFX11_MAX_DIM || ph > GFX11_MAX_DIM`, `u64::from(plane.offset) % block_bytes != 0`, or `plane.stride != pw.next_multiple_of(block_w) * plane_bpp` with `RendererError::UnsupportedFormat`; compute `min_size = u64::from(plane.offset) + (u64::from(plane.stride) / (u64::from(block_w) * u64::from(plane_bpp))) * u64::from(ph.div_ceil(block_h)) * block_bytes` using checked `u64` arithmetic.
       - Import both BOs, verify `surface_va % block_bytes == 0`, build `build_sq_img_rsrc_tiled(surface, tile, None, plane_fmt)`.
     - **Single-plane RGB / 10-bit / FP16 without DCC (`dcc.is_none()`):**
       - Parse `(format, _) = parse_m3b_color_fourcc(source.format.drm)?`.
       - Reject if `source.planes.len() != 1` or (`tile == Sw64KbD && format.bytes_per_pixel() < 8`) → `RendererError::UnsupportedFormat`.
       - Validate plane 0 via `validate_tiled_plane_layout`, import BO, build `build_sq_img_rsrc_tiled(surface, tile, None, LinearTexFormat::Color(format))`.
     - **4-bpp RGB / 10-bit WITH DCC (`Some(dcc_mod)`):**
       - Parse `(format, _) = parse_m3b_color_fourcc(source.format.drm)?`.
       - Reject if `format.bytes_per_pixel() != 4` or `tile == Sw64KbD` → `RendererError::UnsupportedFormat`.
       - Expected plane count: `if dcc_mod.retile { 3 } else { 2 }`; reject mismatch → `RendererError::UnsupportedFormat`.
       - Validate plane 0 (tiled color surface) via `validate_tiled_plane_layout`.
       - Validate DCC plane(s) via `validate_dcc_plane_layout(plane, w, h, info.pipe_xor_bits, info.packers, pipe_aligned)`:
         - Let `(dcc_bw, dcc_bh, dcc_block_bytes) = dcc_block_layout(pipe_xor_bits, packers, pipe_aligned)`.
         - Check `u64::from(plane.offset) % dcc_block_bytes == 0`, `plane.stride >= w.next_multiple_of(dcc_bw)`, `plane.stride % dcc_bw == 0`, and compute `min_size = u64::from(plane.offset) + (u64::from(plane.stride) / u64::from(dcc_bw)) * u64::from(h.div_ceil(dcc_bh)) * dcc_block_bytes` (checked `u64` arithmetic).
         - For `dcc_mod.retile == true`: validate plane 1 (`pipe_aligned = false`, displayable DCC) AND plane 2 (`pipe_aligned = true`, render DCC), check plane 1's kernel BO size (`lseek(SEEK_END) >= plane1_min_size` so a truncated/out-of-bounds plane 1 is rejected), and bind **plane 2** (`pipe_aligned = true`) to `DccSurfaceDesc`.
         - For `dcc_mod.retile == false`: validate and bind **plane 1** (`pipe_aligned = dcc_mod.pipe_aligned`).
       - Import plane 0 BO (`plane0_min_size`) and bound DCC plane BO (`meta_bo`, `bound_dcc_min_size`), verify `dcc_va % bound_dcc_block_bytes == 0`, build `build_sq_img_rsrc_tiled(surface, tile, Some(DccSurfaceDesc { dcc_va, pipe_aligned: dcc_mod.pipe_aligned, max_compressed_block: dcc_mod.max_compressed_block }), LinearTexFormat::Color(format))`.
       - Collect `dmabuf_fds = Rc::new(distinct_plane_fds(&source.planes)?)`.

3. **Tiled `DmaBuf` output target import (`import_dmabuf_output_target`):**
   - Decode `source.modifier.as_u64()` via `decode_amd_gfx11_modifier(...)`.
   - `Linear`: existing path + `sample_img_rsrc = build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(target_sample_format(format)))`.
   - `Tiled { tile, dcc: None }`:
     - Parse `format = parse_m3b_output_fourcc(source.format.drm)?`.
     - Reject `tile == Sw64KbD` (all 4 output formats are 4 bpp) or `source.planes.len() != 1` → `RendererError::UnsupportedFormat`.
     - Validate plane 0 via `validate_tiled_plane_layout`, import BO, check `surface_va % tile.block_bytes() == 0`.
     - `cb_format = if format == Xrgb8888 { Argb8888 } else { format }`.
     - Build `cb_regs = build_cb_color0_tiled(surface, tile, cb_format)` and `sample_img_rsrc = build_sq_img_rsrc_tiled(surface, tile, None, LinearTexFormat::Color(target_sample_format(format)))`.
   - `Tiled { dcc: Some(_), .. }`: reject with `Err(RendererError::UnsupportedFormat)` (no DCC retile pass on output targets).

**Steps:**
1. Update `AmdGpuTexture`, `AmdGpuOutputTarget`, `AmdGpuOffscreenTarget`, `TargetView`, `resolve_target`, `import_dmabuf_texture`, `import_dmabuf_output_target`, and `create_offscreen_target` in `src/render/amdgpu/resources.rs`.
2. Update `capture_transparent` (`meta_bo: None`) and `blend_view` in `AmdGpuRenderer::render` (`sample_img_rsrc: bt.img_rsrc`) in `src/render/amdgpu/renderer.rs`.
3. Add `live_import_tiled_and_dcc_dmabufs_on_navi31` in `src/render/amdgpu/resources.rs` using `gbm.try_create_bo_with_modifiers(...)` with explicit `UseFlags` per case (avoiding `SCANOUT` on non-scanout modifiers):
   - `UseFlags::RENDERING | UseFlags::SCANOUT`: `Xrgb8888` with `256K_R_X` (`300x200` and `1366x768`), `Argb8888` with `64K_R_X` (`300x200`), `Xrgb8888` with `256K_R_X + DCC_RETILE` (128B & 64B, `300x200`), and `Xrgb2101010` with `64K_R_X + DCC_RETILE` (128B, `256x256`).
   - `UseFlags::RENDERING` (NO `SCANOUT`!): `Argb8888` with `256K_R_X + DCC_PIPE_ALIGN` (128B, `256x256`) and `Abgr16161616f` with `64K_D` and `256K_R_X` (`128x128`).
   - Also validate rejection of DCC on output targets, wrong `pipe_xor_bits`, `64K_D` on 4-bpp, and wrong plane counts (importing `ABGR16161616F` in `resources.rs` test imports as needed).

**Tests:**
- `resources_reject_unaligned_dmabuf_nonlinear_and_foreign_device` (keep existing checks; use an invalid/non-AMD modifier like `Modifier(1)` for unsupported modifier test; add wrong `pipe_xor_bits`, `64K_D` on `ARGB8888`, DCC on `NV12`/`Abgr16161616f`, and `DCC_RETILE` on output target).
- `live_import_tiled_and_dcc_dmabufs_on_navi31` (imports real Navi 31 GBM tiled & DCC buffers for both texture and output target paths and asserts `va % block_bytes == 0`, `cb_regs.attrib3` `COLOR_SW_MODE`, and `img_rsrc` `SW_MODE`/`w4 == 0`/`w6`/`w7`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Support GFX11 tiled and 2/3-plane DCC dma-buf import and TargetView sample_img_rsrc`

---

## Phase 6.3 — Advertise GFX11 Tiled & DCC Modifiers in `AmdGpuRenderer` and Wire Tiled `readback` / `blur`

**Goal:** Advertise hardware-derived GFX11 tiled and DCC modifiers in `AmdGpuRenderer::capabilities`, retain `tex.meta_bo` in `FrameResources`, and switch `readback()` and `prepare_blur_common()` to `target_view.sample_img_rsrc`.

**Edit:**
- `src/render/amdgpu/effects.rs`
- `src/render/amdgpu/renderer.rs`

**Contracts:**

1. **`src/render/amdgpu/effects.rs`:**
   - In `prepare_blur_common()`: replace `sample_fmt` + `build_sq_img_rsrc_linear(target_view.surface, ...)` (`lines 440-447`) with:
     ```rust
     let target_sample_rsrc = target_view.sample_img_rsrc;
     ```
   - Prune any unused `build_sq_img_rsrc_linear` / `LinearTexFormat` imports if still needed only by `allocate_blur_scratch` (they are still used there, so verify 0 warnings).

2. **`src/render/amdgpu/renderer.rs`:**
   - In `AmdGpuRenderer::from_drm`: read `let info = ctx.device.info();` and build:
     - `sample_formats`: all 10 `CLIENT_FORMATS`, each with `modifiers: gfx11_sample_modifiers(fourcc, info.pipe_xor_bits, info.packers)`.
     - `render_formats`: all 4 `OUTPUT_FORMATS`, each with `modifiers: gfx11_render_modifiers(fourcc, info.pipe_xor_bits, info.packers)`.
     - Move `use crate::drm::Modifier;` from module scope (`renderer.rs:17`) into `#[cfg(test)] mod tests` so non-test `cargo check --bin tema` has 0 `unused_imports` warnings.
   - In `FrameResources::record_texture`: also retain `tex.meta_bo` (if `Some(ref meta_bo) = tex.meta_bo`): push `Rc::clone(meta_bo)` to `self.sampled_bos` and if `meta_bo.is_foreign()` push `meta_bo.handle()` to `self.foreign_read_bos`.
   - In `AmdGpuRenderer::readback`: replace `sample_fmt` + `build_sq_img_rsrc_linear(target_view.surface, ...)` (`lines 647-657`) with:
     ```rust
     let src_img_rsrc = target_view.sample_img_rsrc;
     ```
   - Update `amdgpu_renderer_capabilities_api_and_all_formats_advertised` in `renderer.rs` tests to verify:
     - Every advertised `sample_formats` and `render_formats` entry ends with `Modifier::LINEAR.as_u64()` (cursor & fallback invariant).
     - `render_formats` advertises `[256K_R_X, 64K_R_X, LINEAR]` (or `[64K_R_X, 256K_R_X, LINEAR]` if `pipe_xor_bits <= 4`) and never advertises DCC.
     - 4-bpp `sample_formats` advertise `DCC_RETILE` (128B & 64B), `DCC_PIPE_ALIGN` (128B), non-DCC tiled, and `LINEAR`.
     - FP16 `sample_formats` advertise `256K_R_X`, `64K_R_X`, `64K_D`, and `LINEAR` (no DCC).
     - `Nv12`/`P010` `sample_formats` advertise `256K_R_X`, `64K_R_X`, and `LINEAR` (no DCC, no `64K_D`).

**Steps:**
1. Switch `prepare_blur_common` in `src/render/amdgpu/effects.rs` to `target_view.sample_img_rsrc`.
2. Switch `from_drm`, `FrameResources::record_texture`, `readback`, and capability unit tests in `src/render/amdgpu/renderer.rs`.

**Tests:**
- Updated `amdgpu_renderer_capabilities_api_and_all_formats_advertised`.
- All existing 69 `render::amdgpu` tests continue passing (including linear `readback`, blur, and `DmaBuf` conformance tests).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Advertise GFX11 tiled and DCC modifiers and sample tiled targets in readback and blur`

---

## Phase 6.4 — Live Navi 31 Tiled & DCC Hardware Pixel-Comparison Suite vs `VulkanRenderer`

**Goal:** Prove bit/pixel-exact hardware parity on live Navi 31 between `AmdGpuRenderer` and `VulkanRenderer` when sampling real RADV-rendered tiled and DCC-compressed client buffers and when rendering composited frames (with effects, blur, and `linear_blend`) directly into tiled GBM scanout BOs.

**Edit:**
- `src/render/amdgpu/compare_tests.rs`

**Tests (all skipping gracefully if no Navi 31 render node is present):**
1. `live_compare_vulkan_tiled_and_dcc_client_sampling`:
   - Query live `(pipe_xor_bits, packers)` from `AmdGpuDevice::open_from_drm(rig.drm.as_raw_fd())` to build exact hardware modifiers via `encode_amd_gfx11_modifier`.
   - For each client modifier case allocated via `rig.gbm.try_create_bo_with_modifiers(...)` (unwrapping with a descriptive panic message, testing non-tile-aligned sizes like `300x200` and tile-aligned `256x256`):
     1. `Xrgb8888` with `256K_R_X` (`300x200`, `UseFlags::RENDERING | UseFlags::SCANOUT`)
     2. `Argb8888` with `64K_R_X` (`300x200`, `UseFlags::RENDERING | UseFlags::SCANOUT`)
     3. `Argb8888` with `256K_R_X + DCC_PIPE_ALIGN (128B)` (`256x256`, `UseFlags::RENDERING`) — real 2-plane RADV-compressed DCC!
     4. `Xrgb8888` with `256K_R_X + DCC_RETILE (128B)` (`300x200`, `UseFlags::RENDERING | UseFlags::SCANOUT`) — real 3-plane RADV-compressed DCC!
     5. `Xrgb8888` with `256K_R_X + DCC_RETILE (64B)` (`300x200`, `UseFlags::RENDERING | UseFlags::SCANOUT`) — real 3-plane 64B RADV-compressed DCC!
     6. `Xrgb2101010` with `64K_R_X + DCC_RETILE (128B)` (`256x256`, `UseFlags::RENDERING | UseFlags::SCANOUT`) — 10-bit 3-plane RADV-compressed DCC!
     7. `Abgr16161616f` with `256K_R_X` and `64K_D` (`128x128`, `UseFlags::RENDERING`) — FP16 tiled & `64K_D`!
   - Render a spatially rich multi-color gradient + checkerboard + rounded-border scene **into** each GBM BO using `rig.vulkan` (`BlockingFinishFallback`, `OutputPresentationTransform::FlipY`), so Mesa RADV genuinely writes tiled pixels and compresses DCC blocks.
   - Import the SAME exported `DmaBuf` into BOTH `rig.amdgpu` and `rig.vulkan` via `import_dmabuf`, composite it onto an offscreen target in both renderers (with both identity scale and a sub-rect/fractional UV crop to catch any tile-coordinate or stride bug!), read back, and assert `max_diff <= 1`!
2. `live_compare_vulkan_tiled_scanout_targets_blur_and_readback`:
   - Allocate real GBM scanout BOs via `rig.gbm.try_create_bo_with_modifiers(..., UseFlags::RENDERING | UseFlags::SCANOUT)` with `256K_R_X` (`Xrgb8888` `300x200`, `Xrgb2101010` `192x130`) and `64K_R_X` (`Argb8888` `300x200`).
   - For each tiled scanout BO:
     1. Import into `rig.amdgpu.import_output_target(dmabuf)`.
     2. Render a full scene (clear with explicit opaque `clear_color: Some(OUTPUT_BACKGROUND)`, `RenderSyncMode::BlockingFinishFallback`, `OutputPresentationTransform::FlipY`, `linear_blend: None`, colorful textured quads + `WindowBorder` + `WindowShadow` + `WindowBlurBackdrop`) directly into the tiled scanout BO — exercising tiled `CB_COLOR0` writes AND tiled `WindowBlurBackdrop` snapshotting via `target_view.sample_img_rsrc`! (For `Argb8888 64K_R_X`, also run a separate `linear_blend = Some(TransferFunction::Gamma22)` pass on a translucent scene to verify the FP16 linear-to-output transfer draw onto a tiled target.)
     3. Verify `rig.amdgpu.readback(...)` matches a reference `rig.vulkan` render of the same scene with the same explicit `clear_color: Some(OUTPUT_BACKGROUND)` (`tol <= 1` for non-blur region / `<= 3` for blur region; for `Xrgb2101010`, compare against Vulkan 8-bit reference on R/G/B with `A == 255` due to Vulkan's 8-bit blur scratch).
     4. **Cross-vendor hardware swizzle proof:** Import the `AmdGpuRenderer`-rendered tiled scanout `DmaBuf` (already finished via `BlockingFinishFallback` with opaque `OUTPUT_BACKGROUND` clear so byte 3 is `255` even on `Xrgb8888`) into **`rig.vulkan.import_dmabuf(&dmabuf)`**, draw it onto a Vulkan offscreen target, read back via Vulkan, and assert pixel-exact match (`tol <= 1`) against `rig.amdgpu.readback(...)`! That proves our `CB_COLOR0` `256K_R_X`/`64K_R_X` tiled writes are 100% bit-compatible with Mesa RADV and DCN 3.2 scanout.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings (including both new M6 live Navi 31 tiled & DCC comparison suites!).

**Commit:** `Add M6 live Navi 31 tiled and DCC client sampling and scanout comparison tests`
