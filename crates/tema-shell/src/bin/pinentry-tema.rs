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

fn should_use_tema_shell(wayland_display: Option<&OsStr>, socket_path: &Path) -> bool {
    wayland_display.is_some_and(|v| !v.is_empty()) && probe_pinentry_daemon(socket_path)
}

fn exec_fallback(program: &str, args: &[OsString]) -> io::Error {
    Command::new(program).args(args).exec()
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
    let socket_path = default_pinentry_socket_path();
    if !should_use_tema_shell(std::env::var_os("WAYLAND_DISPLAY").as_deref(), &socket_path) {
        let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
        let _curses_err = exec_fallback("pinentry-curses", &raw_args);
        let _tty_err = exec_fallback("pinentry-tty", &raw_args);
        let mut out = io::stdout().lock();
        let _ = writeln!(
            out,
            "ERR {ASSUAN_ERR_GENERAL} No pinentry fallback available (tema-shell not running and pinentry-curses/pinentry-tty not found)"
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
    fn pinentry_tema_fallback_decision_requires_wayland_and_reachable_socket() {
        let dir = unique_temp_dir("pinentry-tema-fallback");
        let sock_path = dir.join("tema-shell-pinentry.sock");

        // Missing or empty WAYLAND_DISPLAY must fall back even before probing.
        assert!(!should_use_tema_shell(None, &sock_path));
        assert!(!should_use_tema_shell(Some(OsStr::new("")), &sock_path));

        // Non-empty WAYLAND_DISPLAY with nonexistent socket must fall back.
        assert!(!should_use_tema_shell(Some(OsStr::new("wayland-1")), &sock_path));

        // Live PinentryServer + non-empty WAYLAND_DISPLAY uses tema-shell.
        let server = PinentryServer::bind(sock_path.clone()).expect("bind pinentry server");
        assert!(!should_use_tema_shell(None, &sock_path));
        assert!(!should_use_tema_shell(Some(OsStr::new("")), &sock_path));
        assert!(should_use_tema_shell(Some(OsStr::new("wayland-1")), &sock_path));

        drop(server);
        assert!(!should_use_tema_shell(Some(OsStr::new("wayland-1")), &sock_path));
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
