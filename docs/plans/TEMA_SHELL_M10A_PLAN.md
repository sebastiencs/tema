# `tema-shell` M10a Plan — Polkit Authentication Agent (`org.freedesktop.PolicyKit1.AuthenticationAgent`)

Register `org.freedesktop.PolicyKit1.AuthenticationAgent` on the system bus inside `DbusRuntime`, drive the setuid `polkit-agent-helper-1` subprocess protocol (`polkit.rs`), and present an on-demand centered Clear Navy authentication modal (`ui/polkit_modal.rs`, reusing M9's `PasswordInput` widget!) inside `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D7, D8, and M10a).
- Base branch: `tema-shell` (`c98e1cc`, M5b + M9 complete).
- Host helper verified at `/usr/lib/polkit-1/polkit-agent-helper-1`.

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M10a)
- `crates/tema-shell/src/dbus.rs` (`DbusRuntime`, `DbusSnapshot`)
- `crates/tema-shell/src/ui/password.rs` (`PasswordInput`, `PasswordEvent`)
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M10a is done:**
- `polkit.rs`:
  - Locates `polkit-agent-helper-1` across standard distro paths (`/usr/lib/polkit-1/polkit-agent-helper-1`, `/usr/libexec/polkit-agent-helper-1`, `/usr/lib/x86_64-linux-gnu/polkit-1/polkit-agent-helper-1`, `/usr/lib/aarch64-linux-gnu/polkit-1/polkit-agent-helper-1`).
  - Resolves session ID via `resolve_session_id() -> Option<String>` (preferring non-empty `$XDG_SESSION_ID`, falling back to `/proc/self/sessionid` while rejecting `"0"`, `"4294967295"`, and empty strings).
  - Drives the `polkit-agent-helper-1 <username>` stdin/stdout line protocol (`<cookie>\n`, `PAM_PROMPT_ECHO_OFF` / `PAM_PROMPT_ECHO_ON` → password bytes + `\n` without allocating an unzeroized `format!` copy, `PAM_ERROR_MSG`, `PAM_TEXT_INFO`, `SUCCESS`, `FAILURE`), taking `mut password: String` and zeroizing password bytes (`write_volatile` + `SeqCst` fence) before drop, and reaping the child process cleanly.
  - `PolkitCommand` implements `Drop` to zeroize `password` even if dropped on shutdown/cancel/stale cookie, and manual `Debug` redacting `password`.
- `dbus.rs`:
  - Exports `org.freedesktop.PolicyKit1.AuthenticationAgent` (`BeginAuthentication` and `CancelAuthentication` taking `&self` with `Arc<Mutex<...>>` interior mutability to prevent `ObjectServer` `RwLock` deadlock!) at `/org/tema/PolkitAgent` **before** calling `org.freedesktop.PolicyKit1.Authority::RegisterAuthenticationAgent` (and `UnregisterAuthenticationAgent` on shutdown via labeled `break 'main`).
  - Returns `PolkitError::Cancelled` (`#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]`) on user cancel.
  - Runs `run_helper_auth` on a dedicated `std::thread::spawn` (never blocking `run_dbus_loop`), keeping `BeginAuthentication` pending on wrong password and incrementing `PolkitState::error_seq: u64` so repeated identical errors still trigger UI shake & reset `submitting`.
- `ui/polkit_modal.rs` (`PolkitModalView`):
  - Renders a centered Clear Navy auth card (`420 × 260`) showing `message`, `action_id`, `username`, M9's `PasswordInput` masked-dots pill (or `"Authenticating..."` while `is_submitting()`) with shake animation, optional error text, and clickable `Cancel` / `Authenticate` buttons.
- `bin/tema-shell.rs`:
  - Maps the centered `LAYER_OVERLAY` (`Anchor::empty()`, `KB_EXCLUSIVE`) modal + `PopupBackdrop` **only** while a polkit request is active, closing other popups first; checks `Escape` (`0xff1b`) **before** `PasswordInput::handle_key` so Escape always cancels even while submitting; handles `FrameDone` shake animation, `LayerConfigured`/`FractionalScale`/`BufferReleased`/`LayerClosed`/pointer clicks, and safe drop order before `gpu`.

**What is out of scope:**
- Multi-identity picker (uses the first `"unix-user"` `uid: u32` resolved via `libc::getpwuid`, falling back to current user).

## Versions

No new crate dependencies. Reuses `zbus 6.8.0` (`OwnedVariant`/`Variant`, zero `zbus::zvariant`), `ui/password.rs`, `taffy`, `GlesRenderer`.

## Dependency graph

- **Phase 1** (`polkit.rs`: helper discovery, `resolve_session_id`, line-protocol runner with zeroization + `ui/polkit_modal.rs`)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/polkit.rs`, `crates/tema-shell/src/ui/polkit_modal.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 2** (`dbus.rs` `org.freedesktop.PolicyKit1.AuthenticationAgent` D-Bus service, `PolkitError`, non-blocking helper thread & clean unregister) — depends on Phase 1
  - Touches: `crates/tema-shell/src/dbus.rs`
- **Phase 3** (On-demand `PolkitModalSurface` + keyboard/pointer/`FrameDone`/`PopupBackdrop` wiring in `bin/tema-shell.rs`) — depends on Phase 2
  - Touches: `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: `polkit-agent-helper-1` driver (`polkit.rs`) & `PolkitModalView` (`ui/polkit_modal.rs`)

- **Goal:** Implement the `polkit-agent-helper-1` protocol runner with password zeroization & session ID resolution, and `PolkitModalView` reusing `PasswordInput`.
- **Edit:**
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/polkit.rs` (create)
  - `crates/tema-shell/src/ui/polkit_modal.rs` (create)
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/polkit.rs`:
```rust
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolkitRequest {
    pub cookie: String,
    pub action_id: String,
    pub message: String,
    pub username: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PolkitState {
    pub active: Option<PolkitRequest>,
    pub last_error: Option<String>,
    pub error_seq: u64,
}

#[derive(Clone, Eq, PartialEq)]
pub enum PolkitCommand {
    Submit { cookie: String, password: String },
    Cancel { cookie: String },
}
// Manual `fmt::Debug` redacting `password` as `"<redacted>"`, AND `impl Drop for PolkitCommand` zeroizing `password` bytes via `write_volatile` + `compiler_fence(Ordering::SeqCst)`!

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HelperLine {
    PromptEchoOff(String),
    PromptEchoOn(String),
    ErrorMsg(String),
    TextInfo(String),
    Success,
    Failure,
    Unknown(String),
}
```
- `pub fn find_helper_binary() -> Option<PathBuf>`
- `pub fn resolve_session_id() -> Option<String>`: checks non-empty `$XDG_SESSION_ID`, else reads `/proc/self/sessionid` trimmed and rejects `""`, `"0"`, and `"4294967295"`.
- `pub fn parse_helper_line(line: &str) -> HelperLine`: strips only trailing `\r`/`\n` (`trim_end_matches(&['\r', '\n'][..])`), matching both `"PAM_PROMPT_ECHO_OFF"` and `"PAM_PROMPT_ECHO_OFF "` (same for `PAM_PROMPT_ECHO_ON`, `PAM_ERROR_MSG`, `PAM_TEXT_INFO`), `"SUCCESS"`, `"FAILURE"`.
- `pub fn run_helper_auth(helper: &Path, username: &str, cookie: &str, mut password: String) -> Result<(), String>`:
  - Spawns `Command::new(helper).arg(username).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())`.
  - Writes `cookie.as_bytes()` + `b"\n"`, flushes; on `PromptEchoOff`/`PromptEchoOn`, writes `password.as_bytes()` + `b"\n"` directly (no `format!` allocation!) and flushes.
  - Zeroizes `password` before returning (via a small guard/helper), kills on early error if still alive, and always calls `let _ = child.wait();` to reap the child.

In `crates/tema-shell/src/ui/polkit_modal.rs`:
- `pub const POLKIT_LOGICAL_W: u32 = 420;`
- `pub const POLKIT_LOGICAL_H: u32 = 260;`
- `pub enum PolkitModalAction { Cancel, Submit }`
- `pub struct PolkitModalView`:
  - `pub fn new() -> Self` + `impl Default`
  - `pub fn layout(&mut self, config: &ShellConfig, request: &PolkitRequest, password: &PasswordInput, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`
  - `pub fn build_and_render(&mut self, config: &ShellConfig, request: &PolkitRequest, password: &PasswordInput, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`
  - `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<PolkitModalAction>`
  - Shows `request.message`, `request.action_id`, `request.username`, masked dots (or `"Authenticating..."` while `password.is_submitting()`), shake offset, `password.error_message()`, and `Cancel` / `Authenticate` buttons.

In `crates/tema-shell/src/ui/mod.rs`:
- Declare `pub mod polkit_modal;` and re-export `PolkitModalAction`, `PolkitModalView`, `POLKIT_LOGICAL_W`, `POLKIT_LOGICAL_H`.

### Tests

- `polkit_parses_helper_protocol_lines_and_redacts_password_debug`
- `polkit_modal_view_layouts_and_hit_tests_cancel_and_submit`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell polkit::`, `cargo test -p tema-shell ui::polkit_modal::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add polkit-agent-helper-1 protocol driver and PolkitModalView`

---

## Phase 2: `org.freedesktop.PolicyKit1.AuthenticationAgent` D-Bus service (`dbus.rs`)

- **Goal:** Export `org.freedesktop.PolicyKit1.AuthenticationAgent` on the system bus inside `DbusRuntime` with exact `PolkitError::Cancelled`, `&self` interior mutability, non-blocking helper worker thread, and guaranteed `UnregisterAuthenticationAgent` on shutdown.
- **Edit:**
  - `crates/tema-shell/src/dbus.rs`

### Contracts

- Custom error:
  ```rust
  #[derive(Debug, zbus::DBusError)]
  #[zbus(prefix = "org.freedesktop.PolicyKit1.Error", impl_display = true)]
  pub enum PolkitError {
      #[zbus(error)]
      ZBus(zbus::Error),
      Cancelled(String),
      Failed(String),
  }
  ```
- Constants: `POLKIT_DEST = "org.freedesktop.PolicyKit1"`, `POLKIT_AUTHORITY_PATH = "/org/freedesktop/PolicyKit1/Authority"`, `POLKIT_AUTHORITY_IFACE = "org.freedesktop.PolicyKit1.Authority"`, `POLKIT_AGENT_PATH = "/org/tema/PolkitAgent"`.
- `#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]` taking **`&self`** on both methods (never `&mut self`!):
  - `async fn begin_authentication(&self, action_id: String, message: String, icon_name: String, details: HashMap<String, String>, cookie: String, identities: Vec<(String, HashMap<String, zbus::OwnedVariant>)>) -> Result<(), PolkitError>`:
    - Extracts `uid: u32` from the first `"unix-user"` identity (`identities`), resolves username via `libc::getpwuid_r` (falling back to `crate::pam::current_username()`).
    - Publishes `PolkitRequest` into `snapshot.polkit.active` (waking UI), stores a completion `async_channel::Sender<Result<(), PolkitError>>` keyed by `cookie`, and awaits its receiver.
  - `async fn cancel_authentication(&self, cookie: String) -> Result<(), PolkitError>`: resolves the pending channel for `cookie` with `Err(PolkitError::Cancelled("Cancelled by polkitd".into()))` and clears `active` if matching.
- Add `pub polkit: PolkitState` to `DbusSnapshot` and `pub fn send_polkit(&self, cmd: PolkitCommand)` to `DbusRuntime`.
- `PolkitCommand::Cancel { cookie }` (matching on `&mut cmd` because `PolkitCommand` implements `Drop`!): resolves pending `BeginAuthentication` for `cookie` with `Err(PolkitError::Cancelled("Authentication cancelled".into()))` and clears `active = None`, `last_error = None`.
- `PolkitCommand::Submit { cookie, password }` (matching on `&mut cmd` and extracting `let pw = std::mem::take(password);` to avoid `E0509` and unzeroized clones!):
  - If `polkit::find_helper_binary()` returns `None`, immediately sets `last_error = Some("polkit-agent-helper-1 not found".into())` and increments `error_seq += 1`, waking UI.
  - Otherwise spawns `polkit::run_helper_auth(...)` on `std::thread::spawn` (never blocking `run_dbus_loop`), sending `(cookie, Result<(), String>)` back to `run_dbus_loop` via an `async_channel`.
  - On `Ok(())`: resolves `BeginAuthentication` with `Ok(())` and clears `active = None`, `last_error = None`.
  - On `Err(msg)`: if `cookie` still matches `active`, keeps `BeginAuthentication` pending for retry, sets `last_error = Some(msg)` and increments `error_seq += 1`, waking UI!
- Registration & shutdown:
  - Call `sys_conn.object_server().at(POLKIT_AGENT_PATH, agent).await` **before** `RegisterAuthenticationAgent(("unix-session", HashMap::from([("session-id", zbus::Variant::from(session_id.as_str()))])), "", POLKIT_AGENT_PATH)`.
  - Change the early `RuntimeCommand::Shutdown => return` in `dbus.rs` to `break 'main` on a labeled outer loop so `UnregisterAuthenticationAgent` always runs cleanly on shutdown.

### Tests

- `polkit_error_name_and_unix_user_identity_extraction`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell dbus::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Register Polkit AuthenticationAgent D-Bus service in DbusRuntime`

---

## Phase 3: On-demand `PolkitModalSurface` in `tema-shell`

- **Goal:** Map the centered `PolkitModalSurface` (`Anchor::empty()`, `KB_EXCLUSIVE`) + `PopupBackdrop` whenever `dbus.snapshot().polkit.active` is `Some`, wire keyboard `PasswordInput`, `Escape`, `FrameDone` shake, and button clicks, and destroy cleanly on completion/cancel.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Track `polkit_modal: Option<PolkitModalSurface>` (`targets` before `swapchain`, owning `PasswordInput`, `last_error_seq: u64`, `frame_pending: bool`, `last_frame_at: Instant`, `pointer_pos: Option<(f64, f64)>`, dropped before `gpu` on shutdown).
2. When `dbus.snapshot().polkit.active` transitions `None -> Some(req)` (or cookie changes), close `monitor_popup`/`preview_popup`, open `PopupBackdrop` + centered `LAYER_OVERLAY` (`Anchor::empty()`, `POLKIT_LOGICAL_W × POLKIT_LOGICAL_H`, `KB_EXCLUSIVE`) initializing `last_error_seq: snap.polkit.error_seq` (so a stale `error_seq` from a prior request never triggers a spurious shake!); when it returns to `None`, close modal + backdrop cleanly. When `polkit.error_seq != modal.last_error_seq`, update `modal.last_error_seq = polkit.error_seq`, and if `let Some(msg) = polkit.last_error.as_deref()`, call `modal.password.trigger_error(msg)` and request a frame for shake animation.
3. While `polkit_modal.is_some()`:
   - Ignore `toggle_monitor_popup` / backdrop `close_monitor_popup` (clicking `backdrop` or `LayerClosed` on modal/backdrop sends `PolkitCommand::Cancel`).
   - **SECURITY — No password logging:** Handle `polkit_modal` at the **very top** of `ShellEvent::Key` **before** the existing `log::info!("key: keysym=... utf8=...")` so Polkit password characters are NEVER logged to stderr/journald! Check `pressed && keysym == 0xff1b` (Escape) **first** (before `PasswordInput::handle_key`, even when `is_submitting()`!) to send `PolkitCommand::Cancel`; otherwise delegate to `modal.password.handle_key` and consume the event so it never falls through.
   - On `PointerButton` `BTN_LEFT` inside `PolkitModalSurface`: `Cancel` → `PolkitCommand::Cancel`; `Submit` (when `!is_submitting() && !is_empty()`) → `set_submitting(true)`, `take_password()`, `dbus.send_polkit(PolkitCommand::Submit { .. })`.
   - Handle `LayerConfigured`, `FractionalScale`, `BufferReleased`, `FrameDone` (stepping `modal.password.step_animation(dt)` while `is_animating()`), and `PointerEnter`/`Motion`/`Leave`.
4. Run full `cargo fmt -- --check`, `cargo test -p tema-ipc`, `cargo test -p tema-shell`, and `cargo build --workspace --bins`.

### Done when

- All tests and workspace binaries build with 0 warnings.

### Commit

`Integrate on-demand Polkit authentication modal in tema-shell`
