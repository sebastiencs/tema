use std::{
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use zbus::{fdo::PropertiesProxy, names::InterfaceName, Connection, MatchRule, OwnedObjectPath};

use {
    super::{extract_str, next_opt, unwrap_variant, update_snapshot, DbusSnapshot},
    crate::fprintd::{
        parse_enroll_status, EnrollSignal, FPRINT_DEST, FPRINT_DEVICE_IFACE,
        FPRINT_ERROR_NO_ENROLLED_PRINTS, FPRINT_MANAGER_IFACE, FPRINT_MANAGER_PATH,
    },
};

const FPRINT_DEVICE_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(FPRINT_DEVICE_IFACE);
const DEFAULT_ENROLL_STAGES: u32 = 5;

/// Enrollment progress state for `SettingsClient` fingerprint management.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FingerprintEnrollPhase {
    #[default]
    Idle,
    Enrolling {
        finger: String,
        completed_stages: u32,
        total_stages: u32,
        status_message: String,
    },
    Completed {
        finger: String,
    },
    Failed {
        finger: String,
        message: String,
    },
}

/// Snapshot of `fprintd` sensor availability, enrolled fingers, and enrollment progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FingerprintState {
    pub probed: bool,
    pub available: bool,
    pub scan_type: String, // "press" or "swipe"
    pub num_enroll_stages: u32,
    pub enrolled_fingers: Vec<String>,
    pub enroll: FingerprintEnrollPhase,
    pub busy: bool,
    pub error: Option<String>,
}

/// Commands dispatched to [`FprintSettingsActor`] in `SettingsClient` mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FingerprintCommand {
    Refresh,
    StartEnroll(String),
    CancelAndRelease,
    DeleteAll,
}

/// Stateful lazy `net.reactivated.Fprint` enrollment actor owned by `run_dbus_loop`.
pub(super) struct FprintSettingsActor {
    claimed_device: Option<OwnedObjectPath>,
    enrolling_finger: Option<String>,
    enroll_stream: Option<zbus::MessageStream>,
    username: String,
}

impl FprintSettingsActor {
    pub(super) fn new() -> Self {
        Self {
            claimed_device: None,
            enrolling_finger: None,
            enroll_stream: None,
            username: crate::pam::current_username(),
        }
    }

    pub(super) async fn next_enroll_signal(
        &mut self,
    ) -> Option<Result<zbus::Message, zbus::Error>> {
        next_opt(&mut self.enroll_stream).await
    }

    pub(super) async fn handle_enroll_stream_closed(
        &mut self,
        conn: Option<&Connection>,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_fd: Option<&OwnedFd>,
    ) {
        let finger = self.enrolling_finger.clone();
        self.release_if_claimed(conn).await;
        if let Some(finger) = finger {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                let prev = snap.fingerprint.clone();
                if matches!(snap.fingerprint.enroll, FingerprintEnrollPhase::Enrolling { .. }) {
                    snap.fingerprint.enroll = FingerprintEnrollPhase::Failed {
                        finger,
                        message: "Fingerprint enrollment connection interrupted".to_string(),
                    };
                }
                snap.fingerprint.busy = false;
                snap.fingerprint != prev
            });
        }
    }

    pub(super) async fn shutdown(&mut self, conn: Option<&Connection>) {
        self.release_if_claimed(conn).await;
    }

    async fn release_if_claimed(&mut self, conn: Option<&Connection>) {
        self.enroll_stream = None;
        let was_enrolling = self.enrolling_finger.take().is_some();
        if let Some(device_path) = self.claimed_device.take() {
            if let Some(conn) = conn {
                if was_enrolling {
                    let _ = call_device_method(conn, &device_path, "EnrollStop", &()).await;
                }
                let _ = call_device_method(conn, &device_path, "Release", &()).await;
            }
        }
    }

    pub(super) async fn handle_command(
        &mut self,
        conn: Option<&Connection>,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_fd: Option<&OwnedFd>,
        cmd: FingerprintCommand,
    ) {
        let Some(conn) = conn else {
            self.release_if_claimed(None).await;
            update_snapshot(snapshot, wakeup_fd, |snap| {
                let prev = snap.fingerprint.clone();
                snap.fingerprint.probed = true;
                snap.fingerprint.available = false;
                snap.fingerprint.busy = false;
                if matches!(cmd, FingerprintCommand::CancelAndRelease)
                    && matches!(snap.fingerprint.enroll, FingerprintEnrollPhase::Enrolling { .. })
                {
                    snap.fingerprint.enroll = FingerprintEnrollPhase::Idle;
                }
                snap.fingerprint != prev
            });
            return;
        };

        match cmd {
            FingerprintCommand::Refresh => {
                self.handle_refresh(conn, snapshot, wakeup_fd).await;
            }
            FingerprintCommand::StartEnroll(finger) => {
                self.handle_start_enroll(conn, snapshot, wakeup_fd, finger)
                    .await;
            }
            FingerprintCommand::CancelAndRelease => {
                self.handle_cancel_and_release(conn, snapshot, wakeup_fd)
                    .await;
            }
            FingerprintCommand::DeleteAll => {
                self.handle_delete_all(conn, snapshot, wakeup_fd).await;
            }
        }
    }

    async fn handle_refresh(
        &mut self,
        conn: &Connection,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_fd: Option<&OwnedFd>,
    ) {
        set_busy(snapshot, wakeup_fd, true);

        let Ok(device_path) = get_default_device(conn).await else {
            self.release_if_claimed(Some(conn)).await;
            update_snapshot(snapshot, wakeup_fd, |snap| {
                let prev = snap.fingerprint.clone();
                snap.fingerprint.probed = true;
                snap.fingerprint.available = false;
                snap.fingerprint.scan_type.clear();
                snap.fingerprint.num_enroll_stages = 0;
                snap.fingerprint.enrolled_fingers.clear();
                snap.fingerprint.enroll = FingerprintEnrollPhase::Idle;
                snap.fingerprint.busy = false;
                snap.fingerprint.error = None;
                snap.fingerprint != prev
            });
            return;
        };

        let (num_enroll_stages, scan_type) = query_device_properties(conn, &device_path).await;
        let fingers_res = list_enrolled_fingers_or_empty(conn, &device_path, &self.username).await;

        update_snapshot(snapshot, wakeup_fd, |snap| {
            let prev = snap.fingerprint.clone();
            snap.fingerprint.probed = true;
            snap.fingerprint.available = true;
            snap.fingerprint.num_enroll_stages = num_enroll_stages;
            snap.fingerprint.scan_type = scan_type;
            snap.fingerprint.busy = false;
            match fingers_res {
                Ok(fingers) => {
                    snap.fingerprint.enrolled_fingers = fingers;
                    snap.fingerprint.error = None;
                }
                Err(err) => {
                    snap.fingerprint.error = Some(format_dbus_error(&err));
                }
            }
            snap.fingerprint != prev
        });
    }

    async fn handle_start_enroll(
        &mut self,
        conn: &Connection,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_fd: Option<&OwnedFd>,
        finger: String,
    ) {
        set_busy(snapshot, wakeup_fd, true);
        self.release_if_claimed(Some(conn)).await;

        let device_path = match get_default_device(conn).await {
            Ok(path) => path,
            Err(err) => {
                set_enroll_failed(snapshot, wakeup_fd, finger, format_dbus_error(&err));
                return;
            }
        };

        let rule = match MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(FPRINT_DEST)
            .path(device_path.as_ref())
            .interface(FPRINT_DEVICE_IFACE)
            .member("EnrollStatus")
            .build()
        {
            Ok(rule) => rule,
            Err(err) => {
                set_enroll_failed(snapshot, wakeup_fd, finger, err.to_string());
                return;
            }
        };

        let stream = match zbus::MessageStream::for_match_rule(rule, conn, None).await {
            Ok(stream) => stream,
            Err(err) => {
                set_enroll_failed(snapshot, wakeup_fd, finger, format_dbus_error(&err));
                return;
            }
        };

        if let Err(err) =
            call_device_method(conn, &device_path, "Claim", &(self.username.as_str(),)).await
        {
            set_enroll_failed(snapshot, wakeup_fd, finger, format_dbus_error(&err));
            return;
        }

        let (total_stages, scan_type) = query_device_properties(conn, &device_path).await;

        if let Err(err) =
            call_device_method(conn, &device_path, "EnrollStart", &(finger.as_str(),)).await
        {
            let _ = call_device_method(conn, &device_path, "Release", &()).await;
            set_enroll_failed(snapshot, wakeup_fd, finger, format_dbus_error(&err));
            return;
        }

        self.claimed_device = Some(device_path);
        self.enrolling_finger = Some(finger.clone());
        self.enroll_stream = Some(stream);

        update_snapshot(snapshot, wakeup_fd, |snap| {
            let prev = snap.fingerprint.clone();
            snap.fingerprint.probed = true;
            snap.fingerprint.available = true;
            snap.fingerprint.num_enroll_stages = total_stages;
            if !scan_type.is_empty() {
                snap.fingerprint.scan_type = scan_type;
            }
            snap.fingerprint.enroll = FingerprintEnrollPhase::Enrolling {
                finger,
                completed_stages: 0,
                total_stages,
                status_message: "Touch the sensor...".to_string(),
            };
            snap.fingerprint.busy = false;
            snap.fingerprint.error = None;
            snap.fingerprint != prev
        });
    }

    async fn handle_cancel_and_release(
        &mut self,
        conn: &Connection,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_fd: Option<&OwnedFd>,
    ) {
        self.release_if_claimed(Some(conn)).await;
        update_snapshot(snapshot, wakeup_fd, |snap| {
            let prev = snap.fingerprint.clone();
            if matches!(snap.fingerprint.enroll, FingerprintEnrollPhase::Enrolling { .. }) {
                snap.fingerprint.enroll = FingerprintEnrollPhase::Idle;
            }
            snap.fingerprint.busy = false;
            snap.fingerprint != prev
        });
    }

    async fn handle_delete_all(
        &mut self,
        conn: &Connection,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_fd: Option<&OwnedFd>,
    ) {
        set_busy(snapshot, wakeup_fd, true);
        self.release_if_claimed(Some(conn)).await;

        let device_path = match get_default_device(conn).await {
            Ok(path) => path,
            Err(err) => {
                update_snapshot(snapshot, wakeup_fd, |snap| {
                    let prev = snap.fingerprint.clone();
                    snap.fingerprint.probed = true;
                    snap.fingerprint.busy = false;
                    snap.fingerprint.error = Some(format_dbus_error(&err));
                    snap.fingerprint != prev
                });
                return;
            }
        };

        if let Err(err) =
            call_device_method(conn, &device_path, "Claim", &(self.username.as_str(),)).await
        {
            update_snapshot(snapshot, wakeup_fd, |snap| {
                let prev = snap.fingerprint.clone();
                snap.fingerprint.busy = false;
                snap.fingerprint.error = Some(format_dbus_error(&err));
                snap.fingerprint != prev
            });
            return;
        }

        let delete_res =
            match call_device_method(conn, &device_path, "DeleteEnrolledFingers2", &()).await {
                Ok(_) => Ok(()),
                Err(err) if is_no_enrolled_prints_error(&err) => Ok(()),
                Err(err) if is_unknown_method_error(&err) => {
                    match call_device_method(
                        conn,
                        &device_path,
                        "DeleteEnrolledFingers",
                        &(self.username.as_str(),),
                    )
                    .await
                    {
                        Ok(_) => Ok(()),
                        Err(err) if is_no_enrolled_prints_error(&err) => Ok(()),
                        Err(err) => Err(err),
                    }
                }
                Err(err) => Err(err),
            };

        let _ = call_device_method(conn, &device_path, "Release", &()).await;
        let fingers_res = list_enrolled_fingers_or_empty(conn, &device_path, &self.username).await;

        update_snapshot(snapshot, wakeup_fd, |snap| {
            let prev = snap.fingerprint.clone();
            snap.fingerprint.busy = false;
            if let Ok(fingers) = fingers_res {
                snap.fingerprint.enrolled_fingers = fingers;
            }
            match delete_res {
                Ok(()) => {
                    snap.fingerprint.error = None;
                    snap.fingerprint.enroll = FingerprintEnrollPhase::Idle;
                }
                Err(err) => {
                    snap.fingerprint.error = Some(format_dbus_error(&err));
                }
            }
            snap.fingerprint != prev
        });
    }

    pub(super) async fn handle_enroll_signal(
        &mut self,
        msg: zbus::Message,
        conn: &Connection,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_fd: Option<&OwnedFd>,
    ) {
        let Some(finger) = self.enrolling_finger.clone() else {
            return;
        };
        let Ok((result, done)) = msg.body().deserialize::<(String, bool)>() else {
            return;
        };

        let signal = parse_enroll_status(&result);
        match signal {
            EnrollSignal::StagePassed | EnrollSignal::Retry(_) if done => {
                self.release_if_claimed(Some(conn)).await;
                update_snapshot(snapshot, wakeup_fd, |snap| {
                    let prev = snap.fingerprint.clone();
                    apply_enroll_signal_to_state(&mut snap.fingerprint, &finger, signal, true);
                    snap.fingerprint != prev
                });
            }
            EnrollSignal::StagePassed | EnrollSignal::Retry(_) => {
                update_snapshot(snapshot, wakeup_fd, |snap| {
                    let prev = snap.fingerprint.clone();
                    apply_enroll_signal_to_state(&mut snap.fingerprint, &finger, signal, done);
                    snap.fingerprint != prev
                });
            }
            EnrollSignal::Completed => {
                let device_path = self.claimed_device.clone();
                self.release_if_claimed(Some(conn)).await;
                let refreshed = match device_path.as_ref() {
                    Some(path) => list_enrolled_fingers_or_empty(conn, path, &self.username)
                        .await
                        .ok(),
                    None => None,
                };
                update_snapshot(snapshot, wakeup_fd, |snap| {
                    let prev = snap.fingerprint.clone();
                    if let Some(fingers) = refreshed {
                        snap.fingerprint.enrolled_fingers = fingers;
                    }
                    apply_enroll_signal_to_state(
                        &mut snap.fingerprint,
                        &finger,
                        EnrollSignal::Completed,
                        done,
                    );
                    snap.fingerprint != prev
                });
            }
            EnrollSignal::Failed | EnrollSignal::Disconnected | EnrollSignal::UnknownError(_) => {
                self.release_if_claimed(Some(conn)).await;
                update_snapshot(snapshot, wakeup_fd, |snap| {
                    let prev = snap.fingerprint.clone();
                    apply_enroll_signal_to_state(&mut snap.fingerprint, &finger, signal, done);
                    snap.fingerprint != prev
                });
            }
        }
    }
}

/// Apply an `EnrollStatus(result, done)` signal to `FingerprintState`.
/// Returns `true` if enrollment terminated (completed or failed, including
/// `Retry`/`StagePassed` with `done == true`) and the caller must release the device.
fn apply_enroll_signal_to_state(
    state: &mut FingerprintState,
    finger: &str,
    signal: EnrollSignal,
    done: bool,
) -> bool {
    match signal {
        EnrollSignal::StagePassed => {
            if done {
                state.enroll = FingerprintEnrollPhase::Failed {
                    finger: finger.to_string(),
                    message: "Enrollment ended unexpectedly".to_string(),
                };
                state.busy = false;
                true
            } else {
                if let FingerprintEnrollPhase::Enrolling {
                    completed_stages,
                    total_stages,
                    status_message,
                    ..
                } = &mut state.enroll
                {
                    *completed_stages = completed_stages
                        .saturating_add(1)
                        .min((*total_stages).max(1));
                    *status_message = "Scan accepted — lift and touch again".to_string();
                }
                false
            }
        }
        EnrollSignal::Retry(msg) => {
            if done {
                state.enroll =
                    FingerprintEnrollPhase::Failed { finger: finger.to_string(), message: msg };
                state.busy = false;
                true
            } else {
                if let FingerprintEnrollPhase::Enrolling { status_message, .. } = &mut state.enroll
                {
                    *status_message = msg;
                }
                false
            }
        }
        EnrollSignal::Completed => {
            state.enroll = FingerprintEnrollPhase::Completed { finger: finger.to_string() };
            state.busy = false;
            state.error = None;
            true
        }
        EnrollSignal::Failed => {
            state.enroll = FingerprintEnrollPhase::Failed {
                finger: finger.to_string(),
                message: "Fingerprint enrollment failed".to_string(),
            };
            state.busy = false;
            true
        }
        EnrollSignal::Disconnected => {
            state.enroll = FingerprintEnrollPhase::Failed {
                finger: finger.to_string(),
                message: "Fingerprint sensor disconnected".to_string(),
            };
            state.busy = false;
            true
        }
        EnrollSignal::UnknownError(msg) => {
            let message = if msg.trim().is_empty() {
                "Fingerprint enrollment failed".to_string()
            } else {
                msg
            };
            state.enroll = FingerprintEnrollPhase::Failed { finger: finger.to_string(), message };
            state.busy = false;
            true
        }
    }
}

fn set_busy(snapshot: &Arc<Mutex<DbusSnapshot>>, wakeup_fd: Option<&OwnedFd>, busy: bool) {
    update_snapshot(snapshot, wakeup_fd, |snap| {
        let prev = snap.fingerprint.clone();
        snap.fingerprint.busy = busy;
        if busy {
            snap.fingerprint.error = None;
        }
        snap.fingerprint != prev
    });
}

fn set_enroll_failed(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
    finger: String,
    message: String,
) {
    update_snapshot(snapshot, wakeup_fd, |snap| {
        let prev = snap.fingerprint.clone();
        snap.fingerprint.enroll = FingerprintEnrollPhase::Failed { finger, message };
        snap.fingerprint.busy = false;
        snap.fingerprint != prev
    });
}

fn is_no_enrolled_prints_error(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _) if name.as_str() == FPRINT_ERROR_NO_ENROLLED_PRINTS
    )
}

fn is_unknown_method_error(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::FDO(fdo_err) => matches!(fdo_err.as_ref(), zbus::fdo::Error::UnknownMethod(_)),
        zbus::Error::MethodError(name, _, _) => {
            name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod"
        }
        _ => false,
    }
}

fn parse_num_enroll_stages(raw: i32) -> u32 {
    if raw > 0 {
        raw as u32
    } else {
        DEFAULT_ENROLL_STAGES
    }
}

fn format_dbus_error(err: &zbus::Error) -> String {
    if let zbus::Error::MethodError(_, Some(detail), _) = err {
        let trimmed = detail.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    err.to_string()
}

async fn get_default_device(conn: &Connection) -> Result<OwnedObjectPath, zbus::Error> {
    let reply = conn
        .call_method(
            Some(FPRINT_DEST),
            FPRINT_MANAGER_PATH,
            Some(FPRINT_MANAGER_IFACE),
            "GetDefaultDevice",
            &(),
        )
        .await?;
    reply.body().deserialize::<OwnedObjectPath>()
}

async fn call_device_method<B: serde::ser::Serialize + zbus::zvariant::DynamicType>(
    conn: &Connection,
    device_path: &OwnedObjectPath,
    method: &str,
    body: &B,
) -> Result<(), zbus::Error> {
    let proxy = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .destination(FPRINT_DEST)
        .path(device_path.as_ref())
        .interface(FPRINT_DEVICE_IFACE)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    proxy
        .call_with_flags::<_, _, ()>(method, zbus::proxy::MethodFlags::ALLOW_INTERACTIVE_AUTH, body)
        .await?;
    Ok(())
}

async fn list_enrolled_fingers_or_empty(
    conn: &Connection,
    device_path: &OwnedObjectPath,
    username: &str,
) -> Result<Vec<String>, zbus::Error> {
    match conn
        .call_method(
            Some(FPRINT_DEST),
            device_path.as_ref(),
            Some(FPRINT_DEVICE_IFACE),
            "ListEnrolledFingers",
            &(username,),
        )
        .await
    {
        Ok(reply) => reply.body().deserialize::<Vec<String>>(),
        Err(err) if is_no_enrolled_prints_error(&err) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

async fn query_device_properties(
    conn: &Connection,
    device_path: &OwnedObjectPath,
) -> (u32, String) {
    let Ok(proxy) = PropertiesProxy::builder(conn)
        .destination(FPRINT_DEST)
        .path(device_path.as_str())
        .build()
        .await
    else {
        return (DEFAULT_ENROLL_STAGES, String::new());
    };

    let num_stages = match proxy
        .get(FPRINT_DEVICE_IFACE_NAME, "num-enroll-stages")
        .await
    {
        Ok(val) => i32::try_from(unwrap_variant(&val))
            .ok()
            .map(parse_num_enroll_stages)
            .unwrap_or(DEFAULT_ENROLL_STAGES),
        Err(_) => DEFAULT_ENROLL_STAGES,
    };

    let scan_type = match proxy.get(FPRINT_DEVICE_IFACE_NAME, "scan-type").await {
        Ok(val) => extract_str(&val).unwrap_or_default(),
        Err(_) => String::new(),
    };

    (num_stages, scan_type)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::dbus::{create_wakeup_pipe, DbusMode, DbusRuntime},
        std::sync::atomic::AtomicBool,
    };

    #[test]
    fn refresh_without_system_conn_marks_unavailable() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let runtime_stub = DbusRuntime {
            mode: DbusMode::SettingsClient,
            snapshot: Arc::clone(&snapshot),
            wakeup_read_fd: Some(read_fd),
            wakeup_write_fd: None,
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            pending_pairing_replies: crate::dbus::bluetooth::PendingPairingReplies::new(),
            session_worker: None,
            thread: None,
        };
        let mut actor = FprintSettingsActor::new();

        futures_lite::future::block_on(actor.handle_command(
            None,
            &snapshot,
            Some(&write_fd),
            FingerprintCommand::Refresh,
        ));

        let fp = snapshot.lock().unwrap().fingerprint.clone();
        assert!(fp.probed);
        assert!(!fp.available);
        assert!(!fp.busy);
        assert!(fp.enrolled_fingers.is_empty());
        assert!(runtime_stub.drain_wakeup());
    }

    #[test]
    fn enroll_status_state_transitions_track_stages_completion_and_failure() {
        let mut state = FingerprintState {
            probed: true,
            available: true,
            scan_type: "press".to_string(),
            num_enroll_stages: 3,
            enrolled_fingers: Vec::new(),
            enroll: FingerprintEnrollPhase::Enrolling {
                finger: "right-index-finger".to_string(),
                completed_stages: 0,
                total_stages: 3,
                status_message: "Touch the sensor...".to_string(),
            },
            busy: true,
            error: None,
        };

        assert!(!apply_enroll_signal_to_state(
            &mut state,
            "right-index-finger",
            EnrollSignal::StagePassed,
            false,
        ));
        assert_eq!(
            state.enroll,
            FingerprintEnrollPhase::Enrolling {
                finger: "right-index-finger".to_string(),
                completed_stages: 1,
                total_stages: 3,
                status_message: "Scan accepted — lift and touch again".to_string(),
            }
        );

        assert!(!apply_enroll_signal_to_state(
            &mut state,
            "right-index-finger",
            EnrollSignal::Retry("Finger not centered — try again".to_string()),
            false,
        ));
        assert_eq!(
            state.enroll,
            FingerprintEnrollPhase::Enrolling {
                finger: "right-index-finger".to_string(),
                completed_stages: 1,
                total_stages: 3,
                status_message: "Finger not centered — try again".to_string(),
            }
        );

        assert!(!apply_enroll_signal_to_state(
            &mut state,
            "right-index-finger",
            EnrollSignal::StagePassed,
            false,
        ));
        assert!(matches!(
            state.enroll,
            FingerprintEnrollPhase::Enrolling { completed_stages: 2, total_stages: 3, .. }
        ));

        assert!(apply_enroll_signal_to_state(
            &mut state,
            "right-index-finger",
            EnrollSignal::Completed,
            true,
        ));
        assert_eq!(
            state.enroll,
            FingerprintEnrollPhase::Completed { finger: "right-index-finger".to_string() }
        );
        assert!(!state.busy);

        // Failure and disconnect paths set Failed and clear busy.
        state.busy = true;
        assert!(apply_enroll_signal_to_state(&mut state, "left-thumb", EnrollSignal::Failed, true));
        assert!(matches!(
            state.enroll,
            FingerprintEnrollPhase::Failed { ref finger, ref message }
                if finger == "left-thumb" && !message.is_empty()
        ));
        assert!(!state.busy);

        state.busy = true;
        assert!(apply_enroll_signal_to_state(
            &mut state,
            "left-thumb",
            EnrollSignal::Disconnected,
            true,
        ));
        assert!(matches!(
            state.enroll,
            FingerprintEnrollPhase::Failed { ref finger, ref message }
                if finger == "left-thumb" && !message.is_empty()
        ));
        assert!(!state.busy);

        state.busy = true;
        assert!(apply_enroll_signal_to_state(
            &mut state,
            "left-thumb",
            EnrollSignal::UnknownError("Sensor busy".to_string()),
            true,
        ));
        assert_eq!(
            state.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "left-thumb".to_string(),
                message: "Sensor busy".to_string(),
            }
        );
        assert!(!state.busy);
    }

    #[test]
    fn handle_enroll_stream_closed_transitions_enrolling_to_failed() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let snapshot = Arc::new(Mutex::new(DbusSnapshot {
            fingerprint: FingerprintState {
                probed: true,
                available: true,
                busy: true,
                enroll: FingerprintEnrollPhase::Enrolling {
                    finger: "right-index-finger".to_string(),
                    completed_stages: 1,
                    total_stages: 5,
                    status_message: "Touch the sensor...".to_string(),
                },
                ..Default::default()
            },
            ..Default::default()
        }));
        let runtime_stub = DbusRuntime {
            mode: DbusMode::SettingsClient,
            snapshot: Arc::clone(&snapshot),
            wakeup_read_fd: Some(read_fd),
            wakeup_write_fd: None,
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            pending_pairing_replies: crate::dbus::bluetooth::PendingPairingReplies::new(),
            session_worker: None,
            thread: None,
        };
        let mut actor = FprintSettingsActor::new();
        actor.enrolling_finger = Some("right-index-finger".to_string());
        actor.claimed_device =
            Some(OwnedObjectPath::try_from("/net/reactivated/Fprint/Device/0").unwrap());

        futures_lite::future::block_on(actor.handle_enroll_stream_closed(
            None,
            &snapshot,
            Some(&write_fd),
        ));

        assert!(actor.enrolling_finger.is_none());
        assert!(actor.claimed_device.is_none());
        assert!(actor.enroll_stream.is_none());
        let fp = snapshot.lock().unwrap().fingerprint.clone();
        assert!(!fp.busy);
        assert_eq!(
            fp.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "right-index-finger".to_string(),
                message: "Fingerprint enrollment connection interrupted".to_string(),
            }
        );
        assert!(runtime_stub.drain_wakeup());
    }

    #[test]
    fn enroll_status_retry_with_done_true_terminates_enrollment() {
        let mut state = FingerprintState {
            probed: true,
            available: true,
            num_enroll_stages: 5,
            enroll: FingerprintEnrollPhase::Enrolling {
                finger: "right-index-finger".to_string(),
                completed_stages: 1,
                total_stages: 5,
                status_message: "Touch the sensor...".to_string(),
            },
            busy: true,
            ..Default::default()
        };

        assert!(apply_enroll_signal_to_state(
            &mut state,
            "right-index-finger",
            EnrollSignal::Retry("Scan failed — try again".to_string()),
            true,
        ));
        assert!(!state.busy);
        assert_eq!(
            state.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "right-index-finger".to_string(),
                message: "Scan failed — try again".to_string(),
            }
        );

        state.busy = true;
        state.enroll = FingerprintEnrollPhase::Enrolling {
            finger: "right-index-finger".to_string(),
            completed_stages: 2,
            total_stages: 5,
            status_message: "Touch the sensor...".to_string(),
        };
        assert!(apply_enroll_signal_to_state(
            &mut state,
            "right-index-finger",
            EnrollSignal::StagePassed,
            true,
        ));
        assert!(!state.busy);
        assert_eq!(
            state.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "right-index-finger".to_string(),
                message: "Enrollment ended unexpectedly".to_string(),
            }
        );
    }

    #[test]
    fn parse_num_enroll_stages_falls_back_on_negative_or_zero() {
        assert_eq!(parse_num_enroll_stages(-1), DEFAULT_ENROLL_STAGES);
        assert_eq!(parse_num_enroll_stages(0), DEFAULT_ENROLL_STAGES);
        assert_eq!(parse_num_enroll_stages(1), 1);
        assert_eq!(parse_num_enroll_stages(8), 8);
    }

    #[test]
    fn is_unknown_method_error_matches_only_unknown_method() {
        let dummy_msg = zbus::Message::method_call("/test", "Ping")
            .build(&())
            .expect("valid dummy message");

        let unknown_fdo =
            zbus::Error::FDO(Box::new(zbus::fdo::Error::UnknownMethod("missing".to_string())));
        assert!(is_unknown_method_error(&unknown_fdo));

        let other_fdo =
            zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied("denied".to_string())));
        assert!(!is_unknown_method_error(&other_fdo));

        let unknown_name =
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.UnknownMethod")
                .unwrap();
        let unknown_method_err = zbus::Error::MethodError(unknown_name, None, dummy_msg.clone());
        assert!(is_unknown_method_error(&unknown_method_err));

        let access_denied_name =
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.AccessDenied")
                .unwrap();
        let access_denied_err = zbus::Error::MethodError(access_denied_name, None, dummy_msg);
        assert!(!is_unknown_method_error(&access_denied_err));

        let no_enrolled_name =
            zbus::names::OwnedErrorName::try_from(FPRINT_ERROR_NO_ENROLLED_PRINTS).unwrap();
        let no_enrolled_err = zbus::Error::MethodError(
            no_enrolled_name,
            None,
            zbus::Message::method_call("/test", "Ping")
                .build(&())
                .unwrap(),
        );
        assert!(!is_unknown_method_error(&no_enrolled_err));
    }
}
