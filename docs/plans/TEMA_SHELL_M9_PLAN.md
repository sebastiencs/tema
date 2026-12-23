# `tema-shell` M9 Plan — Session Lock Screen (`tema-lock`: `ext-session-lock-v1` + PAM)

Build the standalone `tema-lock` binary acquiring `ext-session-lock-v1` across all outputs (including output hotplug while locked), supporting `--daemonize` / `-f` with a readiness pipe signaled on `ext_session_lock_v1.locked` (for `tema`'s `idle.before_sleep` hook), rendering a GPU-accelerated themed lock UI with a reusable XKB password input widget, and authenticating on a dedicated `libpam` worker thread.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D2, and M9).
- Base branch & commit: `tema-shell` (`c8a545f`, M2b complete; independent of M3a/M4/M5a/M5b).
- System library: `libpam` (`/lib64/libpam.so`, verified `1.7.2` on host).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M9)
- `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/wayland/{proto,client}.rs`
- `crates/tema-shell/src/ui/{anim,layout,wallpaper}.rs`
- `crates/tema-shell/src/bin/tema-lock.rs`

## What it is, and what it is not

**What works when M9 is done:**
- `ext-session-lock-v1` client support in `wayland/{proto,client}.rs` (`ext_session_lock_manager_v1` v1, `ext_session_lock_v1`, `ext_session_lock_surface_v1`), reusing existing `ShellEvent::OutputReady(OutputInfo)` and `ShellEvent::OutputRemoved { wl_output_id }` for output hotplug while locked.
- Direct `libpam` FFI authenticator (`pam.rs`) running on a background worker thread with configurable PAM service (default `"login"`), `libc::calloc`-allocated `PamResponse` array, owned wakeup fd (`Option<OwnedFd>`), and zeroized password buffers on drop.
- Reusable `PasswordInput` widget (`ui/password.rs`) handling XKB UTF-8 text input (`utf8: &str`), Backspace, Ctrl+U (`"\x15"`) clear, Escape clear, Enter submit, masked dot rendering, and underdamped spring error shake animation (also reused by M10a Polkit and M10b Greetd).
- Standalone `tema-lock` binary (`bin/tema-lock.rs`):
  - `--daemonize` / `-f`: uses `libc::pipe2(O_CLOEXEC)` + `libc::fork()` + `libc::setsid()`; parent immediately closes write end, blocks on `read()` (retrying `EINTR`) until child writes `b'L'` upon `ShellEvent::SessionLocked`, and exits `0` (or `1` on EOF/error).
  - `--config <path>` and `--pam-service <name>` flags.
  - Locks all connected outputs (and newly hotplugged outputs via `OutputReady`, deduplicated by `wl_output_id`) with GPU Wallpaper + centered Clear Navy / themed lock card (clock, user label, `PasswordInput`, auth status), handling `BufferReleased` and `FractionalScale`.
  - Unlocks cleanly via `ext_session_lock_v1.unlock_and_destroy`, destroys lock surfaces, then does a `wl_display.sync` roundtrip on PAM success.

**What is out of scope (deferred to later milestones):**
- Polkit authentication agent (M10a) and Greetd greeter (M10b) — both reuse `ui/password.rs`.

## Versions

No new crate dependencies. Links system `libpam` via `#[link(name = "pam")]` in `crates/tema-shell/src/pam.rs` and uses existing `libc = "0.2"` for `pipe2`/`fork`/`setsid`/`calloc`/`strdup`.

## Dependency graph

- **Phase 1** (`ext-session-lock-v1` protocol + `WaylandClient` lock methods + `pam.rs` authenticator)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/wayland/proto.rs`, `crates/tema-shell/src/wayland/client.rs`, `crates/tema-shell/src/pam.rs`, `crates/tema-shell/src/bin/tema-shell.rs` (adding no-op arm for the 3 new `ShellEvent` lock variants so `--workspace --bins` compiles cleanly)
- **Phase 2** (Reusable `PasswordInput` widget in `ui/password.rs`) — depends on Phase 1
  - Touches: `crates/tema-shell/src/ui/password.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 3** (Standalone `tema-lock` binary with `--daemonize`/`-f`, output hotplug, GPU lock UI & PAM worker) — depends on Phases 1 and 2
  - Touches: `crates/tema-shell/src/bin/tema-lock.rs`

---

## Phase 1: `ext-session-lock-v1` client support & `libpam` authenticator (`pam.rs`)

- **Goal:** Add `ext-session-lock-v1` wire encoders/events to `wayland/{proto,client}.rs` and implement the `libpam` worker-thread authenticator in `pam.rs`.
- **Edit:**
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/wayland/proto.rs`
  - `crates/tema-shell/src/wayland/client.rs`
  - `crates/tema-shell/src/pam.rs` (create)
  - `crates/tema-shell/src/bin/tema-shell.rs` (add `ShellEvent::SessionLocked | ShellEvent::SessionFinished | ShellEvent::LockSurfaceConfigured { .. } => {}` arm)

### Contracts

In `crates/tema-shell/src/wayland/proto.rs` (following the existing `pub mod req` / `pub mod evt` / `pub enum Event` / `pub fn decode(...)` convention, returning `EncodedMessage`):
- `pub mod ext_session_lock_manager_v1`:
  - `pub const INTERFACE: &str = "ext_session_lock_manager_v1";`
  - `pub fn destroy(manager_id: u32) -> EncodedMessage` (opcode 0)
  - `pub fn lock(manager_id: u32, lock_id: u32) -> EncodedMessage` (opcode 1)
- `pub mod ext_session_lock_v1`:
  - `pub fn destroy(lock_id: u32) -> EncodedMessage` (opcode 0)
  - `pub fn get_lock_surface(lock_id: u32, lock_surface_id: u32, surface_id: u32, output_id: u32) -> EncodedMessage` (opcode 1)
  - `pub fn unlock_and_destroy(lock_id: u32) -> EncodedMessage` (opcode 2)
  - `pub mod evt { pub const LOCKED: u16 = 0; pub const FINISHED: u16 = 1; }` + `pub enum Event { Locked, Finished }` + `pub fn decode(...)`
- `pub mod ext_session_lock_surface_v1`:
  - `pub fn destroy(lock_surface_id: u32) -> EncodedMessage` (opcode 0)
  - `pub fn ack_configure(lock_surface_id: u32, serial: u32) -> EncodedMessage` (opcode 1)
  - `pub mod evt { pub const CONFIGURE: u16 = 0; }` + `pub enum Event { Configure { serial: u32, width: u32, height: u32 } }` + `pub fn decode(...)`

In `crates/tema-shell/src/wayland/client.rs`:
- Add `LockSurfaceIds { pub surface_id: u32, pub lock_surface_id: u32, pub viewport_id: Option<u32>, pub fractional_scale_id: Option<u32>, pub output_id: u32 }`.
- Add ONLY these 3 new `ShellEvent` variants (reusing existing `OutputReady(OutputInfo)` and `OutputRemoved { wl_output_id }`):
  - `SessionLocked`
  - `SessionFinished`
  - `LockSurfaceConfigured { surface_id: u32, serial: u32, width: u32, height: u32 }`
- Bind `ext_session_lock_manager_v1` (version 1) optionally during registry discovery (do NOT require it in `connect_with_socket`, so existing tests and compositors without it still connect cleanly; check `session_lock_manager_id` inside `lock_session()`).
- Methods on `WaylandClient`:
  - `pub fn lock_session(&mut self) -> Result<u32, WireError>`
  - `pub fn create_lock_surface(&mut self, lock_id: u32, output_id: u32) -> Result<LockSurfaceIds, WireError>`:
    - Creates `wl_surface`, optional `wp_viewport` + `wp_fractional_scale_v1`, and calls `ext_session_lock_v1::get_lock_surface`.
    - **CRITICAL PROTOCOL RULE:** Do **NOT** call `wl_surface::commit(surface_id)` in `create_lock_surface`! Per `ext-session-lock-v1`, committing before acking the first configure raises `CommitBeforeFirstAck`.
  - `pub fn present_lock_buffer(&mut self, ids: &LockSurfaceIds, serial: Option<u32>, buffer_id: u32, logical_w: u32, logical_h: u32, phys_w: u32, phys_h: u32)`: sends `ext_session_lock_surface_v1::ack_configure` when `serial.is_some()`, sets viewport destination if `viewport_id.is_some()`, attaches + damages + commits.
  - `pub fn ack_and_present_lock_solid(&mut self, ids: &LockSurfaceIds, serial: Option<u32>, logical_w: u32, logical_h: u32, scale_120: u32, color: Rgba) -> Result<ShmBuffer, WireError>`
  - `pub fn destroy_lock_surface(&mut self, ids: &LockSurfaceIds)` (destroys `viewport_id`, `fractional_scale_id`, `lock_surface_id`, `surface_id` in order and cleans `self.objects`).
  - `pub fn unlock_and_destroy_lock(&mut self, lock_id: u32)`: sends `ext_session_lock_v1::unlock_and_destroy(lock_id)` and removes `lock_id` from `self.objects`.
  - `pub fn roundtrip_sync(&mut self) -> Result<(), WireError>`: exposes a public `wl_display.sync` roundtrip so `tema-lock` can wait until unlock + surface destruction have been processed by the compositor before exiting.

In `crates/tema-shell/src/pam.rs`:
```rust
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthResult {
    Authenticated,
    Failed(String),
}
```
Exact `#[repr(C)]` FFI structs & constants matching `<security/_pam_types.h>` / `<security/pam_appl.h>`:
- `PAM_SUCCESS: c_int = 0`, `PAM_BUF_ERR: c_int = 5`, `PAM_CONV_ERR: c_int = 19`
- `PAM_PROMPT_ECHO_OFF: c_int = 1`, `PAM_PROMPT_ECHO_ON: c_int = 2`, `PAM_ERROR_MSG: c_int = 3`, `PAM_TEXT_INFO: c_int = 4`
- `#[repr(C)] struct PamMessage { msg_style: c_int, msg: *const c_char }`
- `#[repr(C)] struct PamResponse { resp: *mut c_char, resp_retcode: c_int }`
- `#[repr(C)] struct PamConv { conv: Option<unsafe extern "C" fn(c_int, *mut *const PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int>, appdata_ptr: *mut c_void }`
- `#[link(name = "pam")] extern "C" { pam_start, pam_authenticate, pam_acct_mgmt, pam_end, pam_strerror }`
- Inside `conv`:
  - Guard `num_msg <= 0 || msg.is_null() || resp.is_null() || appdata_ptr.is_null()` → return `PAM_CONV_ERR`.
  - Allocate `resp` array with `libc::calloc(num_msg as usize, std::mem::size_of::<PamResponse>())` (must use C allocator because `libpam` calls `free()` on both `resp[i].resp` and `*resp`).
  - For `PAM_PROMPT_ECHO_OFF` / `PAM_PROMPT_ECHO_ON`: `libc::strdup` the NUL-terminated password `Vec<u8>` buffer; on allocation failure or null `*msg.add(i)` / unknown `msg_style`, free any already-allocated `resp[j].resp` and `resp` array, set `*resp = null_mut()`, return `PAM_BUF_ERR` / `PAM_CONV_ERR`.
  - For `PAM_ERROR_MSG` / `PAM_TEXT_INFO`: leave `resp[i].resp = null_mut()`, return `PAM_SUCCESS`.
- `pub fn current_username() -> String`: resolves current user via `libc::geteuid()` + `libc::getpwuid_r` (falling back to `$USER` or `"user"`).
- `pub fn authenticate(service: &str, username: &str, password: &str) -> AuthResult`: rejects interior NUL bytes cleanly (returning `AuthResult::Failed(...)` without panicking), stores the NUL-terminated password in a mutable `Vec<u8>` passed via `appdata_ptr`, runs `pam_start` → `pam_authenticate` → `pam_acct_mgmt`, copies `pam_strerror(pamh, rc)` into a `String` **before** calling `pam_end(pamh, rc)`, and zeroes the `Vec<u8>` password buffer with `write_volatile` + `compiler_fence(Ordering::SeqCst)` before returning.
- `pub fn spawn_auth_worker(service: String, username: String, mut password: String, wakeup_fd: Option<OwnedFd>) -> std::sync::mpsc::Receiver<AuthResult>`:
  - Owns `wakeup_fd: Option<OwnedFd>` (never a raw borrowed fd, preventing close/reuse races if the main thread exits while PAM is still delaying).
  - Runs `authenticate`, zeroes `password` bytes before drop, sends `AuthResult`, and writes `&[1u8]` to `wakeup_fd` if `Some`.

### Steps

1. Add `ext_session_lock_*` encoders/constants to `crates/tema-shell/src/wayland/proto.rs`.
2. Add lock session methods, `LockSurfaceIds`, and the 3 new `ShellEvent` variants to `crates/tema-shell/src/wayland/client.rs` (and add the no-op match arm in `crates/tema-shell/src/bin/tema-shell.rs`).
3. Create `crates/tema-shell/src/pam.rs` and export `pub mod pam;` in `crates/tema-shell/src/lib.rs`.
4. Add unit tests for `ext_session_lock` wire encoding/dispatch (explicitly asserting `create_lock_surface` sends NO premature `wl_surface::commit`) and `pam::current_username()`.

### Tests

- `proto_encodes_ext_session_lock_requests`
- `client_lock_session_creates_surface_without_early_commit_handles_configure_and_unlocks`
- `pam_current_username_is_non_empty`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell wayland::`, `cargo test -p tema-shell pam::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add ext-session-lock-v1 client support and libpam authenticator`

---

## Phase 2: Reusable `PasswordInput` widget (`ui/password.rs`)

- **Goal:** Implement the reusable XKB password input widget with masked dots, Ctrl+U / Escape clear, underdamped spring shake animation, and zeroized drop.
- **Edit:**
  - `crates/tema-shell/src/ui/password.rs` (create)
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/ui/password.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasswordEvent {
    Changed,
    Submit,
    Cleared,
    None,
}

pub struct PasswordInput { /* buffer: String, shake: SpringFloat, error_message: Option<String>, submitting: bool */ }
```
Public API on `PasswordInput`:
- `pub fn new() -> Self`
- `pub fn handle_key(&mut self, keysym: u32, utf8: &str, pressed: bool) -> PasswordEvent`:
  - Matches `ShellEvent::Key.utf8` directly (`&str`).
  - Ignores key releases (`!pressed`) and input while `self.submitting` is `true`.
  - `0xff08` (BackSpace): if `!self.buffer.is_empty()` pops last char and returns `PasswordEvent::Changed`, else `PasswordEvent::None`.
  - `0xff0d` / `0xff8d` (Return / KP_Enter): if `!self.buffer.is_empty()` sets `submitting = true` and returns `PasswordEvent::Submit`, else `PasswordEvent::None`.
  - `0xff1b` (Escape) or `utf8 == "\x15"` (Ctrl+U): clears buffer & `error_message`; returns `PasswordEvent::Cleared` if buffer or error was non-empty, else `PasswordEvent::None`.
  - Printable UTF-8 (`!utf8.is_empty()` and `!utf8.chars().any(|c| c.is_control())`): appends if `self.buffer.len() + utf8.len() <= 256`, clears `error_message`, returns `PasswordEvent::Changed`.
- `pub fn take_password(&mut self) -> String`: moves out the password string (replacing internal buffer with `String::new()`).
- `pub fn clear(&mut self)`: securely zeroes bytes via `unsafe { for b in self.buffer.as_bytes_mut() { std::ptr::write_volatile(b, 0); } std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst); }` and calls `self.buffer.clear()`.
- `pub fn set_submitting(&mut self, submitting: bool)` / `pub fn is_submitting(&self) -> bool`
- `pub fn trigger_error(&mut self, message: impl Into<String>)`: clears buffer, sets `submitting = false`, stores `error_message`, and starts an underdamped shake via `self.shake = SpringFloat::new(14.0, 520.0, 14.0); self.shake.set_target(0.0);` (uses existing `SpringFloat` API without modifying `ui/anim.rs`!).
- `pub fn step_animation(&mut self, dt_secs: f32) -> bool` / `pub fn is_animating(&self) -> bool` / `pub fn shake_offset_px(&self, scale: f32) -> f32`
- `pub fn masked_dots(&self) -> String` (`•` repeated `buffer.chars().count().min(32)` times).
- `pub fn error_message(&self) -> Option<&str>` / `pub fn len(&self) -> usize` / `pub fn is_empty(&self) -> bool`
- `impl Drop for PasswordInput`: calls `self.clear()`.

In `crates/tema-shell/src/ui/mod.rs`:
- Declare `pub mod password;` and re-export `PasswordEvent`, `PasswordInput`.

### Steps

1. Implement `crates/tema-shell/src/ui/password.rs`.
2. Export in `crates/tema-shell/src/ui/mod.rs`.
3. Add unit tests covering key handling (typing, Backspace, Ctrl+U, Escape, Enter), error shake convergence, and masked dots.

### Tests

- `password_input_handles_typing_backspace_ctrl_u_escape_and_submit`
- `password_input_error_triggers_shake_animation_and_settles`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell ui::password::` pass with 0 warnings.

### Commit

`Add reusable PasswordInput widget with error shake animation`

---

## Phase 3: Standalone `tema-lock` binary (`bin/tema-lock.rs`)

- **Goal:** Implement `tema-lock` with `--daemonize`/`-f` readiness pipe on `SessionLocked`, multi-output + hotplug lock surfaces, GPU wallpaper + themed lock card, and non-blocking PAM authentication.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-lock.rs`

### Contracts & Behavior

1. CLI arguments:
   - `--daemonize` or `-f`: create a readiness pipe via `libc::pipe2(&mut fds, libc::O_CLOEXEC)` before `libc::fork()`:
     - **Parent:** immediately `libc::close(write_fd)` (so child failure yields EOF instead of deadlock!), loop `libc::read(read_fd, &mut byte, 1)` retrying on `EINTR`, `libc::close(read_fd)`, exit `0` if `n == 1 && byte == b'L'` else exit `1`.
     - **Child:** `libc::setsid()`, `libc::close(read_fd)`, keep `write_fd` wrapped in `Option<OwnedFd>`, and write `b'L'` then drop/close it the instant `ShellEvent::SessionLocked` arrives.
   - `--config <path>`: optional KDL config path (defaults to `config::default_config_path()`).
   - `--pam-service <name>`: optional PAM service name (defaults to `"login"`).
2. Wayland + GPU setup (after fork if `--daemonize`):
   - Connects `WaylandClient::connect()`, acquires lock via `client.lock_session()`, creates a `LockSurface` for every output in `client.outputs()`.
   - Initializes GPU (`GbmAllocator`, `EglContext`, `GlesRenderer`, `TextEngine`, `WallpaperRenderer` with `wallpaper` declared before `renderer` in `GpuState`, and `targets` before `swapchain` in `LockSurface`) with `wl_shm` fallback.
   - Creates a wakeup pipe via `libc::pipe2(&mut fds, libc::O_CLOEXEC | libc::O_NONBLOCK)`; when spawning PAM auth, dup the write end via `write_fd.try_clone().ok()` to pass an `OwnedFd` to `pam::spawn_auth_worker`. Drain the read end in a loop until `EAGAIN`/`WouldBlock` on wakeup.
3. Rendering each lock surface:
   - Full-bleed GPU wallpaper (`WallpaperRenderer::draw`) + centered Clear Navy / themed lock card (`taffy` `UiNode` card with `theme.surface` fill, `theme.accent` border, soft shadow, `PasswordInput::shake_offset_px(scale)` horizontal offset):
     - Large bold wall-clock time (`%H:%M`) + date (`%A, %B %d`), formatted via local `libc::localtime_r` + `libc::strftime` helper using `.cast::<libc::c_char>()` (keeps M9 independent of M3a).
     - Username (`pam::current_username()`).
     - Rounded password input pill showing masked dots (`•`), `"Authenticating..."` while `is_submitting()`, or placeholder `"Enter password"`.
     - Optional `theme.danger` error message below the pill when auth fails.
   - **Serial & configure guard rules:** Track `configured: Option<(u32, u32)>` and `pending_serial: Option<u32>` on every `LockSurface`. Pass `serial: Some(serial)` **only** in response to `LockSurfaceConfigured` (retaining `pending_serial` if `SwapchainError::Exhausted` occurs and retrying on `BufferReleased`), and `None` on all subsequent redraws. **CRITICAL:** Always skip redrawing any `LockSurface` whose `configured.is_none()` (in `FractionalScale`, `Key`, clock tick, shake animation, and PAM wakeup handlers) so a lock surface is never committed before its first `ack_configure` (`CommitBeforeFirstAck`).
4. Event loop (`poll()` over `[wayland_fd, pam_wakeup_read_fd]` with minute-boundary clock timeout or 16 ms timeout while shake animation is active; track `session_locked: bool` and `pending_unlock: bool`):
   - `SessionLocked`: set `session_locked = true`, write `b'L'` to readiness pipe (if `--daemonize`) and close write end; if `pending_unlock` was already set, immediately perform the unlock sequence below.
   - `SessionFinished`: log error and exit non-zero (compositor refused or terminated lock).
   - `OutputReady(info)`: if no `LockSurface` exists for `info.wl_output_id` (deduplicating against `DuplicateOutput`), create and map a new `LockSurface`.
   - `OutputRemoved { wl_output_id }`: clean up the removed output's `LockSurface`.
   - `LockSurfaceConfigured { surface_id, serial, width, height }`: store `configured = Some((width, height))` and render/present with `Some(serial)`.
   - `FractionalScale { surface_id, scale_120 }`: update surface scale and redraw (with `serial: None`) **only if** `configured.is_some()`.
   - `BufferReleased { buffer_id }`: call `swapchain.mark_released(buffer_id)` (or destroy released `ShmBuffer`), and retry presenting if `pending_serial.is_some()`.
   - `Key { keysym, utf8, pressed }`: feed `PasswordInput::handle_key(keysym, &utf8, pressed)`; on `PasswordEvent::Changed | PasswordEvent::Cleared`, redraw configured lock surfaces; on `PasswordEvent::Submit`, spawn `pam::spawn_auth_worker` with cloned `OwnedFd` wakeup write end and redraw configured lock surfaces (`"Authenticating..."`).
   - PAM worker wakeup: drain pipe until `WouldBlock`, check `Receiver::try_recv()`; on `AuthResult::Authenticated`, if `session_locked` call `client.unlock_and_destroy_lock(lock_id)`, destroy all lock surfaces, call `client.roundtrip_sync()`, and exit `0` (else set `pending_unlock = true` to avoid `InvalidUnlock`); on `AuthResult::Failed(msg)`, call `password.trigger_error(msg)` and redraw configured lock surfaces to animate shake.

### Steps

1. Implement `crates/tema-shell/src/bin/tema-lock.rs`.
2. Run formatting, tests, and full workspace binary build.

### Tests

- `cargo fmt -- --check`
- `cargo test -p tema-shell`
- `cargo build --workspace --bins`

### Done when

- All tests and workspace binaries (`tema`, `temactl`, `tema-shell`, `tema-lock`, `tema-greeter`) build with 0 warnings.

### Commit

`Implement standalone tema-lock session lock binary with PAM and --daemonize`
