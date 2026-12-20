# Milestone 2d (`M2d`) Plan — OpenGL ES Sync, Startup Resilience, Targets & Multi-GPU Context Hygiene

This plan implements **Milestone 2d (`M2d`)** of `RENDER_REVIEW_DESIGN.md` in four sequential phases covering GLES EGL sync leak & CPU-blocking `wait_fence` (`4-#5`, `5-#12c`, `4-#6`, `4-#7`), panic-free EGL error/startup resilience & `UNPACK_ROW_LENGTH_EXT`/readback fallbacks (`4-#12`, `4-#13`), owning-context-safe GL resource `Drop` (`4-#15l`, `D15`) + `bind()`/`EGL_CONTEXT_LOST` `RendererError::DeviceLost` latch (`4-#15k`, `3-#14`), unified `OffscreenColorTarget` rendering & `device_id` checks (`4-#15i`, `4-#15j`), and dead-code cleanups (`4-#15n`).

## Prerequisites
- Branch `render-review` after Milestone `M2c` (`c3b7544` or later).
- Baseline checks pass: `cargo fmt -- --check`, `cargo check --bins`, `cargo test` (`3,024 + 30` passing).

## Read first
- `RENDER_REVIEW_DESIGN.md` — Architecture §2, Decisions `D13`, `D15`, and Milestone `M2d`.
- `src/render/gles/loader.rs` (lines 1–120, 175–350), `src/render/gles/sync.rs` (lines 1–110).
- `src/render/gles/context.rs` (lines 1–160, 200–470, 585–645).
- `src/render/gles/import.rs` (lines 40–120, 235–485), `src/render/gles/readback.rs` (lines 1–65).
- `src/render/gles/resources.rs` (lines 15–180, 260–320), `src/render/gles/offscreen.rs` (lines 1–200).
- `src/render/gles/pipeline.rs` (lines 30–230, 315–410, 740–1025, 1645–1680, 1900–1960).
- `src/render/gles/renderer.rs` (lines 1–450), `src/render/gles/smoke.rs`, `src/gbm/gbm.rs` (lines 160–185, 440–475).

## What it is, and what it is not
- **What works when done:**
  - `EGL::last_error_or_default()` eliminates all 5 `last_error().unwrap_err()` panics when a failing EGL call leaves `EGL_SUCCESS` (`4-#12`).
  - GLES initialization is completely fallible (zero `.unwrap()`/`assert!` panics on missing EGL/GL extensions, `GetConfigs`, `QueryDmaBufFormatsEXT`/`ModifiersEXT`, `NATIVE_VISUAL_ID`, or `glGetString`), cleans up partial display/context on failure so `RendererSelection::Auto` falls back cleanly to Vulkan, checks `GL_EXT_unpack_subimage` (repacking rows if absent) and `GL_EXT_read_format_bgra` / `IMPLEMENTATION_COLOR_READ_FORMAT` (falling back to `GL_RGBA` + R/B byte swap) (`4-#13`).
  - `wait_on_native_fence` keeps ownership of `OwnedFd` until `eglCreateSyncKHR` succeeds (zero fd leak on failure, `4-#5` / `5-#12c`) and requires `EGL_KHR_wait_sync`.
  - `GlesRenderer::wait_fence` blocks on CPU via bounded `crate::sync::wait_sync_file_cpu` (`4-#6`), matching Vulkan and AMDGPU.
  - `GlesRenderer::wait_acquire` falls back to CPU wait (including `AcquireSync::TimelinePoint` `syncobj_timeline_wait` with 1 s deadline) whenever sync-file export or native sync import fails, and propagates `FenceWaitFailed` / `DeviceLost` (`4-#7`).
  - `Rc<EglContextHandle>` tracks `alive` and `lost` flags and provides `with_current` save/restore so `GlTexture`, `EglRenderBuffer`, `EglFrameBuffer`, `LinearBlendTarget`, `TextureFrameBuffer`, and `EglImage` always delete GL/EGL handles in their owning context (and no-op safely after context termination) (`4-#15l`, `D15`).
  - `EglContext::bind()` returns `Result<(), egl::Error>`, latches `lost` on `egl::Error::ContextLost` (also checked on `create_image_khr`, `wait_on_native_fence`, and `export_native_render_fence`), and `GlesRenderer` rejects all subsequent calls with `RendererError::DeviceLost` (`4-#15k`, `3-#14`).
  - `OffscreenColorTarget` renders through the same damage/clear/linear-blend/`finish_render(sync_mode)` path as `EglFrameBuffer` (with transparent default clear `[0,0,0,0]`) (`4-#15i`), and both `EglFrameBuffer` and `OffscreenColorTarget` validate `device_id` in `render` and `readback` (`4-#15j`).
  - Dead GLES/GBM code (`GlTexture::import_shm`, `context::make_display`, `GbmSurface`/`create_surface`, `CreatePlatformWindowSurfaceEXT`/`swap_buffers`, dead `EglFrameBuffer`/`OffscreenColorTarget`/`GlesDraw` stubs) is removed (`4-#15n`).
- **Out of scope (deferred to later milestones):**
  - DRM-side `RendererError::DeviceLost` backend removal (`M3a`).
  - GLES SHM texture caching & strong dma-buf LRU (`M8a`) and blur FBO pooling (`M8b`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D13 | GLES maps `EGL_CONTEXT_LOST` to terminal `RendererError::DeviceLost`, latching and rejecting subsequent calls. |
| D15 | Bind owning EGL context (with save/restore and `alive` guard) in GL resource `Drop` so multi-GPU drops never corrupt another GPU's GL names. |

No new user answers are required for `M2d`.

## Versions
No new dependencies are added in `M2d`.

## Dependency Graph

```text
  M2d-P1 (4-#12, 4-#13 startup/readback/unpack, 4-#5/6/7 + 5-#12c EGL sync & CPU wait)
     │
     ▼
  M2d-P2 (4-#15l EglContextHandle owning-context Drop + 4-#15k / 3-#14 bind() & DeviceLost latch)
     │
     ▼
  M2d-P3 (4-#15i unified OffscreenColorTarget render + 4-#15j device_id checks)
     │
     ▼
  M2d-P4 (4-#15n dead-code removal + M2d GLES regression tests)
```

| Phase | Files Edited |
|---|---|
| `M2d-P1` | `src/render/gles/loader.rs`, `src/render/gles/sync.rs`, `src/render/gles/context.rs`, `src/render/gles/import.rs`, `src/render/gles/readback.rs`, `src/render/gles/offscreen.rs`, `src/render/gles/pipeline.rs`, `src/render/gles/renderer.rs` |
| `M2d-P2` | `src/render/gles/context.rs`, `src/render/gles/import.rs`, `src/render/gles/resources.rs`, `src/render/gles/offscreen.rs`, `src/render/gles/pipeline.rs`, `src/render/gles/renderer.rs` |
| `M2d-P3` | `src/render/gles/offscreen.rs`, `src/render/gles/pipeline.rs`, `src/render/gles/renderer.rs` |
| `M2d-P4` | `src/render/gles/context.rs`, `src/render/gles/import.rs`, `src/render/gles/loader.rs`, `src/render/gles/offscreen.rs`, `src/render/gles/pipeline.rs`, `src/render/gles/renderer.rs`, `src/render/gles/resources.rs`, `src/render/gles/sync.rs`, `src/render/gles/smoke.rs`, `src/gbm/gbm.rs` |

---

## Phase M2d-P1 — Panic-Free EGL Errors, Fallible Startup, Readback/Unpack Checks & Safe Fence Sync

**Goal:** Eliminate `last_error().unwrap_err()` panics (`4-#12`), make GLES startup fallible with required extension/feature checks (`4-#13`), add RGBA readback fallback and `UNPACK_ROW_LENGTH_EXT` feature gating, fix `wait_on_native_fence` fd leak + `EGL_KHR_wait_sync` check (`4-#5`, `5-#12c`), make `wait_fence` CPU-blocking (`4-#6`), and fix `wait_acquire` CPU/timeline fallback (`4-#7`).

**Edit:**
- `src/render/gles/loader.rs`
- `src/render/gles/sync.rs`
- `src/render/gles/context.rs`
- `src/render/gles/import.rs`
- `src/render/gles/readback.rs`
- `src/render/gles/offscreen.rs`
- `src/render/gles/pipeline.rs`
- `src/render/gles/renderer.rs`

### Contracts & Steps

1. **Panic-free `EGL::last_error_or_default` (`4-#12`, `src/render/gles/loader.rs`, `sync.rs`):**
   - Add on `EGL` in `loader.rs`:
     ```rust
     pub(super) fn last_error_or_default() -> egl::Error {
         Self::last_error().err().unwrap_or_else(|| {
             log::warn!("EGL call failed while eglGetError reported EGL_SUCCESS; treating as BadParameter");
             egl::Error::BadParameter
         })
     }
     ```
   - Replace `Self::last_error().unwrap_err()` with `Self::last_error_or_default()` at all 5 sites: `loader.rs:57` (`error_on`), `:65` (`error_if`), `:75` (`ok_on`), `sync.rs:42` (`create_sync_khr`), and `sync.rs:84` (`dup_native_fence_fd_android`).

2. **Fallible EGL queries & required extension checks (`4-#13`, `src/render/gles/loader.rs`, `context.rs`):**
   - In `loader.rs`:
     - `get_config_count` (`:169-174`): if `count < 0`, return `Err(egl::Error::BadParameter)` before casting `count as usize`.
     - `get_configs` (`:176-191`): call `Self::ok_on(result, egl::TRUE as _)?;` **before** checking `count`; if `count < 0 || count as usize > nconfigs`, return `Err(egl::Error::BadParameter)` (no `assert!`).
     - `query_dma_buf_formats_ext` (`:270-292`): handle `num_formats <= 0 -> Ok(Vec::new())`; after the second call + `Self::ok_on`, if `num_formats < 0`, return `Err(egl::Error::BadParameter)` and `formats.truncate((num_formats as usize).min(formats.len()))` (no `assert_eq!`).
     - `query_dma_buf_modifiers_ext` (`:294-331`): handle `num_modifiers <= 0 -> Ok((Vec::new(), Vec::new()))`; call `Self::ok_on` **before** checking `num_modifiers`; if `num_modifiers < 0`, return `Err(egl::Error::BadParameter)` and truncate both `modifiers` and `external_only` to `(num_modifiers as usize).min(modifiers.len())` (no `assert_eq!`).
   - In `context.rs`:
     - Make `get_opengl_extensions() -> Result<BTreeSet<String>, String>`: if `ptr.is_null()`, return `Err("glGetString(GL_EXTENSIONS) returned null".into())` (no `assert!`).
     - Make `query_formats` and `query_modifiers` return `Result<..., String>` (propagating errors from `query_dma_buf_formats_ext` / `query_dma_buf_modifiers_ext`, zero `.unwrap()`).
     - Make `find_config_xrgb8888` return `Result<Option<egl::Config>, String>`: propagate `get_configs`, skip configs whose `get_config_attrib` errors or whose `DrmFourcc::try_from(attr as u32)` is `Err` (use `.ok() == Some(DrmFourcc::Xrgb8888)` — never `.unwrap()`!).
     - In `EglContext::make`:
       - After `initialize` and querying EGL `extensions`, verify required EGL extensions exist (`EGL_KHR_surfaceless_context`, `EGL_KHR_image_base`, `EGL_EXT_image_dma_buf_import`, `EGL_EXT_image_dma_buf_import_modifiers`). If any is missing, terminate `display` and return `Err(...)`.
       - Wrap post-`initialize` setup so any error after `initialize` unbinds (`egl::MakeCurrent(display, NO_SURFACE, NO_SURFACE, NO_CONTEXT)` if current), then destroys `context` (if created), and calls `egl::Terminate(display)` before returning `Err(...)` (matching `EglContext::drop` order so `RendererSelection::Auto` falls back cleanly to Vulkan without leaking EGL state).
       - After `make_current`, verify required GL extensions (`GL_OES_EGL_image`, `GL_EXT_texture_format_BGRA8888`). If any is missing, clean up and return `Err(...)`.
       - Store two feature booleans on `EglContext`:
         - `supports_unpack_row_length: bool` (`client_version >= 3 || opengl_extensions.contains("GL_EXT_unpack_subimage")`)
         - `supports_read_format_bgra: bool` (`opengl_extensions.contains("GL_EXT_read_format_bgra")`)
       - Expose `pub(super) fn supports_unpack_row_length(&self) -> bool` and `pub(super) fn supports_read_format_bgra(&self) -> bool`.

3. **Gate `UNPACK_ROW_LENGTH_EXT` & add RGBA readback fallback (`4-#13`, `src/render/gles/import.rs`, `readback.rs`, `offscreen.rs`, `pipeline.rs`, `renderer.rs`):**
   - In `import.rs` (`GlTexture::import_shm_bytes`): add `supports_unpack_row_length: bool` parameter (passed from `GlesRenderer::import_shm` via `self.context.supports_unpack_row_length()`).
     - Use the direct `upload_pixels` path ONLY when `stride == row_bytes` (pass `row_pixels = 0`) OR (`supports_unpack_row_length && stride % bpp == 0`, passing `row_pixels = stride / bpp`).
     - Whenever `stride != row_bytes && (!supports_unpack_row_length || stride % bpp != 0)`, pack rows into a contiguous `Vec<u8>` and call `upload_pixels(..., row_pixels = 0, ...)`.
   - In `readback.rs`:
     - Add pure helper `pub(super) fn swap_rgba_to_bgra_row(row: &mut [u8])` swapping byte 0 and byte 2 in each 4-byte pixel (`for px in row.chunks_exact_mut(4) { px.swap(0, 2); }`), called ONLY on `&mut dst[dst_start..dst_start + row_bytes]` so stride padding bytes are untouched.
     - Add `supports_read_format_bgra: bool` parameter to `read_flip_y_framebuffer`.
     - **After** `gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer)` (per GLES 2.0/3.0 §4.3.1, `IMPLEMENTATION_COLOR_READ_*` is framebuffer-dependent): determine `use_bgra` as `supports_read_format_bgra` OR querying `gl::GetIntegerv(gl::IMPLEMENTATION_COLOR_READ_FORMAT as _, &mut impl_fmt)` & `gl::GetIntegerv(gl::IMPLEMENTATION_COLOR_READ_TYPE as _, &mut impl_type)` equals `(gl::BGRA_EXT as gl::GLint, gl::UNSIGNED_BYTE as gl::GLint)`.
     - If `use_bgra`, read rows with `(gl::BGRA_EXT as _, gl::UNSIGNED_BYTE as _)`; if row 0 produces a GL error (an attachment that rejects `BGRA_EXT`), drain errors (`super::drain_gl_errors()`) and retry from row 0 with `(gl::RGBA as _, gl::UNSIGNED_BYTE as _)` + `swap_rgba_to_bgra_row(&mut dst[dst_start..dst_start + row_bytes])`. If `!use_bgra`, read directly with `(gl::RGBA as _, gl::UNSIGNED_BYTE as _)` + `swap_rgba_to_bgra_row(&mut dst[dst_start..dst_start + row_bytes])`.
   - Update all callers of `read_flip_y_framebuffer` concretely:
     - In `src/render/gles/offscreen.rs`: add `supports_read_format_bgra: bool` parameter to `OffscreenColorTarget::read_rect` (passing it through to `read_flip_y_framebuffer`), and pass `false` in the dead `OffscreenColorTarget::read_top_left` (deleted in `M2d-P4`).
     - In `src/render/gles/pipeline.rs`: add `supports_read_format_bgra: bool` parameter to `EglFrameBuffer::read_top_left` (passing it through to `read_flip_y_framebuffer`).
     - In `src/render/gles/renderer.rs` (`GlesRenderer::readback`): pass `self.context.supports_read_format_bgra()` to both `framebuffer.read_top_left(...)` and `offscreen.read_rect(...)`.

4. **Leak-free `wait_on_native_fence`, CPU-blocking `wait_fence` & complete `wait_acquire` (`4-#5`, `5-#12c`, `4-#6`, `4-#7`, `src/render/gles/context.rs`, `renderer.rs`):**
   - In `context.rs`:
     - Add `pub fn supports_native_wait_sync(&self) -> bool { self.supports_native_render_fence() && self.extensions.contains("EGL_KHR_wait_sync") }`.
     - Update `wait_on_native_fence` signature and body:
       ```rust
       pub fn wait_on_native_fence(
           &self,
           fence_fd: OwnedFd,
       ) -> Result<(), (egl::Error, Option<OwnedFd>)> {
           let sync = match self.egl.create_sync_khr(
               self.display,
               EGL_SYNC_NATIVE_FENCE_ANDROID,
               &[EGL_SYNC_NATIVE_FENCE_FD_ANDROID, fence_fd.as_raw_fd(), egl::NONE],
           ) {
               Ok(sync) => {
                   let _ = fence_fd.into_raw_fd();
                   sync
               }
               Err(error) => return Err((error, Some(fence_fd))),
           };
           let wait_result = self.egl.wait_sync_khr(self.display, sync, 0);
           let destroy_result = self.egl.destroy_sync_khr(self.display, sync);
           if let Err(error) = wait_result {
               let _ = destroy_result;
               return Err((error, None));
           }
           destroy_result.map_err(|error| (error, None))
       }
       ```
   - In `renderer.rs`:
     - Update `GlesRenderer::wait_fence` (`renderer.rs:420-425`) to match Vulkan & AMDGPU (CPU-blocking bounded wait via `crate::sync::wait_sync_file_cpu`, NO server-side `wait_on_native_fence`):
       ```rust
       fn wait_fence(&mut self, fence: OwnedFd) -> Result<(), RendererError> {
           crate::sync::wait_sync_file_cpu(fence.as_fd()).map_err(|error| {
               log::warn!("gles fence wait failed: {error}");
               RendererError::FenceWaitFailed
           })
       }
       ```
     - Add `wait_acquire_on_cpu(acquire: &AcquireSync) -> Result<(), RendererError>` (matching `vulkan/mod.rs:392-424` and `amdgpu/renderer.rs:974-996`, handling `AcquireSync::None`, `AcquireSync::SyncFile`, and `AcquireSync::TimelinePoint` with 1 s `CLOCK_MONOTONIC` deadline via `syncobj_timeline_wait(..., true, true, false)`).
     - Update `GlesRenderer::wait_acquire`:
       1. Match `acquire.prepare_wait_fd()`: `Ok(None) => return Ok(())`, `Ok(Some(sync_file)) => sync_file`, `Err(error) => { log::warn!(...); return wait_acquire_on_cpu(acquire); }`.
       2. If `!self.context.supports_native_wait_sync()`: wait on `crate::sync::wait_sync_file_cpu(sync_file.as_fd())` returning `Err(RendererError::FenceWaitFailed)` on error.
       3. Bind context and call `self.context.wait_on_native_fence(sync_file)`. On `Err((error, leftover_fd))`: log warning, then if `let Some(fd) = leftover_fd`, wait via `wait_sync_file_cpu(fd.as_fd())` -> `Err(RendererError::FenceWaitFailed)` on error; else call `wait_acquire_on_cpu(acquire)`.

### Tests
- Add unit tests in `src/render/gles/readback.rs`: `swap_rgba_to_bgra_row_swaps_red_and_blue_channels`.
- Existing `render::gles::` and `render::vulkan::compare` suites remain green.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::gles:: render::vulkan::compare
```

**Commit:** `Harden GLES startup, EGL error handling, readback fallback, and fence/acquire waits`

---

## Phase M2d-P2 — Owning-Context-Safe GL Resource `Drop` (`D15`) & `bind()` / `DeviceLost` Latch (`3-#14`)

**Goal:** Guarantee every GL/EGL resource binds its owning EGL context (with save/restore and `alive` guard) on `Drop` (`4-#15l`, `D15`), propagate `EglContext::bind()` errors, and map `EGL_CONTEXT_LOST` to a terminal `RendererError::DeviceLost` latch on `GlesRenderer` (`4-#15k`, `3-#14`).

**Depends on:** `M2d-P1`.

**Edit:**
- `src/render/gles/context.rs`
- `src/render/gles/import.rs`
- `src/render/gles/resources.rs`
- `src/render/gles/offscreen.rs`
- `src/render/gles/pipeline.rs`
- `src/render/gles/renderer.rs`

### Contracts & Steps

1. **Introduce `Rc<EglContextHandle>` (`4-#15l`, `4-#15k`, `src/render/gles/context.rs`):**
   ```rust
   #[derive(Debug)]
   pub(super) struct EglContextHandle {
       pub(super) egl: EGL,
       pub(super) display: egl::EGLDisplay,
       pub(super) context: egl::EGLContext,
       pub(super) alive: std::cell::Cell<bool>,
       pub(super) lost: std::cell::Cell<bool>,
   }

   impl EglContextHandle {
       pub(super) fn is_alive(&self) -> bool {
           self.alive.get()
       }

       pub(super) fn is_lost(&self) -> bool {
           self.lost.get()
       }

       pub(super) fn mark_lost(&self, reason: &str) {
           if !self.lost.replace(true) {
               log::error!("gles renderer device lost: {reason}");
           }
       }

       pub(super) fn note_egl_error(&self, error: &egl::Error) -> bool {
           if matches!(error, egl::Error::ContextLost) {
               self.mark_lost("EGL_CONTEXT_LOST");
               true
           } else {
               false
           }
       }

       pub(super) fn bind(&self) -> Result<(), egl::Error> {
           if !self.alive.get() || self.lost.get() {
               return Err(egl::Error::ContextLost);
           }
           self.egl
               .make_current(self.display, None, None, Some(self.context))
               .map_err(|error| {
                   self.note_egl_error(&error);
                   error
               })
       }

       /// Run `f` with this EGL context current, saving and restoring any other current context.
       /// Safe no-op if the context has already been terminated or lost.
       pub(super) fn with_current(&self, f: impl FnOnce()) {
           if !self.alive.get() || self.lost.get() {
               return;
           }
           let prev_ctx = unsafe { egl::GetCurrentContext() };
           let prev_display = unsafe { egl::GetCurrentDisplay() };
           if prev_ctx == self.context && prev_display == self.display {
               f();
               return;
           }
           let prev_draw = if prev_ctx != egl::NO_CONTEXT {
               unsafe { egl::GetCurrentSurface(egl::DRAW) }
           } else {
               egl::NO_SURFACE
           };
           let prev_read = if prev_ctx != egl::NO_CONTEXT {
               unsafe { egl::GetCurrentSurface(egl::READ) }
           } else {
               egl::NO_SURFACE
           };
           if self.bind().is_ok() {
               f();
               unsafe {
                   if prev_display != egl::NO_DISPLAY && prev_ctx != egl::NO_CONTEXT {
                       let _ = egl::MakeCurrent(prev_display, prev_draw, prev_read, prev_ctx);
                   } else {
                       let _ = egl::MakeCurrent(
                           self.display,
                           egl::NO_SURFACE,
                           egl::NO_SURFACE,
                           egl::NO_CONTEXT,
                       );
                   }
               }
           }
       }

       #[cfg(test)]
       pub(super) fn dummy_for_tests() -> std::rc::Rc<Self> {
           std::rc::Rc::new(Self {
               egl: EGL {},
               display: egl::NO_DISPLAY,
               context: egl::NO_CONTEXT,
               alive: std::cell::Cell::new(false),
               lost: std::cell::Cell::new(false),
           })
       }
   }
   ```
   - Store `handle: Rc<EglContextHandle>` on `EglContext` (expose `pub(super) fn handle(&self) -> Rc<EglContextHandle>`).
   - Change `EglContext::bind(&self) -> Result<(), egl::Error>` to delegate to `self.handle.bind()`.
   - In `src/render/gles/resources.rs` (`GlesPrograms`, `BlurProgram`, `BorderProgram`, `ShadowProgram`):
     - Derive `Clone, Copy` on `BlurProgram`, `BorderProgram`, and `ShadowProgram` (matching `TextureProgram`).
     - Change `GlesPrograms`'s `blur`, `border`, `shadow`, and `dim` fields from `OnceCell<...>` to `RefCell<Option<...>>` (`blur: RefCell<Option<Result<BlurProgram, String>>>`, `border: RefCell<Option<Result<BorderProgram, String>>>`, `shadow: RefCell<Option<Result<ShadowProgram, String>>>`, `dim: RefCell<Option<Rc<GlTexture>>>`).
     - Change `GlesPrograms::destroy_gl(&self)` to take `&self` (clearing `texture`, `blur`, `border`, `shadow`, and `dim` via `.borrow_mut().take()`).
     - Update `GlesDraw::blur_program(&self) -> Result<BlurProgram, String>`, `border_program(&self) -> Result<BorderProgram, String>`, `shadow_program(&self) -> Result<ShadowProgram, String>`, and `dim_texture(&self) -> Option<Rc<dyn Texture>>` in `pipeline.rs:408-441` accordingly.
   - In `EglContext::drop`:
     - Save `let own_display = self.display;` and any currently bound `(prev_display, prev_ctx, prev_draw, prev_read)` before teardown (calling `egl::GetCurrentSurface(egl::DRAW / egl::READ)` only when `prev_ctx != egl::NO_CONTEXT`, defaulting to `egl::NO_SURFACE`).
     - While `self.handle.alive.get()` is still `true`, track `let bound_self = !self.handle.is_lost() && self.bind().is_ok();`; if `bound_self`, call `self.programs.destroy_gl()`.
     - Set `self.handle.alive.set(false);` **before** tearing down EGL so any resource dropped afterward is a safe no-op.
     - Only call `egl::MakeCurrent(own_display, egl::NO_SURFACE, egl::NO_SURFACE, egl::NO_CONTEXT)` when `bound_self || prev_display == own_display`, then call `egl::DestroyContext(own_display, self.context)` and `egl::Terminate(own_display)`, and zero `self.context = egl::NO_CONTEXT; self.display = egl::NO_DISPLAY;`.
     - If `bound_self && prev_display != own_display && prev_display != egl::NO_DISPLAY && prev_ctx != egl::NO_CONTEXT`, restore the previous context via `egl::MakeCurrent(prev_display, prev_draw, prev_read, prev_ctx)` after terminating `own_display` (comparing against `own_display`, NEVER the zeroed `self.display`!).
   - In `EglContext::import_dmabuf`, `import_plane_image`, `make_render_buffer_from_image`, and `wait_on_native_fence`: call `self.handle.note_egl_error(&error)` on every EGL call failure (and in `import_dmabuf` / `import_plane_image` / `make_render_buffer_from_image`, map `egl::Error::ContextLost` to `RendererError::DeviceLost`!).

2. **Thread `Rc<EglContextHandle>` into all GL/EGL resource types (`4-#15l`, `import.rs`, `resources.rs`, `offscreen.rs`, `pipeline.rs`, `renderer.rs`):**
   - `EglImage` (`import.rs`): store `context: Rc<EglContextHandle>`; in `Drop`, only call `egl::DestroyImageKHR` when `self.context.is_alive()`.
   - `GlTexture` (`import.rs`): add `pub(super) context: Option<Rc<EglContextHandle>>` (`Some(ctx)` for owned textures with `delete_on_drop: true`, `None` for borrowed/test textures with `delete_on_drop: false`).
     - In `Drop for GlTexture`: if `self.delete_on_drop` and `let Some(ctx) = &self.context`, run `ctx.with_current(|| { ... })` deleting BOTH `self.texture` AND (if `let Some(chroma) = &self.chroma`) `chroma.texture` (before `chroma.image` and `self.image` drop!).
     - Set `GlTexture::requires_device_context_on_drop(&self) -> bool { false }` (since `Drop` is now self-contained per D15).
     - Thread `context: Rc<EglContextHandle>` into `GlTexture::upload_pixels`, `GlTexture::import_shm_bytes`, `GlTexture::import_shm` (still compiled until deleted in `M2d-P4` — pass `context` through so `M2d-P2` compiles cleanly), `GlTexture::from_rgba` (update both callers: `renderer.rs:255` and `pipeline.rs:436` `GlesDraw::dim_texture`), `GlesDraw::borrowed_texture` (`pipeline.rs:444`, `context: None`), `TextureFrameBuffer::into_texture` (`offscreen.rs:117`, `context: Some(Rc::clone(&self.context))`), and the unit test `GlTexture` literal at `pipeline.rs:2076` (`context: None`). For `GlTexture::import_image` and `GlTexture::from_yuv_planes`, clone `Some(Rc::clone(&image.context))` / `Some(Rc::clone(&luma.context))` directly from `EglImage` (no signature change to `EglImage::into_texture`).
   - `EglRenderBuffer` (`resources.rs`): store `context: Rc<EglContextHandle>` and wrap `gl::DeleteRenderbuffers` in `self.context.with_current(...)`.
   - `EglFrameBuffer` (`resources.rs`): store `context: Rc<EglContextHandle>` (replacing raw `egl`/`display` or delegating through `self.context.egl`/`self.context.display`) and wrap `gl::DeleteFramebuffers` in `self.context.with_current(...)`.
   - `LinearBlendTarget` (`resources.rs`): store `context: Rc<EglContextHandle>`, update `LinearBlendTarget::new(context: Rc<EglContextHandle>, width: i32, height: i32)`, and wrap `gl::DeleteFramebuffers` / `gl::DeleteTextures` in `self.context.with_current(...)`.
   - `TextureFrameBuffer` (`offscreen.rs`): store `context: Rc<EglContextHandle>`, update `TextureFrameBuffer::new(context: Rc<EglContextHandle>, width, height)` / `new_with_format(context: Rc<EglContextHandle>, width, height, format)`, wrap `gl::DeleteFramebuffers` / `gl::DeleteTextures` in `Drop` AND `gl::BindFramebuffer` / `gl::DeleteFramebuffers` in `into_texture` inside `self.context.with_current(...)`.
   - `OffscreenColorTarget` (`offscreen.rs`): update `OffscreenColorTarget::new(context: Rc<EglContextHandle>, width, height)` to pass `context` into `TextureFrameBuffer::new`.
   - `GlesDraw` (`pipeline.rs`): add `pub(super) context: Rc<EglContextHandle>`; thread `Rc::clone(&context)` into all `GlesDraw` construction sites (`pipeline.rs:56` `EglFrameBuffer::draw`, `pipeline.rs:269` closure inside `render_linear_blend`, `renderer.rs:56` `GlesRenderer::draw`, and unit test `pipeline.rs:2132` using `EglContextHandle::dummy_for_tests()`). Pass `context: &Rc<EglContextHandle>` into `render_linear_blend` (`pipeline.rs:242`, called at `pipeline.rs:201` and `renderer.rs:357`) so its `draw` closure at `pipeline.rs:269` remains `Fn` across all 4 calls, and thread `Rc::clone(context)` into `linear_blend_target` (`pipeline.rs:346` -> `LinearBlendTarget::new`), `GlesDraw::allocate_blur_buffer` (`pipeline.rs:812, 814` -> `TextureFrameBuffer::new_with_format`), and `capture_transparent` (`pipeline.rs:1081` -> `TextureFrameBuffer::new`).

3. **Propagate `bind()` errors & `EGL_CONTEXT_LOST -> RendererError::DeviceLost` (`4-#15k`, `3-#14`, `pipeline.rs`, `renderer.rs`):**
   - In `pipeline.rs`: update `EglFrameBuffer::finish_render` (and `export_native_render_fence`) to return `Result<RenderCompletion, RendererError>`: when `create_sync_khr`, `dup_native_fence_fd_android`, or `destroy_sync_khr` returns `Err(error)` and `self.context.note_egl_error(&error)` is `true`, return `Err(RendererError::DeviceLost)` instead of falling back to `gl::Finish()`. (Non-`ContextLost` sync errors still fall back to `gl::Finish()` and return `Ok(RenderCompletion::blocking_fallback())`.) Update `EglFrameBuffer::render` to return `Result<RenderCompletion, RendererError>`.
   - In `renderer.rs`:
     - Add one concrete helper on `GlesRenderer`:
       ```rust
       fn check_and_bind(&mut self, fallback: RendererError) -> Result<(), RendererError> {
           if self.context.handle().is_lost() {
               self.dmabuf_textures.clear();
               return Err(RendererError::DeviceLost);
           }
           if let Err(error) = self.context.bind() {
               if self.context.handle().is_lost() || matches!(error, egl::Error::ContextLost) {
                   self.dmabuf_textures.clear();
                   return Err(RendererError::DeviceLost);
               }
               log::warn!("gles context bind failed: {error:?}");
               return Err(fallback);
           }
           Ok(())
       }
       ```
     - Call `self.check_and_bind(...)` at the entry of every `Renderer` method with its exact fallback error:
       - `import_dmabuf`: `RendererError::ImportFailed`
       - `test_import_dmabuf`: `RendererError::ImportFailed`
       - `import_shm`: `RendererError::UploadFailed`
       - `upload_rgba`: `RendererError::UploadFailed`
       - `import_output_target`: `RendererError::TargetFailed`
       - `create_offscreen_target`: `RendererError::TargetFailed`
       - `render`: `RendererError::RenderFailed`
       - `readback`: `RendererError::ReadbackFailed`
       - `capture_transparent`: `RendererError::RenderFailed`
     - In `wait_acquire`:
       1. First check `if self.context.handle().is_lost() { self.dmabuf_textures.clear(); return Err(RendererError::DeviceLost); }`.
       2. After `acquire.prepare_wait_fd()` yields `Some(sync_file)` and `self.context.supports_native_wait_sync()` is `true`: call `self.context.bind()`. If `bind()` returns `Err(error)`: if `self.context.handle().is_lost()`, clear `self.dmabuf_textures` and return `Err(RendererError::DeviceLost)`; otherwise (non-`ContextLost` bind failure) fall back to CPU wait `wait_sync_file_cpu(sync_file.as_fd())` (returning `Err(RendererError::FenceWaitFailed)` on error).
       3. Call `self.context.wait_on_native_fence(sync_file)`. If it returns `Err((error, leftover_fd))`: if `self.context.handle().is_lost()`, clear `self.dmabuf_textures` and return `Err(RendererError::DeviceLost)`; else wait via `wait_sync_file_cpu` / `wait_acquire_on_cpu`.
     - In `wait_fence`: check `if self.context.handle().is_lost() { self.dmabuf_textures.clear(); return Err(RendererError::DeviceLost); }` first before `wait_sync_file_cpu`.
     - In `make_current(&self)`: call `let _ = self.context.bind();`.
     - Whenever `import_dmabuf` / `test_import_dmabuf` / `import_output_target` / `render` returns `Err(RendererError::DeviceLost)`, clear `self.dmabuf_textures`.

### Tests
- Existing `render::gles::` and `render::vulkan::compare` suites remain green (all GL resource drops now execute safely via `EglContextHandle::with_current`).

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::gles:: render::vulkan::compare
```

**Commit:** `Bind owning EGL context on GL resource drop and latch EGL_CONTEXT_LOST as DeviceLost`

---

## Phase M2d-P3 — Unified `OffscreenColorTarget` Render & `device_id` Validation

**Goal:** Route `OffscreenColorTarget` rendering through the exact same damage/clear/linear-blend/`finish_render(sync_mode)` path as `EglFrameBuffer` (`4-#15i`), and validate `device_id` for both target types in `render` and `readback` (`4-#15j`).

**Depends on:** `M2d-P2`.

**Edit:**
- `src/render/gles/offscreen.rs`
- `src/render/gles/pipeline.rs`
- `src/render/gles/renderer.rs`

### Contracts & Steps

1. **Add `device_id` to `OffscreenColorTarget` (`4-#15j`, `src/render/gles/offscreen.rs`, `renderer.rs`):**
   - Store `pub(super) device_id: RenderDeviceId` on `OffscreenColorTarget`, populated in `OffscreenColorTarget::new(context, device_id, width, height)`.
   - In `GlesRenderer::render`:
     - On `EglFrameBuffer`: check `if framebuffer.device_id != self.context.device_id() { log::error!("gles render target belongs to another device"); return Err(RendererError::RenderFailed); }`.
     - On `OffscreenColorTarget`: check `if offscreen.device_id != self.context.device_id() { log::error!("gles offscreen target belongs to another device"); return Err(RendererError::RenderFailed); }`.
   - In `GlesRenderer::readback`: perform the exact same `device_id` check for both `EglFrameBuffer` and `OffscreenColorTarget`, returning `Err(RendererError::ReadbackFailed)` on mismatch.

2. **Unify `EglFrameBuffer` and `OffscreenColorTarget` render path (`4-#15i`, `src/render/gles/pipeline.rs`, `renderer.rs`):**
   - Extract a shared `pub(super) fn render_target_framebuffer(...) -> Result<RenderCompletion, RendererError>` in `src/render/gles/pipeline.rs` taking:
     - `context: &Rc<EglContextHandle>`, `programs: &Rc<GlesPrograms>`, `device_id: RenderDeviceId`, `framebuffer_object: gl::GLuint`, `width: i32`, `height: i32`, `linear_blend_slot: &RefCell<LinearBlendSlot>`, `target_blur_format: TextureBufferFormat`, `default_clear_color: [f32; 4]`, `frame: &RenderFrame<'_>`.
   - Body:
     1. Compute `target_bounds = RectI::new(0, 0, width, height)` (return `Err(RendererError::RenderFailed)` if `None`), `effective_damage = crate::render::effective_frame_damage(frame.damage, target_bounds, frame.preserve_contents)`.
     2. Clear `framebuffer_object` using `effective_damage`, `frame.preserve_contents`, `frame.presentation_transform`, and `frame.clear_color.unwrap_or(default_clear_color)` (using `crate::render::should_full_clear`).
     3. If `!frame.recipe.is_empty()`:
        - Compute `projection = crate::transform::output_projection(width as f32, height as f32, frame.presentation_transform)`.
        - If `let Some(output_tf) = frame.linear_blend`: try `render_linear_blend(..., &effective_damage, frame.presentation_transform, output_tf, frame.blur_reference, target_blur_format)`; if it returns `true`, jump to step 4.
        - Otherwise build `GlesDraw` with `(ref_w, ref_h) = frame.blur_reference.unwrap_or((width, height))`, `blur_format = target_blur_format`, `skip_effects = false`, and call `draw.render_frame_elements_to_target(framebuffer_object, width, height, &frame.recipe.elements, projection, &effective_damage, frame.presentation_transform)`.
     4. Call shared `finish_render(context, frame.sync_mode)` -> exports native fence for `ExplicitInFence` (or returns `Err(RendererError::DeviceLost)` on `ContextLost`, else falls back to `gl::Finish()`); calls `gl::Finish()` and returns `Ok(RenderCompletion::blocking_fallback())` for `BlockingFinishFallback`.
   - Make `EglFrameBuffer::blur_format` `pub(super)` in `pipeline.rs:47`, and delete the now-superseded private `EglFrameBuffer` helper methods (`render`, `clear_damage`, `output_bounds`, `finish_render`, `export_native_render_fence`) in `pipeline.rs` (keep `EglFrameBuffer::draw` until `M2d-P4` deletes its callers `capture_transparent` and `render_into_transparent`).
   - Call `render_target_framebuffer` for BOTH `EglFrameBuffer` (with `default_clear_color = crate::render::OUTPUT_BACKGROUND` and `target_blur_format = framebuffer.blur_format()`) AND `OffscreenColorTarget` (with `default_clear_color = [0.0, 0.0, 0.0, 0.0]` and `target_blur_format = TextureBufferFormat::Rgba8`), and in `GlesRenderer::render` clear `self.dmabuf_textures` whenever `render_target_framebuffer` returns `Err(RendererError::DeviceLost)` for either target type.

### Tests
- Existing `render::gles::` and `render::vulkan::compare` suites remain green (including all offscreen `linear_blend`, damage, and `ExplicitInFence` tests).

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::gles:: render::vulkan::compare
```

**Commit:** `Unify GLES OffscreenColorTarget rendering and validate target device_id`

---

## Phase M2d-P4 — Dead-Code Removal (`4-#15n`) & M2d GLES Regression Tests

**Goal:** Remove verified dead GLES/GBM code (`4-#15n`) and add unit & live-GPU regression tests pinning `4-#12`, `4-#13`, `4-#5`/`4-#6`, `4-#15i/j/k/l`, and `3-#14` (GLES `DeviceLost`).

**Depends on:** `M2d-P3`.

**Edit:**
- `src/render/gles/context.rs`
- `src/render/gles/import.rs`
- `src/render/gles/loader.rs`
- `src/render/gles/offscreen.rs`
- `src/render/gles/pipeline.rs`
- `src/render/gles/renderer.rs`
- `src/render/gles/resources.rs`
- `src/render/gles/sync.rs`
- `src/render/gles/smoke.rs`
- `src/gbm/gbm.rs`

### Contracts & Steps

1. **Remove verified dead code (`4-#15n`) & M2c minor cleanups:**
   - `src/render/gles/import.rs`: delete `GlTexture::import_shm` and its unused `SliceSharedMemory` import (keep `SliceSharedMemory` in `wl_shm_pool.rs`!).
   - `src/render/gles/context.rs`: delete `pub fn make_display`, its commented C snippet, unused `INVALID_MODIFIER`, and now-unused imports (`HashSet`, `Duration`, `DrmFd`, `drm::control::Device`).
   - `src/gbm/gbm.rs`: delete `GbmDevice::create_surface` and `GbmSurface` (and its unused `gbm_surface` import in `gbm.rs` if unused).
   - `src/render/gles/loader.rs`: remove `load_egl::CreatePlatformWindowSurfaceEXT` from `load_methods()`, moving the `as unsafe fn(_) -> Option<_>` cast onto the new first element (`load_egl::CreateImageKHR as unsafe fn(_) -> Option<_>`) so type inference succeeds for the remaining `as _` entries; delete `EGL::create_platform_window_surface` and `EGL::swap_buffers`.
   - `src/render/gles/pipeline.rs`: delete dead `EglFrameBuffer::draw`, `EglFrameBuffer::clear_with`, `EglFrameBuffer::capture_transparent`, `EglFrameBuffer::render_into_transparent`, `GlesDraw::paint_transparent_target`, and `clear_framebuffer` (verify zero callers before deleting each). Also in `create_texture_program_from`, delete `vertex_shader` if `compile_shader(FRAGMENT_SHADER, ...)` returns `Err`.
   - `src/render/gles/resources.rs` & `pipeline.rs`: remove write-only fields `TextureProgram::position_location` and `TextureProgram::texcoord_location`.
   - `src/render/gles/offscreen.rs`: delete dead `OffscreenColorTarget::render_recipe`, `OffscreenColorTarget::read_top_left`, and `OffscreenColorTarget::render_elements` (verify zero callers).
   - `src/render/gles/renderer.rs`: gate `GlesRenderer::context(&self) -> &EglContext` with `#[cfg(test)]` (used by `smoke.rs` tests below instead of deleting it).
   - `src/render/gles/sync.rs`: delete dead `EglSyncKhr::NO_SYNC`.

2. **Add M2d regression tests (`src/render/gles/smoke.rs`):**
   - `render::gles::smoke::last_error_or_default_does_not_panic_on_success`: after opening `device()`, drain any queued EGL error with `let _ = super::loader::EGL::last_error();` and assert `matches!(super::loader::EGL::last_error_or_default(), khronos_types::egl::Error::BadParameter)`.
   - `render::gles::smoke::offscreen_target_respects_damage_preserve_contents_clear_color_and_sync`:
     - Renders solid red into a `4×4` `OffscreenColorTarget` with `clear_color: Some([1.0, 0.0, 0.0, 1.0])`.
     - Renders with `preserve_contents: true`, partial damage `(0, 0, 2, 2)`, and `clear_color: Some([0.0, 1.0, 0.0, 1.0])` (empty recipe, `RenderSyncMode::ExplicitInFence`), asserting `assert_eq!(completion.in_fence_fd.is_some(), !completion.used_blocking_fallback)` (and `if device.renderer.capabilities().explicit_sync { assert!(completion.in_fence_fd.is_some()); }`).
     - Reads back (BGRA byte order) and verifies `(0, 0)` is green `[0, 255, 0, 255]` while `(3, 3)` is STILL red `[0, 0, 255, 255]` (proving `OffscreenColorTarget` honors `damage`, `preserve_contents`, `clear_color`, and `sync_mode`).
   - `render::gles::smoke::target_device_id_mismatch_is_rejected`: creates two **separate** `device()` instances (distinct `GbmDevice`s so each owns a distinct `EGLDisplay` and `eglTerminate` on drop cannot interfere with the other!), allocates an `OffscreenColorTarget` on `device_a.renderer`, passes it to `device_b.renderer`'s `render` and `readback`, and asserts `Err(RendererError::RenderFailed)` and `Err(RendererError::ReadbackFailed)`.
   - `render::gles::smoke::gles_device_lost_latch_rejects_subsequent_calls`: creates a `device()`, calls `device.renderer.context().handle().mark_lost("test loss")`, asserts `upload_rgba` / `create_offscreen_target` / `wait_fence` / `wait_acquire` return `Err(RendererError::DeviceLost)`.
   - `render::gles::smoke::gl_texture_drop_after_context_drop_and_across_contexts_is_safe`:
     - Part A: creates two **separate** `device()` instances (`device_a`, `device_b` with distinct `GbmDevice`/`EGLDisplay`), uploads a texture on `device_a`, binds `device_b.renderer.context().bind().unwrap()`, drops `device_a`'s texture (verifying `with_current` restores `device_b` cleanly and `device_b` still renders and reads back correctly!).
     - Part B: creates a `device()`, uploads a texture, drops `device` first, then drops the texture (verifying `alive == false` no-op does not crash).
   - `render::gles::smoke::wait_on_native_fence_error_does_not_leak_fd`: creates `device()`, skips if `!device.renderer.context().supports_native_wait_sync()`, calls `device.renderer.context().bind().unwrap()`, passes a pipe read fd (invalid sync_file) to `device.renderer.context().wait_on_native_fence(read_fd)`, verifies `Err((_, Some(returned_fd)))` and `nix::fcntl::fcntl(returned_fd.as_fd(), FcntlArg::F_GETFD).is_ok()`.

### Done when
```bash
cargo fmt -- --check
cargo check --bins
cargo test
```

**Commit:** `Remove dead GLES/GBM code and add M2d GLES regression tests`
