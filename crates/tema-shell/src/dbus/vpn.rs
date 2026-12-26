use std::{
    os::fd::OwnedFd,
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

use {
    super::{update_snapshot, DbusSnapshot},
    crate::vpn::{
        mullvad,
        tailscale::{self, TailscaleError},
        TailscaleState, VpnCommand, TAILSCALE_SOCKET_PATH,
    },
};

const OPERATOR_PERMISSION_HINT: &str =
    "Tailscale operator permission required. Run: sudo tailscale set --operator=$USER";

/// Spawns a detached worker thread (`"tema-vpn-op"`) to execute a VPN command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_vpn_command(
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: VpnCommand,
) {
    if let Err(err) = thread::Builder::new()
        .name("tema-vpn-op".to_string())
        .spawn(move || {
            execute_vpn_command(
                Path::new(TAILSCALE_SOCKET_PATH),
                &snapshot,
                wakeup_write_fd.as_deref(),
                cmd,
            );
        })
    {
        log::warn!("failed to spawn tema-vpn-op thread: {err}");
    }
}

pub(super) fn execute_vpn_command(
    socket_path: &Path,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: VpnCommand,
) {
    match cmd {
        VpnCommand::RefreshAll => {
            refresh_tailscale(socket_path, snapshot, wakeup_write_fd);
            refresh_mullvad(snapshot, wakeup_write_fd);
        }
        VpnCommand::TailscaleSetRunning(running) => {
            let res = tailscale::set_want_running(socket_path, running);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleLoginInteractive => {
            let res = tailscale::login_interactive(socket_path);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::MullvadConnect => {
            let res = mullvad::connect();
            handle_mullvad_mutation(snapshot, wakeup_write_fd, res);
        }
        VpnCommand::MullvadDisconnect => {
            let res = mullvad::disconnect();
            handle_mullvad_mutation(snapshot, wakeup_write_fd, res);
        }
        VpnCommand::MullvadSetCountry(code) => {
            let res = mullvad::set_country(&code);
            handle_mullvad_mutation(snapshot, wakeup_write_fd, res);
        }
        VpnCommand::MullvadSetLockdown(enabled) => {
            let res = mullvad::set_lockdown(enabled);
            handle_mullvad_mutation(snapshot, wakeup_write_fd, res);
        }
        VpnCommand::MullvadSetQuantum(mode) => {
            let res = mullvad::set_quantum(mode);
            handle_mullvad_mutation(snapshot, wakeup_write_fd, res);
        }
    }
}

fn set_tailscale_unavailable(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let next = TailscaleState::default();
        if snap.vpn.tailscale != next {
            snap.vpn.tailscale = next;
            true
        } else {
            false
        }
    });
}

fn set_tailscale_permission_denied(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let prev = snap.vpn.tailscale.clone();
        snap.vpn.tailscale.available = true;
        snap.vpn.tailscale.operator_required = true;
        snap.vpn.tailscale.last_error = Some(OPERATOR_PERMISSION_HINT.to_string());
        snap.vpn.tailscale != prev
    });
}

fn refresh_tailscale(
    socket_path: &Path,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    match tailscale::fetch_state(socket_path) {
        Ok(ts) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.vpn.tailscale != ts {
                    snap.vpn.tailscale = ts;
                    true
                } else {
                    false
                }
            });
        }
        Err(TailscaleError::Unavailable(err)) => {
            log::debug!("tailscaled unavailable: {err}");
            set_tailscale_unavailable(snapshot, wakeup_write_fd);
        }
        Err(TailscaleError::PermissionDenied(err)) => {
            log::debug!("tailscale operator permission denied during refresh: {err}");
            set_tailscale_permission_denied(snapshot, wakeup_write_fd);
        }
        Err(err) => {
            log::debug!("tailscale refresh failed: {err}");
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let prev = snap.vpn.tailscale.clone();
                snap.vpn.tailscale.available = true;
                snap.vpn.tailscale.last_error = Some(err.to_string());
                snap.vpn.tailscale != prev
            });
        }
    }
}

fn handle_tailscale_mutation(
    socket_path: &Path,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    result: Result<(), TailscaleError>,
) {
    match result {
        Ok(()) => refresh_tailscale(socket_path, snapshot, wakeup_write_fd),
        Err(TailscaleError::PermissionDenied(err)) => {
            log::debug!("tailscale operator permission denied: {err}");
            set_tailscale_permission_denied(snapshot, wakeup_write_fd);
        }
        Err(TailscaleError::Unavailable(err)) => {
            log::debug!("tailscaled unavailable during command: {err}");
            set_tailscale_unavailable(snapshot, wakeup_write_fd);
        }
        Err(err) => {
            log::debug!("tailscale command failed: {err}");
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let prev = snap.vpn.tailscale.clone();
                snap.vpn.tailscale.last_error = Some(err.to_string());
                snap.vpn.tailscale != prev
            });
        }
    }
}

fn refresh_mullvad(snapshot: &Arc<Mutex<DbusSnapshot>>, wakeup_write_fd: Option<&OwnedFd>) {
    let next = mullvad::fetch_state();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.vpn.mullvad != next {
            snap.vpn.mullvad = next;
            true
        } else {
            false
        }
    });
}

fn handle_mullvad_mutation(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    result: Result<(), String>,
) {
    match result {
        Ok(()) => refresh_mullvad(snapshot, wakeup_write_fd),
        Err(err) => {
            log::debug!("mullvad command failed: {err}");
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let prev = snap.vpn.mullvad.clone();
                snap.vpn.mullvad.last_error = Some(err);
                snap.vpn.mullvad != prev
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{dbus::create_wakeup_pipe, vpn::TailscaleBackendState},
        std::{
            io::{Read, Write},
            os::unix::net::UnixListener,
            time::{Duration, SystemTime, UNIX_EPOCH},
        },
    };

    fn temp_socket_path(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!("tema-dbus-vpn-{label}-{}-{nanos}.sock", std::process::id()))
    }

    fn drain_fd(fd: &OwnedFd) -> usize {
        use std::os::fd::AsRawFd;
        let mut buf = [0u8; 64];
        let mut total = 0;
        loop {
            let rc = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                total += rc as usize;
            } else {
                break;
            }
        }
        total
    }

    fn spawn_mock_localapi(
        sock_path: &Path,
        responses: Vec<(&'static str, &'static str)>,
    ) -> thread::JoinHandle<()> {
        let _ = std::fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path).expect("bind mock tailscaled socket");
        thread::spawn(move || {
            for (status_line, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept client");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        })
    }

    #[test]
    fn refresh_against_missing_socket_marks_tailscale_unavailable_without_error() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.vpn.tailscale.available = true;
            snap.vpn.tailscale.backend_state = TailscaleBackendState::Running;
            snap.vpn.tailscale.last_error = Some("stale error".to_string());
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let missing = temp_socket_path("missing");
        let _ = std::fs::remove_file(&missing);

        execute_vpn_command(&missing, &snapshot, Some(&write_fd), VpnCommand::RefreshAll);

        let snap = snapshot.lock().unwrap();
        assert!(!snap.vpn.tailscale.available);
        assert_eq!(snap.vpn.tailscale.last_error, None);
        assert_eq!(snap.vpn.tailscale, TailscaleState::default());
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn set_running_ok_refreshes_and_403_sets_operator_required_hint() {
        let sock = temp_socket_path("ops");
        let status_json = r#"{"BackendState":"Running","Self":{"HostName":"workstation","DNSName":"workstation.tail.ts.net.","TailscaleIPs":["100.64.0.1"]}}"#;
        let prefs_json = r#"{"WantRunning":true}"#;
        let server = spawn_mock_localapi(
            &sock,
            vec![
                ("200 OK", "{}"),
                ("200 OK", status_json),
                ("200 OK", prefs_json),
                ("403 Forbidden", "Access denied"),
            ],
        );

        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        execute_vpn_command(
            &sock,
            &snapshot,
            Some(&write_fd),
            VpnCommand::TailscaleSetRunning(true),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.vpn.tailscale.available);
            assert_eq!(snap.vpn.tailscale.backend_state, TailscaleBackendState::Running);
            assert!(snap.vpn.tailscale.want_running);
            assert_eq!(snap.vpn.tailscale.self_ipv4.as_deref(), Some("100.64.0.1"));
            assert!(!snap.vpn.tailscale.operator_required);
            assert_eq!(snap.vpn.tailscale.last_error, None);
        }
        assert!(drain_fd(&read_fd) > 0);

        execute_vpn_command(
            &sock,
            &snapshot,
            Some(&write_fd),
            VpnCommand::TailscaleLoginInteractive,
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.vpn.tailscale.available);
            assert!(snap.vpn.tailscale.operator_required);
            assert!(snap
                .vpn
                .tailscale
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("sudo tailscale set --operator=$USER")));
        }
        assert!(drain_fd(&read_fd) > 0);

        server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn mullvad_mutation_error_sets_last_error_and_wakes_pipe() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.vpn.mullvad.installed = true;
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        handle_mullvad_mutation(
            &snapshot,
            Some(&write_fd),
            Err("mullvad daemon unreachable".to_string()),
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.vpn.mullvad.installed);
        assert_eq!(snap.vpn.mullvad.last_error.as_deref(), Some("mullvad daemon unreachable"));
        assert!(drain_fd(&read_fd) > 0);
    }
}
