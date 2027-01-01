use std::{
    os::fd::OwnedFd,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
};

use {
    super::{update_snapshot, SharedDbusSnapshot},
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

struct VpnCoordinator {
    tailscale_lock: Mutex<()>,
    mullvad_lock: Mutex<()>,
    warp_lock: Mutex<()>,
    tailscale_gen: AtomicU64,
    mullvad_gen: AtomicU64,
    warp_gen: AtomicU64,
}

impl VpnCoordinator {
    const fn new() -> Self {
        Self {
            tailscale_lock: Mutex::new(()),
            mullvad_lock: Mutex::new(()),
            warp_lock: Mutex::new(()),
            tailscale_gen: AtomicU64::new(0),
            mullvad_gen: AtomicU64::new(0),
            warp_gen: AtomicU64::new(0),
        }
    }
}

static VPN_COORD: VpnCoordinator = VpnCoordinator::new();

fn clear_backend_error(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: &VpnCommand,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| match cmd {
        VpnCommand::ClearTailscaleError => {
            if snap.vpn.tailscale.last_error.is_none() {
                return false;
            }
            snap.vpn_mut().tailscale.last_error = None;
            true
        }
        VpnCommand::ClearMullvadError => {
            if snap.vpn.mullvad.last_error.is_none() {
                return false;
            }
            snap.vpn_mut().mullvad.last_error = None;
            true
        }
        VpnCommand::ClearWarpError => {
            if snap.vpn.warp.last_error.is_none() {
                return false;
            }
            snap.vpn_mut().warp.last_error = None;
            true
        }
        _ => false,
    });
}

fn prepare_backend_command(
    coord: &VpnCoordinator,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: &VpnCommand,
) -> u64 {
    match cmd {
        VpnCommand::RefreshTailscale => coord.tailscale_gen.load(Ordering::Acquire),
        VpnCommand::RefreshMullvad => coord.mullvad_gen.load(Ordering::Acquire),
        VpnCommand::RefreshWarp => coord.warp_gen.load(Ordering::Acquire),
        VpnCommand::TailscaleSetRunning(running) => {
            let expected_gen = coord.tailscale_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let op = if *running { VpnBusyOp::Connecting } else { VpnBusyOp::Disconnecting };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.vpn.tailscale.busy_op == Some(op) && snap.vpn.tailscale.last_error.is_none()
                {
                    return false;
                }
                let ts = &mut snap.vpn_mut().tailscale;
                ts.busy_op = Some(op);
                ts.last_error = None;
                true
            });
            expected_gen
        }
        VpnCommand::TailscaleLoginInteractive
        | VpnCommand::TailscaleSetExitNode(_)
        | VpnCommand::TailscaleSetExitNodeAllowLan(_)
        | VpnCommand::TailscaleSetCorpDns(_)
        | VpnCommand::TailscaleSetRouteAll(_)
        | VpnCommand::TailscaleSetShieldsUp(_)
        | VpnCommand::TailscaleSwitchProfile(_) => {
            coord.tailscale_gen.fetch_add(1, Ordering::AcqRel) + 1
        }
        VpnCommand::MullvadConnect | VpnCommand::MullvadDisconnect => {
            let expected_gen = coord.mullvad_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let op = if matches!(cmd, VpnCommand::MullvadConnect) {
                VpnBusyOp::Connecting
            } else {
                VpnBusyOp::Disconnecting
            };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.vpn.mullvad.busy_op == Some(op) && snap.vpn.mullvad.last_error.is_none() {
                    return false;
                }
                let mv = &mut snap.vpn_mut().mullvad;
                mv.busy_op = Some(op);
                mv.last_error = None;
                true
            });
            expected_gen
        }
        VpnCommand::MullvadSetCountry(_)
        | VpnCommand::MullvadSetLockdown(_)
        | VpnCommand::MullvadSetQuantum(_) => coord.mullvad_gen.fetch_add(1, Ordering::AcqRel) + 1,
        VpnCommand::WarpConnect | VpnCommand::WarpDisconnect => {
            let expected_gen = coord.warp_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let op = if matches!(cmd, VpnCommand::WarpConnect) {
                VpnBusyOp::Connecting
            } else {
                VpnBusyOp::Disconnecting
            };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.vpn.warp.busy_op == Some(op) && snap.vpn.warp.last_error.is_none() {
                    return false;
                }
                let wp = &mut snap.vpn_mut().warp;
                wp.busy_op = Some(op);
                wp.last_error = None;
                true
            });
            expected_gen
        }
        VpnCommand::WarpSetMode(_) => coord.warp_gen.fetch_add(1, Ordering::AcqRel) + 1,
        VpnCommand::RefreshAll
        | VpnCommand::ClearTailscaleError
        | VpnCommand::ClearMullvadError
        | VpnCommand::ClearWarpError => 0,
    }
}

fn record_spawn_error(
    coord: &VpnCoordinator,
    expected_gen: u64,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: &VpnCommand,
    err: std::io::Error,
) {
    let msg = format!("failed to spawn VPN worker: {err}");
    update_snapshot(snapshot, wakeup_write_fd, |snap| match cmd {
        VpnCommand::RefreshTailscale
        | VpnCommand::TailscaleSetRunning(_)
        | VpnCommand::TailscaleLoginInteractive
        | VpnCommand::TailscaleSetExitNode(_)
        | VpnCommand::TailscaleSetExitNodeAllowLan(_)
        | VpnCommand::TailscaleSetCorpDns(_)
        | VpnCommand::TailscaleSetRouteAll(_)
        | VpnCommand::TailscaleSetShieldsUp(_)
        | VpnCommand::TailscaleSwitchProfile(_) => {
            if coord.tailscale_gen.load(Ordering::Acquire) != expected_gen {
                return false;
            }
            if snap.vpn.tailscale.busy_op.is_none()
                && snap.vpn.tailscale.last_error.as_deref() == Some(msg.as_str())
            {
                return false;
            }
            let ts = &mut snap.vpn_mut().tailscale;
            ts.busy_op = None;
            ts.last_error = Some(msg.clone());
            true
        }
        VpnCommand::RefreshMullvad
        | VpnCommand::MullvadConnect
        | VpnCommand::MullvadDisconnect
        | VpnCommand::MullvadSetCountry(_)
        | VpnCommand::MullvadSetLockdown(_)
        | VpnCommand::MullvadSetQuantum(_) => {
            if coord.mullvad_gen.load(Ordering::Acquire) != expected_gen {
                return false;
            }
            if snap.vpn.mullvad.busy_op.is_none()
                && snap.vpn.mullvad.last_error.as_deref() == Some(msg.as_str())
            {
                return false;
            }
            let mv = &mut snap.vpn_mut().mullvad;
            mv.busy_op = None;
            mv.last_error = Some(msg.clone());
            true
        }
        VpnCommand::RefreshWarp
        | VpnCommand::WarpConnect
        | VpnCommand::WarpDisconnect
        | VpnCommand::WarpSetMode(_) => {
            if coord.warp_gen.load(Ordering::Acquire) != expected_gen {
                return false;
            }
            if snap.vpn.warp.busy_op.is_none()
                && snap.vpn.warp.last_error.as_deref() == Some(msg.as_str())
            {
                return false;
            }
            let wp = &mut snap.vpn_mut().warp;
            wp.busy_op = None;
            wp.last_error = Some(msg.clone());
            true
        }
        VpnCommand::RefreshAll
        | VpnCommand::ClearTailscaleError
        | VpnCommand::ClearMullvadError
        | VpnCommand::ClearWarpError => false,
    });
}

fn spawn_single_backend_command(
    snapshot: SharedDbusSnapshot,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: VpnCommand,
) {
    let expected_gen =
        prepare_backend_command(&VPN_COORD, &snapshot, wakeup_write_fd.as_deref(), &cmd);
    let snap_bg = Arc::clone(&snapshot);
    let wake_bg = wakeup_write_fd.clone();
    let cmd_bg = cmd.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-vpn-op".to_string())
        .spawn(move || {
            execute_backend_command(
                &VPN_COORD,
                expected_gen,
                Path::new(TAILSCALE_SOCKET_PATH),
                &snap_bg,
                wake_bg.as_deref(),
                cmd_bg,
            );
        })
    {
        log::warn!("failed to spawn tema-vpn-op thread: {err}");
        record_spawn_error(
            &VPN_COORD,
            expected_gen,
            &snapshot,
            wakeup_write_fd.as_deref(),
            &cmd,
            err,
        );
    }
}

/// Spawns detached per-backend worker threads (`"tema-vpn-op"`) to execute a VPN command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_vpn_command(
    snapshot: SharedDbusSnapshot,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: VpnCommand,
) {
    match cmd {
        VpnCommand::ClearTailscaleError
        | VpnCommand::ClearMullvadError
        | VpnCommand::ClearWarpError => {
            clear_backend_error(&snapshot, wakeup_write_fd.as_deref(), &cmd);
        }
        VpnCommand::RefreshAll => {
            for sub in
                [VpnCommand::RefreshTailscale, VpnCommand::RefreshMullvad, VpnCommand::RefreshWarp]
            {
                spawn_single_backend_command(Arc::clone(&snapshot), wakeup_write_fd.clone(), sub);
            }
        }
        other => spawn_single_backend_command(snapshot, wakeup_write_fd, other),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn execute_vpn_command(
    socket_path: &Path,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: VpnCommand,
) {
    let coord = VpnCoordinator::new();
    match cmd {
        VpnCommand::ClearTailscaleError
        | VpnCommand::ClearMullvadError
        | VpnCommand::ClearWarpError => {
            clear_backend_error(snapshot, wakeup_write_fd, &cmd);
        }
        VpnCommand::RefreshAll => {
            for sub in
                [VpnCommand::RefreshTailscale, VpnCommand::RefreshMullvad, VpnCommand::RefreshWarp]
            {
                let expected_gen = prepare_backend_command(&coord, snapshot, wakeup_write_fd, &sub);
                execute_backend_command(
                    &coord,
                    expected_gen,
                    socket_path,
                    snapshot,
                    wakeup_write_fd,
                    sub,
                );
            }
        }
        other => {
            let expected_gen = prepare_backend_command(&coord, snapshot, wakeup_write_fd, &other);
            execute_backend_command(
                &coord,
                expected_gen,
                socket_path,
                snapshot,
                wakeup_write_fd,
                other,
            );
        }
    }
}

fn execute_backend_command(
    coord: &VpnCoordinator,
    expected_gen: u64,
    socket_path: &Path,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: VpnCommand,
) {
    match cmd {
        VpnCommand::ClearTailscaleError
        | VpnCommand::ClearMullvadError
        | VpnCommand::ClearWarpError => {
            clear_backend_error(snapshot, wakeup_write_fd, &cmd);
        }
        VpnCommand::RefreshAll => {
            for sub in
                [VpnCommand::RefreshTailscale, VpnCommand::RefreshMullvad, VpnCommand::RefreshWarp]
            {
                let sub_gen = match sub {
                    VpnCommand::RefreshTailscale => coord.tailscale_gen.load(Ordering::Acquire),
                    VpnCommand::RefreshMullvad => coord.mullvad_gen.load(Ordering::Acquire),
                    VpnCommand::RefreshWarp => coord.warp_gen.load(Ordering::Acquire),
                    _ => 0,
                };
                execute_backend_command(
                    coord,
                    sub_gen,
                    socket_path,
                    snapshot,
                    wakeup_write_fd,
                    sub,
                );
            }
        }
        VpnCommand::RefreshTailscale
        | VpnCommand::TailscaleSetRunning(_)
        | VpnCommand::TailscaleLoginInteractive
        | VpnCommand::TailscaleSetExitNode(_)
        | VpnCommand::TailscaleSetExitNodeAllowLan(_)
        | VpnCommand::TailscaleSetCorpDns(_)
        | VpnCommand::TailscaleSetRouteAll(_)
        | VpnCommand::TailscaleSetShieldsUp(_)
        | VpnCommand::TailscaleSwitchProfile(_) => {
            let _guard = coord
                .tailscale_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if coord.tailscale_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            match cmd {
                VpnCommand::RefreshTailscale => {
                    refresh_tailscale(socket_path, snapshot, wakeup_write_fd, coord, expected_gen);
                }
                VpnCommand::TailscaleSetRunning(running) => {
                    let res = tailscale::set_want_running(socket_path, running);
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                VpnCommand::TailscaleLoginInteractive => {
                    let res = tailscale::login_interactive(socket_path);
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                VpnCommand::TailscaleSetExitNode(exit_node_id) => {
                    let res = tailscale::set_exit_node(socket_path, exit_node_id.as_deref());
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                VpnCommand::TailscaleSetExitNodeAllowLan(allow) => {
                    let res = tailscale::set_exit_node_allow_lan(socket_path, allow);
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                VpnCommand::TailscaleSetCorpDns(enabled) => {
                    let res = tailscale::set_corp_dns(socket_path, enabled);
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                VpnCommand::TailscaleSetRouteAll(enabled) => {
                    let res = tailscale::set_route_all(socket_path, enabled);
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                VpnCommand::TailscaleSetShieldsUp(enabled) => {
                    let res = tailscale::set_shields_up(socket_path, enabled);
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                VpnCommand::TailscaleSwitchProfile(profile_id) => {
                    let res = tailscale::switch_profile(socket_path, &profile_id);
                    handle_tailscale_mutation(
                        socket_path,
                        snapshot,
                        wakeup_write_fd,
                        res,
                        coord,
                        expected_gen,
                    );
                }
                _ => unreachable!(),
            }
        }
        VpnCommand::RefreshMullvad
        | VpnCommand::MullvadConnect
        | VpnCommand::MullvadDisconnect
        | VpnCommand::MullvadSetCountry(_)
        | VpnCommand::MullvadSetLockdown(_)
        | VpnCommand::MullvadSetQuantum(_) => {
            let _guard = coord.mullvad_lock.lock().unwrap_or_else(|p| p.into_inner());
            if coord.mullvad_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            match cmd {
                VpnCommand::RefreshMullvad => {
                    refresh_mullvad(snapshot, wakeup_write_fd, coord, expected_gen);
                }
                VpnCommand::MullvadConnect => {
                    let res = mullvad::connect();
                    handle_mullvad_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                VpnCommand::MullvadDisconnect => {
                    let res = mullvad::disconnect();
                    handle_mullvad_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                VpnCommand::MullvadSetCountry(code) => {
                    let res = mullvad::set_country(&code);
                    handle_mullvad_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                VpnCommand::MullvadSetLockdown(enabled) => {
                    let res = mullvad::set_lockdown(enabled);
                    handle_mullvad_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                VpnCommand::MullvadSetQuantum(mode) => {
                    let res = mullvad::set_quantum(mode);
                    handle_mullvad_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                _ => unreachable!(),
            }
        }
        VpnCommand::RefreshWarp
        | VpnCommand::WarpConnect
        | VpnCommand::WarpDisconnect
        | VpnCommand::WarpSetMode(_) => {
            let _guard = coord.warp_lock.lock().unwrap_or_else(|p| p.into_inner());
            if coord.warp_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            match cmd {
                VpnCommand::RefreshWarp => {
                    refresh_warp(snapshot, wakeup_write_fd, coord, expected_gen);
                }
                VpnCommand::WarpConnect => {
                    let res = warp::connect();
                    handle_warp_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                VpnCommand::WarpDisconnect => {
                    let res = warp::disconnect();
                    handle_warp_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                VpnCommand::WarpSetMode(mode) => {
                    let res = warp::set_mode(mode);
                    handle_warp_mutation(snapshot, wakeup_write_fd, res, coord, expected_gen);
                }
                _ => unreachable!(),
            }
        }
    }
}

fn set_tailscale_unavailable(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if coord.tailscale_gen.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        let next = TailscaleState::default();
        if snap.vpn.tailscale != next {
            snap.vpn_mut().tailscale = next;
            true
        } else {
            false
        }
    });
}

fn set_tailscale_permission_denied(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if coord.tailscale_gen.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        if snap.vpn.tailscale.available
            && snap.vpn.tailscale.operator_required
            && snap.vpn.tailscale.busy_op.is_none()
            && snap.vpn.tailscale.last_error.as_deref() == Some(OPERATOR_PERMISSION_HINT)
        {
            return false;
        }
        let ts = &mut snap.vpn_mut().tailscale;
        ts.available = true;
        ts.operator_required = true;
        ts.busy_op = None;
        ts.last_error = Some(OPERATOR_PERMISSION_HINT.to_string());
        true
    });
}

fn refresh_tailscale(
    socket_path: &Path,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    match tailscale::fetch_state(socket_path) {
        Ok(ts) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if coord.tailscale_gen.load(Ordering::Acquire) != expected_gen {
                    return false;
                }
                if snap.vpn.tailscale != ts {
                    snap.vpn_mut().tailscale = ts;
                    true
                } else {
                    false
                }
            });
        }
        Err(TailscaleError::Unavailable(err)) => {
            log::debug!("tailscaled unavailable: {err}");
            set_tailscale_unavailable(snapshot, wakeup_write_fd, coord, expected_gen);
        }
        Err(TailscaleError::PermissionDenied(err)) => {
            log::debug!("tailscale operator permission denied during refresh: {err}");
            set_tailscale_permission_denied(snapshot, wakeup_write_fd, coord, expected_gen);
        }
        Err(err) => {
            log::debug!("tailscale refresh failed: {err}");
            let msg = err.to_string();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if coord.tailscale_gen.load(Ordering::Acquire) != expected_gen {
                    return false;
                }
                if snap.vpn.tailscale.busy_op.is_none()
                    && snap.vpn.tailscale.last_error.as_deref() == Some(msg.as_str())
                {
                    return false;
                }
                let ts = &mut snap.vpn_mut().tailscale;
                ts.busy_op = None;
                ts.last_error = Some(msg);
                true
            });
        }
    }
}

fn handle_tailscale_mutation(
    socket_path: &Path,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    result: Result<(), TailscaleError>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    match result {
        Ok(()) => refresh_tailscale(socket_path, snapshot, wakeup_write_fd, coord, expected_gen),
        Err(TailscaleError::PermissionDenied(err)) => {
            log::debug!("tailscale operator permission denied: {err}");
            set_tailscale_permission_denied(snapshot, wakeup_write_fd, coord, expected_gen);
        }
        Err(TailscaleError::Unavailable(err)) => {
            log::debug!("tailscaled unavailable during command: {err}");
            set_tailscale_unavailable(snapshot, wakeup_write_fd, coord, expected_gen);
        }
        Err(err) => {
            log::debug!("tailscale command failed: {err}");
            let msg = err.to_string();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if coord.tailscale_gen.load(Ordering::Acquire) != expected_gen {
                    return false;
                }
                if snap.vpn.tailscale.busy_op.is_none()
                    && snap.vpn.tailscale.last_error.as_deref() == Some(msg.as_str())
                {
                    return false;
                }
                let ts = &mut snap.vpn_mut().tailscale;
                ts.busy_op = None;
                ts.last_error = Some(msg);
                true
            });
        }
    }
}

fn refresh_mullvad(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    let next = mullvad::fetch_state();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if coord.mullvad_gen.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        if snap.vpn.mullvad != next {
            snap.vpn_mut().mullvad = next;
            true
        } else {
            false
        }
    });
}

fn handle_mullvad_mutation(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    result: Result<(), String>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    match result {
        Ok(()) => refresh_mullvad(snapshot, wakeup_write_fd, coord, expected_gen),
        Err(err) => {
            log::debug!("mullvad command failed: {err}");
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if coord.mullvad_gen.load(Ordering::Acquire) != expected_gen {
                    return false;
                }
                if snap.vpn.mullvad.busy_op.is_none()
                    && snap.vpn.mullvad.last_error.as_deref() == Some(err.as_str())
                {
                    return false;
                }
                let mv = &mut snap.vpn_mut().mullvad;
                mv.busy_op = None;
                mv.last_error = Some(err);
                true
            });
        }
    }
}

fn refresh_warp(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    let next = warp::fetch_state();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if coord.warp_gen.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        if snap.vpn.warp != next {
            snap.vpn_mut().warp = next;
            true
        } else {
            false
        }
    });
}

fn handle_warp_mutation(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    result: Result<(), String>,
    coord: &VpnCoordinator,
    expected_gen: u64,
) {
    match result {
        Ok(()) => refresh_warp(snapshot, wakeup_write_fd, coord, expected_gen),
        Err(err) => {
            log::debug!("warp command failed: {err}");
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if coord.warp_gen.load(Ordering::Acquire) != expected_gen {
                    return false;
                }
                if snap.vpn.warp.busy_op.is_none()
                    && snap.vpn.warp.last_error.as_deref() == Some(err.as_str())
                {
                    return false;
                }
                let wp = &mut snap.vpn_mut().warp;
                wp.busy_op = None;
                wp.last_error = Some(err);
                true
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            dbus::{
                create_wakeup_pipe, new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot,
            },
            vpn::TailscaleBackendState,
        },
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
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let ts = &mut snap.vpn_mut().tailscale;
            ts.available = true;
            ts.backend_state = TailscaleBackendState::Running;
            ts.last_error = Some("stale error".to_string());
        });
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

        let snapshot = new_shared_snapshot(DbusSnapshot::default());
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

        let snapshot = new_shared_snapshot(DbusSnapshot::default());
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
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            snap.vpn_mut().mullvad.installed = true;
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        handle_mullvad_mutation(
            &snapshot,
            Some(&write_fd),
            Err("mullvad daemon unreachable".to_string()),
            &VpnCoordinator::new(),
            0,
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.vpn.mullvad.installed);
        assert_eq!(snap.vpn.mullvad.busy_op, None);
        assert_eq!(snap.vpn.mullvad.last_error.as_deref(), Some("mullvad daemon unreachable"));
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn warp_mutation_error_sets_last_error_and_wakes_ui() {
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let wp = &mut snap.vpn_mut().warp;
            wp.installed = true;
            wp.busy_op = Some(VpnBusyOp::Connecting);
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        handle_warp_mutation(
            &snapshot,
            Some(&write_fd),
            Err("warp-cli mode failed: daemon unavailable".to_string()),
            &VpnCoordinator::new(),
            0,
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.vpn.warp.installed);
        assert_eq!(snap.vpn.warp.busy_op, None);
        assert_eq!(
            snap.vpn.warp.last_error.as_deref(),
            Some("warp-cli mode failed: daemon unavailable")
        );
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn tailscale_busy_op_clears_on_error_paths() {
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let sock = temp_socket_path("busy-err");

        with_snapshot_mut_for_test(&snapshot, |snap| {
            snap.vpn_mut().tailscale.busy_op = Some(VpnBusyOp::Connecting);
        });
        handle_tailscale_mutation(
            &sock,
            &snapshot,
            Some(&write_fd),
            Err(TailscaleError::Parse("bad json".to_string())),
            &VpnCoordinator::new(),
            0,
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

        with_snapshot_mut_for_test(&snapshot, |snap| {
            let ts = &mut snap.vpn_mut().tailscale;
            ts.busy_op = Some(VpnBusyOp::Disconnecting);
            ts.last_error = None;
        });
        set_tailscale_permission_denied(&snapshot, Some(&write_fd), &VpnCoordinator::new(), 0);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.vpn.tailscale.busy_op, None);
            assert!(snap.vpn.tailscale.operator_required);
        }
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn clear_error_commands_clear_errors_synchronously() {
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let vpn = snap.vpn_mut();
            vpn.tailscale.available = true;
            vpn.tailscale.last_error = Some("ts err".to_string());
            vpn.mullvad.installed = true;
            vpn.mullvad.last_error = Some("mv err".to_string());
            vpn.warp.installed = true;
            vpn.warp.last_error = Some("warp err".to_string());
        });
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let sock = temp_socket_path("clear-err");

        execute_vpn_command(&sock, &snapshot, Some(&write_fd), VpnCommand::ClearTailscaleError);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.vpn.tailscale.last_error, None);
            assert_eq!(snap.vpn.mullvad.last_error.as_deref(), Some("mv err"));
            assert_eq!(snap.vpn.warp.last_error.as_deref(), Some("warp err"));
        }
        assert!(drain_fd(&read_fd) > 0);

        execute_vpn_command(&sock, &snapshot, Some(&write_fd), VpnCommand::ClearMullvadError);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.vpn.mullvad.last_error, None);
            assert_eq!(snap.vpn.warp.last_error.as_deref(), Some("warp err"));
        }
        assert!(drain_fd(&read_fd) > 0);

        execute_vpn_command(&sock, &snapshot, Some(&write_fd), VpnCommand::ClearWarpError);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.vpn.warp.last_error, None);
        }
        assert!(drain_fd(&read_fd) > 0);

        // Clearing when already None does not trigger a wakeup.
        execute_vpn_command(&sock, &snapshot, Some(&write_fd), VpnCommand::ClearWarpError);
        assert_eq!(drain_fd(&read_fd), 0);
    }

    #[test]
    fn stale_tailscale_refresh_does_not_overwrite_newer_generation() {
        let coord = Arc::new(VpnCoordinator::new());
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let sock = temp_socket_path("stale-gen");

        // 1. Pre-I/O skip when generation already advanced.
        coord.tailscale_gen.store(1, Ordering::Release);
        with_snapshot_mut_for_test(&snapshot, |snap| {
            let ts = &mut snap.vpn_mut().tailscale;
            ts.available = true;
            ts.busy_op = Some(VpnBusyOp::Connecting);
        });
        execute_backend_command(
            &coord,
            0,
            &sock,
            &snapshot,
            Some(&write_fd),
            VpnCommand::RefreshTailscale,
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.vpn.tailscale.available);
            assert_eq!(snap.vpn.tailscale.busy_op, Some(VpnBusyOp::Connecting));
        }
        assert_eq!(drain_fd(&read_fd), 0);

        // 2. Post-I/O update_snapshot guard when generation advances mid-flight.
        coord.tailscale_gen.store(0, Ordering::Release);
        let coord_for_server = Arc::clone(&coord);
        let snap_for_server = Arc::clone(&snapshot);
        let status_json = r#"{"BackendState":"Stopped"}"#;
        let prefs_json = r#"{"WantRunning":false}"#;
        let server = spawn_mock_localapi(&sock, 4, move |method, path| match (method, path) {
            ("GET", "/localapi/v0/status") => {
                // Simulate a newer mutation arriving while refresh I/O is in flight.
                coord_for_server.tailscale_gen.store(1, Ordering::Release);
                with_snapshot_mut_for_test(&snap_for_server, |snap| {
                    snap.vpn_mut().tailscale.busy_op = Some(VpnBusyOp::Connecting);
                });
                ("200 OK", status_json)
            }
            ("GET", "/localapi/v0/prefs") => ("200 OK", prefs_json),
            ("GET", "/localapi/v0/profiles/") => ("200 OK", "[]"),
            ("GET", "/localapi/v0/profiles/current") => ("200 OK", "null"),
            other => panic!("unexpected mock LocalAPI request: {other:?}"),
        });

        execute_backend_command(
            &coord,
            0,
            &sock,
            &snapshot,
            Some(&write_fd),
            VpnCommand::RefreshTailscale,
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(&sock);

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.vpn.tailscale.busy_op, Some(VpnBusyOp::Connecting));
        assert_eq!(drain_fd(&read_fd), 0);
    }
}
