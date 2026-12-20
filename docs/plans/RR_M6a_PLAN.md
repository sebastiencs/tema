# Plan: M6a — Color Math, Shaders & Non-Surface/Effect Rendering Across All 3 Backends

## Summary

Fixes all color-management math, shader-variant, effect-precision, and non-surface/closing-capture color conversion bugs across the CPU color stack and all three renderer backends (OpenGL ES, Vulkan, AMDGPU) per **D4**: CTA-861 EDID `0` luminance sentinel (`6-#5`), wide-gamut primaries (`6-#14`), PQ decode denominator clamping (`6-#10`), tri-state `ColorTransform::between()` (`6-#12`), decoupled encoding-span vs. display-peak HDR tone mapping + scaled-nit gate (`6-#6`, `6-#7`), parameter-exact `tf_differs` shader-variant identity keys (`6-#11`), unquantized `f32` effect colors (`6-#13`), and sRGB-to-output conversion for cursors, lock blank, background clear, and closing snapshots (`6-#1`, `2-#8`).

## Prerequisites
- M1, M2a, M2b, M2c, M2d, M3a, M3b, and M3c committed and green on `render-review`.
- Runs in its own git worktree (e.g. `.claude/worktrees/rr-m6a`) in Wave 1 in parallel with M4a (or sequentially on `render-review`).

## Read First
- `RENDER_REVIEW_DESIGN.md` — Architecture §2 (Color & Effect Contract), Decision **D4**, Milestone **M6a**.
- `RENDER_REVIEW/6-color-hdr.md` — Findings `6-#1`, `6-#5`, `6-#6`, `6-#7`, `6-#10`, `6-#11`, `6-#12`, `6-#13`, `6-#14`.
- `RENDER_REVIEW/2-scene-planning.md` — Finding `2-#8`.
- `src/drm/edid_cta.rs`, `src/color/primaries.rs`, `src/color/tf.rs`, `src/color/tonemap.rs`, `src/color/transform.rs`, `src/color/mod.rs`.
- `src/render/color_pipeline.rs`, `src/render/blend.rs`, `src/render/visual.rs`, `src/render/recipe.rs`, `src/render/shaders_common/color.glsl`, `build.rs`.
- `src/render/gles/resources.rs`, `src/render/gles/pipeline.rs`.
- `src/render/vulkan/shaders/texture.frag`, `src/render/vulkan/draw.rs`, `src/render/vulkan/pipeline.rs`.
- `src/render/amdgpu/shaders_color.rs`, `src/render/amdgpu/renderer.rs`, `src/render/amdgpu/effects.rs`.
- `src/visual_animation/closing.rs`, `src/drm.rs` (cursor, lock blank, `render_output`, closing capture, `map_effect_colors`, `surface_output_color`).

## What It Is, and What It Is Not
- **What works when done:**
  - EDID CTA-861 HDR luminance code value `0` parses as `None` (unspecified) instead of `50.0` / `0.0` nits (`6-#5`).
  - Wide-gamut primaries (ProPhoto, ACES AP0) are accepted when `w` is in-gamut and both RGB↔XYZ matrices are finite and invertible (`6-#14`).
  - PQ decode clamps `denominator = (C2 - C3 * p).max(1e-6)` across CPU math (`tf.rs`, `tonemap.rs`) and GLSL (`color.glsl`), matching AMDGPU (`6-#10`).
  - `ColorTransform::between()` returns tri-state `ColorTransformResult::{Identity, Transform(ColorTransform), Singular}`: singular matrices never pretend to be identity or permit direct scanout, while near-identity PQ-to-PQ transforms (`src.tf == dst.tf && tonemap.is_none() && matrix_is_identity(..., 1e-4)`) classify as `Identity` and permit HDR video direct scanout (`6-#12`).
  - HDR tone mapping decouples `dst_encoding_max` (linear `[0,1]` ↔ nits span) from `dst_peak` (display peak ceiling) across CPU, GLSL, GLES, Vulkan, AMDGPU, and `build.rs`, and gates on `peak_in_destination_nits > dst_peak * 1.01` (`6-#6`, `6-#7`).
  - `TexturePipelineKey` carries `tf_differs: bool` so `Power(a) -> Power(b)` and `Bt1886(a) -> Bt1886(b)` never alias the identity shader in GLES, Vulkan, or AMDGPU (`6-#11`).
  - Border and shadow effect colors flow unquantized as `EffectColor` (`[f32; 4]`) from `map_effect_colors` through `premul_color` / `shadow_coverage` into all three backends (`6-#13`).
  - Named hardware/software cursors, lock blank, `OUTPUT_BACKGROUND` clear color, and closing snapshots (including color conversion, `alpha_mode`, YUV, and effect colors) convert cleanly into the output color space (`6-#1`, `2-#8`).
- **What is out of scope:**
  - KMS HDR/gamma/CTM property lifecycle, VT restore, and 10-bit scanout gating -> **M6b** (depends on M5a).
  - Scene damage tracking and direct scanout occlusion -> **M4a** / **M4b**.

## Decisions This Plan Relies On
| ID | Summary |
|---|---|
| **D4** | Include AMDGPU alongside GLES and Vulkan in every shared color/shader/effect fix. |

## Versions
No new dependencies.

## Phase Dependency Graph
- `M6a-P1` (`edid_cta.rs`, `color/{primaries,tf,tonemap,transform,mod,manager}.rs`, `color_pipeline.rs`, `shaders_common/color.glsl`, `drm.rs`, `state.rs`, `wayland_objects/color_management/tests.rs`, compare tests) -> foundational color contracts.
- `M6a-P2` (`color/tonemap.rs`, `color_pipeline.rs`, `shaders_common/color.glsl`, `build.rs`, `gles/{resources,pipeline}.rs`, `vulkan/{shaders/texture.frag,draw.rs}`, `amdgpu/{shaders_color,renderer}.rs`, `state.rs` test) -> depends on `M6a-P1` (`tonemap.rs`, `color.glsl`, `state.rs`).
- `M6a-P3` (`color_pipeline.rs`, `vulkan/shaders/texture.frag`, `amdgpu/shaders_color.rs`, `render/{visual,blend,mod}.rs`, `drm.rs`, `state.rs`, `output_scale.rs`, `render_planner.rs` test, compare tests) -> depends on `M6a-P2` (shared shader/uniform files).
- `M6a-P4` (`visual_animation/closing.rs`, `drm.rs`, `state.rs` test, `udev.rs` test) -> depends on `M6a-P1` (`ColorTransformResult`) and `M6a-P3` (`EffectColor`).

---

## Phase M6a-P1: EDID Luminance, Wide-Gamut Primaries, PQ Decode Clamp & Tri-State `ColorTransform::between` (`6-#5`, `6-#14`, `6-#10`, `6-#12`)

**Goal:** Fix EDID CTA-861 zero-sentinel handling, accept valid wide-gamut primaries, clamp PQ decode denominators in CPU and GLSL, and return tri-state `ColorTransformResult` from `ColorTransform::between()`.

**Edit:**
- `src/drm/edid_cta.rs`
- `src/color/primaries.rs`
- `src/color/tf.rs`
- `src/color/tonemap.rs`
- `src/color/transform.rs`
- `src/color/mod.rs`
- `src/render/color_pipeline.rs`
- `src/render/shaders_common/color.glsl`
- `src/drm.rs`
- `src/state.rs`
- `src/color/manager.rs`
- `src/wayland_objects/color_management/tests.rs`
- `src/render/vulkan/compare.rs`
- `src/render/amdgpu/compare_tests.rs`

**Contracts:**

1. **EDID CTA-861 `0` sentinel (`6-#5`, `src/drm/edid_cta.rs:8-10, 122-128`):**
   - Update module doc comment and `parse_extended` arm `0x06`:
     ```rust
     let max_luminance = data
         .get(2)
         .copied()
         .filter(|&cv| cv != 0)
         .map(decode_max_luminance);
     let max_fall = data
         .get(3)
         .copied()
         .filter(|&cv| cv != 0)
         .map(decode_max_luminance);
     let min_luminance = match (max_luminance, data.get(4).copied().filter(|&cv| cv != 0)) {
         (Some(max), Some(cv)) => Some(decode_min_luminance(max, cv)),
         _ => None,
     };
     ```
   - Update `bt2020_and_hdr_luminance_match_the_cta_formulas` (`edid_cta.rs:185`): assert `assert!(hdr.min_luminance.is_none());` (since the fixture's min byte is `0`).

2. **Wide-gamut primaries (`6-#14`, `src/color/primaries.rs:151-182`):**
   - Apply `chromaticity_in_gamut(w)` ONLY to `w` (white point must be finite, in `[0,1]`, `y > 1e-4`, `x + y <= 1.0`).
   - Require `r`, `g`, `b` coordinates to be finite (`r.0.is_finite() && r.1.is_finite()`, etc.; allow `y <= 0` or `x + y > 1` for imaginary primaries like ProPhoto blue `(0.0366, 0.0001)` and ACES AP0 blue `(0.0001, -0.077)`).
   - Check that `r`, `g`, `b` are pairwise distinct, `matrices(primaries)` succeeds with `matrix_det(xyz_from_rgb).abs() > 1e-8`, and every entry in both `rgb_to_xyz` and `xyz_to_rgb` is finite (catching degenerate `sr`/`sg`/`sb` == 0).
   - In `src/wayland_objects/color_management/tests.rs:1724` (`parametric_creator_rejects_extreme_primaries_and_luminances`), replace `bad_primaries` entry #2 (`&[640_000, 0, 300_000, 600_000, 150_000, 60_000, 312_700, 329_000]`, which has an in-gamut D65 white and well-conditioned `det > 0.1` once imaginary primaries are allowed) with an actually invalid white point (e.g. `&[640_000, 330_000, 300_000, 600_000, 150_000, 60_000, 312_700, 0]` where `w.y == 0`).

3. **PQ decode denominator clamp (`6-#10`):**
   - `src/color/tf.rs:201`: `let denominator = (C2 - C3 * p).max(1e-6);`
   - `src/color/tonemap.rs:173`: `let denominator = (PQ_C2 - PQ_C3 * p).max(1e-6);`
   - `src/render/shaders_common/color.glsl:200`: `float denominator = max(18.8515625 - 18.6875 * p, 1e-6);`

4. **Tri-state `ColorTransformResult` (`6-#12`, `src/color/transform.rs`, `src/color/mod.rs`, `src/drm.rs`):**
   ```rust
   #[derive(Clone, Copy, Debug)]
   pub enum ColorTransformResult {
       Identity,
       Transform(ColorTransform),
       Singular,
   }

   impl ColorTransformResult {
       pub fn transform(self) -> Option<ColorTransform> {
           match self {
               Self::Transform(transform) => Some(transform),
               Self::Identity | Self::Singular => None,
           }
       }

       pub fn is_identity(self) -> bool {
           matches!(self, Self::Identity)
       }

       pub fn is_transform(self) -> bool {
           matches!(self, Self::Transform(_))
       }

       pub fn is_singular(self) -> bool {
           matches!(self, Self::Singular)
       }
   }
   ```
   - Export `ColorTransformResult` from `src/color/mod.rs`.
   - Define `fn matrix_is_near_identity(matrix: &Matrix3x4, tolerance: f64) -> bool` in `src/color/transform.rs`:
     ```rust
     fn matrix_is_near_identity(matrix: &Matrix3x4, tolerance: f64) -> bool {
         const IDENTITY: Matrix3x4 = [
             [1.0, 0.0, 0.0, 0.0],
             [0.0, 1.0, 0.0, 0.0],
             [0.0, 0.0, 1.0, 0.0],
         ];
         (0..3).all(|row| {
             (0..4).all(|col| (matrix[row][col] - IDENTITY[row][col]).abs() <= tolerance)
         })
     }
     ```
   - `ColorTransform::between(src, dst, intent) -> ColorTransformResult`:
     1. If `src.linear.id == dst.linear.id && src.tf == dst.tf` -> `ColorTransformResult::Identity`.
     2. Compute `matrix` (`cached_matrix` / `linear_matrix`): if `None`, `log::warn!(...)` and return `ColorTransformResult::Singular`.
     3. Compute `tonemap = (intent == RenderIntent::Perceptual).then(|| ToneMap::prepare(src, dst)).flatten()`.
     4. If `src.tf == dst.tf && tonemap.is_none() && matrix_is_near_identity(&matrix, 1e-4)` -> return `ColorTransformResult::Identity` (covers `Luminances::ST2084_PQ` (`min = 0.0`) -> HDR output (`min = 0.005`), whose slope delta is `2.46e-5 < 1e-4`, unlocking HDR video direct scanout!).
     5. Else return `ColorTransformResult::Transform(Self { matrix, src_tf: src.tf, dst_tf: dst.tf, tonemap })`.
   - Update `surface_output_color` (`src/drm.rs:12200`) to return `ColorTransformResult` (returning `ColorTransformResult::Identity` when `output_color.is_none()`):
     - In `push_scene_items_from_snapshots` (`src/drm.rs:10642-10661`):
       - `let color_result = surface_output_color(...);`
       - `let color = color_result.transform().map(Rc::new);`
       - `scanout_candidate = color_result.is_identity() && ...` (so `Singular` sets `scanout_candidate = false`, never direct-scanning-out an unconverted singular surface, while `Identity` allows direct scanout!).
     - In `build_surface_cursor_plane_request` (`src/drm.rs:11037`): reject cursor plane whenever `!surface_output_color(...).is_identity()`.
     - Update `src/drm.rs:14764, 14770, 14776, 14778, 14789` and `16912` test callers of `surface_output_color` (`.is_identity()` / `.is_transform()` / `.transform().map(Rc::new)` as appropriate).
   - Update `effect_color_transform` (`src/drm.rs:12210`) to call `.transform()` on `ColorTransform::between(...)`.
   - Update existing test call sites of `ColorTransform::between` in `src/color/transform.rs`, `src/color/manager.rs`, `src/color/tonemap.rs`, `src/render/color_pipeline.rs`, `src/state.rs`, `src/drm.rs`, `src/render/vulkan/compare.rs`, and `src/render/amdgpu/compare_tests.rs`.
   - **Phase-boundary note on `src/state.rs:6126-6131` (`hdr_output_uses_pq_bt2020_and_maps_sdr_white_to_203`):** In M6a-P1 (before M6a-P2 decouples `dst_peak`), `windows_bt2100()` (10,000 nit) -> 800-nit PQ output (`luminances.max = 10_000.005`) still has `tonemap == None` and a `2.46e-5` near-identity matrix, so `between(..., Perceptual)` temporarily returns `ColorTransformResult::Identity` in M6a-P1; assert `.is_identity()` in M6a-P1 (and M6a-P2 immediately flips `Perceptual` to `Transform` with `tonemap.is_some()` while asserting `Relative` stays `Identity`).

**Steps:**
1. Fix CTA-861 zero-sentinel luminance parsing and test in `src/drm/edid_cta.rs`.
2. Relax non-white chromaticity checks and add invertibility/finiteness validation in `src/color/primaries.rs`.
3. Clamp PQ decode denominators in `src/color/tf.rs`, `src/color/tonemap.rs`, and `src/render/shaders_common/color.glsl`.
4. Add `ColorTransformResult` in `src/color/transform.rs` (re-export in `src/color/mod.rs`), update `ColorTransform::between`, `surface_output_color`, `effect_color_transform`, `push_scene_items_from_snapshots`, `build_surface_cursor_plane_request`, and all test callers.

**Tests:**
- `src/drm/edid_cta.rs`:
  - `zero_hdr_luminance_code_values_parse_as_none`: block with `max = 0, max_fall = 0, min = 0` yields `None` for all three; block with `max = 100, max_fall = 0, min = 0` yields `Some(max), None, None`.
- `src/color/primaries.rs`:
  - `prophoto_and_aces_ap0_wide_gamut_primaries_are_accepted`: verifies ProPhoto RGB (`b = (0.0366, 0.0001)`) and ACES AP0 (`b = (0.0001, -0.077)`) return `Some` with finite, invertible `rgb_to_xyz` / `xyz_to_rgb`, while invalid/out-of-gamut white points still return `None`.
- `src/color/tf.rs` & `src/color/tonemap.rs`:
  - `pq_decode_at_and_above_one_is_finite`: evaluates `pq_decode(1.0)`, `pq_decode(2.0)`, `pq_decode(10.0)` and `decode_pq(2.0)`, `decode_pq(10.0)` (values `>= 2.0` where `C2 - C3 * p <= 0` without clamping!) and asserts `.is_finite()` (no NaN/Inf).
- `src/color/transform.rs`:
  - `pq_st2084_to_hdr_output_with_small_black_floor_is_identity`: verifies `ST2084_PQ (min=0.0, max=10000, white=203)` -> BT.2020 PQ output `(min=0.005, max=10000.005, white=203)` with matching peak returns `ColorTransformResult::Identity`.
  - `between_distinguishes_identity_transform_and_singular`: verifies equal descriptions -> `Identity`, different primaries -> `Transform`, and singular matrix -> `Singular` (never `Identity`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- edid_cta color:: color_pipeline color_management drm:: state::tests::output_description state::tests::hdr`

**Commit:** `Fix EDID HDR zero-luminance sentinels, wide-gamut primaries, PQ decode clamp, and tri-state ColorTransform::between`

---

## Phase M6a-P2: Peak-Aware HDR Tone Mapping & Scaled-Nit Gate Across All 3 Backends (`6-#6`, `6-#7`)

**Goal:** Decouple destination linear encoding span (`dst_encoding_max`) from display peak ceiling (`dst_peak`) in `ToneMap`, CPU math, GLSL, GLES, Vulkan, AMDGPU, and `build.rs`, and gate tone mapping on `peak_in_destination_nits > dst_peak * 1.01`.

**Edit:**
- `src/color/tonemap.rs`
- `src/render/color_pipeline.rs`
- `src/render/shaders_common/color.glsl`
- `build.rs`
- `src/render/gles/resources.rs`
- `src/render/gles/pipeline.rs`
- `src/render/vulkan/shaders/texture.frag`
- `src/render/vulkan/draw.rs`
- `src/render/amdgpu/shaders_color.rs`
- `src/render/amdgpu/renderer.rs`
- `src/state.rs`

**Contracts:**

1. **`ToneMap` decoupled fields & scaled-nit gate (`src/color/tonemap.rs`):**
   ```rust
   #[derive(Clone, Copy, Debug)]
   pub struct ToneMap {
       pub max_luminance: f32,
       /// Destination linear encoding upper bound (e.g. `min + 10_000.0` for PQ; `white` for SDR).
       /// Used ONLY for linear `[0,1]` <-> nits conversion (`span = dst_encoding_max - dst_min`).
       pub dst_encoding_max: f32,
       /// Actual display peak ceiling in cd/m² (from `dst.max_cll()` / `dst.target_luminances().1`,
       /// clamped to `<= dst_encoding_max` and falling back to `dst_encoding_max` when unspecified/unusable).
       /// Used for the `1.01` gate, `reel()` target scale, and final nit clamp.
       pub dst_peak: f32,
       pub dst_min: f32,
       pub dst_ref: f32,
       pub to_lms: [[f32; 4]; 3],
       pub from_lms: [[f32; 4]; 3],
   }
   ```
   - Helper `destination_peak(dst: &ImageDescription) -> f64`:
     - Let `enc_max = dst.luminances().max`.
     - Check `dst.max_cll().filter(|v| v.is_finite() && *v > dst.luminances().min && *v <= enc_max)`
       `.or_else(|| Some(dst.target_luminances().1).filter(|v| v.is_finite() && *v > dst.luminances().min && *v <= enc_max))`
       `.unwrap_or(enc_max)`.
   - In `ToneMap::prepare(src, dst)`:
     1. Validate `usable(dst_lum.max)`, `usable(dst_lum.white)`, `dst_lum.max > dst_lum.min`.
     2. Compute `dst_peak = destination_peak(dst)`; require `usable(dst_peak)` and `dst_peak > dst_lum.min`.
     3. Compute `peak = source_peak(src)`.
     4. Compute `max_luminance = peak_in_destination_nits(src_lum, dst_lum, peak)` **FIRST** (`6-#7`).
     5. Gate on `if !max_luminance.is_finite() || !(f64::from(max_luminance) > dst_peak * 1.01) { return None; }`!
     6. Populate `dst_encoding_max: dst_lum.max as f32`, `dst_peak: dst_peak as f32`, `dst_min: dst_lum.min as f32`, `dst_ref: dst_lum.white as f32`, `to_lms`, `from_lms`.
   - In `ToneMap::apply`:
     - `span = self.dst_encoding_max - self.dst_min` for `linear <-> nits`.
     - Guard: `if !span.is_finite() || span <= 1e-6 || self.dst_ref <= 0.0 || self.dst_peak <= 0.0 { return rgb; }`.
     - If `self.max_luminance < self.dst_peak * 1.01` -> `clamp3(nits, 0.0, self.dst_peak)` else `shoulder(self, nits)`.
   - In `shoulder`:
     - `reel(luminance, tone.max_luminance, tone.dst_peak, tone.dst_ref)` and `clamp3(restored, 0.0, tone.dst_peak)`.

2. **Uniforms & Shaders across all 3 backends + `build.rs`:**
   - `src/render/color_pipeline.rs` (`ColorUniforms`):
     - Keep `tonemap_dst_max: f32` (= `dst_encoding_max`, linear span upper bound) and add `tonemap_dst_peak: f32` (= `dst_peak`, display peak ceiling; default `0.0` when `tonemap` is `None`).
   - `src/render/shaders_common/color.glsl`:
     - Add `uniform float u_tonemap_dst_peak;` inside `#ifdef COLOR_LOOSE_UNIFORMS` (`color.glsl:40-58`).
     - In `tonemap_ictcp(vec3 linear)` (`color.glsl:306-342`):
       - `float span = u_tonemap_dst_max - u_tonemap_dst_min;`
       - Guard: `if (span <= 1e-6 || u_tonemap_dst_ref <= 0.0 || u_tonemap_dst_peak <= 0.0) return linear;`
       - Gate (`u_tonemap_max < u_tonemap_dst_peak * 1.01`), passthrough clamp (`clamp(nits, vec3(0.0), vec3(u_tonemap_dst_peak))`), `dst_scale = u_tonemap_dst_peak / u_tonemap_dst_ref`, and final clamp (`clamp(nits, vec3(0.0), vec3(u_tonemap_dst_peak))`) all use `u_tonemap_dst_peak`.
   - `build.rs`: add `float u_tonemap_dst_peak;` to `ColorParams` UBO in `verify_color_snippet`.
   - **GLES** (`src/render/gles/resources.rs`, `src/render/gles/pipeline.rs`):
     - Add `pub(super) tonemap_dst_peak: gl::Int` to `TextureProgram` (`gles/resources.rs:231-234`, matching `tonemap_max`/`tonemap_dst_max`, no `u_` prefix).
     - Query `"u_tonemap_dst_peak"` in `create_texture_program_from` (`gles/pipeline.rs:1579`, around `:1667-1676`).
     - Upload `color.tonemap_dst_peak` via `gl::Uniform1f` in `render_texture_elements_to_target` (`gles/pipeline.rs:488`, around `:624-627`, where the local `ColorUniforms` variable is named `color`).
   - **Vulkan** (`src/render/vulkan/shaders/texture.frag`, `src/render/vulkan/draw.rs`):
     - Append `tonemap_dst_peak: f32` and `_pad_tonemap: [f32; 3]` right after `tonemap_from_lms_2` in `DrawUniforms` (`vulkan/draw.rs:75`), keeping all existing offsets `0..400` unchanged, and update const assertions to `size_of::<DrawUniforms>() == 416` and `offset_of!(DrawUniforms, tonemap_dst_peak) == 400`.
     - In `texture.frag`: append `float tonemap_dst_peak;` to `Draw` UBO after `tonemap_from_lms_2` and add `#define u_tonemap_dst_peak draw.tonemap_dst_peak`.
   - **AMDGPU** (`src/render/amdgpu/shaders_color.rs`, `src/render/amdgpu/renderer.rs`):
     - Rename `alpha_pad: [f32; 4]` -> `alpha_tonemap_peak_pad: [f32; 4]` (`[mask_ubo.params[0], cu.tonemap_dst_peak, 0.0, 0.0]` at `renderer.rs:1083`) at offset 48, preserving the exact 352-byte `ColorTexturePsUniforms` layout and 32-byte alignment of `chroma_img_rsrc` at offset 320. Update `color_uniforms_layout_and_key_validation` (`shaders_color.rs:838, 853`) for the renamed field.
     - In `emit_tonemap_ictcp`: load `dst_peak` via `load_f32_from_ubo(b, ubo_ptr, 52)` (offset `48 + 4`, i.e., `alpha_tonemap_peak_pad[1]`); keep `dst_max = params[1]` (`dst_encoding_max`) ONLY for `span = dst_max - dst_min`, and use `dst_peak` for ALL FOUR peak uses: the `1.01` threshold, passthrough `clamped_nits` clamp (`:454-456`), `dst_scale = dst_peak / dst_ref`, and final shoulder RGB clamp `[0.0, dst_peak]`.

**Steps:**
1. Update `ToneMap` (`dst_encoding_max`, `dst_peak`, `destination_peak`, scaled-nit gate, `dst_peak <= 0.0` guard) in `src/color/tonemap.rs`.
2. Update `ColorUniforms` in `src/render/color_pipeline.rs`, `tonemap_ictcp` in `src/render/shaders_common/color.glsl`, and `ColorParams` in `build.rs`.
3. Plumb `tonemap_dst_peak` through GLES (`resources.rs`, `pipeline.rs`), Vulkan (`texture.frag`, `draw.rs`), and AMDGPU (`shaders_color.rs`, `renderer.rs`).
4. Update `src/state.rs:6126-6131` (`hdr_output_uses_pq_bt2020_and_maps_sdr_white_to_203`): assert `ColorTransform::between(&manager.windows_bt2100(), &description, RenderIntent::Perceptual)` returns `Transform` with `tonemap.is_some()`, while `RenderIntent::Relative` returns `Identity`.

**Tests:**
- `src/color/tonemap.rs`:
  - `hdr_to_hdr_tonemaps_against_display_peak_not_10000_nit_pq_ceiling`: constructs a 4000-nit PQ source and an 800-nit PQ HDR output (`luminances.max = 10000.005`, `target_luminances.1 = 800.0`, `max_cll = Some(800.0)`), verifies `ToneMap::prepare` returns `Some` with `dst_encoding_max ≈ 10000.005` and `dst_peak == 800.0`, and verifies a 4000-nit highlight compresses to `<= 800.0` nits (far below 4000), a 2000-nit mid-highlight rolls off strictly below `800.0` nits, and a dark pixel (1 nit) stays near 1 nit.
  - `tonemap_gate_uses_scaled_destination_nits`: constructs a source whose raw `peak` exceeds `dst_peak` but whose `peak_in_destination_nits` fits within `dst_peak` (and vice versa: raw `peak <= dst_peak` whose scaled destination nits exceed `dst_peak`), verifying the gate matches `peak_in_destination_nits > dst_peak * 1.01`.
- Existing live GPU tests (`fp16_windows_scrgb_matches_the_cpu_transform` in Vulkan and `live_compare_vulkan_color_transforms_scrgb_pq_and_all_11_tfs` in AMDGPU) must stay green!

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- color::tonemap color_pipeline shaders_color state::tests::hdr fp16_windows_scrgb live_compare_vulkan_color_transforms`

**Commit:** `Decouple display peak from encoding span and use scaled-nit gate in HDR tone mapping across all renderers`

---

## Phase M6a-P3: Parameter-Exact Shader-Variant Identity Keys (`6-#11`) & Unquantized `f32` Effect Colors (`6-#13`)

**Goal:** Prevent shader-variant key collisions for `Power(a) -> Power(b)` / `Bt1886(a) -> Bt1886(b)` across all three backends, and carry effect colors unquantized as `EffectColor` (`[f32; 4]`) into GLES, Vulkan, and AMDGPU.

**Edit:**
- `src/render/color_pipeline.rs`
- `src/render/vulkan/shaders/texture.frag`
- `src/render/amdgpu/shaders_color.rs`
- `src/render/visual.rs`
- `src/render/blend.rs`
- `src/render/mod.rs`
- `src/drm.rs`
- `src/state.rs`
- `src/output_scale.rs`
- `src/drm/render_planner.rs` (test fixture lines 1021-1042 only)
- `src/render/vulkan/compare.rs` (test fixtures only)
- `src/render/amdgpu/compare_tests.rs` (test fixtures only)

**Contracts:**

1. **Parameter-exact `tf_differs: bool` on `TexturePipelineKey` (`6-#11`):**
   - Add `pub tf_differs: bool` to `TexturePipelineKey` (`src/render/color_pipeline.rs:46-54`):
     - `identity()` sets `tf_differs: false`.
     - `from_color(color, blend)` sets `tf_differs: color.is_some_and(|c| c.src_tf != c.dst_tf)`.
     - **Defensive dual check** (safe even for manually constructed keys that mutate `src_tf`/`dst_tf` without setting `tf_differs`!):
       - `selects_current_shader(self)` checks `self.src_tf == self.dst_tf && !self.tf_differs && !self.has_matrix && self.alpha_mode == 0 && self.yuv_mode == 0 && !self.tonemap`.
       - `gles_fragment_source_for(key)` computes `needs_color = key.src_tf != key.dst_tf || key.tf_differs || key.has_matrix || key.alpha_mode != 0 || key.tonemap`.
       - Vulkan specialization constants (`color_pipeline.rs:28-33, 106-119` & `texture.frag:50-57`): add `pub const SPEC_TF_DIFFERS: u32 = 6;` (`layout(constant_id = 6) const int TF_DIFFERS = 0;`) and `const int NEEDS_COLOR_PATH = (SRC_TF != DST_TF || TF_DIFFERS != 0 || HAS_MATRIX != 0 || ALPHA_MODE != 0 || TONEMAP != 0) ? 1 : 0;`.
       - AMDGPU (`src/render/amdgpu/shaders_color.rs:29-55, 730-733`): add `pub tf_differs: bool` to `ColorShaderKey`, copy from `TexturePipelineKey::tf_differs`, and compute `let needs_color_path = key.src_tf != key.dst_tf || key.tf_differs || key.has_matrix || key.alpha_mode != 0 || key.tonemap;`.
     - `TexturePipelineKey::is_admitted` admits both `tf_differs = false` and `tf_differs = true`, and update existing tests:
       - `texture_pipeline_keys_span_a_finite_set` (`color_pipeline.rs:366-431`): iterate `tf_differs` in `[false, true]` -> expected finite count `2 * 2 * 2 * 2 * 3 * 3 * 11 * 11`.
       - `a_color_key_prepends_defines_and_the_shared_snippet` (`color_pipeline.rs:323-333`): update expected `specialization_constants()` vec to include `(SPEC_TF_DIFFERS, ...)`.
       - `src/render/amdgpu/shaders_color.rs:872, 882, 906, 918, 932, 945, 957, 1028`: add `tf_differs` to every `ColorShaderKey` literal.

2. **Unquantized `EffectColor` (`6-#13`):**
   - In `src/render/visual.rs` (re-exported in `src/render/mod.rs`):
     ```rust
     /// Unquantized RGBA color in `[0.0, 1.0]` straight-alpha float channels for renderer effects.
     ///
     /// Equality uses canonicalized bit patterns (`-0.0` normalized to `+0.0`) so `EffectElement`
     /// remains `Eq + PartialEq` for scene/effect diffing.
     #[derive(Clone, Copy, Debug)]
     pub struct EffectColor {
         pub r: f32,
         pub g: f32,
         pub b: f32,
         pub a: f32,
     }

     impl EffectColor {
         pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
             Self { r, g, b, a }
         }

         pub fn from_rgba(color: crate::config::RgbaColor) -> Self {
             Self {
                 r: f32::from(color.r) / 255.0,
                 g: f32::from(color.g) / 255.0,
                 b: f32::from(color.b) / 255.0,
                 a: f32::from(color.a) / 255.0,
             }
         }

         pub fn is_opaque(self) -> bool {
             self.a >= 1.0
         }

         fn bits(self) -> [u32; 4] {
             let norm = |v: f32| if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() };
             [norm(self.r), norm(self.g), norm(self.b), norm(self.a)]
         }
     }

     impl From<crate::config::RgbaColor> for EffectColor {
         fn from(color: crate::config::RgbaColor) -> Self {
             Self::from_rgba(color)
         }
     }

     impl PartialEq for EffectColor {
         fn eq(&self, other: &Self) -> bool {
             self.bits() == other.bits()
         }
     }

     impl Eq for EffectColor {}
     ```
   - Update `BorderGradient` (`start_color: EffectColor, end_color: EffectColor`) and `ShadowVisualStyle` (`color: EffectColor`) in `src/render/visual.rs`, and `border_covers_clip_edge` (`border.gradient.start_color.is_opaque() && border.gradient.end_color.is_opaque()`).
   - Update `src/render/blend.rs` (removing the now-unused `config::RgbaColor` import at `blend.rs:12`):
     ```rust
     pub fn premul_color(color: EffectColor, decode: Option<TransferFunction>) -> [f32; 4] {
         let alpha = color.a.clamp(0.0, 1.0);
         let Some(tf) = decode else {
             return [color.r * alpha, color.g * alpha, color.b * alpha, alpha];
         };
         let channel = |v: f32| (tf.decode(f64::from(v)) as f32) * alpha;
         [channel(color.r), channel(color.g), channel(color.b), alpha]
     }

     pub fn shadow_coverage(
         color: EffectColor,
         coverage: u8,
         decode: Option<TransferFunction>,
     ) -> [f32; 4] {
         let color = premul_color(color, decode);
         let coverage = f32::from(coverage) / 255.0;
         [color[0] * coverage, color[1] * coverage, color[2] * coverage, color[3] * coverage]
     }
     ```
   - Update `map_config_color` -> `map_effect_color(color: EffectColor, transform: ColorTransform) -> EffectColor` in `src/drm.rs:12290`:
     ```rust
     fn map_effect_color(color: EffectColor, transform: ColorTransform) -> EffectColor {
         let mapped = transform.map_rgb([
             f64::from(color.r),
             f64::from(color.g),
             f64::from(color.b),
         ]);
         EffectColor::new(
             mapped[0].clamp(0.0, 1.0) as f32,
             mapped[1].clamp(0.0, 1.0) as f32,
             mapped[2].clamp(0.0, 1.0) as f32,
             color.a,
         )
     }
     ```
     (No 8-bit `u8` round-trip!)
   - Update callers and test fixtures across `drm.rs` (including `drm.rs:14634, 15143-15144` updating `map_config_color` -> `map_effect_color`), `state.rs` (production `:3822-3842` AND border color assertions at `:6377, 6383, 6384, 6394, 6402, 6403`), `output_scale.rs:304`, `render_planner.rs:1021-1042`, `vulkan/compare.rs`, and `amdgpu/compare_tests.rs` to pass `EffectColor` (using `.into()` from `RgbaColor`). (GLES, Vulkan, and AMDGPU renderer code pass `gradient.start_color`/`end_color`/`style.color` straight into `premul_color`/`shadow_coverage`, so no renderer source files need edits in M6a-P3.)

**Steps:**
1. Add `tf_differs: bool` to `TexturePipelineKey`, Vulkan `SPEC_TF_DIFFERS`, `texture.frag`, and AMDGPU `ColorShaderKey` / `shaders_color.rs` (and update `color_pipeline.rs` + `shaders_color.rs` tests).
2. Add `EffectColor` in `src/render/visual.rs` (re-export in `src/render/mod.rs`), update `BorderGradient`, `ShadowVisualStyle`, `premul_color`, `shadow_coverage`, and `map_effect_color`.
3. Update all callers and test fixtures across `drm.rs`, `state.rs` (`3822-3842` and `6377-6403`), `output_scale.rs`, `render_planner.rs`, `vulkan/compare.rs`, and `amdgpu/compare_tests.rs`.

**Tests:**
- `src/render/color_pipeline.rs`:
  - `power_and_bt1886_parameter_changes_do_not_alias_identity_shader`: verifies `ColorTransform::transfer(TransferFunction::Power(2.2), TransferFunction::Power(2.4))` and `Bt1886 { lb_over_lw: 0.0 } -> Bt1886 { lb_over_lw: 0.01 }` produce `tf_differs == true`, `selects_current_shader() == false`, and GLES/Vulkan/AMDGPU shader compilation takes `NEEDS_COLOR_PATH == 1`.
- `src/render/blend.rs`:
  - `premul_color_preserves_sub_8bit_float_precision`: verifies `EffectColor::new(0.002, 0.501, 0.999, 0.5)` produces exact unquantized float channels (`0.001, 0.2505, 0.4995, 0.5`) rather than rounding to 1/255 steps.
- `src/drm.rs`:
  - Update `output_encoding_converts_border_and_shadow_and_leaves_surfaces_untagged` to verify float `EffectColor` conversion preserves sub-8-bit precision on PQ HDR outputs.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- color_pipeline blend:: shaders_color visual::tests output_encoding_converts_border`

**Commit:** `Fix parameterized TF shader keys across all backends and pass unquantized f32 effect colors`

---

## Phase M6a-P4: Non-Surface Element Color Conversion (`6-#1`) & Closing Snapshot Capture Fidelity (`2-#8`)

**Goal:** Convert all non-surface elements (named cursors, lock blank, background clear, and closing snapshots) from sRGB gamma 2.2 into the active output's color space, and preserve surface color transforms, alpha mode, YUV, and mapped effect colors when capturing closing snapshots.

**Edit:**
- `src/visual_animation/closing.rs`
- `src/drm.rs`
- `src/state.rs` (test caller of `RetainedClosingSnapshot::new` at line `8245` only)
- `src/udev.rs` (test caller of `RetainedClosingSnapshot::new` at line `1861` only)

**Contracts:**

1. **Named hardware & software cursors (`6-#1`, `src/drm.rs`):**
   - Helper `srgb_output_color(state: &State, output_color: &ImageDescription) -> ColorTransformResult`:
     - Calls `surface_output_color(&state.color_manager.srgb_gamma22(), Some(output_color), RenderIntent::Perceptual)`.
   - In `build_cursor_plane_request` (`src/drm.rs:11088-11132`): for named cursors (`CursorSourceRef::Named`), check `if !srgb_output_color(state, &output_color).is_identity() { return None; }` (declining the hardware cursor plane on non-sRGB/HDR outputs so the software cursor path runs with the color transform — matching `build_surface_cursor_plane_request`; update stale doc comment on `cursor_plane_recipe` at `src/drm.rs:1764`).
   - In `collect_named_cursor_render_item` (`src/drm.rs:10191-10275`, called from `collect_software_cursor_items` which already receives `output_color: &ImageDescription` at `src/drm.rs:10939`):
     - Accept `output_color: &ImageDescription` (non-optional, matching `collect_software_cursor_items`).
     - Compute `let srgb_id = state.color_manager.srgb_gamma22().id();` and `let color = srgb_output_color(state, output_color).transform().map(Rc::new);` BEFORE borrowing `state.drm.get_mut(drm_id)`.
     - Extract a testable helper `named_cursor_scene_item(texture: Rc<dyn Texture>, content_key: crate::cursor::CursorImageContentKey, bounds: RectI, color_description_id: u64, color: Option<Rc<ColorTransform>>) -> SceneItem` (called by `collect_named_cursor_render_item` after texture upload/cache lookup) that sets `state.color_description_id = color_description_id` and `item.color = color`, so headless unit tests can verify named-cursor color attachment without a real `Drm`.

2. **Lock blank (`6-#1`, `src/drm.rs:9774-9872`):**
   - In `collect_protected_scene`, compute `let output_color = output_color_description(state, output_id);` (which returns `Rc<ImageDescription>`, non-optional!) BEFORE calling `lock_blank_item`, and precompute `let srgb_id = state.color_manager.srgb_gamma22().id();` and `let blank_color = srgb_output_color(state, &output_color).transform().map(Rc::new);` BEFORE borrowing `state.drm.get_mut(drm_id)`.
   - Change `lock_blank_item`'s signature to `lock_blank_item(renderer: &mut dyn Renderer, bounds: RectI, red: bool, color_description_id: u64, color: Option<Rc<ColorTransform>>) -> Option<SceneItem>` (called as `lock_blank_item(drm.renderer.as_mut(), ...)` in `collect_protected_scene`, setting `state.color_description_id = color_description_id` and `item.color = color`) so headless unit tests can pass `&mut crate::render::mock::MockRenderer::default()`.

3. **Output background clear color (`6-#1`, `src/drm.rs:4259-4293, 8609-8622, 8788-8800`):**
   - Helper `output_clear_color(effect_color: Option<ColorTransform>) -> [f32; 4]`:
     - Starts from `crate::render::OUTPUT_BACKGROUND`.
     - If `let Some(transform) = effect_color`: maps `[r, g, b]` via `transform.map_rgb(...)` and clamps each channel to `[0.0, 1.0]` as `f32`, keeping `a = 1.0`.
     - Else returns `OUTPUT_BACKGROUND`.
   - Add `clear_color: Option<[f32; 4]>` parameter to `Drm::render_output` (passing `clear_color` into `RenderFrame { clear_color, .. }`).
   - In `DrmOutputModel::render_frame` (`drm.rs:8615` and `8793`), pass `Some(output_clear_color(effect_color))`.

4. **Closing snapshot capture & composite color fidelity (`2-#8` + `6-#1`, `src/visual_animation/closing.rs`, `src/drm.rs`, `src/state.rs`, `src/udev.rs`):**
   - Add `color_description: Rc<crate::color::ImageDescription>` field to `RetainedClosingSnapshot` (and `pub(crate) fn color_description(&self) -> &Rc<crate::color::ImageDescription>`, matching the visibility of all other getters at `closing.rs:223-291`). Pass `color_description` to `RetainedClosingSnapshot::new`, initialize `RetainedClosingSnapshot::test_pending` (`closing.rs:369`) with `crate::color::ColorManager::untagged_srgb_gamma22()`, and update every `RetainedClosingSnapshot::new` test caller (`src/drm.rs:14290, 14349, 14420, 14492`, `src/state.rs:8245`, `src/udev.rs:1861`).
   - Add `color_description: Rc<ImageDescription>`, `render_intent: RenderIntent`, and `representation: ColorRepresentation` to `PlannedClosingSurface` (`src/drm.rs:11176-11186`), copied from `SurfaceRenderState` in `plan_closing_from_peek` (`src/drm.rs:11385-11398`).
   - Capture target color space: capture closing snapshots into `srgb_gamma22` (the 8-bit `RGBA8`/`BGRA8` offscreen target avoids 8-bit PQ banding on HDR displays and preserves cross-output / config-reload portability!):
     - In `closing_capture_elements(plan, uploaded, scale, srgb_gamma22: &ImageDescription)`:
       - For each surface and its uploaded `texture`:
         - Compute `color = surface_output_color(&surface.color_description, Some(srgb_gamma22), surface.render_intent).transform().map(Rc::new)`.
         - Compute `alpha_mode` and `yuv` identically to `scene_item_to_texture_element` (`src/drm.rs:12162-12171`), using `texture.samples_as_opaque()` and `texture.yuv_mode()` (NOT `buffer.format()`, so GLES `EXTERNAL_OES` YUV textures whose `texture.yuv_mode() == 0` do not double-convert!):
           ```rust
           alpha_mode: if texture.samples_as_opaque() {
               0
           } else {
               surface.representation.shader_alpha_mode()
           },
           yuv: (texture.yuv_mode() != 0).then(|| {
               surface.representation.yuv_conversion(texture.yuv_mode() == 2)
           }),
           ```
       - Effect colors in `plan.effects` are already in `srgb_gamma22` (unquantized `EffectColor`), so they match the `srgb_gamma22` capture buffer directly!
     - In `realize_closing_texture`: fetch `let srgb_gamma22 = state.color_manager.srgb_gamma22();` BEFORE `let drm = state.drm.try_get_mut(plan.drm_id)?;` (avoiding borrow conflict on `state`), pass `&srgb_gamma22` into `closing_capture_elements`, and store `Rc::clone(&srgb_gamma22)` on `RetainedClosingSnapshot`.
   - In `append_closing_snapshots` (`src/drm.rs:11754-11820`, called from `render_workspace_content` at `:12481, 12516` which already has `output_color: &ImageDescription` at `:12445`, plus test callers at `src/drm.rs:14307, 14506`):
     - Accept `output_color: &ImageDescription` (non-optional).
     - Compute `color = surface_output_color(snapshot.color_description(), Some(output_color), RenderIntent::Perceptual).transform().map(Rc::new)`.
     - Set `state.color_description_id = snapshot.color_description().id()` and `item.color = color`.

**Steps:**
1. Add `color_description: Rc<ImageDescription>` to `RetainedClosingSnapshot` in `src/visual_animation/closing.rs` (updating `new`, `color_description()`, `test_pending`, and test callers in `src/state.rs:8245` and `src/udev.rs:1861`).
2. Update `build_cursor_plane_request`, `collect_named_cursor_render_item`, `collect_software_cursor_items`, `collect_protected_scene`, `lock_blank_item`, `Drm::render_output`, `render_frame`, `PlannedClosingSurface`, `plan_closing_from_peek`, `closing_capture_elements`, `realize_closing_texture`, `append_closing_snapshots`, and `drm.rs` closing snapshot tests (`14290, 14307, 14349, 14420, 14492, 14506`).

**Tests:**
- `src/drm.rs`:
  - `named_cursor_plane_declined_and_software_cursor_gets_color_transform_on_hdr_output`: on an HDR PQ output (using `seat.test_cache_cursor_icon`), verifies `build_cursor_plane_request` returns `None` for a named cursor while `srgb_output_color(&state, &hdr_output).transform()` + `named_cursor_scene_item(inert_texture(), ...)` produces a `SceneItem` with `item.color.is_some()` and `color_description_id == srgb_gamma22.id()`.
  - `lock_blank_and_output_clear_color_convert_from_srgb_on_hdr_output`: calls `lock_blank_item(&mut MockRenderer::default(), ...)` with `srgb_output_color(&state, &hdr_output).transform().map(Rc::new)` and verifies `item.color.is_some()` and `color_description_id == srgb_gamma22.id()`, and verifies `output_clear_color(Some(transform))` maps `OUTPUT_BACKGROUND` to PQ-encoded values (distinct from raw `40/255`).
  - `closing_capture_elements_preserve_surface_color_alpha_mode_and_yuv`: builds a `PlannedClosingSurface` with an HDR/BT.2020 color description, `AlphaMode::Straight`, and a minimal test `Texture` returning `yuv_mode() -> 1` and `samples_as_opaque() -> false`, verifies `closing_capture_elements` sets `color.is_some()`, non-zero `alpha_mode`, and `yuv.is_some()`, and verifies `append_closing_snapshots` attaches `srgb_gamma22 -> output_color` transform on an HDR output.
- Full suite after M6a-P4: `cargo test` (including all live GLES/Vulkan/AMDGPU GPU tests).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm:: visual_animation::closing state::tests::release_closing udev::tests::finalize_backend_removal`
- Full suite: `cargo test`

**Commit:** `Convert non-surface elements to output color space and preserve color, alpha mode, and YUV in closing captures`
