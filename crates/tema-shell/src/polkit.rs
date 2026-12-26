use std::{
    fmt,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    ptr,
    sync::{
        atomic::{compiler_fence, AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

const HELPER_PATHS: &[&str] = &[
    "/usr/lib/polkit-1/polkit-agent-helper-1",
    "/usr/libexec/polkit-agent-helper-1",
    "/usr/lib/x86_64-linux-gnu/polkit-1/polkit-agent-helper-1",
    "/usr/lib/aarch64-linux-gnu/polkit-1/polkit-agent-helper-1",
];

/// Active Polkit authentication request metadata shown in the modal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolkitRequest {
    pub cookie: String,
    pub action_id: String,
    pub message: String,
    pub username: String,
}

/// Prompt metadata emitted by a streaming Polkit helper.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PolkitPrompt {
    pub message: String,
    pub echo_visible: bool,
    pub allow_empty_submit: bool,
}

/// Snapshot of the current Polkit authentication state shared with the shell UI.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PolkitState {
    pub active: Option<PolkitRequest>,
    pub prompt: Option<PolkitPrompt>,
    pub info_message: Option<String>,
    pub prompt_seq: u64,
    pub last_error: Option<String>,
    pub error_seq: u64,
}

/// Command sent from the shell UI to the D-Bus Polkit runtime.
#[derive(Clone, Eq, PartialEq)]
pub enum PolkitCommand {
    Submit { cookie: String, password: String },
    Cancel { cookie: String },
}

impl fmt::Debug for PolkitCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Submit { cookie, .. } => f
                .debug_struct("Submit")
                .field("cookie", cookie)
                .field("password", &"<redacted>")
                .finish(),
            Self::Cancel { cookie } => f.debug_struct("Cancel").field("cookie", cookie).finish(),
        }
    }
}

impl Drop for PolkitCommand {
    fn drop(&mut self) {
        if let Self::Submit { password, .. } = self {
            zeroize_string(password);
        }
    }
}

/// Parsed output line from `polkit-agent-helper-1`.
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

struct ZeroizePassword(String);

impl Drop for ZeroizePassword {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

struct ChildReaper {
    child: Child,
    reaped: bool,
}

impl ChildReaper {
    fn new(child: Child) -> Self {
        Self { child, reaped: false }
    }

    fn kill_and_reap(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }

    fn wait_reap(&mut self) {
        if !self.reaped {
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

impl Drop for ChildReaper {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Locate the setuid `polkit-agent-helper-1` binary across standard Linux distro paths.
pub fn find_helper_binary() -> Option<PathBuf> {
    HELPER_PATHS
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .map(Path::to_path_buf)
}

fn resolve_session_id_from(xdg: Option<&str>, proc_sessionid: Option<&str>) -> Option<String> {
    if let Some(id) = xdg.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    proc_sessionid
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0" && *s != "4294967295")
        .map(ToString::to_string)
}

/// Resolve the current login session ID from `$XDG_SESSION_ID` or `/proc/self/sessionid`.
pub fn resolve_session_id() -> Option<String> {
    let xdg = std::env::var("XDG_SESSION_ID").ok();
    let proc_id = std::fs::read_to_string("/proc/self/sessionid").ok();
    resolve_session_id_from(xdg.as_deref(), proc_id.as_deref())
}

fn strip_tag<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    if line == tag {
        Some("")
    } else {
        line.strip_prefix(tag)?.strip_prefix(' ')
    }
}

/// Parse a single line emitted by `polkit-agent-helper-1` on stdout.
pub fn parse_helper_line(line: &str) -> HelperLine {
    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
    if let Some(msg) = strip_tag(trimmed, "PAM_PROMPT_ECHO_OFF") {
        HelperLine::PromptEchoOff(msg.to_string())
    } else if let Some(msg) = strip_tag(trimmed, "PAM_PROMPT_ECHO_ON") {
        HelperLine::PromptEchoOn(msg.to_string())
    } else if let Some(msg) = strip_tag(trimmed, "PAM_ERROR_MSG") {
        HelperLine::ErrorMsg(msg.to_string())
    } else if let Some(msg) = strip_tag(trimmed, "PAM_TEXT_INFO") {
        HelperLine::TextInfo(msg.to_string())
    } else if trimmed == "SUCCESS" {
        HelperLine::Success
    } else if trimmed == "FAILURE" {
        HelperLine::Failure
    } else {
        HelperLine::Unknown(trimmed.to_string())
    }
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Streaming event emitted by a running `polkit-agent-helper-1` process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolkitHelperEvent {
    Prompt {
        message: String,
        echo_visible: bool,
    },
    Info(String),
    Error(String),
    /// `Err(None)` means the error message was already delivered via `Error(msg)` (do not double-shake);
    /// `Err(Some(msg))` delivers a terminal error when no `Error(msg)` preceded `FAILURE`/EOF.
    Finished(Result<(), Option<String>>),
}

/// Active streaming `polkit-agent-helper-1` child session.
pub struct PolkitHelperSession {
    session_id: u64,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child_reaper: Arc<Mutex<ChildReaper>>,
    cancelled: Arc<AtomicBool>,
    saw_progress: Arc<AtomicBool>,
}

impl PolkitHelperSession {
    /// Spawn `helper <username>`, write `cookie\n`, and stream parsed protocol events to `event_tx`.
    pub fn spawn(
        helper: &Path,
        username: &str,
        cookie: &str,
        event_tx: async_channel::Sender<(String, u64, PolkitHelperEvent)>,
    ) -> Result<Self, String> {
        let child = Command::new(helper)
            .arg(username)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", helper.display()))?;

        let mut reaper = ChildReaper::new(child);

        let Some(mut stdin) = reaper.child.stdin.take() else {
            reaper.kill_and_reap();
            return Err("polkit helper stdin unavailable".to_string());
        };
        let Some(stdout) = reaper.child.stdout.take() else {
            drop(stdin);
            reaper.kill_and_reap();
            return Err("polkit helper stdout unavailable".to_string());
        };

        if let Err(e) = stdin
            .write_all(cookie.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
        {
            drop(stdin);
            reaper.kill_and_reap();
            return Err(format!("failed writing polkit cookie: {e}"));
        }

        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let stdin = Arc::new(Mutex::new(Some(stdin)));
        let child_reaper = Arc::new(Mutex::new(reaper));
        let cancelled = Arc::new(AtomicBool::new(false));
        let saw_progress = Arc::new(AtomicBool::new(false));

        let cookie_owned = cookie.to_string();
        let stdin_thread = Arc::clone(&stdin);
        let reaper_thread = Arc::clone(&child_reaper);
        let cancelled_thread = Arc::clone(&cancelled);
        let saw_progress_thread = Arc::clone(&saw_progress);

        if let Err(e) = std::thread::Builder::new()
            .name("tema-polkit-stream".to_string())
            .spawn(move || {
                stream_helper_stdout(
                    stdout,
                    cookie_owned,
                    session_id,
                    event_tx,
                    stdin_thread,
                    reaper_thread,
                    cancelled_thread,
                    saw_progress_thread,
                );
            })
        {
            drop(stdin.lock().unwrap_or_else(|e| e.into_inner()).take());
            child_reaper
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .kill_and_reap();
            return Err(format!("failed to spawn polkit stream thread: {e}"));
        }

        Ok(Self { session_id, stdin, child_reaper, cancelled, saw_progress })
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn saw_progress(&self) -> bool {
        self.saw_progress.load(Ordering::Acquire)
    }

    /// Write a zeroized response line to the helper's stdin.
    pub fn respond(&self, password: String) -> bool {
        let pw = ZeroizePassword(password);
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let mut stdin_guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stdin) = stdin_guard.as_mut() else {
            return false;
        };
        if stdin.write_all(pw.0.as_bytes()).is_err()
            || stdin.write_all(b"\n").is_err()
            || stdin.flush().is_err()
        {
            stdin_guard.take();
            return false;
        }
        self.saw_progress.store(true, Ordering::Release);
        true
    }

    /// Strictly NON-BLOCKING (safe to call on the single-threaded D-Bus runtime even for setuid-root helpers):
    /// sets `cancelled = true`, drops `stdin`, and issues a best-effort non-blocking `child.kill()` (ignoring `EPERM`)
    /// without calling `wait()`. The reader thread performs `wait_reap()` when stdout closes / child exits.
    pub fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        drop(self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take());
        let mut reaper = self.child_reaper.lock().unwrap_or_else(|e| e.into_inner());
        if !reaper.reaped {
            let _ = reaper.child.kill();
        }
    }
}

impl Drop for PolkitHelperSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn finish_error_msg(
    emitted_error: bool,
    last_error: &mut Option<String>,
    fallback: &str,
) -> Option<String> {
    if emitted_error {
        None
    } else {
        Some(last_error.take().unwrap_or_else(|| fallback.to_string()))
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_helper_stdout(
    stdout: ChildStdout,
    cookie: String,
    session_id: u64,
    event_tx: async_channel::Sender<(String, u64, PolkitHelperEvent)>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child_reaper: Arc<Mutex<ChildReaper>>,
    cancelled: Arc<AtomicBool>,
    saw_progress: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut last_error: Option<String> = None;
    let mut emitted_error = false;

    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(e) => {
                child_reaper
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .wait_reap();
                if !cancelled.load(Ordering::Acquire) {
                    let msg = finish_error_msg(
                        emitted_error,
                        &mut last_error,
                        &format!("failed reading polkit helper output: {e}"),
                    );
                    let _ = event_tx.send_blocking((
                        cookie,
                        session_id,
                        PolkitHelperEvent::Finished(Err(msg)),
                    ));
                }
                break;
            }
        };

        if cancelled.load(Ordering::Acquire) {
            break;
        }

        if n == 0 {
            child_reaper
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .wait_reap();
            if !cancelled.load(Ordering::Acquire) {
                let msg = finish_error_msg(emitted_error, &mut last_error, "Authentication failed");
                let _ = event_tx.send_blocking((
                    cookie,
                    session_id,
                    PolkitHelperEvent::Finished(Err(msg)),
                ));
            }
            break;
        }

        match parse_helper_line(&line) {
            line @ (HelperLine::PromptEchoOff(_) | HelperLine::PromptEchoOn(_)) => {
                let (message, echo_visible) = match line {
                    HelperLine::PromptEchoOff(m) => (m, false),
                    HelperLine::PromptEchoOn(m) => (m, true),
                    _ => unreachable!(),
                };
                saw_progress.store(true, Ordering::Release);
                emitted_error = false;
                last_error = None;
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                if event_tx
                    .send_blocking((
                        cookie.clone(),
                        session_id,
                        PolkitHelperEvent::Prompt { message, echo_visible },
                    ))
                    .is_err()
                {
                    break;
                }
            }
            HelperLine::TextInfo(msg) => {
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    if event_tx
                        .send_blocking((
                            cookie.clone(),
                            session_id,
                            PolkitHelperEvent::Info(trimmed.to_string()),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            HelperLine::ErrorMsg(msg) => {
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    let trimmed = trimmed.to_string();
                    last_error = Some(trimmed.clone());
                    emitted_error = true;
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    if event_tx
                        .send_blocking((
                            cookie.clone(),
                            session_id,
                            PolkitHelperEvent::Error(trimmed),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            HelperLine::Unknown(_) => {}
            HelperLine::Success => {
                child_reaper
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .wait_reap();
                if !cancelled.load(Ordering::Acquire) {
                    let _ = event_tx.send_blocking((
                        cookie,
                        session_id,
                        PolkitHelperEvent::Finished(Ok(())),
                    ));
                }
                break;
            }
            HelperLine::Failure => {
                child_reaper
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .wait_reap();
                if !cancelled.load(Ordering::Acquire) {
                    let msg =
                        finish_error_msg(emitted_error, &mut last_error, "Authentication failed");
                    let _ = event_tx.send_blocking((
                        cookie,
                        session_id,
                        PolkitHelperEvent::Finished(Err(msg)),
                    ));
                }
                break;
            }
        }
    }

    drop(stdin.lock().unwrap_or_else(|e| e.into_inner()).take());
    child_reaper
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .wait_reap();
    drop(event_tx);
}

/// Drive `polkit-agent-helper-1 <username>` for `cookie`, zeroizing `password` before return.
pub fn run_helper_auth(
    helper: &Path,
    username: &str,
    cookie: &str,
    password: String,
) -> Result<(), String> {
    let pw = ZeroizePassword(password);

    let child = Command::new(helper)
        .arg(username)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", helper.display()))?;

    let mut reaper = ChildReaper::new(child);

    let Some(mut stdin) = reaper.child.stdin.take() else {
        reaper.kill_and_reap();
        return Err("polkit helper stdin unavailable".to_string());
    };
    let Some(stdout) = reaper.child.stdout.take() else {
        drop(stdin);
        reaper.kill_and_reap();
        return Err("polkit helper stdout unavailable".to_string());
    };

    if let Err(e) = stdin
        .write_all(cookie.as_bytes())
        .and_then(|()| stdin.write_all(b"\n"))
        .and_then(|()| stdin.flush())
    {
        drop(stdin);
        reaper.kill_and_reap();
        return Err(format!("failed writing polkit cookie: {e}"));
    }

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut last_error: Option<String> = None;

    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(e) => {
                drop(stdin);
                reaper.kill_and_reap();
                return Err(format!("failed reading polkit helper output: {e}"));
            }
        };

        if n == 0 {
            drop(stdin);
            reaper.kill_and_reap();
            return Err(last_error.unwrap_or_else(|| "Authentication failed".to_string()));
        }

        match parse_helper_line(&line) {
            HelperLine::PromptEchoOff(_) | HelperLine::PromptEchoOn(_) => {
                if let Err(e) = stdin
                    .write_all(pw.0.as_bytes())
                    .and_then(|()| stdin.write_all(b"\n"))
                    .and_then(|()| stdin.flush())
                {
                    drop(stdin);
                    reaper.kill_and_reap();
                    return Err(format!("failed writing password to polkit helper: {e}"));
                }
            }
            HelperLine::ErrorMsg(msg) => {
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    last_error = Some(trimmed.to_string());
                }
            }
            HelperLine::TextInfo(_) | HelperLine::Unknown(_) => {}
            HelperLine::Success => {
                drop(stdin);
                reaper.wait_reap();
                return Ok(());
            }
            HelperLine::Failure => {
                drop(stdin);
                reaper.wait_reap();
                return Err(last_error.unwrap_or_else(|| "Authentication failed".to_string()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn polkit_parses_helper_protocol_lines_and_redacts_password_debug() {
        assert_eq!(
            parse_helper_line("PAM_PROMPT_ECHO_OFF Password: \r\n"),
            HelperLine::PromptEchoOff("Password: ".to_string())
        );
        assert_eq!(
            parse_helper_line("PAM_PROMPT_ECHO_OFF \n"),
            HelperLine::PromptEchoOff(String::new())
        );
        assert_eq!(
            parse_helper_line("PAM_PROMPT_ECHO_OFF\n"),
            HelperLine::PromptEchoOff(String::new())
        );
        assert_eq!(
            parse_helper_line("PAM_PROMPT_ECHO_ON Code:\n"),
            HelperLine::PromptEchoOn("Code:".to_string())
        );
        assert_eq!(
            parse_helper_line("PAM_PROMPT_ECHO_ON \r\n"),
            HelperLine::PromptEchoOn(String::new())
        );
        assert_eq!(
            parse_helper_line("PAM_ERROR_MSG Incorrect password\n"),
            HelperLine::ErrorMsg("Incorrect password".to_string())
        );
        assert_eq!(
            parse_helper_line("PAM_TEXT_INFO Touch security key\n"),
            HelperLine::TextInfo("Touch security key".to_string())
        );
        assert_eq!(parse_helper_line("SUCCESS\r\n"), HelperLine::Success);
        assert_eq!(parse_helper_line("FAILURE\n"), HelperLine::Failure);
        assert_eq!(
            parse_helper_line("PAM_PROMPT_ECHO_OFF_OTHER\n"),
            HelperLine::Unknown("PAM_PROMPT_ECHO_OFF_OTHER".to_string())
        );

        let cmd = PolkitCommand::Submit {
            cookie: "cookie-123".to_string(),
            password: "super-secret-password".to_string(),
        };
        let dbg = format!("{cmd:?}");
        assert!(dbg.contains("cookie-123"));
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains("super-secret-password"));

        let cancel = PolkitCommand::Cancel { cookie: "cookie-456".to_string() };
        let cancel_dbg = format!("{cancel:?}");
        assert!(cancel_dbg.contains("Cancel"));
        assert!(cancel_dbg.contains("cookie-456"));

        let mut buf = String::from("secret-bytes");
        zeroize_string(&mut buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn polkit_resolves_session_id_with_fallbacks() {
        assert_eq!(resolve_session_id_from(Some("c2"), Some("10")), Some("c2".to_string()));
        assert_eq!(resolve_session_id_from(Some("   "), Some("10")), Some("10".to_string()));
        assert_eq!(resolve_session_id_from(None, Some("0\n")), None);
        assert_eq!(resolve_session_id_from(None, Some("4294967295\n")), None);
        assert_eq!(resolve_session_id_from(None, Some("")), None);
        assert_eq!(resolve_session_id_from(None, Some("42\n")), Some("42".to_string()));
    }

    #[test]
    fn polkit_runs_helper_protocol_success_and_failure() {
        let dir = std::env::temp_dir().join(format!("tema-polkit-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script_path = dir.join("mock-helper.sh");
        let script = r#"#!/bin/sh
IFS= read -r cookie
printf 'PAM_PROMPT_ECHO_OFF Password: \n'
IFS= read -r pw
if [ "$cookie" = "good-cookie" ] && [ "$pw" = "correct-pw" ]; then
    printf 'SUCCESS\n'
    exit 0
else
    printf 'PAM_ERROR_MSG Authentication failure\n'
    printf 'FAILURE\n'
    exit 1
fi
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let ok = run_helper_auth(&script_path, "alice", "good-cookie", "correct-pw".to_string());
        assert_eq!(ok, Ok(()));

        let err = run_helper_auth(&script_path, "alice", "good-cookie", "wrong-pw".to_string());
        assert_eq!(err, Err("Authentication failure".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn polkit_helper_session_streams_info_visible_and_secret_prompts_to_success() {
        let dir =
            std::env::temp_dir().join(format!("tema-polkit-stream-success-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script_path = dir.join("mock-stream-helper.sh");
        let script = r#"#!/bin/sh
IFS= read -r cookie
if [ "$cookie" != "stream-cookie" ]; then
    printf 'PAM_ERROR_MSG Bad cookie\nFAILURE\n'
    exit 1
fi
printf 'PAM_TEXT_INFO Touch security key\n'
printf 'PAM_PROMPT_ECHO_ON Verification code: \n'
IFS= read -r code
printf 'PAM_PROMPT_ECHO_OFF Password: \n'
IFS= read -r pw
if [ "$code" = "123456" ] && [ "$pw" = "correct-pw" ]; then
    printf 'SUCCESS\n'
    exit 0
fi
printf 'PAM_ERROR_MSG Denied\nFAILURE\n'
exit 1
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let (tx, rx) = async_channel::unbounded();
        let session =
            PolkitHelperSession::spawn(&script_path, "alice", "stream-cookie", tx).unwrap();
        let sid = session.session_id();
        assert!(sid > 0);

        assert_eq!(
            rx.recv_blocking().unwrap(),
            (
                "stream-cookie".to_string(),
                sid,
                PolkitHelperEvent::Info("Touch security key".to_string()),
            )
        );
        assert_eq!(
            rx.recv_blocking().unwrap(),
            (
                "stream-cookie".to_string(),
                sid,
                PolkitHelperEvent::Prompt {
                    message: "Verification code: ".to_string(),
                    echo_visible: true,
                },
            )
        );
        assert!(session.saw_progress());
        assert!(session.respond("123456".to_string()));

        assert_eq!(
            rx.recv_blocking().unwrap(),
            (
                "stream-cookie".to_string(),
                sid,
                PolkitHelperEvent::Prompt {
                    message: "Password: ".to_string(),
                    echo_visible: false,
                },
            )
        );
        assert!(session.respond("correct-pw".to_string()));

        assert_eq!(
            rx.recv_blocking().unwrap(),
            ("stream-cookie".to_string(), sid, PolkitHelperEvent::Finished(Ok(())))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn polkit_helper_session_cancel_kills_and_reaps_waiting_helper() {
        let dir =
            std::env::temp_dir().join(format!("tema-polkit-stream-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script_path = dir.join("mock-wait-helper.sh");
        let script = r#"#!/bin/sh
IFS= read -r _cookie
printf 'PAM_PROMPT_ECHO_OFF Password: \n'
IFS= read -r _pw
printf 'FAILURE\n'
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let (tx, rx) = async_channel::unbounded();
        let session =
            PolkitHelperSession::spawn(&script_path, "alice", "cancel-cookie", tx).unwrap();
        let sid = session.session_id();

        assert_eq!(
            rx.recv_blocking().unwrap(),
            (
                "cancel-cookie".to_string(),
                sid,
                PolkitHelperEvent::Prompt {
                    message: "Password: ".to_string(),
                    echo_visible: false,
                },
            )
        );

        session.cancel();
        // Calling cancel a second time is idempotent.
        session.cancel();

        // Reader thread exits without emitting Finished once cancelled, and reaps before dropping tx.
        assert!(rx.recv_blocking().is_err());
        assert!(!session.respond("too-late".to_string()));
        assert!(session.child_reaper.lock().unwrap().reaped);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
