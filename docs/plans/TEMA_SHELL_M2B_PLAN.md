# `tema-shell` M2b Plan — `taffy` Layout, Animation Engine, Wallpaper, Bar Shell & Local Control IPC

Build the `taffy` Flexbox/Grid layout + hit-testing engine, vsync-driven Bezier/spring animation engine, transient popup click-outside backdrop, local control IPC (`tema-shell ctl`), GPU Wallpaper surface (`gradient` / `image` / `directory`), and styled per-output Bar shell driven by live KDL hot-reload.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2, 3, and M2b).
- Base branch & commit: `tema-shell` (`02d99d8`, M1 + M2a complete).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.1, 2.2, 2.3, D8, and M2b)
- `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/config.rs` (`ShellConfig`, `BarConfig`, `BarModule`, `ThemeConfig`, `WallpaperMode`)
- `crates/tema-shell/src/wayland/{proto,client}.rs` (`WaylandClient`, `LayerSurfaceIds`, `ShellEvent`, `Anchor`)
- `crates/tema-shell/src/render/{gbm,egl,text,scene}.rs` (`GlesRenderer`, `TextEngine`, `DmabufSwapchain`, `RoundedRectStyle`, `GradientKind`)
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M2b is done:**
- Declarative `UiNode` layout tree backed by `taffy 0.17.0` (Flexbox + Grid) with `cosmic-text` measurement and reverse-paint-order pointer hit-testing (`HitId`).
- Cubic-Bezier (including `[0.16, 1.0, 0.3, 1.0]`) and critically damped spring animation engine (`AnimClock`) driven strictly by `wl_surface.frame` callbacks (zero busy-looping when idle).
- `PopupBackdrop` helper that maps a transparent full-output `WlrLayer.Overlay` click-outside/Escape dismissal surface **only while a popup is open** and destroys it immediately on close.
- Local Unix control socket (`$XDG_RUNTIME_DIR/tema-shell.sock`) + `tema-shell ctl <reload|toggle-control-center|toggle-dnd|toggle-stats|quit>` CLI subcommand.
- GPU **Wallpaper** surface per output (`WlrLayer.Background`, `exclusive_zone = -1`, click-through empty `wl_region` input mask) supporting `gradient`, `image` (PNG/JPEG/WebP cover-fit), and `directory` modes.
- Styled per-output **Bar** surface (`WlrLayer.Top`, top/bottom per KDL + per-output overrides, Clear Navy / Graphite Ice / Tokyo Night presets, left/center/right `taffy`-laid-out pill containers with smooth hover border animations and live KDL reload).

**What is out of scope (deferred to later milestones):**
- Live `$TEMA_SOCK` workspace/window/title data and `ext-image-copy-capture-v1` workspace previews (M3a/M3b).
- `/proc`/`/sys` telemetry collector and Bento System Monitor (M4).
- PipeWire audio, UPower battery, MPRIS media, System Tray, Notifications, Control Center, Lock screen, Polkit, Greetd (M5a–M10b).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D4 | Raw EGL/GLES3 + `taffy` + `cosmic-text` for layout, text, and GPU rendering. |
| D8 | On-demand popup surfaces & transient click-outside backdrop (zero idle overlay buffers). |
| M2b | Local control socket at `$XDG_RUNTIME_DIR/tema-shell.sock` (mode `0600`, unlinked on drop) using newline-delimited JSON. |

## Versions

New crate dependencies (in `crates/tema-shell/Cargo.toml` only — root `tema` crate untouched):

| Crate | Exact Version | Where | Why |
|---|---|---|---|
| `taffy` | `0.17.0` (`default-features = false`, features `["std", "taffy_tree", "flexbox", "grid"]`) | `crates/tema-shell/Cargo.toml` | CSS Flexbox & Grid UI layout engine |
| `image` | `0.25.10` (`default-features = false`, features `["png", "jpeg", "webp"]`) | `crates/tema-shell/Cargo.toml` | PNG/JPEG/WebP wallpaper decoding without heavy codec/rayon deps |

Reused crates already in root `Cargo.lock`:
- `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`.

## Dependency graph

- **Phase 1** (M2b dependencies + `ui/` & `ctl` stubs + `WaylandClient` surface-destroy / input-region / margin helpers)
  - Touches: `Cargo.lock`, `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/ctl.rs` (stub), `crates/tema-shell/src/ui/{mod,layout,anim,backdrop,wallpaper,bar}.rs` (stubs), `crates/tema-shell/src/wayland/client.rs`
- **Phase 2** (`taffy` layout/hit-test engine + Bezier/spring animation engine) — depends on Phase 1, **runs in parallel with Phase 3** (zero Edit-list overlap!)
  - Touches: `crates/tema-shell/src/ui/layout.rs`, `crates/tema-shell/src/ui/anim.rs`
- **Phase 3** (Local control IPC `ctl.rs` + GPU Wallpaper `ui/wallpaper.rs`) — depends on Phase 1, **runs in parallel with Phase 2** (zero Edit-list overlap!)
  - Touches: `crates/tema-shell/src/ctl.rs`, `crates/tema-shell/src/ui/wallpaper.rs`
- **Phase 4** (`PopupBackdrop`, styled `Bar` shell, and full M2b `tema-shell` integration) — depends on Phases 2 and 3
  - Touches: `crates/tema-shell/src/ui/mod.rs`, `crates/tema-shell/src/ui/backdrop.rs`, `crates/tema-shell/src/ui/bar.rs`, `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: M2b deps, `ui/` + `ctl` stubs & `WaylandClient` surface helpers

- **Goal:** Add M2b dependencies and empty module stubs (so Phases 2 & 3 run in parallel with zero Edit-list overlap), and add `destroy_layer_surface`, `set_input_region`, and `set_layer_margins` to `WaylandClient`.
- **Edit:**
  - `Cargo.lock`
  - `crates/tema-shell/Cargo.toml`
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/ctl.rs` (create empty stub)
  - `crates/tema-shell/src/ui/mod.rs` (create stub)
  - `crates/tema-shell/src/ui/layout.rs` (create empty stub)
  - `crates/tema-shell/src/ui/anim.rs` (create empty stub)
  - `crates/tema-shell/src/ui/backdrop.rs` (create empty stub)
  - `crates/tema-shell/src/ui/wallpaper.rs` (create empty stub)
  - `crates/tema-shell/src/ui/bar.rs` (create empty stub)
  - `crates/tema-shell/src/wayland/client.rs`

### Contracts

In `crates/tema-shell/Cargo.toml` under `[dependencies]`:
```toml
image = { version = "0.25.10", default-features = false, features = ["png", "jpeg", "webp"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
taffy = { version = "0.17.0", default-features = false, features = ["std", "taffy_tree", "flexbox", "grid"] }
```

In `crates/tema-shell/src/lib.rs`:
```rust
pub mod config;
pub mod ctl;
pub mod render;
pub mod ui;
pub mod wayland;
pub use tema_ipc;
```

In `crates/tema-shell/src/ui/mod.rs`:
```rust
pub mod anim;
pub mod backdrop;
pub mod bar;
pub mod layout;
pub mod wallpaper;
```

New methods on `WaylandClient` (`crates/tema-shell/src/wayland/client.rs`):
- `pub fn destroy_layer_surface(&mut self, ids: &LayerSurfaceIds)`: destroys `viewport_id` (if `Some`), `fractional_scale_id` (if `Some`), `layer_surface_id`, and `surface_id` in that order, removing them from `self.objects` (and clearing `self.pointer_surface_id` if it matched `ids.surface_id`).
- `pub fn set_input_region(&mut self, surface_id: u32, rects: &[(i32, i32, i32, i32)])`: creates a `wl_region`, sends `wl_region::add(x, y, w, h)` for each `(x, y, w, h)` in `rects` (none for `&[]`, producing a click-through surface), sends `wl_surface::set_input_region(surface_id, region_id)`, and destroys `region_id` (caller commits).
- `pub fn set_layer_margins(&mut self, layer_surface_id: u32, top: i32, right: i32, bottom: i32, left: i32)`: sends `zwlr_layer_surface_v1::set_margin`.
- `pub fn create_solid_shm_buffer(&mut self, width: u32, height: u32, color: Rgba) -> Result<ShmBuffer, WireError>`: calls `ShmBuffer::create_solid(&mut self.socket, shm_id, width, height, color)`, inserts `ObjectKind::Buffer` into `self.objects`, and returns the `ShmBuffer` (callers present it with `present_buffer` and release it with `destroy_buffer`).

### Steps

1. Add M2b dependencies to `crates/tema-shell/Cargo.toml`, update `lib.rs`, and create the empty `ctl.rs` and `ui/*.rs` stubs.
2. Implement `destroy_layer_surface`, `set_input_region`, `set_layer_margins`, and `create_solid_shm_buffer` on `WaylandClient` in `crates/tema-shell/src/wayland/client.rs`.
3. Add a socket-pair unit test verifying `set_input_region` (`&[]` and non-empty), `set_layer_margins`, `create_solid_shm_buffer`, and `destroy_layer_surface` wire order.

### Tests

- `client_input_region_margins_and_destroy_layer_surface`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell wayland::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add M2b dependencies, UI/ctl stubs, and WaylandClient surface helpers`

---

## Phase 2: `taffy` layout/hit-test engine & Bezier/spring animation engine

- **Goal:** Implement the declarative `UiNode` layout & hit-testing tree (`taffy 0.17.0`) and the vsync-friendly cubic-Bezier / critically damped spring animation engine.
- **Edit:**
  - `crates/tema-shell/src/ui/layout.rs`
  - `crates/tema-shell/src/ui/anim.rs`

### Contracts

In `crates/tema-shell/src/ui/layout.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HitId(pub u64);

#[derive(Clone, Debug)]
pub enum UiBackground {
    None,
    RoundedRect(RoundedRectStyle),
    Gradient { radius: f32, gradient: GradientKind },
}

#[derive(Clone, Debug)]
pub struct TextSpec {
    pub text: String,
    pub font_family: String,
    pub font_size_px: f32,
    pub bold: bool,
    pub color: Rgba,
}

#[derive(Clone, Debug)]
pub enum UiContent {
    Container(Vec<UiNode>),
    Text(TextSpec),
}

#[derive(Clone, Debug)]
pub struct UiNode {
    pub style: taffy::Style,
    pub background: UiBackground,
    pub hit_id: Option<HitId>,
    pub content: UiContent,
}

#[derive(Clone, Debug)]
pub struct HitRect {
    pub id: HitId,
    pub rect: RectF,
}

#[derive(Clone, Debug)]
pub enum DrawOp {
    RoundedRect { rect: RectF, style: RoundedRectStyle },
    Gradient { rect: RectF, radius: f32, gradient: GradientKind },
    Text { x: f32, y: f32, shaped: ShapedText, color: Rgba },
}

#[derive(Clone, Debug, Default)]
pub struct LayoutOutput {
    pub draw_ops: Vec<DrawOp>,
    pub hit_rects: Vec<HitRect>,
}
```
Public API:
- `pub fn compute_layout(root: &UiNode, viewport_w: f32, viewport_h: f32, text: &mut TextEngine) -> LayoutOutput`:
  - Builds a `taffy::TaffyTree<()>` from `root`, measuring `UiContent::Text` leaves via `text.shape_line(...)` (storing the measured `ShapedText` so text is shaped only once per layout pass!), calls `taffy.compute_layout(root_id, Size { width: AvailableSpace::Definite(viewport_w), height: AvailableSpace::Definite(viewport_h) })`, walks the tree accumulating absolute `(x, y)` coordinates in paint order to emit `draw_ops` and `hit_rects`.
- `impl LayoutOutput`:
  - `pub fn hit_test(&self, x: f32, y: f32) -> Option<HitId>` (iterates `hit_rects` in reverse order so top-most child wins).
  - `pub fn paint(&self, renderer: &mut GlesRenderer, text: &mut TextEngine)` (calls `renderer.sync_text_atlas(text)` once, then dispatches every `DrawOp`).

In `crates/tema-shell/src/ui/anim.rs`:
```rust
#[derive(Clone, Copy, Debug)]
pub struct CubicBezier {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

impl CubicBezier {
    /// Matches StatsPill / WorkspacePreview easing curve.
    pub const EASE_OUT_EXPO: Self = Self { x1: 0.16, y1: 1.0, x2: 0.3, y2: 1.0 };
    pub const EASE_OUT_CUBIC: Self = Self { x1: 0.33, y1: 1.0, x2: 0.68, y2: 1.0 };
    pub fn sample(&self, t: f32) -> f32 { ... } // clamps t to [0,1], solves x(u)=t via Newton-Raphson with bisection fallback
}

#[derive(Clone, Copy, Debug)]
pub struct AnimFloat { /* from, to, current, start: Option<Instant>, duration: Duration, curve: CubicBezier */ }

impl AnimFloat {
    pub fn new(initial: f32, duration: Duration, curve: CubicBezier) -> Self
    pub fn set_target(&mut self, target: f32, now: Instant) // no-op if target == self.to
    pub fn snap(&mut self, value: f32)
    pub fn value(&self) -> f32
    pub fn is_active(&self) -> bool
    pub fn step(&mut self, now: Instant) -> bool // returns true if value changed
}

#[derive(Clone, Copy, Debug)]
pub struct SpringFloat { /* value, velocity, target, stiffness, damping */ }

impl SpringFloat {
    pub fn new(initial: f32, stiffness: f32, damping: f32) -> Self
    pub fn set_target(&mut self, target: f32)
    pub fn value(&self) -> f32
    pub fn is_active(&self) -> bool
    pub fn step(&mut self, dt_secs: f32) -> bool // clamped dt <= 0.05s, settles when |x-target| < 0.001 && |v| < 0.001
}

pub fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba
```

### Steps

1. Implement `crates/tema-shell/src/ui/layout.rs` using `taffy 0.17.0` (`TaffyTree`, `Style`, `AvailableSpace`, `Size`).
2. Implement `crates/tema-shell/src/ui/anim.rs` (`CubicBezier`, `AnimFloat`, `SpringFloat`, `lerp_rgba`).
3. Add unit tests for layout/hit-testing and animations.

### Tests

- `layout_positions_row_children_and_hit_test_prefers_topmost_child`
- `layout_measures_text_leaf_and_emits_text_draw_op`
- `cubic_bezier_endpoints_and_monotonic_progression`
- `anim_float_and_spring_float_converge_to_target_and_become_inactive`
- `lerp_rgba_interpolates_channels_and_clamps_t`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell ui::` pass with 0 warnings.

### Commit

`Add taffy layout/hit-test engine and Bezier/spring animation engine`

---

## Phase 3: Local control IPC (`ctl.rs`) & GPU Wallpaper (`ui/wallpaper.rs`)

- **Goal:** Implement the `$XDG_RUNTIME_DIR/tema-shell.sock` local control IPC server/client and the GPU wallpaper loader/renderer (`gradient`, `image`, `directory`).
- **Edit:**
  - `crates/tema-shell/src/ctl.rs`
  - `crates/tema-shell/src/ui/wallpaper.rs`

### Contracts

In `crates/tema-shell/src/ctl.rs`:
```rust
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case")]
pub enum CtlRequest {
    Reload,
    ToggleControlCenter,
    ToggleDnd,
    ToggleStats,
    Quit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CtlReply {
    Ok,
    Error { message: String },
}
```
Public API:
- `pub fn default_ctl_socket_path() -> PathBuf` (`$XDG_RUNTIME_DIR/tema-shell.sock`, else `/tmp/tema-shell.sock`).
- `pub fn parse_ctl_cli_arg(arg: &str) -> Result<CtlRequest, String>` (`"reload"`, `"toggle-control-center"`, `"toggle-dnd"`, `"toggle-stats"`, `"quit"`).
- `pub struct CtlServer`:
  - `pub fn bind(path: PathBuf) -> std::io::Result<Self>` (removes stale socket if present, binds non-blocking `UnixListener`, sets mode `0o600`).
  - `pub fn as_raw_fd(&self) -> RawFd`.
  - `pub fn drain_requests(&mut self) -> Vec<CtlRequest>` (accepts pending connections non-blockingly, sets a 200 ms read/write timeout on each accepted `UnixStream`, reads one `\n`-terminated line via `Read::take(4096)`, replies `CtlReply::Ok` or `CtlReply::Error` immediately, closes peer).
  - `Drop`: removes `self.path` (best-effort).
- `pub fn send_ctl_request(path: &Path, req: &CtlRequest) -> Result<CtlReply, String>` (connects, writes JSON line, reads reply line with a 2s timeout).

In `crates/tema-shell/src/ui/wallpaper.rs`:
```rust
#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub enum WallpaperSource {
    Gradient { inner: Rgba, outer: Rgba },
    Texture(GlesTexture),
}
```
Public API:
- `pub fn pick_directory_image(dir: &Path) -> Option<PathBuf>` (returns lexicographically first file with extension `png`, `jpg`, `jpeg`, or `webp`, case-insensitive).
- `pub fn decode_image_file(path: &Path) -> Result<DecodedImage, String>` (uses `image::ImageReader::open(path)?.with_guessed_format()?.decode()?.to_rgba8()`).
- `pub fn cover_fit_rect(img_w: f32, img_h: f32, dst_w: f32, dst_h: f32) -> RectF` (computes centered cover-fit destination rect preserving aspect ratio so the image fills `(dst_w, dst_h)` without distortion).
- `pub struct WallpaperRenderer`:
  - `pub fn from_config(mode: &WallpaperMode, renderer: &mut GlesRenderer) -> Self` (for `WallpaperMode::Gradient(colors)`, maps `colors.first()` → `inner` and `colors.last()` → `outer`, falling back to Clear Navy `#163d57` → `#0a141e` if empty; for `Image`/`Directory`, loads the decoded RGBA image into a `GlesTexture` and falls back cleanly to Clear Navy radial gradient `#163d57` → `#0a141e` with a warning log if loading fails).
  - `pub fn draw(&self, renderer: &mut GlesRenderer, width: f32, height: f32)` (draws full-bleed radial gradient centered at `(0.5, 0.5)` or cover-fit `GlesTexture`).

### Steps

1. Implement `crates/tema-shell/src/ctl.rs` (`CtlRequest`, `CtlReply`, `CtlServer`, `send_ctl_request`, `parse_ctl_cli_arg`).
2. Implement `crates/tema-shell/src/ui/wallpaper.rs` (`pick_directory_image`, `decode_image_file`, `cover_fit_rect`, `WallpaperRenderer`).
3. Add unit tests in both modules.

### Tests

- `ctl_server_and_client_round_trip_commands_and_reject_invalid_json` (temp socket dir test).
- `ctl_cli_parser_maps_all_subcommands_and_rejects_unknown`
- `wallpaper_cover_fit_rect_preserves_aspect_ratio_for_wide_and_tall_images`
- `wallpaper_pick_directory_image_selects_first_supported_image` (temp dir test with `.txt`, `.png`, `.webp`).
- `wallpaper_decode_image_file_decodes_in_memory_png` (writes a tiny valid 2×2 PNG to temp file and decodes it).

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell ctl::`, and `cargo test -p tema-shell ui::wallpaper::` pass with 0 warnings.

### Commit

`Add local control IPC socket and GPU wallpaper renderer`

---

## Phase 4: `PopupBackdrop`, styled `Bar` shell & M2b `tema-shell` integration

- **Goal:** Implement the transient `PopupBackdrop` dismissal helper, the `taffy`-laid-out animated `Bar` shell (left/center/right pills with hover animations and KDL hot-reload), and integrate Wallpaper + Bar + `CtlServer` + `tema-shell ctl` CLI into `crates/tema-shell/src/bin/tema-shell.rs`.
- **Edit:**
  - `crates/tema-shell/src/ui/mod.rs`
  - `crates/tema-shell/src/ui/backdrop.rs`
  - `crates/tema-shell/src/ui/bar.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/ui/backdrop.rs`:
- `pub struct PopupBackdrop`:
  - `pub fn new() -> Self` (starts unmapped: `None`).
  - `pub fn is_open(&self) -> bool`
  - `pub fn surface_id(&self) -> Option<u32>`
  - `pub fn open(&mut self, client: &mut WaylandClient, output_id: Option<u32>) -> Result<u32, WireError>`: maps a full-output `WlrLayer.Overlay` surface (`TOP | BOTTOM | LEFT | RIGHT`, `exclusive_zone = -1`, `KB_ON_DEMAND`, namespace `"tema-shell-backdrop"`); attaches a 1×1 transparent `wl_shm` buffer on configure so pointer clicks outside the popup hit it cleanly without allocating a full-screen GPU buffer!
  - `pub fn handle_configure(&mut self, client: &mut WaylandClient, surface_id: u32, serial: u32, width: u32, height: u32) -> Result<bool, WireError>`: returns `Ok(false)` if `surface_id` does not match the open backdrop; otherwise destroys any prior backdrop `ShmBuffer` via `client.destroy_buffer`, and if `ids.viewport_id.is_some()` allocates a 1×1 transparent `ShmBuffer` via `client.create_solid_shm_buffer(1, 1, Rgba::new(0, 0, 0, 0))` and presents it stretched to `(width.max(1), height.max(1))` via `client.present_buffer(&ids, Some(serial), buf.buffer_id, width.max(1), height.max(1), 1, 1)` (else falls back to `client.ack_and_present_solid(&ids, Some(serial), width.max(1), height.max(1), 120, Rgba::new(0, 0, 0, 0))`), returning `Ok(true)`.
  - `pub fn close(&mut self, client: &mut WaylandClient)` (destroys any stored `ShmBuffer` via `client.destroy_buffer` and calls `client.destroy_layer_surface`, leaving zero mapped surfaces when closed).

In `crates/tema-shell/src/ui/bar.rs`:
- `pub struct BarView`:
  - Owns per-pill `AnimFloat` hover-border interpolators (`CubicBezier::EASE_OUT_CUBIC`, 120 ms) and last `LayoutOutput`.
  - `pub fn new() -> Self`
  - `pub fn set_hovered(&mut self, hit: Option<HitId>, now: Instant) -> bool` (updates hover animation targets, returns `true` if redraw needed).
  - `pub fn step_animations(&mut self, now: Instant) -> bool`
  - `pub fn has_active_animations(&self) -> bool`
  - `pub fn layout(&mut self, config: &ShellConfig, bar_cfg: &BarConfig, output_name: &str, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`:
    - Builds a full-width horizontal `UiNode` row (`justify_content: SpaceBetween`, `align_items: Center`, horizontal padding `12 * scale`) with `left`, `center`, and `right` sub-rows from `bar_cfg` (`Tray`, `Workspaces`, `Title`, `Media`, `Stats`, `Audio`, `Battery`, `Clock`, `ControlCenter`, `Pill`), styled as Clear Navy/theme rounded pills (`surface` fill, animated `accent` ↔ `highlight` 1 px border on hover, `HitId` per interactive pill), computes layout via `compute_layout`, and stores it in `self.last_layout`. (Headless-testable without a GPU context.)
  - `pub fn build_and_render(&mut self, config: &ShellConfig, bar_cfg: &BarConfig, output_name: &str, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`: calls `self.layout(...)` then `self.last_layout.paint(renderer, text)`.
  - `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<HitId>`

In `crates/tema-shell/src/bin/tema-shell.rs`:
- CLI dispatch:
  - `tema-shell ctl <command>` → parses via `ctl::parse_ctl_cli_arg`, sends via `ctl::send_ctl_request`; on `Err(msg)` or `Ok(CtlReply::Error { message })`, prints the error message to stderr and exits non-zero.
  - `tema-shell [--config <path>]` → runs the daemon:
    - Binds `CtlServer::bind(default_ctl_socket_path())`.
    - Connects `WaylandClient::connect()`, initializes GPU (`GpuState` declaring `wallpaper: WallpaperRenderer` **before** `renderer: GlesRenderer` so `GlesTexture` drops before `EglContext`) with `wl_shm` fallback (when `gpu` is `None`, wallpaper falls back to `ack_and_present_solid` with `config.theme.background`).
    - Maps per-output **Wallpaper** (`WlrLayer.Background`, `TOP | BOTTOM | LEFT | RIGHT`, `exclusive_zone = -1`, `set_input_region(surface_id, &[])`) AND per-output **Bar** (`WlrLayer.Top`, honoring `bar_for_output`). Both `BarSurface` and `WallpaperSurface` declare `targets` **before** `swapchain` so `EglRenderTarget` drops before `GbmBo`.
    - `poll()` loop over `[wayland_fd, inotify_fd, ctl_fd]`:
      - Tracks `pointer_enter_serial: Option<u32>` (set on `PointerEnter`, cleared on `PointerLeave`) and `frame_pending: bool` on each `BarSurface`.
      - Pointer hover (`PointerEnter` / `PointerMotion`) scales surface-local logical `(x, y)` by effective scale (`bar.scale_120 as f32 / 120.0` if `bar.ids.viewport_id.is_some()`, else `1.0`) before calling `bar.view.hit_test(...)`, updates `bar.view.set_hovered(hit, now)`, updates cursor shape via `pointer_enter_serial` (`SHAPE_POINTER` when over a `HitId`, else `SHAPE_DEFAULT`), and if redraw is needed requests `client.request_frame(bar.ids.surface_id)` **before** calling `present_bar(...)` whenever `bar.view.has_active_animations() && !bar.frame_pending` (setting `bar.frame_pending = true`) so `present_buffer`'s `wl_surface::commit` commits both atomically.
      - On `PointerLeave { surface_id }`: clears `pointer_enter_serial`, calls `bar.view.set_hovered(None, now)`, and triggers a frame/redraw (with `request_frame` before `present_bar` if active) when it returns `true`.
      - On `FrameDone { surface_id }`: clears `bar.frame_pending = false`, calls `let changed = bar.view.step_animations(now);`, if `bar.view.has_active_animations()` calls `client.request_frame(bar.ids.surface_id)` and sets `bar.frame_pending = true` **before** presenting, and calls `present_bar(...)` whenever `changed || bar.view.has_active_animations()` (so the final settled frame is always drawn, and zero frames are requested once settled → 0% idle CPU).
      - On `CtlRequest::Reload` or `ConfigWatcher::drain_changed()`: reloads KDL config, rebuilds `WallpaperRenderer`, updates bar anchor/height/theme, and redraws all surfaces.
      - On `CtlRequest::Quit` or `SIGINT`/`SIGTERM` or Escape: cleans up all surfaces (`client.destroy_layer_surface(&ids)` in `cleanup_bar` and `cleanup_wallpaper`), swapchains, and control socket cleanly.

### Steps

1. Implement `crates/tema-shell/src/ui/backdrop.rs` and `crates/tema-shell/src/ui/bar.rs`.
2. Re-export key types in `crates/tema-shell/src/ui/mod.rs`.
3. Update `crates/tema-shell/src/bin/tema-shell.rs` with `ctl` CLI mode, per-output GPU Wallpaper + styled `BarView`, `FrameDone`-paced animations, and `CtlServer` integration.
4. Also clean up M2a review Minors #1–#2 (`#[allow(dead_code)]` on `EglContext::handle` is in `egl.rs` — leave untouched outside Edit list; in `tema-shell.rs` declare `targets` before `swapchain` so field drop order matches `cleanup_bar`!).

### Tests

- `bar_view_builds_left_center_right_pills_and_hit_tests_hover`
- `cargo fmt -- --check && cargo test -p tema-ipc && cargo test -p tema-shell && cargo build --workspace --bins`.

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, and `cargo build --workspace --bins` all pass with 0 warnings.
- Hand-verified on `macbook-m4-aurora` or local `tema`: running `tema-shell` renders both the GPU Clear Navy radial gradient (or image) wallpaper and the styled `taffy`-laid-out bar with smooth hover animations, and `tema-shell ctl reload` / `tema-shell ctl quit` work live.

### Commit

`Add PopupBackdrop, styled Bar shell, and M2b tema-shell integration`
