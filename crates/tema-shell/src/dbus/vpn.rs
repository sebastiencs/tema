use std::{
    os::fd::OwnedFd,
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

use {
    super::{update_snapshot, DbusSnapshot},
    crate::{
        network::VpnBusyOp,
        vpn::{
            mullvad,
            tailscale::{self, TailscaleError},
            warp, TailscaleState, VpnCommand, TAILSCALE_SOCKET_PATH,
        },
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
            refresh_warp(snapshot, wakeup_write_fd);
        }
        VpnCommand::TailscaleSetRunning(running) => {
            let op = if running { VpnBusyOp::Connecting } else { VpnBusyOp::Disconnecting };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let prev = snap.vpn.tailscale.busy_op;
                let prev_err = snap.vpn.tailscale.last_error.clone();
                snap.vpn.tailscale.busy_op = Some(op);
                snap.vpn.tailscale.last_error = None;
                snap.vpn.tailscale.busy_op != prev || snap.vpn.tailscale.last_error != prev_err
            });
            let res = tailscale::set_want_running(socket_path, running);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleLoginInteractive => {
            let res = tailscale::login_interactive(socket_path);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleSetExitNode(exit_node_id) => {
            let res = tailscale::set_exit_node(socket_path, exit_node_id.as_deref());
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleSetExitNodeAllowLan(allow) => {
            let res = tailscale::set_exit_node_allow_lan(socket_path, allow);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleSetCorpDns(enabled) => {
            let res = tailscale::set_corp_dns(socket_path, enabled);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleSetRouteAll(enabled) => {
            let res = tailscale::set_route_all(socket_path, enabled);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleSetShieldsUp(enabled) => {
            let res = tailscale::set_shields_up(socket_path, enabled);
            handle_tailscale_mutation(socket_path, snapshot, wakeup_write_fd, res);
        }
        VpnCommand::TailscaleSwitchProfile(profile_id) => {
            let res = tailscale::switch_profile(socket_path, &profile_id);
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
        VpnCommand::WarpConnect => {
            let res = warp::connect();
            handle_warp_mutation(snapshot, wakeup_write_fd, res);
        }
        VpnCommand::WarpDisconnect => {
            let res = warp::disconnect();
            handle_warp_mutation(snapshot, wakeup_write_fd, res);
        }
        VpnCommand::WarpSetMode(mode) => {
            let res = warp::set_mode(mode);
            handle_warp_mutation(snapshot, wakeup_write_fd, res);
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
        snap.vpn.tailscale.busy_op = None;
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
                snap.vpn.tailscale.busy_op = None;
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
                snap.vpn.tailscale.busy_op = None;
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

fn refresh_warp(snapshot: &Arc<Mutex<DbusSnapshot>>, wakeup_write_fd: Option<&OwnedFd>) {
    let next = warp::fetch_state();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.vpn.warp != next {
            snap.vpn.warp = next;
            true
        } else {
            false
        }
    });
}

fn handle_warp_mutation(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    result: Result<(), String>,
) {
    match result {
        Ok(()) => refresh_warp(snapshot, wakeup_write_fd),
        Err(err) => {
            log::debug!("warp command failed: {err}");
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let prev = snap.vpn.warp.clone();
                snap.vpn.warp.last_error = Some(err);
                snap.vpn.warp != prev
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
        expected_requests: usize,
        responder: impl Fn(&str, &str) -> (&'static str, &'static str) + Send + 'static,
    ) -> thread::JoinHandle<()> {
        let _ = std::fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path).expect("bind mock tailscaled socket");
        thread::spawn(move || {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().expect("accept client");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).expect("read request");
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let req_line = req.lines().next().unwrap_or("");
                let mut parts = req_line.split_ascii_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let (status_line, body) = responder(method, path);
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
        let profiles_json =
            r#"[{"ID":"prof-1","Name":"work","UserProfile":{"LoginName":"alice@example.com"}}]"#;
        let current_json = r#"{"ID":"prof-1"}"#;
        let server = spawn_mock_localapi(&sock, 6, move |method, path| match (method, path) {
            ("PATCH", "/localapi/v0/prefs") => ("200 OK", "{}"),
            ("GET", "/localapi/v0/status") => ("200 OK", status_json),
            ("GET", "/localapi/v0/prefs") => ("200 OK", prefs_json),
            ("GET", "/localapi/v0/profiles/") => ("200 OK", profiles_json),
            ("GET", "/localapi/v0/profiles/current") => ("200 OK", current_json),
            ("POST", "/localapi/v0/login-interactive") => ("403 Forbidden", "Access denied"),
            other => panic!("unexpected mock LocalAPI request: {other:?}"),
        });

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
            assert_eq!(snap.vpn.tailscale.profiles.len(), 1);
            assert_eq!(snap.vpn.tailscale.current_profile_id.as_deref(), Some("prof-1"));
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
    fn advanced_tailscale_commands_dispatch_and_refresh() {
        let sock = temp_socket_path("adv-ops");
        let status_json = r#"{"BackendState":"Running","Self":{"HostName":"workstation","DNSName":"workstation.tail.ts.net.","TailscaleIPs":["100.64.0.1"]}}"#;
        let prefs_json = r#"{"WantRunning":true,"ExitNodeID":"nExit1","ExitNodeAllowLANAccess":true,"CorpDNS":true,"RouteAll":true,"ShieldsUp":true}"#;
        let profiles_json = r#"[{"ID":"prof-2","Name":"personal","UserProfile":{"LoginName":"alice@example.org"}}]"#;
        let current_json = r#"{"ID":"prof-2"}"#;

        // 6 commands * (1 mutation + 4 refresh GETs) = 30 requests
        let server = spawn_mock_localapi(&sock, 30, move |method, path| match (method, path) {
            ("PATCH", "/localapi/v0/prefs") => ("200 OK", "{}"),
            ("POST", "/localapi/v0/profiles/prof-2") => ("200 OK", "{}"),
            ("GET", "/localapi/v0/status") => ("200 OK", status_json),
            ("GET", "/localapi/v0/prefs") => ("200 OK", prefs_json),
            ("GET", "/localapi/v0/profiles/") => ("200 OK", profiles_json),
            ("GET", "/localapi/v0/profiles/current") => ("200 OK", current_json),
            other => panic!("unexpected mock LocalAPI request: {other:?}"),
        });

        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        for cmd in [
            VpnCommand::TailscaleSetExitNode(Some("nExit1".to_string())),
            VpnCommand::TailscaleSetExitNodeAllowLan(true),
            VpnCommand::TailscaleSetCorpDns(true),
            VpnCommand::TailscaleSetRouteAll(true),
            VpnCommand::TailscaleSetShieldsUp(true),
            VpnCommand::TailscaleSwitchProfile("prof-2".to_string()),
        ] {
            execute_vpn_command(&sock, &snapshot, Some(&write_fd), cmd);
        }

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.vpn.tailscale.exit_node_id.as_deref(), Some("nExit1"));
        assert!(snap.vpn.tailscale.exit_node_allow_lan);
        assert!(snap.vpn.tailscale.corp_dns);
        assert!(snap.vpn.tailscale.route_all);
        assert!(snap.vpn.tailscale.shields_up);
        assert_eq!(snap.vpn.tailscale.current_profile_id.as_deref(), Some("prof-2"));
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

    #[test]
    fn warp_mutation_error_sets_last_error_and_wakes_ui() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.vpn.warp.installed = true;
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        handle_warp_mutation(
            &snapshot,
            Some(&write_fd),
            Err("warp-cli mode failed: daemon unavailable".to_string()),
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.vpn.warp.installed);
        assert_eq!(
            snap.vpn.warp.last_error.as_deref(),
            Some("warp-cli mode failed: daemon unavailable")
        );
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn tailscale_busy_op_clears_on_error_paths() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let sock = temp_socket_path("busy-err");

        {
            let mut snap = snapshot.lock().unwrap();
            snap.vpn.tailscale.busy_op = Some(VpnBusyOp::Connecting);
        }
        handle_tailscale_mutation(
            &sock,
            &snapshot,
            Some(&write_fd),
            Err(TailscaleError::Parse("bad json".to_string())),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.vpn.tailscale.busy_op, None);
            assert!(snap
                .vpn
                .tailscale
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("bad json")));
        }
        assert!(drain_fd(&read_fd) > 0);

        {
            let mut snap = snapshot.lock().unwrap();
            snap.vpn.tailscale.busy_op = Some(VpnBusyOp::Disconnecting);
            snap.vpn.tailscale.last_error = None;
        }
        set_tailscale_permission_denied(&snapshot, Some(&write_fd));
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.vpn.tailscale.busy_op, None);
            assert!(snap.vpn.tailscale.operator_required);
        }
        assert!(drain_fd(&read_fd) > 0);
    }
}
