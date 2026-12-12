# Milestone 4 Plan: Compositor Visual Effects, `capture_transparent`, and Opt-In Compositor Wiring

## Summary

Implement all compositor visual effects directly in pure-Rust GFX1100 Wave32 shaders compiled by `amdgpu_isa` (`TextureMask` modes 0–4 superellipse rounded-rect masks, angled-gradient `WindowBorder`, superellipse `WindowShadow`, `DimOverlay`, and 5-tap separable Gaussian multi-pass `WindowBlurBackdrop` / `SurfaceBlurBackdrop` using format-aware linear scratch ping-pong targets and PWS barriers), implement `capture_transparent`, wire opt-in `RendererSelection::AmdGpu` (`renderer = "amdgpu"`) in `src/config.rs` and `src/render/factory.rs` (leaving `auto` as OpenGL → Vulkan), and verify live on Navi 31 via pixel-by-pixel comparison against `VulkanRenderer` across all effects.

## Prerequisites

- Base commit: `amdgpu-renderer` branch with M1, M2, M3a, and M3b merged and passing (`54/54` `render::amdgpu` tests, `3/3` `gbm` tests, 0 warnings on `cargo check --bin tema`).
- Zero `amdgpu_isa` IR or encoder changes required: all needed ops (`pow_safe`, `div_f32`, `length2`, `dot2`, `mix_f32`, `vclamp01_f32`, `vabs_f32`, `vmin_f32`, `vmax_f32`, `vcmp_*`, `vselect`, `if_`/`else_`/`end_if`, `discard_if`, `image_sample_lz`, `interp_param`, `sload_group`, `export_mrt0` FP16 packed) are already implemented and verified.
- `build_quad_ngg_gs(1)` already exports `attr0 = [u, v, local_x, local_y]` (`chan 0=u, 1=v, 2=lx, 3=ly`) from the 112-byte `QuadVertexUniforms`.

## Read First

- `AMDGPU_RENDERER_DESIGN.md` (Sections 2.3, 2.4, 2.5, 5 M4)
- `src/render/shaders_common/rounded_rect.glsl`
- `src/render/vulkan/shaders/{texture.frag, border.frag, shadow.frag, blur.frag}`
- `src/render/vulkan/{draw.rs, effects.rs, mod.rs, compare.rs}`
- `src/render/{blend.rs, visual.rs, recipe.rs, backend.rs, factory.rs}`
- `src/config.rs` (lines 246–265, 1465–1480, 3274–3350)
- `src/render/amdgpu/{mod.rs, renderer.rs, resources.rs, shaders_basic.rs, pipeline.rs, descriptors.rs, pm4.rs}`

## What It Is, and What It Is Not

**What works when M4 is done:**
- All 5 `TextureMask` modes (`None`, `RoundedClip`, `FrameRing`, `CornerRoundedClip`, `RoundedClipUnderBorder`) on `TextureElement`s with exact superellipse SDF coverage and `DiscardIf`.
- All 5 `EffectElement` variants (`WindowBorder`, `WindowShadow`, `DimOverlay`, `WindowBlurBackdrop`, `SurfaceBlurBackdrop`) with multi-pass separable Gaussian blur over format-aware linear VRAM scratch targets and PWS CB-to-texture cache barriers.
- `AmdGpuRenderer::capture_transparent` rendering transparent offscreen compositions and returning a linear `AmdGpuTexture` directly without an extra copy.
- Opt-in `renderer = "amdgpu"` in `config.toml` (`RendererSelection::AmdGpu`) wired through `create_renderer` (`src/render/factory.rs`), while `renderer = "auto"` stays OpenGL → Vulkan.
- Full live Navi 31 pixel-comparison suite against `VulkanRenderer` across every mask, effect, blur mode, and `capture_transparent`.

**Out of scope (deferred to later milestones):**
- YUV (`NV12`/`P010`), non-identity `element.color`, non-zero `element.alpha_mode` on non-opaque textures, `element.yuv`, and `frame.linear_blend` (M5 — continue returning `RendererError::NotImplemented` / `UnsupportedFormat`).
- GFX11 64 KiB / 256 KiB tiled and DCC modifiers (M6).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | All M4 pixel shaders compile with `col_format_fp16_packed = true` (`SPI_SHADER_COL_FORMAT_FP16_ABGR = 4`), reusing the unified M3a/M3b GFX1100 target export contract across 8-bit, 10-bit, and FP16 targets. |
| D2 | `DimOverlay` uses a dedicated rounded-rect solid PS (`build_dim_ps`) outputting premultiplied `[0.0, 0.0, 0.0, alpha * coverage]` with `DiscardIf(coverage <= 0.0)` and `BlendMode::Premultiplied` — mathematically identical to Vulkan's 1×1 black texture through `texture.frag` without allocating a dummy texture. |
| D3 | `BorderPsUniforms` precomputes `[cos(radians(angle)), sin(radians(angle))]` on CPU, avoiding per-pixel trig while matching `border.frag` identically. |
| D4 | Blur scratch targets (`input`, `scratch_a`, `scratch_b`) are linear VRAM BOs allocated in the active render target's `LinearColorFormat` (using `Argb8888` CB format for `Xrgb8888` targets and sampling `Xrgb8888` targets as `Argb8888` on copy so alpha/color bytes match `VulkanRenderer` cleanly, while 10-bit targets stay 10-bit throughout blur and M5 FP16 blend targets stay FP16). |
| D5 | `capture_transparent` renders into a linear VRAM `Argb8888` offscreen target using `BlockingFinishFallback` and wraps its `Rc<GpuBo>` directly as an `AmdGpuTexture` (zero extra copy, since the linear BO is already flushed to memory and GPU-idle). |
| D6 | `renderer = "amdgpu"` is strictly opt-in (`RendererSelection::AmdGpu`); `RendererSelection::Auto` remains OpenGL → Vulkan. |

## Versions

No new external crates are added.

## Phase Dependency Graph

```text
Phase 4.1 (Pure-Rust GFX1100 visual-effect shaders: rounded_rect, masked_texture, border, shadow, dim, blur + llvm-mc tests)
    │
    ▼
Phase 4.2 (Effect & multi-pass blur orchestration + capture_transparent wired into AmdGpuRenderer)
    │
    ├──────────────────────────────────────────┐
    ▼                                          ▼
Phase 4.3 (Opt-in RendererSelection::AmdGpu   Phase 4.4 (Live Navi 31 visual-effects &
           in config.rs & factory.rs)                     capture_transparent Vulkan comparison suite)
```
*(Phases 4.3 and 4.4 have disjoint Edit lists, or can execute sequentially `4.1 -> 4.2 -> 4.3 -> 4.4` in the M4 worktree.)*

---

## Phase 4.1 — Pure-Rust GFX1100 Visual-Effect Shaders

**Goal:** Build and `llvm-mc`-verify the pure-Rust GFX1100 Wave32 pixel shaders for superellipse rounded-rect masks (modes 0–4), angled-gradient borders, superellipse shadows, dim overlays, and 5-tap separable Gaussian blur, plus their zero-`unsafe` uniform serializers and `EffectShaders` GPU uploader.

**Edit:**
- `src/render/amdgpu/shaders_effects.rs` (create)
- `src/render/amdgpu/mod.rs` (export `pub mod shaders_effects;`)

**Contracts:**

In `src/render/amdgpu/shaders_effects.rs`:

1. **Zero-`unsafe` 16-byte aligned UBO structs** (all with `#[repr(C, align(16))]`, `pub fn to_le_bytes(&self) -> [u8; N]`, and compile-time size assertions):
   - **`MaskedTexturePsUniforms`** (80 bytes):
     - Offset `0`: `outer_rect: [f32; 4]` (`[x, y, w, h]`)
     - Offset `16`: `inner_rect: [f32; 4]` (`[x, y, w, h]`)
     - Offset `32`: `radii_powers: [f32; 4]` (`[outer_radius, outer_power, inner_radius, inner_power]`)
     - Offset `48`: `params: [f32; 4]` (`[alpha, 0.0, 0.0, 0.0]`)
     - Offset `64`: `clip_mode_pad: [u32; 4]` (`[clip_mode, 0, 0, 0]`, where `clip_mode` is `0..=4`)
   - **`BorderPsUniforms`** (112 bytes):
     - Offset `0`: `outer_rect: [f32; 4]`
     - Offset `16`: `inner_rect: [f32; 4]`
     - Offset `32`: `radii_powers: [f32; 4]` (`[outer_radius, outer_power, inner_radius, inner_power]`)
     - Offset `48`: `gradient_start: [f32; 4]` (premultiplied RGBA)
     - Offset `64`: `gradient_end: [f32; 4]` (premultiplied RGBA)
     - Offset `80`: `item_and_dir: [f32; 4]` (`[item_w.max(1.0), item_h.max(1.0), angle_rad.cos(), angle_rad.sin()]`)
     - Offset `96`: `alpha_pad: [f32; 4]` (`[alpha, 0.0, 0.0, 0.0]`)
   - **`ShadowPsUniforms`** (48 bytes):
     - Offset `0`: `inner_rect: [f32; 4]` (`[x, y, w, h]`)
     - Offset `16`: `shadow_color: [f32; 4]` (premultiplied & coverage-scaled RGBA)
     - Offset `32`: `params: [f32; 4]` (`[corner_radius, rounding_power, shadow_range, shadow_power]`)
   - **`DimPsUniforms`** (32 bytes):
     - Offset `0`: `outer_rect: [f32; 4]` (`[0.0, 0.0, w, h]`)
     - Offset `16`: `params: [f32; 4]` (`[corner_radius, rounding_power, alpha, 0.0]`)
   - **`BlurPsUniforms`** (32 bytes):
     - Offset `0`: `dir_texel: [f32; 4]` (`[direction_x, direction_y, texel_w, texel_h]`)
     - Offset `16`: `radius_pad: [f32; 4]` (`[radius.max(1.0), 0.0, 0.0, 0.0]`)

2. **Exact Shared IR Helpers (`emit_rounded_rect_distance`, `emit_rounded_rect_coverage_grown`, `emit_rounded_rect_coverage`, `emit_point_in_rect`):**
   - Port `src/render/shaders_common/rounded_rect.glsl` verbatim:
     - `emit_rounded_rect_distance(b: &mut IrBuilder, px: VVal, py: VVal, rect: [VVal; 4], radius: VVal, power: VVal) -> VVal`:
       - `half_x = rect[2] * 0.5`, `half_y = rect[3] * 0.5`
       - `r = clamp(radius, 0.0, min(half_x, half_y))`
       - `qx = abs(px - (rect[0] + half_x)) - (half_x - r)`
       - `qy = abs(py - (rect[1] + half_y)) - (half_y - r)`
       - `result = b.new_mut_vval(max(qx, qy) - r)`
       - `in_corner = (r > 0.0) & (qx > 0.0) & (qy > 0.0)`
       - `b.if_(in_corner)`:
         - `p = max(power, 0.0001)`
         - `inv_p = b.div_f32(1.0, p)`
         - `n = b.pow_safe(b.pow_safe(qx, p) + b.pow_safe(qy, p), inv_p)`
         - `n_safe = vmax(n, 1e-30)` (guards against zero denominator in `q / n`)
         - `pm1 = p - 1.0`
         - `gx = b.pow_safe(b.div_f32(qx, n_safe), pm1)`
         - `gy = b.pow_safe(b.div_f32(qy, n_safe), pm1)`
         - `grad_len = vmax(b.length2([gx, gy]), 0.0001)`
         - `b.vassign(result, b.div_f32(n - r, grad_len))`
       - `b.end_if()`
       - return `result`.
     - `emit_rounded_rect_coverage_grown(b, px, py, rect, radius, power, grow)`:
       - `dist = emit_rounded_rect_distance(...) - grow`
       - `cov = b.vclamp01_f32(0.5 - dist)`
       - `cov = select(cov < 0.001, 0.0, select(cov > 0.999, 1.0, cov))`
     - `emit_point_in_rect(b, px, py, rect) -> Pred`:
       - `(px >= rect[0]) & (px < rect[0] + rect[2]) & (py >= rect[1]) & (py < rect[1] + rect[3])`.

3. **5 GFX1100 Pixel Shaders (all `col_format_fp16_packed: true`, `num_params: 1`):**
   - **`build_masked_texture_ps() -> Result<CompiledShader, CompileError>`**:
     - `ShaderStage::Ps { user_sgpr_count: 14, num_params: 1, col_format_fp16_packed: true }`.
     - User data ABI:
       - `s[0:7]` (`SPI_SHADER_USER_DATA_PS_0..7`): `SQ_IMG_RSRC` (`[u32; 8]`, 4-aligned)
       - `s[8:11]` (`SPI_SHADER_USER_DATA_PS_8..11`): `SQ_IMG_SAMP` (`[u32; 4]`, 4-aligned)
       - `s[12:13]` (`SPI_SHADER_USER_DATA_PS_12..13`): 64-bit GPU VA of `MaskedTexturePsUniforms` (2-aligned!)
       - *(Hardware `prim_mask` arrives in `s14`.)*
     - Interpolates `u = attr0.x`, `v = attr0.y`, `lx = attr0.z`, `ly = attr0.w`.
     - Loads `outer_rect`, `inner_rect`, `radii_powers`, `params` (`alpha`), `clip_mode` via `sload_group`/`sload32`.
     - **Flat two-pass dispatch (MUST NOT nest multiple `emit_rounded_rect_distance` calls inside one outer `if/else`, because `regalloc.rs`'s `extended_interval` extends branch-local temporaries across enclosing blocks and would exceed 256 VGPRs!):**
       1. Compute `v_mode = b.vfrom_s(s_clip_mode)`, `is_m1/2/3/4 = b.vcmp_u32(CmpOp::Eq, v_mode, 1/2/3/4)`, `in_outer = emit_point_in_rect(b, lx, ly, outer_rect)`, `grow = b.vselect(is_m4, one, zero)`, `need_outer = (is_m1 | is_m2) | ((is_m3 | is_m4) & in_outer)`.
       2. Initialize `coverage = b.new_mut_vval(b.vselect(is_m4, zero, one))` (`1.0` for mode 0 and mode 3 outside rect; `0.0` for mode 4 outside rect).
       3. **Top-level `b.if_(need_outer)`:** `c = emit_rounded_rect_coverage_grown(b, lx, ly, outer_rect, outer_r, outer_p, grow); b.vassign(coverage, c); b.end_if();` (all ~95 temporary VGPRs expire here).
       4. **Sequential top-level `b.if_(is_m2)`:** `ic = emit_rounded_rect_coverage(b, lx, ly, inner_rect, inner_r, inner_p); b.vassign(coverage, b.vmul_f32(coverage, b.vsub_f32(one, ic))); b.end_if();` (reuses the same VGPRs cleanly!).
     - `b.discard_if(vcmp_f32(Le, coverage, 0.0))`.
     - Samples `rgba = image_sample_lz([u, v], img_desc, samp_desc, 0xF)`, scales all 4 channels by `alpha * coverage`, exports `mrt0`.
   - **`build_border_ps() -> Result<CompiledShader, CompileError>`**:
     - `ShaderStage::Ps { user_sgpr_count: 2, num_params: 1, col_format_fp16_packed: true }`.
     - User data ABI: `s[0:1]` = 64-bit GPU VA of `BorderPsUniforms` (`prim_mask` in `s2`).
     - Interpolates `lx = attr0.z`, `ly = attr0.w`.
     - Computes `outer_cov = emit_rounded_rect_coverage(...)` and sequentially `inner_cov = emit_rounded_rect_coverage(...)` at top level (reusing VGPRs), `cov = outer_cov * (1.0 - inner_cov)`, `discard_if(cov <= 0.0)`.
     - Computes `nx = b.div_f32(lx, item_w) - 0.5`, `ny = b.div_f32(ly, item_h) - 0.5`, `progress = b.vclamp01_f32(b.dot2([nx, ny], [dir_x, dir_y]) + 0.5)`.
     - Mixes `gradient_start` -> `gradient_end` by `progress`, multiplies RGBA by `alpha * cov`, exports `mrt0`.
   - **`build_shadow_ps() -> Result<CompiledShader, CompileError>`**:
     - `ShaderStage::Ps { user_sgpr_count: 2, num_params: 1, col_format_fp16_packed: true }`.
     - User data ABI: `s[0:1]` = 64-bit GPU VA of `ShadowPsUniforms` (`prim_mask` in `s2`).
     - Interpolates `lx = attr0.z`, `ly = attr0.w`.
     - Ports `shadow.frag` verbatim (with symmetric 4-corner folding to keep VGPR usage minimal):
       - `r = min(corner_radius, min(inner_w, inner_h) * 0.5)`, `p = max(rounding_power, 0.0001)`.
       - `win_cov = emit_rounded_rect_coverage(lx, ly, inner_rect, r, p)`.
       - `discard_if(win_cov >= 1.0)`.
       - Let `left = rect.x + r`, `top = rect.y + r`, `right = rect.x + rect.w - r`, `bottom = rect.y + rect.h - r` (guaranteed `left <= right` and `top <= bottom`).
       - Compute straight-edge distance: `edge_d = select(px < rect.x, rect.x - px, select(px >= rect.x + rect.w, px - (rect.x + rect.w), select(py < rect.y, rect.y - py, select(py >= rect.y + rect.h, py - (rect.y + rect.h), 0.0))))`; store `dist_to_window = b.new_mut_vval(edge_d)`.
       - Fold all 4 symmetric corner quadrants into a single top-level `if`: `in_corner_x = (px < left) | (px >= right)`, `in_corner_y = (py < top) | (py >= bottom)`, `b.if_(in_corner_x & in_corner_y)`:
         - `cx = vselect(px < left, left, right)`, `cy = vselect(py < top, top, bottom)`, `dx = abs(px - cx)`, `dy = abs(py - cy)`.
         - `corner_d = vmax(pow_safe(pow_safe(dx, p) + pow_safe(dy, p), div_f32(1.0, p)) - r, 0.0)`.
         - `b.vassign(dist_to_window, corner_d)`.
       - `b.end_if()`.
       - `discard_if(dist_to_window >= shadow_range)`.
       - `falloff = pow_safe(vmax(1.0 - div_f32(dist_to_window, shadow_range), 0.0), shadow_power)`.
       - `scale = falloff * (1.0 - win_cov)`, outputs `shadow_color * scale`, exports `mrt0`.
   - **`build_dim_ps() -> Result<CompiledShader, CompileError>`**:
     - `ShaderStage::Ps { user_sgpr_count: 2, num_params: 1, col_format_fp16_packed: true }`.
     - User data ABI: `s[0:1]` = 64-bit GPU VA of `DimPsUniforms` (`prim_mask` in `s2`).
     - Interpolates `lx = attr0.z`, `ly = attr0.w`, computes `cov = emit_rounded_rect_coverage(lx, ly, outer_rect, radius, power)`, `discard_if(cov <= 0.0)`, exports `[0.0, 0.0, 0.0, alpha * cov]`.
   - **`build_blur_ps() -> Result<CompiledShader, CompileError>`**:
     - `ShaderStage::Ps { user_sgpr_count: 14, num_params: 1, col_format_fp16_packed: true }`.
     - User data ABI: `s[0:7]` = `SQ_IMG_RSRC`, `s[8:11]` = `SQ_IMG_SAMP`, `s[12:13]` = 64-bit GPU VA of `BlurPsUniforms` (`prim_mask` in `s14`).
     - Interpolates `u = attr0.x`, `v = attr0.y`.
     - Computes `off1 = dir * texel_size * (1.384615 * radius)`, `off2 = dir * texel_size * (3.230769 * radius)`.
     - 5 `image_sample_lz` taps (`uv`, `uv + off1`, `uv - off1`, `uv + off2`, `uv - off2`) weighted by `0.227027`, `0.316216`, `0.316216`, `0.070270`, `0.070270`, exports `mrt0`.

4. **`EffectShaders` struct:**
   ```rust
   pub struct EffectShaders {
       pub ps_masked_tex: GpuShader,
       pub ps_border: GpuShader,
       pub ps_shadow: GpuShader,
       pub ps_dim: GpuShader,
       pub ps_blur: GpuShader,
   }
   impl EffectShaders {
       pub fn compile_and_upload(device: &Rc<AmdGpuDevice>) -> Result<Self, String>;
   }
   ```

**Steps:**
1. Create `src/render/amdgpu/shaders_effects.rs` with all 5 UBO structs, shared `rounded_rect` IR helpers, all 5 shader builders, and `EffectShaders`.
2. Export `pub mod shaders_effects;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `effect_shaders_compile_and_disassemble_on_gfx1100` (compiles all 5 shaders, asserts `uses_discard == true` on masked_tex/border/shadow/dim and `false` on blur, asserts `num_vgprs <= 256` & `num_sgprs <= 106`, and verifies clean disassembly through `llvm-mc -mcpu=gfx1100`).
- `live_upload_effect_shaders_on_navi31` (uploads `EffectShaders` on Navi 31 via `open_test_navi31()`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add GFX1100 visual-effect shaders for masks, border, shadow, dim, and blur`

---

## Phase 4.2 — Effects, Multi-Pass Format-Aware Blur, and `capture_transparent` in `AmdGpuRenderer`

**Goal:** Wire all 5 `TextureMask` modes, all 5 `EffectElement` variants (including format-aware multi-pass ping-pong blur with PWS barriers), and `capture_transparent` into `AmdGpuRenderer`.

**Edit:**
- `src/render/amdgpu/effects.rs` (create: effect draw prep, `MaskedTexturePsUniforms` builder, blur snapshot & ping-pong PM4 recorder)
- `src/render/amdgpu/renderer.rs` (hold `effect_shaders: EffectShaders`, execute ordered draws + inline blur passes in `render()`, implement `capture_transparent()`, update `NotImplemented` tests)
- `src/render/amdgpu/mod.rs` (export `pub mod effects;`)

**Contracts:**

1. **Ordered Draw Operations & `AmdGpuRenderer` Field Order:**
   - In `src/render/amdgpu/renderer.rs`: place `effect_shaders: EffectShaders` **after `ctx`** (so `pending_frames` drains first, then `ctx.submitter` frees any USERQ, and only then do `effect_shaders` BOs drop); promote `framebuffer_rect`, `amdgpu_scissor`, and `mat3_columns` to `pub(super)` for `effects.rs`.
   - Because `WindowBlurBackdrop` and `SurfaceBlurBackdrop` sample whatever was drawn into `target` *before* them (and later elements draw *on top* of the blurred backdrop!), `render()` builds an ordered `Vec<RenderOp>` matching `frame.recipe.elements` and explicitly binds shaders and `BlendMode` for each op (never leaving stale `BlendMode::None` or blur shader state active after `RenderOp::Blur`!):
   - `RenderOp::Textured` (using `ps_tex_fp16` with `s12 = effective_alpha.to_bits(), s13 = 0u32` when `mask == TextureMask::None`, or `ps_masked_tex` with `MaskedTexturePsUniforms` setting `params[0] = effective_alpha(element.alpha, element.alpha_multiplier)` when `mask != TextureMask::None`; both use `BlendMode::Premultiplied`).
   - `RenderOp::Border` (`ps_border`, `BorderPsUniforms`, `BlendMode::Premultiplied`).
   - `RenderOp::Shadow` (`ps_shadow`, `ShadowPsUniforms`, `BlendMode::Premultiplied`).
   - `RenderOp::Dim` (`ps_dim`, `DimPsUniforms`, `BlendMode::Premultiplied`).
   - `RenderOp::Blur { bounds, passes, radius, alpha, composites }` (`WindowBlurBackdrop` or `SurfaceBlurBackdrop`; any scratch BO or UBO allocation error returns `Err(RendererError::RenderFailed)`):
     - **Format-aware scratch allocation (`allocate_blur_scratch`):**
       - Only allocate scratch BOs AFTER verifying that at least one composite scissor rect survives `effect_scissors` (if no scissors survive, skip the entire blur op with zero allocations!).
       - Allocates 3 linear VRAM BOs (`input_bo`, `scratch_a_bo`, `scratch_b_bo`) of dimensions `bounds.width x bounds.height` in `target_view.format` (`bpp = target_view.format.bytes_per_pixel()`, `stride = (bounds.width * bpp).next_multiple_of(256)`).
       - `cb_format = if target_view.format == LinearColorFormat::Xrgb8888 { LinearColorFormat::Argb8888 } else { target_view.format }` (matching M3b's `Xrgb8888` `FORCE_DST_ALPHA_1 = 0` parity!).
       - `sample_format = if target_view.format == LinearColorFormat::Xrgb8888 { LinearColorFormat::Argb8888 } else { target_view.format }` when copying from `target` into `input_bo` and across ping-pong passes.
     - **Exact PM4 sequence emitted inline inside the same IB:**
       1. `pm4.pws_cb_flush_and_wait(false, false);` (flushes prior draws on `target` to L2/VRAM!).
       2. **Copy `target[copy_rect]` → `input_bo`:**
          - `copy_rect = framebuffer_rect(target_height, bounds, frame.presentation_transform)`.
          - Bind `input_bo` (`emit_bind_color_target`), bind `gs_1_param` + `ps_tex_fp16`, `BlendMode::None`, `SamplerFilter::Nearest`, PS user data `s12 = 1.0f32.to_bits(), s13 = 0u32`, fullscreen clip with UV sub-rect `[copy_rect.x/tw .. (copy_rect.x+copy_rect.w)/tw, copy_rect.y/th .. (copy_rect.y+copy_rect.h)/th]`, `emit_draw_quad`, `pm4.pws_cb_flush_and_wait(false, false)`.
       3. **Ping-pong separable passes (`0..passes.max(1)`):**
          - Shared fullscreen `QuadVertexUniforms` using `output_projection(bounds.width, bounds.height, frame.presentation_transform)` + `project_box(0, 0, bw, bh, proj)` and `tex_transform = Mat3::identity()` (matching `src/render/vulkan/effects.rs:231-234` and GLES: under `Normal`, H-pass flips Y and V-pass flips Y back for net-identity orientation in `scratch_b`, matching `VulkanRenderer` & `GlesRenderer` for both `FlipY` and `Normal`!).
          - Pass H (`direction = [1.0, 0.0]`): source = `if pass == 0 { input_bo } else { scratch_b_bo }`, dest = `scratch_a_bo`, bind `gs_1_param` + `ps_blur`, `BlendMode::None`, `SamplerFilter::Linear`, `BlurPsUniforms { dir = [1, 0], texel = [1/bw, 1/bh], radius }`, `emit_draw_quad`, `pm4.pws_cb_flush_and_wait(false, false)`.
          - Pass V (`direction = [0.0, 1.0]`): source = `scratch_a_bo`, dest = `scratch_b_bo`, `BlurPsUniforms { dir = [0, 1], texel = [1/bw, 1/bh], radius }`, `emit_draw_quad`, `pm4.pws_cb_flush_and_wait(false, false)`.
       4. **Rebind `target` (`emit_bind_color_target`) and composite `scratch_b_bo`:**
          - Let `blur_alpha = f32::from(alpha) / 255.0`.
          - For `WindowBlurBackdrop`: bind `gs_1_param` + `ps_masked_tex` with `MaskedTexturePsUniforms` (translated `FrameRing`, `params[0] = blur_alpha`), `BlendMode::Premultiplied`, `SamplerFilter::Linear`, for each scissor: `emit_scissor`, `emit_draw_quad`.
          - For `SurfaceBlurBackdrop`: bind `gs_1_param` + `ps_tex_fp16` with PS user data `s12 = blur_alpha.to_bits(), s13 = 0u32`, `BlendMode::Premultiplied`, `SamplerFilter::Linear`, for each surviving `rect` (`tex_transform = visual::blur_source_transform(bounds, rect)`), for each scissor: `emit_scissor`, `emit_draw_quad`.
       5. Retain `input_bo`, `scratch_a_bo`, `scratch_b_bo`, and all blur UBO BOs in `PendingFrame`!

2. **Exact Effect Geometry & Uniforms (matching `src/render/vulkan/draw.rs:1073-1430`):**
   - `WindowBorder`: `bounds = ring.outer.outer_rect`; `outer_rect = [0, 0, bw, bh]`; `inner_rect = [inner.x.saturating_sub(bounds.x), inner.y.saturating_sub(bounds.y), inner.w, inner.h]`; `radii_powers = [ring.outer.corner_radius.max(0) as f32, ring.outer.rounding_power.get().max(0.0001), ring.inner.corner_radius.max(0) as f32, ring.inner.rounding_power.get().max(0.0001)]`; `gradient_start/end = crate::render::blend::premul_color(color, None)`; `angle_rad = (gradient.angle_degrees as f32).to_radians()`; `alpha = f32::from(alpha) / 255.0`.
   - `WindowShadow`: `geom = crate::render::visual::shadow_geometry(clip, style)?`; `shadow_color = crate::render::blend::shadow_coverage(style.color, alpha, None)`; `params = [clip.corner_radius.max(0) as f32, clip.rounding_power.get().max(0.0001), geom.shadow_range as f32, style.power.get()]`.
   - `DimOverlay`: `bounds = clip.outer_rect`; `outer_rect = [0, 0, bw, bh]`; `params = [clip.corner_radius.max(0) as f32, clip.rounding_power.get().max(0.0001), f32::from(alpha) / 255.0, 0.0]`.
   - `WindowBlurBackdrop`: `padded = crate::render::blend::padded_blur_rect(ring.outer.outer_rect, style)?`; intersect with `reference_bounds` (`frame.blur_reference.unwrap_or((target_w, target_h))`) and `output_bounds` -> `bounds`; compute `effect_scissors(target, frame, bounds)` (skip blur if empty!); translate both `ring.outer` and `ring.inner` by `(-bounds.x, -bounds.y)` for `TextureMask::FrameRing`; pass `alpha`.
   - `SurfaceBlurBackdrop`: `bounds = region.bounds.intersection(output_bounds)?`; filter each `rect` in `region.rects` through `rect.intersection(bounds)` and `effect_scissors`; if no rects survive, skip the entire blur op; composite each surviving rect with `tex_transform = crate::render::visual::blur_source_transform(bounds, rect)`, `TextureMask::None`, and `alpha`.
   - Note on `render()` M5 `NotImplemented` checks: keep returning `RendererError::NotImplemented` for `frame.linear_blend.is_some()`, `element.color.is_some()`, `element.yuv.is_some()`, and `!tex.is_opaque_format && element.alpha_mode != 0` — while **removing** the M3b `NotImplemented` checks for `FrameElement::Effect` and `element.mask != TextureMask::None`!

3. **`AmdGpuRenderer::capture_transparent`:**
   - Reap pending frames.
   - Validate `width > 0 && height > 0` (else drain `self.pending_acquires` — upholding AMDGPU's upfront acquire-drain invariant — and return `Err(RendererError::RenderFailed)`).
   - Create an internal `AmdGpuOffscreenTarget` (`create_offscreen_target(&self.ctx.device, width, height).map_err(|e| { self.pending_acquires.clear(); e })?`, returning `TargetFailed` while draining `pending_acquires` on failure).
   - Build `recipe = OutputFrameRecipe { elements: elements.to_vec() }` and `damage = DamageRegion::from_rect(RectI::new(0, 0, width, height).ok_or(RendererError::RenderFailed)?)`.
   - Call `self.render(&mut target, RenderFrame { recipe: &recipe, damage: &damage, preserve_contents: false, presentation_transform, sync_mode: RenderSyncMode::BlockingFinishFallback, clear_color: None, blur_reference: Some(blur_reference), linear_blend: None })?` (note: this automatically consumes `self.pending_acquires`, clears to `[0.0, 0.0, 0.0, 0.0]`, executes all textures/masks/effects/blurs, flushes CB via PWS, and waits for GPU completion!).
   - Build `img_rsrc = build_sq_img_rsrc_linear(target.surface, LinearTexFormat::Color(LinearColorFormat::Argb8888)).map_err(|_| RendererError::RenderFailed)?`.
   - Wrap `target.bo` into `Rc::new(AmdGpuTexture { device_id: self.ctx.device.device_id(), bo: target.bo, surface: target.surface, format: LinearColorFormat::Argb8888, img_rsrc, is_opaque_format: false, dmabuf_fds: Rc::new(Vec::new()) })` and return `Ok(tex)`.
   - Update `amdgpu_renderer_capabilities_api_and_not_implemented_guards` in `renderer.rs` so it verifies M5 `NotImplemented` guards (`color`, `yuv`, `linear_blend`, `alpha_mode`) while M4 effects/masks/`capture_transparent` succeed!

**Steps:**
1. Create `src/render/amdgpu/effects.rs` with effect/mask preparation and multi-pass blur PM4 emission helpers.
2. Update `src/render/amdgpu/renderer.rs` to hold `effect_shaders: EffectShaders`, execute ordered `RenderOp`s in `render()`, and implement `capture_transparent()`.
3. Export `pub mod effects;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- Updated `amdgpu_renderer_capabilities_api_and_not_implemented_guards` in `renderer.rs` (verifying M5 guards remain `NotImplemented` and `capture_transparent` / effects are enabled).
- `effects_mask_uniforms_and_blur_bounds_match_spec` unit test in `effects.rs` (verifying `clip_mode` 0–4 mapping, `blur_snapshot_bounds` clamping to `blur_reference` & target bounds, and `SurfaceBlurBackdrop` empty-scissor skip).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Wire visual effects, multi-pass blur, and capture_transparent into AmdGpuRenderer`

---

## Phase 4.3 — Opt-In `RendererSelection::AmdGpu` Config & Factory Wiring

**Goal:** Wire opt-in `renderer = "amdgpu"` (`RendererSelection::AmdGpu`) through `src/config.rs` and `src/render/factory.rs` while keeping `renderer = "auto"` strictly OpenGL → Vulkan.

**Edit:**
- `src/config.rs` (add `RendererSelection::AmdGpu`, `Display` => `"amdgpu"`, `parse_renderer` `"amdgpu"` arm + error message, extend config parser test)
- `src/render/factory.rs` (handle `RendererSelection::AmdGpu => amdgpu(selection, gbm)`, keeping `Auto` unchanged; add `create_renderer(RendererSelection::AmdGpu, &gbm)` live Navi 31 test)
- `src/render/amdgpu/mod.rs` (remove now-unneeded `#[allow(unused_imports)]` on `pub use renderer::AmdGpuRenderer;` once `factory.rs` imports it)

**Contracts:**
- `src/config.rs`:
  - `RendererSelection::{OpenGl, Auto, Vulkan, AmdGpu}`
  - `Display`: `Self::AmdGpu => "amdgpu"`
  - `parse_renderer`: `"amdgpu" => Ok(RendererSelection::AmdGpu)` (case-insensitive via existing `to_ascii_lowercase()`); invalid value error: `expected "opengl", "auto", "vulkan", or "amdgpu"`.
- `src/render/factory.rs`:
  - `RendererSelection::AmdGpu => amdgpu(selection, gbm)`
  - `RendererSelection::Auto` stays `OpenGl` → `Vulkan` (never tries `AmdGpu`).
  - `fn amdgpu(selection: RendererSelection, gbm: &GbmDevice) -> Result<Box<dyn Renderer>, String>` calls `AmdGpuRenderer::from_drm(gbm)?`, logs `log::info!("using amdgpu renderer for selection {selection} on {}", gbm.describe_node());`, returns `Ok(Box::new(renderer))`.

**Steps:**
1. Update `src/config.rs` (`RendererSelection`, `Display`, `parse_renderer`, and test `renderer_defaults_to_opengl_and_accepts_auto_and_vulkan`).
2. Update `src/render/factory.rs` (`create_renderer` + `fn amdgpu` + live Navi 31 test `create_renderer_amdgpu_selection_opens_gfx1100`).
3. Clean `#[allow(unused_imports)]` on `pub use renderer::AmdGpuRenderer;` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `config::tests::renderer_defaults_to_opengl_and_accepts_auto_and_vulkan` (extended with `"amdgpu"` / `"AmDgPu"` -> `RendererSelection::AmdGpu`).
- `render::factory::tests::create_renderer_amdgpu_selection_opens_gfx1100` (live Navi 31 via `open_test_navi31()` + `DrmFd::from_owned(open_matching_render_node(dev.raw_fd())?)` + `GbmDevice::new(&drm)`, asserts `renderer.api() == GraphicsApi::AmdGpu`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema config::tests::renderer` and `cargo test --bin tema render::factory` and `cargo test --bin tema render::amdgpu` pass with 0 warnings.

**Commit:** `Wire opt-in renderer = "amdgpu" in config and renderer factory`

---

## Phase 4.4 — Live Navi 31 Visual Effects & `capture_transparent` Vulkan Comparison Suite

**Goal:** Verify pixel-for-pixel parity between `AmdGpuRenderer` and `VulkanRenderer` on live Navi 31 across all 5 `TextureMask` modes, `DimOverlay`, `WindowBorder` (hard, rounded, angled gradient), `WindowShadow` (hard, rounded, custom powers), `WindowBlurBackdrop` (1-pass, 2-pass, `blur_reference`), `SurfaceBlurBackdrop`, and `capture_transparent`.

**Edit:**
- `src/render/amdgpu/compare_tests.rs` (add M4 live Navi 31 comparison tests)

**Tests (all skipping gracefully if no Navi 31 render node is available):**
1. `live_compare_vulkan_all_texture_masks`:
   - `RoundedClip` (4×4 r=8, tol `<= 1`), `CornerRoundedClip` (4×4 clip `(2,2,4,4)` r=8 keeping `(0,0)` unclipped, tol `<= 1`), `FrameRing` (8×8 outer r=2, `(2,2,4,4)` inner r=0, tol `<= 1`), and `RoundedClipUnderBorder` vs `RoundedClip` (8×8 clip `(1,1,6,6)` r=3 proving 1 px outward fade inside box and hard drop outside box, tol `<= 1`).
2. `live_compare_vulkan_dim_border_and_shadow`:
   - `DimOverlay` over green texture (r=0 and rounded r=2, tol `<= 1`).
   - `WindowBorder`: hard white ring (tol `<= 1`), rounded outer r=4 / inner r=2 ring (tol `<= 1`), and angled 45°/90° color gradient border with non-default `RoundingPower` (tol `<= 1`).
   - `WindowShadow`: hard cutout (tol `<= 2`), rounded cutout r=2 (tol `<= 2`), and offset shadow with non-default `ShadowPower` (tol `<= 2`).
3. `live_compare_vulkan_window_and_surface_blur_backdrops`:
   - `WindowBlurBackdrop` (8×4 split green/blue backdrop + ring blur `passes=1` + 1×1 blue quad drawn on top, tol `<= 3`; plus `passes=2` with explicit `blur_reference` padding and translucent `alpha = 180` under both `FlipY` and `Normal` transforms, tol `<= 3`).
   - `SurfaceBlurBackdrop` (8×2 alternating stripes + multi-rect `BlurRegion` including translucent `alpha`, verifying untouched gap pixel stays exact and blurred regions match `VulkanRenderer` within tol `<= 3`).
   - 10-bit `Xrgb2101010` scanout target with `WindowBlurBackdrop`: verify `AmdGpuRenderer`'s format-aware 10-bit blur readback matches `VulkanRenderer` rendering the **same blur scene** onto an 8-bit `Xrgb8888` scanout target on R/G/B within tol `<= 3` with `A == 255` (note: `VulkanRenderer`'s `BlurImage` hardcodes `B8G8R8A8_UNORM` via raw `vkCmdCopyImage`, so comparing AMDGPU 10-bit blur against Vulkan 8-bit reference verifies true 10-bit blur color correctness!).
4. `live_compare_vulkan_capture_transparent`:
   - Plain quad with transparent margin (`capture_transparent` -> composite onto offscreen target, tol `<= 1`).
   - `capture_transparent` containing effects (`WindowBorder` + `DimOverlay` + `WindowBlurBackdrop` with `blur_reference`) compared against `VulkanRenderer` (tol `<= 3`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bin tema` (0 warnings)
- `cargo test --bin tema render::amdgpu` passes with 0 warnings (including all 4 new live Navi 31 visual-effects comparison tests!).

**Commit:** `Add M4 live Navi 31 visual-effects and capture_transparent Vulkan comparison tests`
