# Milestone 2c (`M2c`) Plan — OpenGL ES Rendering, External Textures, Blur & SHM/YUV Correctness

This plan implements **Milestone 2c (`M2c`)** of `RENDER_REVIEW_DESIGN.md` in four cohesive phases covering all OpenGL ES rendering, error handling, external texture (`D14`), blur, and SHM/YUV correctness items (`4-#1`, `4-#3`, `4-#4`, `4-#8`, `4-#9` GLES, `4-#15c/d/e/f/g/h`, `3-#16` GLES, `3-#18` GLES).

## Prerequisites
- Branch `render-review` after Milestone `M2b` (Vulkan padded `SurfaceBlurBackdrop` and `Normal`-transform blur already landed, and `M2a`'s shared `crate::render::{effective_frame_damage, should_full_clear, clipped_element_damage}` already wired into `src/render/gles/pipeline.rs`).
- Baseline checks pass: `cargo fmt -- --check`, `cargo check --bins`, `cargo test`.

## Read first
- `RENDER_REVIEW_DESIGN.md` — Architecture §2, Decision `D14`, and Milestone `M2c`.
- `src/shaders/texture_clip.frag` (lines 1–35), `src/render/color_pipeline.rs` (lines 150–185).
- `src/render/gles/mod.rs` (lines 1–18), `src/render/gles/context.rs` (lines 225–260, 320–340), `src/render/gles/readback.rs` (lines 25–55).
- `src/render/gles/import.rs` (lines 75–95, 175–430), `src/render/gles/resources.rs` (lines 80–215, 255–300), `src/render/gles/offscreen.rs` (lines 1–125).
- `src/render/gles/pipeline.rs` (lines 30–60, 160–340, 390–895, 1020–1240, 1440–1560, 1720–1750, 1840–1960), `src/render/gles/renderer.rs` (lines 45–65, 330–375).
- `src/render/gles/smoke.rs` (lines 650–760), `src/render/vulkan/compare.rs` (lines 840–890).

## What it is, and what it is not
- **What works when done:**
  - Identity textures draw reliably after variant-shader textures in the same batch (`4-#1`): fixed attrib locations (`0`, `1`) bound via `gl::BindAttribLocation` before linking, enabled once per batch and never disabled mid-batch.
  - Zero `assert_eq!(gl::GetError())` aborts and bounded error draining (`drain_gl_errors()`, max 16 iterations) across `context.rs`, `import.rs`, `readback.rs`, `resources.rs`, `offscreen.rs`, and `pipeline.rs` (`4-#3`, `4-#15f`).
  - Luma texture is deleted if chroma `bind_texture_2d` fails (`4-#15c`).
  - `GlTexture` records its `target` (`TEXTURE_2D` or `TEXTURE_EXTERNAL_OES`), binds using that target, and selects `samplerExternalOES` shader variants compiled with `#extension GL_OES_EGL_image_external : require` first (`4-#4`, per `D14`).
  - Legal non-bpp-aligned SHM strides are accepted via row-packing fallback (`3-#18`), odd-dimension NV12/P010 dma-bufs use `div_ceil(2)` chroma sizing (`4-#15e`), and FP16 SHM textures use `GL_LINEAR` filtering (`4-#15g`).
  - `LinearBlendSlot` caches FP16 blend-target unavailability per `(width, height)` so failures log once instead of retrying every frame, and drains any `TexImage2D` GL error (`4-#15d`).
  - GLES blur clamps snapshot bounds to `padded_blur_rect(rect, style) ∩ reference_bounds ∩ target_bounds` for both `WindowBlurBackdrop` (`4-#8`) and `SurfaceBlurBackdrop` (`3-#16`), preserves `Normal` orientation via `FlipY` ping-pong + pass-0 `normalized_texcoord_flip_y()` (`4-#15h`), gates blur allocations on damage, uses format-matched blur scratch targets (`Rgba16f` in linear-blend HDR, `Rgb10A2` with `Rgba8` fallback on 10-bit), and skips effects in the HDR direct pass (`4-#9`).
  - `vulkan/compare.rs::vulkan_matches_gles_region_blur` restores full `assert_close(&gles, &vulkan, 3)` parity across GLES and Vulkan!
- **Out of scope (deferred to later milestones):**
  - GLES EGL sync leak, CPU-blocking `wait_fence`, startup resilience, `OffscreenColorTarget` damage/sync, `device_id`, `bind()` error / `EGL_CONTEXT_LOST`, owning-context-safe `Drop` (`M2d`).
  - GLES blur texture/FBO pooling (`M8b`) and SHM/dmabuf caching (`M8a`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D3 | Fix GLES blur damage gating and correctness before enabling partial damage (`M4a`). |
| D14 | Support `TEXTURE_EXTERNAL_OES` binding and `samplerExternalOES` shader variants rather than dropping external-only modifier advertisement. |

No new user answers are required for `M2c`.

## Versions
No new dependencies are added in `M2c`.

## Dependency Graph

```text
  M2c-P1 (drain_gl_errors, 4-#3, 4-#15c/e/f/g, 3-#18 SHM stride)
     │
     ▼
  M2c-P2 (4-#1 fixed attrib locations + 4-#4 TEXTURE_EXTERNAL_OES & samplerExternalOES)
     │
     ▼
  M2c-P3 (4-#15d LinearBlendSlot + 4-#8 / 3-#16 / 4-#15h / 4-#9 GLES blur & HDR direct pass)
     │
     ▼
  M2c-P4 (restore vulkan_matches_gles_region_blur parity + GLES regression tests)
```

| Phase | Files Edited |
|---|---|
| `M2c-P1` | `src/render/gles/mod.rs`, `src/render/gles/context.rs`, `src/render/gles/import.rs`, `src/render/gles/readback.rs` |
| `M2c-P2` | `src/shaders/texture_clip.frag`, `src/render/color_pipeline.rs`, `src/render/gles/import.rs`, `src/render/gles/offscreen.rs`, `src/render/gles/resources.rs`, `src/render/gles/pipeline.rs` |
| `M2c-P3` | `src/render/gles/resources.rs`, `src/render/gles/offscreen.rs`, `src/render/gles/pipeline.rs`, `src/render/gles/renderer.rs` |
| `M2c-P4` | `src/render/gles/smoke.rs`, `src/render/gles/pipeline.rs`, `src/render/vulkan/compare.rs` |

---

## Phase M2c-P1 — Bounded GL Error Draining, Panic-Free Import, Luma Leak, Odd YUV, FP16 Filter & Legal SHM Strides

**Goal:** Add bounded `drain_gl_errors()`, remove `assert_eq!(gl::GetError())` in dma-buf import (`4-#3`, `4-#15f`), delete luma texture on chroma bind failure (`4-#15c`), allow odd-dimension NV12/P010 (`4-#15e`), use `GL_LINEAR` for FP16 SHM (`4-#15g`), and accept legal non-bpp-aligned SHM strides (`3-#18`).

**Edit:**
- `src/render/gles/mod.rs`
- `src/render/gles/context.rs`
- `src/render/gles/import.rs`
- `src/render/gles/readback.rs`

### Contracts & Steps

1. **Shared bounded `drain_gl_errors` (`4-#15f`, `src/render/gles/mod.rs`, `context.rs`, `readback.rs`):**
   - Add in `src/render/gles/mod.rs`:
     ```rust
     pub(super) fn drain_gl_errors() {
         for _ in 0..16 {
             if unsafe { khronos_types::gl::GetError() } == khronos_types::gl::NO_ERROR as khronos_types::gl::Enum {
                 break;
             }
         }
     }
     ```
   - Replace the inline 16-iteration drain in `src/render/gles/context.rs:326-331` with `super::drain_gl_errors();`.
   - Replace the unbounded `while gl::GetError() != gl::NO_ERROR as gl::Enum {}` in `src/render/gles/readback.rs:39` with `super::drain_gl_errors();`.

2. **Panic-free dma-buf import & luma leak fix (`4-#3`, `4-#15c`, `src/render/gles/import.rs`):**
   - In `bind_texture_2d` (`import.rs:207-226`): call `super::drain_gl_errors();` right before `gl::EGLImageTargetTexture2DOES(...)`, and on `error != NO_ERROR`, delete `texture` and call `super::drain_gl_errors();` before returning `Err(())`.
   - In `GlTexture::import_image` (`import.rs:236-265`):
     - Call `super::drain_gl_errors();` right before `gl::EGLImageTargetTexture2DOES(target, image.image.ptr)`.
     - Replace `assert_eq!(gl::GetError(), gl::NO_ERROR as gl::Enum);` (`import.rs:251`) with:
       ```rust
       let error = gl::GetError();
       gl::BindTexture(target, 0);
       if error != gl::NO_ERROR as gl::Enum {
           gl::DeleteTextures(1, &texture);
           super::drain_gl_errors();
           return Err(());
       }
       ```
       (Returning `Err(())` cleanly from `import_image`, which maps to `RendererError::ImportFailed`.)
   - In `GlTexture::from_yuv_planes` (`import.rs:279-280`):
     ```rust
     let texture = bind_texture_2d(luma.image.ptr)?;
     let chroma_texture = match bind_texture_2d(chroma.image.ptr) {
         Ok(chroma_texture) => chroma_texture,
         Err(()) => {
             unsafe { gl::DeleteTextures(1, &texture) };
             return Err(());
         }
     };
     ```

3. **Odd-dimension NV12/P010 (`4-#15e`, `src/render/gles/context.rs`):**
   - Extract helper:
     ```rust
     fn yuv_chroma_dimensions(width: i32, height: i32) -> Option<(i32, i32)> {
         if width <= 0 || height <= 0 {
             return None;
         }
         Some(((width as u32).div_ceil(2) as i32, (height as u32).div_ceil(2) as i32))
     }
     ```
   - In `EglContext::import_yuv_dmabuf` (`context.rs:235-251`):
     - Remove `|| buf.width % 2 != 0 || buf.height % 2 != 0`.
     - Compute `let Some((chroma_width, chroma_height)) = yuv_chroma_dimensions(buf.width, buf.height) else { return Err(RendererError::UnsupportedFormat); };` and pass `(chroma_width, chroma_height)` to `self.import_plane_image(chroma, ...)`.

4. **Legal non-bpp-aligned SHM strides, bounded drain & FP16 `GL_LINEAR` (`3-#18`, `4-#15f`, `4-#15g`, `src/render/gles/import.rs`):**
   - In `GlTexture::import_shm_bytes` (`import.rs:320-365`):
     - Change line 346 from `if stride < row_bytes || stride % bpp != 0` to `if stride < row_bytes`.
     - If `stride % bpp == 0`: validate `let row_pixels = stride / bpp; let _ = i32::try_from(row_pixels).map_err(|_| ())?;` and call `Self::upload_pixels(bytes.as_ptr(), width, height, row_pixels, ...)`.
     - Otherwise: allocate `let height_usize = height as usize; let packed_len = row_bytes.checked_mul(height_usize).ok_or(())?; let mut packed = Vec::with_capacity(packed_len);`, copy `&bytes[y * stride..y * stride + row_bytes]` for each `y in 0..height_usize`, and call `Self::upload_pixels(packed.as_ptr(), width, height, 0, ...)`.
   - In `GlTexture::upload_pixels` (`import.rs:367-425`):
     - Always use `gl::LINEAR` for `TEXTURE_MIN_FILTER` and `TEXTURE_MAG_FILTER` (`4-#15g`, removing the `HALF_FLOAT -> NEAREST` branch).
     - Call `super::drain_gl_errors();` **before** `gl::PixelStorei` (replacing `while gl::GetError() != gl::NO_ERROR as gl::Enum {}` at line 390) so pixel-store errors are caught rather than swallowed.
     - Set `gl::PixelStorei(gl::UNPACK_ALIGNMENT as _, 1);` before `TexImage2D` and restore `gl::PixelStorei(gl::UNPACK_ALIGNMENT as _, 4);` after.
     - Only set/reset `gl::UNPACK_ROW_LENGTH_EXT` when `row_pixels != 0 && row_pixels != width as usize` (when `row_pixels == 0` or tightly packed `== width`, `UNPACK_ROW_LENGTH_EXT` is already `0`).
     - On `error != NO_ERROR`, delete `texture`, call `super::drain_gl_errors();`, and return `Err(())`.

### Tests
- In `src/render/gles/context.rs` (add `#[cfg(test)] mod tests` or into existing tests):
  - `render::gles::context::tests::yuv_chroma_dimensions_handles_odd_and_invalid_sizes`: verifies `(63, 65) -> Some((32, 33))`, `(1, 1) -> Some((1, 1))`, `(64, 64) -> Some((32, 32))`, `(0, 64) -> None`, `(-2, 64) -> None`.
- Existing `render::gles::` and `render::vulkan::compare` suites remain green.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::gles:: render::vulkan::compare
```

**Commit:** `Harden GLES error draining, dma-buf/YUV import, FP16 filtering, and SHM strides`

---

## Phase M2c-P2 — Fixed Attrib Locations (`4-#1`) & `TEXTURE_EXTERNAL_OES` / `samplerExternalOES` (`4-#4`, D14)

**Goal:** Fix identity texture rendering after variant-shader textures in the same batch (`4-#1`) and record/bind `TEXTURE_EXTERNAL_OES` with `samplerExternalOES` shader variants (`4-#4`, D14).

**Depends on:** `M2c-P1`.

**Edit:**
- `src/shaders/texture_clip.frag`
- `src/render/color_pipeline.rs`
- `src/render/gles/import.rs`
- `src/render/gles/offscreen.rs`
- `src/render/gles/resources.rs`
- `src/render/gles/pipeline.rs`

### Contracts & Steps

1. **External sampler shader variant (`4-#4`, `src/shaders/texture_clip.frag`, `src/render/color_pipeline.rs`):**
   - In `src/shaders/texture_clip.frag` (line 10):
     ```glsl
     #ifdef EXTERNAL_TEXTURE
     uniform samplerExternalOES u_texture;
     #else
     uniform highp sampler2D u_texture;
     #endif
     ```
     (No precision qualifier on `samplerExternalOES` for GLSL ES 1.00 compatibility.)
   - In `src/render/color_pipeline.rs` (lines 157–181):
     - Keep `pub fn gles_fragment_source(key: TexturePipelineKey) -> String { gles_fragment_source_for(key, false) }` (preserving all existing callers and unit tests, including `identity_key_compiles_the_current_fragment_shader`).
     - Add:
       ```rust
       pub fn gles_fragment_source_for(key: TexturePipelineKey, external: bool) -> String {
           let ext_header = if external {
               "#extension GL_OES_EGL_image_external : require\n#define EXTERNAL_TEXTURE 1\n"
           } else {
               ""
           };
           if key.selects_current_shader() {
               if !external {
                   return crate::render::shader_source::expand_gles_includes(TEXTURE_CLIP_FRAG);
               }
               let mut source = String::from(ext_header);
               source.push_str(TEXTURE_CLIP_FRAG);
               return crate::render::shader_source::expand_gles_includes(&source);
           }
           let mut source = String::from(ext_header);
           source.push_str("precision highp float;\n");
           source.push_str(&format!("#define SRC_TF {}\n", key.src_tf));
           source.push_str(&format!("#define DST_TF {}\n", key.dst_tf));
           source.push_str(&format!("#define HAS_MATRIX {}\n", u32::from(key.has_matrix)));
           source.push_str(&format!("#define ALPHA_MODE {}\n", key.alpha_mode));
           source.push_str(&format!("#define YUV_MODE {}\n", key.yuv_mode));
           source.push_str(&format!("#define TONEMAP {}\n", u32::from(key.tonemap)));
           let needs_color = key.src_tf != key.dst_tf
               || key.has_matrix
               || key.alpha_mode != ALPHA_PREMUL_ELECTRICAL
               || key.tonemap;
           source.push_str(&format!("#define NEEDS_COLOR_PATH {}\n", u32::from(needs_color)));
           source.push_str("#define COLOR_LOOSE_UNIFORMS 1\n");
           source.push_str(COLOR_GLSL);
           source.push_str(
               TEXTURE_CLIP_FRAG
                   .strip_prefix("precision highp float;\n")
                   .unwrap_or(TEXTURE_CLIP_FRAG),
           );
           crate::render::shader_source::expand_gles_includes(&source)
       }
       ```

2. **Track `GlTexture::target` (`4-#4`, `src/render/gles/import.rs`, `offscreen.rs`, `pipeline.rs`):**
   - Add `pub(super) target: gl::Enum` to `GlTexture` (`import.rs:78-89`).
   - Populate `target` at all 7 construction sites:
     - `import.rs` `import_image`: `target` (already computed via `image_target(image.external_only)`)
     - `import.rs` `from_yuv_planes`: `gl::TEXTURE_2D as _`
     - `import.rs` `upload_pixels`: `target` (`gl::TEXTURE_2D as _`)
     - `import.rs` `from_rgba`: `gl::TEXTURE_2D as _`
     - `offscreen.rs` `TextureFrameBuffer::into_texture`: `gl::TEXTURE_2D as _`
     - `pipeline.rs` `GlesDraw::borrowed_texture`: `gl::TEXTURE_2D as _`
     - `pipeline.rs` unit test `gl_texture_name_rejects_another_backend_and_another_drm_device`: `gl::TEXTURE_2D as _`
   - Add `pub(super) fn gl_texture_binding(texture: &dyn Texture, device_id: RenderDeviceId) -> Option<(gl::Enum, gl::Uint)>` in `import.rs` (keeping `gl_texture_name` delegating to `gl_texture_binding(...).map(|(_, name)| name)` so the existing unit test stays green).

3. **GLES program cache key & fixed attribute locations (`4-#1`, `4-#4`, `src/render/gles/resources.rs`, `pipeline.rs`):**
   - In `src/render/gles/resources.rs`:
     - Add:
       ```rust
       #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
       pub(super) struct GlesTextureProgramKey {
           pub(super) pipeline: TexturePipelineKey,
           pub(super) external: bool,
       }
       ```
     - Change `GlesPrograms::texture` key from `TexturePipelineKey` to `GlesTextureProgramKey`.
   - In `src/render/gles/pipeline.rs`:
     - Define `const TEXTURE_ATTR_POSITION: gl::Uint = 0;` and `const TEXTURE_ATTR_TEXCOORD: gl::Uint = 1;`.
     - In `create_texture_program_from` (before `gl::LinkProgram`, e.g. passing `&[(TEXTURE_ATTR_POSITION, c"a_position"), (TEXTURE_ATTR_TEXCOORD, c"a_texcoord")]` to a helper `link_program_with_attribs` or calling `gl::BindAttribLocation` prior to `gl::LinkProgram`): bind `a_position` to `0` and `a_texcoord` to `1` on EVERY texture program (`identity`, color variants, YUV variants, external variants).
     - Update `texture_program(&self)` (`pipeline.rs:335`) to pass `false` to `texture_program_for`, and import `gl_texture_binding` in `pipeline.rs:10`.
     - Update `texture_program_for(&self, key: TexturePipelineKey, external: bool)` to reject `external && key.yuv_mode != YUV_NONE` with an error, look up `GlesTextureProgramKey { pipeline: key, external }` in `self.programs.texture`, and compile via `gles_fragment_source_for(key, external)`.
     - Update `render_texture_elements_to_target` (`pipeline.rs:404-715`):
       - Before loop: enable `TEXTURE_ATTR_POSITION` and `TEXTURE_ATTR_TEXCOORD` once (`gl::EnableVertexAttribArray(TEXTURE_ATTR_POSITION); gl::EnableVertexAttribArray(TEXTURE_ATTR_TEXCOORD);`). Track `let mut bound_external = false;`.
       - For each item:
         - Resolve `let Some((texture_target, texture_name)) = gl_texture_binding(item.texture.as_ref(), self.device_id) else { continue; };` (and determine `is_external = texture_target == gl::TEXTURE_EXTERNAL_OES as gl::Enum;`).
         - Select `program`: if `!is_external && key.selects_current_shader()`, use `identity`; else `self.texture_program_for(key, is_external)`.
         - **Keep the existing order before `gl::UseProgram(program.program)`:** bind `gl::BindTexture(texture_target, texture_name);` (and `bound_external |= is_external;`) and perform the `if key.yuv_mode != 0 { let Some(chroma) = ... else { continue; }; }` early-out BEFORE switching programs so a skipped YUV item never leaves a non-identity program bound.
         - When `program.program != identity.program`, call `gl::UseProgram(program.program)` and `gl::Uniform1i(program.sampler_location, 0)` (NO `EnableVertexAttribArray` inside the loop — attribs `0` and `1` are already enabled for the whole batch!).
         - Upload color/YUV uniforms whenever `!key.selects_current_shader()` (never for external-identity shaders, which have no color uniforms).
         - At end of item: if `program.program != identity.program`, restore `gl::UseProgram(identity.program);` — **DELETE** the `gl::DisableVertexAttribArray(...)` calls (`4-#1`)!
       - After loop: unbind `GL_TEXTURE_2D`; if `bound_external`, also `gl::BindTexture(gl::TEXTURE_EXTERNAL_OES as _, 0);`; then disable `TEXTURE_ATTR_POSITION` and `TEXTURE_ATTR_TEXCOORD` once.

### Tests
- In `src/render/color_pipeline.rs` (`mod tests`):
  - `color_pipeline::tests::gles_external_fragment_source_places_extension_first`: verifies `gles_fragment_source_for(TexturePipelineKey::identity(), true)` and a non-identity color key both start with `#extension GL_OES_EGL_image_external : require\n#define EXTERNAL_TEXTURE 1\n` before `precision highp float;`.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::color_pipeline:: render::gles:: render::vulkan::compare
```

**Commit:** `Fix GLES batch vertex attrib state and support TEXTURE_EXTERNAL_OES shaders`

---

## Phase M2c-P3 — GLES `LinearBlendSlot`, Format-Aware Padded `Normal`-Safe Blur & HDR Direct-Pass Effect Skip

**Goal:** Prevent repeated `LinearBlendTarget::new` retries/leaked errors (`4-#15d`), clamp & pad GLES window/surface blur bounds (`4-#8`, `3-#16`), fix `Normal`-transform blur orientation (`4-#15h`), add pre-allocation damage gating, format-matched blur scratch targets, and HDR direct-pass effect skip (`4-#9`).

**Depends on:** `M2c-P2`.

**Edit:**
- `src/render/gles/resources.rs`
- `src/render/gles/offscreen.rs`
- `src/render/gles/pipeline.rs`
- `src/render/gles/renderer.rs`

### Contracts & Steps

1. **Non-spamming `LinearBlendSlot` & drained `LinearBlendTarget::new` (`4-#15d`, `src/render/gles/resources.rs`, `offscreen.rs`, `pipeline.rs`):**
   - In `src/render/gles/resources.rs`:
     - Add:
       ```rust
       #[derive(Debug, Default)]
       pub(super) enum LinearBlendSlot {
           #[default]
           Empty,
           Ready(LinearBlendTarget),
           Unavailable { width: i32, height: i32 },
       }
       ```
     - Change `EglFrameBuffer::linear_blend` and `OffscreenColorTarget::linear_blend` from `RefCell<Option<LinearBlendTarget>>` to `RefCell<LinearBlendSlot>`.
     - In `LinearBlendTarget::new`: call `super::drain_gl_errors();` before `gl::TexImage2D`, check `gl::GetError()` immediately after `gl::TexImage2D` (unbinding `gl::BindTexture(gl::TEXTURE_2D as _, 0)`, deleting `texture`, calling `super::drain_gl_errors()`, and returning `None` on error), and call `super::drain_gl_errors();` on incomplete FBO status.
   - In `src/render/gles/pipeline.rs` (`linear_blend_target`):
     - On `LinearBlendSlot::Ready(t)` with matching `(width, height)`: return `Some((t.framebuffer_object, t.texture))`.
     - On `LinearBlendSlot::Unavailable { width: w, height: h }` matching `(width, height)`: return `None` silently.
     - Otherwise try `LinearBlendTarget::new(width, height)`: on `Some(t)` store `Ready(t)` and return `Some(...)`; on `None` log `log::warn!("FP16 blend buffer is unavailable; blending in the output encoding");` once, store `Unavailable { width, height }`, and return `None`. Remove the duplicate `log::warn!` at `render_linear_blend` (`pipeline.rs:246`).

2. **Format-aware `TextureFrameBuffer` (`4-#9`, `src/render/gles/offscreen.rs`):**
   - Add:
     ```rust
     #[derive(Clone, Copy, Debug, Eq, PartialEq)]
     pub(super) enum TextureBufferFormat {
         Rgba8,
         Rgb10A2,
         Rgba16f,
     }
     ```
   - Add `TextureFrameBuffer::new_with_format(width: i32, height: i32, format: TextureBufferFormat) -> Option<Self>` (with `new` delegating to `Rgba8`):
     - `Rgba8`: `(gl::RGBA as _, gl::RGBA as _, gl::UNSIGNED_BYTE as _)`
     - `Rgb10A2`: `(gl::RGB10_A2 as _, gl::RGBA as _, gl::UNSIGNED_INT_2_10_10_10_REV as _)`
     - `Rgba16f`: `(gl::RGBA16F as _, gl::RGBA as _, gl::HALF_FLOAT as _)`
   - Call `super::drain_gl_errors();` before `TexImage2D`; check `gl::GetError()` after `TexImage2D` (unbinding `gl::BindTexture(gl::TEXTURE_2D as _, 0)`, deleting `texture`, draining, returning `None` on failure); check `CheckFramebufferStatus == FRAMEBUFFER_COMPLETE` (deleting FBO & texture, draining, returning `None` on failure).

3. **GLES blur clamping, padding, `Normal` orientation, damage gating, format & HDR direct-pass skip (`4-#8`, `3-#16`, `4-#15h`, `4-#9`, `src/render/gles/pipeline.rs`, `renderer.rs`):**
   - On `GlesDraw`: add `pub(super) blur_format: TextureBufferFormat` and `pub(super) skip_effects: bool`:
     - `EglFrameBuffer::draw`: `blur_format = if self.render_buffer.format.kind == FormatKind::Rgb10 { TextureBufferFormat::Rgb10A2 } else { TextureBufferFormat::Rgba8 }`, `skip_effects = false`.
     - `GlesRenderer::draw`: `blur_format = TextureBufferFormat::Rgba8`, `skip_effects = false`.
     - Inside `render_linear_blend`: accept `blur_reference: Option<(i32, i32)>` and `target_blur_format: TextureBufferFormat` (pass `blur_reference` from both callers: `EglFrameBuffer::render` and `GlesRenderer::render`). Use `blur_reference.unwrap_or((width, height))` for `GlesDraw`'s `width`/`height`; set `blur_format = TextureBufferFormat::Rgba16f, skip_effects = false` for the linear-blend pass; skip calling `render_frame_elements_to_target` for the direct pass when `direct.is_empty()`, and otherwise set `blur_format = target_blur_format, skip_effects = true`!
   - In `render_frame_elements_to_target`: when `self.skip_effects`, skip `FrameElement::Effect { .. }` immediately.
   - Add `blur_snapshot_bounds_for_rect(&self, target_width: i32, target_height: i32, rect: RectI, blur_style: BlurVisualStyle) -> Option<RectI>`:
     ```rust
     let reference_bounds = RectI::new(0, 0, self.width, self.height)?;
     let target_bounds = RectI::new(0, 0, target_width, target_height)?;
     crate::render::padded_blur_rect(rect, blur_style)?
         .intersection(reference_bounds)?
         .intersection(target_bounds)
     ```
     Update `blur_snapshot_bounds` to accept `(target_width, target_height, clip, blur_style)` and delegate to `blur_snapshot_bounds_for_rect`.
   - **Pre-allocation damage gating (`4-#9`) + padded `SurfaceBlurBackdrop` (`3-#16`):**
     - `WindowBlurBackdrop`: compute `blur_bounds = self.blur_snapshot_bounds(target_width, target_height, ring.outer, *style)`. Before calling `self.build_blurred_backdrop(...)`, check `let Some(target_bounds) = RectI::new(0, 0, target_width, target_height) else { continue; }; let Some(visible_outer) = ring.outer.outer_rect.intersection(blur_bounds) else { continue; }; if crate::render::clipped_element_damage(damage, Some(target_bounds), visible_outer, &DamageRegion::from_rect(visible_outer)).is_empty() { continue; }`.
     - `SurfaceBlurBackdrop`: compute `blur_bounds = self.blur_snapshot_bounds_for_rect(target_width, target_height, region.bounds, *style)`. Collect surviving rects `r = rect.intersection(region.bounds).and_then(|r| r.intersection(blur_bounds))` whose `clipped_element_damage(damage, Some(target_bounds), r, &DamageRegion::from_rect(r))` is non-empty. If `surviving.is_empty()`, `continue` **before** calling `self.build_blurred_backdrop(...)`! Otherwise blur `blur_bounds` and draw each surviving rect with `crate::render::blur_source_transform(blur_bounds, r)`.
   - **Format-aware `build_blurred_backdrop` & `Normal` blur orientation (`4-#9`, `4-#15h`):**
     - Preserve the exact substrings asserted by `pipeline.rs:1846-1854` (`self.build_blurred_backdrop(`, `gl::CopyTexSubImage2D(`, `framebuffer_rect_for_target(target_height, blur_bounds, output_transform)`).
     - Allocate `blur_input`, `scratch_a`, `scratch_b` using `TextureFrameBuffer::new_with_format(bw, bh, self.blur_format)` (if `self.blur_format == TextureBufferFormat::Rgb10A2` fails — e.g., on ES2 — fall back cleanly to `TextureBufferFormat::Rgba8`).
     - Drain GL errors before `CopyTexSubImage2D` and check `gl::GetError()` afterward (returning `None` and draining on failure).
     - In `blur_texture`:
       - Pass `output_transform: OutputPresentationTransform` (instead of a caller-built `projection`) and compute `projection = crate::transform::output_projection(width as f32, height as f32, OutputPresentationTransform::FlipY)` internally!
       - Compute `first_tex_transform = match output_transform { OutputPresentationTransform::FlipY => Mat3::identity().to_gl_array(), OutputPresentationTransform::Normal => crate::transform::normalized_texcoord_flip_y().to_gl_array() }` and `identity_tex_transform = Mat3::identity().to_gl_array()`.
       - In the `for (index, (source_texture, target_texture, direction)) in pass_draws.iter().enumerate()` loop: upload `tex_transform_location` with `first_tex_transform` on `index == 0` and `identity_tex_transform` on `index > 0` (so `scratch_a` always ends with `v = 0` = logical top, fixing `Normal` orientation for both window and surface blur!).

### Tests
- Existing `render::gles::` unit and live smoke suites (including `blur_backdrop_is_built_from_in_stream_framebuffer_snapshot` and `surface_blur_covers_its_rects_and_leaves_the_gap`) pass cleanly.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::gles::
```

**Commit:** `Fix GLES LinearBlendSlot caching and format-aware padded Normal-safe blur`

---

## Phase M2c-P4 — Restore Cross-Backend Parity & Add GLES Regression Tests

**Goal:** Restore full GLES-vs-Vulkan pixel parity in `vulkan_matches_gles_region_blur` (`3-#16`) and add regression tests pinning `4-#1`, `4-#8`, `4-#15h`, `3-#16`, and `3-#18` (`4-#15e` is unit-tested in `M2c-P1`).

**Depends on:** `M2c-P3`.

**Edit:**
- `src/render/vulkan/compare.rs`
- `src/render/gles/smoke.rs`
- `src/render/gles/pipeline.rs`

### Contracts & Steps

1. **Restore full parity in `src/render/vulkan/compare.rs:843-887` (`vulkan_matches_gles_region_blur`):**
   - Replace the temporary `M2b` `vk_ch2 > gl_ch2` check back with `assert_close(&gles, &vulkan, 3);` (removing the M2c TODO comment, now that all 3 backends pad `SurfaceBlurBackdrop` identically!).

2. **Add GLES regression tests in `src/render/gles/smoke.rs` (auto-skipping if no DRM node, matching existing smoke tests):**
   - `identity_texture_renders_after_variant_shader_in_same_batch` (`4-#1`): renders a color-transformed (or non-default `alpha_mode`) texture followed immediately by an identity texture in one recipe, reads back, and asserts the identity texture's pixels are painted (not blank/degenerate!).
   - `non_bpp_aligned_shm_stride_uploads_and_renders` (`3-#18`): imports a `3×2` `Argb8888` SHM buffer with stride `14`, renders to an offscreen target, reads back, and asserts every pixel matches the source rows.
   - `normal_transform_blur_matches_flipped_flip_y_blur` (`4-#15h`): renders an asymmetric 12×12 quadrant pattern with `WindowBlurBackdrop` under both `FlipY` and `Normal`, and asserts `Normal` row `y` matches `FlipY` row `(12 - 1 - y)` within tolerance `<= 2`.
   - `blur_snapshot_bounds_clamps_to_target_when_target_smaller_than_reference` (`4-#8`, pure unit test in `src/render/gles/pipeline.rs`): verifies `blur_snapshot_bounds` / `blur_snapshot_bounds_for_rect` with `self.width = 200, self.height = 200` and `target_width = 45, target_height = 35` clamps to `(0, 0, 45, 35)`.

### Done when
```bash
cargo fmt -- --check
cargo check --bins
cargo test
```

**Commit:** `Restore GLES-Vulkan region blur parity and add GLES regression tests`
