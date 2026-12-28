use std::{
    ffi::c_void,
    os::fd::{AsRawFd, OwnedFd},
    sync::mpsc,
};

use {
    futures_lite::{future, stream::StreamExt},
    zbus::{Connection, MatchRule, OwnedObjectPath},
};

pub const FPRINT_DEST: &str = "net.reactivated.Fprint";
pub const FPRINT_MANAGER_PATH: &str = "/net/reactivated/Fprint/Manager";
pub const FPRINT_MANAGER_IFACE: &str = "net.reactivated.Fprint.Manager";
pub const FPRINT_DEVICE_IFACE: &str = "net.reactivated.Fprint.Device";
pub const FPRINT_ERROR_NO_ENROLLED_PRINTS: &str = "net.reactivated.Fprint.Error.NoEnrolledPrints";

/// Canonical fprintd finger identifiers and user-facing labels.
pub const FPRINT_FINGERS: &[(&str, &str)] = &[
    ("right-index-finger", "Right Index Finger"),
    ("right-thumb", "Right Thumb"),
    ("right-middle-finger", "Right Middle Finger"),
    ("right-ring-finger", "Right Ring Finger"),
    ("right-little-finger", "Right Little Finger"),
    ("left-index-finger", "Left Index Finger"),
    ("left-thumb", "Left Thumb"),
    ("left-middle-finger", "Left Middle Finger"),
    ("left-ring-finger", "Left Ring Finger"),
    ("left-little-finger", "Left Little Finger"),
];

/// Returns the user-facing label for a `fprintd` finger identifier, falling back to `id`.
pub fn finger_display_name(id: &str) -> &str {
    FPRINT_FINGERS
        .iter()
        .find_map(|(finger_id, label)| (*finger_id == id).then_some(*label))
        .unwrap_or(id)
}

/// Parsed `net.reactivated.Fprint.Device.VerifyStatus` signal result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifySignal {
    Match,
    NoMatch,
    Retry(String),
    Disconnected,
    UnknownError(String),
}

/// Parsed `net.reactivated.Fprint.Device.EnrollStatus` signal result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnrollSignal {
    StagePassed,
    Completed,
    Failed,
    Retry(String),
    Disconnected,
    UnknownError(String),
}

/// Parses a `net.reactivated.Fprint.Device.VerifyStatus` result string.
pub fn parse_verify_status(result: &str) -> VerifySignal {
    match result {
        "verify-match" => VerifySignal::Match,
        "verify-no-match" => VerifySignal::NoMatch,
        "verify-retry-scan" => VerifySignal::Retry("Scan failed — try again".to_string()),
        "verify-swipe-too-short" => VerifySignal::Retry("Swipe too short — try again".to_string()),
        "verify-too-fast" => VerifySignal::Retry("Swipe too fast — try again".to_string()),
        "verify-finger-not-centered" => {
            VerifySignal::Retry("Finger not centered — try again".to_string())
        }
        "verify-remove-and-retry" => VerifySignal::Retry("Remove finger and try again".to_string()),
        "verify-disconnected" => VerifySignal::Disconnected,
        "verify-unknown-error" => {
            VerifySignal::UnknownError("Fingerprint verification failed".to_string())
        }
        other => VerifySignal::UnknownError(other.to_string()),
    }
}

/// Parses a `net.reactivated.Fprint.Device.EnrollStatus` result string.
pub fn parse_enroll_status(result: &str) -> EnrollSignal {
    match result {
        "enroll-stage-passed" => EnrollSignal::StagePassed,
        "enroll-completed" => EnrollSignal::Completed,
        "enroll-failed" => EnrollSignal::Failed,
        "enroll-retry-scan" => EnrollSignal::Retry("Scan failed — try again".to_string()),
        "enroll-swipe-too-short" => EnrollSignal::Retry("Swipe too short — try again".to_string()),
        "enroll-too-fast" => EnrollSignal::Retry("Swipe too fast — try again".to_string()),
        "enroll-data-full" => EnrollSignal::UnknownError(
            "Sensor storage is full — delete existing fingerprints first".to_string(),
        ),
        "enroll-duplicate" => {
            EnrollSignal::UnknownError("This finger is already enrolled".to_string())
        }
        "enroll-finger-not-centered" => {
            EnrollSignal::Retry("Finger not centered — try again".to_string())
        }
        "enroll-remove-and-retry" => EnrollSignal::Retry("Remove finger and try again".to_string()),
        "enroll-disconnected" => EnrollSignal::Disconnected,
        "enroll-unknown-error" => {
            EnrollSignal::UnknownError("Fingerprint enrollment failed".to_string())
        }
        other => EnrollSignal::UnknownError(other.to_string()),
    }
}

/// Events emitted by [`FprintVerifySession`] to `tema-lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FprintVerifyEvent {
    /// Device claimed and actively waiting for a finger scan.
    Ready,
    /// User's finger matched; device has been stopped and released.
    Matched,
    /// Non-fatal feedback (no match or retry hint); verification continues or restarts.
    Status(String),
    /// Device stopped and released so PAM may safely authenticate.
    ReleasedForPam,
    /// No sensor, no enrolled fingers for this user, or fatal D-Bus error.
    Unavailable,
}

/// Commands sent from `tema-lock` to the [`FprintVerifySession`] worker thread.
#[derive(Debug)]
pub enum FprintVerifyCommand {
    /// Stop verification and release the device, then emit `FprintVerifyEvent::ReleasedForPam`.
    SuspendForPam,
    /// Re-claim the device and resume `VerifyStart("any")` after PAM failure/cancel.
    Resume,
    /// Cleanly stop, release, and exit the worker thread.
    Stop,
}

/// Standalone system-bus `net.reactivated.Fprint` verification worker for `tema-lock`.
pub struct FprintVerifySession {
    cmd_tx: async_channel::Sender<FprintVerifyCommand>,
    event_rx: mpsc::Receiver<FprintVerifyEvent>,
    worker: Option<std::thread::JoinHandle<()>>,
}

fn wake_fd(fd: Option<&OwnedFd>) {
    let Some(fd) = fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast::<c_void>(), 1) };
        if rc >= 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

fn send_event(
    tx: &mpsc::Sender<FprintVerifyEvent>,
    wakeup_fd: Option<&OwnedFd>,
    event: FprintVerifyEvent,
) {
    if tx.send(event).is_ok() {
        wake_fd(wakeup_fd);
    }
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

async fn list_enrolled_fingers(
    conn: &Connection,
    device_path: &OwnedObjectPath,
    username: &str,
) -> Result<Vec<String>, zbus::Error> {
    let reply = conn
        .call_method(
            Some(FPRINT_DEST),
            device_path.as_ref(),
            Some(FPRINT_DEVICE_IFACE),
            "ListEnrolledFingers",
            &(username,),
        )
        .await?;
    reply.body().deserialize::<Vec<String>>()
}

async fn claim_device(
    conn: &Connection,
    device_path: &OwnedObjectPath,
    username: &str,
) -> Result<(), zbus::Error> {
    conn.call_method(
        Some(FPRINT_DEST),
        device_path.as_ref(),
        Some(FPRINT_DEVICE_IFACE),
        "Claim",
        &(username,),
    )
    .await?;
    Ok(())
}

async fn verify_start(conn: &Connection, device_path: &OwnedObjectPath) -> Result<(), zbus::Error> {
    conn.call_method(
        Some(FPRINT_DEST),
        device_path.as_ref(),
        Some(FPRINT_DEVICE_IFACE),
        "VerifyStart",
        &("any",),
    )
    .await?;
    Ok(())
}

async fn verify_stop(conn: &Connection, device_path: &OwnedObjectPath) -> Result<(), zbus::Error> {
    conn.call_method(
        Some(FPRINT_DEST),
        device_path.as_ref(),
        Some(FPRINT_DEVICE_IFACE),
        "VerifyStop",
        &(),
    )
    .await?;
    Ok(())
}

async fn release_device(
    conn: &Connection,
    device_path: &OwnedObjectPath,
) -> Result<(), zbus::Error> {
    conn.call_method(
        Some(FPRINT_DEST),
        device_path.as_ref(),
        Some(FPRINT_DEVICE_IFACE),
        "Release",
        &(),
    )
    .await?;
    Ok(())
}

async fn claim_and_start_verify(
    conn: &Connection,
    device_path: &OwnedObjectPath,
    username: &str,
) -> Result<(), zbus::Error> {
    claim_device(conn, device_path, username).await?;
    if let Err(err) = verify_start(conn, device_path).await {
        let _ = release_device(conn, device_path).await;
        return Err(err);
    }
    Ok(())
}

async fn stop_and_release(conn: &Connection, device_path: &OwnedObjectPath) {
    let _ = verify_stop(conn, device_path).await;
    let _ = release_device(conn, device_path).await;
}

enum WorkerLoopEvent {
    Cmd(Result<FprintVerifyCommand, async_channel::RecvError>),
    Signal(Option<Result<zbus::Message, zbus::Error>>),
}

async fn run_verify_worker(
    username: String,
    wakeup_fd: Option<OwnedFd>,
    cmd_rx: async_channel::Receiver<FprintVerifyCommand>,
    event_tx: mpsc::Sender<FprintVerifyEvent>,
) {
    let conn = match Connection::system().await {
        Ok(conn) => conn,
        Err(err) => {
            log::debug!("fprintd verify: system D-Bus unavailable: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
    };

    let device_path = match get_default_device(&conn).await {
        Ok(path) => path,
        Err(err) => {
            log::debug!("fprintd verify: GetDefaultDevice failed: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
    };

    match list_enrolled_fingers(&conn, &device_path, &username).await {
        Ok(fingers) if !fingers.is_empty() => {}
        Ok(_) => {
            log::debug!("fprintd verify: no enrolled fingers for {username}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
        Err(err) => {
            log::debug!("fprintd verify: ListEnrolledFingers failed: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
    }

    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(FPRINT_DEST)
        .path(device_path.as_ref())
        .interface(FPRINT_DEVICE_IFACE)
        .member("VerifyStatus")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            log::debug!("fprintd verify: VerifyStatus match rule failed: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
    };

    let mut verify_stream = match zbus::MessageStream::for_match_rule(rule, &conn, None).await {
        Ok(stream) => stream,
        Err(err) => {
            log::debug!("fprintd verify: MessageStream::for_match_rule failed: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
    };

    // Drain queued commands before claiming so an early SuspendForPam or Stop never races Claim().
    let mut suspended = false;
    loop {
        match cmd_rx.try_recv() {
            Ok(FprintVerifyCommand::Stop) | Err(async_channel::TryRecvError::Closed) => return,
            Ok(FprintVerifyCommand::SuspendForPam) => {
                suspended = true;
            }
            Ok(FprintVerifyCommand::Resume) => {
                suspended = false;
            }
            Err(async_channel::TryRecvError::Empty) => break,
        }
    }

    if suspended {
        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::ReleasedForPam);
    } else {
        if let Err(err) = claim_and_start_verify(&conn, &device_path, &username).await {
            log::debug!("fprintd verify: initial Claim/VerifyStart failed: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Ready);
    }

    loop {
        let ev = future::or(async { WorkerLoopEvent::Cmd(cmd_rx.recv().await) }, async {
            WorkerLoopEvent::Signal(verify_stream.next().await)
        })
        .await;

        match ev {
            WorkerLoopEvent::Signal(None) => {
                if !suspended {
                    stop_and_release(&conn, &device_path).await;
                }
                send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
                break;
            }
            WorkerLoopEvent::Signal(Some(msg_res)) => {
                if suspended {
                    // Drain stale or concurrent pam_fprintd broadcasts without acting on them.
                    continue;
                }
                let Ok(msg) = msg_res else {
                    continue;
                };
                let Ok((result, done)) = msg.body().deserialize::<(String, bool)>() else {
                    continue;
                };
                match parse_verify_status(&result) {
                    VerifySignal::Match => {
                        stop_and_release(&conn, &device_path).await;
                        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Matched);
                        break;
                    }
                    VerifySignal::NoMatch => {
                        send_event(
                            &event_tx,
                            wakeup_fd.as_ref(),
                            FprintVerifyEvent::Status(
                                "Fingerprint did not match — try again".to_string(),
                            ),
                        );
                        if done {
                            let _ = verify_stop(&conn, &device_path).await;
                            if let Err(err) = verify_start(&conn, &device_path).await {
                                log::debug!("fprintd verify: VerifyStart restart failed: {err}");
                                let _ = release_device(&conn, &device_path).await;
                                send_event(
                                    &event_tx,
                                    wakeup_fd.as_ref(),
                                    FprintVerifyEvent::Unavailable,
                                );
                                break;
                            }
                        }
                    }
                    VerifySignal::Retry(hint) => {
                        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Status(hint));
                        if done {
                            let _ = verify_stop(&conn, &device_path).await;
                            if let Err(err) = verify_start(&conn, &device_path).await {
                                log::debug!("fprintd verify: VerifyStart restart failed: {err}");
                                let _ = release_device(&conn, &device_path).await;
                                send_event(
                                    &event_tx,
                                    wakeup_fd.as_ref(),
                                    FprintVerifyEvent::Unavailable,
                                );
                                break;
                            }
                        }
                    }
                    VerifySignal::Disconnected | VerifySignal::UnknownError(_) => {
                        stop_and_release(&conn, &device_path).await;
                        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
                        break;
                    }
                }
            }
            WorkerLoopEvent::Cmd(Ok(FprintVerifyCommand::SuspendForPam)) => {
                if !suspended {
                    stop_and_release(&conn, &device_path).await;
                    suspended = true;
                }
                send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::ReleasedForPam);
            }
            WorkerLoopEvent::Cmd(Ok(FprintVerifyCommand::Resume)) => {
                if suspended {
                    // Discard any buffered VerifyStatus broadcasts emitted while PAM owned the device.
                    while let Some(Some(_)) = future::poll_once(verify_stream.next()).await {}
                    match claim_and_start_verify(&conn, &device_path, &username).await {
                        Ok(()) => {
                            suspended = false;
                            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Ready);
                        }
                        Err(err) => {
                            log::debug!("fprintd verify: Resume Claim/VerifyStart failed: {err}");
                            send_event(
                                &event_tx,
                                wakeup_fd.as_ref(),
                                FprintVerifyEvent::Unavailable,
                            );
                            break;
                        }
                    }
                }
            }
            WorkerLoopEvent::Cmd(Ok(FprintVerifyCommand::Stop)) | WorkerLoopEvent::Cmd(Err(_)) => {
                if !suspended {
                    stop_and_release(&conn, &device_path).await;
                }
                break;
            }
        }
    }
}

impl FprintVerifySession {
    /// Spawns the background system-bus verification worker for `username`.
    pub fn start(username: String, wakeup_fd: Option<OwnedFd>) -> Self {
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = mpsc::channel();
        let event_tx_worker = event_tx.clone();
        let worker = std::thread::Builder::new()
            .name("tema-fprintd-verify".to_string())
            .spawn(move || {
                future::block_on(run_verify_worker(username, wakeup_fd, cmd_rx, event_tx_worker));
            })
            .ok();
        if worker.is_none() {
            let _ = event_tx.send(FprintVerifyEvent::Unavailable);
        }
        Self { cmd_tx, event_rx, worker }
    }

    /// Polls for the next verification event without blocking.
    pub fn try_recv(&self) -> Result<FprintVerifyEvent, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }

    /// Requests `VerifyStop` + `Release` so PAM can safely claim the fingerprint reader.
    pub fn suspend_for_pam(&self) {
        let _ = self.cmd_tx.try_send(FprintVerifyCommand::SuspendForPam);
    }

    /// Re-claims the fingerprint reader and restarts verification after PAM fails or cancels.
    pub fn resume(&self) {
        let _ = self.cmd_tx.try_send(FprintVerifyCommand::Resume);
    }

    /// Stops verification, releases the device, and joins the worker thread.
    pub fn stop(&mut self) {
        let _ = self.cmd_tx.try_send(FprintVerifyCommand::Stop);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub fn from_channels_for_test(
        cmd_tx: async_channel::Sender<FprintVerifyCommand>,
        event_rx: mpsc::Receiver<FprintVerifyEvent>,
    ) -> Self {
        Self { cmd_tx, event_rx, worker: None }
    }
}

impl Drop for FprintVerifySession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_verify_status_maps_all_standard_fprintd_strings() {
        assert_eq!(parse_verify_status("verify-match"), VerifySignal::Match);
        assert_eq!(parse_verify_status("verify-no-match"), VerifySignal::NoMatch);
        assert!(
            matches!(parse_verify_status("verify-retry-scan"), VerifySignal::Retry(m) if !m.is_empty())
        );
        assert!(matches!(
            parse_verify_status("verify-swipe-too-short"),
            VerifySignal::Retry(m) if !m.is_empty()
        ));
        assert!(matches!(
            parse_verify_status("verify-finger-not-centered"),
            VerifySignal::Retry(m) if !m.is_empty()
        ));
        assert!(matches!(
            parse_verify_status("verify-remove-and-retry"),
            VerifySignal::Retry(m) if !m.is_empty()
        ));
        assert_eq!(parse_verify_status("verify-disconnected"), VerifySignal::Disconnected);
        assert!(matches!(
            parse_verify_status("verify-unknown-error"),
            VerifySignal::UnknownError(m) if !m.is_empty()
        ));
        assert_eq!(
            parse_verify_status("verify-custom"),
            VerifySignal::UnknownError("verify-custom".to_string())
        );
    }

    #[test]
    fn parse_enroll_status_maps_all_standard_fprintd_strings() {
        assert_eq!(parse_enroll_status("enroll-stage-passed"), EnrollSignal::StagePassed);
        assert_eq!(parse_enroll_status("enroll-completed"), EnrollSignal::Completed);
        assert_eq!(parse_enroll_status("enroll-failed"), EnrollSignal::Failed);
        assert!(
            matches!(parse_enroll_status("enroll-retry-scan"), EnrollSignal::Retry(m) if !m.is_empty())
        );
        assert!(matches!(
            parse_enroll_status("enroll-swipe-too-short"),
            EnrollSignal::Retry(m) if !m.is_empty()
        ));
        assert!(matches!(
            parse_enroll_status("enroll-finger-not-centered"),
            EnrollSignal::Retry(m) if !m.is_empty()
        ));
        assert!(matches!(
            parse_enroll_status("enroll-remove-and-retry"),
            EnrollSignal::Retry(m) if !m.is_empty()
        ));
        assert_eq!(parse_enroll_status("enroll-disconnected"), EnrollSignal::Disconnected);
        assert!(matches!(
            parse_enroll_status("enroll-unknown-error"),
            EnrollSignal::UnknownError(m) if !m.is_empty()
        ));
        assert_eq!(
            parse_enroll_status("enroll-custom"),
            EnrollSignal::UnknownError("enroll-custom".to_string())
        );
    }

    #[test]
    fn finger_display_name_maps_known_and_preserves_unknown() {
        for (id, label) in FPRINT_FINGERS {
            assert_eq!(finger_display_name(id), *label);
        }
        assert_eq!(finger_display_name("unknown-finger"), "unknown-finger");
    }

    #[test]
    fn session_from_channels_sends_commands_and_drops_cleanly() {
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = mpsc::channel();
        let mut session = FprintVerifySession::from_channels_for_test(cmd_tx, event_rx);

        event_tx.send(FprintVerifyEvent::Ready).unwrap();
        assert_eq!(session.try_recv(), Ok(FprintVerifyEvent::Ready));

        session.suspend_for_pam();
        session.resume();
        session.stop();
        drop(session);

        assert!(matches!(cmd_rx.try_recv(), Ok(FprintVerifyCommand::SuspendForPam)));
        assert!(matches!(cmd_rx.try_recv(), Ok(FprintVerifyCommand::Resume)));
        assert!(matches!(cmd_rx.try_recv(), Ok(FprintVerifyCommand::Stop)));
        assert!(matches!(cmd_rx.try_recv(), Ok(FprintVerifyCommand::Stop)));
    }

    #[test]
    fn parse_verify_and_enroll_handle_too_fast_data_full_and_duplicate() {
        assert_eq!(
            parse_verify_status("verify-too-fast"),
            VerifySignal::Retry("Swipe too fast — try again".to_string())
        );
        assert_eq!(
            parse_enroll_status("enroll-too-fast"),
            EnrollSignal::Retry("Swipe too fast — try again".to_string())
        );
        assert_eq!(
            parse_enroll_status("enroll-data-full"),
            EnrollSignal::UnknownError(
                "Sensor storage is full — delete existing fingerprints first".to_string()
            )
        );
        assert_eq!(
            parse_enroll_status("enroll-duplicate"),
            EnrollSignal::UnknownError("This finger is already enrolled".to_string())
        );
    }
}
