# Milestone 3a Plan: GFX1100 3D Pipeline Bring-Up and Minimal Hardware Rendering

## Summary

Bring up the complete GFX1100 (Navi 31 / GC 11.0.0) 3D hardware graphics pipeline directly over M1's PM4/BO/QueueSubmitter stack and M2's pure-Rust Wave32 shader compiler (`amdgpu_isa`). Milestone 3a adds `IrOp::PredFromS` for Wave32 NGG dynamic lane masking, GFX1100 3D PM4 packets and verified GC 11.0.0 register constants, linear `CB_COLOR0` / `SQ_IMG_RSRC` / `SQ_IMG_SAMP` / `SQ_BUF_RSRC` descriptor builders, GPU shader upload (with 384-byte `s_code_end` I-cache prefetch padding), sub-1 TiB attribute ring management, 3D pipeline state emission + PWS cache barriers, minimal procedural quad NGG ES-GS + solid/textured/copy PS shaders, a 3D copy-to-GTT readback path, and live Navi 31 pixel-verified hardware rendering tests.

## Prerequisites

- Base commit: `amdgpu-renderer` branch with M1 (`src/render/amdgpu/*`) and M2 (`src/render/amdgpu_isa/*`) merged and passing (`35/35` tests).
- All GFX1100 register offsets and bitfields verified against `/home/sebastien/github/linux/drivers/gpu/drm/amd/include/asic_reg/gc/gc_11_0_0_{offset,sh_mask}.h`, `nvd.h`, `gfx_v11_0.c`, `clearstate_gfx11.h`, Mesa RADV/ACO, and live Navi 31 `RADV_DEBUG=shaders` disassembly.
- **Hardware lesson from M1 Phase 1.4:** GFX11 CPF requires `AMDGPU_VM_PAGE_EXECUTABLE` (`executable = true`) on IB BOs and shader code BOs.

## Read First

- `AMDGPU_RENDERER_DESIGN.md` (Sections 2.3, 2.4, 2.5, 4, 5 M3a)
- `src/render/amdgpu/{mod.rs, device.rs, memory.rs, va.rs, pm4.rs, submit.rs}`
- `src/render/amdgpu_isa/{ir.rs, regalloc.rs, lower.rs, mod.rs}`
- `src/render/vulkan/shaders/texture.vert` and `src/render/vulkan/draw.rs` (lines 907–914, 1535–1564 — Vulkan NDC/viewport convention)
- `/home/sebastien/github/linux/drivers/gpu/drm/amd/include/asic_reg/gc/gc_11_0_0_{offset,sh_mask}.h`

## What It Is, and What It Is Not

**What works when M3a is done:**
- Emitting complete, self-contained GFX1100 3D command buffers (`CONTEXT_CONTROL`, `CLEAR_STATE`, `NUM_INSTANCES`, `ACQUIRE_MEM`, `RELEASE_MEM` PWS barriers, `SET_CONTEXT_REG`, `SET_SH_REG`, `SET_UCONFIG_REG`, `DRAW_INDEX_AUTO`) with exact GC 11.0.0 register layouts.
- Linear `CB_COLOR0` color target setup and `SQ_IMG_RSRC` 2D linear texture + `SQ_IMG_SAMP` (Nearest/Bilinear, `CLAMP_TO_EDGE`) descriptors for `ARGB8888`, `XRGB8888`, `ABGR8888`, `ARGB2101010`, `XRGB2101010`, `ABGR2101010`, `XBGR2101010`, `ABGR16161616F`, `XBGR16161616F`, plus single/two-channel `R8`/`RG88`/`R16`/`RG1616` texture helpers ready for M5.
- Uploading M2 `CompiledShader`s to executable GPU BOs with 384-byte `0xBF9F_0000` (`s_code_end`) prefetch padding, allocating a 64 KiB-aligned sub-1 TiB `AttributeRing`, and executing procedural 4-vertex affine quad NGG ES-GS + PS pipelines on live Navi 31 hardware.
- 3D copy-to-GTT readback path and live Navi 31 pixel-exact verification of solid clears, solid quads, viewport/damage scissor clipping, hardware blending (`None`, `Premultiplied`, `SrcOver`), linear texture sampling (Nearest & Bilinear), 2-pass render-to-texture with PWS CB-to-texture barrier, and multi-format (`ARGB8888`, `XRGB8888`, `ARGB2101010`, `ABGR16161616F`) rendering.

**Out of scope (deferred to later milestones):**
- `GraphicsApi::AmdGpu`, `Renderer`/`Texture`/`RenderTarget`/`OffscreenTarget` trait implementations, `DmaBuf` weak cache, explicit/implicit sync plumbing, and `GbmDevice` linear scanout fix (M3b).
- Rounded-rect SDF, borders, shadows, dim overlays, blur, `capture_transparent`, `config.toml` / `factory.rs` wiring (M4).
- YUV (`NV12`/`P010`), 11 transfer functions / color matrices / tonemapping, FP16 linear-blend pass (M5).
- Tiled / DCC modifiers (M6).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | Hardware 3D graphics pipeline on PM4 GFX ring: merged Wave32 NGG ES-GS (`PRIMGEN_PASSTHRU_EN=1`, `PRIMGEN_PASSTHRU_NO_MSG=1`), sub-1 TiB attribute ring, PS with WQM `lds_param_load` + `v_interp_p10/p2`, linear `CB_COLOR0` targets, hardware `CB_BLEND0_CONTROL`, hardware `PA_SC_VPORT_SCISSOR_0`. |
| D2 | NGG ES-GS PC goes to `SPI_SHADER_PGM_LO_ES` (`0x2CC8`) / `HI_ES` (`0x2CC9`), `RSRC1..4` & `USER_DATA_0..` use `_GS` (`s8..`), `es_vertex_id` arrives in `v5`, passthrough `prim_word` arrives in `v0`, `merged_wave_info` arrives in `s3`, and `gs_attr_offset` arrives in `s5` (byte offset = `(s5 & 0x7FFF) << 9`). |
| D3 | Attribute ring uses a raw non-swizzled `SQ_BUF_RSRC` (`WORD3 = 0x3003_FFAC`, `OOB_SELECT_RAW = 3`) with manual byte offset `soffset = (s5 & 0x7FFF) << 9`, `voffset = v5 << 4`, `imm_offset = attr * 512`, matching SPI's 16B-swizzled 32-lane layout identically with zero MUBUF `idxen` changes. |
| D4 | Linear `CB_COLOR0` and `SQ_IMG_RSRC` both enforce `base_va % 256 == 0` and `stride_bytes % 256 == 0` (rejecting unaligned surfaces with `Err`), encoding `pitch_pixels - 1` in `CB_COLOR0_ATTRIB2.MIP0_WIDTH[27:14]` (`LINEAR_GENERAL = 0`) and `SQ_IMG_RSRC_WORD4[13:0]`. |
| D5 | Inter-pass CB→texture barriers and end-of-IB host-readback flushes use GFX1100 PWS `RELEASE_MEM` (`0xC070_F514`) + `ACQUIRE_MEM` (`PWS_ENA`), requiring no scratch VA. |
| D6 | All quad draws use `PKT3_DRAW_INDEX_AUTO(4, DI_SRC_SEL_AUTO_INDEX)` with `VGT_PRIMITIVE_TYPE = DI_PT_TRISTRIP (6)`, Vulkan top-left NDC (`y = -1` top, `y = +1` bottom, `PA_CL_VPORT_YSCALE = +height * 0.5`), and a reusable 2D affine quad UBO layout carrying `transform`, `tex_transform`, and `item_size` (matching `texture.vert` for M3b–M5 reuse). |

## Versions

No new external crates are added.

## Phase Dependency Graph

```text
Phase 3a.1 (IrOp::PredFromS in amdgpu_isa + GFX1100 3D PM4 packets & GC 11.0.0 register constants)
    │
    ▼
Phase 3a.2 (Linear CB_COLOR0, SQ_IMG_RSRC, SQ_IMG_SAMP, SQ_BUF_RSRC descriptors & alignment checks)
    │
    ▼
Phase 3a.3 (GpuShader uploader, AttributeRing, 3D Pipeline State Emitter & PWS barriers)
    │
    ▼
Phase 3a.4 (Quad NGG ES-GS + Solid/Textured/Copy PS shaders, 3D Readback & Live Navi 31 Pixel Tests)
```

---

## Phase 3a.1 — `IrOp::PredFromS`, GFX1100 3D PM4 Packets, and GC 11.0.0 Register Constants

**Goal:** Add `IrOp::PredFromS` to `amdgpu_isa` (enabling Wave32 NGG dynamic lane masks from `s3`), extend `Pm4Builder` with GFX1100 3D packets, and create verified GC 11.0.0 register/bitfield constants in `src/render/amdgpu/regs.rs`.

**Edit:**
- `src/render/amdgpu_isa/ir.rs` (add `IrOp::PredFromS { dst: Pred, src: SVal }` and `IrBuilder::pred_from_s(&mut self, src: SVal) -> Pred`)
- `src/render/amdgpu_isa/regalloc.rs` (handle `IrOp::PredFromS` in liveness/validation: `use_sval(src)`, `def_pred(dst)`)
- `src/render/amdgpu_isa/lower.rs` (lower `IrOp::PredFromS { dst, src }` -> `s_mov_b32(p_reg(dst), SSrc::Sgpr(s_reg(src)))`)
- `src/render/amdgpu/pm4.rs` (add 3D PM4 packet opcodes and methods on `Pm4Builder`)
- `src/render/amdgpu/regs.rs` (create with `#![allow(dead_code)]`: verified GC 11.0.0 register offset constants, `BlendMode`, and `CB_BLEND0_CONTROL` values)
- `src/render/amdgpu/mod.rs` (export `pub mod regs;`)

**Contracts:**

1. In `src/render/amdgpu_isa/`:
   - `IrOp::PredFromS { dst: Pred, src: SVal }`
   - `IrBuilder::pred_from_s(&mut self, src: SVal) -> Pred`
   - Validation/liveness in `regalloc.rs`: `tracker.use_sval(src, op_idx)?; tracker.def_pred(dst, op_idx)?;`
   - Lowering in `lower.rs`: `s_mov_b32(&mut self.buf, p_reg(alloc, dst), SSrc::Sgpr(s_reg(alloc, src)));`

2. In `src/render/amdgpu/pm4.rs`, add opcodes and `Pm4Builder` methods:
   - Opcodes:
     - `PKT3_CLEAR_STATE: u8 = 0x12`
     - `PKT3_CONTEXT_CONTROL: u8 = 0x28`
     - `PKT3_DRAW_INDEX_AUTO: u8 = 0x2D`
     - `PKT3_NUM_INSTANCES: u8 = 0x2F`
     - `PKT3_ACQUIRE_MEM: u8 = 0x58`
     - `PKT3_SET_CONTEXT_REG: u8 = 0x69`
     - `PKT3_SET_SH_REG: u8 = 0x76`
     - `PKT3_SET_UCONFIG_REG: u8 = 0x79`
     - `DI_SRC_SEL_AUTO_INDEX: u32 = 0x0000_0002`
   - Methods on `Pm4Builder`:
     - `pub fn context_control(&mut self)` -> `[pkt3_header(PKT3_CONTEXT_CONTROL, 2), 0x8000_0000, 0x8000_0000]`
     - `pub fn clear_state(&mut self)` -> `[pkt3_header(PKT3_CLEAR_STATE, 1), 0]`
     - `pub fn num_instances(&mut self, count: u32)` -> `[pkt3_header(PKT3_NUM_INSTANCES, 1), count]`
     - `pub fn set_context_reg(&mut self, abs_dw: u32, val: u32)` -> calls `set_context_reg_seq(abs_dw, &[val])`
     - `pub fn set_context_reg_seq(&mut self, abs_dw: u32, vals: &[u32])`: asserts `(0xA000..0xA400).contains(&abs_dw)` and `!vals.is_empty()` and `(abs_dw as usize + vals.len()) <= 0xA400`; emits `[pkt3_header(PKT3_SET_CONTEXT_REG, 1 + vals.len()), abs_dw - 0xA000, ...vals]`
     - `pub fn set_sh_reg(&mut self, abs_dw: u32, val: u32)` -> calls `set_sh_reg_seq(abs_dw, &[val])`
     - `pub fn set_sh_reg_seq(&mut self, abs_dw: u32, vals: &[u32])`: asserts `(0x2C00..0x3000).contains(&abs_dw)` and `!vals.is_empty()` and `(abs_dw as usize + vals.len()) <= 0x3000`; emits `[pkt3_header(PKT3_SET_SH_REG, 1 + vals.len()), abs_dw - 0x2C00, ...vals]`
     - `pub fn set_uconfig_reg(&mut self, abs_dw: u32, val: u32)` -> calls `set_uconfig_reg_seq(abs_dw, &[val])`
     - `pub fn set_uconfig_reg_seq(&mut self, abs_dw: u32, vals: &[u32])`: asserts `(0xC000..0xC800).contains(&abs_dw)` and `!vals.is_empty()` and `(abs_dw as usize + vals.len()) <= 0xC800`; emits `[pkt3_header(PKT3_SET_UCONFIG_REG, 1 + vals.len()), abs_dw - 0xC000, ...vals]`
     - `pub fn draw_index_auto(&mut self, vertex_count: u32)` -> `[pkt3_header(PKT3_DRAW_INDEX_AUTO, 2), vertex_count, DI_SRC_SEL_AUTO_INDEX]`
     - `pub fn acquire_mem_gcr(&mut self, gcr_cntl: u32)`: emits full-range GFX1100 `PKT3_ACQUIRE_MEM` (`[pkt3_header(PKT3_ACQUIRE_MEM, 7), 0, 0xFFFF_FFFF, 0x00FF_FFFF, 0, 0, 0x0000_000A, gcr_cntl]`)
     - `pub fn pws_cb_flush_and_wait(&mut self, wait_pfp: bool, inv_icache: bool)`:
       1. `PKT3_RELEASE_MEM` (body 7): `[pkt3_header(PKT3_RELEASE_MEM, 7), 0xC070_F514, 0, 0, 0, 0, 0, 0]` (`CACHE_FLUSH_AND_INV_TS_EVENT | EVENT_INDEX(5) | GLM_WB | GLM_INV | GLV_INV | GL1_INV | GL2_INV | GL2_WB | SEQ_FORWARD | GLK_INV | PWS_ENABLE`)
       2. `PKT3_ACQUIRE_MEM` (body 7): `[pkt3_header(PKT3_ACQUIRE_MEM, 7), if wait_pfp { 0x0002_2000 } else { 0x0002_2800 }, 0xFFFF_FFFF, 0x01FF_FFFF, 0, 0, 0x8000_0000, u32::from(inv_icache)]`

3. In `src/render/amdgpu/regs.rs`, exact verified GC 11.0.0 absolute dword register constants:
   - **SH registers (`0x2C00..0x3000`):**
     - `SPI_SHADER_PGM_RSRC4_PS = 0x2C01`, `SPI_SHADER_PGM_RSRC3_PS = 0x2C07`, `SPI_SHADER_PGM_LO_PS = 0x2C08`, `SPI_SHADER_PGM_HI_PS = 0x2C09`, `SPI_SHADER_PGM_RSRC1_PS = 0x2C0A`, `SPI_SHADER_PGM_RSRC2_PS = 0x2C0B`, `SPI_SHADER_USER_DATA_PS_0 = 0x2C0C`, `SPI_SHADER_REQ_CTRL_PS = 0x2C30`, `SPI_SHADER_USER_ACCUM_PS_0 = 0x2C32`.
     - `SPI_SHADER_PGM_RSRC4_GS = 0x2C81`, `SPI_SHADER_PGM_RSRC3_GS = 0x2C87`, `SPI_SHADER_PGM_LO_GS = 0x2C88`, `SPI_SHADER_PGM_HI_GS = 0x2C89`, `SPI_SHADER_PGM_RSRC1_GS = 0x2C8A`, `SPI_SHADER_PGM_RSRC2_GS = 0x2C8B`, `SPI_SHADER_USER_DATA_GS_0 = 0x2C8C`, `SPI_SHADER_USER_ACCUM_ESGS_0 = 0x2CB2`, `SPI_SHADER_PGM_LO_ES = 0x2CC8`, `SPI_SHADER_PGM_HI_ES = 0x2CC9`.
   - **Context registers (`0xA000..0xA400`):**
     - `DB_RENDER_CONTROL = 0xA000`, `DB_COUNT_CONTROL = 0xA001`, `DB_RENDER_OVERRIDE = 0xA003`, `DB_RENDER_OVERRIDE2 = 0xA004`, `PA_SC_SCREEN_SCISSOR_TL = 0xA00C`, `PA_SC_SCREEN_SCISSOR_BR = 0xA00D`, `DB_Z_INFO = 0xA010`, `DB_STENCIL_INFO = 0xA011`, `DB_RMI_L2_CACHE_CONTROL = 0xA01F`, `PA_SC_WINDOW_OFFSET = 0xA080`, `PA_SC_WINDOW_SCISSOR_TL = 0xA081`, `PA_SC_WINDOW_SCISSOR_BR = 0xA082`, `PA_SC_CLIPRECT_RULE = 0xA083`, `PA_SC_EDGERULE = 0xA08C`, `PA_SU_HARDWARE_SCREEN_OFFSET = 0xA08D`, `CB_TARGET_MASK = 0xA08E`, `CB_SHADER_MASK = 0xA08F`, `PA_SC_GENERIC_SCISSOR_TL = 0xA090`, `PA_SC_GENERIC_SCISSOR_BR = 0xA091`, `PA_SC_VPORT_SCISSOR_0_TL = 0xA094`, `PA_SC_VPORT_SCISSOR_0_BR = 0xA095`, `PA_SC_VPORT_ZMIN_0 = 0xA0B4`, `PA_SC_VPORT_ZMAX_0 = 0xA0B5`, `CB_RMI_GL2_CACHE_CONTROL = 0xA104`, `CB_BLEND_RED = 0xA105`, `DB_STENCIL_CONTROL = 0xA10B`, `PA_CL_VPORT_XSCALE = 0xA10F`, `SPI_PS_INPUT_CNTL_0 = 0xA191`, `SPI_VS_OUT_CONFIG = 0xA1B1`, `SPI_PS_INPUT_ENA = 0xA1B3`, `SPI_PS_INPUT_ADDR = 0xA1B4`, `SPI_INTERP_CONTROL_0 = 0xA1B5`, `SPI_PS_IN_CONTROL = 0xA1B6`, `SPI_BARYC_CNTL = 0xA1B8`, `SPI_TMPRING_SIZE = 0xA1BA`, `SPI_SHADER_IDX_FORMAT = 0xA1C2`, `SPI_SHADER_POS_FORMAT = 0xA1C3`, `SPI_SHADER_Z_FORMAT = 0xA1C4`, `SPI_SHADER_COL_FORMAT = 0xA1C5`, `SX_PS_DOWNCONVERT_CONTROL = 0xA1D4`, `SX_PS_DOWNCONVERT = 0xA1D5`, `SX_BLEND_OPT_EPSILON = 0xA1D6`, `SX_BLEND_OPT_CONTROL = 0xA1D7`, `CB_BLEND0_CONTROL = 0xA1E0`, `GE_MAX_OUTPUT_PER_SUBGROUP = 0xA1FF`, `DB_DEPTH_CONTROL = 0xA200`, `DB_EQAA = 0xA201`, `CB_COLOR_CONTROL = 0xA202`, `DB_SHADER_CONTROL = 0xA203`, `PA_CL_CLIP_CNTL = 0xA204`, `PA_SU_SC_MODE_CNTL = 0xA205`, `PA_CL_VTE_CNTL = 0xA206`, `PA_CL_VS_OUT_CNTL = 0xA207`, `PA_SU_SMALL_PRIM_FILTER_CNTL = 0xA20C`, `PA_CL_NGG_CNTL = 0xA20E`, `PA_SC_MODE_CNTL_0 = 0xA292`, `PA_SC_MODE_CNTL_1 = 0xA293`, `VGT_PRIMITIVEID_EN = 0xA2A1`, `VGT_DRAW_PAYLOAD_CNTL = 0xA2A6`, `VGT_ESGS_RING_ITEMSIZE = 0xA2AB`, `VGT_REUSE_OFF = 0xA2AD`, `VGT_GS_MAX_VERT_OUT = 0xA2CE`, `GE_NGG_SUBGRP_CNTL = 0xA2D3`, `VGT_SHADER_STAGES_EN = 0xA2D5`, `DB_ALPHA_TO_MASK = 0xA2DC`, `VGT_GS_INSTANCE_CNT = 0xA2E4`, `PA_SC_CENTROID_PRIORITY_0 = 0xA2F5`, `PA_SC_LINE_CNTL = 0xA2F7`, `PA_SC_AA_CONFIG = 0xA2F8`, `PA_SU_VTX_CNTL = 0xA2F9`, `PA_CL_GB_VERT_CLIP_ADJ = 0xA2FA`, `PA_SC_AA_MASK_X0Y0_X1Y0 = 0xA30E`, `PA_SC_SHADER_CONTROL = 0xA310`, `PA_SC_BINNER_CNTL_0 = 0xA311`, `PA_SC_BINNER_CNTL_1 = 0xA312`, `PA_SC_NGG_MODE_CNTL = 0xA314`, `PA_SC_BINNER_CNTL_2 = 0xA315`, `CB_COLOR0_BASE = 0xA318`, `CB_COLOR0_VIEW = 0xA31B`, `CB_COLOR0_INFO = 0xA31C`, `CB_COLOR0_ATTRIB = 0xA31D`, `CB_COLOR0_FDCC_CONTROL = 0xA31E`, `CB_COLOR0_DCC_BASE = 0xA325`, `CB_COLOR0_BASE_EXT = 0xA390`, `CB_COLOR0_DCC_BASE_EXT = 0xA3A8`, `CB_COLOR0_ATTRIB2 = 0xA3B0`, `CB_COLOR0_ATTRIB3 = 0xA3B8`.
   - **UCONFIG registers (`0xC000..0xC800`):**
     - `VGT_PRIMITIVE_TYPE = 0xC242`, `GE_MIN_VTX_INDX = 0xC249`, `GE_INDX_OFFSET = 0xC24A`, `GE_MULTI_PRIM_IB_RESET_EN = 0xC24B`, `GE_MAX_VTX_INDX = 0xC259`, `VGT_INSTANCE_BASE_ID = 0xC25A`, `GE_CNTL = 0xC25B`, `GE_STEREO_CNTL = 0xC25F`, `GE_PC_ALLOC = 0xC260`, `GE_USER_VGPR_EN = 0xC262`, `VGT_GS_OUT_PRIM_TYPE = 0xC266`, `PA_SU_LINE_STIPPLE_VALUE = 0xC280`, `PA_SC_LINE_STIPPLE_STATE = 0xC281`, `SPI_GS_THROTTLE_CNTL1 = 0xC444`, `SPI_GS_THROTTLE_CNTL2 = 0xC445`, `SPI_ATTRIBUTE_RING_BASE = 0xC446`, `SPI_ATTRIBUTE_RING_SIZE = 0xC447`.
   - **Named constants & `BlendMode`:**
     - `GCR_CNTL_INV_ALL: u32 = 0x0000_C3B1` (`GL2_WB(1<<15) | GL2_INV(1<<14) | GL1_INV(1<<9) | GLV_INV(1<<8) | GLK_INV(1<<7) | GLM_INV(1<<5) | GLM_WB(1<<4) | GLI_INV(1<<0)`; `GL2_RANGE = 0 = ALL`; matches Linux `gfx_v11_0.c:6929-6937`)
     - `DI_PT_TRILIST: u32 = 4`, `DI_PT_TRISTRIP: u32 = 6`
     - `VGT_GS_OUT_PRIM_TRISTRIP: u32 = 2`
     - `SPI_SHADER_COL_FORMAT_32_ABGR: u32 = 9`, `SPI_SHADER_COL_FORMAT_FP16_ABGR: u32 = 4`
     - `VGT_SHADER_STAGES_EN_NGG_PASSTHRU_W32: u32 = 0x0641_2010` (`ES_EN=2 | PRIMGEN_EN | MAX_PRIMGRP_IN_WAVE=2 | GS_W32_EN | PRIMGEN_PASSTHRU_EN | PRIMGEN_PASSTHRU_NO_MSG`)
     - `#[derive(Clone, Copy, Debug, Eq, PartialEq)] pub enum BlendMode { None, Premultiplied, SrcOver }` with `pub const fn cb_blend0_control(self) -> u32`: `None => 0x0000_0000`, `Premultiplied => 0x6501_0501`, `SrcOver => 0x6501_0504`.

**Steps:**
1. Add `IrOp::PredFromS` across `ir.rs`, `regalloc.rs`, and `lower.rs`.
2. Add 3D PM4 packets to `src/render/amdgpu/pm4.rs`.
3. Create `src/render/amdgpu/regs.rs` and export it in `src/render/amdgpu/mod.rs`.

**Tests:**
- `pred_from_s_compiles_and_disassembles_on_gfx1100` in `amdgpu_isa/lower.rs` (verifies `PredFromS` + `b.if_(...)` emits `s_mov_b32` + `s_and_saveexec_b32` + `s_cbranch_execz` and passes `llvm-mc`).
- `pm4_3d_packets_and_register_offsets_match_gfx1100` in `pm4.rs` (verifies `context_control`, `clear_state`, `num_instances`, `set_context_reg_seq`, `set_sh_reg_seq`, `set_uconfig_reg_seq` including `SPI_ATTRIBUTE_RING_BASE = 0xC446` -> offset `0x0446`, `draw_index_auto`, `acquire_mem_gcr`, `pws_cb_flush_and_wait`, and `BlendMode::cb_blend0_control`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add PredFromS IR op, GFX1100 3D PM4 packets, and GC 11.0.0 register constants`

---

## Phase 3a.2 — Linear `CB_COLOR0`, `SQ_IMG_RSRC`, `SQ_IMG_SAMP`, and `SQ_BUF_RSRC` Descriptor Builders

**Goal:** Implement GFX1100 linear color-target (`CB_COLOR0`), 2D linear texture (`SQ_IMG_RSRC`), sampler (`SQ_IMG_SAMP`), and raw attribute-ring (`SQ_BUF_RSRC`) descriptor builders with strict 256-byte linear VA/stride alignment validation.

**Edit:**
- `src/render/amdgpu/descriptors.rs` (create with `#![allow(dead_code)]`)
- `src/render/amdgpu/mod.rs` (export `pub mod descriptors;`)

**Contracts:**

In `src/render/amdgpu/descriptors.rs`:
```rust
use drm::buffer::DrmFourcc;

pub const GFX11_LINEAR_ALIGN_BYTES: u64 = 256;
pub const GFX11_MAX_DIM: u32 = 16384;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SamplerFilter {
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinearColorFormat {
    Argb8888,
    Xrgb8888,
    Abgr8888,
    Argb2101010,
    Xrgb2101010,
    Abgr2101010,
    Xbgr2101010,
    Abgr16161616F,
    Xbgr16161616F,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinearTexFormat {
    Color(LinearColorFormat),
    R8Unorm,
    Rg88Unorm,
    R16Unorm,
    Rg1616Unorm,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinearSurfaceDesc {
    pub va: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CbColorTargetRegs {
    pub base: u32,
    pub base_ext: u32,
    pub view: u32,
    pub info: u32,
    pub attrib: u32,
    pub attrib2: u32,
    pub attrib3: u32,
    pub fdcc_control: u32,
    pub dcc_base: u32,
    pub dcc_base_ext: u32,
    pub spi_col_format: u32,
    pub sx_downconvert: u32,
    pub fp16_packed_export: bool,
}
```
Exact methods & encoding rules:
- `LinearColorFormat::from_fourcc(fourcc: DrmFourcc) -> Option<Self>` matching `DrmFourcc::{Argb8888, Xrgb8888, Abgr8888, Argb2101010, Xrgb2101010, Abgr2101010, Xbgr2101010, Abgr16161616f, Xbgr16161616f}` (note lowercase `f` on `DrmFourcc`'s FP16 variants) and `bytes_per_pixel(self) -> u32` (`4` for 8888/2101010, `8` for 16161616F) and `LinearTexFormat::bytes_per_pixel(self) -> u32` (`1` for `R8Unorm`, `2` for `Rg88Unorm`/`R16Unorm`, `4` for `Rg1616Unorm`).
- `pub fn validate_linear_surface(desc: LinearSurfaceDesc, bpp: u32) -> Result<u32, String>`:
  - Reject `bpp == 0`.
  - Reject `width == 0 || height == 0 || width > GFX11_MAX_DIM || height > GFX11_MAX_DIM`.
  - Reject `va == 0 || va % GFX11_LINEAR_ALIGN_BYTES != 0 || va >= (1u64 << 48)`.
  - Reject `stride_bytes == 0 || (stride_bytes as u64) % GFX11_LINEAR_ALIGN_BYTES != 0 || stride_bytes % bpp != 0`.
  - Compute `pitch_pixels = stride_bytes / bpp`; reject `pitch_pixels < width || pitch_pixels > GFX11_MAX_DIM`.
  - Return `Ok(pitch_pixels)`.
- `pub fn build_cb_color0_linear(surface: LinearSurfaceDesc, format: LinearColorFormat) -> Result<CbColorTargetRegs, String>`:
  - Calls `validate_linear_surface(surface, format.bytes_per_pixel())?` -> `pitch_pixels`.
  - Exact GFX1100 `CB_COLOR0_INFO`, `ATTRIB` (`FORCE_DST_ALPHA_1[2]`), `SPI_SHADER_COL_FORMAT` (`FP16_ABGR = 4`, `fp16_packed_export = true`, `sx_downconvert = 0` across all 9 formats because GFX1100 CB separate-alpha blending requires `SPI_SHADER_COL_FORMAT_FP16_ABGR` for `<=16`-bit formats, matching Mesa RADV):
    - `Argb8888`: `info = 0x0002_880A`, `attrib = 0`, `spi_col_format = 4` (`FP16_ABGR`), `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Xrgb8888`: `info = 0x0002_880A`, `attrib = 1 << 2`, `spi_col_format = 4`, `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Abgr8888`: `info = 0x0002_800A`, `attrib = 0`, `spi_col_format = 4`, `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Argb2101010`: `info = 0x0002_8809`, `attrib = 0`, `spi_col_format = 4`, `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Xrgb2101010`: `info = 0x0002_8809`, `attrib = 1 << 2`, `spi_col_format = 4`, `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Abgr2101010`: `info = 0x0002_8009`, `attrib = 0`, `spi_col_format = 4`, `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Xbgr2101010`: `info = 0x0002_8009`, `attrib = 1 << 2`, `spi_col_format = 4`, `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Abgr16161616F`: `info = 0x0006_070C`, `attrib = 0`, `spi_col_format = 4` (`FP16_ABGR`), `sx_downconvert = 0`, `fp16_packed_export = true`.
    - `Xbgr16161616F`: `info = 0x0006_070C`, `attrib = 1 << 2`, `spi_col_format = 4`, `sx_downconvert = 0`, `fp16_packed_export = true`.
  - `base = (surface.va >> 8) as u32`, `base_ext = ((surface.va >> 40) & 0xFF) as u32`, `view = 0`.
  - `attrib2 = ((surface.height - 1) & 0x3FFF) | (((pitch_pixels - 1) & 0x3FFF) << 14)`.
  - `attrib3 = 0x0100_0000` (`COLOR_SW_MODE=0` `SW_LINEAR`, `RESOURCE_TYPE=1` `TEX_2D`).
  - `fdcc_control = 0`, `dcc_base = 0`, `dcc_base_ext = 0`.
- `pub fn build_sq_img_rsrc_linear(surface: LinearSurfaceDesc, format: LinearTexFormat) -> Result<[u32; 8], String>`:
  - Calls `validate_linear_surface(surface, format.bytes_per_pixel())?` -> `pitch_pixels`.
  - Exact GFX1100 `(gfx11_format, dst_sel_12bit)`:
    - `Argb8888`: `(42, 0xF2E)`, `Xrgb8888`: `(42, 0x32E)`, `Abgr8888`: `(42, 0xFAC)`
    - `Argb2101010`: `(36, 0xF2E)`, `Xrgb2101010`: `(36, 0x32E)`, `Abgr2101010`: `(36, 0xFAC)`, `Xbgr2101010`: `(36, 0x3AC)`
    - `Abgr16161616F`: `(57, 0xFAC)`, `Xbgr16161616F`: `(57, 0x3AC)`
    - `R8Unorm`: `(1, 0x204)`, `Rg88Unorm`: `(14, 0x22C)`, `R16Unorm`: `(7, 0x204)`, `Rg1616Unorm`: `(23, 0x22C)`
  - `w_m1 = surface.width - 1`, `h_m1 = surface.height - 1`, `p_m1 = pitch_pixels - 1`.
  - `w0 = (surface.va >> 8) as u32`
  - `w1 = ((surface.va >> 40) as u32 & 0xFF) | ((gfx11_format & 0xFF) << 20) | ((w_m1 & 0x3) << 30)`
  - `w2 = ((w_m1 >> 2) & 0xFFF) | ((h_m1 & 0x3FFF) << 14)`
  - `w3 = (dst_sel_12bit & 0xFFF) | (9 << 28)` (`BASE_LEVEL=0, LAST_LEVEL=0, SW_MODE=0, TYPE=9 SQ_RSRC_IMG_2D`)
  - `w4 = p_m1 & 0x3FFF` (`DEPTH[12:0]` + `PITCH_MSB[13]`, `BASE_ARRAY=0`)
  - `w5 = 4 << 20` (`PERF_MOD = 4`)
  - `w6 = 0`, `w7 = 0`.
- `pub fn build_sq_img_samp_2d(filter: SamplerFilter) -> [u32; 4]`:
  - `w0 = 0x1000_0092` (`CLAMP_X/Y/Z = CLAMP_LAST_TEXEL(2)`, `DISABLE_CUBE_WRAP=1`, `TRUNC_COORD=0`, normalized UVs)
  - `w1 = 0`
  - `w2 = match filter { Nearest => 0x2000_0000, Linear => 0x2050_0000 }` (`ANISO_OVERRIDE=1`, `XY_MAG/MIN_FILTER`)
  - `w3 = 0`.
- `pub fn build_attr_ring_buf_rsrc(attr_ring_va: u64, total_bytes: u32) -> Result<[u32; 4], String>`:
  - Reject `attr_ring_va == 0 || attr_ring_va % 65536 != 0 || attr_ring_va >= (1u64 << 48) || total_bytes == 0`.
  - `w0 = attr_ring_va as u32`
  - `w1 = ((attr_ring_va >> 32) as u32) & 0xFFFF` (`STRIDE=0, SWIZZLE_ENABLE=0`)
  - `w2 = total_bytes`
  - `w3 = 0x3003_FFAC` (`DST_SEL_XYZW | GFX11_FORMAT_32_32_32_32_FLOAT(63) | OOB_SELECT_RAW(3)`).

**Steps:**
1. Create `src/render/amdgpu/descriptors.rs` with all types, format tables, validation, and descriptor builders.
2. Export `pub mod descriptors;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `cb_color0_and_sq_img_rsrc_encode_all_formats_and_pitch_msb` (verifies exact bitfields across all 9 color formats + 4 YUV plane formats, including `pitch_pixels = 8192` / `8256` testing `PITCH_MSB` bit 13 in `SQ_IMG_RSRC_WORD4` and `MIP0_WIDTH` in `CB_COLOR0_ATTRIB2`, plus `build_sq_img_samp_2d` and `build_attr_ring_buf_rsrc`).
- `linear_surface_validation_rejects_unaligned_and_oob` (rejects unaligned VA, unaligned stride, `stride < width * bpp`, `width == 0`, `width > 16384`, `va == 0`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add GFX1100 linear CB, texture, sampler, and attribute-ring descriptors`

---

## Phase 3a.3 — GPU Shader Uploader, Attribute Ring, and GFX1100 3D Pipeline Emitter

**Goal:** Implement `GpuShader` (executable BO upload with 384-byte `s_code_end` I-cache prefetch padding), `AttributeRing` (sub-1 TiB 64 KiB-aligned allocation), and GFX1100 3D pipeline state emission helpers (3D preamble, target/viewport/scissor/blend/shader/user-data binding, and quad draw emission).

**Edit:**
- `src/render/amdgpu/pipeline.rs` (create with `#![allow(dead_code)]`)
- `src/render/amdgpu/mod.rs` (export `pub mod pipeline;`)

**Contracts:**

In `src/render/amdgpu/pipeline.rs`:
```rust
pub const SHADER_PREFETCH_PAD_DWORDS: usize = 96; // 384 bytes of s_code_end (0xBF9F_0000)
pub const S_CODE_END: u32 = 0xBF9F_0000;
pub const ATTR_RING_SIZE_PER_SE: u32 = 512 * 1024; // 512 KiB per SE (8 * 64 KiB; 3 MiB total on 6-SE Navi 31)

pub struct GpuShader {
    bo: GpuBo,
    stage: ShaderStage,
    pgm_rsrc1: u32,
    pgm_rsrc2: u32,
    inst_pref_size: u32,
    uses_discard: bool,
    num_params: u8,
}

pub struct AttributeRing {
    bo: GpuBo,
    size_per_se: u32,
    total_bytes: u32,
    buf_rsrc: [u32; 4],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScissorRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}
```
Exact contracts:
1. **`GpuShader::upload(device: &Rc<AmdGpuDevice>, compiled: &CompiledShader) -> Result<Self, String>`:**
   - Reject `compiled.code.is_empty()`.
   - Compute `code_bytes = compiled.code.len() * 4`, `total_bytes = ((code_bytes + SHADER_PREFETCH_PAD_DWORDS * 4) as u64).max(4096)`.
   - Allocate BO via `let mut bo = device.alloc_bo(BoDomain::GttWriteCombined, VaZone::Main, total_bytes, 256, true, true)?;` (**`executable = true`**, `AMDGPU_VM_MTYPE_DEFAULT` so shaders remain L2/I$-cached on GPU, 256-byte aligned for `code_va >> 8`!).
   - Verify `bo.va().ok_or_else(|| "shader BO missing GPU VA".to_string())?` and write via `let dst = bo.as_mut_slice().ok_or_else(|| "shader BO missing CPU mapping".to_string())?;`: copy `compiled.code` little-endian dwords, then write `SHADER_PREFETCH_PAD_DWORDS` copies of `S_CODE_END` (`0xBF9F_0000`).
   - Compute `inst_pref_size = ((code_bytes as u32).div_ceil(128)).min(63)`.
   - Accessors: `va(&self) -> u64` (unwrapping `self.bo.va().expect("shader BO has GPU VA")`), `stage(&self) -> ShaderStage`, `pgm_rsrc1(&self) -> u32`, `pgm_rsrc2(&self) -> u32`, `inst_pref_size(&self) -> u32`, `uses_discard(&self) -> bool`, `num_params(&self) -> u8`, `col_format_fp16_packed(&self) -> bool` (returns `true` iff `matches!(self.stage, ShaderStage::Ps { col_format_fp16_packed: true, .. })`).
2. **`AttributeRing::new(device: &Rc<AmdGpuDevice>) -> Result<Self, String>`:**
   - `num_se = device.info().num_shader_engines.max(1)`.
   - `size_per_se = ATTR_RING_SIZE_PER_SE` (`512 KiB`, aligned to `65536`).
   - `total_bytes = size_per_se.checked_mul(num_se).ok_or(...)?`; return `Err(...)` if `total_bytes > 16 * 1024 * 1024`.
   - Allocate BO via `let bo = device.alloc_bo(BoDomain::Vram, VaZone::Low32BitBase, total_bytes as u64, 65536, false, false)?;` (**`VaZone::Low32BitBase`**, 64 KiB aligned so `va >> 16` fits in 32-bit `SPI_ATTRIBUTE_RING_BASE`!).
   - Extract `let va = bo.va().ok_or_else(|| "attribute ring BO missing GPU VA".to_string())?;` and build `buf_rsrc = build_attr_ring_buf_rsrc(va, total_bytes)?`.
   - Accessors: `va(&self) -> u64`, `size_per_se(&self) -> u32`, `total_bytes(&self) -> u32`, `buf_rsrc(&self) -> [u32; 4]`, `spi_attribute_ring_base(&self) -> u32` (`(va >> 16) as u32`), `spi_attribute_ring_size(&self) -> u32` (`(((size_per_se >> 16) - 1) & 0xFF) | (1 << 17)`).
3. **`pub fn emit_3d_preamble(pm4: &mut Pm4Builder, attr_ring: &AttributeRing)`:**
   - `pm4.context_control();`
   - `pm4.clear_state();`
   - `pm4.acquire_mem_gcr(GCR_CNTL_INV_ALL);` (invalidates I$, K$, V$, L1, L2 so newly CPU-written shaders/UBOs/textures are visible!)
   - `pm4.num_instances(1);`
   - Emit attribute ring & throttle UCONFIG regs (`SPI_GS_THROTTLE_CNTL1..SPI_ATTRIBUTE_RING_SIZE` at `0xC444..0xC447`): `[0x1235_5123, 0x0001_544D, attr_ring.spi_attribute_ring_base(), attr_ring.spi_attribute_ring_size()]`.
   - Emit UCONFIG static defaults:
     - `VGT_PRIMITIVE_TYPE = DI_PT_TRISTRIP (6)`
     - `GE_MIN_VTX_INDX = 0`, `GE_INDX_OFFSET = 0`, `GE_MULTI_PRIM_IB_RESET_EN = 4`
     - `GE_MAX_VTX_INDX = 0xFFFF_FFFF`, `VGT_INSTANCE_BASE_ID = 0`, `GE_CNTL = 0x1F81_0080`
     - `GE_STEREO_CNTL = 0`, `GE_PC_ALLOC = 0`, `GE_USER_VGPR_EN = 0`
     - `VGT_GS_OUT_PRIM_TYPE = VGT_GS_OUT_PRIM_TRISTRIP (2)`
     - `PA_SU_LINE_STIPPLE_VALUE = 0`, `PA_SC_LINE_STIPPLE_STATE = 0`
   - Emit SH static defaults:
     - `SPI_SHADER_REQ_CTRL_PS = 0x0000_0007`
     - `SPI_SHADER_USER_ACCUM_PS_0..3 = [0; 4]`
     - `SPI_SHADER_USER_ACCUM_ESGS_0..3 = [0; 4]`
     - `SPI_SHADER_PGM_LO_GS = 0`, `SPI_SHADER_PGM_HI_GS = 0`
   - Emit Context static defaults (all verified against `gc_11_0_0_{offset,sh_mask}.h` and `clearstate_gfx11.h`):
     - `DB_RENDER_CONTROL = 0`, `DB_COUNT_CONTROL = 0`, `DB_RENDER_OVERRIDE = 0`, `DB_RENDER_OVERRIDE2 = 0`
     - `DB_Z_INFO = 0`, `DB_STENCIL_INFO = 0`, `DB_RMI_L2_CACHE_CONTROL = 0x0015_0055`, `DB_STENCIL_CONTROL = 0`, `DB_DEPTH_CONTROL = 0`, `DB_EQAA = 0`, `DB_ALPHA_TO_MASK = 0`
     - `PA_SC_WINDOW_OFFSET = 0`, `PA_SC_CLIPRECT_RULE = 0x0000_FFFF`, `PA_SC_EDGERULE = 0xAA99_AAAA`, `PA_SU_HARDWARE_SCREEN_OFFSET = 0`
     - `PA_SC_GENERIC_SCISSOR_TL = 0x8000_0000`, `PA_SC_GENERIC_SCISSOR_BR = 0x4000_4000`
     - `PA_SC_VPORT_ZMIN_0 = 0.0f32.to_bits()`, `PA_SC_VPORT_ZMAX_0 = 1.0f32.to_bits()`
     - `CB_TARGET_MASK = 0xF`, `CB_SHADER_MASK = 0xF`, `CB_RMI_GL2_CACHE_CONTROL = 0x0055_0055`, `CB_BLEND_RED..ALPHA = [0; 4]`
     - `SX_PS_DOWNCONVERT_CONTROL = 0xFF`, `SX_BLEND_OPT_EPSILON = 0`, `SX_BLEND_OPT_CONTROL = 0`
     - `CB_COLOR_CONTROL = 0x00CC_0010` (`CB_NORMAL | ROP3_COPY`)
     - `PA_CL_CLIP_CNTL = 0x0C08_0000` (`DX_CLIP_SPACE_DEF | ZCLIP_NEAR_DISABLE | ZCLIP_FAR_DISABLE`)
     - `PA_SU_SC_MODE_CNTL = 0`, `PA_CL_VTE_CNTL = 0x0000_043F`, `PA_CL_VS_OUT_CNTL = 0`
     - `PA_SU_SMALL_PRIM_FILTER_CNTL = 1`, `PA_CL_NGG_CNTL = 0`
     - `PA_SC_MODE_CNTL_0 = 2` (`VPORT_SCISSOR_ENABLE=1`), `PA_SC_MODE_CNTL_1 = 0`
     - `PA_SC_CENTROID_PRIORITY_0..1 = [0, 0]`, `PA_SC_LINE_CNTL = 0x1000`, `PA_SC_AA_CONFIG = 0`, `PA_SU_VTX_CNTL = 0x5`
     - `PA_CL_GB_{VERT,HORZ}_{CLIP,DISC}_ADJ = [1.0f32.to_bits(); 4]`
     - `PA_SC_AA_MASK_X0Y0_X1Y0..X0Y1_X1Y1 = [0xFFFF_FFFF, 0xFFFF_FFFF]`
     - `PA_SC_SHADER_CONTROL = 0`
     - `PA_SC_BINNER_CNTL_0 = 0x19FC_0123`, `PA_SC_BINNER_CNTL_1 = 0x03FF_0010`, `PA_SC_NGG_MODE_CNTL = 0x0000_0010`, `PA_SC_BINNER_CNTL_2 = 0`
     - `GE_MAX_OUTPUT_PER_SUBGROUP = 128`, `GE_NGG_SUBGRP_CNTL = 1`, `VGT_ESGS_RING_ITEMSIZE = 1`, `VGT_REUSE_OFF = 0`, `VGT_DRAW_PAYLOAD_CNTL = 0`, `VGT_PRIMITIVEID_EN = 0`, `VGT_GS_MAX_VERT_OUT = 0`, `VGT_GS_INSTANCE_CNT = 4`, `VGT_SHADER_STAGES_EN = VGT_SHADER_STAGES_EN_NGG_PASSTHRU_W32`
     - `SPI_SHADER_IDX_FORMAT = 1`, `SPI_SHADER_POS_FORMAT = 4`, `SPI_SHADER_Z_FORMAT = 0`
     - `SPI_PS_INPUT_ENA = 2`, `SPI_PS_INPUT_ADDR = 2`, `SPI_INTERP_CONTROL_0 = 0`, `SPI_BARYC_CNTL = 0`, `SPI_TMPRING_SIZE = 0`.
4. **`pub fn emit_bind_color_target(pm4: &mut Pm4Builder, regs: &CbColorTargetRegs, width: u32, height: u32)`:**
   - Emits `CB_COLOR0_BASE`, `CB_COLOR0_VIEW`, `CB_COLOR0_INFO`, `CB_COLOR0_ATTRIB`, `CB_COLOR0_FDCC_CONTROL`, `CB_COLOR0_DCC_BASE`, `CB_COLOR0_BASE_EXT`, `CB_COLOR0_DCC_BASE_EXT`, `CB_COLOR0_ATTRIB2`, `CB_COLOR0_ATTRIB3`.
   - Emits `SPI_SHADER_COL_FORMAT = regs.spi_col_format` and `SX_PS_DOWNCONVERT = regs.sx_downconvert`.
   - Emits `PA_SC_SCREEN_SCISSOR_TL = 0`, `PA_SC_SCREEN_SCISSOR_BR = (height << 16) | width`.
   - Emits `PA_SC_WINDOW_SCISSOR_TL = 0x8000_0000`, `PA_SC_WINDOW_SCISSOR_BR = (height << 16) | width`.
   - Emits Vulkan top-left viewport (`PA_CL_VPORT_XSCALE..ZOFFSET` at `0xA10F..0xA114`): `[w*0.5, w*0.5, h*0.5, h*0.5, 1.0, 0.0]`.
   - Sets default `PA_SC_VPORT_SCISSOR_0` to full `(0, 0, width, height)`.
5. **`pub fn emit_scissor(pm4: &mut Pm4Builder, scissor: ScissorRect)`:**
   - Computes `x0 = scissor.x.min(16384)`, `y0 = scissor.y.min(16384)`, `x1 = scissor.x.saturating_add(scissor.width).min(16384)`, `y1 = scissor.y.saturating_add(scissor.height).min(16384)`.
   - Emits `PA_SC_VPORT_SCISSOR_0_TL = (1 << 31) | (y0 << 16) | x0`, `PA_SC_VPORT_SCISSOR_0_BR = (y1 << 16) | x1`.
6. **`pub fn emit_blend_mode(pm4: &mut Pm4Builder, mode: BlendMode)`:**
   - Emits `CB_BLEND0_CONTROL = mode.cb_blend0_control()`.
7. **`pub fn emit_bind_shaders(pm4: &mut Pm4Builder, gs: &GpuShader, ps: &GpuShader)`:**
   - Asserts `matches!(gs.stage(), ShaderStage::NggGs { .. })`, `matches!(ps.stage(), ShaderStage::Ps { .. })`, and `gs.num_params() >= ps.num_params()`.
   - GS SH regs:
     - `SPI_SHADER_PGM_LO_ES = (gs.va() >> 8) as u32`, `SPI_SHADER_PGM_HI_ES = ((gs.va() >> 40) & 0xFF) as u32`.
     - `SPI_SHADER_PGM_RSRC1_GS = gs.pgm_rsrc1()` (preserves `WGP_MODE = 1 << 27` from M2; valid because `LATE_ALLOC_GS = 0`, `GE_PC_ALLOC = 0`, and `CU_EN = 0xFFFF` enable all WGPs with no CU masking).
     - `SPI_SHADER_PGM_RSRC2_GS = gs.pgm_rsrc2()`.
     - `SPI_SHADER_PGM_RSRC3_GS = 0x003F_FFFF` (`CU_EN = 0xFFFF | WAVE_LIMIT = 0x3F`).
     - `SPI_SHADER_PGM_RSRC4_GS = 0x0000_0001 | ((gs.inst_pref_size() & 0x3F) << 23)`.
   - PS SH regs:
     - `SPI_SHADER_PGM_LO_PS = (ps.va() >> 8) as u32`, `SPI_SHADER_PGM_HI_PS = ((ps.va() >> 40) & 0xFF) as u32`.
     - `SPI_SHADER_PGM_RSRC1_PS = ps.pgm_rsrc1()`, `SPI_SHADER_PGM_RSRC2_PS = ps.pgm_rsrc2()`.
     - `SPI_SHADER_PGM_RSRC3_PS = 0x007F_FFFF`.
     - `SPI_SHADER_PGM_RSRC4_PS = 0x0000_FFFF | ((ps.inst_pref_size() & 0x3F) << 16)`.
   - Context linkage regs:
     - `gs_params = u32::from(gs.num_params())`, `ps_params = u32::from(ps.num_params())`.
     - `SPI_VS_OUT_CONFIG = ((gs_params.max(1) - 1) << 1) | if gs_params == 0 { 1 << 7 } else { 0 }` (always derived from `gs.num_params()`, so SPI allocates attribute-ring storage whenever GS writes varyings!).
     - `SPI_PS_IN_CONTROL = 0x0000_8000 | ps_params` (`PS_W32_EN | NUM_INTERP`).
     - For `i in 0..ps_params`: `SPI_PS_INPUT_CNTL_0 + i = i` (smooth f32 varying `i`).
     - `DB_SHADER_CONTROL = (1 << 4) | if ps.uses_discard() { 1 << 6 } else { 0 }`.
8. **`pub fn emit_gs_user_data(pm4: &mut Pm4Builder, start_slot: u32, dwords: &[u32])`** and **`pub fn emit_ps_user_data(pm4: &mut Pm4Builder, start_slot: u32, dwords: &[u32])`**:
   - If `dwords.is_empty()`, return early. Assert `(start_slot as usize) + dwords.len() <= 32`, then emit contiguous `SET_SH_REG` writes at `SPI_SHADER_USER_DATA_GS_0 + start_slot` / `SPI_SHADER_USER_DATA_PS_0 + start_slot`.
9. **`pub fn emit_draw_quad(pm4: &mut Pm4Builder)`**:
   - Emits `pm4.draw_index_auto(4)`.

**Steps:**
1. Create `src/render/amdgpu/pipeline.rs` implementing `GpuShader`, `AttributeRing`, `ScissorRect`, and all state emission helpers.
2. Export `pub mod pipeline;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `pipeline_preamble_and_state_emission_match_gfx1100` (unit test checking exact emitted PM4 register offsets/values for `emit_3d_preamble`, `emit_bind_color_target`, `emit_scissor`, `emit_blend_mode`, `emit_bind_shaders`, `emit_gs_user_data`, `emit_ps_user_data`, `emit_draw_quad`).
- `live_upload_shader_and_alloc_attribute_ring` (uses `let Some(dev) = crate::render::amdgpu::open_test_navi31() else { return; };`; uploads a compiled M2 shader verifying 256B alignment, `inst_pref_size()`, and 384B `S_CODE_END` padding via `shader.bo.as_slice()`; allocates `AttributeRing` verifying `< 1 TiB` VA and 64 KiB alignment).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add GFX1100 GPU shader uploader, attribute ring, and 3D pipeline emitter`

---

## Phase 3a.4 — Basic Quad NGG+PS Shaders, 3D Readback, and Live Navi 31 Pixel Tests

**Goal:** Build the reusable affine quad NGG ES-GS shader and minimal solid/textured/copy PS shaders via M2 (`amdgpu_isa`), implement a 3D copy-to-GTT readback helper, and prove live pixel-exact 3D hardware rendering on Navi 31 across clears, quads, scissors, hardware blending, linear texture sampling, multi-pass PWS barriers, and multi-format targets.

**Edit:**
- `src/render/amdgpu/shaders_basic.rs` (create with `#![allow(dead_code)]`)
- `src/render/amdgpu/mod.rs` (export `pub mod shaders_basic;`)

**Contracts:**

In `src/render/amdgpu/shaders_basic.rs`:

1. **Reusable Quad Vertex UBO (`QuadVertexUniforms`, `#[repr(C, align(16))]`, 112 bytes, 16-byte aligned):**
   ```rust
   #[repr(C, align(16))]
   #[derive(Clone, Copy, Debug)]
   pub struct QuadVertexUniforms {
       /// Offset 0: Clip-space column 0 `[dx_x, dx_y, 0.0, 0.0]`
       pub transform_c0: [f32; 4],
       /// Offset 16: Clip-space column 1 `[dy_x, dy_y, 0.0, 0.0]`
       pub transform_c1: [f32; 4],
       /// Offset 32: Clip-space column 2 (origin) `[ox, oy, 0.0, 0.0]`
       pub transform_c2: [f32; 4],
       /// Offset 48: Texture-space column 0 `[du_x, dv_x, 0.0, 0.0]`
       pub tex_c0: [f32; 4],
       /// Offset 64: Texture-space column 1 `[du_y, dv_y, 0.0, 0.0]`
       pub tex_c1: [f32; 4],
       /// Offset 80: Texture-space column 2 (origin) `[u0, v0, 0.0, 0.0]`
       pub tex_c2: [f32; 4],
       /// Offset 96: `[item_width, item_height, 0.0, 0.0]`
       pub item_size: [f32; 4],
   }
   const _: () = assert!(core::mem::size_of::<QuadVertexUniforms>() == 112);
   ```
   *(112 bytes, matching `texture.vert` columns 0..2 directly so M3b/M4/M5 can reuse the exact same quad NGG ES-GS shader and `Mat3::to_gl_array()` helper!)*
   - Helper `QuadVertexUniforms::fullscreen() -> Self`: maps unit square `(0..1, 0..1)` to clip `(-1..+1, -1..+1)` (`c0=[2,0,0,0], c1=[0,2,0,0], c2=[-1,-1,0,0]`), UVs `(0..1, 0..1)` (`tex_c0=[1,0,0,0], tex_c1=[0,1,0,0], tex_c2=[0,0,0,0]`), `item_size=[1,1,0,0]`.
   - Helper `QuadVertexUniforms::pixel_rect(x: f32, y: f32, w: f32, h: f32, target_w: f32, target_h: f32) -> Self`: maps `(0..1)^2` to pixel rect `[x..x+w, y..y+h]` in Vulkan top-left NDC (`clip_x = 2*px/target_w - 1`, `clip_y = 2*py/target_h - 1`), UVs `(0..1)^2`, `item_size=[w, h, 0, 0]`.

2. **Procedural Quad NGG ES-GS Shader (`build_quad_ngg_gs(num_params: u8) -> Result<CompiledShader, CompileError>`):**
   - If `num_params > 1`, return `Err(CompileError::InvalidOperand("quad NGG GS supports at most 1 param"))`.
   - `ShaderStage::NggGs { user_sgpr_count: 6, pinned_vgpr_count: 6, num_params }` (`num_params` is `0` for solid-fill without varyings, or `1` for `attr0 = (u, v, local_x, local_y)`).
   - **Precondition:** Single-quad draw with `es_verts < 32` and `gs_prims < 32` (4-vertex `DI_PT_TRISTRIP` has `es_verts = 4`, `gs_prims = 2`), because GFX11 `s_lshl_b32` masks shift counts to 5 bits (`shift & 31`).
   - User data ABI:
     - `SPI_SHADER_USER_DATA_GS_0..3` (`s[8:11]`): `attr_ring_desc` (`[u32; 4]`)
     - `SPI_SHADER_USER_DATA_GS_4..5` (`s[12:13]`): 64-bit GPU VA of `QuadVertexUniforms`
   - Hardware inputs pinned: `s3 = b.pinned_sgpr(3)` (`merged_wave_info`), `s5 = b.pinned_sgpr(5)` (`gs_attr_offset`), `attr_ring_desc = b.pinned_sgroup(8, 4)`, `ubo_ptr = b.pinned_sgroup(12, 2)`, `v0 = b.pinned_vgpr(0)` (passthrough `prim_word`), `v5 = b.pinned_vgpr(5)` (`es_vertex_id`).
   - **Hardware lesson (verified live on Navi 31):** GFX1100 NGG ES-GS waves enter with `EXEC_LO = 0x0000_0001` (only lane 0 active), so `compile_shader` emits `s_mov_b32 exec_lo, -1` in the `NggGs` prologue before any `If` (`s_and_saveexec_b32`) lane masking.
   - Exact `IrBuilder` sequence:
     1. Compute `s_ff = b.sconst_u32(0xFF)`, `s_one = b.sconst_u32(1)`, `s_eight = b.sconst_u32(8)`.
        - `es_verts = b.sand_b32(s3, s_ff)`, `es_mask = b.ssub_u32(b.slshl(s_one, es_verts), s_one)`, `pred_es = b.pred_from_s(es_mask)`.
        - `gs_prims = b.sand_b32(b.slshr(s3, s_eight), s_ff)`, `gs_mask = b.ssub_u32(b.slshl(s_one, gs_prims), s_one)`, `pred_gs = b.pred_from_s(gs_mask)`.
     2. `b.if_(pred_gs); b.export_prim(v0, true); b.end_if();`
     3. `b.if_(pred_es);`
        - `v_one_u = b.vconst_u32(1)`, `vx = b.vcvt_f32_u32(b.vand_b32(v5, v_one_u))`, `vy = b.vcvt_f32_u32(b.vand_b32(b.vlshr_u32(v5, v_one_u), v_one_u))`.
        - Load `c0 = b.sload_group(ubo_ptr, 0, 4)`, `c1 = b.sload_group(ubo_ptr, 16, 4)`, `c2 = b.sload_group(ubo_ptr, 32, 4)`; convert lanes `0`/`1` via `b.vfrom_s(b.sgroup_lane(..., lane))`.
        - Compute `clip_x = b.vfma_f32(vx, c0_x, b.vfma_f32(vy, c1_x, c2_x))`, `clip_y = b.vfma_f32(vx, c0_y, b.vfma_f32(vy, c1_y, c2_y))`, `z = b.vconst_f32(0.0)`, `w = b.vconst_f32(1.0)`.
        - If `num_params > 0`:
          - Load `tc0 = b.sload_group(ubo_ptr, 48, 4)`, `tc1 = b.sload_group(ubo_ptr, 64, 4)`, `tc2 = b.sload_group(ubo_ptr, 80, 4)`, `sz = b.sload_group(ubo_ptr, 96, 4)`; convert lanes `0`/`1` via `b.vfrom_s(b.sgroup_lane(..., lane))`.
          - Compute `u = b.vfma_f32(vx, tc0_x, b.vfma_f32(vy, tc1_x, tc2_x))`, `v = b.vfma_f32(vx, tc0_y, b.vfma_f32(vy, tc1_y, tc2_y))`, `lx = b.vmul_f32(vx, sz_x)`, `ly = b.vmul_f32(vy, sz_y)`.
          - Compute `soffset = b.slshl(b.sand_b32(s5, b.sconst_u32(0x7FFF)), b.sconst_u32(9))`, `voffset = b.vlshl_u32(v5, b.vconst_u32(4))`.
          - `attr0 = b.vgroup_from(&[u, v, lx, ly])`.
          - `b.attr_ring_store128(attr0, voffset, attr_ring_desc, soffset, 0)`.
        - `b.export_pos0([clip_x, clip_y, z, w], true);`
        - `b.end_if();`

3. **Minimal Pixel Shaders (`build_solid_ps`, `build_textured_ps`):**
   - `pub fn build_solid_ps(fp16_packed: bool) -> Result<CompiledShader, CompileError>`:
     - `ShaderStage::Ps { user_sgpr_count: 4, num_params: 0, col_format_fp16_packed: fp16_packed }`.
     - User data ABI: `SPI_SHADER_USER_DATA_PS_0..3` (`s0..s3`) = `[r.to_bits(), g.to_bits(), b.to_bits(), a.to_bits()]` (inline push constants — zero UBO load!).
     - Converts `s0..s3` via `vfrom_s` and calls `export_mrt0([r, g, b, a])`.
   - `pub fn build_textured_ps(fp16_packed: bool) -> Result<CompiledShader, CompileError>`:
     - `ShaderStage::Ps { user_sgpr_count: 14, num_params: 1, col_format_fp16_packed: fp16_packed }`.
     - User data ABI (note 4-alignment of `SGroup(8)` and `SGroup(4)`!):
       - `SPI_SHADER_USER_DATA_PS_0..7` (`s[0:7]`): `SQ_IMG_RSRC` (`[u32; 8]`, 4-aligned!)
       - `SPI_SHADER_USER_DATA_PS_8..11` (`s[8:11]`): `SQ_IMG_SAMP` (`[u32; 4]`, 4-aligned!)
       - `SPI_SHADER_USER_DATA_PS_12` (`s12`): `alpha.to_bits()` (`f32`)
       - `SPI_SHADER_USER_DATA_PS_13` (`s13`): `force_opaque_alpha` (`u32`: `0` = preserve sampled alpha * `alpha`, `1` = output `a = 1.0`)
       - *(Hardware `prim_mask` arrives in `s14` = `s{user_sgpr_count}`!)*
     - Interpolates `u = b.interp_param(0, 0)`, `v = b.interp_param(0, 1)`, packs `coords = b.vgroup_from(&[u, v])`, samples `rgba = b.image_sample_lz(coords, img_desc, samp_desc, 0xF)`, unpacks lanes `0..3`, computes `alpha_v = b.vfrom_s(s_alpha)`, `out_r/g/b = sample_r/g/b * alpha_v`, `scaled_a = sample_a * alpha_v`, `is_opaque = b.vcmp_u32(CmpOp::Ne, b.vfrom_s(s_force_opaque), b.vconst_u32(0))`, `out_a = b.vselect(is_opaque, b.vconst_f32(1.0), scaled_a)`, calls `b.export_mrt0([out_r, out_g, out_b, out_a])`.

4. **`Basic3dContext` and 3D Copy-to-GTT Readback Contracts:**
   ```rust
   pub struct Basic3dContext {
       pub device: Rc<AmdGpuDevice>,
       pub submitter: QueueSubmitter,
       pub attr_ring: AttributeRing,
       pub gs_no_param: GpuShader,
       pub gs_1_param: GpuShader,
       pub ps_solid_f32: GpuShader,
       pub ps_solid_fp16: GpuShader,
       pub ps_tex_f32: GpuShader,
       pub ps_tex_fp16: GpuShader,
   }

   impl Basic3dContext {
       pub fn new(device: Rc<AmdGpuDevice>) -> Result<Self, String>;
       pub fn upload_ubo_bytes(&self, bytes: &[u8]) -> Result<GpuBo, String>;
       pub fn upload_quad_ubo(&self, data: &QuadVertexUniforms) -> Result<GpuBo, String>;
       pub fn submit_pm4(
           &mut self,
           pm4: &mut Pm4Builder,
           retained: Box<dyn std::any::Any>,
       ) -> Result<PendingFrame, String>;
       pub fn readback_to_rgba8_via_3d_copy(
           &mut self,
           src: LinearSurfaceDesc,
           src_format: LinearColorFormat,
       ) -> Result<Vec<u8>, String>;
   }
   ```
   Exact mechanics:
   - `upload_ubo_bytes` / `upload_quad_ubo`: rejects empty payloads, allocates `BoDomain::GttWriteCombined`, `VaZone::Main`, `size = (bytes.len() as u64).max(4096)`, `align = 256`, `map_cpu = true`, `executable = false`, checks `bo.va()`, and copies `bytes` (`upload_quad_ubo` serializes `QuadVertexUniforms::to_le_bytes()` with zero `unsafe`).
   - `submit_pm4`: calls `pm4.pad_to_dwords(8)`, allocates an IB BO in `BoDomain::GttWriteCombined`, `VaZone::Main`, `size = ((pm4.len() * 4) as u64).max(4096)`, `align = 32`, `map_cpu = true`, **`executable = true`** (CPF requires `AMDGPU_VM_PAGE_EXECUTABLE`!), copies dwords, submits via `self.submitter.submit(&SubmitRequest { ib_va, ib_dwords: pm4.len() as u32, foreign_read_bos: &[], foreign_write_bos: &[], wait_syncobjs: &[], vm_timeline_point: self.device.latest_vm_timeline_point() }, Box::new((ib_bo, retained)))`. (`self`, specifically `attr_ring` and shader BOs, must outlive any returned `PendingFrame` until completed.)
   - `readback_to_rgba8_via_3d_copy`: validates `src` upfront via `let src_img_rsrc = build_sq_img_rsrc_linear(src, LinearTexFormat::Color(src_format))?;`, computes `dst_stride = ((src.width * 4) as u64).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES) as u32`, allocates a **cacheable** CPU-mappable GTT staging BO (`let staging_bo = self.device.alloc_bo(BoDomain::GttCacheable, VaZone::Main, (dst_stride as u64 * src.height as u64).max(4096), 256, true, false)?;` — declared before `frame` so `PendingFrame::drop` drains GPU before `staging_bo` can drop on error/timeout; matches Design §2.4!), uploads `ubo_bo = self.upload_quad_ubo(&QuadVertexUniforms::fullscreen())?`, emits `emit_3d_preamble`, binds `staging_bo` as `LinearColorFormat::Abgr8888`, binds `gs_1_param` + `ps_tex_fp16` (matching `dst_regs.fp16_packed_export == true`), binds GS user data via `emit_gs_user_data(&mut pm4, 0, &[r[0], r[1], r[2], r[3], ubo_va as u32, (ubo_va >> 32) as u32])` (`r = self.attr_ring.buf_rsrc()`), binds PS user data via `emit_ps_user_data(&mut pm4, 0, &[src_img_rsrc..., samp_nearest..., 1.0f32.to_bits(), 0])`, `emit_blend_mode(BlendMode::None)`, `emit_draw_quad`, **emits `pm4.pws_cb_flush_and_wait(false, false)`** (flushing CB → GL2 → host GTT!), submits via `let frame = self.submit_pm4(&mut pm4, Box::new(ubo_bo))?;`, calls `frame.wait_cpu(Duration::from_secs(5))?`, and copies tightly-packed `src.width * 4` bytes per row from `staging_bo.as_slice()` into `Vec<u8>`.
   - *(Note on `Xrgb8888` readback in M3a: sampling `LinearColorFormat::Xrgb8888` uses `dst_sel = 0x32E` = `ZYX1`, so readback alpha is `255`; M3b handles raw byte-3 pass-through readback separately when needed.)*

**Steps:**
1. Create `src/render/amdgpu/shaders_basic.rs` implementing `QuadVertexUniforms`, `build_quad_ngg_gs`, `build_solid_ps`, `build_textured_ps`, and `Basic3dContext` (with `readback_to_rgba8_via_3d_copy`).
2. Export `pub mod shaders_basic;` in `src/render/amdgpu/mod.rs`.
3. Add comprehensive live Navi 31 hardware rendering tests in `src/render/amdgpu/shaders_basic.rs` (all live tests use `let Some(dev) = crate::render::amdgpu::open_test_navi31() else { return; };` to skip cleanly on hosts without Navi 31).

**Tests:**
- `basic_shaders_compile_and_disassemble_on_gfx1100` (compiles `gs_no_param`, `gs_1_param`, `ps_solid_f32/fp16`, `ps_tex_f32/fp16` and verifies all 6 with `llvm-mc -mcpu=gfx1100`).
- `live_3d_solid_clear_quad_and_scissor_on_navi31` (renders fullscreen background clear, smaller red quad, and scissor-clipped green quad into linear VRAM `ARGB8888` target, reads back via 3D copy to GTT staging BO, asserts exact pixel RGBA values inside/outside quad and scissor boundary!).
- `live_3d_hardware_blend_modes_on_navi31` (renders translucent quads with `BlendMode::None`, `BlendMode::Premultiplied`, and `BlendMode::SrcOver` over known background, asserts exact hardware-blended RGBA values within ±1 LSB!).
- `live_3d_textured_quad_nearest_and_bilinear_on_navi31` (uploads 2×2 checkerboard linear texture, renders stretched quads with `SamplerFilter::Nearest` and `SamplerFilter::Linear`, asserts exact nearest texels and smooth bilinear midpoint!).
- `live_3d_two_pass_rtt_with_pws_barrier_on_navi31` (Pass 1 renders solid colored quadrants into linear VRAM Target A -> emits `pws_cb_flush_and_wait` in the **same IB** -> Pass 2 samples Target A into Target B -> reads back Target B -> asserts exact pixels proving CB→L2→TCP cache coherence!).
- `live_3d_multiformat_targets_xrgb8_10bit_fp16_on_navi31` (renders known colors into `XRGB8888`, `ARGB2101010`, and `ABGR16161616F` using `ps_solid_fp16` matching `col_format_fp16_packed == true`, reads back each via `readback_to_rgba8_via_3d_copy`, asserts exact decoded RGB/A values including FP16 packed export!).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings (including all 5 live Navi 31 3D pixel-verified hardware tests!).

**Commit:** `Add GFX1100 quad NGG+PS shaders, 3D readback, and live Navi 31 pixel tests`
