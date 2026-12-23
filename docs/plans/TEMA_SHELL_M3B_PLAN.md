# `tema-shell` M3b Plan — Live Workspace Previews (`ext-image-copy-capture-v1`)

Add `ext-foreign-toplevel-list-v1`, `ext-image-capture-source-v1`, and `ext-image-copy-capture-v1` client support to `WaylandClient`, build the animated Slide/Scale/Fade/Glide `WorkspacePreviewView` (`ui/preview.rs`), and wire hover-triggered live window thumbnail previews with click-to-focus (`tema_ipc.focus_window`) into `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D8, and M3b).
- Base branch & commit: `tema-shell` (`111844e`, M3a complete).
- Protocol XMLs verified in `protocols/wayland-protocols/staging/{ext-foreign-toplevel-list,ext-image-capture-source,ext-image-copy-capture}/`.

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M3b)
- `crates/tema-shell/src/wayland/{proto,client,shm}.rs`
- `crates/tema-shell/src/render/scene.rs` (`GlesRenderer::upload_rgba_texture`, `draw_texture`)
- `crates/tema-shell/src/ui/{anim,layout,bar}.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M3b is done:**
- Pure-Rust Wayland wire support for:
  - `ext_foreign_toplevel_list_v1` (v1) + `ext_foreign_toplevel_handle_v1` (tracks live `identifier`, `title`, `app_id`, `closed`, including server-allocated `new_id >= 0xff000000` cleanup).
  - `ext_foreign_toplevel_image_capture_source_manager_v1` (v1) + `ext_image_capture_source_v1`.
  - `ext_image_copy_capture_manager_v1` (v1) + `ext_image_copy_capture_session_v1` + `ext_image_copy_capture_frame_v1`.
- On-demand window thumbnail capture (`wl_shm` `ARGB8888` / `XRGB8888` capture buffers decoded to straight `RGBA8` — un-premultiplying `ARGB8888` pixels when `0 < a < 255` so `GlesRenderer::upload_rgba_texture` premultiplies once accurately — compatible with every `tema` renderer with zero modifier negotiation failures).
- Animated `WorkspacePreviewView` (`ui/preview.rs`):
  - Shows all windows on the hovered workspace (filtered by `bar.output_name` when `window.output.is_some()`, matched via `Window::workspace_index` and `Window::foreign_toplevel_id`), arranged in a horizontal card row (`card_width` from `BarModule::Workspaces`).
  - Slide + Scale + Fade open animation (`CubicBezier::EASE_OUT_EXPO`, 180 ms) + Smooth Workspace Glide (`glide_x()` driving `set_layer_margins` + `set_layer_size`) when hovering between workspace badges.
  - Clicking a window card calls `tema_ipc.focus_window(window.id)` and closes the preview popup.
- Zero idle cost: capture sessions and preview overlay surface are created **only** while hovering a workspace badge or the preview popup, and destroyed immediately on leave (after 180 ms grace timer) or click.

**What is out of scope:**
- Zero-copy DMA-BUF `EGL_OES_EGL_image_external` capture optimization (can be added as a fast path later without changing `WorkspacePreviewView`).

## Versions

No new crate dependencies.

## Dependency graph

- **Phase 1** (`ext-foreign-toplevel-list-v1` + `ext-image-copy-capture-v1` wire codecs, `ShmCaptureBuffer`, & `WaylandClient` capture + `set_layer_size` helpers)
  - Touches: `crates/tema-shell/src/wayland/proto.rs`, `crates/tema-shell/src/wayland/client.rs`, `crates/tema-shell/src/wayland/shm.rs`, `crates/tema-shell/src/bin/tema-shell.rs` (stub arms), `crates/tema-shell/src/bin/tema-lock.rs` (stub arms)
- **Phase 2** (`WorkspacePreviewView` layout, Slide/Scale/Fade/Glide animations, `glide_x()`, thumbnail painting & click-to-focus hit-testing) — depends on Phase 1
  - Touches: `crates/tema-shell/src/ui/preview.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 3** (Live capture orchestration, hover workspace trigger, 180 ms grace timer, and click-to-focus in `tema-shell`) — depends on Phase 2
  - Touches: `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: `ext-foreign-toplevel-list-v1` & `ext-image-copy-capture-v1` client support

- **Goal:** Add wire codecs, `ShmCaptureBuffer` (straight `RGBA8` decode), and `WaylandClient` capture session/frame + `set_layer_size` methods.
- **Edit:**
  - `crates/tema-shell/src/wayland/proto.rs`
  - `crates/tema-shell/src/wayland/shm.rs`
  - `crates/tema-shell/src/wayland/client.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs` (no-op `ShellEvent` arms so all bins compile)
  - `crates/tema-shell/src/bin/tema-lock.rs` (no-op `ShellEvent` arms so all bins compile)

### Contracts

In `crates/tema-shell/src/wayland/proto.rs` (following `req`/`evt`/`Event`/`decode` returning `EncodedMessage`, matching exact XML opcodes):
- `ext_foreign_toplevel_list_v1`: `INTERFACE = "ext_foreign_toplevel_list_v1"`, req `stop` (0), `destroy` (1); evt `toplevel(new_id: u32)` (0), `finished` (1).
- `ext_foreign_toplevel_handle_v1`: req `destroy` (0); evt `closed` (0), `done` (1), `title(String)` (2), `app_id(String)` (3), `identifier(String)` (4).
- `ext_image_capture_source_v1`: req `destroy` (0).
- `ext_foreign_toplevel_image_capture_source_manager_v1`: `INTERFACE = "ext_foreign_toplevel_image_capture_source_manager_v1"`, req `create_source(source_id: u32, toplevel_handle_id: u32)` (0), `destroy` (1).
- `ext_image_copy_capture_manager_v1`: `INTERFACE = "ext_image_copy_capture_manager_v1"`, req `create_session(session_id: u32, source_id: u32, options: u32)` (0), `destroy` (2).
- `ext_image_copy_capture_session_v1`: req `create_frame(frame_id: u32)` (0), `destroy` (1); evt `buffer_size(w: u32, h: u32)` (0), `shm_format(fmt: u32)` (1), `dmabuf_device(Vec<u8>)` (2), `dmabuf_format(fmt: u32, Vec<u8>)` (3), `done` (4), `stopped` (5).
- `ext_image_copy_capture_frame_v1`: req `destroy` (0), `attach_buffer(buffer_id: u32)` (1), `damage_buffer(x: i32, y: i32, width: i32, height: i32)` (2), `capture` (3); evt `transform(u32)` (0), `damage(x: i32, y: i32, width: i32, height: i32)` (1), `presentation_time(u32, u32, u32)` (2), `ready` (3), `failed(reason: u32)` (4).

In `crates/tema-shell/src/wayland/shm.rs`:
- `pub struct ShmCaptureBuffer`: owns an `OwnedFd` memfd + `mmap`ped pixel slice (`*mut u8`, unmapped in `Drop`), `pub buffer_id: u32`, `pub width: u32`, `pub height: u32`, `pub format: u32` (`FORMAT_ARGB8888 = 0` or `FORMAT_XRGB8888 = 1`).
  - `pub fn create(socket: &mut WaylandSocket, wl_shm_id: u32, width: u32, height: u32, format: u32) -> Result<Self, WireError>`
  - `pub fn read_rgba(&self) -> Vec<u8>`: converts little-endian `BGRA`/`BGRX` pixels into **straight `RGBA8`** (for `FORMAT_XRGB8888`: `[r, g, b, 255]`; for `FORMAT_ARGB8888`: un-premultiplies `r/g/b` by `a` when `0 < a < 255` as `((c as u32 * 255 + (a as u32 / 2)) / a as u32).min(255) as u8`, `[0, 0, 0, 0]` when `a == 0`, so `GlesRenderer::upload_rgba_texture` premultiplies cleanly without double-premultiplication!).

In `crates/tema-shell/src/wayland/client.rs`:
- `pub struct ForeignToplevelInfo { pub handle_id: u32, pub identifier: String, pub title: String, pub app_id: String }`
- `pub struct CaptureConstraints { pub width: u32, pub height: u32, pub shm_formats: Vec<u32> }`
- New `ShellEvent` variants:
  - `ToplevelUpdated(ForeignToplevelInfo)`
  - `ToplevelClosed { handle_id: u32, identifier: String }`
  - `CaptureConstraints { session_id: u32, constraints: CaptureConstraints }`
  - `CaptureFrameReady { frame_id: u32 }`
  - `CaptureFrameFailed { frame_id: u32, reason: u32 }`
  - `CaptureSessionStopped { session_id: u32 }`
- Optional registry binding of `ext_foreign_toplevel_list_v1`, `ext_foreign_toplevel_image_capture_source_manager_v1`, and `ext_image_copy_capture_manager_v1` (v1).
- Server-allocated `ext_foreign_toplevel_handle_v1` lifecycle: update internal `handle_id`/`identifier` map directly inside `dispatch_pending` (so toplevels announced during `connect_with_socket` roundtrips are retained!). On `ext_foreign_toplevel_handle_v1::Event::Closed`, send `ext_foreign_toplevel_handle_v1::destroy(handle_id)` and remove `handle_id` from `self.objects` immediately (do NOT recycle server-allocated IDs). Reset pending per-session `CaptureConstraints` when emitting `done`.
- Methods on `WaylandClient`:
  - `pub fn set_layer_size(&mut self, layer_surface_id: u32, width: u32, height: u32)` (sends `zwlr_layer_surface_v1::set_size`; caller commits)
  - `pub fn toplevel_handle_by_identifier(&self, identifier: &str) -> Option<u32>`
  - `pub fn can_capture_toplevels(&self) -> bool`
  - `pub fn create_toplevel_capture_session(&mut self, toplevel_handle_id: u32) -> Result<(u32, u32), WireError>` (returns `(source_id, session_id)`)
  - `pub fn create_capture_shm_buffer(&mut self, width: u32, height: u32, format: u32) -> Result<ShmCaptureBuffer, WireError>`
  - `pub fn start_capture_frame(&mut self, session_id: u32, buffer_id: u32, width: u32, height: u32) -> u32` (creates frame, `attach_buffer`, `damage_buffer(0, 0, width as i32, height as i32)`, `capture`, returns `frame_id`)
  - `pub fn destroy_capture_frame(&mut self, frame_id: u32)`
  - `pub fn destroy_capture_session(&mut self, source_id: u32, session_id: u32)`

### Tests

- `proto_encodes_and_decodes_foreign_toplevel_and_copy_capture`
- `shm_capture_buffer_converts_xrgb8888_and_argb8888_to_straight_rgba`
- `client_tracks_foreign_toplevel_identifier_and_capture_session`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell wayland::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add ext-foreign-toplevel-list-v1 and ext-image-copy-capture-v1 client support`

---

## Phase 2: Animated `WorkspacePreviewView` (`ui/preview.rs`)

- **Goal:** Implement the Slide + Scale + Fade + Smooth Workspace Glide preview popup layout, thumbnail card painter, `glide_x()` accessor, and click-to-focus hit-testing.
- **Edit:**
  - `crates/tema-shell/src/ui/preview.rs` (create)
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/ui/preview.rs`:
```rust
#[derive(Clone, Debug)]
pub struct PreviewCardData {
    pub window_id: u64,
    pub title: String,
    pub app_id: String,
    pub foreign_toplevel_id: Option<String>,
    pub focused: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewAction {
    FocusWindow(u64),
}
```
- `pub struct WorkspacePreviewView`:
  - Tracks `open_anim: AnimFloat` (0→1 over 180 ms `EASE_OUT_EXPO`), `glide_x: AnimFloat` (smooth horizontal glide over 160 ms `EASE_OUT_EXPO`), `last_layout: LayoutOutput`, `hit_actions: HashMap<HitId, PreviewAction>`, and `thumb_rects: Vec<(RectF, Option<String>)>` (extracted via reserved sentinel `HitId`s `u64::MAX - 100 - idx` and stripped from `last_layout.hit_rects`).
  - `pub fn new() -> Self` + `impl Default`
  - `pub fn open_or_glide(&mut self, target_x: f32, now: Instant)`
  - `pub fn glide_x(&self) -> f32` (returns current animated horizontal logical offset for `set_layer_margins`)
  - `pub fn step_animations(&mut self, now: Instant) -> bool`
  - `pub fn has_active_animations(&self) -> bool`
  - `pub fn preferred_size(card_count: usize, card_width: u32) -> (u32, u32)` (computes popup logical `(w, h)` for `1..=5` cards side-by-side)
  - `pub fn layout(&mut self, config: &ShellConfig, workspace_index: u32, cards: &[PreviewCardData], card_width: u32, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`
  - `pub fn build_and_render(&mut self, config: &ShellConfig, workspace_index: u32, cards: &[PreviewCardData], card_width: u32, textures: &HashMap<String, GlesTexture>, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`: paints cards via `last_layout`, then paints matching `GlesTexture` thumbnails inside each `thumb_rect` with aspect-preserving fit.
  - `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<PreviewAction>`

### Tests

- `preview_view_layouts_cards_extracts_thumb_rects_and_hit_tests_focus_window`
- `preview_view_open_and_glide_animations_settle`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell ui::preview::` pass with 0 warnings.

### Commit

`Add animated WorkspacePreviewView with thumbnail card layout and hit-testing`

---

## Phase 3: Live capture & hover workspace previews in `tema-shell`

- **Goal:** Wire hover-on-workspace-badge preview popup, live `ext-image-copy-capture-v1` thumbnail capture sessions, 180 ms grace timer, `FrameDone` glide animations, and click-to-focus into `tema-shell`.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Helper `workspaces_preview_settings(config: &ShellConfig) -> (bool, bool, u32)`: recursively searches `config.bar.{left, center, right}` (including `BarModule::Pill { children, .. }`) for `BarModule::Workspaces { preview_enabled, preview_live, card_width, .. }`, defaulting to `(true, true, 248)`.
2. Track `preview_popup: Option<PreviewSurface>` (declaring `textures: HashMap<String, GlesTexture>` and `targets` before `swapchain`, plus `frame_pending: bool`, `pointer_pos: Option<(f64, f64)>`, `close_at: Option<Instant>`, and active `CaptureJob`s `{ toplevel_id, source_id, session_id, frame_id: Option<u32>, shm_buf: Option<ShmCaptureBuffer> }`, cleaned up completely when the preview closes or switches workspace).
3. When hovering a `BarAction::SwitchWorkspace(ws_idx)` badge on a bar where `preview_enabled == true`:
   - Collect windows from `tema_ipc.state().windows` matching `w.workspace_index == Some(ws_idx)` and `(w.output.is_none() || w.output.as_deref() == Some(bar.output_name.as_str()))`.
   - If non-empty, open (or glide via `open_or_glide` + `client.set_layer_size` + `client.set_layer_margins`) `PreviewSurface` (`LAYER_OVERLAY`, anchored `LEFT | BOTTOM` or `LEFT | TOP`, margins clearing `bar_height + 10` px).
   - If `preview_live && client.can_capture_toplevels()`, start one-shot capture sessions for each card's `foreign_toplevel_id`; on `CaptureConstraints` (guarding `width > 0 && height > 0`), allocate `ShmCaptureBuffer` (preferring `FORMAT_XRGB8888` or `FORMAT_ARGB8888`) and call `start_capture_frame`; on `CaptureFrameReady`, upload straight RGBA to `GlesTexture`, destroy frame/session/source/buffer, and redraw `PreviewSurface`. On `CaptureFrameFailed` or `CaptureSessionStopped`, destroy frame/session/source/buffer and drop the `CaptureJob`.
4. Wire `ShellEvent::FrameDone` + `request_frame` for `preview_popup` while `view.has_active_animations()` (updating `set_layer_margins` with `view.glide_x().round() as i32` before presenting).
5. Include `preview_popup.close_at` (180 ms grace timer set on `PointerLeave` from bar/preview and cancelled on `PointerEnter` onto preview or workspace badge) in the `poll()` timeout calculation so the popup closes promptly when leaving onto the desktop.
6. On `PointerButton` `BTN_LEFT` inside `PreviewSurface`: if `hit_test` returns `Some(PreviewAction::FocusWindow(id))`, call `tema_ipc.focus_window(id)` and close `PreviewSurface`. Also close cleanly on Escape, `LayerClosed`, `OutputRemoved`, or shutdown.
7. Run full `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, and `cargo build --workspace --bins`.

### Done when

- All tests and workspace binary builds pass with 0 warnings.

### Commit

`Integrate live ext-image-copy-capture-v1 workspace previews in tema-shell`
