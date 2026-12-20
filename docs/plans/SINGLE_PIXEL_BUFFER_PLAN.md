# single-pixel-buffer-v1 — implementation plan

## Goal

Implement `wp_single_pixel_buffer_manager_v1` (version 1): a client creates a
1x1 `wl_buffer` holding one premultiplied RGBA color, attaches it to a surface,
and usually stretches it with `wp_viewporter` (solid backgrounds, letterbox
bars, lock screens such as waylock, GTK/Qt placeholders). tema draws it as a
solid fill of the surface's destination rect, in both renderers.

Spec: `/usr/share/wayland-protocols/staging/single-pixel-buffer/single-pixel-buffer-v1.xml`
(inside the toolbox: `/run/host/usr/share/...`). One request besides `destroy`:
`create_u32_rgba_buffer(id: new wl_buffer, r, g, b, a: uint)`. Values span the
full `u32` range (`0` = 0 %, `u32::MAX` = 100 %) and are premultiplied unless
another extension says otherwise. The interface has no error enum and no event.

Prerequisite: `PROTOCOLS_ROUND2_PLAN.md` Phase 0 is done. This protocol was
generated earlier: its types are already in `src/protocol_generated.rs` and its
stub is already in `fake_obj!` (see "Generated names").

Three phases, in order, one commit each, tree green after each (`cargo build`
with no new warnings, `cargo test`). Every design choice is made below. If the
code does not match what this plan describes, **stop and report** instead of
improvising. Line numbers are hints taken at `7c706e1` (branch `wip`, after the
implicit-sync merge `69d73c8`); search for the named symbol.

Test modules: every "test" in this plan goes **in the same file as the code it
tests, inside that file's existing `#[cfg(test)] mod tests { … }`** (append at
the end of the module), except where a step says to create the module.

Reference behavior (not code):
- jay `~/github/jay/src/ifs/wp_single_pixel_buffer_manager_v1.rs` (manager:
  `destroy` + `create_u32_rgba_buffer`, no validation, no error),
  `~/github/jay/src/ifs/wl_buffer.rs:287` (`new_single_pixel`: an ARGB8888 1x1
  buffer with no storage, color kept as `[u32; 4]`),
  `~/github/jay/src/renderer.rs:604` (draws it with a fill, not a texture),
  `~/github/jay/src/ifs/wl_surface.rs:295` (`compute_release_sync`: a
  single-pixel buffer, like an SHM one, needs no release sync wait).
- Hyprland `~/github/Hyprland/src/protocols/SinglePixel.cpp` (uploads a 1x1
  `DRM_FORMAT_ARGB8888` texture once, at creation: 8 bits per channel;
  `isSynchronous()` is true, `:38`),
  `~/github/Hyprland/src/protocols/core/Compositor.cpp:672-706` (a synchronous
  buffer is released at commit, once its texture is copied, when the surface
  has a role), `~/github/Hyprland/src/protocols/DRMSyncobj.cpp:75-90` (accepts
  any buffer kind with explicit sync points),
  `~/github/Hyprland/src/managers/ProtocolManager.cpp:389` (`PROTO::singlePixel`
  is in the sandbox whitelist).

---

## Generated names (already in `src/protocol_generated.rs`, verify)

- Id: `WpSinglePixelBufferManagerV1Id` (`protocol_generated.rs:167`).
- Module `wp_single_pixel_buffer_manager_v1` (`protocol_generated.rs:16108`):
  `INTERFACE_NAME = "wp_single_pixel_buffer_manager_v1"`, `INTERFACE_VERSION = 1`,
  `Request::{Destroy, CreateU32RgbaBuffer { id: WlBufferId, r: u32, g: u32, b: u32, a: u32 }}`.
  Wire opcodes: `destroy` = 0, `create_u32_rgba_buffer` = 1 (args in order
  `id`, `r`, `g`, `b`, `a`). No `Event`, no `Error` enum.
- The generated code names the object type
  `crate::wayland_objects::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1`.
- Stub to delete in Phase 2: in `src/wayland_objects/mod.rs`, inside `fake_obj! { … }`,
  the line `{ wp_single_pixel_buffer_manager_v1, WpSinglePixelBufferManagerV1 },`.

If one of these differs or is missing, stop and report.

---

## What already exists (reuse)

- `src/buffer_content.rs`:
  - `AttachedBuffer { object: Resolved<WlBufferId>, content: Rc<BufferContent> }`:
    what a surface state holds. Surface code only uses `content`, never the
    concrete kind.
  - `BufferContent { backing: BufferBacking, import_rejected: bool }` with the
    private `enum BufferBacking { Shm { … }, Dmabuf { … } }`. Every consumer
    goes through its methods: `dimensions()`, `format()`, `dmabuf()`,
    `y_inverted()`, `supports_explicit_sync()` (`:278-280`),
    `base_tex_transform()`, `shm_sample()`, `begin_capture_write()`,
    `copy_shm_square_argb()`, `shm_cursor_argb8888()`, `import_rejected()`.
  - `ShmSample<'a> { bytes, width, height, stride, fourcc }`: the bytes one
    texture upload reads.
- `src/wayland_objects/wl_buffer.rs`: `WlBuffer { id, content: Rc<BufferContent> }`,
  constructors `WlBuffer::new` (SHM) and `WlBuffer::new_dmabuf`. `Destroy`
  only deletes the id; surfaces keep the `Rc<BufferContent>`.
- `src/drm.rs` `import_client_texture` (`:7875`): dma-buf → `renderer.import_dmabuf`
  (cached per dma-buf inside each renderer), otherwise `buffer.shm_sample()` →
  `renderer.import_shm(ShmImage { … })`. It runs for every visible surface every
  frame; SHM has no texture cache. On Vulkan, `import_shm`
  (`src/render/vulkan/texture.rs:287`) goes through `upload_sampled`, which
  creates an image and does a **blocking** submit
  (`VulkanDevice::submit`, `src/render/vulkan/device.rs:237`: "Record, submit,
  and wait"). Phase 3 adds a cache so single-pixel buffers skip that.
- `src/drm.rs` `struct Drm` (`:498`): owns `renderer: Box<dyn Renderer>`,
  created once in `Drm::new` (`create_renderer(selection, &gbm)`, `:2691`) and
  never replaced for the life of the `Drm`. `Drm::drop` calls
  `self.renderer.make_current()` before its fields drop.
- `src/drm.rs` `push_scene_items_from_snapshots` (`:7956`): builds the
  `SceneItem` from `BufferContent` generically:
  - opaque region = whole bounds when `!buffer.format().has_alpha`;
  - `state_has_alpha` from `format().has_alpha` and `alpha_multiplier`
    (wp_alpha_modifier), `multiplier_hides_opaque_region`;
  - `tex_transform = buffer.base_tex_transform().mul(surface_state.tex_transform)`
    (viewport src/dst, buffer transform, buffer scale already folded in);
  - `color = surface_output_color(…)` (wp_color_management);
  - direct scanout only when `buffer.dmabuf().is_some()` (plus many other gates);
    `scanout_sync_ok` (`:8012`) only feeds that scanout decision.
  tema has no overlay-plane offload; the only other plane is the cursor plane,
  gated by `shm_cursor_argb8888()` in `build_surface_cursor_plane_request`
  (`:8397`), which falls back to a software scene item when it returns `None`.
- Both renderers sample client textures with `CLAMP_TO_EDGE`: GLES
  `GlTexture::upload_pixels` (`src/render/gles/import.rs:381-382`, used by
  `import_shm_bytes`) and the Vulkan sampler (`src/render/vulkan/pipeline.rs:41`).
  A 1x1 texture stretched to any rect, with any viewport source rect inside the
  buffer, samples the same color everywhere.
- `Renderer::accepts_shm_format` (`src/render/backend.rs`): `Argb8888` and
  `Xrgb8888` are accepted by every backend, GLES 2 included
  (`src/render/gles/renderer.rs` accepts all `FormatKind::Rgb8`).
- Explicit sync. Nothing in the acquire/release path depends on the buffer kind;
  only the commit-time check does:
  - `WlSurface::validate_pending_sync` (`wl_surface.rs:3610-3700`) raises
    `unsupported_buffer` when `!content.supports_explicit_sync()` (`:3663`).
  - Acquire: the commit queue (`wl_surface/commit_queue.rs:123-133`, `:320`)
    uses `AcquireSync::is_ready_now` / `prepare_waiter_fd` on the timeline only.
    `wait_scene_acquires` (`drm.rs:7911`) calls `renderer.wait_acquire(&item.sync.acquire)`:
    GLES exports a sync file from the timeline and waits on it
    (`gles/renderer.rs:419`), Vulkan waits the timeline
    (`vulkan/mod.rs` `wait_acquire_on_cpu`). Neither looks at the buffer.
  - Release: `DeferredRelease::resolve` (`sync.rs:233`) and
    `resolve_unused_candidate_immediately` (`sync.rs:430`) call
    `ReleasePoint::signal()`, a CPU `syncobj_timeline_signal` on the client's
    timeline. Neither looks at the buffer.
- Buffer release (`src/sync.rs`): a buffer replaced on a surface becomes a
  `RetiredBufferCandidate` (`WlSurface::retire_current`, `ContentUpdate::merge`),
  turned into a `DeferredRelease` that sends `wl_buffer.release` after the frame
  that stopped showing it (`drm.rs:9345`), or at once for a discarded update
  (`resolve_unused_candidate_immediately`). A destroyed `wl_buffer` gets no
  release (stale `Resolved` handle).
- Capture destinations: `begin_capture_write` accepts only SHM
  (`CaptureBufferError::NotShm` otherwise). `zwlr_screencopy_frame_v1.rs:193`
  raises `invalid_buffer`, `ext_image_copy_capture_frame_v1.rs:128` fails with
  `buffer_constraints`. Capturing an output or toplevel that *shows* a
  single-pixel surface goes through the normal scene render.
- Session lock: `WlSurface::lock_commit_logical_size` (`wl_surface.rs:2362-2375`)
  derives the commit size from `content.dimensions()`, `pending.buffer_transform`,
  `pending.buffer_scale` and `pending.viewport`, so a 1x1 buffer with viewport
  `dst` = output size passes `reject_lock_surface_commit` (`:2377`) unchanged.
- Template for a global + object + test fixture:
  `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs` (tests) and
  `src/wayland_objects/wp_viewporter.rs` (a stateless manager).
- `src/security_context.rs` `SANDBOX_ALLOWED_INTERFACES` + test
  `the_allow_list_uses_generated_interface_names` (same order in both lists).
- `src/wayland_objects/wl_surface.rs` tests: fixture `BufferLifetime`
  (`:9279`) with `new`, `insert_buffer`, `commit_buffer`, `release_retired`;
  helpers `buffer_release_was_sent(&Dispatcher, id)` (`:9377`),
  `insert_plain_root` (`:9903`), `surface_request` (`:9555`); the test
  `destroying_a_surface_discards_its_queued_updates` (`:10150`).
- `src/render/vulkan/compare.rs`: GPU tests on a real render node (skip when
  none): `pair()`, `element(…)`, `paint(…)`, `pixel(…)`, `assert_close(…)`.
- `src/render/mock.rs` `MockRenderer` (test only): records `Call::ImportShm`
  and `Call::MakeCurrent`.

---

## Decisions (settled, do not revisit)

**Representation**
- New private variant `BufferBacking::SinglePixel { bgra: [u8; 4] }`: the color
  kept in compositor memory as one DRM `ARGB8888` pixel (memory order
  `B, G, R, A`). No client memory, no fd, no GPU object.
- DEFAULT: each `u32` channel is rounded to the nearest 8-bit value
  (`unorm32_to_unorm8`). Reason: `Argb8888`/`Xrgb8888` upload on every backend
  including GLES 2, the result is a flat color (no gradient to band), and it is
  what Hyprland does. The `u32` values are not kept (nothing would read them).
- Values are stored exactly as sent: still premultiplied, no validation that a
  color channel is `<= a` (the spec defines no error; jay and Hyprland do not
  check). The renderer interprets them like any texture: premultiplied by
  default, or per the surface's `wp_color_representation` alpha mode.
- `format()`: `XRGB8888` when the rounded alpha byte is `0xff`, else
  `ARGB8888`. DEFAULT: opacity follows the byte we actually draw, so the
  opaque-region optimization and `samples_as_opaque` match the pixels. An
  opaque single pixel therefore makes its whole surface rect opaque without an
  opaque region, like an `XRGB8888` SHM buffer.
- `dimensions()` = `(1, 1)`. `dmabuf()` = `None`. `y_inverted()` = `true` and
  `base_tex_transform()` = identity (same as SHM).
- Drawing: a 1x1 texture stretched over the destination rect. Phase 1 makes
  `shm_sample()` return the 4 bytes as a 1x1 sample, so `import_client_texture`
  uploads it with `import_shm` on GL and Vulkan alike; Phase 3 replaces the
  per-frame upload with a per-`Drm` texture cache. The existing texture path
  gives viewport scaling, buffer transforms, alpha-modifier, opacity,
  masks/rounded clips, color management and capture for free. DEFAULT: no
  dedicated solid-fill draw (jay has one). Reason: zero shader/renderer
  changes, identical behavior in both backends.
- `begin_capture_write`, `copy_shm_square_argb`, `shm_cursor_argb8888` keep
  their `let … else` and return their "not SHM" result. Consequences:
  - as a screencopy / image-copy-capture **destination** it is rejected
    (`invalid_buffer` / `buffer_constraints`), like a dma-buf;
  - as an `xdg_toplevel_icon_v1` buffer it raises `invalid_buffer` (the spec
    requires `wl_shm`; jay accepts it, tema follows the spec);
  - as a cursor surface it never uses the hardware cursor plane; the existing
    software-cursor scene item draws it. Cursor capture (`capture.rs:1009`)
    sees no cursor image, same as a dma-buf cursor.

**Color**
- DEFAULT: with no `wp_color_management_surface_v1` description the values are
  sRGB-encoded (tema's default for every surface); with a description they are
  encoded in that description. Nothing to add: `surface_output_color` already
  handles this from the surface state. `wp_color_representation` coefficients
  must be identity for RGB formats (`coefficients_match_format`,
  `wl_surface.rs:2434`); `format().kind` is `Rgb8`, so that check works as is.

**Scanout**
- Never direct scanout: `push_scene_items_from_snapshots` requires
  `buffer.dmabuf().is_some()`. No plane offload exists. No code change.

**Explicit sync**
- A single-pixel buffer **supports** explicit sync:
  `supports_explicit_sync()` returns `true` for `SinglePixel` (and still `true`
  for dma-buf, `false` for SHM). The syncobj spec lets a compositor support
  more buffer types than dma-buf; Hyprland (`DRMSyncobj.cpp:75-90`) and jay
  accept any buffer, and clients that enable explicit sync on a surface (e.g.
  through Mesa WSI) may also attach single-pixel buffers to it.
- Nothing else changes: the acquire point is waited exactly as for dma-buf (the
  wait only uses the timeline, see "What already exists"), and the release point
  is signaled by `ReleasePoint::signal()` when `DeferredRelease::resolve` runs,
  i.e. when the buffer is replaced and the frame that stopped showing it was
  presented. The texture is a copy, so the pixel is never read after that.
- The `unsupported_buffer` message in `validate_pending_sync` becomes
  `"explicit sync supports only dma-buf and single-pixel wl_buffers"`.
- Implicit fences (`content_update.rs:255`) return none because `dmabuf()` is
  `None`.

**Release timing**
- DEFAULT: unchanged. A single-pixel buffer is released exactly like SHM in
  tema: when a later commit replaces it, after the frame that stopped showing
  it (or at once when its update is discarded). Reason: it owns no client
  memory, so the client may re-attach or destroy it at any time without harm
  (the surface holds the `Rc<BufferContent>`), and tema keeps one release path
  for every buffer kind. This is later than Hyprland, which releases
  synchronous buffers (SHM and single-pixel) at commit once copied
  (`Compositor.cpp:672-706`); jay releases on replacement without a sync wait.
  Either is allowed by the protocol; the difference is not observable as a
  correctness problem for a buffer with no client storage.

**Texture cache (Phase 3)**
- `SinglePixelTextures`: per `Drm` (so per renderer), a most-recently-used list
  of `([u8; 4], Rc<dyn Texture>)`, capacity **64**. DEFAULT 64: a few colors
  per client is typical; 64 entries of 1x1 textures cost nothing, and the bound
  stops a client cycling colors from growing it. Lookup is a linear scan
  (64 × 4-byte compare), hit moves the entry to the front, a miss at capacity
  calls `renderer.make_current()` and drops the last entry before inserting.
- The cache is a field of `Drm` declared **just before `renderer`**, so it drops
  before the renderer and after `Drm::drop` made the context current. The
  renderer is never recreated during a `Drm`'s life, so no invalidation hook is
  needed; a new `Drm` (hotplug, VT restore that rebuilds it) starts empty.
- A shared texture is safe: scene items hold their own `Rc`, renderers only
  sample it, and eviction only drops the cache's reference.

**Object model**
- The manager is stateless (`WpSinglePixelBufferManagerV1 { id }`).
  `create_u32_rgba_buffer` inserts `WlBuffer::new_single_pixel(id, r, g, b, a)`
  with `client.insert_object`, exactly as `wl_shm_pool` inserts SHM buffers.
  `destroy` deletes only the manager; buffers stay.
- The global is appended **last** in `Globals::initialize`. DEFAULT: appended so
  that existing global names do not shift.

**Sandbox**
- Allowed for sandboxed clients: add `"wp_single_pixel_buffer_manager_v1"` to
  `SANDBOX_ALLOWED_INTERFACES`, right after `"wp_viewporter"`. Reason: it only
  creates a buffer in the client's own namespace, exposes nothing about other
  clients or the session, and Hyprland whitelists it.

**Session lock**
- No change: `lock_commit_logical_size` already uses the viewport, so a lock
  client (waylock) that attaches a 1x1 buffer with viewport `dst` equal to the
  output size passes the lock size check. Phase 2 adds a test.

---

## Phase 1 — A single-pixel buffer kind that renders as a 1x1 texture

**Goal:** `BufferContent` and `WlBuffer` can hold a single-pixel buffer and
both renderers draw it stretched. Nothing creates one yet; no behavior change.

### Steps

1. `src/buffer_content.rs`, `enum BufferBacking`: add a third variant after
   `Dmabuf { … }`:
   ```rust
       /// `wp_single_pixel_buffer_manager_v1`: one premultiplied pixel held in
       /// compositor memory as DRM `ARGB8888` bytes (`B, G, R, A`).
       SinglePixel { bgra: [u8; 4] },
   ```

2. Same file, after the `ShmSample` struct, add:
   ```rust
   /// Nearest 8-bit value of a channel that spans `0..=u32::MAX`.
   fn unorm32_to_unorm8(value: u32) -> u8 {
       let max = u64::from(u32::MAX);
       ((u64::from(value) * 255 + max / 2) / max) as u8
   }
   ```
   and change the doc of `ShmSample` from
   `/// One shared-memory sample. The bytes are borrowed from the buffer's pool.`
   to
   ```rust
   /// One CPU-side sample: bytes borrowed from the buffer's SHM pool, or the
   /// pixel of a single-pixel buffer.
   ```

3. Same file, `impl BufferContent`, after `new_dmabuf`, add:
   ```rust
       /// A 1x1 buffer from `wp_single_pixel_buffer_manager_v1.create_u32_rgba_buffer`.
       /// Each channel is rounded to 8 bits. The values stay premultiplied.
       pub fn new_single_pixel(r: u32, g: u32, b: u32, a: u32) -> Rc<Self> {
           let bgra = [
               unorm32_to_unorm8(b),
               unorm32_to_unorm8(g),
               unorm32_to_unorm8(r),
               unorm32_to_unorm8(a),
           ];
           Rc::new(Self {
               import_rejected: false,
               backing: BufferBacking::SinglePixel { bgra },
           })
       }
   ```

4. Same `impl`, update the exhaustive matches (exact new bodies):
   ```rust
       pub fn dimensions(&self) -> (i32, i32) {
           match &self.backing {
               BufferBacking::Shm { width, height, .. } => (*width as i32, *height as i32),
               BufferBacking::Dmabuf { dmabuf, .. } => (dmabuf.width, dmabuf.height),
               BufferBacking::SinglePixel { .. } => (1, 1),
           }
       }

       pub fn format(&self) -> &'static Format {
           match &self.backing {
               BufferBacking::Shm { format, .. } => format,
               BufferBacking::Dmabuf { dmabuf, .. } => dmabuf.format,
               BufferBacking::SinglePixel { bgra } => {
                   if bgra[3] == u8::MAX {
                       crate::drm::XRGB8888
                   } else {
                       ARGB8888
                   }
               }
           }
       }

       pub fn dmabuf(&self) -> Option<&DmaBuf> {
           match &self.backing {
               BufferBacking::Shm { .. } | BufferBacking::SinglePixel { .. } => None,
               BufferBacking::Dmabuf { dmabuf, .. } => Some(dmabuf),
           }
       }

       pub fn y_inverted(&self) -> bool {
           match &self.backing {
               BufferBacking::Shm { .. } | BufferBacking::SinglePixel { .. } => true,
               BufferBacking::Dmabuf { y_inverted, .. } => *y_inverted,
           }
       }

       /// dma-buf and single-pixel buffers accept `wp_linux_drm_syncobj_surface_v1`
       /// points. A single pixel has no client storage; its release point is
       /// signaled when the buffer is retired, like a dma-buf's.
       pub fn supports_explicit_sync(&self) -> bool {
           matches!(self.backing, BufferBacking::Dmabuf { .. } | BufferBacking::SinglePixel { .. })
       }
   ```
   In `base_tex_transform`, change the first arm to
   `BufferBacking::Shm { .. } | BufferBacking::SinglePixel { .. } => crate::transform::Mat3::identity(),`
   (the `Dmabuf` arm is unchanged). Leave `begin_capture_write`,
   `copy_shm_square_argb`, `shm_cursor_argb8888` as they are (their
   `let … else` already rejects the new variant).

5. Same `impl`, replace `shm_sample` with:
   ```rust
       /// CPU pixels for one sample: an SHM buffer's pool bytes (the client can
       /// rewrite them between commits) or a single-pixel buffer's color.
       pub(crate) fn shm_sample(&self) -> Option<ShmSample<'_>> {
           match &self.backing {
               BufferBacking::Shm { offset, width, height, stride, format, mem } => {
                   let bytes = stride.saturating_mul(*height);
                   let end = offset.checked_add(bytes)?;
                   if end > mem.len() {
                       return None;
                   }
                   Some(ShmSample {
                       bytes: mem.bytes_at(*offset, bytes),
                       width: *width as i32,
                       height: *height as i32,
                       stride: *stride,
                       fourcc: format.drm,
                   })
               }
               BufferBacking::SinglePixel { bgra } => Some(ShmSample {
                   bytes: bgra.as_slice(),
                   width: 1,
                   height: 1,
                   stride: 4,
                   fourcc: self.format().drm,
               }),
               BufferBacking::Dmabuf { .. } => None,
           }
       }
   ```
   No change in `src/drm.rs` in this phase: `import_client_texture` already
   uploads any `shm_sample()` with `import_shm`.

6. `src/wayland_objects/wl_buffer.rs`, `impl WlBuffer`, after `new_dmabuf`, add:
   ```rust
       /// `wp_single_pixel_buffer_manager_v1.create_u32_rgba_buffer`.
       pub fn new_single_pixel(id: WlBufferId, r: u32, g: u32, b: u32, a: u32) -> Self {
           Self { id, content: BufferContent::new_single_pixel(r, g, b, a) }
       }
   ```
   (`src/wayland_objects/mod.rs` has `#![allow(unused)]`, so this unused
   constructor does not warn, and it keeps `BufferContent::new_single_pixel`
   live. If `cargo build` nevertheless warns that `new_single_pixel` is never
   used, stop and report.)

### Tests

7. `src/buffer_content.rs` has no test module: create one at the end of the file:
   ```rust
   #[cfg(test)]
   mod tests {
       use super::{unorm32_to_unorm8, BufferContent, CaptureBufferError, IconBufferError};

       #[test]
       fn unorm32_channels_round_to_the_nearest_byte() {
           assert_eq!(unorm32_to_unorm8(0), 0);
           assert_eq!(unorm32_to_unorm8(u32::MAX), 255);
           assert_eq!(unorm32_to_unorm8(0x0101_0101), 1);
           assert_eq!(unorm32_to_unorm8(0x7fff_ffff), 127);
           assert_eq!(unorm32_to_unorm8(0x8000_0000), 128);
       }

       #[test]
       fn an_opaque_single_pixel_is_a_one_by_one_xrgb_sample() {
           let content = BufferContent::new_single_pixel(u32::MAX, 0, 0, u32::MAX);
           assert_eq!(content.dimensions(), (1, 1));
           assert!(!content.format().has_alpha);
           let sample = content.shm_sample().expect("single pixel sample");
           assert_eq!(sample.bytes, &[0_u8, 0, 255, 255][..]);
           assert_eq!((sample.width, sample.height, sample.stride), (1, 1, 4));
           assert_eq!(sample.fourcc, crate::drm::XRGB8888.drm);
       }

       #[test]
       fn a_translucent_single_pixel_keeps_premultiplied_values() {
           let half = 0x8000_0000;
           let content = BufferContent::new_single_pixel(half, 0, 0, half);
           assert!(content.format().has_alpha);
           let sample = content.shm_sample().expect("single pixel sample");
           assert_eq!(sample.bytes, &[0_u8, 0, 128, 128][..]);
           assert_eq!(sample.fourcc, crate::drm::ARGB8888.drm);
       }

       #[test]
       fn a_single_pixel_syncs_explicitly_but_never_scans_out_or_takes_a_capture() {
           let content = BufferContent::new_single_pixel(0, 0, 0, u32::MAX);
           assert!(content.dmabuf().is_none());
           assert!(content.supports_explicit_sync());
           assert!(!content.import_rejected());
           assert_eq!(content.base_tex_transform(), crate::transform::Mat3::identity());
           assert_eq!(content.begin_capture_write(1, 1).unwrap_err(), CaptureBufferError::NotShm);
           assert_eq!(content.copy_shm_square_argb().unwrap_err(), IconBufferError::NotShm);
           assert!(content.shm_cursor_argb8888().is_none());
       }
   }
   ```

8. `src/render/vulkan/compare.rs` (this file is itself the test module,
   `#[cfg(test)] mod compare;`): add after
   `vulkan_draws_a_texture_when_the_frame_also_has_an_effect`:
   ```rust
   #[test]
   fn a_single_pixel_buffer_fills_its_destination_in_both_renderers() {
       let Some(mut pair) = pair() else {
           eprintln!("skipping single-pixel fill: no matching DRM node");
           return;
       };
       let content =
           crate::buffer_content::BufferContent::new_single_pixel(0, u32::MAX, 0, u32::MAX);
       let want = [0_u8, 255, 0, 255];
       let sample = content.shm_sample().expect("single pixel sample");
       for renderer in [&mut pair.gl, &mut pair.vulkan] {
           let texture = renderer
               .import_shm(ShmImage {
                   bytes: sample.bytes,
                   width: sample.width,
                   height: sample.height,
                   stride: sample.stride,
                   fourcc: sample.fourcc,
               })
               .expect("single pixel import");
           let bytes = paint(
               &mut **renderer,
               element(texture, 0, 0, 4, 3, u8::MAX, TextureMask::None),
               4,
               3,
           );
           for y in 0..3 {
               for x in 0..4 {
                   assert_close(pixel(&bytes, 4, x, y), &want, 1);
               }
           }
       }
   }
   ```
   It asserts that an opaque (`XRGB8888`) 1x1 upload stretched to 4x3 fills
   every pixel with the color on GL and on Vulkan. Translucent byte values are
   covered by the CPU test `a_translucent_single_pixel_keeps_premultiplied_values`
   (no GPU readback assumption about premultiplied texels). It skips without a
   render node, like its neighbours.

**Done when:** `cargo build` with no new warnings and `cargo test` pass (the
GPU test may print its skip line in the toolbox).

**Commit** (stage only this phase's files by name; message exactly):
```
Add a single-pixel kind to buffer contents

BufferContent can hold one premultiplied pixel, rounded to an ARGB8888 or
XRGB8888 byte quad, and hands it to the renderer as a 1x1 SHM sample.
It accepts explicit sync points like a dma-buf. Nothing creates one yet,
so behavior is unchanged.
```
Files: `src/buffer_content.rs`, `src/wayland_objects/wl_buffer.rs`,
`src/render/vulkan/compare.rs`.

---

## Phase 2 — The wp_single_pixel_buffer_manager_v1 global

**Goal:** advertise the global (also to sandboxed clients), create single-pixel
`wl_buffer`s, accept them on explicit-sync surfaces, document the buffer kind.

### Steps

1. Create `src/wayland_objects/wp_single_pixel_buffer_manager_v1.rs`:
   ```rust
   //! single-pixel-buffer-v1: 1x1 `wl_buffer`s holding one premultiplied color.

   use crate::{
       clients::{Client, ClientDispatcher, RawRequest},
       globals::Global,
       object::{Object, Parser, RequestResult},
       protocol_generated::{
           wp_single_pixel_buffer_manager_v1, Constants, NewId, WaylandId,
           WpSinglePixelBufferManagerV1Id,
       },
       state::{GrabbedObject, State},
       wayland_objects::{wl_buffer::WlBuffer, wl_display::WlDisplay},
   };

   #[derive(Debug)]
   pub struct WpSinglePixelBufferManagerV1Global;

   impl WpSinglePixelBufferManagerV1Global {
       pub fn new() -> Box<dyn Global> {
           Box::new(Self)
       }
   }

   impl Global for WpSinglePixelBufferManagerV1Global {
       fn interface(&self) -> (&'static str, u32) {
           (
               WpSinglePixelBufferManagerV1::INTERFACE_NAME,
               WpSinglePixelBufferManagerV1::INTERFACE_VERSION,
           )
       }

       fn bind(
           &mut self,
           client: &mut Client,
           state: &mut State,
           id: NewId,
           _version: u32,
           _dispatcher: &mut ClientDispatcher,
       ) {
           client.insert_object(state, WpSinglePixelBufferManagerV1 { id: id.into() });
       }
   }

   /// Stateless factory. Its buffers outlive it.
   #[derive(Debug)]
   pub struct WpSinglePixelBufferManagerV1 {
       id: WpSinglePixelBufferManagerV1Id,
   }

   impl Object for WpSinglePixelBufferManagerV1 {
       fn id(&self) -> WaylandId {
           self.id.into()
       }

       fn on(
           self: GrabbedObject<Self>,
           client: &mut Client,
           state: &mut State,
           req: RawRequest,
           dispatcher: &mut ClientDispatcher,
       ) -> RequestResult {
           use wp_single_pixel_buffer_manager_v1::Request::*;

           match client.parse::<Self>(req, dispatcher)? {
               Destroy => {
                   client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
               }
               CreateU32RgbaBuffer { id, r, g, b, a } => {
                   client.insert_object(state, WlBuffer::new_single_pixel(id, r, g, b, a));
               }
           }
           Ok(())
       }
   }
   ```
   followed by the test module of step 8 (created in this new file).

2. `src/wayland_objects/mod.rs`:
   - add `pub mod wp_single_pixel_buffer_manager_v1;` between
     `pub mod wp_security_context_v1;` and `pub mod wp_tearing_control_manager_v1;`;
   - delete the stub line `{ wp_single_pixel_buffer_manager_v1, WpSinglePixelBufferManagerV1 },`
     inside `fake_obj! { … }`.

3. `src/globals.rs`:
   - in the `wayland_objects::{ … }` import, add
     `wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1Global,`
     (after the `wp_security_context_manager_v1::…` entry; `cargo fmt` places it);
   - in `Globals::initialize`, append `WpSinglePixelBufferManagerV1Global::new,`
     as the **last** entry, after `WpSecurityContextManagerV1Global::new,`.

4. `src/security_context.rs`:
   - `SANDBOX_ALLOWED_INTERFACES`: insert `"wp_single_pixel_buffer_manager_v1",`
     right after `"wp_viewporter",`;
   - test `the_allow_list_uses_generated_interface_names`: insert, right after
     the `WpViewporter` line,
     `<crate::wayland_objects::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1 as Constants>::INTERFACE_NAME,`
     (same position, the test compares the order);
   - test `allowed_globals_are_visible`: add
     `assert!(sandbox_may_see("wp_single_pixel_buffer_manager_v1"));`.

5. `src/wayland_objects/wl_surface.rs`, `WlSurface::validate_pending_sync`:
   change the message of the `UnsupportedBuffer` error from
   `"explicit sync currently only supports dma-buf wl_buffers"` to
   `"explicit sync supports only dma-buf and single-pixel wl_buffers"`.
   No other code change there.

6. `ARCHITECTURE.md`, section "13. Practical Reading Order for This Repository",
   replace item 8:
   ```
   8. `src/wayland_objects/wl_buffer.rs` and `src/wayland_objects/wl_shm*.rs`
      See where client image data enters the compositor.
   ```
   with:
   ```
   8. `src/wayland_objects/wl_buffer.rs`, `src/wayland_objects/wl_shm*.rs`, and `src/buffer_content.rs`
      See where client image data enters the compositor. A `BufferContent` is SHM, dma-buf, or a
      single pixel from `wp_single_pixel_buffer_manager_v1`. The single pixel is kept as one
      8-bit premultiplied `ARGB8888`/`XRGB8888` pixel and drawn as a stretched 1x1 texture
      (cached per DRM device in `src/render/single_pixel.rs`), so viewport scaling,
      alpha-modifier, color management and opacity work as for any texture. It is never scanned
      out and never a capture destination, accepts explicit sync points like a dma-buf, and is
      released like SHM.
   ```
   (The cache file named here is added in Phase 3; the sentence is written now
   so the docs land with the protocol.)

### Tests

7. `src/security_context.rs` (existing `mod tests`): the two edited tests above
   (`the_allow_list_uses_generated_interface_names`, `allowed_globals_are_visible`).

8. `src/wayland_objects/wp_single_pixel_buffer_manager_v1.rs`: create the test
   module at the end of the new file (fixture copied from
   `zwp_idle_inhibit_manager_v1.rs`):
   ```rust
   #[cfg(test)]
   mod tests {
       use std::collections::VecDeque;

       use crate::{
           clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest, Resolved},
           globals::{Global, Globals},
           object::{Object, RequestResult},
           protocol_generated::{Constants, NewId, WlBufferId, WpSinglePixelBufferManagerV1Id},
           test_support::{state_for_tests, test_client_and_dispatcher},
       };

       use super::{WpSinglePixelBufferManagerV1, WpSinglePixelBufferManagerV1Global};

       struct Fixture {
           state: crate::state::State,
           client: Client,
           dispatcher: crate::runner::Dispatcher,
           manager: Resolved<WpSinglePixelBufferManagerV1Id>,
       }

       fn new_fixture() -> Fixture {
           let mut state = state_for_tests();
           let (mut client, dispatcher) = test_client_and_dispatcher(1);
           let (manager, _) = client.insert_object(
               &mut state,
               WpSinglePixelBufferManagerV1 { id: WpSinglePixelBufferManagerV1Id::from(6) },
           );
           Fixture { state, client, dispatcher, manager }
       }

       fn dispatch(fixture: &mut Fixture, request_id: u16, words: &[u32]) -> RequestResult {
           let request = RawRequest {
               object_id: 6,
               request_id,
               arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
               fds: None,
           };
           let object = fixture.manager.object_id();
           let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
           client_dispatcher.set_requester_object_id_for_tests(6.into());
           fixture.state.objects.grab(object).on(
               &mut fixture.client,
               &mut fixture.state,
               request,
               &mut client_dispatcher,
           )
       }

       fn closed(fixture: &Fixture) -> bool {
           fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
               matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
           })
       }

       fn buffer_bytes(fixture: &Fixture, id: u32) -> Vec<u8> {
           let buffer = fixture
               .client
               .resolve(WlBufferId::from(id), &fixture.state)
               .expect("single-pixel wl_buffer");
           let content = buffer.rref(&fixture.state).content();
           assert_eq!(content.dimensions(), (1, 1));
           content.shm_sample().expect("single pixel sample").bytes.to_vec()
       }

       #[test]
       fn the_single_pixel_global_is_advertised_at_version_one() {
           let mut globals = Globals::new();
           globals.initialize();
           assert!(globals.contains_interface(WpSinglePixelBufferManagerV1::INTERFACE_NAME));

           let mut state = state_for_tests();
           let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
           let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
           let mut global = WpSinglePixelBufferManagerV1Global;
           global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
           assert!(client.contains_object(WpSinglePixelBufferManagerV1Id::from(6), &state));
           assert_eq!(
               WpSinglePixelBufferManagerV1Global.interface(),
               ("wp_single_pixel_buffer_manager_v1", 1)
           );
       }

       #[test]
       fn create_makes_an_opaque_one_by_one_buffer() {
           let mut fixture = new_fixture();
           dispatch(&mut fixture, 1, &[7, 0, u32::MAX, 0, u32::MAX]).unwrap();
           assert_eq!(buffer_bytes(&fixture, 7), vec![0, 255, 0, 255]);
           let buffer = fixture
               .client
               .resolve(WlBufferId::from(7), &fixture.state)
               .unwrap();
           assert!(!buffer.rref(&fixture.state).content().format().has_alpha);
           assert!(!closed(&fixture));
       }

       #[test]
       fn create_keeps_premultiplied_translucent_values() {
           let mut fixture = new_fixture();
           dispatch(&mut fixture, 1, &[7, 0x8000_0000, 0, 0, 0x8000_0000]).unwrap();
           assert_eq!(buffer_bytes(&fixture, 7), vec![0, 0, 128, 128]);
           let buffer = fixture
               .client
               .resolve(WlBufferId::from(7), &fixture.state)
               .unwrap();
           assert!(buffer.rref(&fixture.state).content().format().has_alpha);
           assert!(!closed(&fixture));
       }

       #[test]
       fn destroying_the_manager_leaves_its_buffers() {
           let mut fixture = new_fixture();
           dispatch(&mut fixture, 1, &[7, 0, 0, 0, u32::MAX]).unwrap();
           dispatch(&mut fixture, 0, &[]).unwrap();
           assert!(!fixture
               .client
               .contains_object(WpSinglePixelBufferManagerV1Id::from(6), &fixture.state));
           assert!(fixture
               .client
               .contains_object(WlBufferId::from(7), &fixture.state));
           assert!(!closed(&fixture));
       }
   }
   ```
   (`Object` is imported for `.on(…)`. If a name in this fixture differs from
   the idle-inhibit fixture it was copied from, stop and report.)

9. `src/wayland_objects/wl_surface.rs`, existing `mod tests`:
   - In `impl BufferLifetime` (`:9283`), add a method after `insert_buffer`:
     ```rust
             fn insert_single_pixel_buffer(&mut self, id: u32, rgba: [u32; 4]) -> Resolved<WlBufferId> {
                 let [r, g, b, a] = rgba;
                 let (resolved, _) = self.client.insert_object(
                     &mut self.state,
                     WlBuffer::new_single_pixel(WlBufferId::from(id), r, g, b, a),
                 );
                 resolved
             }
     ```
   - Add a free helper next to `buffer_release_was_sent`:
     ```rust
         /// A DRM render node for syncobj tests. `None` when the machine has none.
         fn render_node_for_sync_tests() -> Option<crate::drm::DrmFd> {
             let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir("/dev/dri")
                 .ok()?
                 .flatten()
                 .map(|entry| entry.path())
                 .filter(|path| {
                     path.file_name()
                         .and_then(|name| name.to_str())
                         .is_some_and(|name| name.starts_with("renderD"))
                 })
                 .collect();
             paths.sort();
             let file = paths.into_iter().find_map(|path| {
                 std::fs::OpenOptions::new().read(true).write(true).open(path).ok()
             })?;
             Some(crate::drm::DrmFd::from_owned(std::os::fd::OwnedFd::from(file)))
         }
     ```
   - Add these tests after `reused_buffer_id_gets_its_own_release`:
     ```rust
         #[test]
         fn a_single_pixel_buffer_takes_its_size_from_the_viewport() {
             let mut life = BufferLifetime::new();
             let buffer = life.insert_single_pixel_buffer(20, [0, 0, 0, u32::MAX]);
             life.surface.grab(&mut life.state).pending.viewport =
                 SurfaceViewport { src: None, dst: Some(SizeI { width: 100, height: 50 }) };
             life.commit_buffer(buffer);
             let surface = life.surface.grab(&mut life.state);
             let attached = surface.on_screen.buffer.as_ref().expect("buffer on screen");
             assert_eq!(attached.content.dimensions(), (1, 1));
             assert_eq!(surface.on_screen.logical_size, Some(SizeI { width: 100, height: 50 }));
         }

         #[test]
         fn a_single_pixel_lock_commit_is_sized_by_the_viewport() {
             let mut life = BufferLifetime::new();
             let buffer = life.insert_single_pixel_buffer(20, [0, 0, 0, u32::MAX]);
             let attached = crate::buffer_content::AttachedBuffer::resolve(&life.state, buffer)
                 .expect("single-pixel buffer");
             {
                 let mut surface = life.surface.grab(&mut life.state);
                 surface.pending.buffer = Some(Some(attached));
                 surface.pending.viewport =
                     SurfaceViewport { src: None, dst: Some(SizeI { width: 1920, height: 1080 }) };
             }
             assert_eq!(
                 life.surface.rref(&life.state).lock_commit_logical_size(&life.state),
                 Some(SizeI { width: 1920, height: 1080 })
             );
         }

         #[test]
         fn a_replaced_single_pixel_buffer_is_released() {
             let mut life = BufferLifetime::new();
             let first = life.insert_single_pixel_buffer(20, [u32::MAX, 0, 0, u32::MAX]);
             life.commit_buffer(first);
             let second = life.insert_single_pixel_buffer(21, [0, u32::MAX, 0, u32::MAX]);
             life.commit_buffer(second);
             life.release_retired();
             assert!(buffer_release_was_sent(&life.dispatcher, 20));
             assert!(!buffer_release_was_sent(&life.dispatcher, 21));
         }

         #[test]
         fn a_single_pixel_buffer_accepts_explicit_sync_and_signals_its_release() {
             use drm::control::Device as _;
             let Some(drm) = render_node_for_sync_tests() else {
                 eprintln!("skipping single-pixel explicit sync: no DRM render node");
                 return;
             };
             let (Ok(acquire_handle), Ok(release_handle)) =
                 (drm.create_syncobj(false), drm.create_syncobj(false))
             else {
                 eprintln!("skipping single-pixel explicit sync: no syncobj support");
                 return;
             };
             if drm.syncobj_timeline_signal(&[acquire_handle], &[2]).is_err() {
                 eprintln!("skipping single-pixel explicit sync: no timeline syncobjs");
                 return;
             }
             let acquire = crate::sync::SyncTimeline::new(drm.clone(), acquire_handle);
             let release = crate::sync::SyncTimeline::new(drm.clone(), release_handle);
             let release_signaled = |point: u64| {
                 drm.syncobj_timeline_wait(&[release_handle], &[point], 0, false, false, true)
                     .is_ok()
             };

             let mut life = BufferLifetime::new();
             let (syncobj, _) = life.client.insert_object(
                 &mut life.state,
                 WpLinuxDrmSyncobjSurfaceV1::new(WpLinuxDrmSyncobjSurfaceV1Id::from(30), life.surface),
             );
             life.surface
                 .grab(&mut life.state)
                 .set_syncobj_surface_object(syncobj)
                 .unwrap();

             let sync_points = |point: u64| SurfaceSyncState {
                 acquire: crate::sync::AcquireSync::TimelinePoint {
                     timeline: acquire.clone(),
                     point,
                 },
                 release: crate::sync::ReleasePoint::TimelinePoint {
                     timeline: release.clone(),
                     point,
                 },
             };
             let first = life.insert_single_pixel_buffer(20, [0, 0, 0, u32::MAX]);
             life.surface.grab(&mut life.state).pending.sync = sync_points(1);
             life.commit_buffer(first);
             assert!(!life.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
                 matches!(action, ClientManagerAction::Close { .. })
             }));
             assert!(life.surface.rref(&life.state).on_screen.buffer.is_some());
             assert!(!release_signaled(1));

             let second = life.insert_single_pixel_buffer(21, [u32::MAX, 0, 0, u32::MAX]);
             life.surface.grab(&mut life.state).pending.sync = sync_points(2);
             life.commit_buffer(second);
             life.release_retired();
             assert!(release_signaled(1));
             assert!(!release_signaled(2));
         }
     ```
     Notes for the implementer:
     - `SurfaceViewport`, `SizeI`, `SurfaceSyncState`, `ClientManagerAction`,
       `WpLinuxDrmSyncobjSurfaceV1`, `WpLinuxDrmSyncobjSurfaceV1Id`, `Resolved`,
       `WlBuffer`, `WlBufferId` are already imported by this test module.
     - The acquire timeline is signaled up to point 2 before the first commit,
       so both commits apply at once (`is_ready_now` is true) and no acquire
       waiter is started.
     - `a_replaced_single_pixel_buffer_is_released` fallback: if
       `buffer_release_was_sent(&life.dispatcher, 20)` is false with the
       `BufferLifetime` fixture, rewrite only that test on the pattern of
       `destroying_a_surface_discards_its_queued_updates` (`:10150`):
       `test_client_and_dispatcher(9)`, `insert_plain_root(&mut client, &mut state, 1)`,
       insert ids 20 and 21 with
       `client.insert_object(&mut state, WlBuffer::new_single_pixel(WlBufferId::from(20), u32::MAX, 0, 0, u32::MAX))`
       (and 21), then `surface_request(…, WlSurfaceId::from(1), 1, &[20, 0, 0])`
       (attach), `surface_request(…, 6, &[])` (commit), the same for 21, then
       `surface_request(…, 0, &[])` (destroy the surface, which discards and
       releases), and assert `buffer_release_was_sent(&dispatcher, 20)` and
       `buffer_release_was_sent(&dispatcher, 21)`. Keep the test name.
     - If the explicit-sync test is disconnected with `unsupported_buffer`,
       Phase 1 step 4 was not applied; if it fails any other way, stop and
       report.

**Done when:** `cargo build` with no new warnings and `cargo test` pass;
`grep -n wp_single_pixel_buffer_manager_v1 src/wayland_objects/mod.rs` shows
only the `pub mod` line.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise wp_single_pixel_buffer_manager_v1

Clients can create 1x1 wl_buffers from four premultiplied u32 channels and
stretch them with wp_viewporter. They accept explicit sync points like a
dma-buf. The global is also offered to sandboxed clients, since it only
creates buffers in the client's own namespace.
```
Files: `src/wayland_objects/wp_single_pixel_buffer_manager_v1.rs` (new),
`src/wayland_objects/mod.rs`, `src/globals.rs`, `src/security_context.rs`,
`src/wayland_objects/wl_surface.rs`, `ARCHITECTURE.md`.

---

## Phase 3 — Cache single-pixel textures per renderer

**Goal:** a single-pixel surface no longer uploads a texture every frame
(on Vulkan each upload is a blocking submit). One 1x1 texture per distinct
color is kept per `Drm`, most recently used first, at most 64.

### Steps

1. `src/buffer_content.rs`, `impl BufferContent`, after `shm_sample`, add:
   ```rust
       /// The `ARGB8888` bytes of a single-pixel buffer, `None` for other kinds.
       pub(crate) fn single_pixel_bgra(&self) -> Option<[u8; 4]> {
           match self.backing {
               BufferBacking::SinglePixel { bgra } => Some(bgra),
               BufferBacking::Shm { .. } | BufferBacking::Dmabuf { .. } => None,
           }
       }
   ```

2. Create `src/render/single_pixel.rs`:
   ```rust
   //! One 1x1 texture per single-pixel color, per renderer.

   use std::rc::Rc;

   use drm::buffer::DrmFourcc;

   use crate::render::{Renderer, RendererError, ShmImage, Texture};

   /// Distinct colors kept per renderer. A client cycling colors cannot grow it.
   pub(crate) const SINGLE_PIXEL_TEXTURE_CAPACITY: usize = 64;

   /// Textures for `wp_single_pixel_buffer_manager_v1` colors, most recently
   /// used first. Owned next to the renderer that created them and dropped
   /// before it.
   #[derive(Debug, Default)]
   pub(crate) struct SinglePixelTextures {
       entries: Vec<([u8; 4], Rc<dyn Texture>)>,
   }

   impl SinglePixelTextures {
       /// The texture for `bgra` (`ARGB8888` bytes), uploaded on first use.
       pub(crate) fn get_or_upload(
           &mut self,
           renderer: &mut dyn Renderer,
           bgra: [u8; 4],
       ) -> Result<Rc<dyn Texture>, RendererError> {
           if let Some(index) = self.entries.iter().position(|(key, _)| *key == bgra) {
               let entry = self.entries.remove(index);
               let texture = Rc::clone(&entry.1);
               self.entries.insert(0, entry);
               return Ok(texture);
           }
           let fourcc = if bgra[3] == u8::MAX {
               DrmFourcc::Xrgb8888
           } else {
               DrmFourcc::Argb8888
           };
           let texture = renderer.import_shm(ShmImage {
               bytes: &bgra,
               width: 1,
               height: 1,
               stride: 4,
               fourcc,
           })?;
           if self.entries.len() >= SINGLE_PIXEL_TEXTURE_CAPACITY {
               // Dropping a GLES texture deletes a GPU object.
               renderer.make_current();
               self.entries.truncate(SINGLE_PIXEL_TEXTURE_CAPACITY - 1);
           }
           self.entries.insert(0, (bgra, Rc::clone(&texture)));
           Ok(texture)
       }

       #[cfg(test)]
       pub(crate) fn len(&self) -> usize {
           self.entries.len()
       }
   }
   ```
   followed by the test module of step 7 (created in this new file).

3. `src/render/mod.rs`: add `pub(crate) mod single_pixel;` after
   `mod shader_source;`.

4. `src/drm.rs`, `struct Drm`: add a field **immediately before**
   `renderer: Box<dyn Renderer>,`:
   ```rust
       /// 1x1 textures of single-pixel buffers. Declared before `renderer` so the
       /// textures drop first, while `Drm::drop` keeps the context current.
       single_pixel_textures: crate::render::single_pixel::SinglePixelTextures,
   ```
   and in `Drm::new`, in the `let mut drm_backend = Self { … }` literal, add
   `single_pixel_textures: Default::default(),` before `renderer,`.
   (`Drm` is built nowhere else: `grep -n "scanout_feedback_dirty: false" src/drm.rs`
   has one hit. If there are more, add the field there too.)

5. `src/drm.rs`, `fn import_client_texture`: after the `import_rejected()`
   early return and before `if let Some(dmabuf) = buffer.dmabuf() {`, insert:
   ```rust
       if let Some(bgra) = buffer.single_pixel_bgra() {
           return match drm.single_pixel_textures.get_or_upload(drm.renderer.as_mut(), bgra) {
               Ok(texture) => Some(texture),
               Err(error) => {
                   log::warn!("failed to upload single-pixel wl_buffer: {error}");
                   None
               }
           };
       }
   ```
   (Both callers, `push_scene_items_from_snapshots` and
   `realize_closing_texture`, go through this function, so both use the cache.)

6. `src/render/mock.rs`, `impl MockRenderer`, after `output_import_count`, add:
   ```rust
       pub(crate) fn shm_import_count(&self) -> usize {
           self.calls
               .borrow()
               .iter()
               .filter(|call| **call == Call::ImportShm)
               .count()
       }
   ```

### Tests

7. `src/render/single_pixel.rs`: create the test module at the end of the file:
   ```rust
   #[cfg(test)]
   mod tests {
       use super::{SinglePixelTextures, SINGLE_PIXEL_TEXTURE_CAPACITY};
       use crate::render::mock::MockRenderer;

       fn color(index: usize) -> [u8; 4] {
           [index as u8, 0, 0, 255]
       }

       #[test]
       fn the_same_color_is_uploaded_once() {
           let mut renderer = MockRenderer::default();
           let mut cache = SinglePixelTextures::default();
           cache.get_or_upload(&mut renderer, color(1)).unwrap();
           cache.get_or_upload(&mut renderer, color(1)).unwrap();
           assert_eq!(renderer.shm_import_count(), 1);
           assert_eq!(cache.len(), 1);
       }

       #[test]
       fn distinct_colors_each_get_a_texture() {
           let mut renderer = MockRenderer::default();
           let mut cache = SinglePixelTextures::default();
           cache.get_or_upload(&mut renderer, color(1)).unwrap();
           cache.get_or_upload(&mut renderer, [0, 0, 0, 128]).unwrap();
           assert_eq!(renderer.shm_import_count(), 2);
           assert_eq!(cache.len(), 2);
       }

       #[test]
       fn the_least_recently_used_color_is_evicted_at_capacity() {
           let mut renderer = MockRenderer::default();
           let mut cache = SinglePixelTextures::default();
           for index in 0..SINGLE_PIXEL_TEXTURE_CAPACITY {
               cache.get_or_upload(&mut renderer, color(index)).unwrap();
           }
           // Touch color 0 so color 1 becomes the oldest.
           cache.get_or_upload(&mut renderer, color(0)).unwrap();
           cache
               .get_or_upload(&mut renderer, color(SINGLE_PIXEL_TEXTURE_CAPACITY))
               .unwrap();
           assert_eq!(cache.len(), SINGLE_PIXEL_TEXTURE_CAPACITY);
           assert!(renderer.made_current());
           let imports = renderer.shm_import_count();
           cache.get_or_upload(&mut renderer, color(0)).unwrap();
           assert_eq!(renderer.shm_import_count(), imports, "color 0 stayed cached");
           cache.get_or_upload(&mut renderer, color(1)).unwrap();
           assert_eq!(renderer.shm_import_count(), imports + 1, "color 1 was evicted");
       }
   }
   ```
   (`MockRenderer::made_current` exists in `src/render/mock.rs`.
   `SINGLE_PIXEL_TEXTURE_CAPACITY` is 64, so `index as u8` is distinct for
   0..=64.)

**Done when:** `cargo build` with no new warnings and `cargo test` pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Cache single-pixel buffer textures per DRM device

A single-pixel surface uploaded a 1x1 texture every frame, a blocking
submit on Vulkan. Keep one texture per color next to the renderer, most
recently used first, at most 64, dropped before the renderer. Rendering
output is unchanged.
```
Files: `src/buffer_content.rs`, `src/render/single_pixel.rs` (new),
`src/render/mod.rs`, `src/render/mock.rs`, `src/drm.rs`.

---

## Open questions (DEFAULTs taken, the implementer does not wait on these)

1. Precision: channels are rounded to 8 bits. DEFAULT: 8 bits (works on GLES 2,
   matches Hyprland, a flat color does not band). A later change could upload
   `Abgr16161616f` when `renderer.accepts_shm_format` allows it, if HDR clients
   ever need finer solid colors.
2. Explicit sync: DEFAULT accepted (`supports_explicit_sync()` is true for a
   single pixel), like Hyprland and jay; the spec allows supporting more buffer
   types than dma-buf. The release point is signaled when the buffer is
   retired, on the same path as dma-buf.
3. Release: released when replaced, after the next presented frame, like SHM
   in tema. DEFAULT: no early release at commit (Hyprland releases synchronous
   buffers at commit; with no client memory both are correct; tema keeps one
   release path).
4. Toplevel icon: rejected with `invalid_buffer` (spec requires `wl_shm`; jay
   accepts it). DEFAULT: follow the spec.
5. Cursor: a single-pixel cursor surface is drawn as a software cursor, never on
   the cursor plane, and cursor capture sessions report no image for it.
   DEFAULT: accepted; it is a corner case.
6. Texture cache size: DEFAULT 64 colors per DRM device, LRU.
