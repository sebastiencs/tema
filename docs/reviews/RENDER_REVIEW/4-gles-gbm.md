## Structure

`GlesRenderer` (`src/render/gles/renderer.rs`) owns one `EglContext` (surfaceless GBM-platform display, ES3 with ES2 fallback) and implements `Renderer`. Every trait entry point calls `context.bind()` and then issues raw GL. Output targets are `EglFrameBuffer` (dma-buf → EGLImage → renderbuffer → FBO); offscreen targets are `OffscreenColorTarget` (RGBA8 texture FBO). All drawing is in `pipeline.rs` through `GlesDraw`: contiguous `FrameElement::Texture` runs are batched into `render_texture_elements_to_target`, and effects are drawn one at a time (border and shadow have their own programs; blur and dim go back through the texture program). Programs live in a per-device `Rc<GlesPrograms>`, with texture variants keyed by `TexturePipelineKey`. HDR uses an RGBA16F intermediate (`render_linear_blend`). Sync is `EGL_ANDROID_native_fence_sync` with a `glFinish` fallback.

Nothing was built or run; every finding is from reading the code.

## Findings

### 1. Identity-shader textures after a variant-shader texture in the same batch are not drawn
- **Severity / confidence:** major / high. Assumed, not verified: both programs get the same attribute locations (no `glBindAttribLocation`; both link the same `texture_clip.vert`).
- **Where:** `src/render/gles/pipeline.rs:432-433`, `502-506`, `696-700`.
- **Code:** `if program.program != identity.program { gl::DisableVertexAttribArray(program.position_location); gl::DisableVertexAttribArray(program.texcoord_location); gl::UseProgram(identity.program); }`
- **Scenario:** the identity arrays are enabled once before the loop. A non-identity item (NV12/P010, any `color: Some`, or non-default `alpha_mode`) disables the shared attribute indices after drawing. Later identity items only call `VertexAttribPointer`, never re-enable, so their quads are degenerate and nothing is drawn. Example: an NV12 video subsurface below an ARGB main surface, or a software cursor after a colour-managed surface.
- **Fix:** enable the arrays per item, or do not disable when the locations equal the identity ones; bind fixed attribute locations before linking.

### 2. Full unscissored clear when damage extents equal the output, though the damage does not cover it
- **Severity / confidence:** major / high.
- **Where:** `src/render/gles/pipeline.rs:91-98`. Vulkan has the same test at `src/render/vulkan/draw.rs:993`.
- **Code:** `if !preserve_contents || clipped_damage.extents() == Some(output_bounds) { gl::Disable(SCISSOR_TEST); gl::Clear(...)`
- **Scenario:** `preserve_contents = true` with age-accumulated damage of two disjoint rects whose bounding box is the output (e.g. a full-width top bar plus anything touching the bottom edge). The whole buffer is cleared, but every draw is still scissored to the damage rects (`pipeline.rs:459-465`, `686-694`), so everything else shows `OUTPUT_BACKGROUND`.
- **Related:** `!preserve_contents` with partial damage has the same result. I checked that `render_planner.rs` passes full damage in the cases I traced, but the renderer does not enforce it.
- **Fix:** take the full-clear path only when the region covers the bounds, and treat damage as full when `!preserve_contents`.

### 3. `assert_eq!` on `glGetError` in dma-buf texture import
- **Severity / confidence:** major / high.
- **Where:** `src/render/gles/import.rs:250-251`.
- **Code:** `gl::EGLImageTargetTexture2DOES(target, image.image.ptr); assert_eq!(gl::GetError(), gl::NO_ERROR as gl::Enum);`
- **Scenario A:** a client buffer whose `eglCreateImageKHR` succeeds but whose texture bind fails. `test_import_dmabuf` (`renderer.rs:217-226`) only creates the image, so the buffer passes validation and the compositor aborts on first use.
- **Scenario B:** the error queue is not drained first, so any stale GL error aborts on the next import. Sources: finding 4's `INVALID_OPERATION`, or a failed `LinearBlendTarget::new` `TexImage2D(RGBA16F)` (`resources.rs:127-137`).
- **Also:** the function is typed `Result<_, ()>` but never returns `Err`. `bind_texture_2d` (`import.rs:207-226`) does not drain either, so stale errors make YUV imports fail spuriously.
- **Fix:** drain errors before, return `Err(())` and delete the texture after.

### 4. External-only dma-bufs are imported as `TEXTURE_EXTERNAL_OES` but always bound and sampled as `TEXTURE_2D`
- **Severity / confidence:** major on affected drivers / medium. Not verified: which drivers report `external_only` for non-YUV formats.
- **Where:** `import.rs:228-253`, `pipeline.rs:492`, `src/shaders/texture_clip.frag:10`, `context.rs:107-122` and `404-409`.
- **Code:** `gl::BindTexture(gl::TEXTURE_2D as _, texture_name);`
- **Scenario:** external-only modifiers are added to `read_modifiers` whenever `GL_OES_EGL_image_external` exists, and `INVALID` is marked external-only if any modifier of the format is. `GlTexture` does not record its target and there is no `samplerExternalOES` variant. Binding fails with `INVALID_OPERATION`, the unit keeps the previous item's texture, and the surface shows another surface's pixels. The queued error then trips finding 3.
- **Fix:** either stop advertising external-only pairs, or store the target on `GlTexture` and add an external sampler variant.

### 5. Fence fd leaks when `eglCreateSyncKHR` fails
- **Severity / confidence:** major on drivers without native fence sync / medium-high.
- **Where:** `src/render/gles/context.rs:306-317`.
- **Code:** `let raw_fd = fence_fd.into_raw_fd(); let sync = self.egl.create_sync_khr(..., &[EGL_SYNC_NATIVE_FENCE_FD_ANDROID, raw_fd, egl::NONE])?;`
- **Scenario:** EGL takes ownership of the fd only on success. `wait_on_native_fence` never checks `supports_native_render_fence()`, and `wait_acquire` runs per scene item per frame (`drm.rs:9219-9222`). On a driver without the extension, every client fence leaks one fd until `RLIMIT_NOFILE`.
- **Fix:** keep the `OwnedFd` until creation succeeds, and skip straight to the CPU wait when the extension is missing.

### 6. `wait_fence` does not block (differs from Vulkan)
- **Severity / confidence:** minor-major / medium.
- **Where:** `context.rs:313` (`self.egl.wait_sync_khr(self.display, sync, 0)`), `sync.rs:89-109`, `renderer.rs:413-418`.
- **Scenario:** `eglWaitSyncKHR` is a server-side wait: it only orders later GL commands in this context. Callers use it after a failed KMS submit (`drm.rs:3889`, `7813`, `7865`, `7905`) expecting rendering to be finished. Vulkan does `wait_sync_file_cpu` (`vulkan/mod.rs:286-291`).
- **Also:** `EGL_KHR_wait_sync` is never checked.
- **Fix:** use `eglClientWaitSyncKHR` or `wait_sync_file_cpu` for `wait_fence`; keep the server wait for `wait_acquire` only.

### 7. `wait_acquire` skips the wait when the sync-file export fails
- **Severity / confidence:** major / medium.
- **Where:** `src/render/gles/renderer.rs:420-423`.
- **Code:** `let Ok(Some(sync_file)) = acquire.prepare_wait_fd() else { return Ok(()); };`
- **Scenario:** an `Err` (e.g. a timeline point with no fence yet) is treated like `None`, so the buffer is sampled with no wait. Vulkan falls back to `wait_acquire_on_cpu` with `syncobj_timeline_wait` (`vulkan/mod.rs:255-258`, `299-317`).
- **Fix:** on `Err`, do the same CPU wait.

### 8. Blur snapshot bounds are clamped to `blur_reference` only, not to the target
- **Severity / confidence:** major for captures / high on the code difference, medium on visible effect.
- **Where:** `pipeline.rs:713-731`; reference size injected at `pipeline.rs:199-202`, `renderer.rs:335-338` and `renderer.rs:403`. Vulkan intersects with both (`vulkan/draw.rs:1388-1404`).
- **Code:** `let output_bounds = RectI::new(0, 0, self.width, self.height)?;` where `self.width/height` is the reference size.
- **Scenario:** toplevel capture (`drm.rs:7211`) and `capture_transparent` render into a window-sized target with an output-sized reference. `blur_bounds` extends past the target, `CopyTexSubImage2D` (`pipeline.rs:752-761`) reads outside the framebuffer, and those texels of the `TexImage2D(null)` texture stay undefined and are blurred into the right/bottom edges. Scratch textures are also up to output-sized.
- **Fix:** intersect with `(0, 0, target_width, target_height)` as Vulkan does.

### 9. Blur allocates three texture+FBO pairs per blur element per frame
- **Severity / confidence:** major (perf) / high. Not compared with Vulkan's `BlurJob::new`.
- **Where:** `pipeline.rs:736-781` (`TextureFrameBuffer::new` ×3), called from `1049` and `1139` with no damage test.
- **Scenario:** frames with effects are always full redraws (`render_planner.rs:217`, `378`), so each blurred window allocates and frees three padded-window-sized RGBA8 textures every frame.
- **HDR path, cost:** `render_linear_blend` walks the elements twice (`pipeline.rs:263-281`), so the blur is built twice; the second result is scissored away.
- **HDR path, correctness (medium confidence):** the first copies the RGBA16F blend FBO into RGBA8 scratch (`offscreen.rs:38-48`), which clamps linear HDR values to [0,1] at 8 bits. I did not verify whether the driver rejects that copy outright; if it does, the error feeds finding 3.
- **Fix:** cache scratch targets per size on `GlesPrograms`, skip when damage misses the bounds, and use RGBA16F scratch when the source is the linear buffer.

### 10. SHM buffers are fully re-uploaded into a new texture on every composited frame
- **Severity / confidence:** major (perf) / medium. Not verified: no cache above `import_client_texture`.
- **Where:** `renderer.rs:228-241`, `import.rs:367-425`; caller `src/drm.rs:9300` → `9204`.
- **Scenario:** `import_shm` has no cache and the trait has no damage-aware update, so each visible SHM surface costs `glGenTextures` plus a full `glTexImage2D` every frame, even when undamaged.
- **Related (unverified):** the dma-buf cache is `Weak` (`renderer.rs:34`, `183-187`), so if scene items are the only strong holders, EGLImages are also recreated every frame.
- **Fix:** key SHM textures on buffer identity + commit and use `glTexSubImage2D` with surface damage; hold dma-buf imports strongly per buffer.

### 11. Fully occluded items are drawn over the whole frame damage
- **Severity / confidence:** minor (perf) / high. Same in Vulkan (`draw.rs:774`).
- **Where:** `pipeline.rs:464`.
- **Code:** `clipped_damage.intersect_rect(item.damage.extents().unwrap_or(item_bounds));`
- **Scenario:** the planner sets `item.damage` to visible damage minus occluders (`render_planner.rs:167-175`). An empty region therefore means "nothing visible", but `unwrap_or(item_bounds)` turns it into "draw everything". Partially visible items are also drawn over the bounding box instead of the region.
- **Fix:** skip items with empty damage and intersect with the region.

### 12. `last_error().unwrap_err()` panics when a failing EGL call leaves `EGL_SUCCESS`
- **Severity / confidence:** minor / medium (the Mesa behaviour is from memory).
- **Where:** `loader.rs:55-77`, `sync.rs:42`, `sync.rs:83-85`.
- **Code:** `if fd == EGL_NO_NATIVE_FENCE_FD_ANDROID { return Err(Self::last_error().unwrap_err()); }`
- **Scenario:** `eglDupNativeFenceFDANDROID` returns -1 because the internal `dup` hit EMFILE without setting an EGL error; the compositor panics instead of falling back to `glFinish`.
- **Fix:** map `Ok(())` to a generic error.

### 13. Extensions are used without checks; startup unwraps bypass the Vulkan fallback
- **Severity / confidence:** minor / medium.
- `context.rs:361` `query_dma_buf_formats_ext(*display).unwrap()`, `385-387`, `416-421`, `599` `assert!(!ptr.is_null())`; `loader.rs:290` and `327` assert before the result check. `EglContext::make` returns `Result`, but these abort, so `RendererSelection::Auto` never reaches Vulkan on a display without `EGL_EXT_image_dma_buf_import_modifiers`.
- Never checked: `EGL_KHR_surfaceless_context`, `GL_OES_EGL_image`, `EXT_texture_format_BGRA8888`, `EGL_KHR_wait_sync`.
- `import.rs:389`: `UNPACK_ROW_LENGTH_EXT` on ES2 without `GL_EXT_unpack_subimage`. The `INVALID_ENUM` is swallowed by the drain at line 390 and rows with `stride != width*bpp` upload skewed.
- `readback.rs:43-51`: hard-coded `BGRA_EXT/UNSIGNED_BYTE` with no `EXT_read_format_bgra` or `IMPLEMENTATION_COLOR_READ_*` check. Unverified whether this fails on 10-bit or FP16 targets.
- **Fix:** check the extension strings in `make` and return `Err`; add an RGBA + swap readback path.

### 14. GBM: a `[LINEAR]`-only modifier list drops the linear constraint
- **Severity / confidence:** minor-major / medium.
- **Where:** `src/gbm/gbm.rs:286-299`.
- **Code:** `let use_plain_create = modifiers.is_empty() || modifiers == [Modifier::INVALID] || modifiers.iter().all(|m| *m == Modifier::LINEAR || *m == Modifier::ZERO);`
- **Scenario:** `make_render_buffer` (`drm.rs:5362-5390`) passes renderer ∩ plane modifiers. If that is only LINEAR, a non-cursor buffer is allocated with `gbm_bo_create(RENDERING|SCANOUT)` and no `LINEAR` flag, so the driver may pick a tiled layout the plane did not advertise and `add_framebuffer` fails.
- **Fix:** for an all-LINEAR list, add `UseFlags::LINEAR` or call `gbm_bo_create_with_modifiers2`.

### 15. Smaller items
- **`gbm.rs:512-513`** (minor, high): `NonZeroU32::new(handle).unwrap()` panics on handle 0, and the -1 error value passes as valid.
- **`gbm.rs:432-435`, `40-44`** (minor): `BufferObject` holds a raw `gbm_bo` with nothing tying it to `GbmDevice`; safety rests on `Drm`'s field order, which is currently correct.
- **`import.rs:279-280`** (minor, high): if the chroma `bind_texture_2d` fails, the luma GL texture leaks.
- **`pipeline.rs:312-327`** (minor, high): when `LinearBlendTarget::new` fails, the slot stays `None`, so every PQ frame retries the allocation and logs a warning; the failed `TexImage2D` error is left queued (see finding 3).
- **`context.rs:235-242`** (minor, high): NV12/P010 with odd width or height is rejected as `UnsupportedFormat`.
- **`import.rs:390`, `readback.rs:39`** (minor, low): unbounded `while gl::GetError() != NO_ERROR {}`; `context.rs:326` already bounds the same loop.
- **`import.rs:383-388`** (minor, medium): FP16 SHM textures use `NEAREST` on the stated ground that RGBA16F is not filterable on ES 3.0 (it is; RGBA32F is not), while FP16 dma-bufs get `LINEAR` (`import.rs:248-249`).
- **`pipeline.rs:774-778` and `747`** (minor, latent): with `OutputPresentationTransform::Normal` the blurred backdrop comes out vertically mirrored. I found no production caller using `Normal`.
- **`renderer.rs:332-369`** (minor): rendering to an `OffscreenColorTarget` ignores `damage`, `preserve_contents`, `clear_color` and `sync_mode`, and returns `blocking_fallback()` without a `glFinish`. Current callers only read back, which does finish.
- **`renderer.rs:314`, `380`** (minor): `EglFrameBuffer.device_id` is never compared with the renderer's device, unlike textures.
- **`context.rs:51-55`** (minor): `bind()` discards `eglMakeCurrent` failure.
- **Drop impls** (minor, low): `EglFrameBuffer`, `EglRenderBuffer`, `LinearBlendTarget`, `TextureFrameBuffer` and `GlTexture` delete GL names in whatever context is current. Only textures expose `requires_device_context_on_drop`. The call sites I checked do bind first (`drm.rs:545`, `2390`, `3666`; `state.rs:3636-3651`); I did not trace every drop of per-frame scene textures with two GLES devices.
- **`pipeline.rs:1024-1030`, `459`, `262`** (minor perf): each batch clones every `TextureElement`, each item clones the frame damage, and the HDR path clones all elements plus one `Rc<ColorTransform>` per texture per frame.
- **`import.rs:293-318`** (minor): `GlTexture::import_shm` has no bounds checks and no callers. **`context.rs:460-594`**: `make_display` is dead and reaches `todo!()` in `GbmSurface::lock_front_buffer` (`gbm.rs:410-411`).

## Checked and found consistent

- Fence export order: create sync, `glFlush`, dup, with `glFinish` fallback (`pipeline.rs:149-160`).
- Premultiplied blend factors (`ONE, ONE_MINUS_SRC_ALPHA`) on every path.
- Scissor y-flip against `framebuffer_rect_for_target`, and readback row order for FlipY.
- 10-bit swizzle and BGRA upload mappings; X-format alpha forced to 1 through `u_opaque_sample`.
- Blur kernel weights sum to 1.
- Per-plane fd/offset/pitch/modifier attributes and `EGL_IMAGE_PRESERVED_KHR`.
- GBM export fd ownership.
- Texture draw, clip uniforms and surface-blur structure match Vulkan apart from findings 6, 7 and 8.

## Not read

- `src/render/gles/smoke.rs` — not read at all.
- `src/render/vulkan/` — only excerpts: `draw.rs` 690-800, 980-1010, 1225-1345, 1382-1405, and `mod.rs` 251-318. `effects.rs`, `pipeline.rs`, `texture.rs` and `sync.rs` were not read, so the Vulkan comparison is limited to texture preparation, clear rects, blur bounds and fence/acquire waits.
- `src/dmabuf_feedback.rs` — lines 1-250 only; the tests after that were not read.
- `src/drm.rs`, `src/drm/render_planner.rs`, `src/state.rs`, `src/sync.rs` — only the excerpts needed to trace call sites.
