use std::{
    collections::HashSet,
    fmt, fs,
    io::{Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    ptr,
    sync::{
        atomic::{compiler_fence, AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};

pub const MAX_GREETD_FRAME: usize = 65_536;
pub const MAX_AUTH_ROUNDS: usize = 16;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const WAYLAND_SESSIONS_DIR: &str = "/usr/share/wayland-sessions";
const X_SESSIONS_DIR: &str = "/usr/share/xsessions";
const PASSWD_PATH: &str = "/etc/passwd";

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GreetdRequest {
    CreateSession { username: String },
    PostAuthMessageResponse { response: Option<String> },
    StartSession { cmd: Vec<String>, env: Vec<String> },
    CancelSession,
}

impl fmt::Debug for GreetdRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateSession { username } => f
                .debug_struct("CreateSession")
                .field("username", username)
                .finish(),
            Self::PostAuthMessageResponse { response } => {
                let redacted: Option<&str> = response.as_ref().map(|_| "<redacted>");
                f.debug_struct("PostAuthMessageResponse")
                    .field("response", &redacted)
                    .finish()
            }
            Self::StartSession { cmd, env } => f
                .debug_struct("StartSession")
                .field("cmd", cmd)
                .field("env", env)
                .finish(),
            Self::CancelSession => f.write_str("CancelSession"),
        }
    }
}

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

/// Returns the greetd IPC socket path from `GREETD_SOCK` when set and non-empty.
pub fn socket_path_from_env() -> Option<PathBuf> {
    std::env::var_os("GREETD_SOCK")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Sends a single length-prefixed JSON `GreetdRequest` and reads the `GreetdResponse`.
pub fn send_request(
    stream: &mut UnixStream,
    req: &GreetdRequest,
) -> Result<GreetdResponse, String> {
    let json =
        serde_json::to_vec(req).map_err(|e| format!("failed to serialize greetd request: {e}"))?;
    if json.is_empty() || json.len() > MAX_GREETD_FRAME {
        return Err(format!("invalid greetd request length: {}", json.len()));
    }

    let len_bytes = (json.len() as u32).to_ne_bytes();
    stream
        .write_all(&len_bytes)
        .and_then(|()| stream.write_all(&json))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed to write greetd request: {e}"))?;

    let mut hdr = [0u8; 4];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("failed to read greetd response length: {e}"))?;
    let len = u32::from_ne_bytes(hdr) as usize;
    if len == 0 || len > MAX_GREETD_FRAME {
        return Err(format!("invalid greetd response length: {len}"));
    }

    let mut body = vec![0u8; len];
    stream
        .read_exact(&mut body)
        .map_err(|e| format!("failed to read greetd response body: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("failed to parse greetd response: {e}"))
}

/// Connects to `socket_path`, completes the greetd PAM auth loop, and starts the session.
pub fn authenticate_and_start(
    socket_path: &Path,
    username: &str,
    password: &str,
    cmd: Vec<String>,
    env: Vec<String>,
) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        format!("failed to connect to greetd socket {}: {e}", socket_path.display())
    })?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("failed to set greetd read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("failed to set greetd write timeout: {e}"))?;

    let mut response = send_request(
        &mut stream,
        &GreetdRequest::CreateSession { username: username.to_string() },
    )?;

    let mut authenticated = false;
    for _ in 0..MAX_AUTH_ROUNDS {
        match response {
            GreetdResponse::Success => {
                authenticated = true;
                break;
            }
            GreetdResponse::Error { description, .. } => {
                let _ = send_request(&mut stream, &GreetdRequest::CancelSession);
                return Err(description);
            }
            GreetdResponse::AuthMessage { auth_message_type, .. } => {
                let reply = match auth_message_type {
                    AuthMessageType::Secret | AuthMessageType::Visible => {
                        Some(password.to_string())
                    }
                    AuthMessageType::Info | AuthMessageType::Error => None,
                };
                response = send_request(
                    &mut stream,
                    &GreetdRequest::PostAuthMessageResponse { response: reply },
                )?;
            }
        }
    }

    if !authenticated {
        match response {
            GreetdResponse::Success => {}
            GreetdResponse::Error { description, .. } => {
                let _ = send_request(&mut stream, &GreetdRequest::CancelSession);
                return Err(description);
            }
            GreetdResponse::AuthMessage { .. } => {
                let _ = send_request(&mut stream, &GreetdRequest::CancelSession);
                return Err("too many authentication prompts".into());
            }
        }
    }

    match send_request(&mut stream, &GreetdRequest::StartSession { cmd, env })? {
        GreetdResponse::Success => Ok(()),
        GreetdResponse::Error { description, .. } => {
            let _ = send_request(&mut stream, &GreetdRequest::CancelSession);
            Err(description)
        }
        GreetdResponse::AuthMessage { .. } => {
            let _ = send_request(&mut stream, &GreetdRequest::CancelSession);
            Err("unexpected auth prompt after start_session".into())
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GreetdEvent {
    Prompt { secret: bool, message: String },
    Info(String),
    Error(String),
    Started,
    Failed(String),
}

pub enum GreetdReply {
    Response(Option<String>),
    Cancel,
}

impl Drop for GreetdReply {
    fn drop(&mut self) {
        if let Self::Response(Some(ref mut s)) = self {
            zeroize_string(s);
        }
    }
}

pub struct GreetdSession {
    event_rx: mpsc::Receiver<GreetdEvent>,
    reply_tx: mpsc::Sender<GreetdReply>,
    cancel_stream: Arc<Mutex<Option<UnixStream>>>,
    awaiting_reply: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

fn zeroize_string(s: &mut String) {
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

struct ZeroizeOptString(Option<String>);

impl Drop for ZeroizeOptString {
    fn drop(&mut self) {
        if let Some(ref mut s) = self.0 {
            zeroize_string(s);
        }
    }
}

struct ClearCancelStream<'a>(&'a Mutex<Option<UnixStream>>);

impl Drop for ClearCancelStream<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = None;
        }
    }
}

fn wake_fd(fd: Option<&OwnedFd>) {
    let Some(fd) = fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast::<libc::c_void>(), 1) };
        if rc >= 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

fn emit_event(
    event_tx: &mpsc::Sender<GreetdEvent>,
    wakeup_fd: Option<&OwnedFd>,
    event: GreetdEvent,
) {
    let _ = event_tx.send(event);
    wake_fd(wakeup_fd);
}

fn send_post_auth_response(
    stream: &mut UnixStream,
    mut response: Option<String>,
) -> Result<GreetdResponse, String> {
    let req = GreetdRequest::PostAuthMessageResponse { response: response.take() };
    let res = send_request(stream, &req);
    if let GreetdRequest::PostAuthMessageResponse { response: Some(mut s) } = req {
        zeroize_string(&mut s);
    }
    res
}

fn cancel_greetd_session(stream: &mut UnixStream) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = send_request(stream, &GreetdRequest::CancelSession);
}

fn wait_for_prompt_reply(
    event_tx: &mpsc::Sender<GreetdEvent>,
    reply_rx: &mpsc::Receiver<GreetdReply>,
    wakeup_fd: Option<&OwnedFd>,
    awaiting_reply: &AtomicBool,
    cancelled: &AtomicBool,
    secret: bool,
    message: String,
) -> Option<Option<String>> {
    awaiting_reply.store(true, Ordering::SeqCst);
    if cancelled.load(Ordering::SeqCst) {
        awaiting_reply.store(false, Ordering::Release);
        return None;
    }
    emit_event(event_tx, wakeup_fd, GreetdEvent::Prompt { secret, message });
    let mut reply = reply_rx.recv();
    awaiting_reply.store(false, Ordering::Release);
    match reply {
        Ok(GreetdReply::Response(ref mut opt)) => Some(opt.take()),
        Ok(GreetdReply::Cancel) | Err(_) => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_greetd_session(
    socket_path: PathBuf,
    username: String,
    initial_password: Option<String>,
    cmd: Vec<String>,
    env: Vec<String>,
    wakeup_fd: Option<OwnedFd>,
    event_tx: mpsc::Sender<GreetdEvent>,
    reply_rx: mpsc::Receiver<GreetdReply>,
    cancel_stream: Arc<Mutex<Option<UnixStream>>>,
    awaiting_reply: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
) {
    let mut initial_password = ZeroizeOptString(initial_password);

    let mut stream = match UnixStream::connect(&socket_path) {
        Ok(s) => s,
        Err(e) => {
            if !cancelled.load(Ordering::Acquire) {
                emit_event(
                    &event_tx,
                    wakeup_fd.as_ref(),
                    GreetdEvent::Failed(format!(
                        "failed to connect to greetd socket {}: {e}",
                        socket_path.display()
                    )),
                );
            }
            return;
        }
    };

    if let Ok(cloned) = stream.try_clone() {
        if let Ok(mut guard) = cancel_stream.lock() {
            *guard = Some(cloned);
        }
    }
    let _clear_cancel = ClearCancelStream(&cancel_stream);

    if cancelled.load(Ordering::Acquire) {
        if let Ok(mut guard) = cancel_stream.lock() {
            if let Some(s) = guard.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        return;
    }

    if let Err(e) = stream.set_read_timeout(None) {
        if !cancelled.load(Ordering::Acquire) {
            emit_event(
                &event_tx,
                wakeup_fd.as_ref(),
                GreetdEvent::Failed(format!("failed to set greetd read timeout: {e}")),
            );
        }
        return;
    }
    if let Err(e) = stream.set_write_timeout(Some(IO_TIMEOUT)) {
        if !cancelled.load(Ordering::Acquire) {
            emit_event(
                &event_tx,
                wakeup_fd.as_ref(),
                GreetdEvent::Failed(format!("failed to set greetd write timeout: {e}")),
            );
        }
        return;
    }

    let mut response = match send_request(&mut stream, &GreetdRequest::CreateSession { username }) {
        Ok(r) => r,
        Err(err) => {
            if !cancelled.load(Ordering::Acquire) {
                emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Failed(err));
            }
            return;
        }
    };

    let mut authenticated = false;
    for _ in 0..MAX_AUTH_ROUNDS {
        match response {
            GreetdResponse::Success => {
                authenticated = true;
                break;
            }
            GreetdResponse::Error { description, .. } => {
                cancel_greetd_session(&mut stream);
                if !cancelled.load(Ordering::Acquire) {
                    emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Failed(description));
                }
                return;
            }
            GreetdResponse::AuthMessage { auth_message_type, auth_message } => {
                let reply = match auth_message_type {
                    AuthMessageType::Info => {
                        emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Info(auth_message));
                        None
                    }
                    AuthMessageType::Error => {
                        emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Error(auth_message));
                        None
                    }
                    AuthMessageType::Secret => {
                        if let Some(pw) = initial_password.0.take() {
                            Some(pw)
                        } else {
                            match wait_for_prompt_reply(
                                &event_tx,
                                &reply_rx,
                                wakeup_fd.as_ref(),
                                &awaiting_reply,
                                &cancelled,
                                true,
                                auth_message,
                            ) {
                                Some(resp) => resp,
                                None => {
                                    cancel_greetd_session(&mut stream);
                                    return;
                                }
                            }
                        }
                    }
                    AuthMessageType::Visible => {
                        match wait_for_prompt_reply(
                            &event_tx,
                            &reply_rx,
                            wakeup_fd.as_ref(),
                            &awaiting_reply,
                            &cancelled,
                            false,
                            auth_message,
                        ) {
                            Some(resp) => resp,
                            None => {
                                cancel_greetd_session(&mut stream);
                                return;
                            }
                        }
                    }
                };

                response = match send_post_auth_response(&mut stream, reply) {
                    Ok(r) => r,
                    Err(err) => {
                        if !cancelled.load(Ordering::Acquire) {
                            emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Failed(err));
                        }
                        return;
                    }
                };
            }
        }
    }

    if !authenticated {
        match response {
            GreetdResponse::Success => {}
            GreetdResponse::Error { description, .. } => {
                cancel_greetd_session(&mut stream);
                if !cancelled.load(Ordering::Acquire) {
                    emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Failed(description));
                }
                return;
            }
            GreetdResponse::AuthMessage { .. } => {
                cancel_greetd_session(&mut stream);
                if !cancelled.load(Ordering::Acquire) {
                    emit_event(
                        &event_tx,
                        wakeup_fd.as_ref(),
                        GreetdEvent::Failed("too many authentication prompts".into()),
                    );
                }
                return;
            }
        }
    }

    match send_request(&mut stream, &GreetdRequest::StartSession { cmd, env }) {
        Ok(GreetdResponse::Success) => {
            emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Started);
        }
        Ok(GreetdResponse::Error { description, .. }) => {
            cancel_greetd_session(&mut stream);
            if !cancelled.load(Ordering::Acquire) {
                emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Failed(description));
            }
        }
        Ok(GreetdResponse::AuthMessage { .. }) => {
            cancel_greetd_session(&mut stream);
            if !cancelled.load(Ordering::Acquire) {
                emit_event(
                    &event_tx,
                    wakeup_fd.as_ref(),
                    GreetdEvent::Failed("unexpected auth prompt after start_session".into()),
                );
            }
        }
        Err(err) => {
            if !cancelled.load(Ordering::Acquire) {
                emit_event(&event_tx, wakeup_fd.as_ref(), GreetdEvent::Failed(err));
            }
        }
    }
}

impl GreetdSession {
    /// Starts an interactive greetd authentication and session-start conversation on a worker thread.
    pub fn start(
        socket_path: PathBuf,
        username: String,
        initial_password: Option<String>,
        cmd: Vec<String>,
        env: Vec<String>,
        wakeup_fd: Option<OwnedFd>,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let cancel_stream = Arc::new(Mutex::new(None));
        let awaiting_reply = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));

        let cancel_stream_worker = Arc::clone(&cancel_stream);
        let awaiting_reply_worker = Arc::clone(&awaiting_reply);
        let cancelled_worker = Arc::clone(&cancelled);

        thread::spawn(move || {
            run_greetd_session(
                socket_path,
                username,
                initial_password,
                cmd,
                env,
                wakeup_fd,
                event_tx,
                reply_rx,
                cancel_stream_worker,
                awaiting_reply_worker,
                cancelled_worker,
            );
        });

        Self { event_rx, reply_tx, cancel_stream, awaiting_reply, cancelled }
    }

    /// Polls the next event from the worker without blocking.
    pub fn try_recv(&self) -> Result<GreetdEvent, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }

    /// Sends a user prompt response to the worker; returns `false` if the worker disconnected.
    pub fn respond(&self, response: Option<String>) -> bool {
        self.reply_tx.send(GreetdReply::Response(response)).is_ok()
    }

    /// Idempotently cancels the active session, unblocking either prompt wait or daemon I/O.
    pub fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.reply_tx.send(GreetdReply::Cancel);
        if !self.awaiting_reply.load(Ordering::SeqCst) {
            if let Ok(mut guard) = self.cancel_stream.lock() {
                if let Some(stream) = guard.take() {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
        }
    }
}

impl Drop for GreetdSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Parses a freedesktop `.desktop` session file, respecting `[Desktop Entry]` boundaries.
pub fn parse_desktop_session(content: &str) -> Option<SessionEntry> {
    let mut in_desktop_entry = false;
    let mut name: Option<String> = None;
    let mut exec: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }

        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();

        match key {
            "NoDisplay" | "Hidden" if val.eq_ignore_ascii_case("true") => return None,
            "Name" => name = Some(val.to_string()),
            "Exec" => exec = Some(val.to_string()),
            _ => {}
        }
    }

    let name = name?;
    if name.trim().is_empty() {
        return None;
    }
    let exec = exec?;
    let cmd = split_desktop_exec(&exec);
    if cmd.is_empty() {
        return None;
    }

    Some(SessionEntry { name: name.trim().to_string(), cmd })
}

fn split_desktop_exec(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = exec.chars();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
        } else if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(c);
            }
        } else {
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                c if c.is_whitespace() => flush_exec_token(&mut current, &mut args),
                _ => current.push(c),
            }
        }
    }

    flush_exec_token(&mut current, &mut args);
    args
}

fn flush_exec_token(current: &mut String, args: &mut Vec<String>) {
    if current.is_empty() {
        return;
    }
    if matches!(current.as_str(), "%f" | "%F" | "%u" | "%U" | "%i" | "%c" | "%k") {
        current.clear();
        return;
    }
    args.push(std::mem::take(current));
}

/// Discovers Wayland and X11 sessions, preferring Wayland on name collisions.
pub fn discover_sessions() -> Vec<SessionEntry> {
    discover_sessions_from_dirs(&[Path::new(WAYLAND_SESSIONS_DIR), Path::new(X_SESSIONS_DIR)])
}

fn discover_sessions_from_dirs(dirs: &[&Path]) -> Vec<SessionEntry> {
    let mut seen_names = HashSet::new();
    let mut entries = Vec::new();

    for dir in dirs {
        let Ok(read_dir) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = read_dir
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().and_then(|ext| ext.to_str()) == Some("desktop") && path.is_file()
            })
            .collect();
        paths.sort();

        for path in paths {
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let Some(entry) = parse_desktop_session(&content) else {
                continue;
            };
            if seen_names.insert(entry.name.clone()) {
                entries.push(entry);
            }
        }
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name));
    if entries.is_empty() {
        entries.push(SessionEntry { name: "tema".into(), cmd: vec!["tema".into()] });
    }
    entries
}

/// Parses `/etc/passwd` content for interactive local login users (`1000 <= uid < 65534`).
pub fn parse_passwd_users(content: &str) -> Vec<String> {
    let mut users = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 7 {
            continue;
        }
        let name = parts[0].trim();
        if name.is_empty() {
            continue;
        }
        let Ok(uid) = parts[2].trim().parse::<u32>() else {
            continue;
        };
        if !(1000..65534).contains(&uid) {
            continue;
        }
        let shell = parts[6].trim();
        if shell.ends_with("/nologin") || shell.ends_with("/false") {
            continue;
        }
        users.push(name.to_string());
    }
    users.sort();
    users
}

/// Discovers local login users from `/etc/passwd`, falling back to `["user"]`.
pub fn discover_users() -> Vec<String> {
    let users = fs::read_to_string(PASSWD_PATH)
        .map(|c| parse_passwd_users(&c))
        .unwrap_or_default();
    if users.is_empty() {
        vec!["user".into()]
    } else {
        users
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::{os::unix::net::UnixListener, sync::atomic::AtomicUsize, time::Instant},
    };

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn read_frame(stream: &mut UnixStream) -> GreetdRequest {
        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).expect("read request len");
        let len = u32::from_ne_bytes(hdr) as usize;
        assert!(len > 0 && len <= MAX_GREETD_FRAME);
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).expect("read request body");
        serde_json::from_slice(&body).expect("parse request")
    }

    fn write_frame(stream: &mut UnixStream, resp: &GreetdResponse) {
        let body = serde_json::to_vec(resp).expect("serialize response");
        let hdr = (body.len() as u32).to_ne_bytes();
        stream.write_all(&hdr).expect("write response len");
        stream.write_all(&body).expect("write response body");
        stream.flush().expect("flush response");
    }

    #[test]
    fn greetd_ipc_round_trip_create_session_auth_start_and_error_cancels() {
        let dir = temp_test_dir("tema-greetd-ipc");
        let sock_path = dir.join("greetd.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock greetd socket");

        let server = thread::spawn(move || {
            // Connection 1: happy path (Info -> Secret -> Visible -> Success -> StartSession -> Success).
            let (mut s1, _) = listener.accept().expect("accept happy client");
            assert_eq!(
                read_frame(&mut s1),
                GreetdRequest::CreateSession { username: "alice".into() }
            );
            write_frame(
                &mut s1,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Info,
                    auth_message: "Welcome".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s1),
                GreetdRequest::PostAuthMessageResponse { response: None }
            );
            write_frame(
                &mut s1,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message: "Password:".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s1),
                GreetdRequest::PostAuthMessageResponse { response: Some("hunter2".into()) }
            );
            write_frame(
                &mut s1,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Visible,
                    auth_message: "OTP:".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s1),
                GreetdRequest::PostAuthMessageResponse { response: Some("hunter2".into()) }
            );
            write_frame(&mut s1, &GreetdResponse::Success);
            assert_eq!(
                read_frame(&mut s1),
                GreetdRequest::StartSession {
                    cmd: vec!["tema".into(), "--session".into()],
                    env: vec!["XDG_SESSION_TYPE=wayland".into()],
                }
            );
            write_frame(&mut s1, &GreetdResponse::Success);

            // Connection 2: auth error triggers CancelSession.
            let (mut s2, _) = listener.accept().expect("accept error client");
            assert_eq!(
                read_frame(&mut s2),
                GreetdRequest::CreateSession { username: "bob".into() }
            );
            write_frame(
                &mut s2,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message: "Password:".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s2),
                GreetdRequest::PostAuthMessageResponse { response: Some("wrong".into()) }
            );
            write_frame(
                &mut s2,
                &GreetdResponse::Error {
                    error_type: "auth_error".into(),
                    description: "Authentication failure".into(),
                },
            );
            assert_eq!(read_frame(&mut s2), GreetdRequest::CancelSession);
            write_frame(&mut s2, &GreetdResponse::Success);
        });

        let ok = authenticate_and_start(
            &sock_path,
            "alice",
            "hunter2",
            vec!["tema".into(), "--session".into()],
            vec!["XDG_SESSION_TYPE=wayland".into()],
        );
        assert_eq!(ok, Ok(()));

        let err =
            authenticate_and_start(&sock_path, "bob", "wrong", vec!["tema".into()], Vec::new());
        assert_eq!(err, Err("Authentication failure".into()));

        server.join().expect("server thread");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn greetd_debug_redacts_password_response() {
        let req = GreetdRequest::PostAuthMessageResponse {
            response: Some("super-secret-password".into()),
        };
        let formatted = format!("{req:?}");
        assert!(formatted.contains("<redacted>"));
        assert!(!formatted.contains("super-secret-password"));
    }

    #[test]
    fn greetd_send_request_rejects_invalid_frame_lengths() {
        let dir = temp_test_dir("tema-greetd-frames");
        let sock_path = dir.join("greetd.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind socket");

        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().expect("accept s1");
            let _ = read_frame(&mut s1);
            s1.write_all(&0u32.to_ne_bytes()).expect("write zero len");

            let (mut s2, _) = listener.accept().expect("accept s2");
            let _ = read_frame(&mut s2);
            let oversized = (MAX_GREETD_FRAME as u32) + 1;
            s2.write_all(&oversized.to_ne_bytes())
                .expect("write oversized len");
        });

        let mut c1 = UnixStream::connect(&sock_path).expect("connect c1");
        let r1 = send_request(&mut c1, &GreetdRequest::CancelSession);
        assert!(r1.is_err());

        let mut c2 = UnixStream::connect(&sock_path).expect("connect c2");
        let r2 = send_request(&mut c2, &GreetdRequest::CancelSession);
        assert!(r2.is_err());

        server.join().expect("server thread");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn greetd_parses_desktop_session_isolates_actions_ignores_hidden_and_strips_field_codes() {
        let valid = r#"
# Comment
[Desktop Entry]
Name=Tema Wayland
Exec=/usr/bin/tema-session --config "/etc/tema/my config.kdl" 'single arg' "" %f %F %u %U %i %c %k
Type=Application

[Desktop Action SafeMode]
Name=Overwritten Name
Exec=/usr/bin/wrong-cmd
NoDisplay=true
"#;
        let parsed = parse_desktop_session(valid).expect("valid desktop session");
        assert_eq!(parsed.name, "Tema Wayland");
        assert_eq!(
            parsed.cmd,
            vec!["/usr/bin/tema-session", "--config", "/etc/tema/my config.kdl", "single arg"]
        );

        let no_display = "[Desktop Entry]\nName=Hidden\nExec=/bin/sh\nNoDisplay=true\n";
        assert_eq!(parse_desktop_session(no_display), None);

        let hidden = "[Desktop Entry]\nName=Hidden\nExec=/bin/sh\nHidden=true\n";
        assert_eq!(parse_desktop_session(hidden), None);

        let empty_name = "[Desktop Entry]\nName=   \nExec=/bin/sh\n";
        assert_eq!(parse_desktop_session(empty_name), None);

        let only_field_codes = "[Desktop Entry]\nName=Bad\nExec=%f %U \"\"\n";
        assert_eq!(parse_desktop_session(only_field_codes), None);
    }

    #[test]
    fn greetd_discover_sessions_prefers_wayland_and_sorts_deterministically() {
        let dir = temp_test_dir("tema-greetd-sessions");
        let wayland = dir.join("wayland");
        let x11 = dir.join("x11");
        fs::create_dir_all(&wayland).expect("create wayland dir");
        fs::create_dir_all(&x11).expect("create x11 dir");

        fs::write(
            wayland.join("a-first.desktop"),
            "[Desktop Entry]\nName=Shared\nExec=/usr/bin/shared-wayland-a\n",
        )
        .expect("write a-first");
        fs::write(
            wayland.join("b-second.desktop"),
            "[Desktop Entry]\nName=Shared\nExec=/usr/bin/shared-wayland-b\n",
        )
        .expect("write b-second");
        fs::write(
            x11.join("shared.desktop"),
            "[Desktop Entry]\nName=Shared\nExec=/usr/bin/shared-x11\n",
        )
        .expect("write x11 shared");
        fs::write(
            x11.join("alpha.desktop"),
            "[Desktop Entry]\nName=Alpha\nExec=/usr/bin/alpha-x11\n",
        )
        .expect("write alpha");

        let sessions = discover_sessions_from_dirs(&[&wayland, &x11]);
        assert_eq!(
            sessions,
            vec![
                SessionEntry { name: "Alpha".into(), cmd: vec!["/usr/bin/alpha-x11".into()] },
                SessionEntry {
                    name: "Shared".into(),
                    cmd: vec!["/usr/bin/shared-wayland-a".into()]
                },
            ]
        );

        let empty_dir = dir.join("empty");
        let fallback = discover_sessions_from_dirs(&[&empty_dir]);
        assert_eq!(fallback, vec![SessionEntry { name: "tema".into(), cmd: vec!["tema".into()] }]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn greetd_parses_passwd_users_filtering_system_and_nologin() {
        let passwd = "\
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
nobody:x:65534:65534:Kernel Overflow User:/:/usr/sbin/nologin
maxuser:x:65533:65533::/home/maxuser:/bin/zsh
zoe:x:1002:1002::/home/zoe:/bin/bash
alice:x:1000:1000::/home/alice:/usr/bin/fish
locked:x:1001:1001::/home/locked:/usr/sbin/nologin
disabled:x:1003:1003::/home/disabled:/bin/false
sys999:x:999:999::/home/sys999:/bin/bash
";
        assert_eq!(
            parse_passwd_users(passwd),
            vec!["alice".to_string(), "maxuser".to_string(), "zoe".to_string()]
        );
    }

    fn recv_session_event(session: &GreetdSession) -> GreetdEvent {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match session.try_recv() {
                Ok(ev) => return ev,
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "timed out waiting for GreetdEvent");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("GreetdSession disconnected unexpectedly");
                }
            }
        }
    }

    #[test]
    fn greetd_session_streams_info_visible_secret_prompts_and_starts_session() {
        let dir = temp_test_dir("tema-greetd-interactive");
        let sock_path = dir.join("greetd.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock greetd socket");

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept client");
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::CreateSession { username: "alice".into() }
            );
            write_frame(
                &mut s,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Info,
                    auth_message: "Touch YubiKey".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::PostAuthMessageResponse { response: None }
            );
            write_frame(
                &mut s,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Error,
                    auth_message: "Try again".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::PostAuthMessageResponse { response: None }
            );
            write_frame(
                &mut s,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message: "Password:".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::PostAuthMessageResponse { response: Some("hunter2".into()) }
            );
            write_frame(
                &mut s,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Visible,
                    auth_message: "OTP code:".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::PostAuthMessageResponse { response: Some("123456".into()) }
            );
            write_frame(
                &mut s,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message: "PIN:".into(),
                },
            );
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::PostAuthMessageResponse { response: Some("9999".into()) }
            );
            write_frame(&mut s, &GreetdResponse::Success);
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::StartSession {
                    cmd: vec!["tema".into()],
                    env: vec!["XDG_SESSION_TYPE=wayland".into()],
                }
            );
            write_frame(&mut s, &GreetdResponse::Success);
        });

        let session = GreetdSession::start(
            sock_path,
            "alice".into(),
            Some("hunter2".into()),
            vec!["tema".into()],
            vec!["XDG_SESSION_TYPE=wayland".into()],
            None,
        );

        assert_eq!(recv_session_event(&session), GreetdEvent::Info("Touch YubiKey".into()));
        assert_eq!(recv_session_event(&session), GreetdEvent::Error("Try again".into()));
        assert_eq!(
            recv_session_event(&session),
            GreetdEvent::Prompt { secret: false, message: "OTP code:".into() }
        );
        assert!(session.respond(Some("123456".into())));
        assert_eq!(
            recv_session_event(&session),
            GreetdEvent::Prompt { secret: true, message: "PIN:".into() }
        );
        assert!(session.respond(Some("9999".into())));
        assert_eq!(recv_session_event(&session), GreetdEvent::Started);

        server.join().expect("server thread");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn greetd_session_cancel_sends_cancel_session_to_daemon() {
        let dir = temp_test_dir("tema-greetd-cancel");
        let sock_path = dir.join("greetd.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock greetd socket");

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept client");
            assert_eq!(
                read_frame(&mut s),
                GreetdRequest::CreateSession { username: "alice".into() }
            );
            write_frame(
                &mut s,
                &GreetdResponse::AuthMessage {
                    auth_message_type: AuthMessageType::Secret,
                    auth_message: "Password:".into(),
                },
            );
            assert_eq!(read_frame(&mut s), GreetdRequest::CancelSession);
            write_frame(&mut s, &GreetdResponse::Success);
        });

        let session = GreetdSession::start(
            sock_path,
            "alice".into(),
            None,
            vec!["tema".into()],
            Vec::new(),
            None,
        );

        assert_eq!(
            recv_session_event(&session),
            GreetdEvent::Prompt { secret: true, message: "Password:".into() }
        );
        session.cancel();
        // Idempotent second cancel and drop must not race or fail.
        session.cancel();
        drop(session);

        server.join().expect("server thread");
        let _ = fs::remove_dir_all(&dir);
    }
}
