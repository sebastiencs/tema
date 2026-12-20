# Anti-aliased rounded edges

This plan replaces the hard cutoff (`discard`) on every rounded edge with a
one-pixel coverage fade. It has six phases. Implement them one at a time, in
order, each by a fresh agent. Read the whole document before starting any
phase: later phases use names that earlier phases introduce.

Rules for the implementing agent:

- Do exactly what the phase says. If the code does not match what the phase
  describes (a function is missing, a line is different, a test already
  fails before your change), stop and report. Do not improvise a different
  design.
- Each phase leaves the tree building, with all tests passing, and ends with
  one commit on the current branch (see "Finishing a phase").
- Do not touch files a phase does not name, except where a compiler error
  forces it. The phase then says what to do.

## 0. Background

### 0.1 What is drawn with a hard edge today

Every rounded shape is a yes/no test per pixel. A pixel whose centre is
outside the shape is discarded. There is no partial coverage, so curves are
jagged.

| Shape | GLES shader | Vulkan shader | Rust side |
|---|---|---|---|
| Window content clip (`clip_mode` 1, 2, 3) | `src/shaders/texture_clip.frag` | `src/render/vulkan/shaders/texture.frag` | `TextureMask` in `src/render/recipe.rs` |
| Border ring (outer and inner curve) | `src/shaders/border.frag` | `src/render/vulkan/shaders/border.frag` | `EffectElement::WindowBorder` |
| Shadow cutout (window shape removed from the shadow) | `src/shaders/shadow.frag` | `src/render/vulkan/shaders/shadow.frag` | `EffectElement::WindowShadow` |

The texture shader is also used by:

- `EffectElement::DimOverlay` (mode 1, `RoundedClip`).
- `EffectElement::WindowBlurBackdrop` (mode 2, `FrameRing`).

Those two get the fade automatically once the texture shader has it.

Every shader file has its own copy of `pointInRect`, `roundedCornerDistance`
and `pointInRoundedRect`.

### 0.2 Facts the design relies on (verified)

1. **Units are framebuffer pixels.** Every vertex shader sets
   `v_local_position = a_position * item_size`. The quad is
   `project_box(x, y, width, height)` with the item's pixel size, and
   `a_position` runs 0..1. All rects, radii and item sizes reach the
   renderer in physical pixels, already scaled by the output scale. So one
   unit of `v_local_position` is one framebuffer pixel. Output transforms
   only rotate or flip by multiples of 90°. **The fade width can be a
   constant 1.0. No `fwidth`/`dFdx` is used**, so the GLES shaders need no
   `GL_OES_standard_derivatives`.
2. **Straight edges are pixel-aligned.** All rects are integer `RectI`. Pixel
   centres sit at `n + 0.5`, so on a straight edge the signed distance is
   exactly ±0.5. Coverage `clamp(0.5 - d, 0, 1)` is then exactly 0 or 1.
   **Straight edges render the same as today. Only curves change.**
3. **Clipped surfaces are never treated as opaque.** In `src/drm.rs`
   (`push_scene_items_from_snapshots`, the `inherit_root_clip` branch), a
   surface with a root clip gets `opaque_region` empty and `opaque = false`.
   `render::blend::element_is_opaque` returns false for any masked texture.
   So occlusion culling and the FP16 blend-region split need no change.
4. **Damage needs no change.** The fade only lowers alpha inside each quad.
   It never draws outside a quad's bounds.
5. **Vulkan always blends textures.** `prepare_texture` in
   `src/render/vulkan/draw.rs` builds the pipeline key with `blend = true`.
   **GLES does not.** In `render_texture_elements_to_target`
   (`src/render/gles/pipeline.rs`), blending is enabled only when
   `item.blend || item.alpha < u8::MAX || item.alpha_multiplier < u32::MAX`.
   In production, `scene_item_to_texture_element` (`src/drm.rs`) sets
   `blend: item.state_has_alpha`, which is false for an opaque XRGB window.
   Phase 2 fixes this.
6. **The border is drawn on top of the window.**
   `push_root_surface_effect_elements` (`src/drm.rs`) emits:
   - `WindowBorder` in `FramePhase::OverWindow`.
   - `WindowShadow` and `WindowBlurBackdrop` in `UnderWindow`.
   - `DimOverlay` in `Overlay`.

   The border ring's inner shape is
   `RootSurfaceClip::new(visual_state.content_rect, clip radius, power)`.
   That is the same rect, radius and power as the window's content clip.
   `content_rect` is `DecorationFrameLayout::client_window_rect`, which is
   `CommittedRootGeometry::content_rect_global()`, the rect
   `State::root_surface_window_clip` uses.
7. **Only server-side windows get a border.** In
   `State::root_surface_visual_state`, the border needs
   `has_visible_decoration_ring`, which needs a compositor decoration layout.
   Those windows use `WindowClip::Frame`. Client-side windows use
   `WindowClip::Corners` and have no border.

### 0.3 The coverage math

For a rounded rect `rect = (x, y, w, h)` with corner radius `r` and rounding
power `p`, compute the signed distance `d` (negative inside, positive
outside):

```
halfSize = (w, h) / 2
r        = clamp(r, 0, min(halfSize))
q        = abs(point - (rect.xy + halfSize)) - (halfSize - r)
if r > 0 and q.x > 0 and q.y > 0:          // inside a corner square
    n = (q.x^p + q.y^p)^(1/p)               // same curve as today
    g = (q / n)^(p - 1)                     // gradient of the p-norm
    d = (n - r) / max(length(g), 0.0001)    // ≈ Euclidean distance
else:
    d = max(q.x, q.y) - r                   // straight edges
coverage = clamp(0.5 - d, 0, 1), snapped to exactly 0 below 0.001 and exactly 1 above 0.999
```

This is the same inside/outside decision as today's `pointInRoundedRect`
(`d <= 0` ⇔ inside). Dividing by `length(g)` keeps the fade one pixel wide
for any rounding power; for `p = 2`, `length(g) = 1`. The snap absorbs
float noise in the interpolated `v_local_position`, so straight edges stay
exactly 0/1.

A *grown* coverage evaluates `clamp(0.5 - (d - grow), 0, 1)`: the fade moves
`grow` pixels outward.

## 1. Decisions (answered by the user)

1. **Border seam: grow the window under the border.** When an opaque border
   is drawn over a window, the window's content clip fades 1 px further out
   than the border's inner edge, so the border fully covers the window's
   fade. This needs a new mask variant and a flag carried from the visual
   state to the scene item (phase 5).
2. **Shadow: same shape, faded cutout.** The shadow cutout fades on exactly
   the frame curve. No shadow is drawn under the window or the border. A
   faint lighter fringe at the corners is accepted.
3. **Always on.** No config option.
4. **One commit per phase**, after build and tests pass.

Accepted limitations (do not try to fix them):

- `SurfaceBlurBackdrop` draws client blur rects that are clipped per pixel
  centre on the CPU (`clip_damage_to_window_clip`). Their corners stay
  stepped. They sit under the window and are mostly hidden.
- `DimOverlay` and the blur ring (`WindowBlurBackdrop`) fade on the same
  curve as the shapes next to them. No seam compensation.
- During a close animation the content's grown edge (phase 5) stays grown
  while the border fades. The difference is at most one pixel at the
  corners.

## 2. Finishing a phase

At the end of every phase, in this order:

1. `cargo build`. It must succeed. `build.rs` compiles the Vulkan shaders and,
   from phase 1 on, validates the GLES shaders with `glslangValidator`.
2. `cargo test`. Everything must pass.
   - The GPU tests in `src/render/vulkan/compare.rs` and
     `src/render/gles/smoke.rs` print a `skipping ...` line and return early
     when there is no DRM render node. Check the output with
     `cargo test render:: -- --nocapture 2>&1 | grep -i skipping`.
   - If any GPU test was skipped, the phase is **not verified**. Say so
     explicitly in your report, and still commit.
3. Format only the Rust code you wrote, by hand, matching the surrounding
   style (`rustfmt.toml` uses nightly-only options). Do not run a formatter
   over whole files.
4. `git add` exactly the files the phase changed, then `git commit` with the
   message given in the phase. Do not commit any of the untracked files
   already in the tree (`*_PLAN.md`, `NOTES.txt`, `.cursor*/`, `rustc-ice-*`,
   `src/#*`). This plan file is untracked too; do not commit it.

---

## Phase 1: Shared snippet and include plumbing (no visual change)

Goal: one GLSL file with the coverage functions, included by all six
shaders, validated at build time for both GLSL 450 and GLSL ES 1.00. No
shader calls the new functions yet.

### 1.1 New file `src/render/shaders_common/rounded_rect.glsl`

Exact content:

```glsl
// Rounded-rectangle coverage shared by the GLES and Vulkan shaders.
// Valid as GLSL ES 1.00 and as GLSL 450: no qualifiers, no version-specific
// built-ins. GLES sources get it pasted in by `expand_gles_includes`
// (src/render/shader_source.rs). Vulkan sources get it through shaderc's
// include callback in build.rs.
// Never write the hash-include directive text in this file's comments:
// tests assert that the expanded GLES source contains no such text.
//
// Units are framebuffer pixels: callers pass v_local_position, which is
// a_position * item_size, and every item is drawn 1:1 onto its target. The
// fade is therefore one pixel wide without screen-space derivatives.

// Signed distance from `point` to the edge of the rounded rectangle `rect`
// (x, y, width, height). Negative inside, positive outside. The corner is
// |dx|^p + |dy|^p = radius^p with p = roundingPower, the same curve as
// RootSurfaceClip::contains_point. The radius is clamped to half the shorter
// side, as RootSurfaceClip::new does.
float roundedRectDistance(vec2 point, vec4 rect, float radius, float roundingPower) {
    vec2 halfSize = rect.zw * 0.5;
    float r = clamp(radius, 0.0, min(halfSize.x, halfSize.y));
    vec2 q = abs(point - (rect.xy + halfSize)) - (halfSize - vec2(r));
    if (r > 0.0 && q.x > 0.0 && q.y > 0.0) {
        float p = max(roundingPower, 0.0001);
        float n = pow(pow(q.x, p) + pow(q.y, p), 1.0 / p);
        // Length of the p-norm gradient. It is 1 for a circle (p = 2).
        // Dividing by it turns the norm excess into a Euclidean distance.
        vec2 g = pow(q / n, vec2(p - 1.0));
        return (n - r) / max(length(g), 0.0001);
    }
    return max(q.x, q.y) - r;
}

// Fraction of the pixel centred on `point` that lies inside the rounded
// rectangle grown outward by `grow` pixels. Straight edges are pixel-aligned,
// so their distance is exactly +-0.5; the snap removes interpolation noise
// there and keeps those edges identical to a hard cutoff.
float roundedRectCoverageGrown(
    vec2 point,
    vec4 rect,
    float radius,
    float roundingPower,
    float grow
) {
    float distance = roundedRectDistance(point, rect, radius, roundingPower) - grow;
    float coverage = clamp(0.5 - distance, 0.0, 1.0);
    if (coverage < 0.001) {
        return 0.0;
    }
    if (coverage > 0.999) {
        return 1.0;
    }
    return coverage;
}

float roundedRectCoverage(vec2 point, vec4 rect, float radius, float roundingPower) {
    return roundedRectCoverageGrown(point, rect, radius, roundingPower, 0.0);
}
```

### 1.2 New file `src/render/shader_source.rs`

```rust
//! GLES shader source assembly.
//!
//! GLSL ES 1.00 has no `#include`. GLES shader files write the same
//! `#include "rounded_rect.glsl"` line as the Vulkan files, and this module
//! pastes the shared snippet in its place before compiling.

pub(crate) const ROUNDED_RECT_GLSL: &str = include_str!("shaders_common/rounded_rect.glsl");

const ROUNDED_RECT_INCLUDE: &str = "#include \"rounded_rect.glsl\"";

/// Replace every `#include "rounded_rect.glsl"` line with the snippet.
pub(crate) fn expand_gles_includes(source: &str) -> String {
    source.replace(ROUNDED_RECT_INCLUDE, ROUNDED_RECT_GLSL)
}

#[cfg(test)]
mod tests {
    use super::{expand_gles_includes, ROUNDED_RECT_GLSL};

    #[test]
    fn include_line_is_replaced_by_the_snippet() {
        let source = "precision highp float;\n#include \"rounded_rect.glsl\"\nvoid main() {}\n";
        let expanded = expand_gles_includes(source);
        assert!(!expanded.contains("#include"));
        assert!(expanded.contains("float roundedRectCoverage("));
        assert!(expanded.starts_with("precision highp float;\n"));
        assert!(expanded.ends_with("void main() {}\n"));
        assert_eq!(expanded.matches(ROUNDED_RECT_GLSL).count(), 1);
    }

    #[test]
    fn gles_shader_files_include_the_snippet() {
        for (name, source) in [
            ("texture_clip.frag", include_str!("../shaders/texture_clip.frag")),
            ("border.frag", include_str!("../shaders/border.frag")),
            ("shadow.frag", include_str!("../shaders/shadow.frag")),
        ] {
            assert_eq!(
                source.matches("#include \"rounded_rect.glsl\"").count(),
                1,
                "{name} must include rounded_rect.glsl once"
            );
        }
    }
}
```

Register it in `src/render/mod.rs`, after `mod factory;`:

```rust
mod shader_source;
```

### 1.3 Add the include line to the six shaders

Insert the single line `#include "rounded_rect.glsl"` at these exact places.
Change nothing else in these files in this phase.

| File | Insert after |
|---|---|
| `src/shaders/texture_clip.frag` | the `#endif` that closes the `#if YUV_MODE` uniform block (the line right before `bool pointInRect(`) |
| `src/shaders/border.frag` | `uniform float u_alpha;` (the line right before `bool pointInRect(`) |
| `src/shaders/shadow.frag` | the last `uniform` line (the line right before `bool pointInRect(`) |
| `src/render/vulkan/shaders/texture.frag` | `#include "color.glsl"` |
| `src/render/vulkan/shaders/border.frag` | `} draw;` (the line right before `bool pointInRect(`) |
| `src/render/vulkan/shaders/shadow.frag` | `} draw;` (the line right before `bool pointInRect(`) |

Before you edit `src/shaders/shadow.frag`, read its first 15 lines to find
the last `uniform` line.

### 1.4 Expand the include on the GLES side

1. `src/render/color_pipeline.rs`, function `gles_fragment_source`:
   - The early return becomes
     `return crate::render::shader_source::expand_gles_includes(TEXTURE_CLIP_FRAG);`
   - The final `source` (after the `push_str` of the stripped
     `TEXTURE_CLIP_FRAG`) is returned as
     `crate::render::shader_source::expand_gles_includes(&source)`.
2. `src/render/gles/pipeline.rs`:
   - `create_border_program`: replace
     `let fragment_source = include_str!("../../shaders/border.frag");`
     with
     `let fragment_source = crate::render::shader_source::expand_gles_includes(include_str!("../../shaders/border.frag"));`.
     Pass `&fragment_source` to `compile_shader`.
   - `create_shadow_program`: the same for `shadow.frag`.

`create_texture_program_from` already receives the output of
`gles_fragment_source`. Do not change it.

### 1.5 Update the existing source-equality tests in `src/render/color_pipeline.rs`

- `identity_key_compiles_the_current_fragment_shader`: replace
  `assert_eq!(source, include_str!("../shaders/texture_clip.frag"));` with
  ```rust
  assert_eq!(
      source,
      crate::render::shader_source::expand_gles_includes(include_str!(
          "../shaders/texture_clip.frag"
      ))
  );
  assert!(source.contains("float roundedRectCoverage("));
  assert!(!source.contains("#include"));
  ```
- The test near line 420 that does
  `assert_eq!(gles_fragment_source(key), include_str!("../shaders/texture_clip.frag"));`:
  wrap the right-hand side in `crate::render::shader_source::expand_gles_includes(...)`
  the same way.
- `a_color_key_prepends_defines_and_the_shared_snippet`: add
  `assert!(source.contains("float roundedRectCoverage("));` and
  `assert!(!source.contains("#include"));`.

### 1.6 Build-time validation in `build.rs`

1. In `main`, after the existing `rerun-if-changed` lines, add:
   ```rust
   println!("cargo:rerun-if-changed=src/render/shaders_common/rounded_rect.glsl");
   println!("cargo:rerun-if-changed=src/shaders/border.frag");
   println!("cargo:rerun-if-changed=src/shaders/shadow.frag");
   ```
2. In `verify_color_snippet`, after the call to `verify_es_snippet();`, add a
   call `verify_gles_shaders();`.
3. Add this function after `verify_es_snippet`:
   ```rust
   /// Validates the GLES fragment shaders as GLSL ES 1.00, with the shared
   /// snippet pasted in the way `render::shader_source::expand_gles_includes`
   /// does it at runtime.
   fn verify_gles_shaders() {
       let snippet = fs::read_to_string("src/render/shaders_common/rounded_rect.glsl")
           .expect("read rounded_rect.glsl");
       let color = fs::read_to_string("src/render/shaders_common/color.glsl")
           .expect("read color.glsl");
       let expand = |source: &str| source.replace("#include \"rounded_rect.glsl\"", &snippet);
       let read = |path: &str| {
           fs::read_to_string(path).unwrap_or_else(|error| panic!("read {path}: {error}"))
       };
       let texture = read("src/shaders/texture_clip.frag");
       let texture_body = texture.strip_prefix("precision highp float;\n").unwrap_or(&texture);
       let color_texture = format!(
           "precision highp float;\n#define SRC_TF 2\n#define DST_TF 2\n#define HAS_MATRIX 0\n#define ALPHA_MODE 0\n#define YUV_MODE 0\n#define TONEMAP 0\n#define NEEDS_COLOR_PATH 1\n#define COLOR_LOOSE_UNIFORMS 1\n{color}{texture_body}"
       );
       let sources = [
           ("texture_clip.es.frag", expand(&texture)),
           ("texture_clip_color.es.frag", expand(&color_texture)),
           ("border.es.frag", expand(&read("src/shaders/border.frag"))),
           ("shadow.es.frag", expand(&read("src/shaders/shadow.frag"))),
       ];
       let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
       for (name, source) in sources {
           let path = out_dir.join(name);
           fs::write(&path, format!("#version 100\n{source}"))
               .unwrap_or_else(|error| panic!("write {name}: {error}"));
           let output = Command::new("glslangValidator")
               .args(["-S", "frag", "--glsl-version", "100"])
               .arg(&path)
               .output()
               .expect("run glslangValidator for the GLES shaders");
           if !output.status.success() {
               panic!(
                   "compile {name}:\n{}{}",
                   String::from_utf8_lossy(&output.stdout),
                   String::from_utf8_lossy(&output.stderr)
               );
           }
       }
   }
   ```
   If `glslangValidator` rejects the `#version 100` line together with
   `--glsl-version 100`, do what `verify_es_snippet` does: it prepends
   `#version 100` and passes the same arguments. If that still fails, stop
   and report the exact error.

### 1.7 Acceptance

- `cargo build` succeeds. A typo in `rounded_rect.glsl` must fail the
  build. Check this once by adding a stray `x` to the file, running
  `cargo build`, and reverting.
- `cargo test` passes, including the two new tests in
  `render::shader_source`.
- No rendered pixel changes. No shader calls the new functions yet.

Commit message: `Share a rounded-rect coverage snippet between the GLES and Vulkan shaders.`

---

## Phase 2: Fade the texture clip (window corners, dim overlay, blur ring)

Goal: clip modes 1, 2 and 3 use coverage instead of `discard`, on both
backends. GLES enables blending for masked textures.

### 2.1 `src/shaders/texture_clip.frag`

1. Delete the functions `roundedCornerDistance`, `maybeDiscardRoundedCorner`,
   `pointInRoundedRect` and `discardOutsideRoundedRect`. Keep `pointInRect`.
2. In `main`, replace everything from `vec2 point = v_local_position;`
   through the closing `}` of the `if (u_clip_mode == 3) { ... } else if ...`
   chain with:
   ```glsl
       vec2 point = v_local_position;
       float coverage = 1.0;
       if (u_clip_mode == 3) {
           // Corner-only rounding: keep pixels outside the window box so that
           // client-drawn CSD shadows survive; fade only pixels inside the
           // box near a rounded corner.
           if (pointInRect(point, u_clip_outer_rect)) {
               coverage = roundedRectCoverage(
                   point,
                   u_clip_outer_rect,
                   u_clip_outer_corner_radius,
                   u_clip_outer_rounding_power
               );
           }
       } else if (u_clip_mode != 0) {
           coverage = roundedRectCoverage(
               point,
               u_clip_outer_rect,
               u_clip_outer_corner_radius,
               u_clip_outer_rounding_power
           );
           if (u_clip_mode == 2) {
               coverage *= 1.0 - roundedRectCoverage(
                   point,
                   u_clip_inner_rect,
                   u_clip_inner_corner_radius,
                   u_clip_inner_rounding_power
               );
           }
       }
       if (coverage <= 0.0) {
           discard;
       }
   ```
3. Replace the line `color *= u_alpha;` with `color *= u_alpha * coverage;`.
   The colour is premultiplied, so all four channels scale.

### 2.2 `src/render/vulkan/shaders/texture.frag`

Make the same change, using the Vulkan names:

- `draw.clip_mode`, `draw.outer_rect`, `draw.outer_radius`, `draw.outer_power`
- `draw.inner_rect`, `draw.inner_radius`, `draw.inner_power`

Delete `roundedCornerDistance` and `pointInRoundedRect`, and keep
`pointInRect`. Replace `color *= draw.alpha;` with
`color *= draw.alpha * coverage;`. The first-line comment ("Clip tests follow
src/shaders/texture_clip.frag ...") stays.

### 2.3 GLES blending for masked textures

In `src/render/gles/pipeline.rs`, function
`render_texture_elements_to_target`, change the condition
```rust
if item.blend || item.alpha < u8::MAX || item.alpha_multiplier < u32::MAX {
```
to
```rust
// A rounded mask fades its edge pixels, so even an opaque texture blends.
if item.blend
    || item.alpha < u8::MAX
    || item.alpha_multiplier < u32::MAX
    || !matches!(item.mask, RenderItemMask::None)
{
```
`RenderItemMask` is already imported in that file.

### 2.4 Tests

**`src/render/gles/pipeline.rs`, test
`texture_and_border_shaders_use_rounded_inner_cutouts_without_texture_dim`:**
replace
`assert!(texture_source.contains("pointInRoundedRect(point, u_clip_inner_rect"));`
with
`assert!(texture_source.contains("roundedRectCoverage(\n                point,\n                u_clip_inner_rect"));`.
If your formatting of the GLSL call differs, assert instead on the two
substrings `"roundedRectCoverage("` and `"u_clip_inner_rect,"`, as two
separate `contains` checks. Leave the border assertions alone in this phase.

**`src/render/vulkan/compare.rs`, test `vulkan_matches_gles_textured_quads`.**
The values below come from the math in 0.3. Byte order is the test's own
(`green = [0, 255, 0, 255]`).

1. Rounded clip `(0, 0, 4, 4)`, radius 8, clamped to 2:
   - Replace `assert_eq!(&gles_round[..4], &[0, 0, 0, 0]);` with
     `assert_close(pixel(&gles_round, 4, 0, 0), &[0, 97, 0, 97], 1);`.
     Pixel (0, 0): `d = 0.1213`, coverage 0.3787, 96.6 → 97.
   - Add `assert_close(pixel(&gles_round, 4, 1, 0), &[0, 234, 0, 234], 1);`.
     Pixel (1, 0): `d = -0.4189`, coverage 0.9189, 234.3 → 234.
   - Keep the `8 * 4 + 8` green assertion and the `assert_close` against
     Vulkan.
2. Corner clip `(2, 2, 4, 4)`, radius 8, clamped to 2:
   - Replace
     `assert_eq!(&gles_corner[(2 * 4 + 2) * 4..(2 * 4 + 2) * 4 + 4], &[0, 0, 0, 0]);`
     with `assert_close(pixel(&gles_corner, 4, 2, 2), &[0, 97, 0, 97], 1);`.
     It is the same geometry as point 1, shifted by (2, 2).
   - Keep the other assertions.
3. Update the comment above the corner clip: "pixels inside the box that fall
   outside the rounded corner are discarded" becomes "pixels inside the box
   near the rounded corner fade with their coverage".

Test `vulkan_matches_gles_frame_ring_opacity_and_upright_output`: no change.
Its asserted pixels sit on straight parts or deep inside, so their values do
not change.

### 2.5 Acceptance

- Build and all tests pass. The two compare tests run, and were not skipped.
- The shaders contain no `pointInRoundedRect` anywhere:
  `grep -rn pointInRoundedRect src/shaders/texture_clip.frag src/render/vulkan/shaders/texture.frag`
  prints nothing.

Commit message: `Fade rounded texture clips by pixel coverage instead of discarding.`

---

## Phase 3: Fade the border ring

### 3.1 `src/shaders/border.frag`

1. Delete `pointInRect`, `roundedCornerDistance`, `maybeDiscardRoundedCorner`,
   `pointInRoundedRect` and `discardOutsideRoundedRect`.
2. Replace the whole `main` with:
   ```glsl
   void main() {
       float outerCoverage = roundedRectCoverage(
           v_local_position,
           u_outer_rect,
           u_outer_corner_radius,
           u_outer_rounding_power
       );
       float innerCoverage = roundedRectCoverage(
           v_local_position,
           u_inner_rect,
           u_inner_corner_radius,
           u_inner_rounding_power
       );
       float coverage = outerCoverage * (1.0 - innerCoverage);
       if (coverage <= 0.0) {
           discard;
       }
       vec2 normalized = (v_local_position / max(u_item_size, vec2(1.0, 1.0))) - vec2(0.5, 0.5);
       float angle = radians(u_gradient_angle_degrees);
       vec2 direction = vec2(cos(angle), sin(angle));
       float progress = clamp(dot(normalized, direction) + 0.5, 0.0, 1.0);
       gl_FragColor = mix(u_gradient_start, u_gradient_end, progress) * (u_alpha * coverage);
   }
   ```

### 3.2 `src/render/vulkan/shaders/border.frag`

1. Delete `pointInRect`, `roundedCornerDistance` and `pointInRoundedRect`.
2. Replace `main` with the same body as 3.1, using these names:
   - `draw.outer_rect`, `draw.outer_radius`, `draw.outer_power`
   - `draw.inner_rect`, `draw.inner_radius`, `draw.inner_power`
   - `draw.item_size`, `draw.angle`, `draw.alpha`
   - `draw.gradient_start`, `draw.gradient_end`

   Write the result to `out_color`.

### 3.3 Tests

**`src/render/gles/pipeline.rs`, test
`texture_and_border_shaders_use_rounded_inner_cutouts_without_texture_dim`:**
replace
`assert!(border_source.contains("pointInRoundedRect(v_local_position, u_inner_rect"));`
with two checks:
- `assert!(border_source.contains("roundedRectCoverage("));`
- `assert!(border_source.contains("u_inner_rect,"));`

Keep `assert!(!border_source.contains("pointInRect(v_local_position, u_inner_rect)"));`.

**`src/render/vulkan/compare.rs`:** add a new test after
`vulkan_matches_gles_dim_border_and_shadow`:

```rust
#[test]
fn rounded_border_fades_its_outer_and_inner_curves() {
    let Some(mut pair) = pair() else {
        eprintln!("skipping vulkan rounded border: no matching DRM node");
        return;
    };
    let _ = pair.gbm;
    let ring = RoundedRing {
        outer: RootSurfaceClip::new(
            RectI::new(0, 0, 8, 8).expect("outer"),
            4,
            RoundingPower::default(),
        ),
        inner: RootSurfaceClip::new(
            RectI::new(2, 2, 4, 4).expect("inner"),
            2,
            RoundingPower::default(),
        ),
    };
    let border = FrameElement::Effect {
        phase: FramePhase::OverWindow,
        element: EffectElement::WindowBorder {
            ring,
            gradient: BorderGradient {
                start_color: RgbaColor::new(255, 255, 255, 255),
                end_color: RgbaColor::new(255, 255, 255, 255),
                angle_degrees: 0,
            },
            alpha: u8::MAX,
        },
    };
    let gles = paint_elements(&mut *pair.gl, vec![border.clone()], 8, 8);
    // Outside the outer curve: d = 0.95.
    assert_eq!(pixel(&gles, 8, 0, 0), &[0, 0, 0, 0]);
    // Outer curve: d = -0.46, coverage 0.96.
    assert_close(pixel(&gles, 8, 1, 1), &[246, 246, 246, 246], 1);
    // Inner curve: the inner coverage is 0.38, so the ring keeps 0.62.
    assert_close(pixel(&gles, 8, 2, 2), &[158, 158, 158, 158], 1);
    // Inside the inner rect.
    assert_eq!(pixel(&gles, 8, 4, 4), &[0, 0, 0, 0]);
    assert_close(&gles, &paint_elements(&mut *pair.vulkan, vec![border], 8, 8), 1);
}
```

All the names this test uses are already imported in `compare.rs`:
`RoundedRing`, `RootSurfaceClip`, `RoundingPower`, `BorderGradient`,
`RgbaColor`, `EffectElement`, `FramePhase`, `FrameElement`. If one is
missing, add it to the existing `use` block at the top of the file.

The existing border test (`hard_ring`, radius 0) must keep passing
unchanged. Its pixels are on straight edges.

### 3.4 Acceptance

Build and all tests pass. The compare tests were not skipped.

Commit message: `Fade the window border's rounded curves by pixel coverage.`

---

## Phase 4: Fade the shadow cutout

The shadow keeps its falloff (`shadowDistance`, unchanged). Only the cutout
(the window shape removed from under the frame) changes from a hard discard
to `1 - coverage`.

### 4.1 `src/shaders/shadow.frag`

1. Delete `pointInRect` and `pointInRoundedRect`. Keep
   `roundedCornerDistance` and `shadowDistance` exactly as they are.
2. Replace `main` with:
   ```glsl
   void main() {
       float radius = min(u_corner_radius, min(u_inner_rect.z, u_inner_rect.w) * 0.5);
       float roundingPower = max(u_rounding_power, 0.0001);
       float windowCoverage =
           roundedRectCoverage(v_local_position, u_inner_rect, radius, roundingPower);
       if (windowCoverage >= 1.0) {
           discard;
       }
       float distanceToWindow = shadowDistance(v_local_position, u_inner_rect, radius, roundingPower);
       if (distanceToWindow >= u_shadow_range) {
           discard;
       }
       float alpha = pow(max(1.0 - (distanceToWindow / u_shadow_range), 0.0), u_shadow_power);
       gl_FragColor = u_shadow_color * (alpha * (1.0 - windowCoverage));
   }
   ```

### 4.2 `src/render/vulkan/shaders/shadow.frag`

The same change with the Vulkan names: `draw.corner_radius`,
`draw.rounding_power`, `draw.inner_rect`, `draw.shadow_range`,
`draw.shadow_power` and `draw.shadow_color`. Write to `out_color`. Delete
`pointInRect` and `pointInRoundedRect`. Keep `roundedCornerDistance` and
`shadowDistance`.

### 4.3 Tests

Add to `src/render/vulkan/compare.rs`, after the test from phase 3:

```rust
#[test]
fn rounded_shadow_fades_its_cutout() {
    let Some(mut pair) = pair() else {
        eprintln!("skipping vulkan rounded shadow: no matching DRM node");
        return;
    };
    let _ = pair.gbm;
    let shadow = FrameElement::Effect {
        phase: FramePhase::UnderWindow,
        element: EffectElement::WindowShadow {
            clip: RootSurfaceClip::new(
                RectI::new(2, 2, 4, 4).expect("shadow"),
                2,
                RoundingPower::default(),
            ),
            style: ShadowVisualStyle {
                radius: 2,
                offset_x: 0,
                offset_y: 0,
                color: RgbaColor::new(0, 0, 0, 255),
                power: ShadowPower::default(),
            },
            alpha: u8::MAX,
        },
    };
    let gles = paint_elements(&mut *pair.gl, vec![shadow.clone()], 8, 8);
    // Window corner pixel: falloff 0.882 times (1 - 0.379) uncovered.
    assert_close(pixel(&gles, 8, 2, 2), &[0, 0, 0, 140], 2);
    // Mostly covered by the window: (1 - 0.919) remains.
    assert_close(pixel(&gles, 8, 2, 3), &[0, 0, 0, 21], 2);
    // Fully inside the window.
    assert_eq!(pixel(&gles, 8, 3, 3), &[0, 0, 0, 0]);
    assert_close(&gles, &paint_elements(&mut *pair.vulkan, vec![shadow], 8, 8), 2);
}
```

Where the numbers come from:

- The shadow bounds are `(0, 0, 8, 8)` and the local inner rect is
  `(2, 2, 4, 4)` with radius 2.
- Pixel (2, 2): window coverage 0.3787. `shadowDistance` is 0.1213, so the
  falloff is `(1 - 0.1213/2)^2 = 0.8824`.
  `0.8824 × 0.6213 × 255 = 139.8` → 140.
- Pixel (2, 3): window coverage 0.9189. `shadowDistance` is 0, so the
  falloff is 1. `0.0811 × 255 = 20.7` → 21.

If either value is off by more than 2, stop and report the measured bytes.
Do not just change the expectations.

### 4.4 Acceptance

Build and all tests pass, including the existing radius-0 shadow comparison
in `vulkan_matches_gles_dim_border_and_shadow`. The compare tests were not
skipped.

Commit message: `Fade the shadow cutout around rounded windows by pixel coverage.`

---

## Phase 5: Grow the window's fade under an opaque border

Problem: the border is drawn over the window, and both fade on the same
inner curve. At an edge pixel with window coverage `c`, a fraction
`c × (1 - c)` of whatever is behind the window leaks through, up to 25%.

Fix: when an opaque border covers the window edge, the window's clip fades
1 px further out (`grow = 1`), still bounded by the content rect. Wherever
the border's inner coverage is below 1, the window's coverage is then
exactly 1. A new texture clip mode 4 carries this.

### 5.1 Shader: clip mode 4

In **both** `src/shaders/texture_clip.frag` and
`src/render/vulkan/shaders/texture.frag`, change the branch added in phase 2.

Before:
```glsl
    } else if (u_clip_mode != 0) {
        coverage = roundedRectCoverage(
            point,
            u_clip_outer_rect,
            u_clip_outer_corner_radius,
            u_clip_outer_rounding_power
        );
```
After:
```glsl
    } else if (u_clip_mode == 4) {
        // Frame clip under an opaque border: fade 1px further out, so the
        // border's inner fade always sits over fully covered window pixels.
        // The exact box still bounds it.
        if (pointInRect(point, u_clip_outer_rect)) {
            coverage = roundedRectCoverageGrown(
                point,
                u_clip_outer_rect,
                u_clip_outer_corner_radius,
                u_clip_outer_rounding_power,
                1.0
            );
        } else {
            coverage = 0.0;
        }
    } else if (u_clip_mode != 0) {
        coverage = roundedRectCoverage(
            point,
            u_clip_outer_rect,
            u_clip_outer_corner_radius,
            u_clip_outer_rounding_power
        );
```

In the Vulkan file, use `draw.clip_mode`, `draw.outer_rect`,
`draw.outer_radius` and `draw.outer_power`. Mode 4 must come before the
`!= 0` branch.

### 5.2 New mask variant

1. `src/render/recipe.rs`, `enum TextureMask`: add, after `RoundedClip`:
   ```rust
   /// Like `RoundedClip`, but an opaque border is drawn over this edge. The
   /// shader fades the corner 1px further out (clip mode 4).
   RoundedClipUnderBorder { clip: RootSurfaceClip },
   ```
2. `src/drm.rs`, `enum SceneItemMask` (around line 683): add the same
   variant after `RoundedClip`:
   ```rust
   RoundedClipUnderBorder { clip: RootSurfaceClip },
   ```
3. Run `cargo build`. For every non-exhaustive `match` error on
   `TextureMask` or `SceneItemMask`, handle the new variant **exactly like
   `RoundedClip`**. Where an or-pattern exists, such as
   `SceneItemMask::RoundedClip { clip } | SceneItemMask::CornerRoundedClip { clip }`
   in `translate_scene_item_mask` and `scale_scene_item_mask`, add
   `| SceneItemMask::RoundedClipUnderBorder { clip }` to it. These known
   sites need a real arm, not only an or-pattern:
   - `src/drm.rs`, `scene_item_to_texture_element`:
     `SceneItemMask::RoundedClipUnderBorder { clip } => TextureMask::RoundedClipUnderBorder { clip: localize_clip(clip, item.state.bounds) }`.
   - `src/render/vulkan/draw.rs`, `clip_uniforms`: a copy of the
     `RoundedClip` arm with `mode: 4`.
   - `src/render/gles/pipeline.rs`, the `match &item.mask` in
     `render_texture_elements_to_target`: a copy of the
     `RenderItemMask::RoundedClip { clip }` arm with
     `gl::Uniform1i(program.clip_mode_location, 4);`.

   `matches!(..., TextureMask::None)` and `matches!(..., RenderItemMask::None)`
   checks need no change.

### 5.3 Decide when the edge is under the border

In `src/render/visual.rs`, inside `impl RootSurfaceVisualState`, add:

```rust
/// True when an opaque border is drawn over the edge of the client clip.
///
/// The ring's inner shape is the content clip's shape
/// (`push_root_surface_effect_elements`), so the clip can fade 1px further
/// out and stay hidden under the border.
pub fn border_covers_clip_edge(self) -> bool {
    let Some(WindowClip::Frame(clip)) = self.clip else {
        return false;
    };
    let Some(border) = self.border else {
        return false;
    };
    self.border_alpha == u8::MAX
        && border.gradient.start_color.a == u8::MAX
        && border.gradient.end_color.a == u8::MAX
        && clip.outer_rect == self.content_rect
}
```

### 5.4 Carry the flag to the scene items (`src/drm.rs`)

1. `push_scene_items_from_snapshots`: add a parameter
   `root_clip_under_border: bool` directly after `root_clip: Option<WindowClip>`.
   In its body, where `mask` is built from `root_clip`, replace
   ```rust
   WindowClip::Frame(clip) => SceneItemMask::RoundedClip { clip },
   ```
   with
   ```rust
   WindowClip::Frame(clip) if root_clip_under_border => {
       SceneItemMask::RoundedClipUnderBorder { clip }
   }
   WindowClip::Frame(clip) => SceneItemMask::RoundedClip { clip },
   ```
2. Update every caller. Find them with
   `grep -n "push_scene_items_from_snapshots(" src/drm.rs`; there are six
   besides the definition.
   - The caller that passes `item.visual.and_then(|visual| visual.clip)`
     (around line 6349): pass
     `item.visual.is_some_and(|visual| visual.border_covers_clip_edge())`.
   - The caller in the composed-entry path that passes `root_clip` (around
     line 9904, where `let root_clip = visual_state.and_then(|visual| visual.clip);`):
     pass `visual_state.is_some_and(|visual| visual.border_covers_clip_edge())`.
   - Every caller that passes `None` for `root_clip`: pass `false`.
3. `ClosingCapturePlan` (around line 8530): add the field
   `pub root_clip_under_border: bool,` after `pub root_clip: Option<WindowClip>,`.
   - Where the plan is built (around line 8717, next to
     `let root_clip = visual.and_then(|visual| visual.clip);`), add
     `let root_clip_under_border = visual.is_some_and(|visual| visual.border_covers_clip_edge());`
     and set the field.
   - In the function that turns the plan into `FrameElement`s (around line
     9009, `let mask = if surface.inherit_root_clip { plan.root_clip ... }`),
     change the inner match so that `WindowClip::Frame(_)` yields
     `TextureMask::RoundedClipUnderBorder { clip: localize_clip(clip, bounds) }`
     when `plan.root_clip_under_border` is true, and `TextureMask::RoundedClip`
     otherwise.
   - If a test or another place builds a `ClosingCapturePlan` literal, the
     compiler will say so. Add `root_clip_under_border: false` there.

`visual` and `visual_state` above are `Option<RootSurfaceVisualState>`, which
is `Copy`. If one of them turns out to be a reference or a different type,
stop and report.

### 5.5 Tests

1. `src/render/visual.rs` tests: add
   `border_covers_clip_edge_needs_an_opaque_border_over_a_frame_clip`.
   - Build a `RootSurfaceVisualState` like the one in
     `placed_frame_keeps_border_thickness_and_corner_radius`, with
     `content_rect = (4, 6, 92, 70)` and
     `clip = Some(WindowClip::Frame(RootSurfaceClip::new(content_rect, 12, RoundingPower::DEFAULT)))`.
   - Set `border: Some(BorderVisualStyle { gradient: BorderGradient { start_color: RgbaColor::new(1, 2, 3, 255), end_color: RgbaColor::new(4, 5, 6, 255), angle_degrees: 0 } })`
     and `border_alpha: u8::MAX`.
   - Assert:
     - It returns true.
     - It returns false with `border_alpha = 200`.
     - It returns false with `end_color` alpha 128.
     - It returns false with `border: None`.
     - It returns false with `clip` changed to `WindowClip::Corners(..)` of
       the same clip.
     - It returns false with `content_rect` changed to `(5, 6, 92, 70)`.
   - Import `BorderGradient` and `BorderVisualStyle` from `super` in the
     tests' `use` block if needed.
2. `src/drm.rs` tests: copy
   `scene_items_to_texture_elements_map_root_clip_to_local_coordinates` into
   a new test,
   `scene_items_to_texture_elements_keep_the_under_border_clip`. Use
   `SceneItemMask::RoundedClipUnderBorder { clip }` for both `state.mask`
   and `mask`. Expect
   `crate::render::gles::RenderItemMask::RoundedClipUnderBorder { clip: <the same localized clip> }`.
3. `src/render/vulkan/compare.rs`: add

   ```rust
   #[test]
   fn under_border_clip_fades_one_pixel_further_out_inside_the_box() {
       let Some(mut pair) = pair() else {
           eprintln!("skipping vulkan under-border clip: no matching DRM node");
           return;
       };
       let _ = pair.gbm;
       let green = [0, 255, 0, 255];
       let bytes = solid(green, 8, 8);
       let gl_texture = shm(&mut *pair.gl, &bytes, 8, 8);
       let vk_texture = shm(&mut *pair.vulkan, &bytes, 8, 8);
       let clip = RootSurfaceClip::new(
           RectI::new(1, 1, 6, 6).expect("clip"),
           3,
           RoundingPower::default(),
       );
       let plain = TextureMask::RoundedClip { clip };
       let grown = TextureMask::RoundedClipUnderBorder { clip };
       let gles_plain = paint(&mut *pair.gl, element(gl_texture.clone(), 0, 0, 8, 8, u8::MAX, plain), 8, 8);
       let gles_grown = paint(&mut *pair.gl, element(gl_texture, 0, 0, 8, 8, u8::MAX, grown.clone()), 8, 8);
       let vulkan_grown = paint(&mut *pair.vulkan, element(vk_texture, 0, 0, 8, 8, u8::MAX, grown), 8, 8);
       // (1, 1): d = 0.54. The plain clip drops it; the grown clip keeps 0.96.
       assert_eq!(pixel(&gles_plain, 8, 1, 1), &[0, 0, 0, 0]);
       assert_close(pixel(&gles_grown, 8, 1, 1), &[0, 246, 0, 246], 1);
       // (0, 3) is outside the box. The grown fade must not leak there.
       assert_eq!(pixel(&gles_grown, 8, 0, 3), &[0, 0, 0, 0]);
       assert_close(&gles_grown, &vulkan_grown, 1);
   }
   ```

   `shm(renderer, bytes, width, height)` is the helper already used in
   `vulkan_matches_gles_dim_border_and_shadow`. If its signature differs,
   use the `import_shm` pattern from `vulkan_matches_gles_textured_quads`.

   Where the numbers come from: the clip centre is (4, 4) and `halfSize = 3`.
   - Pixel (1, 1): `q = (2.5, 2.5)`, `n = 3.5355`, `d = 0.5355`. The plain
     coverage is 0. The grown coverage is `1.5 - 0.5355 = 0.9645`, so
     `0.9645 × 255 = 245.9` → 246.
   - Pixel (0, 3): the grown coverage would be 0.96 without the box check.
     The `pointInRect` gate makes it 0.

### 5.6 Acceptance

- Build and all tests pass. The compare tests were not skipped.
- `grep -rn "RoundedClipUnderBorder" src` shows the variant in:
  - `recipe.rs` and `drm.rs` (definition, conversion, translate, scale)
  - `gles/pipeline.rs` and `vulkan/draw.rs` (mode 4)
  - the tests.

Commit message: `Fade server-side window corners one pixel under an opaque border.`

---

## Phase 6: Manual check (no code)

This phase is for the user, or for an agent with a running session. It
changes no code and makes no commit.

1. Config: `decorations.rounding = 20`, `decorations.border.size = 4`, with a
   bright active border, a shadow, and a dark wallpaper. Zoom into a window
   corner (for example with a screenshot and an image viewer at 800%). Check:
   - The outer and inner border curves have intermediate pixels.
   - There is no dark ring between the window content and the border.
   - Straight border edges are one solid colour, with no half-tone row.
2. The same with `decorations.border.size = 0`: window corners are smooth
   against the wallpaper.
3. `decorations.rounding_power = 4.0`: corners are smooth and the fade looks
   as wide as with power 2.
4. An inactive window with `effects.opacity.inactive_alpha` below 255: no
   shadow line shows inside the window edge.
5. Run once with the GLES renderer and once with Vulkan. They should look
   the same.
