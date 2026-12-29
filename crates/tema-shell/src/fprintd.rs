use std::{
    ffi::c_void,
    ops::ControlFlow,
    os::fd::{AsRawFd, OwnedFd},
    sync::mpsc::{self, TryRecvError},
    time::Duration,
};

use tema_dbus::{
    blocking::BlockingClient,
    bus,
    wire::{Message, Value, WireError},
    DbusError, ReceivedMessage,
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

const FPRINT_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const FPRINT_STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Standalone system-bus `net.reactivated.Fprint` verification worker for `tema-lock`.
pub struct FprintVerifySession {
    cmd_tx: mpsc::Sender<FprintVerifyCommand>,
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

fn get_default_device(client: &mut BlockingClient) -> Result<String, DbusError> {
    let reply = client.call(
        Message::method_call(
            FPRINT_DEST,
            FPRINT_MANAGER_PATH,
            FPRINT_MANAGER_IFACE,
            "GetDefaultDevice",
        ),
        &[],
        FPRINT_CALL_TIMEOUT,
    )?;
    match reply.msg.body.as_slice() {
        [Value::ObjectPath(path)] => Ok(path.clone()),
        _ => Err(DbusError::Wire(WireError::InvalidSignature(
            "expected single object path (o)".to_string(),
        ))),
    }
}

fn list_enrolled_fingers(
    client: &mut BlockingClient,
    device_path: &str,
    username: &str,
) -> Result<Vec<String>, DbusError> {
    let reply = client.call(
        Message::method_call(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, "ListEnrolledFingers")
            .arg(username),
        &[],
        FPRINT_CALL_TIMEOUT,
    )?;
    Ok(bus::decode_string_array_reply(&reply.msg)?)
}

fn claim_device(
    client: &mut BlockingClient,
    device_path: &str,
    username: &str,
) -> Result<(), DbusError> {
    client.call(
        Message::method_call(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, "Claim").arg(username),
        &[],
        FPRINT_CALL_TIMEOUT,
    )?;
    Ok(())
}

fn verify_start(client: &mut BlockingClient, device_path: &str) -> Result<(), DbusError> {
    client.call(
        Message::method_call(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, "VerifyStart")
            .arg("any"),
        &[],
        FPRINT_CALL_TIMEOUT,
    )?;
    Ok(())
}

fn verify_stop(client: &mut BlockingClient, device_path: &str) -> Result<(), DbusError> {
    client.call(
        Message::method_call(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, "VerifyStop"),
        &[],
        FPRINT_STOP_TIMEOUT,
    )?;
    Ok(())
}

fn release_device(client: &mut BlockingClient, device_path: &str) -> Result<(), DbusError> {
    client.call(
        Message::method_call(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, "Release"),
        &[],
        FPRINT_STOP_TIMEOUT,
    )?;
    Ok(())
}

fn claim_and_start_verify(
    client: &mut BlockingClient,
    device_path: &str,
    username: &str,
) -> Result<(), DbusError> {
    claim_device(client, device_path, username)?;
    if let Err(err) = verify_start(client, device_path) {
        let _ = release_device(client, device_path);
        return Err(err);
    }
    Ok(())
}

fn stop_and_release(client: &mut BlockingClient, device_path: &str) {
    let _ = verify_stop(client, device_path);
    let _ = release_device(client, device_path);
}

fn restart_verify_after_done(
    client: &mut BlockingClient,
    device_path: &str,
    event_tx: &mpsc::Sender<FprintVerifyEvent>,
    wakeup_fd: Option<&OwnedFd>,
) -> bool {
    let _ = verify_stop(client, device_path);
    if let Err(err) = verify_start(client, device_path) {
        log::debug!("fprintd verify: VerifyStart restart failed: {err}");
        let _ = release_device(client, device_path);
        send_event(event_tx, wakeup_fd, FprintVerifyEvent::Unavailable);
        return false;
    }
    true
}

fn run_verify_worker(
    username: String,
    wakeup_fd: Option<OwnedFd>,
    cmd_rx: mpsc::Receiver<FprintVerifyCommand>,
    event_tx: mpsc::Sender<FprintVerifyEvent>,
) {
    let mut client = match BlockingClient::connect_system(FPRINT_CALL_TIMEOUT) {
        Ok(client) => client,
        Err(err) => {
            log::debug!("fprintd verify: system D-Bus unavailable: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
    };

    let device_path = match get_default_device(&mut client) {
        Ok(path) => path,
        Err(err) => {
            log::debug!("fprintd verify: GetDefaultDevice failed: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
    };

    match list_enrolled_fingers(&mut client, &device_path, &username) {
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

    let match_rule = format!(
        "type='signal',sender='{FPRINT_DEST}',path='{device_path}',interface='{FPRINT_DEVICE_IFACE}',member='VerifyStatus'"
    );
    if let Err(err) = client.add_match(&match_rule, FPRINT_CALL_TIMEOUT) {
        log::debug!("fprintd verify: VerifyStatus add_match failed: {err}");
        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
        return;
    }

    let is_verify_status = |rm: &ReceivedMessage| {
        rm.msg.path() == Some(device_path.as_str())
            && rm.msg.interface() == Some(FPRINT_DEVICE_IFACE)
            && rm.msg.member() == Some("VerifyStatus")
    };

    // Drain queued commands before claiming so an early SuspendForPam or Stop never races Claim().
    let mut suspended = false;
    loop {
        match cmd_rx.try_recv() {
            Ok(FprintVerifyCommand::Stop) | Err(TryRecvError::Disconnected) => return,
            Ok(FprintVerifyCommand::SuspendForPam) => {
                suspended = true;
            }
            Ok(FprintVerifyCommand::Resume) => {
                suspended = false;
            }
            Err(TryRecvError::Empty) => break,
        }
    }

    if suspended {
        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::ReleasedForPam);
    } else {
        if let Err(err) = claim_and_start_verify(&mut client, &device_path, &username) {
            log::debug!("fprintd verify: initial Claim/VerifyStart failed: {err}");
            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
            return;
        }
        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Ready);
    }

    let handle_cmd = |cmd: Option<FprintVerifyCommand>,
                      client: &mut BlockingClient,
                      suspended: &mut bool|
     -> ControlFlow<()> {
        match cmd {
            None | Some(FprintVerifyCommand::Stop) => {
                if !*suspended {
                    stop_and_release(client, &device_path);
                }
                ControlFlow::Break(())
            }
            Some(FprintVerifyCommand::SuspendForPam) => {
                if !*suspended {
                    stop_and_release(client, &device_path);
                    *suspended = true;
                }
                send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::ReleasedForPam);
                ControlFlow::Continue(())
            }
            Some(FprintVerifyCommand::Resume) => {
                if *suspended {
                    // Discard any buffered VerifyStatus broadcasts emitted while PAM owned the device.
                    while let Ok(Some(_)) =
                        client.wait_for_signal(is_verify_status, Some(Duration::ZERO))
                    {
                    }
                    match claim_and_start_verify(client, &device_path, &username) {
                        Ok(()) => {
                            *suspended = false;
                            send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Ready);
                            ControlFlow::Continue(())
                        }
                        Err(err) => {
                            log::debug!("fprintd verify: Resume Claim/VerifyStart failed: {err}");
                            send_event(
                                &event_tx,
                                wakeup_fd.as_ref(),
                                FprintVerifyEvent::Unavailable,
                            );
                            ControlFlow::Break(())
                        }
                    }
                } else {
                    ControlFlow::Continue(())
                }
            }
        }
    };

    'outer: loop {
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    if handle_cmd(Some(cmd), &mut client, &mut suspended).is_break() {
                        break 'outer;
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    let _ = handle_cmd(None, &mut client, &mut suspended);
                    break 'outer;
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        if suspended {
            let flow = match cmd_rx.recv() {
                Ok(cmd) => handle_cmd(Some(cmd), &mut client, &mut suspended),
                Err(_) => handle_cmd(None, &mut client, &mut suspended),
            };
            if flow.is_break() {
                break;
            }
            continue;
        }

        match client.wait_for_signal(is_verify_status, Some(Duration::from_millis(25))) {
            Ok(None) => continue,
            Err(_) => {
                stop_and_release(&mut client, &device_path);
                send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
                break;
            }
            Ok(Some(rm)) => {
                let [Value::String(result), Value::Boolean(done)] = rm.msg.body() else {
                    continue;
                };
                match parse_verify_status(result) {
                    VerifySignal::Match => {
                        stop_and_release(&mut client, &device_path);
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
                        if *done
                            && !restart_verify_after_done(
                                &mut client,
                                &device_path,
                                &event_tx,
                                wakeup_fd.as_ref(),
                            )
                        {
                            break;
                        }
                    }
                    VerifySignal::Retry(hint) => {
                        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Status(hint));
                        if *done
                            && !restart_verify_after_done(
                                &mut client,
                                &device_path,
                                &event_tx,
                                wakeup_fd.as_ref(),
                            )
                        {
                            break;
                        }
                    }
                    VerifySignal::Disconnected | VerifySignal::UnknownError(_) => {
                        stop_and_release(&mut client, &device_path);
                        send_event(&event_tx, wakeup_fd.as_ref(), FprintVerifyEvent::Unavailable);
                        break;
                    }
                }
            }
        }
    }
}

impl FprintVerifySession {
    /// Spawns the background system-bus verification worker for `username`.
    pub fn start(username: String, wakeup_fd: Option<OwnedFd>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let event_tx_worker = event_tx.clone();
        let worker = std::thread::Builder::new()
            .name("tema-fprintd-verify".to_string())
            .spawn(move || {
                run_verify_worker(username, wakeup_fd, cmd_rx, event_tx_worker);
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
        let _ = self.cmd_tx.send(FprintVerifyCommand::SuspendForPam);
    }

    /// Re-claims the fingerprint reader and restarts verification after PAM fails or cancels.
    pub fn resume(&self) {
        let _ = self.cmd_tx.send(FprintVerifyCommand::Resume);
    }

    /// Stops verification, releases the device, and joins the worker thread.
    pub fn stop(&mut self) {
        let _ = self.cmd_tx.send(FprintVerifyCommand::Stop);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub fn from_channels_for_test(
        cmd_tx: mpsc::Sender<FprintVerifyCommand>,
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
        let (cmd_tx, cmd_rx) = mpsc::channel();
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
