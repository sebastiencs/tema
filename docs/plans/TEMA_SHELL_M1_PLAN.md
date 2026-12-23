# `tema-shell` M1 Plan — Workspace, `tema-ipc`, KDL Config & Minimal Wayland Client

Convert `/home/sebastien/travaux/tema` into a Cargo workspace with a shared `tema-ipc` crate and a new `tema-shell` crate (library + 3 binary stubs), implement KDL v2 configuration with `inotify` live reload, build the custom minimal Wayland wire client (including fractional scaling, viewporter, cursor shape, `wl_shm`, `wl_output` v4, `xkbcommon` keyboard, and `zwlr_layer_shell_v1`), and verify with a `tema-shell` M1 smoke test that maps a layer surface on `tema` and logs output/pointer/keyboard/config-reload events.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (approved).
- Base commit: `HEAD` on `wip` (`3828d6a`).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2, 3, and M1)
- `Cargo.toml`
- `src/ipc/mod.rs`, `src/ipc/proto.rs`, `src/bin/temactl.rs` (lines 1–15), `src/process/mod.rs` (lines 60–100)
- `src/xkb.rs` (lines 1–75, for `xkbcommon` usage and NUL-safety)
- `protocols/wayland/wayland.xml`
- `protocols/wayland-protocols/staging/cursor-shape/cursor-shape-v1.xml`
- `protocols/wayland-protocols/staging/fractional-scale/fractional-scale-v1.xml`
- `protocols/wayland-protocols/stable/viewporter/viewporter.xml`
- `protocols/wlr-protocols/unstable/wlr-layer-shell-unstable-v1.xml`

## What it is, and what it is not

**What works when M1 is done:**
- Cargo workspace builds `tema`, `temactl`, `tema-ipc`, `tema-shell`, `tema-lock`, and `tema-greeter` cleanly without adding any `tema-shell` dependencies to `tema`.
- `tema-shell` parses `~/.config/tema-shell/config.kdl` (KDL v2 syntax, `--config <path>` override), falls back to sensible defaults when absent, reports line/column diagnostics on invalid KDL while keeping the last valid config, and reloads live via `inotify` (handling atomic editor renames).
- Custom pure-Rust Wayland client connects to `$WAYLAND_DISPLAY`, sends/receives messages and `SCM_RIGHTS` fds, binds `wl_compositor` (`<= 4`), `wl_shm` (`1`), `wl_output` (`<= 4`), `wl_seat` (`<= 5`), `wp_cursor_shape_manager_v1` (`1`), `wp_fractional_scale_manager_v1` (`1`), `wp_viewporter` (`1`), and `zwlr_layer_shell_v1` (`<= 4`), with two startup `wl_display::sync` roundtrips so initial output names and seat capabilities are populated before mapping surfaces.
- Running `tema-shell` maps a solid Clear Navy `wl_shm` bar layer surface on every output (honoring KDL `bar position` and per-output overrides), updates cursor shape on pointer enter, re-renders on `preferred_scale` updates, and logs output/fractional-scale/pointer/keyboard/config-reload events cleanly until `SIGINT`/`SIGTERM` or Escape.

**What is out of scope (deferred to later milestones):**
- GBM + `zwp_linux_dmabuf_v1` swapchain and EGL/GLES3 renderer (M2a).
- `taffy` layout, `cosmic-text`, animation engine, wallpaper rendering, local control IPC (M2b).
- `$TEMA_SOCK` client and live `ext-image-copy-capture-v1` previews (M3a/M3b).
- Telemetry, PipeWire, D-Bus services, PAM lock screen, Polkit, Greetd (M4–M10b).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | Cargo workspace in `/home/sebastien/travaux/tema` with shared `crates/tema-ipc` (`serde` + `serde_json` only) and `crates/tema-shell`. |
| D2 | Three binaries (`tema-shell`, `tema-lock`, `tema-greeter`) sharing `crates/tema-shell`'s library target. |
| D3 | Custom minimal Wayland wire client (no `wayland-client` / `smithay-client-toolkit` / `libwayland-client`). |
| D7 | KDL v2 configuration format (`~/.config/tema-shell/config.kdl`, using `#true` / `#false` booleans) with `inotify` live reload. |

## Versions

New crate dependencies (in `crates/tema-shell/Cargo.toml` only — root `Cargo.toml` gains only `tema-ipc = { path = "crates/tema-ipc" }`):

| Crate | Exact Version | Where | Why |
|---|---|---|---|
| `kdl` | `6.7.1` | `crates/tema-shell/Cargo.toml` | KDL v2 config parser with source spans for line/column diagnostics |

Reused crates already in root `Cargo.lock` (pinned to matching versions in `crates/tema-shell/Cargo.toml`):
- `bitflags = "2.3"`, `inotify = { version = "0.11.1", default-features = false }`, `libc = "0.2"`, `log = { version = "0.4", features = ["std"] }`, `nix = { version = "0.31", features = ["fs", "poll", "signal", "socket", "uio"] }`, `thiserror = "1.0"`, `xkbcommon = { version = "0.7", default-features = false }`.
- In `crates/tema-ipc/Cargo.toml`: `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`.

## Dependency graph

- **Phase 1** (Cargo workspace + `tema-ipc` extraction + `tema-shell` skeleton with all M1 deps and empty `config.rs` + `wayland/mod.rs` stubs)
  - Touches: `Cargo.toml`, `Cargo.lock`, `src/ipc/mod.rs`, `src/ipc/proto.rs` (deleted), `src/bin/temactl.rs`, `crates/tema-ipc/Cargo.toml`, `crates/tema-ipc/src/lib.rs`, `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/config.rs`, `crates/tema-shell/src/wayland/mod.rs`, `crates/tema-shell/src/bin/{tema-shell,tema-lock,tema-greeter}.rs`
- **Phase 2** (KDL v2 config schema + `inotify` watcher) — depends on Phase 1, **runs in parallel with Phase 3** (zero Edit-list overlap!)
  - Touches: `crates/tema-shell/src/config.rs`
- **Phase 3** (Custom Wayland wire transport + M1 protocol codecs) — depends on Phase 1, **runs in parallel with Phase 2** (zero Edit-list overlap!)
  - Touches: `crates/tema-shell/src/wayland/mod.rs`, `crates/tema-shell/src/wayland/wire.rs`, `crates/tema-shell/src/wayland/proto.rs`
- **Phase 4** (`xkbcommon` keyboard + `wl_shm` buffer + `WaylandClient` + `tema-shell` M1 smoke binary) — depends on Phases 2 and 3
  - Touches: `crates/tema-shell/src/wayland/mod.rs`, `crates/tema-shell/src/wayland/xkb.rs`, `crates/tema-shell/src/wayland/shm.rs`, `crates/tema-shell/src/wayland/client.rs`, `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: Cargo workspace, `tema-ipc` extraction & `tema-shell` skeleton

- **Goal:** Turn the repo into a Cargo workspace, extract `src/ipc/proto.rs` into `crates/tema-ipc`, and scaffold `crates/tema-shell` (with all M1 dependencies and empty `config` / `wayland` module stubs so Phases 2 and 3 can run in parallel).
- **Edit:**
  - `Cargo.toml`
  - `Cargo.lock`
  - `src/ipc/mod.rs`
  - `src/ipc/proto.rs` (delete after moving to `crates/tema-ipc/src/lib.rs`)
  - `src/bin/temactl.rs`
  - `crates/tema-ipc/Cargo.toml` (create)
  - `crates/tema-ipc/src/lib.rs` (create)
  - `crates/tema-shell/Cargo.toml` (create)
  - `crates/tema-shell/src/lib.rs` (create)
  - `crates/tema-shell/src/config.rs` (create empty stub)
  - `crates/tema-shell/src/wayland/mod.rs` (create empty stub)
  - `crates/tema-shell/src/bin/tema-shell.rs` (create)
  - `crates/tema-shell/src/bin/tema-lock.rs` (create)
  - `crates/tema-shell/src/bin/tema-greeter.rs` (create)

### Contracts

Root `Cargo.toml`:
```toml
[workspace]
members = [".", "crates/tema-ipc", "crates/tema-shell"]
resolver = "2"
```
Under `[dependencies]` in root `Cargo.toml`:
```toml
tema-ipc = { path = "crates/tema-ipc" }
```

`crates/tema-ipc/Cargo.toml`:
```toml
[package]
name = "tema-ipc"
version = "0.1.0"
edition = "2021"
license = "BSD-3-Clause"

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
```

`crates/tema-ipc/src/lib.rs`:
- Exact contents of `src/ipc/proto.rs`, except `lock_socket_env` is `pub fn lock_socket_env() -> std::sync::MutexGuard<'static, ()>` (without `#[cfg(test)]`, because `src/process/mod.rs:68,93` tests call `crate::ipc::proto::lock_socket_env()`).

`crates/tema-shell/Cargo.toml`:
```toml
[package]
name = "tema-shell"
version = "0.1.0"
edition = "2021"
license = "BSD-3-Clause"

[dependencies]
bitflags = "2.3"
inotify = { version = "0.11.1", default-features = false }
kdl = "6.7.1"
libc = "0.2"
log = { version = "0.4", features = ["std"] }
nix = { version = "0.31", features = ["fs", "poll", "signal", "socket", "uio"] }
tema-ipc = { path = "../tema-ipc" }
thiserror = "1.0"
xkbcommon = { version = "0.7", default-features = false }
```

`crates/tema-shell/src/lib.rs`:
```rust
pub mod config;
pub mod wayland;
```

### Steps

1. Create `crates/tema-ipc/Cargo.toml` and move `src/ipc/proto.rs` to `crates/tema-ipc/src/lib.rs` with `pub fn lock_socket_env()` (no `#[cfg(test)]`).
2. Delete `src/ipc/proto.rs`.
3. In `src/ipc/mod.rs`, replace `pub(crate) mod proto;` with `pub(crate) use tema_ipc as proto;`.
4. In `src/bin/temactl.rs`, replace `#[allow(dead_code)] #[path = "../ipc/proto.rs"] mod proto;` with `use tema_ipc as proto;`.
5. Update root `Cargo.toml` with `[workspace]` and `tema-ipc = { path = "crates/tema-ipc" }`.
6. Create `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, empty `crates/tema-shell/src/config.rs`, empty `crates/tema-shell/src/wayland/mod.rs`, and `fn main() {}` stubs in `crates/tema-shell/src/bin/{tema-shell,tema-lock,tema-greeter}.rs`.

### Tests

- `cargo test -p tema-ipc`
- `cargo test -p tema --bin tema ipc::`
- `cargo test -p tema --bin temactl`
- `cargo test -p tema --bin tema process::`
- `cargo check --workspace --bins`

### Done when

- `cargo fmt -- --check` and all tests/checks above pass with 0 warnings.

### Commit

`Add Cargo workspace, extract tema-ipc, and scaffold tema-shell`

---

## Phase 2: KDL v2 configuration schema & `inotify` live reload watcher

- **Goal:** Implement the typed KDL v2 configuration parser (`~/.config/tema-shell/config.kdl`) with defaults, presets, per-output overrides, clear line/column diagnostics, and an `inotify` watcher supporting atomic editor saves.
- **Edit:**
  - `crates/tema-shell/src/config.rs`

### Contracts

In `crates/tema-shell/src/config.rs`:
```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BarPosition {
    Top,
    #[default]
    Bottom,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ThemePreset {
    #[default]
    ClearNavy,
    GraphiteIce,
    TokyoNight,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BarModule {
    Tray,
    Workspaces { count: u32, preview_enabled: bool, preview_live: bool, card_width: u32 },
    Title,
    Media,
    Stats { interval_ms: u32, show_cpu: bool, show_memory: bool, show_temp: bool, show_net: bool },
    Audio { step: u32 },
    Battery { warn_below: u32 },
    Clock { format: String },
    ControlCenter,
    Pill { spacing: u32, children: Vec<BarModule> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BarConfig {
    pub position: BarPosition,
    pub height: u32,
    pub radius: u32,
    pub left: Vec<BarModule>,
    pub center: Vec<BarModule>,
    pub right: Vec<BarModule>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThemeConfig {
    pub preset: ThemePreset,
    pub font: String,
    pub background: Rgba,
    pub surface: Rgba,
    pub accent: Rgba,
    pub text: Rgba,
    pub secondary_text: Rgba,
    pub muted: Rgba,
    pub highlight: Rgba,
    pub danger: Rgba,
    pub success: Rgba,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WallpaperMode {
    Gradient(Vec<Rgba>),
    Image(PathBuf),
    Directory(PathBuf),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputOverride {
    pub name: String,
    pub bar_position: Option<BarPosition>,
    pub bar_height: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellConfig {
    pub bar: BarConfig,
    pub theme: ThemeConfig,
    pub wallpaper: WallpaperMode,
    pub outputs: Vec<OutputOverride>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config {}: {source}", path.display())]
    Io { path: PathBuf, #[source] source: std::io::Error },
    #[error("KDL syntax error at line {line}, column {column}: {message}")]
    Syntax { line: usize, column: usize, message: String },
    #[error("invalid config value for `{field}`: {message}")]
    InvalidValue { field: String, message: String },
}
```

Exact preset hex palettes (alpha `0xFF`):
- `ThemePreset::ClearNavy` (`"clear_navy"`): `background=#141923`, `surface=#1D2534`, `accent=#2E3E59`, `text=#E6EDF7`, `secondary_text=#B7C5DB`, `muted=#7C8DA8`, `highlight=#6BA4FF`, `danger=#F06A6A`, `success=#5ED3A1`.
- `ThemePreset::GraphiteIce` (`"graphite_ice"`): `background=#181A1F`, `surface=#22262E`, `accent=#353D4B`, `text=#E8ECF2`, `secondary_text=#B9C2CF`, `muted=#828C9B`, `highlight=#5B9BF8`, `danger=#E06C75`, `success=#73C991`.
- `ThemePreset::TokyoNight` (`"tokyo_night"`): `background=#1A1B26`, `surface=#24283B`, `accent=#3B4261`, `text=#C0CAF5`, `secondary_text=#A9B1D6`, `muted=#737AA2`, `highlight=#7AA2F7`, `danger=#F7768E`, `success=#73DACA`.

Defaults:
- `ThemeConfig::default()` = `ClearNavy` palette, `font = "JetBrains Mono Nerd Font"`.
- `WallpaperMode::default()` = `WallpaperMode::Gradient(vec![#163d57, #0e2436, #0a141e])`.
- `BarConfig::default()` = `position: Bottom`, `height: 38`, `radius: 15`, `left: [Tray, Workspaces { count: 5, preview_enabled: true, preview_live: true, card_width: 248 }, Title]`, `center: [Media]`, `right: [Stats { interval_ms: 1000, show_cpu: true, show_memory: true, show_temp: true, show_net: true }, Pill { spacing: 12, children: [Audio { step: 3 }, Battery { warn_below: 20 }] }, Clock { format: "%H:%M" }, ControlCenter]`.

KDL v2 node/property spellings (booleans are KDL v2 `#true` / `#false`; accept both kebab-case and snake_case for multi-word names like `control-center`/`control_center`, `card-width`/`card_width`, `interval-ms`/`interval_ms`, `warn-below`/`warn_below`):
- `bar position="top"|"bottom" height=38 radius=15 { left ...; center ...; right ... }`
- Inside `left`/`center`/`right`: either shorthand string arguments (`left "tray" "workspaces" "title"`) OR child module nodes (`workspaces count=5 { preview enabled=#true live=#true card-width=248 }`, `stats interval-ms=1000 { metrics "cpu" "memory" "temp" "net" }`, `pill spacing=12 { audio step=3; battery warn-below=20 }`, `clock format="%H:%M"`, `tray`, `title`, `media`, `control-center`).
- `theme preset="clear_navy"|"graphite_ice"|"tokyo_night" font="..." { background "#..." ... }`
- `wallpaper mode="gradient" { colors "#..." ... }` or `wallpaper mode="image"|"directory" path="..."`
- `output "eDP-1" { bar position="top" height=38 }`

Public API:
- `pub fn default_config_path() -> PathBuf` (`$XDG_CONFIG_HOME/tema-shell/config.kdl`, else `$HOME/.config/tema-shell/config.kdl`).
- `pub fn parse_hex_rgba(s: &str) -> Result<Rgba, ConfigError>` (`#RRGGBB` and `#RRGGBBAA`).
- `pub fn parse_kdl(source: &str) -> Result<ShellConfig, ConfigError>` (maps `kdl::KdlError` diagnostic offset to 1-based `(line, column)`).
- `impl ShellConfig { pub fn bar_for_output(&self, output_name: Option<&str>) -> BarConfig }`.
- `pub fn load_from_path(path: &Path) -> Result<ShellConfig, ConfigError>` (returns `Ok(ShellConfig::default())` on `ErrorKind::NotFound`).
- `pub struct ConfigWatcher`:
  - `pub fn new(path: PathBuf) -> std::io::Result<Self>` (normalizes empty `path.parent()` to `Path::new(".")`; watches parent dir with `WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO | WatchMask::CREATE | WatchMask::DELETE` when parent exists; if parent does not exist, keeps `None` watch descriptor without error).
  - `pub fn as_raw_fd(&self) -> RawFd`.
  - `pub fn drain_changed(&mut self) -> bool` (drains non-blocking `inotify` events, returns `true` if any matched target filename).

### Steps

1. Implement all types, defaults, presets, `parse_hex_rgba`, `parse_kdl`, `load_from_path`, `bar_for_output`, and `ConfigWatcher` in `crates/tema-shell/src/config.rs`.
2. Add comprehensive unit tests inside `crates/tema-shell/src/config.rs`.

### Tests

- `default_config_matches_clear_navy_palette`
- `parse_kdl_shorthand_and_nested_bar_modules` (uses KDL v2 `#true`/`#false`, tests `pill` children, `workspaces` `preview`, `stats` `metrics`, `clock` `format`)
- `parse_kdl_theme_preset_with_color_override`
- `parse_kdl_output_override_applies_to_matching_connector`
- `parse_kdl_reports_line_and_column_on_syntax_error`
- `parse_kdl_rejects_invalid_color_and_unknown_node`
- `config_watcher_detects_direct_write_and_atomic_rename`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell config::` pass with 0 warnings.

### Commit

`Add KDL v2 config schema and inotify watcher to tema-shell`

---

## Phase 3: Custom Wayland wire transport & M1 protocol codecs

- **Goal:** Implement the pure-Rust Wayland Unix socket wire transport (connection-level `SCM_RIGHTS` fd queue, owned outbound fds, message framing, object ID allocation/recycling) and M1 protocol request encoders / event decoders.
- **Edit:**
  - `crates/tema-shell/src/wayland/mod.rs`
  - `crates/tema-shell/src/wayland/wire.rs` (create)
  - `crates/tema-shell/src/wayland/proto.rs` (create)

### Contracts

In `crates/tema-shell/src/wayland/wire.rs`:
- `pub const WL_DISPLAY_ID: u32 = 1;`
- `#[derive(Debug, thiserror::Error)] pub enum WireError`: `Io(#[from] std::io::Error)`, `MissingDisplay`, `UnexpectedEof`, `InvalidMessage(String)`, `ProtocolError { object_id: u32, code: u32, message: String }`.
- `pub struct RawMessage { pub object_id: u32, pub opcode: u16, pub payload: Vec<u8> }` (fds are NOT attached to `RawMessage` — they live in `WaylandSocket`'s connection-level `inbound_fds: VecDeque<OwnedFd>` so batched `recvmsg` reads associate fds strictly in protocol decode order).
- `pub struct EncodedMessage { pub bytes: Vec<u8>, pub fds: Vec<OwnedFd> }`.
- `pub struct MsgBuilder`:
  - Encodes `u32`, `i32`, `fixed(i32)`, `str(&str)` (`u32` len including NUL + bytes + `0u8` + 4-byte zero pad), `array(&[u8])` (`u32` len + bytes + 4-byte zero pad), `fd(&impl AsFd) -> Result<(), WireError>` (dups via `nix::fcntl::fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(0))` into an `OwnedFd` so closing the caller's fd before `flush()` never causes `EBADF`), and `finish(object_id: u32, opcode: u16) -> EncodedMessage`.
- `pub struct MsgReader<'a>`:
  - Decodes `u32`, `i32`, `fixed_f64() -> f64` (`raw as f64 / 256.0`), `str() -> Result<&'a str, WireError>`, `array() -> Result<&'a [u8], WireError>`, `fd(&mut VecDeque<OwnedFd>) -> Result<OwnedFd, WireError>`.
- `pub struct WaylandSocket`:
  - `pub fn connect_env() -> Result<Self, WireError>` (`$WAYLAND_DISPLAY`; absolute path or `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`; `O_NONBLOCK`).
  - `pub fn from_stream(stream: UnixStream) -> Self` (sets `O_NONBLOCK`; for `UnixStream::pair()` tests).
  - `pub fn as_raw_fd(&self) -> RawFd`.
  - `pub fn has_pending_write(&self) -> bool`.
  - `pub fn alloc_id(&mut self) -> u32` (starts at `2`, reuses IDs recycled via `wl_display.delete_id`).
  - `pub fn recycle_id(&mut self, id: u32)`.
  - `pub fn send(&mut self, msg: EncodedMessage)` (appends to outbound byte + fd queue).
  - `pub fn flush(&mut self) -> Result<(), WireError>` (loops `sendmsg` attaching queued fds as `ControlMessage::ScmRights` only when sending `> 0` bytes; preserves fds on `EAGAIN`/`EINTR`, drains attached fds immediately once `sendmsg` returns `Ok(n > 0)` so partial-write retries never duplicate fds).
  - `pub fn read_messages(&mut self) -> Result<Vec<RawMessage>, WireError>` (reads bytes + `SCM_RIGHTS` fds via `recvmsg` into `inbound_fds`, splits complete messages, preserves partial tail bytes).
  - `pub fn inbound_fds_mut(&mut self) -> &mut VecDeque<OwnedFd>`.

In `crates/tema-shell/src/wayland/proto.rs`:
- Verified opcodes & constants (cross-checked against `protocols/` XMLs):
  - `wl_display` (id 1): req `sync=0`, `get_registry=1`; evt `error=0`, `delete_id=1`.
  - `wl_registry`: req `bind=0` (**note untyped `new_id` wire encoding:** `name: u32`, `interface: &str`, `version: u32`, `new_id: u32`); evt `global=0`, `global_remove=1`.
  - `wl_callback`: evt `done=0`.
  - `wl_compositor` (target bind `<= 4`): req `create_surface=0`, `create_region=1`.
  - `wl_surface`: req `destroy=0`, `attach=1`, `damage=2`, `frame=3`, `set_opaque_region=4`, `set_input_region=5`, `commit=6`, `set_buffer_scale=8`, `damage_buffer=9`; evt `enter=0`, `leave=1`, `preferred_buffer_scale=2`.
  - `wl_region`: req `destroy=0`, `add=1`, `subtract=2`.
  - `wl_shm` (target bind `1`): req `create_pool=0`; evt `format=0`. `FORMAT_ARGB8888 = 0`, `FORMAT_XRGB8888 = 1`.
  - `wl_shm_pool`: req `create_buffer=0`, `destroy=1`, `resize=2`.
  - `wl_buffer`: req `destroy=0`; evt `release=0`.
  - `wl_output` (target bind `<= 4`): evt `geometry=0`, `mode=1`, `done=2`, `scale=3`, `name=4`, `description=5`.
  - `wl_seat` (target bind `<= 5`): req `get_pointer=0`, `get_keyboard=1`; evt `capabilities=0`, `name=1`.
  - `wl_pointer`: req `set_cursor=0`, `release=1`; evt `enter=0`, `leave=1`, `motion=2`, `button=3`, `axis=4`, `frame=5`.
  - `wl_keyboard`: req `release=0`; evt `keymap=0`, `enter=1`, `leave=2`, `key=3`, `modifiers=4`, `repeat_info=5`.
  - `wp_cursor_shape_manager_v1` (target bind `1`): req `destroy=0`, `get_pointer=1`.
  - `wp_cursor_shape_device_v1`: req `destroy=0`, `set_shape=1` (`SHAPE_DEFAULT = 1`, `SHAPE_POINTER = 4`).
  - `wp_fractional_scale_manager_v1` (target bind `1`): req `destroy=0`, `get_fractional_scale=1`.
  - `wp_fractional_scale_v1`: req `destroy=0`; evt `preferred_scale=0` (`scale_120: u32`).
  - `wp_viewporter` (target bind `1`): req `destroy=0`, `get_viewport=1`.
  - `wp_viewport`: req `destroy=0`, `set_source=1`, `set_destination=2`.
  - `zwlr_layer_shell_v1` (target bind `<= 4`): req `get_layer_surface=0`, `destroy=1`. Layers: `BACKGROUND=0`, `BOTTOM=1`, `TOP=2`, `OVERLAY=3`.
  - `zwlr_layer_surface_v1`: req `set_size=0`, `set_anchor=1`, `set_exclusive_zone=2`, `set_margin=3`, `set_keyboard_interactivity=4`, `ack_configure=6`, `destroy=7`, `set_layer=8`; evt `configure=0`, `closed=1`. Anchor bitflags: `TOP=1`, `BOTTOM=2`, `LEFT=4`, `RIGHT=8`. Keyboard interactivity: `NONE=0`, `EXCLUSIVE=1`, `ON_DEMAND=2`.

### Steps

1. Implement `crates/tema-shell/src/wayland/wire.rs` per contracts above.
2. Implement `crates/tema-shell/src/wayland/proto.rs` with all opcodes, bitflags (`Anchor`, `SeatCapabilities`), request encoders, and event decoders.
3. Export `pub mod proto; pub mod wire;` in `crates/tema-shell/src/wayland/mod.rs`.

### Tests

- `wire_round_trip_strings_arrays_fixed_and_padding`
- `wire_socket_pair_transfers_messages_and_scm_rights_fds_after_caller_closes_fd` (verifies `MsgBuilder::fd` dupes into `OwnedFd`, caller drops original fd before `flush()`, peer reads message + valid fd from `inbound_fds`)
- `wire_socket_handles_partial_reads_and_multiple_messages`
- `proto_encodes_registry_bind_layer_surface_fractional_scale_and_cursor_shape` (verifies `wl_registry::bind` untyped `new_id` encoding and `SHAPE_POINTER == 4`).

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell wayland::` pass with 0 warnings.

### Commit

`Add custom Wayland wire transport and M1 protocol codecs`

---

## Phase 4: `xkbcommon` keyboard, `wl_shm` buffer, `WaylandClient` & M1 smoke binary

- **Goal:** Wire `xkbcommon` keyboard decoding, premultiplied ARGB8888 `wl_shm` buffers, `WaylandClient` (two-roundtrip startup, outputs, seat, cursor shape, fractional scale, viewporter, layer surfaces), and the `tema-shell` M1 smoke test binary.
- **Edit:**
  - `crates/tema-shell/src/wayland/mod.rs`
  - `crates/tema-shell/src/wayland/xkb.rs` (create)
  - `crates/tema-shell/src/wayland/shm.rs` (create)
  - `crates/tema-shell/src/wayland/client.rs` (create)
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/wayland/xkb.rs`:
- `pub struct ClientXkb`:
  - `pub fn new() -> Self`
  - `pub fn load_keymap_fd(&mut self, fd: OwnedFd, size: u32) -> Result<(), String>`: `mmap` `PROT_READ` `MAP_PRIVATE` of `size` bytes, convert to UTF-8, `trim_end_matches('\0')`, reject any interior `'\0'` (because `xkbcommon 0.7` calls `CString::new().unwrap()` which aborts under `panic = "abort"`), compile via `xkb::Keymap::new_from_string`, create `xkb::State`, `munmap`.
  - `pub fn update_modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32)`
  - `pub fn decode_key(&self, keycode_evdev: u32) -> (u32, String)` (`keycode_evdev + 8` → `(keysym, utf8)`).

In `crates/tema-shell/src/wayland/shm.rs`:
- `pub struct ShmBuffer { pub buffer_id: u32, pub width: u32, pub height: u32, pub busy: bool }`
- `pub fn premultiply_argb8888(c: crate::config::Rgba) -> u32`:
  ```rust
  let a = c.a as u32;
  let r = (c.r as u32 * a + 127) / 255;
  let g = (c.g as u32 * a + 127) / 255;
  let b = (c.b as u32 * a + 127) / 255;
  (a << 24) | (r << 16) | (g << 8) | b
  ```
- `ShmBuffer::create_solid(socket: &mut WaylandSocket, wl_shm_id: u32, width: u32, height: u32, color: Rgba) -> Result<Self, WireError>` (`memfd_create` + `ftruncate` + `mmap` + fill `premultiply_argb8888(color)` + `wl_shm::create_pool` + `wl_shm_pool::create_buffer` + `wl_shm_pool::destroy` + `munmap`).

In `crates/tema-shell/src/wayland/client.rs`:
- `pub struct OutputInfo { pub global_name: u32, pub wl_output_id: u32, pub name: Option<String>, pub width: i32, pub height: i32, pub scale: i32 }`
- `pub struct LayerSurfaceIds { pub surface_id: u32, pub layer_surface_id: u32, pub fractional_scale_id: Option<u32>, pub viewport_id: Option<u32> }`
- `pub enum ShellEvent`:
  - `OutputReady(OutputInfo)`
  - `OutputRemoved { wl_output_id: u32 }`
  - `LayerConfigured { surface_id: u32, serial: u32, width: u32, height: u32 }`
  - `LayerClosed { surface_id: u32 }`
  - `FractionalScale { surface_id: u32, scale_120: u32 }`
  - `PointerEnter { surface_id: u32, serial: u32, x: f64, y: f64 }`
  - `PointerLeave { surface_id: u32 }`
  - `PointerMotion { surface_id: u32, x: f64, y: f64 }`
  - `PointerButton { surface_id: u32, button: u32, pressed: bool }`
  - `Key { keysym: u32, utf8: String, pressed: bool }`
  - `BufferReleased { buffer_id: u32 }`
  - `FrameDone { surface_id: u32 }`
- `pub struct WaylandClient`:
  - `pub fn connect() -> Result<Self, WireError>`: performs **two** `wl_display::sync` roundtrips (roundtrip 1 collects & binds globals at exact target versions `wl_compositor <= 4`, `wl_shm = 1`, `wl_output <= 4`, `wl_seat <= 5`, `zwlr_layer_shell_v1 <= 4`, `wp_cursor_shape_manager_v1 = 1`, `wp_fractional_scale_manager_v1 = 1`, `wp_viewporter = 1`; roundtrip 2 populates initial `wl_output` v4 metadata and `wl_seat::capabilities`).
  - `pub fn as_raw_fd(&self) -> RawFd`
  - `pub fn has_pending_write(&self) -> bool`
  - `pub fn flush(&mut self) -> Result<(), WireError>`
  - `pub fn outputs(&self) -> &[OutputInfo]`
  - `pub fn create_layer_surface(&mut self, output_id: Option<u32>, layer: u32, namespace: &str, width: u32, height: u32, anchor: Anchor, exclusive_zone: i32, kb_interactivity: u32) -> Result<LayerSurfaceIds, WireError>`
  - `pub fn ack_and_present_solid(&mut self, ids: &LayerSurfaceIds, serial: Option<u32>, logical_w: u32, logical_h: u32, scale_120: u32, color: Rgba) -> Result<ShmBuffer, WireError>` (clamps `logical_w.max(1)` / `logical_h.max(1)`, sets `wp_viewport::set_destination` when `viewport_id` is `Some`, computes physical `(w, h) = ((logical_w * scale_120 + 60) / 120, (logical_h * scale_120 + 60) / 120)` when `viewport_id` is `Some` else `(logical_w, logical_h)`, creates `ShmBuffer::create_solid`, attaches, calls `damage_buffer`, commits).
  - `pub fn update_layer_surface_bar(&mut self, ids: &LayerSurfaceIds, anchor: Anchor, height: u32, exclusive_zone: i32)` (updates size/anchor/exclusive_zone and commits for live KDL reload).
  - `pub fn destroy_buffer(&mut self, buffer_id: u32)`
  - `pub fn set_cursor_shape(&mut self, enter_serial: u32, shape: u32)`
  - `pub fn dispatch_pending(&mut self) -> Result<Vec<ShellEvent>, WireError>` (handles known events, ignores unknown opcodes on known objects cleanly without error).

### Steps

1. Implement `crates/tema-shell/src/wayland/xkb.rs` and `crates/tema-shell/src/wayland/shm.rs`.
2. Implement `crates/tema-shell/src/wayland/client.rs` (`WaylandClient` with 2-roundtrip startup, object-kind table, unknown-opcode ignore, `ShellEvent` dispatch).
3. Update `crates/tema-shell/src/wayland/mod.rs` to export `pub mod client; pub mod shm; pub mod xkb;`.
4. Implement `crates/tema-shell/src/bin/tema-shell.rs`:
   - Parse optional `--config <path>` CLI argument.
   - Install a minimal `log` stderr logger.
   - Install `SIGINT`/`SIGTERM` handlers via `nix::sys::signal::sigaction` with `SaFlags::empty()` (no `SA_RESTART`) setting an `AtomicBool`.
   - Load `ShellConfig` via `config::load_from_path` and create `ConfigWatcher`.
   - Connect `WaylandClient::connect()`, map one bar `LayerSurface` per output using `config.bar_for_output(output.name.as_deref())`.
   - Event loop: `client.flush()?`, `nix::poll::poll` over `[wayland_fd (POLLIN | if has_pending_write { POLLOUT }), inotify_fd (POLLIN)]` (treating `Errno::EINTR` as non-fatal), dispatch `WaylandClient` events:
     - `LayerConfigured`: record logical `(w, h)` and call `ack_and_present_solid`.
     - `FractionalScale`: record `scale_120`; if already configured, re-present at the new physical size.
     - `BufferReleased`: destroy superseded buffers.
     - `PointerEnter`: call `set_cursor_shape(serial, SHAPE_POINTER)` and log.
     - `Key`: log decoded keysym/utf8; exit cleanly on Escape (`0xff1b`).
     - `ConfigWatcher::drain_changed()`: reload KDL config (logging diagnostic and keeping previous config on error) and update bar anchor/height/color on mapped surfaces.

### Tests

- `xkb_decodes_us_keymap_keysyms_and_utf8` (and `xkb_rejects_interior_nul_without_panicking`).
- `shm_premultiply_argb8888_handles_opaque_and_translucent_alpha` and `shm_buffer_writes_premultiplied_argb8888_pixels`.
- `cargo test -p tema-ipc && cargo test -p tema-shell && cargo test -p tema --bin temactl && cargo build --workspace --bins`.

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, `cargo test -p tema --bin temactl`, and `cargo build --workspace --bins` all pass with 0 warnings.
- Hand-verified on `macbook-m4-aurora` or local `tema`: running `tema-shell` maps a solid Clear Navy bar layer surface, logs `wl_output` name + `wp_fractional_scale_v1` scale + pointer/keyboard events, and live-reloads on editing `~/.config/tema-shell/config.kdl`.

### Commit

`Add WaylandClient, xkbcommon, wl_shm, and tema-shell M1 smoke binary`
