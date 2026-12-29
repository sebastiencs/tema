use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use tema_dbus::{
    blocking::{BlockingClient, DbusError},
    bus,
    wire::{Message, Value},
};

const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const DBUS_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(120);

const UDISKS_DEST: &str = "org.freedesktop.UDisks2";
const UDISKS_ROOT_PATH: &str = "/org/freedesktop/UDisks2";
const IFACE_UDISKS_FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";

const SYSTEMD_DEST: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const IFACE_SYSTEMD_MANAGER: &str = "org.freedesktop.systemd1.Manager";

/// Scope of a `systemd` unit (session user manager or system manager).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServiceScope {
    User,
    System,
}

/// Lifecycle action supported for a `systemd` unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceActionKind {
    Start,
    Stop,
    Restart,
    Reload,
}

impl ServiceActionKind {
    /// Return the `org.freedesktop.systemd1.Manager` D-Bus method name for this action.
    pub fn systemd_method(self) -> &'static str {
        match self {
            Self::Start => "StartUnit",
            Self::Stop => "StopUnit",
            Self::Restart => "RestartUnit",
            Self::Reload => "ReloadUnit",
        }
    }

    /// Return the human-readable UI label for this action.
    pub fn label(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::Restart => "Restart",
            Self::Reload => "Reload",
        }
    }
}

/// Snapshot entry for a `systemd` `.service` unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemdUnitEntry {
    pub name: String,
    pub description: String,
    pub load_state: String,
    pub active_state: String,
    pub sub_state: String,
    pub scope: ServiceScope,
}

/// Commands accepted by [`MonitorDbusWorker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MonitorDbusCommand {
    UnmountMountPoint(String),
    RefreshServices,
    ControlService { scope: ServiceScope, unit: String, action: ServiceActionKind },
    Shutdown,
}

/// Events emitted by [`MonitorDbusWorker`] back to the UI event loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MonitorDbusEvent {
    UnmountResult {
        mount_point: String,
        result: Result<(), String>,
    },
    ServicesLoaded {
        systemd_available: bool,
        units: Vec<SystemdUnitEntry>,
        error: Option<String>,
    },
    ServiceActionResult {
        scope: ServiceScope,
        unit: String,
        action: ServiceActionKind,
        result: Result<(), String>,
    },
}

/// Return `true` when `systemd` is running as PID 1 on this host.
pub fn is_systemd_pid1() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

/// Decode a UDisks2 `MountPoints` (`aay`) [`Value`] into UTF-8 mount point paths.
pub fn decode_udisks_mount_points(val: &Value) -> Vec<String> {
    let Value::Array { items, .. } = unwrap_variant(val) else {
        return Vec::new();
    };
    let arrays: Vec<Vec<u8>> = items
        .iter()
        .filter_map(|elem| {
            let Value::Array { items: bytes, .. } = unwrap_variant(elem) else {
                return None;
            };
            let mut out = Vec::with_capacity(bytes.len());
            for b in bytes {
                if let Value::Byte(byte) = unwrap_variant(b) {
                    out.push(*byte);
                } else {
                    return None;
                }
            }
            Some(out)
        })
        .collect();
    crate::storage::decode_udisks_mount_points(&arrays)
}

/// Return indices of `units` matching optional scope, active state, and substring `query`.
pub fn filter_service_units(
    units: &[SystemdUnitEntry],
    scope_filter: Option<ServiceScope>,
    state_filter: Option<&str>,
    query: &str,
) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    units
        .iter()
        .enumerate()
        .filter(|(_, unit)| {
            if let Some(scope) = scope_filter {
                if unit.scope != scope {
                    return false;
                }
            }
            if let Some(state) = state_filter {
                if !unit.active_state.eq_ignore_ascii_case(state) {
                    return false;
                }
            }
            if needle.is_empty() {
                return true;
            }
            unit.name.to_lowercase().contains(&needle)
                || unit.description.to_lowercase().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .collect()
}

fn sort_service_units(units: &mut [SystemdUnitEntry]) {
    units.sort_by(|a, b| {
        (a.active_state != "failed")
            .cmp(&(b.active_state != "failed"))
            .then_with(|| (a.active_state != "active").cmp(&(b.active_state != "active")))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| (a.scope as u8).cmp(&(b.scope as u8)))
    });
}

/// Lazy non-blocking D-Bus worker for File Systems unmount and `systemd` service management.
pub struct MonitorDbusWorker {
    cmd_tx: mpsc::Sender<MonitorDbusCommand>,
    event_rx: mpsc::Receiver<MonitorDbusEvent>,
    wakeup_read_fd: Option<OwnedFd>,
    wakeup_closed: AtomicBool,
    worker: Option<JoinHandle<()>>,
}

impl MonitorDbusWorker {
    /// Start the background worker thread without opening any D-Bus connection yet.
    pub fn start() -> Self {
        let (wakeup_read_fd, wakeup_write_fd) = match create_wakeup_pipe() {
            Ok((r, w)) => (Some(r), Some(w)),
            Err(err) => {
                log::warn!("failed to create monitor dbus wakeup pipe: {err}");
                (None, None)
            }
        };
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();

        let worker = match thread::Builder::new()
            .name("tema-mon-dbus".to_string())
            .spawn(move || {
                run_worker_loop(cmd_rx, event_tx, wakeup_write_fd);
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                log::warn!("failed to spawn tema-mon-dbus thread: {err}");
                None
            }
        };

        let wakeup_closed = AtomicBool::new(worker.is_none());

        Self { cmd_tx, event_rx, wakeup_read_fd, wakeup_closed, worker }
    }

    /// Return the read end of the wakeup pipe for registration with `poll()`.
    pub fn wakeup_fd(&self) -> Option<RawFd> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Drain pending wakeup bytes, returning `true` if at least one byte was read.
    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(fd) = self.wakeup_read_fd.as_ref() else {
            return false;
        };
        let mut buf = [0u8; 64];
        let mut drained = false;
        loop {
            // SAFETY: `fd` is an open file descriptor and `buf` is a valid writable buffer.
            let rc = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                drained = true;
                continue;
            }
            if rc == 0 {
                self.wakeup_closed.store(true, Ordering::Release);
                break;
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => break,
                _ => break,
            }
        }
        drained
    }

    /// Queue a D-Bus command for execution on the worker thread.
    pub fn send(&self, cmd: MonitorDbusCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Poll for the next completed event without blocking.
    pub fn try_recv(&self) -> Result<MonitorDbusEvent, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }
}

impl Drop for MonitorDbusWorker {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(MonitorDbusCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn create_wakeup_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    // SAFETY: `fds` points to a valid 2-element array of `RawFd`.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn notify_wakeup(write_fd: Option<&OwnedFd>) {
    let Some(fd) = write_fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        // SAFETY: `fd` is an open file descriptor and `byte` is a valid 1-byte buffer.
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if rc >= 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

fn emit_event(
    event_tx: &mpsc::Sender<MonitorDbusEvent>,
    wakeup_write_fd: Option<&OwnedFd>,
    event: MonitorDbusEvent,
) {
    if event_tx.send(event).is_ok() {
        notify_wakeup(wakeup_write_fd);
    }
}

fn format_dbus_error(err: &DbusError) -> String {
    if let DbusError::RemoteError { message, .. } = err {
        let trimmed = message.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    err.to_string()
}

fn ensure_system_conn<'a>(
    slot: &'a mut Option<BlockingClient>,
) -> Result<&'a mut BlockingClient, String> {
    if slot.is_none() {
        let conn = BlockingClient::connect_system(DBUS_CALL_TIMEOUT)
            .map_err(|err| format!("D-Bus system bus unavailable: {}", format_dbus_error(&err)))?;
        *slot = Some(conn);
    }
    // SAFETY invariant: `slot` was just populated if it was `None`.
    slot.as_mut()
        .ok_or_else(|| "D-Bus system bus unavailable".to_string())
}

fn ensure_session_conn<'a>(
    slot: &'a mut Option<BlockingClient>,
) -> Result<&'a mut BlockingClient, String> {
    if slot.is_none() {
        let conn = BlockingClient::connect_session(DBUS_CALL_TIMEOUT)
            .map_err(|err| format!("D-Bus session bus unavailable: {}", format_dbus_error(&err)))?;
        *slot = Some(conn);
    }
    slot.as_mut()
        .ok_or_else(|| "D-Bus session bus unavailable".to_string())
}

fn unmount_mount_point(conn: &mut BlockingClient, mount_point: &str) -> Result<(), String> {
    let reply = conn
        .call(bus::get_managed_objects(UDISKS_DEST, UDISKS_ROOT_PATH), &[], DBUS_CALL_TIMEOUT)
        .map_err(|err| format_dbus_error(&err))?;

    let objects = bus::decode_managed_objects(&reply.msg).map_err(|err| err.to_string())?;

    let mut matched_path: Option<String> = None;
    for (obj_path, ifaces) in objects {
        let Some(fs_props) = ifaces.get(IFACE_UDISKS_FILESYSTEM) else {
            continue;
        };
        let Some(mp_val) = fs_props.get("MountPoints") else {
            continue;
        };
        if decode_udisks_mount_points(mp_val)
            .iter()
            .any(|mp| mp == mount_point)
        {
            matched_path = Some(obj_path);
            break;
        }
    }

    let Some(obj_path) = matched_path else {
        return Err(format!("No UDisks2 filesystem found for mount point {mount_point}"));
    };

    let msg = Message::method_call(UDISKS_DEST, obj_path, IFACE_UDISKS_FILESYSTEM, "Unmount")
        .allow_interactive_auth()
        .arg(Value::dict_sv(Vec::new()));

    conn.call(msg, &[], DBUS_INTERACTIVE_TIMEOUT)
        .map_err(|err| format_dbus_error(&err))?;

    Ok(())
}

fn list_systemd_units_for_scope(
    conn: &mut BlockingClient,
    scope: ServiceScope,
) -> Result<Vec<SystemdUnitEntry>, String> {
    let msg = Message::method_call(SYSTEMD_DEST, SYSTEMD_PATH, IFACE_SYSTEMD_MANAGER, "ListUnits");
    let reply = conn
        .call(msg, &[], DBUS_CALL_TIMEOUT)
        .map_err(|err| format_dbus_error(&err))?;

    let [Value::Array { items, .. }] = reply.msg.body.as_slice() else {
        return Err("unexpected ListUnits reply body".to_string());
    };

    let mut units = Vec::new();
    for item in items {
        let Value::Struct(fields) = item else {
            return Err("unexpected ListUnits unit entry".to_string());
        };
        if fields.len() != 10 {
            return Err("unexpected ListUnits unit field count".to_string());
        }
        let (
            Value::String(name),
            Value::String(description),
            Value::String(load_state),
            Value::String(active_state),
            Value::String(sub_state),
        ) = (&fields[0], &fields[1], &fields[2], &fields[3], &fields[4])
        else {
            return Err("unexpected ListUnits unit field types".to_string());
        };
        if !name.ends_with(".service") {
            continue;
        }
        units.push(SystemdUnitEntry {
            name: name.clone(),
            description: description.clone(),
            load_state: load_state.clone(),
            active_state: active_state.clone(),
            sub_state: sub_state.clone(),
            scope,
        });
    }

    Ok(units)
}

fn refresh_services_event(
    session_conn: &mut Option<BlockingClient>,
    system_conn: &mut Option<BlockingClient>,
) -> MonitorDbusEvent {
    if !is_systemd_pid1() {
        return MonitorDbusEvent::ServicesLoaded {
            systemd_available: false,
            units: Vec::new(),
            error: None,
        };
    }

    let mut units = Vec::new();
    let mut errors = Vec::new();

    match ensure_session_conn(session_conn) {
        Ok(conn) => match list_systemd_units_for_scope(conn, ServiceScope::User) {
            Ok(mut user_units) => units.append(&mut user_units),
            Err(err) => errors.push(format!("user units: {err}")),
        },
        Err(err) => errors.push(err),
    }

    match ensure_system_conn(system_conn) {
        Ok(conn) => match list_systemd_units_for_scope(conn, ServiceScope::System) {
            Ok(mut system_units) => units.append(&mut system_units),
            Err(err) => errors.push(format!("system units: {err}")),
        },
        Err(err) => errors.push(err),
    }

    sort_service_units(&mut units);

    let error = if errors.is_empty() { None } else { Some(errors.join("; ")) };

    MonitorDbusEvent::ServicesLoaded { systemd_available: true, units, error }
}

fn control_service(
    conn: &mut BlockingClient,
    unit: &str,
    action: ServiceActionKind,
) -> Result<(), String> {
    let msg = Message::method_call(
        SYSTEMD_DEST,
        SYSTEMD_PATH,
        IFACE_SYSTEMD_MANAGER,
        action.systemd_method(),
    )
    .allow_interactive_auth()
    .arg(unit)
    .arg("replace");

    conn.call(msg, &[], DBUS_INTERACTIVE_TIMEOUT)
        .map_err(|err| format_dbus_error(&err))?;

    Ok(())
}

fn run_worker_loop(
    cmd_rx: mpsc::Receiver<MonitorDbusCommand>,
    event_tx: mpsc::Sender<MonitorDbusEvent>,
    wakeup_write_fd: Option<OwnedFd>,
) {
    let mut system_conn: Option<BlockingClient> = None;
    let mut session_conn: Option<BlockingClient> = None;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            MonitorDbusCommand::Shutdown => break,
            MonitorDbusCommand::UnmountMountPoint(mount_point) => {
                let result = match ensure_system_conn(&mut system_conn) {
                    Ok(conn) => unmount_mount_point(conn, &mount_point),
                    Err(err) => Err(err),
                };
                emit_event(
                    &event_tx,
                    wakeup_write_fd.as_ref(),
                    MonitorDbusEvent::UnmountResult { mount_point, result },
                );
            }
            MonitorDbusCommand::RefreshServices => {
                let event = refresh_services_event(&mut session_conn, &mut system_conn);
                emit_event(&event_tx, wakeup_write_fd.as_ref(), event);
            }
            MonitorDbusCommand::ControlService { scope, unit, action } => {
                let conn_res = match scope {
                    ServiceScope::User => ensure_session_conn(&mut session_conn),
                    ServiceScope::System => ensure_system_conn(&mut system_conn),
                };
                let result = match conn_res {
                    Ok(conn) => control_service(conn, &unit, action),
                    Err(err) => Err(err),
                };
                let succeeded = result.is_ok();
                emit_event(
                    &event_tx,
                    wakeup_write_fd.as_ref(),
                    MonitorDbusEvent::ServiceActionResult { scope, unit, action, result },
                );
                if succeeded {
                    let event = refresh_services_event(&mut session_conn, &mut system_conn);
                    emit_event(&event_tx, wakeup_write_fd.as_ref(), event);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_unit(
        name: &str,
        description: &str,
        active_state: &str,
        scope: ServiceScope,
    ) -> SystemdUnitEntry {
        SystemdUnitEntry {
            name: name.to_string(),
            description: description.to_string(),
            load_state: "loaded".to_string(),
            active_state: active_state.to_string(),
            sub_state: if active_state == "active" {
                "running".to_string()
            } else {
                "dead".to_string()
            },
            scope,
        }
    }

    #[test]
    fn decode_udisks_mount_points_strips_nul_bytes() {
        let raw: Vec<Vec<u8>> = vec![
            b"/run/media/alice/USB\0".to_vec(),
            b"/mnt/data\0\0".to_vec(),
            b"\0".to_vec(),
            Vec::new(),
        ];
        let val = Value::Variant(Box::new(Value::Array {
            elem_sig: "ay".to_string(),
            items: raw
                .into_iter()
                .map(|bytes| Value::Array {
                    elem_sig: "y".to_string(),
                    items: bytes.into_iter().map(Value::Byte).collect(),
                })
                .collect(),
        }));
        assert_eq!(
            decode_udisks_mount_points(&val),
            vec!["/run/media/alice/USB".to_string(), "/mnt/data".to_string()]
        );

        let wrong_type = Value::String("not-an-array".to_string());
        assert!(decode_udisks_mount_points(&wrong_type).is_empty());
    }

    #[test]
    fn format_dbus_error_prefers_remote_message() {
        let remote = DbusError::RemoteError {
            name: "org.freedesktop.UDisks2.Error.DeviceBusy".to_string(),
            message: "  Device is busy  ".to_string(),
        };
        assert_eq!(format_dbus_error(&remote), "Device is busy");

        let blank_remote = DbusError::RemoteError {
            name: "org.freedesktop.DBus.Error.Failed".to_string(),
            message: "   ".to_string(),
        };
        assert_eq!(format_dbus_error(&blank_remote), blank_remote.to_string());

        assert_eq!(format_dbus_error(&DbusError::TimedOut), DbusError::TimedOut.to_string());
    }

    #[test]
    fn filter_service_units_filters_by_scope_state_and_query() {
        let units = vec![
            make_unit(
                "pipewire.service",
                "PipeWire Multimedia Service",
                "active",
                ServiceScope::User,
            ),
            make_unit(
                "docker.service",
                "Docker Application Container Engine",
                "failed",
                ServiceScope::System,
            ),
            make_unit("cups.service", "CUPS Scheduler", "inactive", ServiceScope::System),
            make_unit(
                "wireplumber.service",
                "Multimedia Service Session Manager",
                "active",
                ServiceScope::User,
            ),
        ];

        assert_eq!(filter_service_units(&units, None, None, ""), vec![0, 1, 2, 3]);
        assert_eq!(filter_service_units(&units, Some(ServiceScope::User), None, ""), vec![0, 3]);
        assert_eq!(
            filter_service_units(&units, Some(ServiceScope::System), Some("failed"), ""),
            vec![1]
        );
        assert_eq!(filter_service_units(&units, None, Some("active"), "multimedia"), vec![0, 3]);
        assert_eq!(filter_service_units(&units, None, None, "CUPS"), vec![2]);
        assert!(
            filter_service_units(&units, Some(ServiceScope::User), Some("failed"), "").is_empty()
        );
    }

    #[test]
    fn service_action_kind_maps_to_systemd_methods() {
        assert_eq!(ServiceActionKind::Start.systemd_method(), "StartUnit");
        assert_eq!(ServiceActionKind::Stop.systemd_method(), "StopUnit");
        assert_eq!(ServiceActionKind::Restart.systemd_method(), "RestartUnit");
        assert_eq!(ServiceActionKind::Reload.systemd_method(), "ReloadUnit");

        assert_eq!(ServiceActionKind::Start.label(), "Start");
        assert_eq!(ServiceActionKind::Stop.label(), "Stop");
        assert_eq!(ServiceActionKind::Restart.label(), "Restart");
        assert_eq!(ServiceActionKind::Reload.label(), "Reload");
    }
}
