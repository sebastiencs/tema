# `tema-shell` M2a Plan — GBM Swapchain, EGL/GLES3 Renderer & `cosmic-text` Glyph Atlas

Add `zwp_linux_dmabuf_v1` (v4+ feedback) support to the custom Wayland client, implement the offscreen GBM + `zwp_linux_dmabuf_v1` swapchain and shared `EGL_PLATFORM_GBM_KHR` GLES3 context, build the `cosmic-text` font shaper and shelf-packed GPU glyph atlas, implement the GLES3 GPU renderer (SDF rounded rects, borders, shadows, linear/radial gradients, RGBA textures, and text), and upgrade the `tema-shell` smoke binary to render GPU-accelerated Clear Navy pills and text on both AMD desktop and Apple Silicon (`macbook-m4-aurora`).

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2, 3, and M2a).
- Base branch & commit: `tema-shell` (`de5abd9`, M1 complete).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.1, 2.2, D3, D4, and M2a)
- `protocols/wayland-protocols/stable/linux-dmabuf/linux-dmabuf-v1.xml`
- `src/gbm/sys.rs` (for `libgbm` C ABI bindings already used in `tema`)
- `src/render/gles/loader.rs` and `src/render/gles/context.rs` (for `khronos_types::{egl, gl}` and `Rc<EglContextHandle>` lifetime pattern)
- `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/wayland/{wire,proto,client}.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M2a is done:**
- `WaylandClient` binds `zwp_linux_dmabuf_v1` (`<= 6`), requests `get_default_feedback`, decodes and retains the `format_table` `memfd` and sampling tranches (supporting v4/v5 `main_device` and v6 `TRANCHE_FLAG_SAMPLING` tranches), and imports client-allocated DMA-BUF planes via `zwp_linux_buffer_params_v1::add` + `create_immed`.
- Offscreen `GbmAllocator` resolves the advertised `dev_t` to `/dev/dri/renderD*` via `/sys/dev/char/<major>:<minor>/uevent`, keeps the DRM fd alive until after `gbm_device_destroy`, allocates `ARGB8888` (`0x34325241`) `gbm_bo`s with compositor-supported modifiers (`GBM_BO_USE_RENDERING`), exports DMA-BUF plane fds/strides/offsets/modifier, and manages per-surface `DmabufSwapchain` rings (up to 3 slots, recycled on `wl_buffer.release`, generation-bumped on resize/clear, non-fatal `Exhausted` when all 3 are busy).
- `EglContext` initializes `EGL_PLATFORM_GBM_KHR` + surfaceless GLES 3.0 behind an `Rc<EglContextHandle>` shared by `EglRenderTarget` and `GlesTexture` (guaranteeing safe destruction order), loads all required `khronos-types` extension/VAO/blend entry points, imports each swapchain `GbmBo` as an `EGLImage` + `GL_RENDERBUFFER` + `GL_FRAMEBUFFER`, and synchronizes with `glFinish()` before `wl_surface.attach`/`commit`.
- `TextEngine` (`cosmic-text 0.19.0`) shapes UTF-8 text (including Nerd Font glyphs via fontconfig) into a CPU shelf-packed RGBA8 `GlyphAtlas` storing **premultiplied white** `(cov, cov, cov, cov)` for alpha masks and premultiplied RGBA for color emoji, with dirty-rect tracking and automatic single retry on mid-line atlas reset.
- `GlesRenderer` draws anti-aliased SDF rounded rectangles (fill + crisp border + soft drop shadow + optional scissor clip), linear & radial gradients, RGBA textures, and `GlyphAtlas` text (uploading dirty sub-rects tightly packed or via `GL_UNPACK_ROW_LENGTH`).
- `tema-shell` renders its bar on hardware GPU at HiDPI scale (with clean `wl_shm` fallback if DMA-BUF feedback is absent).

**What is out of scope (deferred to later milestones):**
- `taffy` Flexbox/Grid layout, pointer hit-testing, Bezier/spring animation engine, wallpaper surface, local control socket `tema-shell ctl` (M2b).
- `$TEMA_SOCK` IPC client and `ext-image-copy-capture-v1` external DMA-BUF preview sampling (M3a/M3b).
- GPU area sparkline charts and Bento System Monitor (M4).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D3 | Custom minimal Wayland wire client + GBM/`zwp_linux_dmabuf_v1` swapchains (no `libwayland-client` / `wl_egl_window`). |
| D4 | Raw EGL/GLES3 + `cosmic-text` (works with all `tema` renderers on both AMD desktop and Apple M4 Aurora). |
| D8 | Swapchain buffers allocated lazily on map/configure and freed on resize or unmap. |

## Versions

New crate dependencies (in `crates/tema-shell/Cargo.toml` only — root `tema` crate is untouched):

| Crate | Exact Version | Where | Why |
|---|---|---|---|
| `cosmic-text` | `0.19.0` | `crates/tema-shell/Cargo.toml` | Fontconfig discovery, HarfRust shaping, Swash glyph rasterization |
| `khronos-types` | git `https://github.com/sebastiencs/khronos-types.git` (already in root `Cargo.lock`) | `crates/tema-shell/Cargo.toml` | EGL & GLES3 C FFI bindings shared with `tema` |

## Dependency graph

- **Phase 1** (M2a dependencies + `render/` module stubs + `zwp_linux_dmabuf_v1` v4–v6 client & feedback decoding)
  - Touches: `Cargo.lock`, `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/render/{mod,gbm,egl,text,scene}.rs` (stubs), `crates/tema-shell/src/wayland/{proto,client}.rs`
- **Phase 2** (GBM allocator, `DmabufSwapchain` & `EglContext` + `Rc<EglContextHandle>` + FBO import) — depends on Phase 1, **runs in parallel with Phase 3** (zero Edit-list overlap!)
  - Touches: `crates/tema-shell/src/render/gbm.rs`, `crates/tema-shell/src/render/egl.rs`
- **Phase 3** (`cosmic-text` `TextEngine` & premultiplied shelf-packed `GlyphAtlas`) — depends on Phase 1, **runs in parallel with Phase 2** (zero Edit-list overlap!)
  - Touches: `crates/tema-shell/src/render/text.rs`
- **Phase 4** (`GlesRenderer` shaders + dirty sub-rect atlas upload + GPU-rendered `tema-shell` bar) — depends on Phases 2 and 3
  - Touches: `crates/tema-shell/src/render/mod.rs`, `crates/tema-shell/src/render/scene.rs`, `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: M2a deps, `render/` stubs & `zwp_linux_dmabuf_v1` feedback client

- **Goal:** Add `cosmic-text` + `khronos-types` and empty `render/` module stubs (so Phases 2 & 3 can run in parallel), and implement `zwp_linux_dmabuf_v1` (v4–v6 feedback) + `zwp_linux_buffer_params_v1` in `wayland/{proto,client}.rs`.
- **Edit:**
  - `Cargo.lock`
  - `crates/tema-shell/Cargo.toml`
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/render/mod.rs` (create stub)
  - `crates/tema-shell/src/render/gbm.rs` (create empty stub)
  - `crates/tema-shell/src/render/egl.rs` (create empty stub)
  - `crates/tema-shell/src/render/text.rs` (create empty stub)
  - `crates/tema-shell/src/render/scene.rs` (create empty stub)
  - `crates/tema-shell/src/wayland/proto.rs`
  - `crates/tema-shell/src/wayland/client.rs`

### Contracts

In `crates/tema-shell/Cargo.toml` under `[dependencies]`:
```toml
cosmic-text = "0.19.0"
khronos-types = { git = "https://github.com/sebastiencs/khronos-types.git" }
```

In `crates/tema-shell/src/lib.rs`:
```rust
pub mod config;
pub mod render;
pub mod wayland;
pub use tema_ipc;
```

In `crates/tema-shell/src/render/mod.rs`:
```rust
pub mod egl;
pub mod gbm;
pub mod scene;
pub mod text;
```

In `crates/tema-shell/src/wayland/proto.rs` — verified opcodes from `protocols/wayland-protocols/stable/linux-dmabuf/linux-dmabuf-v1.xml`:
- `zwp_linux_dmabuf_v1` (target bind `<= 6`, requires `>= 4` for feedback):
  - req `destroy = 0`, `create_params = 1 (params_id: new_id)`, `get_default_feedback = 2 (id: new_id)`, `get_surface_feedback = 3 (id: new_id, surface: object)`.
  - evt `format = 0`, `modifier = 1` (deprecated since 4; ignore cleanly).
- `zwp_linux_buffer_params_v1`:
  - req `destroy = 0`, `add = 1 (fd: fd, plane_idx: u32, offset: u32, stride: u32, modifier_hi: u32, modifier_lo: u32)`, `create = 2`, `create_immed = 3 (buffer_id: new_id, width: i32, height: i32, format: u32, flags: u32)`, `set_sampling_device = 4 (device: array)`.
  - evt `created = 0`, `failed = 1`.
- `zwp_linux_dmabuf_feedback_v1`:
  - req `destroy = 0`.
  - evt `done = 0`, `format_table = 1 (fd: fd, size: u32)`, `main_device = 2 (device: array)`, `tranche_done = 3`, `tranche_target_device = 4 (device: array)`, `tranche_formats = 5 (indices: array)`, `tranche_flags = 6 (flags: u32)`.
  - `TRANCHE_FLAG_SCANOUT: u32 = 1`, `TRANCHE_FLAG_SAMPLING: u32 = 2`.
- Constants:
  - `pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;`
  - `pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;`
  - `pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;`
  - `pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;`

In `crates/tema-shell/src/wayland/client.rs`:
```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmabufTranche {
    pub target_device: libc::dev_t,
    pub flags: u32,
    pub formats: Vec<(u32, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DmabufFeedback {
    pub main_device: Option<libc::dev_t>,
    pub tranches: Vec<DmabufTranche>,
}

impl DmabufFeedback {
    /// Best render device `dev_t`:
    /// 1. `main_device` (v4/v5), else
    /// 2. first tranche with `(flags & TRANCHE_FLAG_SAMPLING) != 0` (v6), else
    /// 3. first tranche's `target_device`.
    pub fn render_device(&self) -> Option<libc::dev_t> { ... }

    /// Deduplicated modifiers advertised for `fourcc` across all tranches (preferring
    /// tranches matching `render_device()`, preserving order).
    pub fn modifiers_for(&self, fourcc: u32) -> Vec<u64> { ... }
}

pub struct DmabufPlaneDesc {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}
```
Methods & safety rules on `WaylandClient`:
- During `connect()` roundtrip 1: bind `zwp_linux_dmabuf_v1` at `version.min(6)` when `version >= 4`, and immediately send `zwp_linux_dmabuf_v1::get_default_feedback`. Roundtrip 2 then receives the initial feedback round.
- When decoding `format_table(fd, size)`: always pop `fd` from `inbound_fds`; check `size > 0 && size % 16 == 0` AND verify `fstat` (`file_len >= size as u64`) before `mmap(PROT_READ, MAP_PRIVATE)` to prevent `SIGBUS` on a truncated fd; decode 16-byte `(fourcc: u32, _pad: u32, modifier: u64)` entries; `munmap` via RAII guard; store the decoded table persistently on `WaylandClient` across `done` rounds (compositors may omit `format_table` on later updates when unchanged).
- Validate `device.len() == std::mem::size_of::<libc::dev_t>()` for `main_device` and `tranche_target_device`, and bounds-check every `u16` index in `tranche_formats` against the stored format table.
- On `done`: commit the pending feedback as `self.dmabuf_feedback = Some(...)` and clear the pending tranche accumulator (keeping the stored `format_table`).
- `pub fn dmabuf_feedback(&self) -> Option<&DmabufFeedback>`
- `pub fn import_dmabuf_buffer(&mut self, width: u32, height: u32, fourcc: u32, modifier: u64, planes: &[DmabufPlaneDesc]) -> Result<u32, WireError>`: creates `zwp_linux_buffer_params_v1`, sends `add` for each plane (`0..planes.len()`), sends `create_immed` (flags = `0`), sends `zwp_linux_buffer_params_v1::destroy`, registers `ObjectKind::Buffer`, returns `buffer_id`.
- `pub fn present_buffer(&mut self, ids: &LayerSurfaceIds, serial: Option<u32>, buffer_id: u32, logical_w: u32, logical_h: u32, phys_w: u32, phys_h: u32)` (acks configure if `serial` is `Some`, sets `wp_viewport::set_destination(logical_w.max(1), logical_h.max(1))` when `viewport_id` is `Some`, attaches `buffer_id`, sends `damage_buffer(0, 0, phys_w as i32, phys_h as i32)`, and commits).

### Steps

1. Update `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, and create the 5 `render/` stubs.
2. Add `zwp_linux_dmabuf_v1`, `zwp_linux_buffer_params_v1`, and `zwp_linux_dmabuf_feedback_v1` constants, encoders, and decoders to `crates/tema-shell/src/wayland/proto.rs`.
3. Wire default feedback binding/decoding, `dmabuf_feedback()`, `import_dmabuf_buffer()`, and `present_buffer()` in `crates/tema-shell/src/wayland/client.rs`.

### Tests

- `proto_encodes_dmabuf_feedback_and_buffer_params`
- `client_decodes_v4_and_v6_dmabuf_feedback_tables` (socket-pair test sending a sealed `memfd` 16-byte format table, v4 `main_device` + tranche, and v6 scanout-first `TRANCHE_FLAG_SCANOUT` + sampling-second `TRANCHE_FLAG_SAMPLING` without `main_device`, verifying `render_device()` picks the sampling tranche device and `modifiers_for(DRM_FORMAT_ARGB8888)` returns expected modifiers).

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell wayland::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add zwp_linux_dmabuf_v1 feedback client and M2a render stubs`

---

## Phase 2: GBM allocator, `DmabufSwapchain` & `EglContext`

- **Goal:** Implement offscreen DRM render-node opening + GBM `ARGB8888` buffer allocation/export (`DmabufSwapchain`), and `EGL_PLATFORM_GBM_KHR` surfaceless GLES 3.0 context with `Rc<EglContextHandle>` lifetime safety and `EGLImage` FBO import.
- **Edit:**
  - `crates/tema-shell/src/render/gbm.rs`
  - `crates/tema-shell/src/render/egl.rs`

### Contracts

In `crates/tema-shell/src/render/gbm.rs`:
- Minimal `#[link(name = "gbm")] extern "C"` FFI (matching `src/gbm/sys.rs`): `gbm_create_device`, `gbm_device_destroy`, `gbm_bo_create`, `gbm_bo_create_with_modifiers2`, `gbm_bo_destroy`, `gbm_bo_get_plane_count`, `gbm_bo_get_fd_for_plane`, `gbm_bo_get_fd`, `gbm_bo_get_stride_for_plane`, `gbm_bo_get_offset`, `gbm_bo_get_modifier`.
- `pub fn parse_uevent_devname(contents: &str) -> Option<PathBuf>` and `pub fn resolve_drm_node_path(dev: libc::dev_t) -> Result<PathBuf, GbmError>` (reads `/sys/dev/char/<major>:<minor>/uevent`, extracts `DEVNAME=<rel>` → `/dev/<rel>`).
- `pub struct GbmAllocator`:
  - Owns `raw: *mut gbm_device` AND `_drm_fd: OwnedFd` (`Drop::drop` calls `gbm_device_destroy(self.raw)` first, then `_drm_fd` closes automatically — `gbm_create_device` does not `dup` the fd and `gbm_device_destroy` does not close it).
  - `pub fn open_device(dev: libc::dev_t) -> Result<Self, GbmError>`
  - `pub fn raw_device(&self) -> *mut libc::c_void`
  - `pub fn allocate_argb8888(&self, width: u32, height: u32, modifiers: &[u64]) -> Result<GbmBo, GbmError>` (tries `gbm_bo_create_with_modifiers2` filtering `DRM_FORMAT_MOD_INVALID` with `GBM_BO_USE_RENDERING = 1 << 2`, falls back to `gbm_bo_create(..., GBM_BO_USE_RENDERING)`).
- `pub struct GbmBo`: owns `*mut gbm_bo` (`gbm_bo_destroy` on `Drop`), exposes `width()`, `height()`, `fourcc()`, `modifier()`, `export_planes(&self) -> Result<Vec<DmabufPlaneDesc>, GbmError>`.
- `#[derive(Debug, thiserror::Error)] pub enum SwapchainError`: `Gbm(#[from] GbmError)`, `Wire(#[from] WireError)`, `Exhausted` (when all 3 slots are busy).
- `pub struct DmabufSwapchain`:
  - Holds up to 3 `SwapchainSlot { bo: GbmBo, wl_buffer_id: u32, busy: bool }`, `(width, height)`, and `generation: u64`.
  - `pub fn new() -> Self`
  - `pub fn generation(&self) -> u64` (bumped whenever `clear()` or a `(width, height)` resize drops old slots, so callers can drop stale cached `EglRenderTarget`s).
  - `pub fn acquire(&mut self, allocator: &GbmAllocator, client: &mut WaylandClient, width: u32, height: u32, modifiers: &[u64]) -> Result<usize, SwapchainError>`: on `(width, height)` change, destroys old `wl_buffer`s via `client.destroy_buffer`, clears slots, and bumps `generation`; returns index of an idle (`!busy`) slot, or allocates a new slot (up to 3) via `allocator.allocate_argb8888` + `client.import_dmabuf_buffer`, or returns `Err(SwapchainError::Exhausted)` if all 3 are busy; marks acquired slot `busy = true`.
  - `pub fn mark_released(&mut self, wl_buffer_id: u32) -> bool`
  - `pub fn slot(&self, index: usize) -> &SwapchainSlot`
  - `pub fn clear(&mut self, client: &mut WaylandClient)` (destroys all `wl_buffer`s, clears slots, bumps `generation`).

In `crates/tema-shell/src/render/egl.rs`:
- `pub(crate) struct EglContextHandle` (wrapped in `Rc<EglContextHandle>`, mirrored after `src/render/gles/context.rs`):
  - Owns `display: egl::EGLDisplay`, `context: egl::EGLContext`, `alive: Cell<bool>`, AND `_gbm: Rc<GbmAllocator>` (declared last so `Drop::drop` runs `eglDestroyContext` + `eglTerminate` BEFORE `GbmAllocator` calls `gbm_device_destroy` — preventing Mesa UAF on early `?` returns!).
  - Because `EglRenderTarget` and `GlesTexture` hold `Rc<EglContextHandle>` and call `handle.make_current()` before deleting GL/EGL objects, destruction order is always safe even if `GlesRenderer` drops before `bars`.
- `pub struct EglContext`:
  - `pub fn new(gbm: Rc<GbmAllocator>) -> Result<Self, EglError>`:
    - Loads all required EGL/GL extension & `khronos-types`-loaded core procs via `khronos_types::{egl::load, gl::load}`:
      - `egl::load::{CreateImageKHR, DestroyImageKHR}`
      - `gl::load::{EGLImageTargetRenderbufferStorageOES, EGLImageTargetTexture2DOES, GenFramebuffers, BindFramebuffer, FramebufferRenderbuffer, FramebufferTexture2D, CheckFramebufferStatus, DeleteFramebuffers, GenRenderbuffers, BindRenderbuffer, DeleteRenderbuffers, GenVertexArrays, BindVertexArray, DeleteVertexArrays, BlendEquation}`
    - Calls `egl::BindAPI(egl::OPENGL_ES_API)`, `egl::GetPlatformDisplay(EGL_PLATFORM_GBM_KHR /* 0x31D7 */, gbm.raw_device(), &[egl::NONE as _])`, `egl::Initialize`.
    - Verifies `EGL_KHR_surfaceless_context`, `EGL_KHR_image_base`, `EGL_EXT_image_dma_buf_import`, and records `supports_dmabuf_modifiers: bool` from `EGL_EXT_image_dma_buf_import_modifiers`.
    - Creates a surfaceless **GLES 3.0** context (`[CONTEXT_CLIENT_VERSION, 3, NONE]` with `EGL_NO_CONFIG_KHR` if `EGL_KHR_no_config_context` is present, else picks first `EGL_OPENGL_ES3_BIT` config) and makes it current.
  - `pub(crate) fn handle(&self) -> Rc<EglContextHandle>`
  - `pub fn make_current(&self) -> Result<(), EglError>`
  - `pub fn import_render_target(&self, bo: &GbmBo) -> Result<EglRenderTarget, EglError>` (imports `bo` planes via `EGL_LINUX_DMA_BUF_EXT` `CreateImageKHR` — passing `DMA_BUF_PLANE*_MODIFIER_LO/HI_EXT` only when `self.supports_dmabuf_modifiers && bo.modifier() != DRM_FORMAT_MOD_INVALID` — attaches to `GL_RENDERBUFFER` + `GL_FRAMEBUFFER`, checks `GL_FRAMEBUFFER_COMPLETE`, closes exported plane fds, returns `EglRenderTarget` holding `Rc<EglContextHandle>`).
  - `pub fn finish(&self)` (`gl::Finish()`).
- `pub struct EglRenderTarget`: exposes `fbo(&self) -> gl::GLuint`, `width(&self) -> u32`, `height(&self) -> u32`; `Drop` makes handle current (if `alive`) and deletes `fbo`, `rbo`, and `EGLImageKHR`.

### Steps

1. Implement `crates/tema-shell/src/render/gbm.rs` (`parse_uevent_devname`, `resolve_drm_node_path`, `GbmAllocator`, `GbmBo`, `SwapchainError`, `DmabufSwapchain`).
2. Implement `crates/tema-shell/src/render/egl.rs` (`EglContextHandle`, `EglContext`, `EglRenderTarget`).

### Tests

- `parse_uevent_devname_extracts_render_node_path`
- `swapchain_state_recycles_released_slots_bumps_generation_on_resize_and_reports_exhausted` (pure state-machine unit test).

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell render::gbm`, and `cargo check -p tema-shell` pass with 0 warnings.

### Commit

`Add GBM allocator, DmabufSwapchain, and EGL/GLES3 context`

---

## Phase 3: `cosmic-text` `TextEngine` & premultiplied shelf-packed `GlyphAtlas`

- **Goal:** Implement fontconfig-backed text shaping via `cosmic-text 0.19.0` and a pure-CPU shelf-packed RGBA8 `GlyphAtlas` storing premultiplied white alpha masks and premultiplied color emoji with dirty-rect tracking.
- **Edit:**
  - `crates/tema-shell/src/render/text.rs`

### Contracts

In `crates/tema-shell/src/render/text.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasDirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphQuad {
    /// Pixel position relative to the text origin (top-left, y-down).
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// Normalized UV coordinates in `[0.0, 1.0]` inside the atlas texture.
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    /// `true` for full-color emoji glyphs (premultiplied RGBA); `false` for alpha mask glyphs
    /// stored as premultiplied white `(cov, cov, cov, cov)` so `tex * premul_color` is exact
    /// under `GL_ONE, GL_ONE_MINUS_SRC_ALPHA`.
    pub is_color: bool,
}

#[derive(Clone, Debug)]
pub struct ShapedText {
    pub width: f32,
    pub height: f32,
    pub quads: Vec<GlyphQuad>,
}
```

Public API:
- `pub struct GlyphAtlas`:
  - `pub fn new(width: u32, height: u32) -> Self` (zeroed RGBA8 `width * height * 4` bytes, 1 px gutter between glyphs).
  - `pub fn dimensions(&self) -> (u32, u32)`
  - `pub fn pixels(&self) -> &[u8]`
  - `pub fn generation(&self) -> u64` (starts at `1`, bumps whenever atlas clears/resets on overflow).
  - `pub fn take_dirty(&mut self) -> Option<AtlasDirtyRect>` (returns bounding dirty rect since last upload and clears it).
- `pub struct TextEngine`:
  - `pub fn new() -> Self` (`FontSystem::new()` + `SwashCache::new()` + `GlyphAtlas::new(1024, 1024)`).
  - `pub fn shape_line(&mut self, text: &str, font_family: &str, font_size_px: f32, bold: bool, max_width: Option<f32>) -> ShapedText`:
    - Uses `cosmic-text 0.19.0` API:
      - `let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size_px, font_size_px * 1.25));`
      - `buffer.set_size(max_width, None);` (2 args — does NOT take `&mut FontSystem` in 0.19.0)
      - `buffer.set_text(text, &attrs, Shaping::Advanced, None);` (4 args — does NOT take `&mut FontSystem` in 0.19.0)
      - `buffer.shape_until_scroll(&mut self.font_system, false);` (required before iterating `buffer.layout_runs()`)
    - Rasterizes via `SwashCache::get_image`:
      - `SwashContent::Mask`: store **premultiplied white** `[cov, cov, cov, cov]` (`is_color = false`).
      - `SwashContent::SubpixelMask`: average `(r + g + b) / 3` → `[cov, cov, cov, cov]` (`is_color = false`).
      - `SwashContent::Color`: premultiply `[r, g, b, a]` → `[(r*a+127)/255, (g*a+127)/255, (b*a+127)/255, a]` (`is_color = true`).
    - Y-down glyph placement: `x = physical.x + image.placement.left`, `y = run.line_y.round() as i32 + physical.y - image.placement.top`.
    - Mid-line overflow guard: if `atlas.generation()` changes while rasterizing glyphs of a line (atlas reset), retry collecting quads for that line once so no returned quad has stale UVs (skip any single glyph larger than the atlas dimensions).
  - `pub fn atlas(&self) -> &GlyphAtlas`
  - `pub fn atlas_mut(&mut self) -> &mut GlyphAtlas`

### Steps

1. Implement `GlyphAtlas` and `TextEngine` in `crates/tema-shell/src/render/text.rs` per contracts above.
2. Add unit tests inside `crates/tema-shell/src/render/text.rs`.

### Tests

- `glyph_atlas_packs_multiple_shelves_tracks_dirty_rect_and_stores_premultiplied_white`
- `glyph_atlas_resets_and_bumps_generation_when_full`
- `text_engine_shapes_ascii_and_returns_nonzero_bounds_and_quads`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell render::text` pass with 0 warnings.

### Commit

`Add cosmic-text TextEngine and premultiplied shelf-packed GlyphAtlas`

---

## Phase 4: `GlesRenderer` shaders, dirty sub-rect upload & GPU-rendered `tema-shell` bar

- **Goal:** Implement the GLES3 2D GPU renderer (`GlesRenderer`: SDF rounded rects/borders/shadows, linear/radial gradients, RGBA textures, and `GlyphAtlas` text with tight dirty sub-rect upload) and upgrade `crates/tema-shell/src/bin/tema-shell.rs` to render HiDPI Clear Navy rounded pills and `cosmic-text` text on hardware GPU via GBM + `zwp_linux_dmabuf_v1` (with `wl_shm` fallback).
- **Edit:**
  - `crates/tema-shell/src/render/mod.rs`
  - `crates/tema-shell/src/render/scene.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/render/scene.rs`:
```rust
#[derive(Clone, Copy, Debug)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct RoundedRectStyle {
    pub fill: Rgba,
    pub radius: f32,
    pub border_width: f32,
    pub border_color: Rgba,
    pub shadow_radius: f32,
    pub shadow_offset_y: f32,
    pub shadow_color: Rgba,
}

#[derive(Clone, Copy, Debug)]
pub enum GradientKind {
    Linear { angle_deg: f32, start: Rgba, end: Rgba },
    Radial { center_x: f32, center_y: f32, inner: Rgba, outer: Rgba },
}

pub struct GlesTexture { /* holds Rc<EglContextHandle>, GLuint texture, width, height; deletes on Drop */ }
```
`pub struct GlesRenderer`:
- `pub fn new(egl: EglContext) -> Result<Self, RenderError>`: compiles 3 GLSL ES 3.00 shader programs (`#version 300 es`), creates a VAO + VBO for unit-quad draws, and allocates the glyph atlas `GL_TEXTURE_2D`:
  1. **SDF rounded-rect program:** renders anti-aliased rounded rect fill + crisp border + soft drop shadow in physical pixels using premultiplied alpha (`glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA)`).
  2. **Gradient program:** renders linear or radial gradient clipped to a rounded rect.
  3. **Textured quad program:** samples RGBA8 texture and multiplies by premultiplied `u_color` (exact for both premultiplied white alpha masks and premultiplied color emoji/images), with optional rounded-rect clip.
- `pub fn begin_frame(&mut self, target: &EglRenderTarget, clear_color: Rgba)`
- `pub fn set_clip(&mut self, rect: Option<RectF>)`
- `pub fn draw_rounded_rect(&mut self, rect: RectF, style: RoundedRectStyle)`
- `pub fn draw_gradient(&mut self, rect: RectF, radius: f32, gradient: GradientKind)`
- `pub fn upload_rgba_texture(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<GlesTexture, RenderError>` (premultiplies RGBA or uploads premultiplied RGBA8 into a `GlesTexture` holding `Rc<EglContextHandle>`).
- `pub fn draw_texture(&mut self, rect: RectF, radius: f32, tex: &GlesTexture, tint: Rgba)`
- `pub fn sync_text_atlas(&mut self, text: &mut TextEngine)`:
  - If `atlas.generation() != self.atlas_generation`: uploads full `atlas.pixels()` via `glTexImage2D` and drains `atlas.take_dirty()`.
  - Else if `let Some(dirty) = atlas.take_dirty()`: packs the `dirty.height` rows of width `dirty.width` from `atlas.pixels()` into a tight contiguous scratch `Vec<u8>` (avoiding any `GL_UNPACK_ROW_LENGTH` state leakage!) and uploads via `glTexSubImage2D(GL_TEXTURE_2D, 0, dirty.x, dirty.y, dirty.width, dirty.height, GL_RGBA, GL_UNSIGNED_BYTE, scratch.as_ptr())`.
- `pub fn draw_text(&mut self, origin_x: f32, origin_y: f32, shaped: &ShapedText, color: Rgba)` (passes premultiplied `color` when `!quad.is_color`, and `(1, 1, 1, 1)` when `quad.is_color`).
- `pub fn end_frame(&mut self)` (unbinds FBO, calls `egl.finish()`).
- `pub fn egl(&self) -> &EglContext`

In `crates/tema-shell/src/bin/tema-shell.rs`:
- After `WaylandClient::connect()`:
  - Try GPU init: `client.dmabuf_feedback().and_then(|fb| fb.render_device())` → `Rc::new(GbmAllocator::open_device(dev)?)` → `EglContext::new(Rc::clone(&gbm))` → `GlesRenderer::new(egl)` + `TextEngine::new()`.
  - If GPU init fails or no DMA-BUF feedback is advertised, log a warning and fall back cleanly to M1's `wl_shm` solid-color path.
- In GPU mode per `BarSurface`:
  - Owns `swapchain: DmabufSwapchain`, `swapchain_generation: u64`, and `targets: Vec<Option<EglRenderTarget>>`.
  - When `swapchain.acquire(...)` succeeds: if `swapchain.generation() != bar.swapchain_generation`, clear `bar.targets` and update `bar.swapchain_generation`; lazily import `EglRenderTarget` for the acquired slot. If `acquire` returns `Err(SwapchainError::Exhausted)`, log debug and skip this frame non-fatally.
  - Effective physical size & scale: mirror `ack_and_present_solid` — when `bar.ids.viewport_id.is_some()`, use `scale = (scale_120.max(1) as f32) / 120.0` and `phys = ((logical * scale_120 + 60) / 120).max(1)`; when `bar.ids.viewport_id.is_none()`, use `scale = 1.0` and `phys = logical.max(1)`. Scale all logical dimensions (pill padding, radius, border width, font size `12.0 * scale`) by `scale`.
  - Render transparent background + Clear Navy rounded pill (`ThemeConfig.surface`, `ThemeConfig.accent` 1 px border) + crisp `cosmic-text` label (`"tema-shell  •  <output_name>  <scale>x"`), call `end_frame()`, and `client.present_buffer(...)`.
  - On `BufferReleased { buffer_id }`: in GPU mode call `bar.swapchain.mark_released(buffer_id)` (do NOT call `client.destroy_buffer(buffer_id)` for active swapchain slots!); in SHM mode destroy superseded buffers as before.
  - On shutdown / `OutputRemoved` / `LayerClosed`: call `bar.swapchain.clear(&mut client)` and drop `bar.targets`.

### Steps

1. Implement `crates/tema-shell/src/render/scene.rs` (`GlesRenderer`, 3 GLSL ES 3.00 programs, `GlesTexture`, tight sub-rect `sync_text_atlas`, and draw methods).
2. Re-export key render types from `crates/tema-shell/src/render/mod.rs`.
3. Update `crates/tema-shell/src/bin/tema-shell.rs` to use `GbmAllocator` + `GlesRenderer` + `TextEngine` + `DmabufSwapchain` with automatic `wl_shm` fallback.

### Tests

- Pure math/shader-source/subrect-packing unit tests in `crates/tema-shell/src/render/scene.rs` (premultiplied RGBA float conversion, dirty sub-rect tight row packing helper, GLSL ES 3.00 shader header sanity).
- `cargo test -p tema-ipc && cargo test -p tema-shell && cargo build --workspace --bins`.

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, and `cargo build --workspace --bins` all pass with 0 warnings.
- Hand-verified on `macbook-m4-aurora` or local `tema`: running `tema-shell` renders hardware GPU rounded pills + crisp `cosmic-text` text via `zwp_linux_dmabuf_v1` at native HiDPI scale.

### Commit

`Add GLES3 GPU renderer and upgrade tema-shell bar to GPU rendering`
