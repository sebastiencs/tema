# `tema-shell` M10b Plan — Greetd Graphical Greeter (`tema-greeter`)

Build the standalone `tema-greeter` binary running on `zwlr-layer-shell-v1` inside a minimal `tema` greeter session, speaking `$GREETD_SOCK` length-prefixed JSON IPC (user & Wayland/X11 session discovery, PAM challenge/password flow reusing M9's `PasswordInput` widget, and power actions) to replace `tuigreet`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D2, and M10b).
- Base branch & commit: `tema-shell` (`111844e`, M2b + M9 `ui/password.rs` complete).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M10b)
- `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/ui/password.rs` (`PasswordInput`, `PasswordEvent`)
- `crates/tema-shell/src/bin/tema-lock.rs` (reference GPU layer/lock card rendering & `poll()` wakeup pipe)
- `crates/tema-shell/src/bin/tema-greeter.rs`

## What it is, and what it is not

**What works when M10b is done:**
- Pure-Rust `$GREETD_SOCK` IPC client (`greetd.rs`):
  - Exact greetd wire framing: 4-byte native-endian `u32` length prefix + UTF-8 JSON body (rejecting `len == 0 || len > 65536` on both send and receive).
  - Requests (`serde` tagged `type`, `snake_case`, with manual `Debug` redacting `PostAuthMessageResponse::response`): `CreateSession { username }`, `PostAuthMessageResponse { response }`, `StartSession { cmd, env }`, `CancelSession`.
  - Responses (`serde` tagged `type`, `snake_case`): `Success`, `Error { error_type, description }`, `AuthMessage { auth_message_type, auth_message }`.
  - Session discovery from `/usr/share/wayland-sessions/*.desktop` (preferred on name collision) then `/usr/share/xsessions/*.desktop`, strictly respecting `[Desktop Entry]` section boundaries (`[Desktop Action ...]` cannot overwrite `Name=`/`Exec=`) and ignoring `NoDisplay=true`/`Hidden=true`.
  - Local login user discovery from `/etc/passwd` (UID `>= 1000` and `< 65534` with non-`nologin`/`false` shell, sorted lexicographically).
- Standalone `tema-greeter` binary (`bin/tema-greeter.rs`):
  - Maps fullscreen `WlrLayer.Overlay` surface (`TOP | BOTTOM | LEFT | RIGHT`, `exclusive_zone = -1`, `KB_EXCLUSIVE`) on every connected output (plus hotplugged outputs, deduplicated by `wl_output_id`).
  - Renders GPU `WallpaperRenderer` + centered Clear Navy / themed greeter card with clock, clickable User selector pill, clickable Session selector pill, `PasswordInput` widget (reused from M9!), auth status/error shake, and clickable `Reboot` / `Power Off` buttons (`systemctl reboot` / `systemctl poweroff`).
  - Runs the greetd auth/start-session handshake on a worker thread with a non-blocking wakeup pipe so PAM delays never freeze the UI; exits `0` cleanly after `StartSession` succeeds.

**What is out of scope:**
- Switching `tema-greeter`'s power buttons from `systemctl` to `login1` D-Bus helper (can optionally share M8a's helper later).

## Versions

No new crate dependencies. Reuses `serde`, `serde_json`, `libc`, `nix`, `taffy`, `cosmic-text`, `khronos-types`.

## Dependency graph

- **Phase 1** (`greetd.rs`: `$GREETD_SOCK` IPC client + `.desktop` session discovery + `/etc/passwd` user discovery)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/greetd.rs`
- **Phase 2** (`bin/tema-greeter.rs`: standalone GPU greeter binary reusing `PasswordInput` & `WallpaperRenderer`) — depends on Phase 1
  - Touches: `crates/tema-shell/src/bin/tema-greeter.rs`

---

## Phase 1: `$GREETD_SOCK` IPC client & session/user discovery (`greetd.rs`)

- **Goal:** Implement the greetd length-prefixed JSON IPC protocol, `.desktop` session parser, and `/etc/passwd` user discovery.
- **Edit:**
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/greetd.rs` (create)

### Contracts

In `crates/tema-shell/src/greetd.rs`:
```rust
pub const MAX_GREETD_FRAME: usize = 65_536;
pub const MAX_AUTH_ROUNDS: usize = 16;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GreetdRequest {
    CreateSession { username: String },
    PostAuthMessageResponse { response: Option<String> },
    StartSession { cmd: Vec<String>, env: Vec<String> },
    CancelSession,
}
// Manual `impl fmt::Debug for GreetdRequest` that prints `"<redacted>"` for `PostAuthMessageResponse { response: Some(_) }`!

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMessageType {
    Visible,
    Secret,
    Info,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GreetdResponse {
    Success,
    Error { error_type: String, description: String },
    AuthMessage { auth_message_type: AuthMessageType, auth_message: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionEntry {
    pub name: String,
    pub cmd: Vec<String>,
}
```
Public functions:
- `pub fn socket_path_from_env() -> Option<PathBuf>`: reads `std::env::var_os("GREETD_SOCK")` and filters `!v.is_empty()`.
- `pub fn send_request(stream: &mut UnixStream, req: &GreetdRequest) -> Result<GreetdResponse, String>`:
  - Serializes `req` to JSON, rejects `json.is_empty() || json.len() > MAX_GREETD_FRAME`, writes `(json.len() as u32).to_ne_bytes()` + `json`.
  - Reads 4-byte native-endian `u32` length, rejects `len == 0 || len > MAX_GREETD_FRAME`, reads exact `len` bytes, deserializes `GreetdResponse`.
- `pub fn authenticate_and_start(socket_path: &Path, username: &str, password: &str, cmd: Vec<String>, env: Vec<String>) -> Result<(), String>`:
  - Connects to `socket_path` (5 s read/write timeout), sends `CreateSession { username }`.
  - Loops up to `MAX_AUTH_ROUNDS` (`16`) iterations handling `GreetdResponse`:
    - `AuthMessage { auth_message_type: Secret | Visible, .. }` → sends `PostAuthMessageResponse { response: Some(password.to_string()) }`.
    - `AuthMessage { auth_message_type: Info | Error, .. }` → sends `PostAuthMessageResponse { response: None }`.
    - `Success` → breaks out of auth loop and sends `StartSession { cmd, env }`.
    - `Error { description, .. }` → best-effort `CancelSession` and returns `Err(description)`.
  - If the auth loop exceeds `MAX_AUTH_ROUNDS`, sends best-effort `CancelSession` and returns `Err("too many authentication prompts".into())`.
  - Handles the `StartSession` response explicitly: `Success` → `Ok(())`, `Error { description, .. }` → best-effort `CancelSession` + `Err(description)`, unexpected `AuthMessage` → best-effort `CancelSession` + `Err("unexpected auth prompt after start_session".into())`.
- `pub fn parse_desktop_session(content: &str) -> Option<SessionEntry>`:
  - Tracks `in_desktop_entry: bool`: sets `true` on `[Desktop Entry]`, sets `false` on any other `[...]` section header (so `[Desktop Action ...]` cannot overwrite `Name=`/`Exec=`).
  - Only parses keys while `in_desktop_entry` is `true`: if `NoDisplay=true` or `Hidden=true`, returns `None`; extracts `Name=` and `Exec=`.
  - Splits `Exec=` respecting single/double quotes and drops standalone desktop field-code tokens (`%f`, `%F`, `%u`, `%U`, `%i`, `%c`, `%k`) without leaving empty `""` tokens. Returns `None` if `name.trim().is_empty()` or `cmd.is_empty()`.
- `pub fn discover_sessions() -> Vec<SessionEntry>`:
  - Scans `*.desktop` files in `/usr/share/wayland-sessions` first, then `/usr/share/xsessions`, deduplicating by `entry.name` (so Wayland sessions take precedence over X11 sessions of the same name), then sorts by `entry.name` (falling back to a default `"tema"` entry `["tema"]` if none found).
- `pub fn parse_passwd_users(content: &str) -> Vec<String>`: parses `/etc/passwd` lines (`name:_:uid:_:_:_:shell`), keeping `1000 <= uid < 65534` whose shell does not end with `/nologin` or `/false`, sorted lexicographically.
- `pub fn discover_users() -> Vec<String>`: reads `/etc/passwd` (falling back to `vec!["user".into()]` if empty).

### Tests

- `greetd_ipc_round_trip_create_session_auth_start_and_error_cancels` (mock `UnixListener` covering both happy path and `Error` → `CancelSession`)
- `greetd_parses_desktop_session_isolates_actions_ignores_hidden_and_strips_field_codes`
- `greetd_parses_passwd_users_filtering_system_and_nologin`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell greetd::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add greetd length-prefixed JSON IPC client and session/user discovery`

---

## Phase 2: Standalone `tema-greeter` binary (`bin/tema-greeter.rs`)

- **Goal:** Implement the standalone GPU layer-shell greeter binary reusing `WallpaperRenderer`, `PasswordInput`, and `greetd`.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-greeter.rs`

### Contracts & Behavior

1. CLI (`parse_cli_args_from`): `--config <path>` (optional, defaults to `config::default_config_path()`), `-h`/`--help`.
2. Wayland + GPU setup & safe drop order:
   - Connects `WaylandClient::connect()`, initializes `gpu: Option<GpuState>` **before** `surfaces: Vec<GreeterSurface>` (and explicitly cleans up & drops `surfaces` before `gpu` on exit; `GpuState` declares `wallpaper` before `renderer`, `GreeterSurface` declares `targets` before `swapchain`).
   - Maps a fullscreen `LAYER_OVERLAY` (`TOP | BOTTOM | LEFT | RIGHT`, `exclusive_zone = -1`, `KB_EXCLUSIVE`, namespace `"tema-greeter"`) on every initial output and hotplugged `OutputReady` output (deduplicating via `!surfaces.iter().any(|s| s.output_id == info.wl_output_id)`).
   - Creates a non-blocking wakeup pipe (`libc::pipe2(..., O_CLOEXEC | O_NONBLOCK)`), keeping `wakeup_write: OwnedFd` alive in the main loop and cloning it into the auth worker thread so `wakeup_read` never hits `POLLHUP` EOF; drains `wakeup_read` in a loop until `EAGAIN`/`WouldBlock`.
   - Discovers `users = greetd::discover_users()` and `sessions = greetd::discover_sessions()`.
3. Centered `taffy` greeter card (`build_greeter_card_tree`):
   - Wall-clock time (`%H:%M`) + date (`%A, %B %d`), clickable User cycler pill (`HIT_USER`), clickable Session cycler pill (`HIT_SESSION`), `PasswordInput` masked-dots pill (with underdamped shake offset on auth error), optional error text, and clickable `Reboot` (`HIT_REBOOT`) / `Power Off` (`HIT_POWEROFF`) buttons (`Command::new("systemctl").arg("reboot" | "poweroff").spawn()`, logging / surfacing spawn errors gracefully without `.unwrap()`).
   - Each `GreeterSurface` stores its latest `LayoutOutput`, `pointer_pos: Option<(f64, f64)>`, `pointer_enter_serial: Option<u32>`, `last_cursor_shape: Option<u32>`, and `needs_redraw: bool` (so `SwapchainError::Exhausted` retries cleanly on `BufferReleased`).
4. Input, hit-testing & auth worker:
   - **Pointer:** `PointerEnter`/`PointerMotion` multiply surface-local logical `(x, y)` by effective scale (`scale_120 as f32 / 120.0` when `viewport_id.is_some()`, else `1.0`) before calling `surface.layout.hit_test(...)`, updating cursor shape (`SHAPE_POINTER` over a `HitId`, else `SHAPE_DEFAULT`) via `client.set_cursor_shape`. On `PointerButton` (`pressed && button == wl_pointer::BTN_LEFT`), dispatch `HIT_USER` / `HIT_SESSION` (ignored while `password.is_submitting()`) and `HIT_REBOOT` / `HIT_POWEROFF`.
   - **Keyboard:** on `Key { keysym, utf8, pressed }` (ignoring `!pressed`):
     - `0xff09` (`Tab`, when `!password.is_submitting()`): cycles `selected_session` forward and redraws.
     - `0xfe20` (`ISO_Left_Tab` / Shift+Tab, when `!password.is_submitting()`): cycles `selected_user` forward and redraws.
     - Otherwise feeds `password.handle_key(keysym, &utf8, pressed)`.
   - **Submit (`PasswordEvent::Submit`):**
     - Takes `mut pw = password.take_password()`.
     - If `greetd::socket_path_from_env()` is `None`: zeroizes `pw`, calls `password.trigger_error("GREETD_SOCK is not set")`, and redraws (never panics!).
     - Otherwise clones `wakeup_write.try_clone().ok()`, spawns worker thread calling `greetd::authenticate_and_start(&sock, &username, &pw, session.cmd.clone(), Vec::new())`, zeroizes `pw` before drop, sends `Result<(), String>` over `mpsc`, and writes `&[1u8]` to wakeup fd.
   - **Cleanup & lifecycle:** handles `LayerConfigured`, `LayerClosed`, `OutputReady`, `OutputRemoved` (`targets.clear()`, `swapchain.clear(&mut client)`, `destroy_layer_surface`), `FractionalScale`, `BufferReleased`, and minute-boundary clock ticks / 16 ms shake ticks.

### Tests

- `greeter_cli_parses_default_and_custom_config`
- `greeter_card_layout_emits_interactive_user_session_and_power_hit_rects`
- `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, `cargo build --workspace --bins`

### Done when

- All tests and workspace binaries build with 0 warnings.

### Commit

`Implement standalone tema-greeter binary with greetd IPC and GPU UI`
