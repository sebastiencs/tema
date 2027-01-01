use std::{
    ffi::{OsStr, OsString},
    io::{self, BufRead, BufReader, ErrorKind, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

use tema_shell::pinentry::{
    default_pinentry_socket_path, probe_pinentry_daemon, send_pinentry_request, AssuanSession,
    AssuanStep, PinentryBackend, PinentryReply, PinentryRequest, ASSUAN_ERR_GENERAL,
};

struct SocketPinentryBackend {
    socket_path: PathBuf,
}

impl PinentryBackend for SocketPinentryBackend {
    fn prompt(&mut self, request: &PinentryRequest) -> Result<PinentryReply, String> {
        send_pinentry_request(&self.socket_path, request)
    }
}

fn wants_tty_fallback(
    ssh_connection: Option<&OsStr>,
    ssh_tty: Option<&OsStr>,
    pinentry_user_data: Option<&OsStr>,
) -> bool {
    if ssh_connection.is_some_and(|v| !v.is_empty()) || ssh_tty.is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if let Some(data) = pinentry_user_data.and_then(|v| v.to_str()) {
        let lower = data.to_ascii_lowercase();
        if lower.contains("curses") || lower.contains("tty") || lower.contains("ssh") {
            return true;
        }
    }
    false
}

fn should_use_tema_shell(
    ssh_connection: Option<&OsStr>,
    ssh_tty: Option<&OsStr>,
    pinentry_user_data: Option<&OsStr>,
    socket_path: &Path,
) -> bool {
    if wants_tty_fallback(ssh_connection, ssh_tty, pinentry_user_data) {
        return false;
    }
    probe_pinentry_daemon(socket_path)
}

fn has_x11_display(display_env: Option<&OsStr>, args: &[OsString]) -> bool {
    if display_env.is_some_and(|v| !v.is_empty()) {
        return true;
    }
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        if s == "--" {
            break;
        }
        if s == "--display" || s == "-D" {
            if let Some(val) = iter.next() {
                let v = val.to_string_lossy();
                if !v.is_empty() && !v.starts_with('-') {
                    return true;
                }
            }
        } else if let Some(val) = s.strip_prefix("--display=") {
            if !val.is_empty() {
                return true;
            }
        } else if let Some(val) = s.strip_prefix("-D") {
            if !val.is_empty() {
                return true;
            }
        }
    }
    false
}

fn fallback_programs(has_display: bool, force_tty: bool) -> &'static [&'static str] {
    if has_display && !force_tty {
        &["pinentry-qt", "pinentry-curses", "pinentry-tty"]
    } else {
        &["pinentry-curses", "pinentry-tty"]
    }
}

fn exec_fallback(program: &str, args: &[OsString]) -> io::Error {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if program == "pinentry-qt" {
        // Ensure Qt uses X11 (xcb) rather than connecting to an inactive Wayland VT.
        cmd.env_remove("WAYLAND_DISPLAY")
            .env("QT_QPA_PLATFORM", "xcb");
    }
    cmd.exec()
}

fn is_broken_pipe(err: &io::Error) -> bool {
    err.kind() == ErrorKind::BrokenPipe
}

fn run_assuan_loop<R: BufRead, B: PinentryBackend, W: Write>(
    mut reader: R,
    backend: &mut B,
    out: &mut W,
) -> io::Result<()> {
    if let Err(err) = writeln!(out, "OK Pleased to meet you").and_then(|()| out.flush()) {
        return if is_broken_pipe(&err) { Ok(()) } else { Err(err) };
    }

    let mut session = AssuanSession::new();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let step = match session.handle_line(&line, backend, out) {
            Ok(step) => step,
            Err(err) if is_broken_pipe(&err) => break,
            Err(err) => return Err(err),
        };
        if let Err(err) = out.flush() {
            return if is_broken_pipe(&err) { Ok(()) } else { Err(err) };
        }
        if step == AssuanStep::Bye {
            break;
        }
    }

    Ok(())
}

fn main() {
    tema_shell::mem_hygiene::tune_glibc_arenas();
    let socket_path = default_pinentry_socket_path();
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let ssh_conn = std::env::var_os("SSH_CONNECTION");
    let ssh_tty = std::env::var_os("SSH_TTY");
    let user_data = std::env::var_os("PINENTRY_USER_DATA");
    if !should_use_tema_shell(
        ssh_conn.as_deref(),
        ssh_tty.as_deref(),
        user_data.as_deref(),
        &socket_path,
    ) {
        let force_tty =
            wants_tty_fallback(ssh_conn.as_deref(), ssh_tty.as_deref(), user_data.as_deref());
        let has_display = has_x11_display(std::env::var_os("DISPLAY").as_deref(), &raw_args);
        for program in fallback_programs(has_display, force_tty) {
            let _ = exec_fallback(program, &raw_args);
        }
        let mut out = io::stdout().lock();
        let _ = writeln!(
            out,
            "ERR {ASSUAN_ERR_GENERAL} No pinentry fallback available (tema-shell inactive/not running and no fallback pinentry found)"
        );
        let _ = out.flush();
        std::process::exit(1);
    }

    // Ignore SIGPIPE after fallback exec checks so gpg-agent closing the pipe
    // yields BrokenPipe instead of terminating or altering fallback child signals.
    // SAFETY: `signal` with `SIGPIPE` and `SIG_IGN` has no memory-safety preconditions.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let mut backend = SocketPinentryBackend { socket_path };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let mut out = stdout.lock();

    if let Err(err) = run_assuan_loop(reader, &mut backend, &mut out) {
        eprintln!("pinentry-tema: I/O error: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        os::unix::io::BorrowedFd,
        time::{SystemTime, UNIX_EPOCH},
    };

    use {
        nix::poll::{poll, PollFd, PollFlags, PollTimeout},
        tema_shell::pinentry::{PinentryKind, PinentryServer},
    };

    use super::*;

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

    #[test]
    fn pinentry_tema_fallback_decision_checks_vt_active_ssh_and_x11_display() {
        let dir = unique_temp_dir("pinentry-tema-fallback");
        let sock_path = dir.join("tema-shell-pinentry.sock");

        // Nonexistent socket must fall back.
        assert!(!should_use_tema_shell(None, None, None, &sock_path));

        // Live PinentryServer: returns true when VT is active, false when VT is inactive,
        // and false when SSH_CONNECTION, SSH_TTY, or PINENTRY_USER_DATA requests curses/tty.
        let server = PinentryServer::bind(sock_path.clone()).expect("bind pinentry server");

        assert!(!should_use_tema_shell(Some(OsStr::new("1.2.3.4 22")), None, None, &sock_path));
        assert!(!should_use_tema_shell(None, Some(OsStr::new("/dev/pts/1")), None, &sock_path));
        assert!(!should_use_tema_shell(None, None, Some(OsStr::new("USE_CURSES=1")), &sock_path));

        for expected_active in [true, false] {
            let probe_path = sock_path.clone();
            let handle =
                std::thread::spawn(move || should_use_tema_shell(None, None, None, &probe_path));
            for _ in 0..20 {
                let _ = server
                    .accept_request_with_active(|| expected_active)
                    .expect("accept probe");
                if handle.is_finished() {
                    break;
                }
                let borrowed = unsafe { BorrowedFd::borrow_raw(server.as_raw_fd()) };
                let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
                let _ = poll(&mut fds, PollTimeout::from(50u16));
            }
            assert_eq!(handle.join().expect("probe thread"), expected_active);
        }

        // X11 display detection prefers pinentry-qt when DISPLAY or --display/-D is present.
        assert!(!has_x11_display(None, &[]));
        assert!(!has_x11_display(Some(OsStr::new("")), &[]));
        assert!(has_x11_display(Some(OsStr::new(":0")), &[]));
        assert!(has_x11_display(None, &[OsString::from("--display"), OsString::from(":0")]));
        assert!(has_x11_display(None, &[OsString::from("--display=:0")]));
        assert!(has_x11_display(None, &[OsString::from("-D"), OsString::from(":0")]));
        assert!(has_x11_display(None, &[OsString::from("-D:0")]));
        assert!(!has_x11_display(None, &[OsString::from("--display"), OsString::from("")]));
        assert!(!has_x11_display(None, &[OsString::from("--display=")]));
        assert!(!has_x11_display(None, &[OsString::from("-D")]));
        assert!(!has_x11_display(None, &[OsString::from("-d"), OsString::from(":0")]));
        assert!(!has_x11_display(
            None,
            &[
                OsString::from("--display"),
                OsString::from("--ttyname"),
                OsString::from("/dev/pts/1")
            ]
        ));
        assert!(!has_x11_display(
            None,
            &[OsString::from("--"), OsString::from("--display"), OsString::from(":0")]
        ));
        assert_eq!(
            fallback_programs(true, false),
            &["pinentry-qt", "pinentry-curses", "pinentry-tty"]
        );
        assert_eq!(fallback_programs(true, true), &["pinentry-curses", "pinentry-tty"]);
        assert_eq!(fallback_programs(false, false), &["pinentry-curses", "pinentry-tty"]);

        drop(server);
        assert!(!should_use_tema_shell(None, None, None, &sock_path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinentry_tema_socket_backend_drives_full_assuan_getpin_transcript() {
        let dir = unique_temp_dir("pinentry-tema-transcript");
        let sock_path = dir.join("tema-shell-pinentry.sock");
        let server = PinentryServer::bind(sock_path.clone()).expect("bind pinentry server");

        let daemon = std::thread::spawn(move || {
            let mut accepted = None;
            for _ in 0..40 {
                if let Some(pair) = server.accept_request().expect("accept request") {
                    accepted = Some(pair);
                    break;
                }
                // SAFETY: `server.as_raw_fd()` remains open for the duration of this poll.
                let borrowed = unsafe { BorrowedFd::borrow_raw(server.as_raw_fd()) };
                let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
                let _ = poll(&mut fds, PollTimeout::from(50u16));
            }
            let (req, pending) = accepted.expect("daemon received pinentry request");
            assert_eq!(req.kind, PinentryKind::GetPin);
            assert_eq!(req.description, "Unlock signing key");
            assert_eq!(req.prompt, "Passphrase:");
            pending.send_reply(PinentryReply::Pin {
                passphrase: "correct-horse%battery\nstaple".to_string(),
                repeated: false,
            });
            drop(server);
        });

        let input = b"SETDESC Unlock signing key\nSETPROMPT Passphrase:\nGETPIN\nBYE\n";
        let mut backend = SocketPinentryBackend { socket_path: sock_path };
        let mut out = Vec::new();
        run_assuan_loop(Cursor::new(input.as_slice()), &mut backend, &mut out)
            .expect("assuan loop succeeds");

        daemon.join().expect("daemon thread");
        let transcript = String::from_utf8(out).expect("utf8 transcript");
        assert_eq!(
            transcript,
            "OK Pleased to meet you\n\
             OK\n\
             OK\n\
             D correct-horse%25battery%0Astaple\n\
             OK\n\
             OK closing connection\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
