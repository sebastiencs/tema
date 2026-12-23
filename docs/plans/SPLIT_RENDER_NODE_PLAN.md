# Split Display/Render DRM Node Feedback Plan

Advertise the renderer's actual DRM render node (`renderD*`) in `zwp_linux_dmabuf_feedback_v1`, `ext-image-copy-capture`, and `zwp_linux_buffer_params_v1` on split display/render KMSRO platforms (such as Apple Silicon `apple-drm` `card1` + `drm_aurora`/`asahi` `renderD128` or Raspberry Pi `vc4` + `v3d`), and fix the `aarch64` `c_char` portability cast in `src/drm.rs`.

## Prerequisites

- Base commit: `HEAD` on `wip` (`92bda61`).
- No new crate dependencies.

## Read first

- `src/render/backend.rs` (`pub trait Renderer`, lines 301–415)
- `src/render/gles/loader.rs` (`EGL` methods and `egl::GetProcAddress` conventions)
- `src/render/gles/sync.rs` (optional EGL extension proc loading via `egl::GetProcAddress`)
- `src/render/gles/context.rs` (`EglContext` and `EglContext::make_initialized`, lines 124–303)
- `src/render/gles/renderer.rs` (`impl Renderer for GlesRenderer`, lines 221–240)
- `src/render/vulkan/device.rs` (`VulkanDevice`, `VulkanDevice::open`, `find_physical_device`, lines 32–71, 251–295, 973–1034)
- `src/render/vulkan/mod.rs` (`impl Renderer for VulkanRenderer`, lines 203–230)
- `src/drm.rs` (`Drm::allocator_fd`, `Drm::devnum`, lines 4683–4696; `Drm::modeinfo_from_mode`, lines 5796–5821)
- `src/dmabuf_feedback.rs` (`render_dev_t`, `advertised_dev_t`, `dev_t_of_fd`, lines 73–145, 207–221, 361–373)

## What it is, and what it is not

**What works when done:**
- When `GlesRenderer` initializes on a KMSRO GBM device (e.g., `/dev/dri/card1` on `apple-drm`, which has no sibling render node in sysfs), it queries `EGL_EXT_device_query` + `EGL_EXT_device_drm_render_node` (`EGL_DRM_RENDER_NODE_FILE_EXT`) and resolves the render node's `libc::dev_t` (e.g., `/dev/dri/renderD128`, `226:128`).
- When `VulkanRenderer` initializes, it records the physical device's render node `libc::dev_t` from `vk::PhysicalDeviceDrmPropertiesEXT` (`has_render`, `render_major`, `render_minor`).
- `dmabuf_feedback::render_dev_t(drm)` prefers `drm.render_node_dev()` over `dev_t_of_fd(drm.allocator_fd())` and `drm.devnum()`, so Wayland clients (Alacritty, Firefox, Quickshell, etc.) receive `renderD128` as `main_device` / `tranche_target_device` and use hardware GPU rendering instead of falling back to CPU `llvmpipe` + `wl_shm`.
- `src/drm.rs` compiles cleanly on `aarch64-unknown-linux-gnu` where `std::ffi::c_char` is `u8`.

**What is out of scope:**
- Changing `GbmDevice` allocator fallback order (`RenderNode` → `PrimaryLease` → `PrimaryReopen`) or `src/drm/node.rs` sysfs sibling lookup. On KMSRO, `GbmDevice` must stay on `card1` so scanout BO allocation and display modifiers work.
- Separate KMS-vs-render `dev_t` for `ScanoutTranche` (clients already intersect with primary-plane scanout modifiers through `render_dev_t`).
- Multi-GPU cross-device copy/blitting between unrelated GPUs.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | Query the actual render node from the renderer (`EGL_EXT_device_query` + `EGL_DRM_RENDER_NODE_FILE_EXT` for GLES, `VK_EXT_physical_device_drm` for Vulkan) rather than scanning `/dev/dri` in `src/drm/node.rs`. Matches wlroots (`render/egl.c`) and avoids picking an unrelated GPU's render node on multi-GPU systems. |
| D2 | `Renderer::render_node_dev(&self) -> Option<libc::dev_t>` defaults to `None`; `dmabuf_feedback::render_dev_t(drm)` falls back to `dev_t_of_fd(drm.allocator_fd())`, then `drm.devnum()`, preserving existing behavior on non-KMSRO and mock/amdgpu renderers. |
| D3 | Keep `c_char` conversion in `src/drm.rs:5818` portable via `*byte as std::ffi::c_char`. |

## Versions

No new dependencies.

## Dependency graph

- **Phase 1** (Renderer trait + GLES/Vulkan render-node query)
  - Touches: `src/render/backend.rs`, `src/render/gles/loader.rs`, `src/render/gles/context.rs`, `src/render/gles/renderer.rs`, `src/render/vulkan/device.rs`, `src/render/vulkan/mod.rs`
- **Phase 2** (Wire `Drm::render_node_dev` into `dmabuf_feedback::render_dev_t`) — depends on Phase 1
  - Touches: `src/drm.rs`, `src/dmabuf_feedback.rs`
- **Phase 3** (Portable `c_char` cast in `src/drm.rs`) — independent of Phases 1–2, but touches `src/drm.rs`, so run after Phase 2 to avoid merge conflict.
  - Touches: `src/drm.rs`

---

## Phase 1: Expose `Renderer::render_node_dev` from GLES and Vulkan

- **Goal:** Add `Renderer::render_node_dev(&self) -> Option<libc::dev_t>` and populate it from EGL device query (GLES) and `VK_EXT_physical_device_drm` (Vulkan).
- **Edit:**
  - `src/render/backend.rs`
  - `src/render/gles/loader.rs`
  - `src/render/gles/context.rs`
  - `src/render/gles/renderer.rs`
  - `src/render/vulkan/device.rs`
  - `src/render/vulkan/mod.rs`

### Contracts

In `src/render/backend.rs`, on `pub trait Renderer: Debug`:
```rust
    /// DRM render node `dev_t` backing this renderer, when known.
    ///
    /// On split display/render KMSRO devices (e.g. `apple-drm` + `asahi`/`drm_aurora`),
    /// the GBM allocator fd is the display-only primary node while EGL/Vulkan renders
    /// on a separate `renderD*` node. Returning that render node lets dmabuf feedback
    /// advertise the real render device to clients.
    fn render_node_dev(&self) -> Option<libc::dev_t> {
        None
    }
```

In `src/render/gles/loader.rs`:
```rust
pub(super) const EGL_DEVICE_EXT: egl::Int = 0x322C;
pub(super) const EGL_DRM_RENDER_NODE_FILE_EXT: egl::Int = 0x3377;

pub(super) fn has_extension_token(extensions: &str, wanted: &str) -> bool {
    extensions.split_ascii_whitespace().any(|token| token == wanted)
}

pub(super) fn stat_char_device(path: &std::path::Path) -> Option<libc::dev_t> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.file_type().is_char_device() {
        return None;
    }
    Some(metadata.rdev() as libc::dev_t)
}
```

In `src/render/vulkan/device.rs`:
```rust
fn render_node_dev_from_drm_properties(
    has_render: vk::Bool32,
    render_major: i64,
    render_minor: i64,
) -> Option<libc::dev_t> {
    if has_render == 0 || render_major < 0 || render_minor < 0 {
        return None;
    }
    Some(nix::sys::stat::makedev(render_major as u64, render_minor as u64))
}
```

### Steps

1. In `src/render/backend.rs`, add `fn render_node_dev(&self) -> Option<libc::dev_t> { None }` to `pub trait Renderer`.
2. In `src/render/gles/loader.rs`:
   - Add `EGL_DEVICE_EXT`, `EGL_DRM_RENDER_NODE_FILE_EXT`, `has_extension_token`, and `stat_char_device`.
   - On `impl EGL`, add:
     - `pub(super) fn query_display_device_ext(&self, display: egl::Display) -> Option<*mut std::ffi::c_void>`:
       - Query client extensions via `self.query_string(None, egl::EXTENSIONS).ok()?`.
       - Verify `has_extension_token(&exts.to_string_lossy(), "EGL_EXT_device_query")`.
       - Look up `eglQueryDisplayAttribEXT` with `egl::GetProcAddress(c"eglQueryDisplayAttribEXT".as_ptr())`; if null, return `None`.
       - Transmute to `unsafe extern "system" fn(egl::Display, egl::Int, *mut egl::EGLAttrib) -> egl::Boolean`.
       - Call with `(display, EGL_DEVICE_EXT, &mut device_attrib)`; if return != `egl::TRUE as _` or `device_attrib == 0`, drain `let _ = Self::last_error();` and return `None`.
       - Return `Some(device_attrib as *mut std::ffi::c_void)`.
     - `pub(super) fn query_device_string_ext(&self, device: *mut std::ffi::c_void, name: egl::Int) -> Option<&'static CStr>`:
       - Look up `eglQueryDeviceStringEXT` with `egl::GetProcAddress(c"eglQueryDeviceStringEXT".as_ptr())`; if null, return `None`.
       - Transmute to `unsafe extern "system" fn(*mut std::ffi::c_void, egl::Int) -> *const std::ffi::c_char`.
       - Call with `(device, name)`; if null, drain `let _ = Self::last_error();` and return `None`; else `Some(unsafe { CStr::from_ptr(ptr) })`.
     - `pub(super) fn query_render_node_path(&self, display: egl::Display) -> Option<std::path::PathBuf>`:
       - `let device = self.query_display_device_ext(display)?;`
       - `let device_exts = self.query_device_string_ext(device, egl::EXTENSIONS)?;`
       - Check `has_extension_token(&device_exts.to_string_lossy(), "EGL_EXT_device_drm_render_node")`; if false, return `None`.
       - `let path_cstr = self.query_device_string_ext(device, EGL_DRM_RENDER_NODE_FILE_EXT)?;`
       - If `path_cstr.to_bytes().is_empty()`, return `None`.
       - Import `std::os::unix::ffi::OsStrExt` and convert via `std::path::PathBuf::from(std::ffi::OsStr::from_bytes(path_cstr.to_bytes()))`, returning `Some(path)`.
3. In `src/render/gles/context.rs`:
   - Add `render_node_dev: Option<libc::dev_t>` to `EglContext`.
   - Add `pub fn render_node_dev(&self) -> Option<libc::dev_t> { self.render_node_dev }`.
   - In `EglContext::make_initialized`, query:
     - `let render_node_path = egl.query_render_node_path(display);`
     - `let render_node_dev = render_node_path.as_deref().and_then(super::loader::stat_char_device);`
     - If `let (Some(path), Some(dev)) = (&render_node_path, render_node_dev)`, log `log::info!("EGL render node: {} ({}:{})", path.display(), nix::sys::stat::major(dev), nix::sys::stat::minor(dev))`.
     - Otherwise if `let Some(path) = &render_node_path`, log `log::debug!("EGL render node {} is not a readable character device", path.display())`.
   - Store `render_node_dev` in `Ok(Self { ... })`.
4. In `src/render/gles/renderer.rs`:
   - Implement `fn render_node_dev(&self) -> Option<libc::dev_t> { self.context.render_node_dev() }` in `impl Renderer for GlesRenderer`.
5. In `src/render/vulkan/device.rs` and `src/render/vulkan/mod.rs`:
   - Add `render_node_dev: Option<libc::dev_t>` to `VulkanDevice` and expose `pub(super) fn render_node_dev(&self) -> Option<libc::dev_t> { self.render_node_dev }`.
   - Change `find_physical_device` to return `Result<(vk::PhysicalDevice, Option<libc::dev_t>), String>`, computing the `Option<libc::dev_t>` via `render_node_dev_from_drm_properties(drm_properties.has_render, drm_properties.render_major, drm_properties.render_minor)`.
   - Destructure `let (physical, render_node_dev) = find_physical_device(instance, node_major, node_minor)?;` in `VulkanDevice::open` and store `render_node_dev` on `VulkanDevice`.
   - In `src/render/vulkan/mod.rs`, implement `fn render_node_dev(&self) -> Option<libc::dev_t> { self.device.render_node_dev() }` in `impl Renderer for VulkanRenderer`.

### Tests

- In `src/render/gles/loader.rs`:
  - `has_extension_token_matches_exact_whitespace_delimited_tokens`: verifies exact match, leading/trailing whitespace, and rejection of prefix/substring matches (`"EGL_EXT_device_query_extra"` does not match `"EGL_EXT_device_query"`).
  - `stat_char_device_accepts_char_device_and_rejects_regular_and_missing_paths`: `/dev/null` returns `Some(rdev)` with `rdev != 0`; `Cargo.toml` (regular file) returns `None`; nonexistent path returns `None`.
- In `src/render/vulkan/device.rs`:
  - `render_node_dev_from_drm_properties_validates_flags_and_bounds`: `has_render == 0` → `None`; negative major or minor → `None`; `(vk::TRUE, 226, 128)` → `Some(nix::sys::stat::makedev(226, 128))`.

### Done when

- `cargo test --lib render::` passes with 0 failures and no new warnings.

### Commit

`Expose renderer DRM render node dev_t from GLES and Vulkan`

---

## Phase 2: Route `Drm::render_node_dev` through `dmabuf_feedback::render_dev_t`

- **Goal:** Prefer `Drm::render_node_dev()` in `dmabuf_feedback::render_dev_t` so dmabuf feedback, capture constraints, and buffer-params matching advertise the real render node on KMSRO devices.
- **Edit:**
  - `src/drm.rs`
  - `src/dmabuf_feedback.rs`

### Contracts

In `src/drm.rs`, on `impl Drm`:
```rust
    /// DRM render node `dev_t` reported by the active renderer, if any.
    pub fn render_node_dev(&self) -> Option<libc::dev_t> {
        self.renderer.render_node_dev()
    }
```

In `src/dmabuf_feedback.rs`:
```rust
/// `dev_t` clients should allocate on. The renderer's actual render node wins
/// (needed on split display/render KMSRO devices where the GBM allocator fd is
/// a display-only primary node); otherwise the allocator fd and finally the
/// primary node are used as fallbacks.
pub fn render_dev_t(drm: &Drm) -> Option<libc::dev_t> {
    advertised_dev_t(drm.render_node_dev(), drm.allocator_fd().as_raw_fd(), drm.devnum())
}

fn advertised_dev_t(
    renderer_dev: Option<libc::dev_t>,
    allocator_fd: libc::c_int,
    primary: Option<libc::dev_t>,
) -> Option<libc::dev_t> {
    renderer_dev.or_else(|| dev_t_of_fd(allocator_fd)).or(primary)
}
```

### Steps

1. In `src/drm.rs`, add `pub fn render_node_dev(&self) -> Option<libc::dev_t>` right after `devnum(&self)` (around line 4695).
2. In `src/dmabuf_feedback.rs`, update `render_dev_t` and `advertised_dev_t` per the contract above.
3. Update existing unit test `advertised_dev_t_prefers_a_character_device` for the new 3-argument `advertised_dev_t(None, ...)` signature, and add `advertised_dev_t_prefers_renderer_render_node_over_primary_allocator_fd`.

### Tests

- `advertised_dev_t_prefers_a_character_device` (passing `None` for `renderer_dev`).
- `advertised_dev_t_prefers_renderer_render_node_over_primary_allocator_fd`: with `renderer_dev = Some(makedev(226, 128))`, `allocator_fd = /dev/null`, `primary = Some(9)`, returns `Some(makedev(226, 128))`; with `renderer_dev = None`, returns `/dev/null`'s `rdev`.

### Done when

- `cargo test --lib dmabuf_feedback` passes.
- `cargo test --lib zwp_linux_buffer_params` passes.
- `cargo test --lib capture_dmabuf` passes.

### Commit

`Prefer renderer render node dev_t in dmabuf feedback`

---

## Phase 3: Fix `aarch64` `c_char` portability in `src/drm.rs`

- **Goal:** Replace the hardcoded `as i8` cast into `drm_mode_modeinfo.name` with `as std::ffi::c_char` so `src/drm.rs` compiles on both `x86_64` (`c_char = i8`) and `aarch64` (`c_char = u8`).
- **Edit:**
  - `src/drm.rs`

### Steps

1. In `src/drm.rs` line 5818 inside `Drm::modeinfo_from_mode`:
   Change:
   ```rust
   *slot = *byte as i8;
   ```
   to:
   ```rust
   *slot = *byte as std::ffi::c_char;
   ```

### Tests

- Full library test suite: `cargo test --lib` passes cleanly.

### Done when

- `cargo test --lib` passes with 0 failures and no new compiler warnings.
- Hand-verified on `macbook-m4-aurora` (`aarch64`):
  - `cargo build --release` succeeds with zero local patches.
  - `~/tema.log` shows `EGL render node: /dev/dri/renderD128 (226:128)` and `zwp_linux_dmabuf_feedback_v1` advertises `226:128`.
  - Clients (`alacritty`, `firefox`, `quickshell`) create `dmabuf` buffers instead of falling back to `wl_shm` / `llvmpipe`.

### Commit

`Use c_char for drm_mode_modeinfo name copy`
