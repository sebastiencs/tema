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

pub const ASSUAN_ERR_CANCELLED: u32 = 83886179; // GPG_ERR_CANCELED (source=Pinentry, (5<<24)|99)
pub const ASSUAN_ERR_NOT_CONFIRMED: u32 = 83886194; // GPG_ERR_NOT_CONFIRMED (source=Pinentry, (5<<24)|114)
pub const ASSUAN_ERR_GENERAL: u32 = 83886081; // GPG_ERR_GENERAL (source=Pinentry, (5<<24)|1)
pub const ASSUAN_ERR_UNKNOWN_CMD: u32 = 275; // ASSUAN_Unknown_Command

const MAX_IPC_LINE_BYTES: u64 = 16 * 1024;
const SERVER_READ_TIMEOUT: Duration = Duration::from_millis(500);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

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

fn zeroize_bytes(bytes: &mut Vec<u8>) {
    // SAFETY: `as_mut_slice` exposes valid initialized bytes of `bytes`.
    unsafe {
        for b in bytes.as_mut_slice() {
            ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    bytes.clear();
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

fn default_pinentry_socket_path_from(xdg_runtime_dir: Option<&OsStr>) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir.filter(|v| !v.is_empty()) {
        let path = Path::new(dir);
        if path.is_absolute() {
            return path.join("tema-shell-pinentry.sock");
        }
    }
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    let euid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/tema-shell-pinentry-{euid}.sock"))
}

pub fn default_pinentry_socket_path() -> PathBuf {
    default_pinentry_socket_path_from(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
}

fn verify_owned_socket(socket_path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(socket_path).map_err(|err| {
        format!("failed to inspect pinentry socket {}: {err}", socket_path.display())
    })?;
    if !meta.file_type().is_socket() {
        return Err(format!("pinentry path {} is not a Unix socket", socket_path.display()));
    }
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "pinentry socket {} is owned by uid {}, expected {euid}",
            socket_path.display(),
            meta.uid()
        ));
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProbeReply {
    active: bool,
}

fn vt_active_from(xdg_vtnr: Option<&OsStr>, active_tty: Option<&str>) -> bool {
    let Some(vtnr_str) = xdg_vtnr.and_then(|v| v.to_str()).map(str::trim) else {
        return true;
    };
    let Ok(vtnr) = vtnr_str.parse::<u32>() else {
        return true;
    };
    if vtnr == 0 {
        return true;
    }
    let Some(active) = active_tty.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    active == format!("tty{vtnr}")
}

/// Returns `true` when this process's VT (`XDG_VTNR`) is currently active on `/sys/class/tty/tty0/active`
/// (or when VT information is unavailable, e.g. in nested Wayland sessions).
pub fn is_own_vt_active() -> bool {
    let active_tty = std::fs::read_to_string("/sys/class/tty/tty0/active").ok();
    vt_active_from(std::env::var_os("XDG_VTNR").as_deref(), active_tty.as_deref())
}

pub fn probe_pinentry_daemon(socket_path: &Path) -> bool {
    if verify_owned_socket(socket_path).is_err() {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    if stream
        .set_write_timeout(Some(PROBE_TIMEOUT))
        .and_then(|()| stream.set_read_timeout(Some(PROBE_TIMEOUT)))
        .is_err()
    {
        return false;
    }
    if stream
        .write_all(b"{\"probe\":true}\n")
        .and_then(|()| stream.flush())
        .is_err()
    {
        return false;
    }
    let mut line = String::new();
    let mut reader = BufReader::new((&stream).take(256));
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    matches!(serde_json::from_str::<ProbeReply>(line.trim()), Ok(ProbeReply { active: true }))
}

pub fn send_pinentry_request(
    socket_path: &Path,
    request: &PinentryRequest,
) -> Result<PinentryReply, String> {
    verify_owned_socket(socket_path)?;
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|err| format!("failed to connect to {}: {err}", socket_path.display()))?;
    stream
        .set_write_timeout(Some(PROBE_TIMEOUT))
        .map_err(|err| format!("failed to set write timeout: {err}"))?;

    let mut payload = serde_json::to_string(request)
        .map_err(|err| format!("failed to serialize pinentry request: {err}"))?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .map_err(|err| format!("failed to write pinentry request: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("failed to flush pinentry request: {err}"))?;

    // Read directly into a pre-allocated buffer so passphrase bytes are never
    // buffered in an unzeroized BufReader internal array or stack buffer.
    let max_len = MAX_IPC_LINE_BYTES as usize + 1;
    let mut buf = vec![0u8; max_len];
    let mut len = 0usize;
    let read_res = loop {
        if len >= max_len {
            break Err(format!("pinentry reply exceeds {MAX_IPC_LINE_BYTES} bytes"));
        }
        match stream.read(&mut buf[len..]) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if let Some(nl) = buf[len..len + n].iter().position(|&b| b == b'\n') {
                    len += nl + 1;
                    break Ok(());
                }
                len += n;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => break Err(format!("failed to read pinentry reply: {err}")),
        }
    };

    let parsed = read_res.and_then(|()| {
        if len > MAX_IPC_LINE_BYTES as usize && !buf[..len].ends_with(b"\n") {
            return Err(format!("pinentry reply exceeds {MAX_IPC_LINE_BYTES} bytes"));
        }
        let text = std::str::from_utf8(&buf[..len])
            .map_err(|err| format!("invalid UTF-8 in pinentry reply: {err}"))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("empty reply from pinentry daemon".to_string());
        }
        serde_json::from_str::<PinentryReply>(trimmed)
            .map_err(|err| format!("invalid pinentry reply: {err}"))
    });

    zeroize_bytes(&mut buf);
    parsed
}

#[derive(Debug)]
pub struct PinentryServer {
    listener: UnixListener,
    path: PathBuf,
}

impl PinentryServer {
    pub fn bind(path: PathBuf) -> std::io::Result<Self> {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, path })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    pub fn accept_request(
        &self,
    ) -> std::io::Result<Option<(PinentryRequest, PendingPinentryClient)>> {
        self.accept_request_with_active(is_own_vt_active)
    }

    pub fn accept_request_with_active<F: Fn() -> bool>(
        &self,
        vt_active: F,
    ) -> std::io::Result<Option<(PinentryRequest, PendingPinentryClient)>> {
        loop {
            let (mut stream, _addr) = match self.listener.accept() {
                Ok(conn) => conn,
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };

            if let Err(err) = stream
                .set_nonblocking(false)
                .and_then(|()| stream.set_read_timeout(Some(SERVER_READ_TIMEOUT)))
                .and_then(|()| stream.set_write_timeout(Some(SERVER_READ_TIMEOUT)))
            {
                log::debug!("pinentry client socket setup failed: {err}");
                continue;
            }

            let mut line = String::new();
            let read_result = {
                let mut reader = BufReader::new((&stream).take(MAX_IPC_LINE_BYTES + 1));
                reader.read_line(&mut line)
            };

            if let Err(err) = read_result {
                log::debug!("pinentry client read error: {err}");
                continue;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if is_probe_payload(trimmed) {
                if let Ok(mut reply) = serde_json::to_vec(&ProbeReply { active: vt_active() }) {
                    reply.push(b'\n');
                    let _ = stream.write_all(&reply);
                    let _ = stream.flush();
                }
                let _ = stream.shutdown(Shutdown::Both);
                continue;
            }

            let oversized = line.len() as u64 > MAX_IPC_LINE_BYTES
                || (line.len() as u64 == MAX_IPC_LINE_BYTES && !line.ends_with('\n'));
            if oversized {
                write_reply_to_stream(
                    &mut stream,
                    &PinentryReply::Error {
                        message: format!("request line exceeds {MAX_IPC_LINE_BYTES} bytes"),
                    },
                );
                continue;
            }

            if !line.ends_with('\n') {
                write_reply_to_stream(
                    &mut stream,
                    &PinentryReply::Error {
                        message: "request must be newline-terminated".to_string(),
                    },
                );
                continue;
            }

            let request = match serde_json::from_str::<PinentryRequest>(trimmed) {
                Ok(req) => req,
                Err(err) => {
                    write_reply_to_stream(
                        &mut stream,
                        &PinentryReply::Error {
                            message: format!("invalid pinentry request: {err}"),
                        },
                    );
                    continue;
                }
            };

            if let Err(err) = stream
                .set_read_timeout(None)
                .and_then(|()| stream.set_nonblocking(true))
            {
                log::debug!("pinentry client post-accept setup failed: {err}");
                continue;
            }

            return Ok(Some((request, PendingPinentryClient { stream, replied: false })));
        }
    }
}

impl Drop for PinentryServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn is_probe_payload(trimmed: &str) -> bool {
    if trimmed == "\"probe\"" || trimmed == r#"{"probe":true}"# {
        return true;
    }
    matches!(
        serde_json::from_str::<serde_json::Value>(trimmed),
        Ok(serde_json::Value::Object(ref map))
            if map.len() == 1 && map.get("probe") == Some(&serde_json::Value::Bool(true))
    )
}

fn write_reply_to_stream(stream: &mut UnixStream, reply: &PinentryReply) {
    let mut buf = Vec::with_capacity(512);
    if serde_json::to_writer(&mut buf, reply).is_ok() {
        buf.push(b'\n');
        let _ = stream.write_all(&buf);
        let _ = stream.flush();
    }
    zeroize_bytes(&mut buf);
    let _ = stream.shutdown(Shutdown::Both);
}

#[derive(Debug)]
pub struct PendingPinentryClient {
    stream: UnixStream,
    replied: bool,
}

impl PendingPinentryClient {
    pub fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// Non-blocking `MSG_PEEK` check: returns `true` when the peer has closed/disconnected.
    pub fn is_disconnected(&self) -> bool {
        let mut buf: u8 = 0;
        // SAFETY: `self.stream.as_raw_fd()` is an open socket fd and `buf` is 1 writable byte.
        let n = unsafe {
            libc::recv(
                self.stream.as_raw_fd(),
                (&mut buf as *mut u8).cast::<libc::c_void>(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            return true;
        }
        if n < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return errno != libc::EAGAIN && errno != libc::EWOULDBLOCK && errno != libc::EINTR;
        }
        false
    }

    /// Write the JSON reply line (zeroizing any serialized passphrase bytes), flush, and shut down.
    pub fn send_reply(mut self, reply: PinentryReply) {
        self.replied = true;
        let _ = self.stream.set_nonblocking(false);
        let _ = self.stream.set_write_timeout(Some(SERVER_READ_TIMEOUT));
        write_reply_to_stream(&mut self.stream, &reply);
    }
}

impl Drop for PendingPinentryClient {
    fn drop(&mut self) {
        if !self.replied {
            self.replied = true;
            let _ = self.stream.set_nonblocking(false);
            let _ = self.stream.set_write_timeout(Some(SERVER_READ_TIMEOUT));
            write_reply_to_stream(&mut self.stream, &PinentryReply::Cancelled);
        }
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode Assuan percent-escapes (`%XX` -> byte; invalid sequences kept literally).
pub fn assuan_unescape(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Encode a value for an Assuan `D ` data line (`%`, `\r`, `\n` -> `%25`, `%0D`, `%0A`).
pub fn assuan_escape(input: &str) -> String {
    let extra = input
        .bytes()
        .filter(|&b| matches!(b, b'%' | b'\r' | b'\n'))
        .count()
        * 2;
    let mut out = String::with_capacity(input.len() + extra);
    for ch in input.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            c => out.push(c),
        }
    }
    out
}

fn strip_mnemonic_underscore(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_assuan_err(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    for ch in msg.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "Pinentry error".to_string()
    } else {
        trimmed.to_string()
    }
}

pub trait PinentryBackend {
    fn prompt(&mut self, request: &PinentryRequest) -> Result<PinentryReply, String>;
}

#[derive(Debug, Default)]
pub struct AssuanSession {
    title: String,
    description: String,
    prompt: String,
    error: Option<String>,
    ok_label: String,
    cancel_label: String,
    not_ok_label: Option<String>,
    repeat_prompt: Option<String>,
    repeat_error: String,
    keyinfo: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssuanStep {
    Continue,
    Bye,
}

impl AssuanSession {
    pub fn new() -> Self {
        Self::default()
    }

    fn build_request(&self, kind: PinentryKind, one_button: bool) -> PinentryRequest {
        let title =
            if self.title.is_empty() { "GPG Pinentry".to_string() } else { self.title.clone() };
        let prompt =
            if self.prompt.is_empty() { "Passphrase:".to_string() } else { self.prompt.clone() };
        let ok_label = if self.ok_label.is_empty() {
            "OK".to_string()
        } else {
            strip_mnemonic_underscore(&self.ok_label)
        };
        let cancel_label = if self.cancel_label.is_empty() {
            "Cancel".to_string()
        } else {
            strip_mnemonic_underscore(&self.cancel_label)
        };
        let not_ok_label = self.not_ok_label.as_deref().map(strip_mnemonic_underscore);
        let repeat_error = if self.repeat_error.is_empty() {
            "Passphrases do not match".to_string()
        } else {
            self.repeat_error.clone()
        };

        PinentryRequest {
            kind,
            title,
            description: self.description.clone(),
            prompt,
            error: self.error.clone(),
            ok_label,
            cancel_label,
            not_ok_label,
            repeat_prompt: self.repeat_prompt.clone(),
            repeat_error,
            one_button,
        }
    }

    /// Process one Assuan input line (trailing `\r`/`\n` stripped), writing response lines to `out`.
    pub fn handle_line<B: PinentryBackend, W: Write>(
        &mut self,
        line: &str,
        backend: &mut B,
        out: &mut W,
    ) -> std::io::Result<AssuanStep> {
        let line = line.trim_end_matches(&['\r', '\n'][..]);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            return Ok(AssuanStep::Continue);
        }

        let line = line.trim_start();
        let (raw_cmd, arg) = match line.find(|c: char| c.is_ascii_whitespace()) {
            Some(idx) => {
                let (c, rest) = line.split_at(idx);
                let arg = rest.strip_prefix(' ').unwrap_or_else(|| rest.trim_start());
                (c, arg)
            }
            None => (line, ""),
        };
        let cmd = raw_cmd.to_ascii_uppercase();

        match cmd.as_str() {
            "SETDESC" => {
                self.description = assuan_unescape(arg);
                writeln!(out, "OK")?;
            }
            "SETPROMPT" => {
                self.prompt = assuan_unescape(arg);
                writeln!(out, "OK")?;
            }
            "SETTITLE" => {
                self.title = assuan_unescape(arg);
                writeln!(out, "OK")?;
            }
            "SETERROR" => {
                let s = assuan_unescape(arg);
                self.error = if s.is_empty() { None } else { Some(s) };
                writeln!(out, "OK")?;
            }
            "SETOK" => {
                self.ok_label = assuan_unescape(arg);
                writeln!(out, "OK")?;
            }
            "SETCANCEL" => {
                self.cancel_label = assuan_unescape(arg);
                writeln!(out, "OK")?;
            }
            "SETNOTOK" => {
                let s = assuan_unescape(arg);
                self.not_ok_label = if s.is_empty() { None } else { Some(s) };
                writeln!(out, "OK")?;
            }
            "SETREPEAT" => {
                let s = assuan_unescape(arg);
                self.repeat_prompt = Some(if s.is_empty() { "Repeat:".to_string() } else { s });
                writeln!(out, "OK")?;
            }
            "SETREPEATERROR" => {
                self.repeat_error = assuan_unescape(arg);
                writeln!(out, "OK")?;
            }
            "SETKEYINFO" => {
                let s = assuan_unescape(arg);
                self.keyinfo = if s.is_empty() { None } else { Some(s) };
                writeln!(out, "OK")?;
            }
            "SETQUALITYBAR" | "SETQUALITYBAR_TT" | "SETTIMEOUT" | "OPTION" | "NOP" => {
                writeln!(out, "OK")?;
            }
            "RESET" => {
                *self = Self::default();
                writeln!(out, "OK")?;
            }
            "GETINFO" => match arg.trim() {
                "pid" => {
                    writeln!(out, "D {}", std::process::id())?;
                    writeln!(out, "OK")?;
                }
                "flavor" => {
                    writeln!(out, "D tema")?;
                    writeln!(out, "OK")?;
                }
                "version" => {
                    writeln!(out, "D 0.1.0")?;
                    writeln!(out, "OK")?;
                }
                "ttyinfo" => {
                    writeln!(out, "D - - - - 0/0 0")?;
                    writeln!(out, "OK")?;
                }
                _ => {
                    writeln!(out, "ERR {ASSUAN_ERR_UNKNOWN_CMD} Unknown info")?;
                }
            },
            "BYE" => {
                writeln!(out, "OK closing connection")?;
                return Ok(AssuanStep::Bye);
            }
            "GETPIN" => {
                let req = self.build_request(PinentryKind::GetPin, false);
                let result = backend.prompt(&req);
                self.error = None;
                self.repeat_prompt = None;
                match &result {
                    Ok(reply) => match reply {
                        PinentryReply::Pin { passphrase, repeated } => {
                            if *repeated {
                                writeln!(out, "S PIN_REPEATED")?;
                            }
                            if !passphrase.is_empty() {
                                let mut escaped = assuan_escape(passphrase);
                                let write_res = writeln!(out, "D {escaped}");
                                zeroize_string(&mut escaped);
                                write_res?;
                            }
                            writeln!(out, "OK")?;
                        }
                        PinentryReply::Cancelled => {
                            writeln!(out, "ERR {ASSUAN_ERR_CANCELLED} Operation cancelled")?;
                        }
                        PinentryReply::Busy => {
                            writeln!(out, "ERR {ASSUAN_ERR_GENERAL} Another prompt is active")?;
                        }
                        PinentryReply::Error { message } => {
                            writeln!(
                                out,
                                "ERR {ASSUAN_ERR_GENERAL} {}",
                                sanitize_assuan_err(message)
                            )?;
                        }
                        PinentryReply::Confirmed | PinentryReply::NotConfirmed => {
                            writeln!(out, "ERR {ASSUAN_ERR_GENERAL} Unexpected reply")?;
                        }
                    },
                    Err(message) => {
                        writeln!(out, "ERR {ASSUAN_ERR_GENERAL} {}", sanitize_assuan_err(message))?;
                    }
                }
            }
            "CONFIRM" => {
                let one_button = arg.trim() == "--one-button";
                let req = self.build_request(PinentryKind::Confirm, one_button);
                let result = backend.prompt(&req);
                self.error = None;
                self.not_ok_label = None;
                match &result {
                    Ok(reply) => match reply {
                        PinentryReply::Confirmed => writeln!(out, "OK")?,
                        PinentryReply::NotConfirmed => {
                            writeln!(out, "ERR {ASSUAN_ERR_NOT_CONFIRMED} Not confirmed")?;
                        }
                        PinentryReply::Cancelled => {
                            writeln!(out, "ERR {ASSUAN_ERR_CANCELLED} Operation cancelled")?;
                        }
                        PinentryReply::Busy => {
                            writeln!(out, "ERR {ASSUAN_ERR_GENERAL} Another prompt is active")?;
                        }
                        PinentryReply::Error { message } => {
                            writeln!(
                                out,
                                "ERR {ASSUAN_ERR_GENERAL} {}",
                                sanitize_assuan_err(message)
                            )?;
                        }
                        PinentryReply::Pin { .. } => {
                            writeln!(out, "ERR {ASSUAN_ERR_GENERAL} Unexpected reply")?;
                        }
                    },
                    Err(message) => {
                        writeln!(out, "ERR {ASSUAN_ERR_GENERAL} {}", sanitize_assuan_err(message))?;
                    }
                }
            }
            "MESSAGE" => {
                let req = self.build_request(PinentryKind::Message, true);
                let result = backend.prompt(&req);
                self.error = None;
                match &result {
                    Ok(reply) => match reply {
                        PinentryReply::Confirmed | PinentryReply::Cancelled => {
                            writeln!(out, "OK")?;
                        }
                        PinentryReply::Busy => {
                            writeln!(out, "ERR {ASSUAN_ERR_GENERAL} Another prompt is active")?;
                        }
                        PinentryReply::Error { message } => {
                            writeln!(
                                out,
                                "ERR {ASSUAN_ERR_GENERAL} {}",
                                sanitize_assuan_err(message)
                            )?;
                        }
                        PinentryReply::Pin { .. } | PinentryReply::NotConfirmed => {
                            writeln!(out, "ERR {ASSUAN_ERR_GENERAL} Unexpected reply")?;
                        }
                    },
                    Err(message) => {
                        writeln!(out, "ERR {ASSUAN_ERR_GENERAL} {}", sanitize_assuan_err(message))?;
                    }
                }
            }
            _ => {
                writeln!(out, "ERR {ASSUAN_ERR_UNKNOWN_CMD} Unknown command")?;
            }
        }

        Ok(AssuanStep::Continue)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        time::{SystemTime, UNIX_EPOCH},
    };

    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

    use super::*;

    struct MockBackend {
        requests: Vec<PinentryRequest>,
        replies: VecDeque<Result<PinentryReply, String>>,
    }

    impl MockBackend {
        fn new(replies: impl IntoIterator<Item = Result<PinentryReply, String>>) -> Self {
            Self { requests: Vec::new(), replies: replies.into_iter().collect() }
        }
    }

    impl PinentryBackend for MockBackend {
        fn prompt(&mut self, request: &PinentryRequest) -> Result<PinentryReply, String> {
            self.requests.push(request.clone());
            self.replies
                .pop_front()
                .unwrap_or_else(|| Err("no mock reply".to_string()))
        }
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tema-shell-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn run_line(
        session: &mut AssuanSession,
        backend: &mut MockBackend,
        line: &str,
    ) -> (AssuanStep, String) {
        let mut out = Vec::new();
        let step = session
            .handle_line(line, backend, &mut out)
            .expect("handle_line");
        (step, String::from_utf8(out).expect("utf8 output"))
    }

    #[test]
    fn pinentry_assuan_escape_and_unescape_handle_percent_newlines_and_utf8() {
        assert_eq!(assuan_unescape("Caf%C3%A9%0ANext%25Line%0D"), "Café\nNext%Line\r");
        assert_eq!(assuan_unescape("bad%ZZand%2"), "bad%ZZand%2");
        assert_eq!(assuan_escape("p@ss%word\r\n!"), "p@ss%25word%0D%0A!");
        assert_eq!(assuan_unescape(&assuan_escape("100%\r\né")), "100%\r\né");
    }

    #[test]
    fn pinentry_reply_debug_redacts_passphrase_and_drop_zeroizes() {
        let reply = PinentryReply::Pin {
            passphrase: "top-secret-passphrase".to_string(),
            repeated: true,
        };
        let dbg = format!("{reply:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("repeated: true"));
        assert!(!dbg.contains("top-secret-passphrase"));
        drop(reply);

        let err_dbg = format!("{:?}", PinentryReply::Error { message: "boom".to_string() });
        assert!(err_dbg.contains("boom"));

        let mut s = String::from("another-secret");
        zeroize_string(&mut s);
        assert!(s.is_empty());

        let mut bytes = b"raw-secret-bytes".to_vec();
        zeroize_bytes(&mut bytes);
        assert!(bytes.is_empty());
    }

    #[test]
    fn pinentry_assuan_session_getpin_repeat_confirm_message_and_reset() {
        let mut session = AssuanSession::new();
        let mut backend = MockBackend::new([
            Ok(PinentryReply::Pin { passphrase: "s%ecret\nline".to_string(), repeated: true }),
            Ok(PinentryReply::Confirmed),
            Ok(PinentryReply::NotConfirmed),
            Ok(PinentryReply::Cancelled),
        ]);

        // Empty lines and comments produce no output.
        assert_eq!(
            run_line(&mut session, &mut backend, "   \r\n"),
            (AssuanStep::Continue, String::new())
        );
        assert_eq!(
            run_line(&mut session, &mut backend, "# comment\n"),
            (AssuanStep::Continue, String::new())
        );

        assert_eq!(run_line(&mut session, &mut backend, "SETTITLE Unlock Key\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETDESC Line1%0ALine2\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETPROMPT PIN:\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETREPEAT\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETREPEATERROR Mismatch!\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETQUALITYBAR\n").1, "OK\n");
        assert_eq!(
            run_line(&mut session, &mut backend, "OPTION allow-external-password-cache\n").1,
            "OK\n"
        );

        let (step, getpin_out) = run_line(&mut session, &mut backend, "getpin\r\n");
        assert_eq!(step, AssuanStep::Continue);
        assert_eq!(getpin_out, "S PIN_REPEATED\nD s%25ecret%0Aline\nOK\n");
        assert_eq!(backend.requests[0].kind, PinentryKind::GetPin);
        assert_eq!(backend.requests[0].title, "Unlock Key");
        assert_eq!(backend.requests[0].description, "Line1\nLine2");
        assert_eq!(backend.requests[0].prompt, "PIN:");
        assert_eq!(backend.requests[0].repeat_prompt.as_deref(), Some("Repeat:"));
        assert_eq!(backend.requests[0].repeat_error, "Mismatch!");

        // One-shot repeat_prompt was cleared after GETPIN.
        assert_eq!(run_line(&mut session, &mut backend, "CONFIRM --one-button\n").1, "OK\n");
        assert_eq!(backend.requests[1].kind, PinentryKind::Confirm);
        assert!(backend.requests[1].one_button);
        assert_eq!(backend.requests[1].repeat_prompt, None);

        assert_eq!(
            run_line(&mut session, &mut backend, "CONFIRM\n").1,
            format!("ERR {ASSUAN_ERR_NOT_CONFIRMED} Not confirmed\n")
        );

        // MESSAGE maps Cancelled to OK per pinentry spec.
        assert_eq!(run_line(&mut session, &mut backend, "MESSAGE\n").1, "OK\n");
        assert_eq!(backend.requests[3].kind, PinentryKind::Message);
        assert!(backend.requests[3].one_button);

        // GETINFO and RESET and BYE.
        assert_eq!(run_line(&mut session, &mut backend, "GETINFO flavor\n").1, "D tema\nOK\n");
        assert_eq!(run_line(&mut session, &mut backend, "GETINFO version\n").1, "D 0.1.0\nOK\n");
        assert_eq!(
            run_line(&mut session, &mut backend, "GETINFO ttyinfo\n").1,
            "D - - - - 0/0 0\nOK\n"
        );
        let pid_out = run_line(&mut session, &mut backend, "GETINFO pid\n").1;
        assert_eq!(pid_out, format!("D {}\nOK\n", std::process::id()));
        assert_eq!(
            run_line(&mut session, &mut backend, "GETINFO bogus\n").1,
            format!("ERR {ASSUAN_ERR_UNKNOWN_CMD} Unknown info\n")
        );

        assert_eq!(run_line(&mut session, &mut backend, "RESET\n").1, "OK\n");
        assert_eq!(session.title, "");
        assert_eq!(session.description, "");

        assert_eq!(
            run_line(&mut session, &mut backend, "BYE\n"),
            (AssuanStep::Bye, "OK closing connection\n".to_string())
        );
    }

    #[test]
    fn pinentry_assuan_session_strips_mnemonic_underscores_and_handles_errors() {
        let mut session = AssuanSession::new();
        let mut backend = MockBackend::new([
            Ok(PinentryReply::Cancelled),
            Ok(PinentryReply::Busy),
            Ok(PinentryReply::Error { message: "line1\nline2\r".to_string() }),
            Err("ipc\nfailed".to_string()),
        ]);

        assert_eq!(run_line(&mut session, &mut backend, "SETOK _Proceed__Now\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETCANCEL _Abort\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETNOTOK _Deny\n").1, "OK\n");
        assert_eq!(run_line(&mut session, &mut backend, "SETERROR Bad PIN\n").1, "OK\n");

        assert_eq!(
            run_line(&mut session, &mut backend, "GETPIN\n").1,
            format!("ERR {ASSUAN_ERR_CANCELLED} Operation cancelled\n")
        );
        assert_eq!(backend.requests[0].ok_label, "Proceed_Now");
        assert_eq!(backend.requests[0].cancel_label, "Abort");
        assert_eq!(backend.requests[0].not_ok_label.as_deref(), Some("Deny"));
        assert_eq!(backend.requests[0].error.as_deref(), Some("Bad PIN"));

        // One-shot error cleared; Busy, Error, Backend Err sanitize newlines.
        assert_eq!(
            run_line(&mut session, &mut backend, "GETPIN\n").1,
            format!("ERR {ASSUAN_ERR_GENERAL} Another prompt is active\n")
        );
        assert_eq!(backend.requests[1].error, None);

        assert_eq!(
            run_line(&mut session, &mut backend, "GETPIN\n").1,
            format!("ERR {ASSUAN_ERR_GENERAL} line1 line2\n")
        );
        assert_eq!(
            run_line(&mut session, &mut backend, "CONFIRM\n").1,
            format!("ERR {ASSUAN_ERR_GENERAL} ipc failed\n")
        );
        assert_eq!(
            run_line(&mut session, &mut backend, "FOOBAR\n").1,
            format!("ERR {ASSUAN_ERR_UNKNOWN_CMD} Unknown command\n")
        );
    }

    #[test]
    fn pinentry_socket_round_trip_probe_and_disconnect_detection() {
        assert_eq!(
            default_pinentry_socket_path_from(Some(OsStr::new("/run/user/1000"))),
            PathBuf::from("/run/user/1000/tema-shell-pinentry.sock")
        );
        let fallback = default_pinentry_socket_path_from(Some(OsStr::new("relative/dir")));
        assert!(fallback
            .to_string_lossy()
            .starts_with("/tmp/tema-shell-pinentry-"));

        let dir = unique_temp_dir("pinentry");
        let sock_path = dir.join("tema-shell-pinentry.sock");
        assert!(!probe_pinentry_daemon(&sock_path));

        let server = PinentryServer::bind(sock_path.clone()).expect("bind pinentry server");
        let mode = std::fs::metadata(&sock_path)
            .expect("socket metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        // Probe reports active/inactive VT state without producing a request.
        assert!(vt_active_from(Some(OsStr::new("2")), Some("tty2\n")));
        assert!(!vt_active_from(Some(OsStr::new("2")), Some("tty1\n")));
        assert!(vt_active_from(None, Some("tty1\n")));
        assert!(vt_active_from(Some(OsStr::new("0")), Some("tty1\n")));
        assert!(vt_active_from(Some(OsStr::new("abc")), Some("tty1\n")));
        assert!(vt_active_from(Some(OsStr::new("2")), None));
        assert!(vt_active_from(Some(OsStr::new("2")), Some("  \n")));

        for expected_active in [true, false] {
            let probe_path = sock_path.clone();
            let probe_handle = std::thread::spawn(move || probe_pinentry_daemon(&probe_path));
            let mut got_req = None;
            for _ in 0..20 {
                if let Some(pair) = server
                    .accept_request_with_active(|| expected_active)
                    .expect("accept after probe")
                {
                    got_req = Some(pair);
                    break;
                }
                if probe_handle.is_finished() {
                    break;
                }
                let borrowed =
                    unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
                let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
                let _ = poll(&mut fds, PollTimeout::from(50u16));
            }
            assert!(got_req.is_none());
            assert_eq!(probe_handle.join().expect("probe thread"), expected_active);
        }

        // Round-trip request/reply.
        let req = PinentryRequest {
            kind: PinentryKind::GetPin,
            title: "GPG".to_string(),
            description: "Sign commit".to_string(),
            prompt: "Passphrase:".to_string(),
            error: None,
            ok_label: "OK".to_string(),
            cancel_label: "Cancel".to_string(),
            not_ok_label: None,
            repeat_prompt: None,
            repeat_error: "Mismatch".to_string(),
            one_button: false,
        };

        let client_path = sock_path.clone();
        let client_req = req.clone();
        let handle = std::thread::spawn(move || send_pinentry_request(&client_path, &client_req));

        let mut accepted = None;
        for _ in 0..20 {
            if let Some(pair) = server.accept_request().expect("accept request") {
                accepted = Some(pair);
                break;
            }
            // SAFETY: server.as_raw_fd() remains open for the duration of this poll.
            let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        let (received_req, pending) = accepted.expect("received pinentry request");
        assert_eq!(received_req, req);
        assert!(!pending.is_disconnected());

        pending.send_reply(PinentryReply::Pin {
            passphrase: "my-passphrase".to_string(),
            repeated: false,
        });

        let reply = handle.join().expect("client thread").expect("client reply");
        assert_eq!(
            reply,
            PinentryReply::Pin { passphrase: "my-passphrase".to_string(), repeated: false }
        );

        // Disconnect detection when client drops early.
        let mut early_client = UnixStream::connect(&sock_path).expect("connect early client");
        let json = serde_json::to_string(&req).expect("serialize req");
        early_client
            .write_all(format!("{json}\n").as_bytes())
            .expect("write req");
        early_client.flush().expect("flush req");

        let mut accepted2 = None;
        for _ in 0..20 {
            if let Some(pair) = server.accept_request().expect("accept early client") {
                accepted2 = Some(pair);
                break;
            }
            let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        let (_req2, pending2) = accepted2.expect("accepted early client");
        assert!(!pending2.is_disconnected());
        drop(early_client);

        let mut disconnected = false;
        for _ in 0..20 {
            if pending2.is_disconnected() {
                disconnected = true;
                break;
            }
            let borrowed =
                unsafe { std::os::unix::io::BorrowedFd::borrow_raw(pending2.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLHUP)];
            let _ = poll(&mut fds, PollTimeout::from(50u16));
        }
        assert!(disconnected);
        drop(pending2);

        drop(server);
        assert!(!sock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
