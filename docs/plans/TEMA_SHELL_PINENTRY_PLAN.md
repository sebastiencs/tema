# `tema-shell` Native GPG Pinentry (`pinentry-tema`) Plan

Add a native Wayland GPG pinentry to `tema-shell` consisting of a thin `pinentry-tema` binary speaking the Assuan protocol with `gpg-agent` and a dedicated `$XDG_RUNTIME_DIR/tema-shell-pinentry.sock` (`0600`) IPC channel into the running `tema-shell` daemon, which renders a Clear Navy layer-shell modal (`GetPin` with optional repeat & eye toggle, `Confirm`, and `Message`). When `WAYLAND_DISPLAY` is unset or `tema-shell` is not running (e.g. SSH or TTY), `pinentry-tema` transparently `exec`s `pinentry-curses` (falling back to `pinentry-tty`).

## Prerequisites

- Repo at `wip` (`620a8ee` or later) with `crates/tema-shell` building and passing `cargo test -p tema-shell -- --test-threads=8`.
- No new crate dependencies required.

## Read First

- `crates/tema-shell/src/ctl.rs` (Unix socket server/client pattern, `0600` permissions, nonblocking accept)
- `crates/tema-shell/src/polkit.rs` (`zeroize_string`, redacted `Debug`, `Drop` zeroization)
- `crates/tema-shell/src/ui/password.rs` (`PasswordInput`, `PasswordEvent`, `SpringFloat` shake)
- `crates/tema-shell/src/ui/polkit_modal.rs` (`PolkitModalView`, Clear Navy modal layout & styling)
- `crates/tema-shell/src/bin/tema-shell.rs` (`PolkitModalSurface`, `sync_polkit_modal`, `present_polkit_modal`, `close_polkit_modal`, `close_backdrop_if_unused`, main `poll()` loop)

## What It Is, and What It Is Not

**What works when done:**
- Setting `pinentry-program /path/to/pinentry-tema` in `~/.gnupg/gpg-agent.conf` (and `gpgconf --kill gpg-agent`) shows a native Clear Navy `tema-shell` modal for GPG signing, decryption, SSH-agent via `gpg-agent`, and key generation (`SETREPEAT`).
- Supports `GETPIN` (masked input, eye toggle to reveal/hide, optional repeat field with mismatch shake & `S PIN_REPEATED`), `CONFIRM` (OK / optional Not OK / Cancel), and `MESSAGE` (OK).
- Disconnects from `gpg-agent` (timeout or `Ctrl-C`) immediately close the modal via `POLLHUP` on the pinentry client socket.
- Outside Wayland or when `tema-shell` is not running, `pinentry-tema` `exec`s `pinentry-curses` (falling back to `pinentry-tty`) before greeting `gpg-agent`.
- Passphrases are never logged (`Debug` redacts them) and are zeroized in memory on drop.

**Out of scope (deferred / non-goals):**
- Passphrase strength bar (`SETQUALITYBAR` — accepted as a no-op `OK` in Assuan).
- External password cache / Secret Service integration (`OPTION allow-external-password-cache` — accepted as a no-op `OK`).
- Built-in `/dev/tty` fallback when neither `pinentry-curses` nor `pinentry-tty` is installed (returns an Assuan error with a clear message instead).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | **Modal UI (1A):** Polkit-style Clear Navy modal (`420` logical px wide) supporting `GetPin` (masked `PasswordInput`, eye toggle, optional `SETREPEAT` second field), `Confirm` (OK / optional Not OK / Cancel), and `Message` (OK). No quality bar. |
| D2 | **Dedicated IPC socket (2A):** `$XDG_RUNTIME_DIR/tema-shell-pinentry.sock` (`0600`), separate from `tema-shell.sock`, holding the client connection open until the user submits/cancels so `tema-shell` can detect `POLLHUP` on `gpg-agent` timeout/cancel. |
| D3 | **Fallback (3A):** Before writing the Assuan greeting, if `WAYLAND_DISPLAY` is unset/empty or the pinentry socket cannot be reached, `pinentry-tema` `exec`s `pinentry-curses` (falling back to `pinentry-tty`) with the original arguments. |
| D4 | **Packaging (4A):** Standalone binary `crates/tema-shell/src/bin/pinentry-tema.rs` in the `tema-shell` crate (matching `tema-lock` and `tema-greeter`). |

## Versions

No new dependencies. Reuses existing workspace crates in `crates/tema-shell/Cargo.toml`: `serde = "1"`, `serde_json = "1"`, `libc = "0.2"`, `nix = "0.31"` (with `poll`), `log = "0.4"`, `taffy = "0.17.0"`.

## Dependency Graph

```text
Phase 1 (pinentry.rs + lib.rs)
   ├──▶ Phase 2 (bin/pinentry-tema.rs)          [parallel with Phase 3]
   └──▶ Phase 3 (ui/password.rs, ui/pinentry_modal.rs, ui/mod.rs)
           │
           ▼
        Phase 4 (bin/tema-shell.rs)             [depends on Phase 1 + Phase 3]
```

| Phase | Files touched | Can run in parallel with |
|---|---|---|
| Phase 1 | `crates/tema-shell/src/pinentry.rs` (new), `crates/tema-shell/src/lib.rs` | — |
| Phase 2 | `crates/tema-shell/src/bin/pinentry-tema.rs` (new) | Phase 3 |
| Phase 3 | `crates/tema-shell/src/ui/password.rs`, `crates/tema-shell/src/ui/pinentry_modal.rs` (new), `crates/tema-shell/src/ui/mod.rs` | Phase 2 |
| Phase 4 | `crates/tema-shell/src/bin/tema-shell.rs` | — |

---

## Phase 1 — Pinentry IPC Protocol, Server/Client, and Assuan State Machine

**Goal:** Implement the pinentry IPC wire types, dedicated `0600` Unix socket server/client with disconnect detection and passphrase zeroization, and the Assuan protocol state machine in `crates/tema-shell/src/pinentry.rs`.

**Edit:**
- `crates/tema-shell/src/pinentry.rs` (new)
- `crates/tema-shell/src/lib.rs`

### Contracts

Add `pub mod pinentry;` (alphabetical, between `pam` and `polkit`) in `crates/tema-shell/src/lib.rs`.

In `crates/tema-shell/src/pinentry.rs`:

```rust
use std::{
    ffi::OsStr,
    fmt,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        io::{AsRawFd, RawFd},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    ptr,
    sync::atomic::{compiler_fence, Ordering},
    time::Duration,
};

use serde::{Deserialize, Serialize};

pub const ASSUAN_ERR_CANCELLED: u32 = 83886179;     // GPG_ERR_CANCELED (source=Pinentry, (5<<24)|99)
pub const ASSUAN_ERR_NOT_CONFIRMED: u32 = 83886194; // GPG_ERR_NOT_CONFIRMED (source=Pinentry, (5<<24)|114)
pub const ASSUAN_ERR_GENERAL: u32 = 83886081;       // GPG_ERR_GENERAL (source=Pinentry, (5<<24)|1)
pub const ASSUAN_ERR_UNKNOWN_CMD: u32 = 275;        // ASSUAN_Unknown_Command

const MAX_IPC_LINE_BYTES: u64 = 16 * 1024;
const SERVER_READ_TIMEOUT: Duration = Duration::from_millis(500);
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PinentryKind {
    GetPin,
    Confirm,
    Message,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PinentryRequest {
    pub kind: PinentryKind,
    pub title: String,
    pub description: String,
    pub prompt: String,
    pub error: Option<String>,
    pub ok_label: String,
    pub cancel_label: String,
    pub not_ok_label: Option<String>,
    pub repeat_prompt: Option<String>,
    pub repeat_error: String,
    pub one_button: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PinentryReply {
    Pin { passphrase: String, repeated: bool },
    Confirmed,
    NotConfirmed,
    Cancelled,
    Busy,
    Error { message: String },
}
```

Delicate bodies to implement in full:

```rust
pub fn zeroize_string(s: &mut String) {
    // SAFETY: `as_bytes_mut` exposes valid initialized bytes of `s`;
    // writing zeros preserves valid UTF-8 before `clear()`.
    unsafe {
        for b in s.as_bytes_mut() {
            ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    s.clear();
}

impl fmt::Debug for PinentryReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pin { repeated, .. } => f
                .debug_struct("Pin")
                .field("passphrase", &"<redacted>")
                .field("repeated", repeated)
                .finish(),
            Self::Confirmed => write!(f, "Confirmed"),
            Self::NotConfirmed => write!(f, "NotConfirmed"),
            Self::Cancelled => write!(f, "Cancelled"),
            Self::Busy => write!(f, "Busy"),
            Self::Error { message } => f.debug_struct("Error").field("message", message).finish(),
        }
    }
}

impl Drop for PinentryReply {
    fn drop(&mut self) {
        if let Self::Pin { passphrase, .. } = self {
            zeroize_string(passphrase);
        }
    }
}
```

Socket path, server, pending client, and client API:

```rust
pub fn default_pinentry_socket_path() -> PathBuf;
pub fn probe_pinentry_daemon(socket_path: &Path) -> bool;
pub fn send_pinentry_request(
    socket_path: &Path,
    request: &PinentryRequest,
) -> Result<PinentryReply, String>;

#[derive(Debug)]
pub struct PinentryServer {
    listener: UnixListener,
    path: PathBuf,
}

impl PinentryServer {
    pub fn bind(path: PathBuf) -> std::io::Result<Self>;
    pub fn as_raw_fd(&self) -> RawFd;
    pub fn accept_request(&self) -> std::io::Result<Option<(PinentryRequest, PendingPinentryClient)>>;
}

pub struct PendingPinentryClient {
    stream: UnixStream,
    replied: bool,
}

impl PendingPinentryClient {
    pub fn as_raw_fd(&self) -> RawFd;
    /// Non-blocking `MSG_PEEK` check: returns `true` when the peer has closed/disconnected.
    pub fn is_disconnected(&self) -> bool;
    /// Write the JSON reply line (zeroizing any serialized passphrase bytes), flush, and shut down.
    pub fn send_reply(mut self, reply: PinentryReply);
}
```

Assuan escaping & session API:

```rust
/// Decode Assuan percent-escapes (`%XX` -> byte; invalid sequences kept literally).
pub fn assuan_unescape(input: &str) -> String;

/// Encode a value for an Assuan `D ` data line (`%`, `\r`, `\n` -> `%25`, `%0D`, `%0A`).
pub fn assuan_escape(input: &str) -> String;

pub trait PinentryBackend {
    fn prompt(&mut self, request: &PinentryRequest) -> Result<PinentryReply, String>;
}

#[derive(Debug, Default)]
pub struct AssuanSession { /* fields: title, description, prompt, error, ok_label, cancel_label, not_ok_label, repeat_prompt, repeat_error, keyinfo */ }

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssuanStep {
    Continue,
    Bye,
}

impl AssuanSession {
    pub fn new() -> Self;
    /// Process one Assuan input line (trailing `\r`/`\n` stripped), writing response lines to `out`.
    pub fn handle_line<B: PinentryBackend, W: Write>(
        &mut self,
        line: &str,
        backend: &mut B,
        out: &mut W,
    ) -> std::io::Result<AssuanStep>;
}
```

### Steps

1. Implement `default_pinentry_socket_path()` via a testable helper `default_pinentry_socket_path_from(xdg_runtime_dir: Option<&OsStr>) -> PathBuf`: if `XDG_RUNTIME_DIR` is non-empty and absolute, return `<dir>/tema-shell-pinentry.sock`; otherwise return `/tmp/tema-shell-pinentry-<euid>.sock` (using `unsafe { libc::geteuid() }`).
2. Implement `PinentryServer::bind(path)`:
   - Mirror `CtlServer::bind`: remove stale socket if present, `UnixListener::bind(&path)`, set `0o600` permissions, `set_nonblocking(true)`.
   - Implement `Drop for PinentryServer` to `let _ = std::fs::remove_file(&self.path);`.
3. Implement `PinentryServer::accept_request(&self)`:
   - Loop internally until a valid `PinentryRequest` is accepted or `ErrorKind::WouldBlock` occurs (so `Ok(None)` is returned **only** on `ErrorKind::WouldBlock`, never prematurely terminating a caller's drain loop):
     - Call `self.listener.accept()`; return `Ok(None)` on `ErrorKind::WouldBlock`.
     - Set `stream.set_nonblocking(false)` and `stream.set_read_timeout(Some(SERVER_READ_TIMEOUT))`, `stream.set_write_timeout(Some(SERVER_READ_TIMEOUT))`.
     - Read a single newline-delimited line capped at `MAX_IPC_LINE_BYTES` (using `Read::take(MAX_IPC_LINE_BYTES + 1)` + `BufReader::read_line`). On per-client `Err(e)` (timeout, reset, invalid UTF-8), log at `debug!` and `continue` the accept loop (never return `Err(e)` for a single bad client).
     - **Probe handling:** if the trimmed line is empty (EOF from `probe_pinentry_daemon`) or `"\"probe\""` / `{"probe":true}`, close and `continue` the accept loop so probing never opens a modal, logs an error, or stalls a queued request.
     - Deserialize `PinentryRequest` via `serde_json::from_str`. On malformed JSON or oversized line, send `PinentryReply::Error { message }` and `continue` the accept loop.
     - Clear read timeout (`stream.set_read_timeout(None)`) and set `stream.set_nonblocking(true)` before returning `Ok(Some((request, PendingPinentryClient { stream, replied: false })))`.
4. Implement `PendingPinentryClient`:
   - `as_raw_fd(&self)` returns `self.stream.as_raw_fd()`.
   - `is_disconnected(&self)`: calls `libc::recv(self.stream.as_raw_fd(), &mut buf as *mut u8 as *mut libc::c_void, 1, libc::MSG_PEEK | libc::MSG_DONTWAIT)`. Returns `true` when `n == 0` (peer EOF) or `n < 0` with `errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR`; returns `false` otherwise.
   - `send_reply(mut self, reply: PinentryReply)`: sets `self.replied = true`, temporarily sets `set_nonblocking(false)` + `set_write_timeout(Some(SERVER_READ_TIMEOUT))`, serializes `reply` to `Vec<u8>` + `b'\n'`, writes all, flushes, shuts down `Shutdown::Both`, and **zeroizes the serialized `Vec<u8>` buffer** with `ptr::write_volatile` + `compiler_fence(Ordering::SeqCst)` before returning (since it may contain a passphrase).
   - `Drop for PendingPinentryClient`: if `!self.replied`, best-effort write `PinentryReply::Cancelled` (so an unexpected drop never leaves `pinentry-tema` hanging).
5. Implement `probe_pinentry_daemon(socket_path: &Path) -> bool`:
   - Verify via `symlink_metadata(socket_path)` that it is a socket owned by `geteuid()` (avoids connecting to another user's socket in `/tmp`).
   - Connect via `UnixStream::connect(socket_path)` and immediately drop (EOF). Return `true` on `Ok(_)`, `false` on error.
6. Implement `send_pinentry_request(socket_path, request)`:
   - Verify socket via `symlink_metadata(socket_path)` (`meta.file_type().is_socket()` and `meta.uid() == geteuid()`).
   - Connect via `UnixStream::connect(socket_path)`, set write timeout `PROBE_TIMEOUT`, leave **no read timeout** (the user may take arbitrarily long to type a passphrase, and `gpg-agent` enforces its own timeout by killing `pinentry-tema`).
   - Serialize `request` + `\n`, write & flush.
   - Read one reply line directly from `stream` into a `mut buf: Vec<u8>` (reading chunks up to `MAX_IPC_LINE_BYTES + 1` until `b'\n'` or EOF, avoiding `BufReader`'s unzeroized 8 KiB internal buffer), parse `let parsed = std::str::from_utf8(&buf).map_err(...).and_then(|s| serde_json::from_str::<PinentryReply>(s.trim()).map_err(...))`, and **always** zeroize `buf` (`ptr::write_volatile` + `compiler_fence(Ordering::SeqCst)`) on both `Ok` and `Err` paths before returning `parsed`.
7. Implement `assuan_unescape` and `assuan_escape`:
   - `assuan_unescape`: walk bytes; on `%` followed by two ASCII hex digits, push the decoded byte; otherwise push the raw byte; convert via `String::from_utf8_lossy` (handling UTF-8 percent-encoded sequences like `%C3%A9` → `é`).
   - `assuan_escape`: replace `%` → `%25`, `\r` → `%0D`, `\n` → `%0A`.
8. Implement `AssuanSession::handle_line`:
   - Trim trailing `\r` and `\n`. Ignore empty lines and lines starting with `#` (return `Continue` with no output).
   - Split first whitespace-delimited token as `cmd` (ASCII-uppercased) and remainder (trimmed of leading single space) as `arg`.
   - Commands:
     - `SETDESC` → `self.description = assuan_unescape(arg);` → `OK\n`
     - `SETPROMPT` → `self.prompt = assuan_unescape(arg);` → `OK\n`
     - `SETTITLE` → `self.title = assuan_unescape(arg);` → `OK\n`
     - `SETERROR` → `let s = assuan_unescape(arg); self.error = if s.is_empty() { None } else { Some(s) };` → `OK\n`
     - `SETOK` → `self.ok_label = assuan_unescape(arg);` → `OK\n`
     - `SETCANCEL` → `self.cancel_label = assuan_unescape(arg);` → `OK\n`
     - `SETNOTOK` → `let s = assuan_unescape(arg); self.not_ok_label = if s.is_empty() { None } else { Some(s) };` → `OK\n`
     - `SETREPEAT` → `let s = assuan_unescape(arg); self.repeat_prompt = Some(if s.is_empty() { "Repeat:".to_string() } else { s });` → `OK\n`
     - `SETREPEATERROR` → `self.repeat_error = assuan_unescape(arg);` → `OK\n`
     - `SETKEYINFO` → store `keyinfo` (ignored or metadata), `OK\n`
     - `SETQUALITYBAR` | `SETQUALITYBAR_TT` | `SETTIMEOUT` | `OPTION` | `NOP` → `OK\n`
     - `RESET` → reset all prompt fields to defaults, `OK\n`
     - `GETINFO`: match `arg.trim()`:
       - `pid` → `D <pid>\nOK\n`
       - `flavor` → `D tema\nOK\n`
       - `version` → `D 0.1.0\nOK\n`
       - `ttyinfo` → `D - - - - 0/0 0\nOK\n`
       - anything else → `ERR {ASSUAN_ERR_UNKNOWN_CMD} Unknown info\n`
     - `BYE` → `OK closing connection\n`, return `Ok(AssuanStep::Bye)`
     - Shared request builder `fn build_request(&self, kind: PinentryKind, one_button: bool) -> PinentryRequest` used by `GETPIN`, `CONFIRM`, and `MESSAGE`:
       - Defaults: `title`: `"GPG Pinentry"` if empty, `prompt`: `"Passphrase:"` if empty, `ok_label`: `"OK"` if empty, `cancel_label`: `"Cancel"` if empty, `repeat_error`: `"Passphrases do not match"` if empty.
       - Strip mnemonic underscores (`_OK` → `OK`, `_Cancel` → `Cancel`, `_No` → `No`, preserving `__` → `_`) via `strip_mnemonic_underscore(&str) -> String` on `ok_label`, `cancel_label`, and `not_ok_label`.
     - `GETPIN`: build `self.build_request(PinentryKind::GetPin, false)`. Call `let result = backend.prompt(&req);`.
       - Always clear one-shot `self.error = None` and `self.repeat_prompt = None` after the prompt completes (per pinentry spec).
       - Match `result` **by reference** (because `PinentryReply` implements `Drop` and its fields cannot be moved out):
         - `Ok(ref reply)` → match `reply`:
           - `PinentryReply::Pin { passphrase, repeated }`:
             - If `*repeated`, write `S PIN_REPEATED\n`.
             - If `!passphrase.is_empty()`, compute `let mut escaped = assuan_escape(passphrase);`, write `D {escaped}\n`, and immediately `zeroize_string(&mut escaped);`.
             - Write `OK\n` (`reply`'s `Drop` zeroizes `passphrase` when `result` leaves scope).
           - `PinentryReply::Cancelled` → `ERR {ASSUAN_ERR_CANCELLED} Operation cancelled\n`
           - `PinentryReply::Busy` → `ERR {ASSUAN_ERR_GENERAL} Another prompt is active\n`
           - `PinentryReply::Error { message }` → `ERR {ASSUAN_ERR_GENERAL} <single-line sanitized message>\n`
           - Any other variant → `ERR {ASSUAN_ERR_GENERAL} Unexpected reply\n`
         - `Err(message)` → `ERR {ASSUAN_ERR_GENERAL} <single-line sanitized message>\n`
     - `CONFIRM`: `let one_button = arg.trim() == "--one-button";` build `self.build_request(PinentryKind::Confirm, one_button)`. Clear `self.error = None`, `self.not_ok_label = None` after prompt.
       - `Ok(ref reply)` → `Confirmed` → `OK\n`, `NotConfirmed` → `ERR {ASSUAN_ERR_NOT_CONFIRMED} Not confirmed\n`, `Cancelled` → `ERR {ASSUAN_ERR_CANCELLED} Operation cancelled\n`, `Busy` / `Error` → `ERR {ASSUAN_ERR_GENERAL} ...\n`; `Err(msg)` → `ERR {ASSUAN_ERR_GENERAL} ...\n`.
     - `MESSAGE`: build `self.build_request(PinentryKind::Message, true)`. Clear `self.error = None` after prompt.
       - `Ok(ref reply)` → `Confirmed | Cancelled` → `OK\n` (pinentry `MESSAGE` returns `OK` on dismiss), `Busy` / `Error` → `ERR {ASSUAN_ERR_GENERAL} ...\n`; `Err(msg)` → `ERR {ASSUAN_ERR_GENERAL} ...\n`.
     - Unknown command → `ERR {ASSUAN_ERR_UNKNOWN_CMD} Unknown command\n`

### Tests

In `crates/tema-shell/src/pinentry.rs`:
- `pinentry_assuan_escape_and_unescape_handle_percent_newlines_and_utf8`
- `pinentry_reply_debug_redacts_passphrase_and_drop_zeroizes`
- `pinentry_assuan_session_getpin_repeat_confirm_message_and_reset`
- `pinentry_assuan_session_strips_mnemonic_underscores_and_handles_errors`
- `pinentry_socket_round_trip_probe_and_disconnect_detection` (binds a temp `PinentryServer`, tests `probe_pinentry_daemon` returning `true` without producing a request, tests `send_pinentry_request` round-trip on a worker thread, and tests `is_disconnected()` becoming `true` when the client drops early)

**Done when:** `cargo fmt -- --check && cargo test -p tema-shell pinentry -- --test-threads=8` passes with 0 warnings.

**Commit:** `tema-shell: add pinentry IPC server/client and Assuan protocol state machine`

---

## Phase 2 — `pinentry-tema` Standalone Binary with Curses/TTY Fallback

**Goal:** Add `crates/tema-shell/src/bin/pinentry-tema.rs` that connects to `tema-shell`'s pinentry socket when Wayland & daemon are available, and otherwise `exec`s `pinentry-curses` (falling back to `pinentry-tty`).

**Edit:**
- `crates/tema-shell/src/bin/pinentry-tema.rs` (new)

### Contracts & Behavior

1. **Daemon reachability decision** (pure testable helper):
   ```rust
   fn should_use_tema_shell(wayland_display: Option<&OsStr>, socket_path: &Path) -> bool
   ```
   Returns `true` iff `wayland_display.is_some_and(|v| !v.is_empty())` and `probe_pinentry_daemon(socket_path)` is `true`.
2. **Fallback `exec`:**
   - Before writing `OK Pleased to meet you\n` to `stdout`, if `!should_use_tema_shell(std::env::var_os("WAYLAND_DISPLAY").as_deref(), &socket_path)`:
     - Try `exec_fallback("pinentry-curses", &raw_args)` using `std::os::unix::process::CommandExt::exec` (forwarding `std::env::args_os().skip(1)`).
     - If that returns (e.g. `pinentry-curses` not found), try `exec_fallback("pinentry-tty", &raw_args)`.
     - If both fail, write `ERR 83886081 No pinentry fallback available (tema-shell not running and pinentry-curses/pinentry-tty not found)\n` to `stdout` and exit with code `1`.
   - Note: `gpg-agent` passes `--display`, `--ttyname`, etc. in `argv` or via `OPTION`; forwarding `args_os().skip(1)` directly to `pinentry-curses` / `pinentry-tty` preserves all CLI flags untouched.
3. **Socket backend:**
   - Implement `struct SocketPinentryBackend { socket_path: PathBuf }` implementing `PinentryBackend` by calling `send_pinentry_request(&self.socket_path, request)`.
4. **Main loop:**
   - Write `OK Pleased to meet you\n` and flush `stdout`.
   - Read lines from `BufReader::new(io::stdin().lock())` until EOF or `AssuanStep::Bye`, calling `session.handle_line(&line, &mut backend, &mut out)` and flushing `stdout` after every line.
   - Ignore `SIGPIPE` (or exit cleanly on `ErrorKind::BrokenPipe`) so `gpg-agent` closing the pipe doesn't panic.

### Tests

In `crates/tema-shell/src/bin/pinentry-tema.rs`:
- `pinentry_tema_fallback_decision_requires_wayland_and_reachable_socket` (tests missing/empty `WAYLAND_DISPLAY`, nonexistent socket path, and a live temp `PinentryServer` socket)
- `pinentry_tema_socket_backend_drives_full_assuan_getpin_transcript` (binds a temp `PinentryServer`, runs a mock daemon thread replying with `PinentryReply::Pin`, and feeds `SETDESC`/`SETPROMPT`/`GETPIN`/`BYE` through `AssuanSession` + `SocketPinentryBackend`)

**Done when:** `cargo fmt -- --check && cargo test -p tema-shell --bin pinentry-tema -- --test-threads=8` passes with 0 warnings.

**Commit:** `tema-shell: add pinentry-tema binary with pinentry-curses/tty fallback`

---

## Phase 3 — `PinentryModalView` GPU Modal UI

**Goal:** Implement the Clear Navy `PinentryModalView` and `PinentryModalState` supporting `GetPin` (with eye toggle and optional `SETREPEAT` second field), `Confirm`, and `Message`.

**Edit:**
- `crates/tema-shell/src/ui/password.rs`
- `crates/tema-shell/src/ui/pinentry_modal.rs` (new)
- `crates/tema-shell/src/ui/mod.rs`

### Contracts

1. In `crates/tema-shell/src/ui/password.rs`:
   - Add two small methods on `PasswordInput`:
     ```rust
     /// Current plaintext buffer contents (for eye-toggle reveal or repeat-field comparison).
     pub fn as_str(&self) -> &str {
         &self.buffer
     }

     /// Set or clear the error message without clearing the buffer or triggering shake.
     pub fn set_error_message(&mut self, message: Option<String>) {
         self.error_message = message;
     }
     ```
2. In `crates/tema-shell/src/ui/pinentry_modal.rs`:
   ```rust
   pub const PINENTRY_LOGICAL_W: u32 = 420;
   pub const PINENTRY_MIN_LOGICAL_H: u32 = 200;
   pub const PINENTRY_MAX_LOGICAL_H: u32 = 460;

   #[derive(Clone, Copy, Debug, Eq, PartialEq)]
   pub enum PinentryModalAction {
       Cancel,
       NotOk,
       Submit,
       ToggleReveal,
       FocusPrimary,
       FocusRepeat,
   }

   #[derive(Clone, Copy, Debug, Eq, PartialEq)]
   pub enum PinentryKeyOutcome {
       None,
       Redraw,
       Submit,
       Cancel,
   }

   #[derive(Clone, Debug, Eq, PartialEq)]
   pub enum PinentrySubmitOutcome {
       Reply(PinentryReply),
       MismatchRedraw,
   }

   pub struct PinentryModalState {
       pub primary: PasswordInput,
       pub repeat: PasswordInput,
       pub focus_repeat: bool,
       pub reveal_pin: bool,
   }

   pub struct PinentryModalView {
       last_layout: LayoutOutput,
   }
   ```
   Methods on `PinentryModalState`:
   - `pub fn from_request(request: &PinentryRequest) -> Self`: initializes `primary` (seeding `primary.set_error_message(request.error.clone())`), `repeat`, `focus_repeat: false`, `reveal_pin: false`.
   - `pub fn handle_key(&mut self, request: &PinentryRequest, keysym: u32, utf8: &str, pressed: bool) -> PinentryKeyOutcome`:
     - If `!pressed`, return `None`.
     - `XKB_KEY_ESCAPE` (`0xff1b`) → `PinentryKeyOutcome::Cancel`.
     - For `PinentryKind::Confirm` | `PinentryKind::Message`:
       - `XKB_KEY_RETURN` (`0xff0d`) | `XKB_KEY_KP_ENTER` (`0xff8d`) → `PinentryKeyOutcome::Submit`.
       - Anything else → `None`.
     - For `PinentryKind::GetPin`:
       - `XKB_KEY_TAB` (`0xff09`) | `XKB_KEY_ISO_LEFT_TAB` (`0xfe20`): if `request.repeat_prompt.is_some()`, toggle `self.focus_repeat` and return `Redraw`; else `None`.
       - `XKB_KEY_RETURN` | `XKB_KEY_KP_ENTER`:
         - If `request.repeat_prompt.is_some() && !self.focus_repeat`: set `self.focus_repeat = true`, return `Redraw`.
         - Otherwise return `PinentryKeyOutcome::Submit`.
       - Otherwise forward `(keysym, utf8, pressed)` to the active `PasswordInput` (`&mut self.repeat` if `self.focus_repeat && request.repeat_prompt.is_some()`, else `&mut self.primary`): if `primary` returns `Changed | Cleared`, also clear `self.repeat.set_error_message(None)` so a stale mismatch banner disappears; map `Changed | Cleared` → `Redraw`, `None | Submit` → `None`.
   - `pub fn try_submit(&mut self, request: &PinentryRequest) -> PinentrySubmitOutcome`:
     - `PinentryKind::Confirm` | `PinentryKind::Message` → `Reply(PinentryReply::Confirmed)`.
     - `PinentryKind::GetPin`:
       - If `request.repeat_prompt.is_some()`:
         - If `self.primary.as_str() != self.repeat.as_str()`: call `self.repeat.trigger_error(request.repeat_error.clone())`, set `self.focus_repeat = true`, return `MismatchRedraw`.
         - Take `passphrase = self.primary.take_password()`, call `self.repeat.clear()`, return `Reply(PinentryReply::Pin { passphrase, repeated: true })`.
       - Else:
         - Take `passphrase = self.primary.take_password()`, return `Reply(PinentryReply::Pin { passphrase, repeated: false })`.
   - `pub fn step_animations(&mut self, dt_secs: f32) -> bool`: steps both `primary` and `repeat`, returning `true` if either moved.
   - `pub fn is_animating(&self) -> bool`: `self.primary.is_animating() || self.repeat.is_animating()`.
   - `pub fn active_error_message(&self) -> Option<&str>`: returns `self.repeat.error_message().or_else(|| self.primary.error_message())`.

   Methods on `PinentryModalView` (also `impl Default for PinentryModalView`):
   - `pub fn new() -> Self`
   - `pub fn preferred_height(&self, request: &PinentryRequest, state: &PinentryModalState) -> u32`: computes logical height clamped to `PINENTRY_MIN_LOGICAL_H..=PINENTRY_MAX_LOGICAL_H` based on description line count (`description.lines().count()`, wrapping estimate at ~46 chars/line), `kind` (`GetPin` adds password pill + optional repeat pill), and whether `state.active_error_message().is_some()`.
   - `pub fn layout(&mut self, config: &ShellConfig, request: &PinentryRequest, state: &PinentryModalState, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`
   - `pub fn build_and_render(&mut self, config: &ShellConfig, request: &PinentryRequest, state: &PinentryModalState, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`
   - `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<PinentryModalAction>`
   - `pub fn last_layout(&self) -> &LayoutOutput`

3. Re-export in `crates/tema-shell/src/ui/mod.rs`:
   - `pub mod pinentry_modal;`
   - `pub use pinentry_modal::{PinentryKeyOutcome, PinentryModalAction, PinentryModalState, PinentryModalView, PinentrySubmitOutcome, PINENTRY_LOGICAL_W};`

### Layout Details

- Match `PolkitModalView` styling (`theme.background`, `14.0 * s` radius, `theme.accent` border, `20.0 * s` horizontal padding, `16.0 * s` vertical padding, `8.0 * s` gap).
- **Header row:** `request.title` (14 px bold `theme.text`) on the left + `"GPG"` pill badge (`theme.surface` fill, `theme.accent` border, `theme.highlight` bold 11 px text) on the right.
- **Description:** `request.description` (if non-empty, 12 px `theme.secondary_text`, `max_size.width = inner_w`).
- **Input section (only for `PinentryKind::GetPin`):**
  - Primary prompt label (`request.prompt`, 11 px `theme.muted`) + rounded input pill (`height = 38 * s`, `theme.surface` fill, border `theme.highlight` when focused else `theme.accent`, horizontal shake offset `primary.shake_offset_px(scale)`):
    - Left text: if `state.reveal_pin`, show a single-line bounded tail (`visible_tail(state.primary.as_str(), 32)` — last 32 chars prefixed with `'…'` if longer, so it never wraps vertically out of the `38 * s` pill; or `"Enter passphrase"` in `theme.muted` when empty); else show `state.primary.masked_dots()` (or `"Enter passphrase"` when empty).
    - Right eye toggle button (`HitId` → `PinentryModalAction::ToggleReveal`, `"\u{f06e}"` / `"\u{f070}"` Nerd Font eye/eye-slash glyph in `theme.secondary_text`, `flex_shrink: 0.0`).
    - Clicking anywhere else in the primary pill hits `FocusPrimary`.
  - If `let Some(repeat_prompt) = &request.repeat_prompt`:
    - Repeat prompt label + second rounded input pill (border `theme.highlight` when `state.focus_repeat`, shake offset `repeat.shake_offset_px(scale)`, clicking hits `FocusRepeat`, respects `state.reveal_pin` with the same `visible_tail(..., 32)` cap).
- **Error banner:** if `let Some(err) = state.active_error_message()`, 11.5 px `theme.danger` text.
- **Buttons row** (`justify_content: FLEX_END`, `gap: 8 * s`):
  - Primary button (`OK` / `HIT_SUBMIT`): `theme.highlight` fill, `theme.background` bold text (matching `PolkitModalView`). Secondary buttons (`Cancel` / `NotOk`): `theme.surface` fill, `theme.accent` border, `theme.text` text.
  - `PinentryKind::Message` or `(PinentryKind::Confirm && request.one_button)`: single primary button (`request.ok_label`, `HIT_SUBMIT`).
  - `PinentryKind::Confirm` (not `one_button`): `Cancel` (`request.cancel_label`, `HIT_CANCEL`), optional `NotOk` (`request.not_ok_label`, `HIT_NOT_OK`), `OK` (`request.ok_label`, `HIT_SUBMIT`).
  - `PinentryKind::GetPin`: `Cancel` (`request.cancel_label`, `HIT_CANCEL`), `OK` (`request.ok_label`, `HIT_SUBMIT`).

### Tests

In `crates/tema-shell/src/ui/pinentry_modal.rs`:
- `pinentry_modal_getpin_layouts_eye_toggle_repeat_field_and_hit_tests`
- `pinentry_modal_state_repeat_mismatch_triggers_shake_and_match_submits_repeated`
- `pinentry_modal_confirm_and_message_button_variants_and_keys`

**Done when:** `cargo fmt -- --check && cargo test -p tema-shell pinentry -- --test-threads=8` passes with 0 warnings.

**Commit:** `tema-shell: add PinentryModalView and PinentryModalState UI`

---

## Phase 4 — Wire `PinentryServer` and `PinentryModalSurface` into `tema-shell` Daemon

**Goal:** Accept pinentry IPC requests in `tema-shell`, display `PinentryModalView` as a centered `LAYER_OVERLAY` + `KB_EXCLUSIVE` surface with backdrop, handle keyboard/pointer/disconnect events, and return the reply to `pinentry-tema`.

**Edit:**
- `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts & Struct

```rust
struct PinentryModalSurface {
    request: PinentryRequest,
    client: PendingPinentryClient,
    ids: LayerSurfaceIds,
    configured: Option<(u32, u32)>,
    logical_h: u32,
    scale_120: u32,
    shm_buffers: Vec<ShmBuffer>,
    targets: Vec<Option<EglRenderTarget>>,
    swapchain: DmabufSwapchain,
    swapchain_generation: u64,
    view: PinentryModalView,
    state: PinentryModalState,
    frame_pending: bool,
    last_frame_at: Instant,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<u32>,
    pointer_pos: Option<(f64, f64)>,
}
```

### Steps

1. **Startup:** Right after `CtlServer::bind(...)`, bind `pinentry_server`:
   ```rust
   let pinentry_socket_path = pinentry::default_pinentry_socket_path();
   let pinentry_server = match PinentryServer::bind(pinentry_socket_path.clone()) {
       Ok(server) => Some(server),
       Err(err) => {
           log::warn!(
               "failed to bind pinentry socket {}: {err}; GPG pinentry disabled",
               pinentry_socket_path.display()
           );
           None
       }
   };
   let mut pinentry_modal: Option<PinentryModalSurface> = None;
   ```
2. **Backdrop & helpers** (modeled directly on `cleanup_polkit_modal`, `close_polkit_modal`, `present_polkit_modal`):
   - Update `close_backdrop_if_unused` (and all 8 existing call sites in `tema-shell.rs`) to accept `pinentry_modal: &Option<PinentryModalSurface>` and also require `pinentry_modal.is_none()` before closing the backdrop.
   - `cleanup_pinentry_modal(modal, client)`: clears targets, swapchain, shm buffers, destroys layer surface.
   - `finish_pinentry_modal(pinentry_modal, reply: Option<PinentryReply>, backdrop, polkit_modal, control_center, tray_menu_popup, launcher_popup, client)`: takes `modal`, destroys its Wayland surface, calls `close_backdrop_if_unused(...)`, and if `let Some(reply) = reply` calls `modal.client.send_reply(reply)` (otherwise dropping `modal.client` sends `Cancelled` if not yet replied, or does nothing if already disconnected).
   - `open_pinentry_modal(...)`:
     - If `polkit_modal.is_some()` or `pinentry_modal.is_some()`, immediately call `pending_client.send_reply(PinentryReply::Busy)` and return `Ok(())`.
     - Dismiss all non-modal popups (`close_preview_popup`, `close_window_switcher`, `close_control_center`, `close_monitor_popup`, `close_media_popup`, `close_tray_menu_popup`, `close_launcher`, `cleanup_screenshot_overlay`) before opening `backdrop.open(client, None)`. If `backdrop.open` fails, send `pending_client.send_reply(PinentryReply::Error { message })` and return `Ok(())` (do not abort the `tema-shell` daemon loop).
     - Compute `logical_h = view.preferred_height(&request, &state)`.
     - Create `LAYER_OVERLAY`, `"tema-shell-pinentry"`, `PINENTRY_LOGICAL_W`, `logical_h`, `Anchor::empty()`, `0`, `KB_EXCLUSIVE`. On error, close backdrop, send `PinentryReply::Error { message }`, return `Ok(())`.
     - Store `PinentryModalSurface` in `*pinentry_modal`.
   - `present_pinentry_modal(client, gpu, modal, config, serial, logical_w, logical_h, request_frame)`: mirrors `present_polkit_modal` (both GPU and SHM fallback paths, calling `modal.view.build_and_render(config, &modal.request, &modal.state, ...)`).
3. **`poll()` loop integration:**
   - Bump `pollfds` initial capacity from `8` to `10`.
   - Add `pinentry_server` fd (`POLLIN`) and, when `pinentry_modal.is_some()`, `modal.client.as_raw_fd()` (`POLLIN | POLLHUP`) to `pollfds`.
   - Extract `pinentry_server_ready` and `pinentry_client_hup` booleans from `pollfds` before dropping `pollfds` / mutably borrowing `pinentry_modal`.
   - When `pinentry_client_hup` or `modal.client.is_disconnected()` is `true`: call `finish_pinentry_modal(..., None, ...)` so `gpg-agent` timeout/Ctrl-C closes the modal immediately.
   - When `pinentry_server_ready`: drain `while let Ok(Some((req, pending_client))) = server.accept_request()` calling `open_pinentry_modal(...)`.
4. **Wayland event handlers** (mirror `polkit_modal` in every match arm):
   - `LayerConfigured`: use `let w = if width == 0 { PINENTRY_LOGICAL_W } else { width }; let h = if height == 0 { modal.logical_h } else { height };`, store `configured = Some((w, h))`, call `present_pinentry_modal`.
   - `FractionalScale`: update `scale_120`, redraw if configured.
   - `BufferReleased`: mirror `polkit_modal` completely — (a) GPU `modal.swapchain.mark_released(buffer_id)` setting `released_pinentry = true`, (b) SHM `modal.shm_buffers` removal + `client.destroy_buffer(buffer_id)`, and (c) post-release animation pump when `released_pinentry && modal.state.is_animating() && !modal.frame_pending` (step `dt`, redraw).
   - `FrameDone`: step `modal.state.step_animations(dt)`, redraw while `is_animating()`.
   - `PointerEnter` / `PointerMotion`: update `pointer_pos` and cursor shape (`POINTER` over interactive `PinentryModalAction`, `DEFAULT` otherwise).
   - `PointerLeave`: clear `pointer_enter_serial = None`, `last_cursor_shape = None`, `pointer_pos = None` (matching `polkit_modal`).
   - `PointerButton` (left click):
     - On `backdrop.surface_id()`: if `pinentry_modal.is_some()`, call `finish_pinentry_modal(..., Some(PinentryReply::Cancelled), ...)` (matching `polkit_modal`).
     - On `modal.ids.surface_id`: hit-test `modal.view.hit_test(phys_x, phys_y)`:
       - `Cancel` → `finish_pinentry_modal(..., Some(PinentryReply::Cancelled), ...)`
       - `NotOk` → `finish_pinentry_modal(..., Some(PinentryReply::NotConfirmed), ...)`
       - `ToggleReveal` → toggle `modal.state.reveal_pin`, redraw
       - `FocusPrimary` → set `modal.state.focus_repeat = false`, redraw
       - `FocusRepeat` → set `modal.state.focus_repeat = true`, redraw
       - `Submit` → call helper `handle_pinentry_submit(...)`: matches `modal.state.try_submit(&modal.request)`:
         - `Reply(reply)` → `finish_pinentry_modal(..., Some(reply), ...)`
         - `MismatchRedraw` → compute `new_h = modal.view.preferred_height(&modal.request, &modal.state)`; if `new_h != modal.logical_h`, set `modal.logical_h = new_h`, call `client.set_layer_size(modal.ids.layer_surface_id, PINENTRY_LOGICAL_W, new_h)`, update `modal.configured = modal.configured.map(|(w, _)| (w, new_h))`; reset `modal.last_frame_at = Instant::now()`, and call `present_pinentry_modal(..., modal.state.is_animating())`.
   - `Key`: when `pinentry_modal.is_some()` (before launcher/other key handlers, right next to `polkit_modal`):
     - Call `modal.state.handle_key(&modal.request, keysym, &utf8, pressed)`:
       - `Cancel` → `finish_pinentry_modal(..., Some(PinentryReply::Cancelled), ...)`
       - `Submit` → call `handle_pinentry_submit(...)`
       - `Redraw` → redraw modal
       - `None` → ignore.
   - `LayerClosed`: if `pinentry_modal.as_ref().is_some_and(|m| backdrop.surface_id() == Some(surface_id) || m.ids.surface_id == surface_id)`, call `finish_pinentry_modal(..., Some(PinentryReply::Cancelled), ...)`.
   - `apply_reload_config` / theme reload: pass `gpu.as_deref_mut()` to `present_polkit_modal` so `gpu` remains available, then redraw `pinentry_modal` if configured.
5. **Mutual exclusion & shutdown:**
   - Gate `open_monitor_popup`, `open_media_popup`, `handle_bar_monitor_hover`, `handle_bar_media_hover`, `open_launcher`, `sync_open_tray_menu`, `sync_window_switcher`, `toggle_control_center`, bar clicks, and `CtlRequest::{ToggleStats, ToggleLauncher, ToggleControlCenter, Screenshot}` on `pinentry_modal.is_some()` (same guard as `polkit_modal.is_some()`).
   - In `sync_polkit_modal`, if a new Polkit request arrives while `pinentry_modal.is_some()`, call `finish_pinentry_modal(..., Some(PinentryReply::Cancelled), ...)` before opening the Polkit modal.
   - On clean exit of `tema-shell`, call `finish_pinentry_modal(..., Some(PinentryReply::Cancelled), ...)` before `drop(gpu)` and `drop(pinentry_server)`.

### Tests

- Run full `tema-shell` test suite (`cargo test -p tema-shell -- --test-threads=8`) and verify `cargo build -p tema-shell --bins` builds `tema-shell`, `tema-lock`, `tema-greeter`, and `pinentry-tema` cleanly with 0 warnings.
- Manual verification after merge:
  - `printf 'SETDESC Test prompt\nGETPIN\nBYE\n' | target/debug/pinentry-tema` while `tema-shell` is running (verifies modal, eye toggle, submit, and Escape cancel).
  - `WAYLAND_DISPLAY= printf 'GETINFO flavor\nBYE\n' | target/debug/pinentry-tema` (verifies fallback to `pinentry-curses`/`pinentry-tty`).

**Done when:** `cargo fmt -- --check && cargo test -p tema-shell -- --test-threads=8 && cargo build -p tema-shell --bins` passes with 0 warnings.

**Commit:** `tema-shell: wire PinentryServer and PinentryModalSurface into daemon`
