# Milestone 2 Plan: Pure-Rust GFX1100 (RDNA 3) Shader IR, Register Allocator, and ISA Encoder

## Summary

Implement a zero-dependency pure-Rust GFX1100 (RDNA 3, Wave32) shader compiler under `src/render/amdgpu_isa/` comprising: GFX1100 operand/ABI types, binary instruction encoders for all scalar/SMEM/vector/VOP3/MUBUF/MIMG/VINTERP/EXP instruction classes needed by `tema`'s 3D compositor pipeline, a typed structured Wave32 `ShaderIr` with safe math primitives and structured `EXEC_LO` control flow, a linear-scan SGPR/VGPR register allocator with contiguous aligned tuple support, and a GFX1100 lowering + automatic waitcnt/hazard pass (`s_waitcnt`, `s_waitcnt_vscnt`, `s_waitcnt_depctr`, PS `s_wqm_b32` around `lds_param_load`) producing hardware-ready `CompiledShader` blobs verified against `llvm-mc --disassemble -triple=amdgcn-amd-amdpal -mcpu=gfx1100`.

## Prerequisites

- Base commit: `amdgpu-renderer` branch with `AMDGPU_RENDERER_DESIGN.md` committed.
- Disassembly oracle tests use `/usr/bin/llvm-mc` (LLVM 22.1.8 verified on this host) and skip gracefully if `llvm-mc` is absent from `PATH`.
- Independent of M1: touches only `src/render/amdgpu_isa/*` (and adds `pub(crate) mod amdgpu_isa;` to `src/render/mod.rs`).

## Read First

- `AMDGPU_RENDERER_DESIGN.md` (Sections 1, 2.4, 2.5, 3, 4, 5 M2)
- `src/render/mod.rs`
- `src/render/vulkan/shaders/` (`texture.vert`, `texture.frag`, `blur.frag`, `border.frag`, `shadow.frag`) and `src/render/shaders_common/{rounded_rect.glsl, color.glsl}`
- `/home/sebastien/github/linux/drivers/gpu/drm/amd/include/asic_reg/gc/gc_11_0_0_sh_mask.h` (`SPI_SHADER_PGM_RSRC1_{GS,PS}`, `SPI_SHADER_PGM_RSRC2_{GS,PS}`)

## What It Is, and What It Is Not

**What works when M2 is done:**
- Encoding every required GFX1100 instruction (`SOPP`, `SOPK`, `SOP1`, `SOP2`, `SOPC`, `SMEM`, `VOP1`, `VOP2`, `VOPC`, `VOP3` including `v_cmp_*_e64`, `MUBUF` `buffer_store_b32/b128` with cache-policy bits, `MIMG` `image_sample_lz`, `LDS_PARAM_LOAD`, `VINTERP` `v_interp_p10_f32`/`v_interp_p2_f32`, `EXP` `prim`/`pos0`/`mrt0`) to exact little-endian `u32` words verified by `llvm-mc --disassemble -mcpu=gfx1100`.
- Constructing Wave32 NGG ES-GS and PS shaders using a typed `IrBuilder` with structured `if/else`, mutable `VVal` assignment, safe `discard` (guaranteed `exp mrt0 off, off, off, off done` before `s_endpgm`), zero-guarded `pow`, accurate FMA-refined division, `log`, `sqrt`, `sin`/`cos`, scalar UBO/descriptor loads, explicit LOD-0 2D image sampling, attribute-ring stores (`b32` and `b128`), and WQM-wrapped LDS barycentric interpolation.
- Allocating SGPRs (`s0..s105`) and VGPRs (`v0..v255`) with configurable hardware ABI pinning and aligned multi-register tuples (`[2]`/`[4]`/`[8]` SGPRs, `[2]`/`[4]` VGPRs).
- Lowering `ShaderIr` to `CompiledShader` (`code: Vec<u32>` unpadded for clean disassembly + exact GFX1100 `SPI_SHADER_PGM_RSRC1/2` metadata) with automatic `s_waitcnt`, `s_waitcnt_vscnt`, `s_waitcnt_depctr` (`VALUTransUseHazard` and `VM_VSRC` hazards), and WQM wrapping.

**Out of scope (deferred to later milestones):**
- GPU shader BO upload (including trailing 384-byte `0xBF9F_0000` `s_code_end` I-cache prefetch padding) and 3D PM4 pipeline registers (M3a).
- Actual compositor shader programs (`texture`, `blur`, `border`, `shadow`, `color`) beyond representative sample NGG+PS shaders used in unit tests (M3a, M4, M5).
- Wave64, compute shaders, register spilling to scratch memory (`CompileError::OutOfSgprs` / `OutOfVgprs` if exceeded).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | Pure-Rust GFX1100 (RDNA 3) Wave32-only compiler; zero LLVM/shaderc build or runtime dependency. |
| D2 | `exp param*`, `exp null`, and `exp ... compr` do NOT exist on GFX1100: NGG ES-GS writes varyings to the attribute ring via `buffer_store_b32`/`b128` (`glc \| slc`) and waits via `s_waitcnt_vscnt null, 0` before exports; PS wraps `lds_param_load` in `s_wqm_b32` and interpolates with `v_interp_p10_f32`/`v_interp_p2_f32`; all-discarded PS waves execute `exp mrt0 off, off, off, off done; s_endpgm`; FP16 packed export uses `v_cvt_pk_rtz_f16_f32` + `exp mrt0 v_rg, v_ba, off, off done`. |
| D3 | Single-mip compositor textures always use `image_sample_lz` (explicit LOD 0) so discarding before sampling never relies on helper-lane derivatives. |
| D4 | `llvm-mc --disassemble -triple=amdgcn-amd-amdpal -mcpu=gfx1100` is used as a test-time oracle and skips gracefully if absent. |
| D5 | All opcodes, bitfields, `SPI_SHADER_PGM_RSRC1/2` shifts, and `s_waitcnt_depctr` hazards verified against LLVM 22.1.8 (`llvm-mc` / `llc`) and `gc_11_0_0_sh_mask.h`. |

## Versions

No new external crates are added.

## Phase Dependency Graph

M2 phases execute sequentially in the M2 worktree (`2.1 -> 2.2 -> 2.3 -> 2.4`) in parallel with M1 (`M1_PLAN.md`):

```text
Phase 2.1 (Operands, ABI constants, Scalar/SMEM/SOPP encoder + llvm-mc test harness)
   │
   ▼
Phase 2.2 (Vector ALU, VOP3/VOPC_E64, MUBUF, MIMG, VINTERP, EXP encoder)
   │
   ▼
Phase 2.3 (Structured Wave32 ShaderIr, safe math builders, Linear-Scan Regalloc)
   │
   ▼
Phase 2.4 (GFX1100 Lowering, Waitcnt/Hazard/WQM pass, CompiledShader metadata + full-shader oracle tests)
```

---

## Phase 2.1 — GFX1100 Operands, Hardware ABI Constants, and Scalar/SMEM/SOPP Encoder

**Goal:** Define GFX1100 operand/register types, exact scalar/SOPP/SOPK/SMEM binary encoders, and the `llvm-mc` disassembly test helper.

**Edit:**
- `src/render/mod.rs` (add `pub(crate) mod amdgpu_isa;`)
- `src/render/amdgpu_isa/mod.rs` (create)
- `src/render/amdgpu_isa/operand.rs` (create)
- `src/render/amdgpu_isa/encode_scalar.rs` (create)

**Contracts:**

In `src/render/amdgpu_isa/operand.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Sgpr(pub u8); // 0..=105

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Vgpr(pub u8); // 0..=255

pub const SREG_VCC_LO: u8 = 106; // 0x6A
pub const SREG_VCC_HI: u8 = 107; // 0x6B
pub const SREG_NULL: u8 = 124;   // 0x7C
pub const SREG_M0: u8 = 125;     // 0x7D (GFX11 M0 = 125)
pub const SREG_EXEC_LO: u8 = 126;// 0x7E
pub const SREG_EXEC_HI: u8 = 127;// 0x7F
pub const SREG_LITERAL: u8 = 255;// 0xFF

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SSrc {
    Sgpr(u8),
    VccLo,
    Null,
    M0,
    ExecLo,
    InlineInt(i8),      // 0..=64 => 128 + n (0x80..=0xC0); -16..=-1 => (192 - n) (0xC1..=0xD0)
    InlineFloat(InlineF32),
    Literal(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InlineF32 {
    PosHalf,    // 240 (0.5)
    NegHalf,    // 241 (-0.5)
    PosOne,     // 242 (1.0)
    NegOne,     // 243 (-1.0)
    PosTwo,     // 244 (2.0)
    NegTwo,     // 245 (-2.0)
    PosFour,    // 246 (4.0)
    NegFour,    // 247 (-4.0)
    InvTwoPi,   // 248 (1 / (2 * pi) = 0x3E22_F983)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VSrc {
    Scalar(SSrc),
    Vgpr(u8), // encoded as 256 + n in 9-bit src fields
}
```
Exact `SSrc::encode_u8`:
- `Sgpr(n)` => `assert!(n <= 105); n`
- `InlineInt(n)` => `0..=64 => (128u8 + n as u8)`, `-16..=-1 => (192i16 - i16::from(n)) as u8` (panics if outside `-16..=64`)
- `InlineFloat(f)` => `240..=248`
- `Literal(_)` => `255`
- Helper `SSrc::from_f32(v: f32)` uses `InlineInt(0)` for `+0.0` (`v.to_bits() == 0`), `InlineFloat` for exact bit matches (`0.5, -0.5, 1.0, -1.0, 2.0, -2.0, 4.0, -4.0, 0x3E22_F983`), else `Literal(v.to_bits())`.
- Helper `SSrc::from_i32(v: i32)` uses `InlineInt(v as i8)` for `-16..=64`, else `Literal(v as u32)`.

In `src/render/amdgpu_isa/encode_scalar.rs` (all opcodes verified against LLVM 22.1.8 `llvm-mc -mcpu=gfx1100`):
- `CodeBuf { words: Vec<u32> }` with `push`, `len`, `words`, `patch_branch_offset(word_idx, rel_words: i16)` (`self.words[word_idx] = (self.words[word_idx] & 0xFFFF_0000) | ((rel_words as u16) as u32)` — note `(rel_words as u16) as u32` prevents negative sign-extension from clobbering bits `[31:16]`!).
- **`SOPP`** (`0xBF80_0000 | ((op as u32) << 16) | (simm16 as u32)`):
  - `S_NOP = 0x00`, `S_WAITCNT_DEPCTR = 0x08`, `S_WAITCNT = 0x09`, `S_BRANCH = 0x20`, `S_CBRANCH_SCC0 = 0x21`, `S_CBRANCH_SCC1 = 0x22`, `S_CBRANCH_VCCZ = 0x23`, `S_CBRANCH_VCCNZ = 0x24`, `S_CBRANCH_EXECZ = 0x25`, `S_CBRANCH_EXECNZ = 0x26`, `S_ENDPGM = 0x30`, `S_SENDMSG = 0x36` (`MSG_GS_ALLOC_REQ = 0x0009`).
  - `pack_waitcnt_gfx11(vmcnt: u8, expcnt: u8, lgkmcnt: u8) -> u16`: `(((vmcnt & 0x3F) as u16) << 10) | (((lgkmcnt & 0x3F) as u16) << 4) | ((expcnt & 0x07) as u16)`.
  - Named `depctr` constants (verified via `llvm-mc`/`llc`):
    - `DEPCTR_VA_VDST_0: u16 = 0x0F9F` (`s_waitcnt_depctr depctr_va_vdst(0)`, mitigates `VALUTransUseHazard`).
    - `DEPCTR_VM_VSRC_0: u16 = 0xFF83` (`s_waitcnt_depctr depctr_vm_vsrc(0)`, waits for VMEM/MUBUF/MIMG VGPR source reads).
- **`SOPK` `s_waitcnt_vscnt`**: `0xBC7C_0000 | (cnt as u32 & 0xFFFF)` (`s_waitcnt_vscnt null, cnt`).
- **`SOP1`** (`sdst: u8`, allowing `0..=105`, `SREG_VCC_LO`, `SREG_M0`, `SREG_EXEC_LO`; `0xBE80_0000 | ((sdst as u32) << 16) | ((op as u32) << 8) | (ssrc0 as u32)` + optional literal):
  - `S_MOV_B32 = 0x00`, `S_WQM_B32 = 0x1C`, `S_NOT_B32 = 0x1E`, `S_AND_SAVEEXEC_B32 = 0x20`.
- **`SOP2`** (`sdst: u8`, allowing `0..=105`, `SREG_VCC_LO`, `SREG_M0`, `SREG_EXEC_LO`; `0x8000_0000 | ((op as u32) << 23) | ((sdst as u32) << 16) | ((ssrc1 as u32) << 8) | (ssrc0 as u32)` + optional single literal — assert that if both `ssrc0` and `ssrc1` are `SSrc::Literal`, their values are equal, emitting one literal word):
  - `S_ADD_U32 = 0x00`, `S_SUB_U32 = 0x01`, `S_LSHL_B32 = 0x08`, `S_LSHR_B32 = 0x0A`, `S_AND_B32 = 0x16`, `S_OR_B32 = 0x18`, `S_XOR_B32 = 0x1A`, `S_AND_NOT1_B32 = 0x22`, `S_MUL_I32 = 0x2C`.
- **`SOPC`** (`0xBF00_0000 | ((op as u32) << 16) | ((ssrc1 as u32) << 8) | (ssrc0 as u32)` + optional single literal with same dual-literal guard):
  - `S_CMP_EQ_I32 = 0x00`, `S_CMP_LG_I32 = 0x01`, `S_CMP_GT_I32 = 0x02`, `S_CMP_GE_I32 = 0x03`, `S_CMP_LT_I32 = 0x04`, `S_CMP_LE_I32 = 0x05`, `S_CMP_EQ_U32 = 0x06`, `S_CMP_LG_U32 = 0x07`, `S_CMP_GT_U32 = 0x08`, `S_CMP_GE_U32 = 0x09`, `S_CMP_LT_U32 = 0x0A`, `S_CMP_LE_U32 = 0x0B`.
- **`SMEM` `s_load_b32/b64/b128/b256`** (64-bit):
  - `assert!(sbase_sgpr % 2 == 0 && sbase_sgpr <= 104 && (-0x10_0000..=0x0F_FFFF).contains(&byte_offset))` (**21-bit signed offset**, mask `& 0x001F_FFFF`).
  - Alignment & bounds on `sdst`: `B32` (width=1, align=1), `B64` (width=2, align=2), `B128` (width=4, align=4), `B256` (width=8, align=4); assert `sdst % align == 0 && (sdst as u16) + width <= 106`.
  - `dw0 = (0x3D << 26) | ((op as u32) << 18) | ((sdst as u32) << 6) | ((sbase_sgpr >> 1) as u32)` (`B32=0, B64=1, B128=2, B256=3`).
  - `dw1 = ((SREG_NULL as u32) << 25) | ((byte_offset as u32) & 0x001F_FFFF)` (note: for `byte_offset == 0`, `llvm-mc --disassemble` prints `null` rather than `0x0`).

`#[cfg(test)]` helper `disassemble_gfx1100(words: &[u32]) -> Option<String>` in `mod.rs`:
- Invokes `llvm-mc --disassemble -triple=amdgcn-amd-amdpal -mcpu=gfx1100`; returns `None` only on `ErrorKind::NotFound`; panics if `llvm-mc` exits non-zero or reports invalid encoding warnings on stderr.

**Steps:**
1. Add `pub(crate) mod amdgpu_isa;` to `src/render/mod.rs`.
2. Create `src/render/amdgpu_isa/operand.rs` with operand types and literal/inline conversion helpers.
3. Create `src/render/amdgpu_isa/encode_scalar.rs` with `CodeBuf` and all scalar/SOPP/SOPK/SMEM encoders.
4. Create `src/render/amdgpu_isa/mod.rs` exporting `operand`, `encode_scalar`, and `disassemble_gfx1100`.

**Tests:**
- `encode_scalar_matches_llvm_mc_gfx1100` (encodes every SOPP including `DEPCTR_VA_VDST_0`/`DEPCTR_VM_VSRC_0`, SOPK `s_waitcnt_vscnt`, SOP1 including `s_wqm_b32`, SOP2, SOPC, and SMEM `s_load_b32/b64/b128/b256` with positive/negative 21-bit offsets, inline ints `0/64/-1/-16`, inline floats, 32-bit literals, `M0`, `VCC_LO`, `EXEC_LO`; disassembles via `llvm-mc` and asserts exact mnemonics/operands).
- `waitcnt_packing_matches_gfx1100` (tests `vmcnt`/`expcnt`/`lgkmcnt` boundary values `0`, `1`, `7`, `63`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu_isa` passes with 0 warnings.

**Commit:** `Add GFX1100 operands and scalar/SMEM binary encoder`

---

## Phase 2.2 — GFX1100 Vector ALU, VOP3/VOPC_E64, MUBUF, MIMG, VINTERP, and EXP Binary Encoder

**Goal:** Implement exact GFX1100 binary encoders for all vector ALU, 3-operand VOP3 (with `abs`/`neg`/`clamp` and `v_cmp_*_e64`), attribute-ring `buffer_store_b32/b128` (with `glc`/`slc`/`dlc`), `image_sample_lz`, `lds_param_load` + `v_interp_p10/p2`, and `exp prim`/`pos0`/`mrt0` instructions.

**Edit:**
- `src/render/amdgpu_isa/encode_vector.rs` (create)
- `src/render/amdgpu_isa/encode_mem.rs` (create)
- `src/render/amdgpu_isa/mod.rs` (export `encode_vector`, `encode_mem`)

**Contracts:**

All opcodes verified directly against LLVM 22.1.8 `llvm-mc -mcpu=gfx1100 --show-encoding`:

In `src/render/amdgpu_isa/encode_vector.rs`:
- **`VOP1`** (`0x7E00_0000 | ((vdst as u32) << 17) | ((op as u32) << 9) | src0_9bit` + optional literal):
  - `V_MOV_B32 = 0x01`, `V_CVT_F32_I32 = 0x05`, `V_CVT_F32_U32 = 0x06`, `V_CVT_U32_F32 = 0x07`, `V_CVT_I32_F32 = 0x08`, `V_FRACT_F32 = 0x20`, `V_TRUNC_F32 = 0x21`, `V_CEIL_F32 = 0x22`, `V_FLOOR_F32 = 0x24`, `V_EXP_F32 = 0x25`, `V_LOG_F32 = 0x27`, `V_RCP_F32 = 0x2A`, `V_RSQ_F32 = 0x2E`, `V_SQRT_F32 = 0x33`, `V_SIN_F32 = 0x35`, `V_COS_F32 = 0x36`.
- **`VOP2`** (`((op as u32) << 25) | ((vdst as u32) << 17) | ((vsrc1 as u32) << 9) | src0_9bit` + optional literal):
  - `V_CNDMASK_B32 = 0x01`, `V_ADD_F32 = 0x03`, `V_SUB_F32 = 0x04`, `V_SUBREV_F32 = 0x05`, `V_MUL_F32 = 0x08`, `V_MIN_F32 = 0x0F`, `V_MAX_F32 = 0x10`, `V_LSHLREV_B32 = 0x18`, `V_LSHRREV_B32 = 0x19`, `V_AND_B32 = 0x1B`, `V_OR_B32 = 0x1C`, `V_XOR_B32 = 0x1D`, `V_ADD_NC_U32 = 0x25`, `V_SUB_NC_U32 = 0x26`, `V_CVT_PK_RTZ_F16_F32 = 0x2F`.
- **`VOPC` (`_e32`, writes `vcc_lo`)** (`0x7C00_0000 | ((op as u32) << 17) | ((vsrc1 as u32) << 9) | src0_9bit` + optional literal):
  - Float: `LT = 0x11`, `EQ = 0x12`, `LE = 0x13`, `GT = 0x14`, `GE = 0x16`, `NEQ = 0x1D`.
  - Signed int: `LT_I32 = 0x41`, `EQ_I32 = 0x42`, `LE_I32 = 0x43`, `GT_I32 = 0x44`, `NE_I32 = 0x45`, `GE_I32 = 0x46`.
  - Unsigned int: `LT_U32 = 0x49`, `EQ_U32 = 0x4A`, `LE_U32 = 0x4B`, `GT_U32 = 0x4C`, `NE_U32 = 0x4D`, `GE_U32 = 0x4E`.
- **`VOP3` `v_cmp_*_e64` (writes `sdst: u8`, allowing `0..=105` or `SREG_VCC_LO = 106`)**:
  - `dw0 = (0x35 << 26) | ((vopc_op as u32) << 16) | (sdst as u32)` (same `vopc_op` values `0x11..=0x4E`!).
  - `dw1 = (src1_9bit << 9) | src0_9bit` + optional single literal (dual-literal guard).
- **`VOP3` ALU**:
  - `SrcMod { pub abs: bool, pub neg: bool }`: `abs_bits = (m0.abs as u32) | ((m1.abs as u32) << 1) | ((m2.abs as u32) << 2)`, `neg_bits = (m0.neg as u32) | ((m1.neg as u32) << 1) | ((m2.neg as u32) << 2)`.
  - Pass `src2: Option<VSrc>` so 2-operand `VOP3` ops (`V_ADD_F32_E64`, `V_MUL_F32_E64`, `V_MUL_LO_U32`) assert `src2.is_none()` (encoded as raw `0` in `dw1[26:18]` and excluded from both the dual-literal guard and the GFX1100 `<= 2` distinct constant-bus check, avoiding false conflict with `Sgpr(0)`) while 3-operand `VOP3` ops (`V_CNDMASK_B32_E64`, `V_BFE_U32`, `V_FMA_F32`) assert `src2.is_some()`. Include `Sgpr(_)`, `VccLo`, `M0`, `ExecLo`, and `Literal(_)` in the `<= 2` distinct constant-bus slot check.
  - `dw0 = (0x35 << 26) | ((op as u32) << 16) | ((clamp as u32) << 15) | (abs_bits << 8) | (vdst as u32)`.
  - `dw1 = (neg_bits << 29) | (src2_9bit << 18) | (src1_9bit << 9) | src0_9bit` + optional single literal.
  - Opcodes: `V_CNDMASK_B32_E64 = 0x101`, `V_ADD_F32_E64 = 0x103`, `V_MUL_F32_E64 = 0x108`, `V_BFE_U32 = 0x210`, `V_FMA_F32 = 0x213`, `V_MUL_LO_U32 = 0x32C`.

In `src/render/amdgpu_isa/encode_mem.rs`:
- **`LDS_PARAM_LOAD`** (32-bit): `0xCE00_0000 | ((wait_vdst as u32 & 0xF) << 16) | ((attr as u32 & 0x3F) << 10) | ((chan as u32 & 0x3) << 8) | (vdst as u32)`.
- **`VINTERP`** (64-bit, `op = 0` for `v_interp_p10_f32`, `op = 1` for `v_interp_p2_f32`):
  - `dw0 = 0xCD00_0000 | ((op as u32) << 16) | ((wait_exp as u32 & 0x7) << 8) | (vdst as u32)`.
  - `dw1 = (((256 + src2 as u32) & 0x1FF) << 18) | (((256 + src1 as u32) & 0x1FF) << 9) | ((256 + src0 as u32) & 0x1FF)`.
- **`MUBUF` `buffer_store_b32` (`0x1A`) / `buffer_store_b128` (`0x1D`)** (64-bit):
  - `MubufFlags { pub glc: bool, pub dlc: bool, pub slc: bool, pub offen: bool }` (`glc = bit 14`, `dlc = bit 13`, `slc = bit 12` in `dw0`; `offen = bit 22` in `dw1`).
  - `soffset: SSrc` (must be SGPR or inline constant; `assert!(!matches!(soffset, SSrc::Literal(_)))`; encoded in `dw1[31:24]`).
  - `assert!(srsrc_sgpr % 4 == 0 && srsrc_sgpr <= 100 && offset <= 0xFFF)`; for `buffer_store_b128` also `assert!(vdata <= 252)`.
  - `dw0 = (0x38 << 26) | ((op as u32) << 18) | ((flags.glc as u32) << 14) | ((flags.dlc as u32) << 13) | ((flags.slc as u32) << 12) | (offset as u32 & 0xFFF)`.
  - `dw1 = ((soffset.encode_u8() as u32) << 24) | ((flags.offen as u32) << 22) | (((srsrc_sgpr >> 2) as u32 & 0x1F) << 16) | ((vdata as u32) << 8) | (vaddr as u32)`.
- **`MIMG` `image_sample_lz`** (64-bit, 2D texture):
  - `assert!(srsrc_sgpr % 4 == 0 && srsrc_sgpr <= 96 && ssamp_sgpr % 4 == 0 && ssamp_sgpr <= 100 && vaddr <= 254 && dmask != 0 && dmask <= 0xF && (vdata as u16) + (dmask.count_ones() as u16) <= 256)`.
  - `dw0 = (0x3C << 26) | (0x1F << 18) | ((dmask as u32 & 0xF) << 8) | (1 << 2)` (`dim = 1` = `SQ_RSRC_IMG_2D`).
  - `dw1 = (((ssamp_sgpr >> 2) as u32 & 0x1F) << 26) | (((srsrc_sgpr >> 2) as u32 & 0x1F) << 16) | ((vdata as u32) << 8) | (vaddr as u32)`.
- **`EXP`** (64-bit):
  - Targets: `EXP_MRT0 = 0`, `EXP_POS0 = 12`, `EXP_PRIM = 20`.
  - `dw0 = (0x3E << 26) | ((done as u32) << 11) | ((target as u32 & 0x3F) << 4) | (en_mask as u32 & 0xF)`.
  - `dw1 = ((vsrc3 as u32) << 24) | ((vsrc2 as u32) << 16) | ((vsrc1 as u32) << 8) | (vsrc0 as u32)`.

**Steps:**
1. Create `src/render/amdgpu_isa/encode_vector.rs` implementing `VOP1`, `VOP2`, `VOPC`, `VOPC_E64`, and `VOP3`.
2. Create `src/render/amdgpu_isa/encode_mem.rs` implementing `LDS_PARAM_LOAD`, `VINTERP`, `MUBUF`, `MIMG`, and `EXP`.
3. Export both modules in `src/render/amdgpu_isa/mod.rs`.

**Tests:**
- `encode_vector_matches_llvm_mc_gfx1100` (encodes every VOP1, VOP2, VOPC, VOPC_E64 writing `s4`/`vcc_lo`, and VOP3 op including `abs`/`neg`/`clamp` modifiers and 32-bit literals; verifies via `llvm-mc --disassemble -mcpu=gfx1100`).
- `encode_mem_interp_exp_matches_llvm_mc_gfx1100` (encodes `lds_param_load`, `v_interp_p10_f32`/`p2_f32`, `buffer_store_b32`/`b128` with `glc|slc` and both SGPR and inline-0 `soffset`, `image_sample_lz` with `dmask` `0x1`/`0x3`/`0xf`, and `exp prim`/`pos0`/`mrt0`/packed-2ch-`mrt0`/empty-`mrt0`; verifies via `llvm-mc --disassemble -mcpu=gfx1100`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu_isa` passes with 0 warnings.

**Commit:** `Add GFX1100 vector, VOP3, memory, VINTERP, and EXP binary encoders`

---

## Phase 2.3 — Structured Wave32 `ShaderIr`, Safe Math Builders, and Linear-Scan Register Allocator

**Goal:** Build the typed Wave32 `ShaderIr` + ergonomic `IrBuilder` (with configurable hardware ABI pins, contiguous `SGroup`/`VGroup` tuples, structured `if/else`, mutable `VAssign`, `discard`, safe math builders) and the linear-scan SGPR/VGPR register allocator.

**Edit:**
- `src/render/amdgpu_isa/ir.rs` (create)
- `src/render/amdgpu_isa/regalloc.rs` (create)
- `src/render/amdgpu_isa/mod.rs` (export `ir`, `regalloc`)

**Contracts:**

In `src/render/amdgpu_isa/ir.rs`, exact type definitions:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SVal(pub u32);
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VVal(pub u32);
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SGroup(pub u32, pub u8); // (id, count in {2, 4, 8})
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VGroup(pub u32, pub u8); // (id, count in {1, 2, 3, 4})
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Pred(pub u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShaderStage {
    NggGs { user_sgpr_count: u8, pinned_vgpr_count: u8, num_params: u8 },
    Ps { user_sgpr_count: u8, num_params: u8, col_format_fp16_packed: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CmpOp { Lt, Eq, Le, Gt, Ge, Ne }

#[derive(Clone, Debug, PartialEq)]
pub enum IrOp {
    // Constants & Moves
    SConstU32 { dst: SVal, val: u32 },
    VConstF32 { dst: VVal, val: f32 },
    VConstU32 { dst: VVal, val: u32 },
    VFromS { dst: VVal, src: SVal },
    VAssign { dst: VVal, src: VVal },
    PackVGroup { dst: VGroup, elems: [Option<VVal>; 4] },
    UnpackVGroup { dst: VVal, src: VGroup, lane: u8 },
    UnpackSGroup { dst: SVal, src: SGroup, lane: u8 },
    // Scalar Loads (base: SGroup with count == 2)
    SLoad32 { dst: SVal, base: SGroup, offset: i32 },
    SLoadGroup { dst: SGroup, base: SGroup, offset: i32 },
    // Scalar ALU
    SAddU32 { dst: SVal, a: SVal, b: SVal },
    SSubU32 { dst: SVal, a: SVal, b: SVal },
    SAndB32 { dst: SVal, a: SVal, b: SVal },
    SOrB32 { dst: SVal, a: SVal, b: SVal },
    SXorB32 { dst: SVal, a: SVal, b: SVal },
    SLshl { dst: SVal, val: SVal, shift: SVal },
    SLshr { dst: SVal, val: SVal, shift: SVal },
    SMulI32 { dst: SVal, a: SVal, b: SVal },
    // Vector Float ALU
    VAddF32 { dst: VVal, a: VVal, b: VVal },
    VSubF32 { dst: VVal, a: VVal, b: VVal },
    VMulF32 { dst: VVal, a: VVal, b: VVal },
    VFmaF32 { dst: VVal, a: VVal, b: VVal, c: VVal },
    VMinF32 { dst: VVal, a: VVal, b: VVal },
    VMaxF32 { dst: VVal, a: VVal, b: VVal },
    VAbsF32 { dst: VVal, src: VVal },
    VNegF32 { dst: VVal, src: VVal },
    VClamp01F32 { dst: VVal, src: VVal },
    VRcpF32 { dst: VVal, src: VVal },
    VRsqF32 { dst: VVal, src: VVal },
    VSqrtF32 { dst: VVal, src: VVal },
    VLog2F32 { dst: VVal, src: VVal },
    VExp2F32 { dst: VVal, src: VVal },
    VSinTurnsF32 { dst: VVal, src: VVal },
    VCosTurnsF32 { dst: VVal, src: VVal },
    VFloorF32 { dst: VVal, src: VVal },
    VCeilF32 { dst: VVal, src: VVal },
    VTruncF32 { dst: VVal, src: VVal },
    VFractF32 { dst: VVal, src: VVal },
    // Vector Int/Bit/Conv ALU
    VAddU32 { dst: VVal, a: VVal, b: VVal },
    VSubU32 { dst: VVal, a: VVal, b: VVal },
    VMulLoU32 { dst: VVal, a: VVal, b: VVal },
    VAndB32 { dst: VVal, a: VVal, b: VVal },
    VOrB32 { dst: VVal, a: VVal, b: VVal },
    VXorB32 { dst: VVal, a: VVal, b: VVal },
    VLshlU32 { dst: VVal, val: VVal, shift: VVal },
    VLshrU32 { dst: VVal, val: VVal, shift: VVal },
    VBfeU32 { dst: VVal, src: VVal, offset: VVal, width: VVal },
    VCvtF32U32 { dst: VVal, src: VVal },
    VCvtF32I32 { dst: VVal, src: VVal },
    VCvtU32F32 { dst: VVal, src: VVal },
    VCvtI32F32 { dst: VVal, src: VVal },
    VCvtPkRtzF16F32 { dst: VVal, lo: VVal, hi: VVal },
    // Comparisons, Predicates & Select
    VCmpF32 { dst: Pred, op: CmpOp, a: VVal, b: VVal },
    VCmpI32 { dst: Pred, op: CmpOp, a: VVal, b: VVal },
    VCmpU32 { dst: Pred, op: CmpOp, a: VVal, b: VVal },
    PredNot { dst: Pred, src: Pred },
    PredAnd { dst: Pred, a: Pred, b: Pred },
    PredOr { dst: Pred, a: Pred, b: Pred },
    VSelect { dst: VVal, cond: Pred, if_true: VVal, if_false: VVal },
    // Control Flow
    If { cond: Pred },
    Else,
    EndIf,
    DiscardIf { cond: Pred },
    // Texture Sampling (contiguous VGroups!)
    ImageSampleLz { dst: VGroup, coords: VGroup, img_desc: SGroup, samp_desc: SGroup, dmask: u8 },
    // NGG ES-GS Stage Ops
    NggAllocReq { num_verts: u32, num_prims: u32 },
    AttrRingStore32 { vsrc: VVal, voffset: VVal, attr_ring_desc: SGroup, soffset: SVal, imm_offset: u16 },
    AttrRingStore128 { vsrc: VGroup, voffset: VVal, attr_ring_desc: SGroup, soffset: SVal, imm_offset: u16 },
    ExportPrim { prim_word: VVal, done: bool },
    ExportPos0 { xyzw: [VVal; 4], done: bool },
    // PS Stage Ops
    InterpParam { attr: u8, chan: u8, dst: VVal },
    ExportMrt0 { rgba: [VVal; 4] },
}

#[derive(Clone, Debug)]
pub struct ShaderIr {
    pub stage: ShaderStage,
    pub ops: Vec<IrOp>,
    pub num_svals: u32,
    pub num_vvals: u32,
    pub num_preds: u32,
    pub s_group_counts: Vec<u8>,
    pub v_group_counts: Vec<u8>,
    /// Pre-pinned hardware ABI registers (no defining IrOp needed).
    pub pinned_svals: Vec<(SVal, u8)>,
    pub pinned_sgroups: Vec<(SGroup, u8)>,
    pub pinned_vvals: Vec<(VVal, u8)>,
}
```
Pinned ABI input constructors & tuple accessors on `IrBuilder`:
- `pinned_sgpr(&mut self, hw_reg: u8) -> SVal` (records `(sval, hw_reg)` in `pinned_svals`).
- `pinned_sgroup(&mut self, hw_base: u8, count: u8) -> SGroup` (records `(sgroup, hw_base)` in `pinned_sgroups`).
- `pinned_vgpr(&mut self, hw_reg: u8) -> VVal` (records `(vval, hw_reg)` in `pinned_vvals`).
- `sgroup_lane(&mut self, group: SGroup, lane: u8) -> SVal` (emits `IrOp::UnpackSGroup` — always a scalar move `s_mov_b32`, never an alias!).
- `vgroup_from(&mut self, elems: &[VVal]) -> VGroup` (emits `IrOp::PackVGroup`) / `vgroup_lane(&mut self, group: VGroup, lane: u8) -> VVal` (emits `IrOp::UnpackVGroup` — always a vector move `v_mov_b32`, never an alias!).
- `new_mut_vval(&mut self, init: VVal) -> VVal` (allocates fresh `VVal` and emits `VAssign`) + `vassign(&mut self, dst: VVal, src: VVal)` (`IrOp::VAssign`).
- Composite math helpers on `IrBuilder`:
  - `pow_safe(x, y)`: `select(x <= 0.0, 0.0, exp2(y * log2(max(x, 1e-30))))`
  - `div_f32(a, b)`: `let r0 = rcp(b); let r1 = r0 * fma(-b, r0, 2.0); a * r1`
  - `log_e(x)`: `log2(x) * LN_2`
  - `sin_rad(x)` / `cos_rad(x)`: `sin_turns(fract(x * INV_TWO_PI))` / `cos_turns(fract(x * INV_TWO_PI))`
  - `clamp_f32`, `mix_f32`, `sign_f32` (3-way GLSL sign: `x > 0.0 => 1.0`, `x < 0.0 => -1.0`, else `0.0`), `dot2`, `dot3`, `dot4`, `length2`.

In `src/render/amdgpu_isa/regalloc.rs`:
```rust
#[derive(Debug, Eq, PartialEq)]
pub enum CompileError {
    OutOfSgprs { needed: usize },
    OutOfVgprs { needed: usize },
    UnbalancedControlFlow,
    InvalidStageOp(&'static str),
    InvalidOperand(&'static str),
}

pub struct RegAllocation {
    pub s_regs: Vec<u8>,          // indexed by SVal id
    pub v_regs: Vec<u8>,          // indexed by VVal id
    pub pred_regs: Vec<u8>,       // SGPR per Pred id
    pub s_groups: Vec<(u8, u8)>,  // (base_sgpr, count) aligned to 2/4
    pub v_groups: Vec<(u8, u8)>,  // (base_vgpr, count) contiguous
    pub exec_save_sgprs: Vec<u8>, // one SGPR per control-flow nesting depth
    pub scratch_sgprs: [u8; 2],   // [0]=general/discard scratch, [1]=WQM exec save
    pub scratch_vgprs: [u8; 2],   // [0]=lds_param_load temp / FP16 rg, [1]=FP16 ba
    pub num_sgprs: u16,           // max allocated SGPR + 1 (<= 106)
    pub num_vgprs: u16,           // max allocated VGPR + 1 (<= 256)
}

pub fn allocate_registers(prog: &ShaderIr) -> Result<RegAllocation, CompileError>;
```
Rules:
- **Stage ABI pinned ranges (half-open `[0, end)`):**
  - `NggGs`: pinned SGPRs `0..(8 + user_sgpr_count as usize)`, pinned VGPRs `0..(pinned_vgpr_count as usize)` (requires `pinned_vgpr_count >= 1`).
  - `Ps`: pinned SGPRs `0..(user_sgpr_count as usize + usize::from(num_params > 0))`, pinned VGPRs `0..2` (`v0` = `i`, `v1` = `j`).
- **Stage & operand validation (returning `CompileError::InvalidStageOp` / `CompileError::InvalidOperand` / `OutOfSgprs` / `OutOfVgprs`, never panicking in encoders):**
  - `user_sgpr_count <= 32`; `num_params <= 32`.
  - `NggGs`: forbids `DiscardIf`, `InterpParam`, `ExportMrt0`; `NggAllocReq` requires `num_verts <= 0x7FF && num_prims <= 0x7FF`.
  - `Ps`: forbids `NggAllocReq`, `AttrRingStore32`, `AttrRingStore128`, `ExportPrim`, `ExportPos0`; **requires `prog.ops.last()` to be `ExportMrt0` and forbids any earlier `ExportMrt0`** (exact cardinality 1, final op, at `if_depth == 0`).
  - Balanced `If`/`Else`/`EndIf` (no duplicate `Else`, no unmatched `EndIf`, stack empty at end).
  - ID bounds, group-count consistency, and def-before-use: every referenced `SVal`/`VVal`/`Pred`/`SGroup`/`VGroup` ID is `< num_*` / `< *_group_counts.len()`; every `SGroup`/`VGroup` `count` matches its table entry and is valid (`{2, 4, 8}` for `SGroup`, `1..=4` for `VGroup`); no `IrOp` defines a pinned input; every used value is defined (either pinned or written by an `IrOp`).
  - Pinned-input validation: reject duplicate IDs in `pinned_svals`/`pinned_sgroups`/`pinned_vvals`; validate ID bounds (`< num_*` / `< *_group_counts.len()`); every `pinned_svals` `(s, r)` has `(r as usize) < pinned_sgpr_end`; every `pinned_vvals` `(v, r)` has `(r as usize) < pinned_vgpr_end`; every `pinned_sgroups` `(g, base)` has `g.1 == s_group_counts[g.0 as usize]`, `matches!(g.1, 2 | 4 | 8)`, `(base as usize) + (g.1 as usize) <= pinned_sgpr_end`, and hardware alignment (`base % 2 == 0` for `2`, `base % 4 == 0` for `4 | 8`).
  - Final `num_sgprs` / `num_vgprs` accounts for multi-register `SGroup`/`VGroup` spans (`base as u16 + count as u16`) as well as reserved ABI/exec-save/scratch registers.
  - `InterpParam`: requires `attr < num_params && chan < 4` (automatically rejects `InterpParam` when `num_params == 0`).
  - `SLoad32`/`SLoadGroup`: requires `base.1 == 2`, `(-0x10_0000..=0x0F_FFFF).contains(&offset)`, and for `SLoadGroup` `matches!(dst.1, 2 | 4 | 8)`.
  - `AttrRingStore32`/`128`: requires `attr_ring_desc.1 == 4`, `imm_offset <= 0xFFF`, and for `128` `vsrc.1 == 4`.
  - `ImageSampleLz`: requires `coords.1 == 2`, `img_desc.1 == 8`, `samp_desc.1 == 4`, `(1..=0xF).contains(&dmask)`, `dst.1 == dmask.count_ones() as u8`.
  - `PackVGroup`: requires `(1..=4).contains(&dst.1)` and **prefix contiguity** — `elems[..dst.1 as usize]` are all `Some(_)` and `elems[dst.1 as usize..]` are all `None`. `UnpackVGroup`/`UnpackSGroup` require `lane < src.1`.
  - Reserved-register overflow check in `usize`: verify `pinned_sgpr_end + max_if_depth + 2 <= 106` (else `OutOfSgprs`) and `pinned_vgpr_end + 2 <= 256` (else `OutOfVgprs`).
- Computes `[first_def, last_use]` intervals where `last_use = last_use.max(last_def)` (covering mutable `VAssign` targets) and extends any interval that crosses or is written inside an `If`/`Else`/`EndIf` to span the entire `[if_start, endif_end]` block.
- **Strict `<` expiration rule in linear scan:** Expire active interval `I` before allocating `current` **only if `I.last_use < current.first_def`** (strictly less than, NOT `<=`), guaranteeing that no destination register (in particular `PackVGroup`'s multi-lane `dst`) ever overlaps a dying source register of the same instruction.
- Reserves stage ABI pins (`0..pinned_sgpr_end`, `0..pinned_vgpr_end`) + `exec_save_sgprs` + `scratch_sgprs[2]` + `scratch_vgprs[2]` before linear scan.
- Aligns 2-SGPR groups to multiples of 2 and 4/8-SGPR groups to multiples of 4.

**Steps:**
1. Create `src/render/amdgpu_isa/ir.rs` implementing `ShaderIr`, `IrOp`, `IrBuilder`, pinned ABI inputs, `VGroup`/`SGroup` helpers, and composite math builders.
2. Create `src/render/amdgpu_isa/regalloc.rs` implementing validation, liveness, and linear-scan SGPR/VGPR/Pred/Group allocation.
3. Export `ir` and `regalloc` in `src/render/amdgpu_isa/mod.rs`.

**Tests:**
- `regalloc_respects_abi_pins_group_alignment_and_pred_sgprs` (verifies `NggGs` pins SGPRs `0..10` and VGPR `0..1`, `Ps` pins SGPRs `0..3` when `user_sgpr_count == 2 && num_params > 0` and VGPRs `0..2`, 4/8-SGPR groups are 4-aligned, contiguous `VGroup`s don't overlap live scalars/vectors, and `PackVGroup` `dst` never overlaps dying `elems` of the same op).
- `regalloc_extends_liveness_across_nested_if_else_and_vassign` (mutable `VAssign` inside nested `if/else` keeps register live through `EndIf` without clobbering).
- `regalloc_rejects_unbalanced_cf_wrong_stage_invalid_operands_and_overflow` (verifies `UnbalancedControlFlow`, `InvalidStageOp` for cross-stage ops / missing or duplicate `ExportMrt0`, `InvalidOperand` for `InterpParam` when `num_params == 0` / bad `SLoad` offset / bad `ImageSampleLz` `dmask` / non-prefix-contiguous `PackVGroup` `[Some, None, Some, None]` / misaligned `pinned_sgroup`, and `OutOfVgprs`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu_isa` passes with 0 warnings.

**Commit:** `Add Wave32 ShaderIr, safe math builders, and GFX1100 register allocator`

---

## Phase 2.4 — GFX1100 Lowering, Automatic Waitcnt/Hazard/WQM Pass, and `CompiledShader` Metadata

**Goal:** Lower `ShaderIr` + `RegAllocation` into GFX1100 binary machine code with exact `SPI_SHADER_PGM_RSRC1/2` metadata, `VALUTransUseHazard` + `VM_VSRC` hazard mitigation, WQM-wrapped `lds_param_load`, safe `discard` epilogue, and two-pass branch patching, validated end-to-end against `llvm-mc`.

**Edit:**
- `src/render/amdgpu_isa/lower.rs` (create)
- `src/render/amdgpu_isa/mod.rs` (export `lower` and `pub use lower::{compile_shader, CompiledShader};`)

**Contracts:**

In `src/render/amdgpu_isa/lower.rs`:
```rust
#[derive(Clone, Debug)]
pub struct CompiledShader {
    pub stage: ShaderStage,
    pub code: Vec<u32>,
    pub num_sgprs: u16,
    pub num_vgprs: u16,
    /// Exact GFX1100 SPI_SHADER_PGM_RSRC1_{GS,PS} (verified against gc_11_0_0_sh_mask.h & llc).
    pub pgm_rsrc1: u32,
    /// Exact GFX1100 SPI_SHADER_PGM_RSRC2_{GS,PS} (verified against gc_11_0_0_sh_mask.h).
    pub pgm_rsrc2: u32,
    pub uses_discard: bool,
    pub num_params: u8,
}

pub fn compile_shader(prog: &ShaderIr) -> Result<CompiledShader, CompileError>;
```

Exact verified GFX1100 hardware rules:
1. **`SPI_SHADER_PGM_RSRC1` & `SPI_SHADER_PGM_RSRC2` (verified against `gc_11_0_0_sh_mask.h` & `llc -mcpu=gfx1100`):**
   - `vgpr_blocks = ((num_vgprs.max(1) as u32 + 7) / 8 - 1) & 0x3F` (bits `[5:0]`; Wave32 granule = 8 VGPRs).
   - `FLOAT_MODE = 0xF0 << 12` (bits `[19:12]`, preserves f32 and f16 denorms).
   - `DX10_CLAMP = 1 << 21`.
   - `MEM_ORDERED = 1 << 25`.
   - `WGP_MODE = 1 << 27` (for `NggGs` only; `0` for `Ps`!).
   - `pgm_rsrc1 = vgpr_blocks | (0xF0 << 12) | (1 << 21) | (1 << 25) | if is_gs { 1 << 27 } else { 0 }`. (Note: `GS_VGPR_COMP_CNT` at `rsrc1[30:29]` and `ES_VGPR_COMP_CNT` at `rsrc2[17:16]` are intentionally left `0` by M2 for M3a to OR in if non-default.)
   - `pgm_rsrc2 = (((user_sgpr_count as u32) & 0x1F) << 1) | ((((user_sgpr_count as u32) >> 5) & 1) << 27)` (`USER_SGPR` at bit 1, `USER_SGPR_MSB` at bit 27, `SCRATCH_EN = 0` at bit 0).
2. **Exact ALU, constant, move, and predicate lowering rules:**
   - `SConstU32(dst, val)` -> `s_mov_b32 dst, SSrc::from_i32(val as i32)`.
   - `VConstF32(dst, val)` -> `v_mov_b32 dst, VSrc::Scalar(SSrc::from_f32(val))`; `VConstU32(dst, val)` -> `v_mov_b32 dst, VSrc::Scalar(SSrc::from_i32(val as i32))`.
   - `VFromS(dst, src)` -> `v_mov_b32 dst, VSrc::Scalar(SSrc::Sgpr(src))`; `VAssign(dst, src)` -> `v_mov_b32 dst, VSrc::Vgpr(src)`.
   - `PackVGroup(dst, elems)` -> for each `lane` with `Some(e)`, `v_mov_b32 (dst_base + lane), VSrc::Vgpr(e)` (safe because strict `<` regalloc ensures `dst` never overlaps `elems`).
   - `UnpackVGroup(dst, src, lane)` -> `v_mov_b32 dst, VSrc::Vgpr(src_base + lane)`; `UnpackSGroup(dst, src, lane)` -> `s_mov_b32 dst, SSrc::Sgpr(src_base + lane)`.
   - `SLshl(dst, val, shift)` -> `s_lshl_b32 dst, val, shift`; `SLshr(dst, val, shift)` -> `s_lshr_b32 dst, val, shift` (non-reversed: `ssrc0 = val`, `ssrc1 = shift`, unlike `VLshlU32`/`VLshrU32`!).
   - `VAbsF32(dst, src)` -> `v_and_b32_e32 dst, 0x7FFF_FFFF, src`.
   - `VNegF32(dst, src)` -> `v_xor_b32_e32 dst, 0x8000_0000, src`.
   - `VClamp01F32(dst, src)` -> `v_add_f32_e64 dst, src, 0 clamp`.
   - `VSelect { dst, cond, if_true, if_false }` -> `v_cndmask_b32_e64 dst, if_false, if_true, s_cond` (`src0 = if_false`, `src1 = if_true`).
   - `VLshlU32 { dst, val, shift }` -> `v_lshlrev_b32 dst, shift, val`; `VLshrU32 { dst, val, shift }` -> `v_lshrrev_b32 dst, shift, val`.
   - `VBfeU32 { dst, src, offset, width }` -> `v_bfe_u32 dst, src, offset, width` (`VOP3`).
   - `VCvtPkRtzF16F32 { dst, lo, hi }` -> `v_cvt_pk_rtz_f16_f32 dst, lo, hi` (`VOP2`).
   - `VCmp*` -> `encode_vopc_e64(s_pred, op, a, b)` writing directly into `alloc.pred_regs[pred_id]`.
   - `PredNot(dst, src)` -> `s_not_b32 s_dst, s_src`; `PredAnd(dst, a, b)` -> `s_and_b32 s_dst, s_a, s_b`; `PredOr(dst, a, b)` -> `s_or_b32 s_dst, s_a, s_b`.
3. **Mandatory GFX1100 Waitcnt, Hazard, and WQM Rules:**
   - **SMEM (`SLoad*`):** Emit `s_waitcnt lgkmcnt(0)` immediately after every `SLoad32`/`SLoadGroup` (conservative, guarantees pointer-chasing loads like loading a descriptor pointer then loading through it never read stale SGPRs).
   - **MIMG (`ImageSampleLz`):** Emit `s_waitcnt vmcnt(0)` immediately after every `image_sample_lz` (retires both sampled `dst` VGPRs and `coords` source VGPR reads).
   - **`VALUTransUseHazard`:** Emit `s_waitcnt_depctr(DEPCTR_VA_VDST_0)` (`0xBF88_0F9F`) immediately after every transcendental op (`v_rcp_f32`, `v_rsq_f32`, `v_sqrt_f32`, `v_exp_f32`, `v_log_f32`, `v_sin_f32`, `v_cos_f32`).
   - **NGG ES-GS:**
     - `NggAllocReq { num_verts, num_prims }`: emit `s_mov_b32 m0, (num_verts & 0x7FF) | ((num_prims & 0x7FF) << 12)` followed by `s_sendmsg(MSG_GS_ALLOC_REQ)`.
     - `AttrRingStore32` / `AttrRingStore128`: emit `buffer_store_b32`/`b128` with `glc = true, slc = true, dlc = false, offen = true`, followed immediately by `s_waitcnt_depctr(DEPCTR_VM_VSRC_0)` (`0xBF88_FF83`, mitigating `VM_VSRC` hazards if subsequent VALU ops overwrite `vsrc`/`voffset` before `vscnt` completes), and set `has_pending_vscnt = true`.
     - `ExportPrim { prim_word, done }`: emit `exp prim prim_word, off, off, off` (`en_mask = 0x1`, `vsrc1..3 = 0`, `done`).
     - `ExportPos0 { xyzw, done }`: emit `exp pos0 x, y, z, w` (`en_mask = 0xF`, `done`).
     - Immediately before **every** `ExportPos0`, `ExportPrim`, and final `NggGs` `s_endpgm`: if `has_pending_vscnt`, emit `s_waitcnt_vscnt null, 0`, and clear `has_pending_vscnt = false` **only when `if_depth == 0`** (so a wait inside a conditional branch never suppresses a required wait in a subsequent branch!).
     - At the end of `NggGs` `prog.ops`, emit `s_endpgm`.
   - **PS Prologue & `InterpParam`:**
     - If `num_params > 0`, PS prologue emits `s_mov_b32 m0, s{user_sgpr_count}` (loading hardware `prim_mask`).
     - Each `InterpParam(attr, chan, dst)` wraps `lds_param_load` in WQM using `scratch_sgprs[1]` and `scratch_vgprs[0]`:
       1. `s_mov_b32 s_wqm, exec_lo`
       2. `s_wqm_b32 exec_lo, exec_lo`
       3. `lds_param_load vtmp, attr{attr}.{chan} wait_vdst:0`
       4. `s_mov_b32 exec_lo, s_wqm`
       5. `v_interp_p10_f32 dst, vtmp, v0, vtmp wait_exp:0`
       6. `v_interp_p2_f32 dst, vtmp, v1, dst wait_exp:7`
   - **PS `ExportMrt0` & Epilogue:**
     - Guaranteed by regalloc to be the unique final op of `Ps` at `if_depth == 0`.
     - If `uses_discard == true`: emit `s_cbranch_execz -> early_discard_epilogue` right before `ExportMrt0`.
     - If `col_format_fp16_packed == false`: emit `exp mrt0 r, g, b, a done` (`en_mask = 0xF`).
     - If `col_format_fp16_packed == true`: emit `v_cvt_pk_rtz_f16_f32 v_rg, r, g`, `v_cvt_pk_rtz_f16_f32 v_ba, b, a`, `exp mrt0 v_rg, v_ba, off, off done` (`en_mask = 0x3`).
     - Emit `s_endpgm`.
     - If `uses_discard == true`: place `early_discard_epilogue:` emitting `exp mrt0 off, off, off, off done; s_endpgm`.
4. **Structured `If`/`Else`/`EndIf` + `DiscardIf` Lowering:**
   - `If { cond }`: `s_and_saveexec_b32 save_k, s_cond`; `s_cbranch_execz -> else_or_endif_label`.
   - `Else`: place `else_label` **before** `s_xor_b32 exec_lo, exec_lo, save_k`; then emit `s_cbranch_execz -> endif_label`.
   - `EndIf`: place `endif_label` **before** `s_or_b32 exec_lo, exec_lo, save_k`.
   - `DiscardIf(cond)`:
     - `s_and_b32 s_scratch, s_cond, exec_lo` (mask kill bits to currently active lanes).
     - `s_and_not1_b32 exec_lo, exec_lo, s_scratch`.
     - For every active enclosing `save_k` on the `If` stack: `s_and_not1_b32 save_k, save_k, s_scratch`.
     - If `if_depth == 0`: `s_cbranch_execz -> early_discard_epilogue`.
   - PS epilogue when `uses_discard == true`: right before `ExportMrt0`, emit `s_cbranch_execz -> early_discard_epilogue`; after `ExportMrt0` emit `s_endpgm`; then place `early_discard_epilogue:` emitting `exp mrt0 off, off, off, off done; s_endpgm`.
5. **Branch Patching:** Two-pass relative PC-offset patching: compute `rel = target_word as isize - (branch_word as isize + 1)`; if outside `i16::MIN as isize..=i16::MAX as isize`, return `Err(CompileError::InvalidOperand("branch offset out of i16 range"))`.

**Steps:**
1. Create `src/render/amdgpu_isa/lower.rs` implementing `CompiledShader`, `compile_shader`, waitcnt/hazard/WQM insertion, `If`/`Else`/`EndIf` + `DiscardIf` lowering, and two-pass branch patching.
2. Export `lower` and `pub use lower::{compile_shader, CompiledShader};` in `src/render/amdgpu_isa/mod.rs`.

**Tests:**
- `compile_sample_ngg_quad_gs_passes_llvm_mc` (4-vertex NGG quad GS with `s_load`, `NggAllocReq`, `AttrRingStore32` + `AttrRingStore128`, `s_waitcnt_depctr` `DEPCTR_VM_VSRC_0`, `s_waitcnt_vscnt`, `ExportPrim`, `ExportPos0`; verifies exact `pgm_rsrc1` bit 27 `WGP_MODE` + bit 25 `MEM_ORDERED` and `pgm_rsrc2` `USER_SGPR << 1`; disassembles cleanly with `llvm-mc -mcpu=gfx1100`).
- `compile_sample_textured_ps_with_discard_and_if_else_passes_llvm_mc` (PS with `s_load`, `InterpParam`, nested `if/else`, `DiscardIf` inside `if`, `pow_safe`, `sin_rad`, `div_f32`, `image_sample_lz`, and both f32 and `col_format_fp16_packed=true` `ExportMrt0`; disassembles cleanly with `llvm-mc -mcpu=gfx1100`; verifies `s_wqm_b32`, `s_waitcnt_depctr`, `exp mrt0 off, off, off, off done` epilogue, and valid branch targets).
- `discard_inside_if_else_clears_enclosing_exec_save` (asserts emitted code clears enclosing `save_k` on `DiscardIf`, places `else_label` before `s_xor_b32`, and places `endif_label` before `s_or_b32`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu_isa` passes with 0 warnings.

**Commit:** `Add GFX1100 shader lowering, waitcnt/hazard pass, and CompiledShader metadata`
