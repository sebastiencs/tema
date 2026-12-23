use std::{
    fmt,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr,
    sync::atomic::{compiler_fence, Ordering},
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

/// Snapshot of the current Polkit authentication state shared with the shell UI.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PolkitState {
    pub active: Option<PolkitRequest>,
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
}
