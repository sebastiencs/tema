use std::sync::Arc;

use {
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, MessageType, Value, WireError},
        DbusError,
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{SessionState, DBUS_CALL_TIMEOUT, DBUS_INTERACTIVE_TIMEOUT},
        update_snapshot,
    },
    crate::fprintd::{
        parse_enroll_status, EnrollSignal, FPRINT_DEST, FPRINT_DEVICE_IFACE,
        FPRINT_ERROR_NO_ENROLLED_PRINTS, FPRINT_MANAGER_IFACE, FPRINT_MANAGER_PATH,
    },
};

const DEFAULT_ENROLL_STAGES: u32 = 5;
const DBUS_ERROR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";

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

/// Commands dispatched to [`FprintModel`] in `SettingsClient` mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FingerprintCommand {
    Refresh,
    StartEnroll(String),
    CancelAndRelease,
    DeleteAll,
}

#[derive(Debug)]
pub(super) enum FprintAction {
    Command(FingerprintCommand),
    Signal(Arc<Message>),
    Disconnected,
    Stop,
    RefreshGetDeviceReply {
        gen: u64,
        result: CallResult,
    },
    RefreshNumStagesReply {
        gen: u64,
        result: CallResult,
    },
    RefreshScanTypeReply {
        gen: u64,
        result: CallResult,
    },
    RefreshListFingersReply {
        gen: u64,
        result: CallResult,
    },
    StartEnrollGetDeviceReply {
        gen: u64,
        finger: String,
        result: CallResult,
    },
    StartEnrollAddMatchReply {
        gen: u64,
        finger: String,
        device_path: String,
        rule: String,
        result: CallResult,
    },
    StartEnrollClaimReply {
        gen: u64,
        finger: String,
        device_path: String,
        result: CallResult,
    },
    StartEnrollNumStagesReply {
        gen: u64,
        result: CallResult,
    },
    StartEnrollScanTypeReply {
        gen: u64,
        result: CallResult,
    },
    StartEnrollStartReply {
        gen: u64,
        finger: String,
        device_path: String,
        total_stages: u32,
        scan_type: String,
        result: CallResult,
    },
    DeleteGetDeviceReply {
        gen: u64,
        result: CallResult,
    },
    DeleteClaimReply {
        gen: u64,
        device_path: String,
        result: CallResult,
    },
    DeleteFingers2Reply {
        gen: u64,
        device_path: String,
        result: CallResult,
    },
    DeleteFingersLegacyReply {
        gen: u64,
        device_path: String,
        result: CallResult,
    },
    DeleteListFingersReply {
        gen: u64,
        delete_err: Option<String>,
        result: CallResult,
    },
    PostEnrollListFingersReply {
        gen: u64,
        result: CallResult,
    },
    CleanupReply {
        op: &'static str,
        result: CallResult,
    },
}

impl ModelAction for FprintAction {}

struct RefreshInFlight {
    gen: u64,
    pending_calls: usize,
    num_enroll_stages: u32,
    scan_type: String,
    fingers_res: Option<Result<Vec<String>, DbusError>>,
}

struct EnrollPropsInFlight {
    gen: u64,
    finger: String,
    device_path: String,
    num_enroll_stages: Option<u32>,
    scan_type: Option<String>,
}

/// Stateful lazy `net.reactivated.Fprint` enrollment model.
pub(super) struct FprintModel {
    claimed_device: Option<String>,
    enrolling_finger: Option<String>,
    enroll_match_rule: Option<String>,
    username: String,
    op_gen: u64,
    refresh: Option<RefreshInFlight>,
    enroll_props: Option<EnrollPropsInFlight>,
}

impl Model for FprintModel {
    type State = SessionState;
    type Action = FprintAction;
    const START: Option<Self::Action> = None;
    const STOP: Option<Self::Action> = Some(FprintAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            FprintAction::Command(cmd) => {
                self.handle_command(state, state.system_conn_id(), dispatcher, cmd);
            }
            FprintAction::Signal(msg) => {
                self.handle_signal(state, state.system_conn_id(), dispatcher, &msg);
            }
            FprintAction::Disconnected => {
                self.handle_disconnect(state);
            }
            FprintAction::Stop => {
                self.shutdown(state.system_conn_id(), dispatcher);
            }
            other => {
                self.handle_action(state, state.system_conn_id(), dispatcher, other);
            }
        }
        Ok(())
    }
}

impl FprintModel {
    pub(super) fn new() -> Self {
        Self {
            claimed_device: None,
            enrolling_finger: None,
            enroll_match_rule: None,
            username: crate::pam::current_username(),
            op_gen: 0,
            refresh: None,
            enroll_props: None,
        }
    }

    pub(super) fn shutdown(
        &mut self,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.release_if_claimed(conn_id, dispatcher);
    }

    pub(super) fn handle_disconnect(&mut self, state: &SessionState) {
        self.op_gen = self.op_gen.wrapping_add(1);
        self.refresh = None;
        self.enroll_props = None;
        self.claimed_device = None;
        self.enroll_match_rule = None;
        let finger = self.enrolling_finger.take();
        if let Some(finger) = finger {
            update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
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
        } else {
            set_busy(state, false);
        }
    }

    fn release_if_claimed(
        &mut self,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let was_enrolling = self.enrolling_finger.take().is_some();
        let claimed = self.claimed_device.take();
        let match_rule = self.enroll_match_rule.take();
        let Some(conn_id) = conn_id else {
            return;
        };
        if let Some(device_path) = claimed {
            if was_enrolling {
                dispatch_cleanup_interactive(
                    conn_id,
                    dispatcher,
                    msg_device_call(&device_path, "EnrollStop"),
                    "EnrollStop",
                );
            }
            dispatch_cleanup_interactive(
                conn_id,
                dispatcher,
                msg_device_call(&device_path, "Release"),
                "Release",
            );
        }
        if let Some(rule) = match_rule {
            dispatch_cleanup_bus(conn_id, dispatcher, bus::remove_match(&rule), "RemoveMatch");
        }
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: FingerprintCommand,
    ) {
        let Some(conn_id) = conn_id else {
            self.op_gen = self.op_gen.wrapping_add(1);
            self.refresh = None;
            self.enroll_props = None;
            self.release_if_claimed(None, dispatcher);
            update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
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

        self.op_gen = self.op_gen.wrapping_add(1);
        let gen = self.op_gen;
        self.refresh = None;
        self.enroll_props = None;

        match cmd {
            FingerprintCommand::Refresh => {
                set_busy(state, true);
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_get_default_device(),
                    move |result| FprintAction::RefreshGetDeviceReply { gen, result },
                );
            }
            FingerprintCommand::StartEnroll(finger) => {
                set_busy(state, true);
                self.release_if_claimed(Some(conn_id), dispatcher);
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_get_default_device(),
                    move |result| FprintAction::StartEnrollGetDeviceReply {
                        gen,
                        finger: finger.clone(),
                        result,
                    },
                );
            }
            FingerprintCommand::CancelAndRelease => {
                self.release_if_claimed(Some(conn_id), dispatcher);
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let prev = snap.fingerprint.clone();
                    if matches!(snap.fingerprint.enroll, FingerprintEnrollPhase::Enrolling { .. }) {
                        snap.fingerprint.enroll = FingerprintEnrollPhase::Idle;
                    }
                    snap.fingerprint.busy = false;
                    snap.fingerprint != prev
                });
            }
            FingerprintCommand::DeleteAll => {
                set_busy(state, true);
                self.release_if_claimed(Some(conn_id), dispatcher);
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_get_default_device(),
                    move |result| FprintAction::DeleteGetDeviceReply { gen, result },
                );
            }
        }
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: FprintAction,
    ) {
        match action {
            FprintAction::RefreshGetDeviceReply { gen, result } => {
                if gen != self.op_gen {
                    return;
                }
                let Ok(device_path) = decode_object_path_result(result) else {
                    self.release_if_claimed(conn_id, dispatcher);
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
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

                let Some(conn_id) = conn_id else {
                    return;
                };
                self.refresh = Some(RefreshInFlight {
                    gen,
                    pending_calls: 3,
                    num_enroll_stages: DEFAULT_ENROLL_STAGES,
                    scan_type: String::new(),
                    fingers_res: None,
                });
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_get_device_prop(&device_path, "num-enroll-stages"),
                    move |result| FprintAction::RefreshNumStagesReply { gen, result },
                );
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_get_device_prop(&device_path, "scan-type"),
                    move |result| FprintAction::RefreshScanTypeReply { gen, result },
                );
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_list_enrolled_fingers(&device_path, &self.username),
                    move |result| FprintAction::RefreshListFingersReply { gen, result },
                );
            }
            FprintAction::RefreshNumStagesReply { gen, result } => {
                let Some(refresh) = self.refresh.as_mut() else {
                    return;
                };
                if gen != self.op_gen || refresh.gen != gen {
                    return;
                }
                refresh.num_enroll_stages = decode_num_enroll_stages(result);
                refresh.pending_calls = refresh.pending_calls.saturating_sub(1);
                self.maybe_commit_refresh(state);
            }
            FprintAction::RefreshScanTypeReply { gen, result } => {
                let Some(refresh) = self.refresh.as_mut() else {
                    return;
                };
                if gen != self.op_gen || refresh.gen != gen {
                    return;
                }
                refresh.scan_type = decode_scan_type(result);
                refresh.pending_calls = refresh.pending_calls.saturating_sub(1);
                self.maybe_commit_refresh(state);
            }
            FprintAction::RefreshListFingersReply { gen, result } => {
                let Some(refresh) = self.refresh.as_mut() else {
                    return;
                };
                if gen != self.op_gen || refresh.gen != gen {
                    return;
                }
                refresh.fingers_res = Some(decode_list_enrolled_fingers_result(result));
                refresh.pending_calls = refresh.pending_calls.saturating_sub(1);
                self.maybe_commit_refresh(state);
            }
            FprintAction::StartEnrollGetDeviceReply { gen, finger, result } => {
                if gen != self.op_gen {
                    return;
                }
                let device_path = match decode_object_path_result(result) {
                    Ok(path) => path,
                    Err(err) => {
                        set_enroll_failed(state, finger, format_dbus_error(&err));
                        return;
                    }
                };
                let Some(conn_id) = conn_id else {
                    return;
                };
                let rule = enroll_match_rule(&device_path);
                let rule_for_reply = rule.clone();
                dispatch_bus_call(conn_id, dispatcher, bus::add_match(&rule), move |result| {
                    FprintAction::StartEnrollAddMatchReply {
                        gen,
                        finger: finger.clone(),
                        device_path: device_path.clone(),
                        rule: rule_for_reply.clone(),
                        result,
                    }
                });
            }
            FprintAction::StartEnrollAddMatchReply { gen, finger, device_path, rule, result } => {
                if gen != self.op_gen {
                    if result.is_ok() {
                        if let Some(conn_id) = conn_id {
                            dispatch_cleanup_bus(
                                conn_id,
                                dispatcher,
                                bus::remove_match(&rule),
                                "RemoveMatch",
                            );
                        }
                    }
                    return;
                }
                if let Err(err) = result {
                    set_enroll_failed(state, finger, format_dbus_error(&err));
                    return;
                }
                let Some(conn_id) = conn_id else {
                    return;
                };
                self.enroll_match_rule = Some(rule);
                let claim_msg = msg_device_call(&device_path, "Claim").arg(self.username.as_str());
                dispatch_fprint_call(conn_id, dispatcher, claim_msg, move |result| {
                    FprintAction::StartEnrollClaimReply {
                        gen,
                        finger: finger.clone(),
                        device_path: device_path.clone(),
                        result,
                    }
                });
            }
            FprintAction::StartEnrollClaimReply { gen, finger, device_path, result } => {
                if gen != self.op_gen {
                    if result.is_ok() {
                        if let Some(conn_id) = conn_id {
                            dispatch_cleanup_interactive(
                                conn_id,
                                dispatcher,
                                msg_device_call(&device_path, "Release"),
                                "Release",
                            );
                        }
                    }
                    return;
                }
                if let Err(err) = result {
                    if let (Some(conn_id), Some(rule)) = (conn_id, self.enroll_match_rule.take()) {
                        dispatch_cleanup_bus(
                            conn_id,
                            dispatcher,
                            bus::remove_match(&rule),
                            "RemoveMatch",
                        );
                    } else {
                        self.enroll_match_rule = None;
                    }
                    set_enroll_failed(state, finger, format_dbus_error(&err));
                    return;
                }
                let Some(conn_id) = conn_id else {
                    return;
                };
                self.claimed_device = Some(device_path.clone());
                self.enroll_props = Some(EnrollPropsInFlight {
                    gen,
                    finger,
                    device_path: device_path.clone(),
                    num_enroll_stages: None,
                    scan_type: None,
                });
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_get_device_prop(&device_path, "num-enroll-stages"),
                    move |result| FprintAction::StartEnrollNumStagesReply { gen, result },
                );
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_get_device_prop(&device_path, "scan-type"),
                    move |result| FprintAction::StartEnrollScanTypeReply { gen, result },
                );
            }
            FprintAction::StartEnrollNumStagesReply { gen, result } => {
                let Some(props) = self.enroll_props.as_mut() else {
                    return;
                };
                if gen != self.op_gen || props.gen != gen {
                    return;
                }
                props.num_enroll_stages = Some(decode_num_enroll_stages(result));
                self.maybe_start_enroll(conn_id, dispatcher);
            }
            FprintAction::StartEnrollScanTypeReply { gen, result } => {
                let Some(props) = self.enroll_props.as_mut() else {
                    return;
                };
                if gen != self.op_gen || props.gen != gen {
                    return;
                }
                props.scan_type = Some(decode_scan_type(result));
                self.maybe_start_enroll(conn_id, dispatcher);
            }
            FprintAction::StartEnrollStartReply {
                gen,
                finger,
                device_path,
                total_stages,
                scan_type,
                result,
            } => {
                if gen != self.op_gen {
                    if result.is_ok() {
                        if let Some(conn_id) = conn_id {
                            dispatch_cleanup_interactive(
                                conn_id,
                                dispatcher,
                                msg_device_call(&device_path, "EnrollStop"),
                                "EnrollStop",
                            );
                        }
                    }
                    return;
                }
                if let Err(err) = result {
                    self.claimed_device = None;
                    let rule = self.enroll_match_rule.take();
                    if let Some(conn_id) = conn_id {
                        dispatch_cleanup_interactive(
                            conn_id,
                            dispatcher,
                            msg_device_call(&device_path, "Release"),
                            "Release",
                        );
                        if let Some(rule) = rule {
                            dispatch_cleanup_bus(
                                conn_id,
                                dispatcher,
                                bus::remove_match(&rule),
                                "RemoveMatch",
                            );
                        }
                    }
                    set_enroll_failed(state, finger, format_dbus_error(&err));
                    return;
                }

                self.claimed_device = Some(device_path);
                self.enrolling_finger = Some(finger.clone());

                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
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
            FprintAction::DeleteGetDeviceReply { gen, result } => {
                if gen != self.op_gen {
                    return;
                }
                let device_path = match decode_object_path_result(result) {
                    Ok(path) => path,
                    Err(err) => {
                        update_snapshot(
                            &state.snapshot,
                            state.wakeup_write_fd.as_deref(),
                            |snap| {
                                let prev = snap.fingerprint.clone();
                                snap.fingerprint.probed = true;
                                snap.fingerprint.busy = false;
                                snap.fingerprint.error = Some(format_dbus_error(&err));
                                snap.fingerprint != prev
                            },
                        );
                        return;
                    }
                };
                let Some(conn_id) = conn_id else {
                    return;
                };
                let claim_msg = msg_device_call(&device_path, "Claim").arg(self.username.as_str());
                dispatch_fprint_call(conn_id, dispatcher, claim_msg, move |result| {
                    FprintAction::DeleteClaimReply { gen, device_path: device_path.clone(), result }
                });
            }
            FprintAction::DeleteClaimReply { gen, device_path, result } => {
                if gen != self.op_gen {
                    if result.is_ok() {
                        if let Some(conn_id) = conn_id {
                            dispatch_cleanup_interactive(
                                conn_id,
                                dispatcher,
                                msg_device_call(&device_path, "Release"),
                                "Release",
                            );
                        }
                    }
                    return;
                }
                if let Err(err) = result {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let prev = snap.fingerprint.clone();
                        snap.fingerprint.busy = false;
                        snap.fingerprint.error = Some(format_dbus_error(&err));
                        snap.fingerprint != prev
                    });
                    return;
                }
                let Some(conn_id) = conn_id else {
                    return;
                };
                self.claimed_device = Some(device_path.clone());
                dispatch_fprint_call(
                    conn_id,
                    dispatcher,
                    msg_device_call(&device_path, "DeleteEnrolledFingers2"),
                    move |result| FprintAction::DeleteFingers2Reply {
                        gen,
                        device_path: device_path.clone(),
                        result,
                    },
                );
            }
            FprintAction::DeleteFingers2Reply { gen, device_path, result } => {
                if gen != self.op_gen {
                    return;
                }
                match result {
                    Ok(_) => self.finish_delete_all(conn_id, dispatcher, gen, device_path, None),
                    Err(err) if is_no_enrolled_prints_error(&err) => {
                        self.finish_delete_all(conn_id, dispatcher, gen, device_path, None);
                    }
                    Err(err) if is_unknown_method_error(&err) => {
                        let Some(conn_id) = conn_id else {
                            return;
                        };
                        let legacy_msg = msg_device_call(&device_path, "DeleteEnrolledFingers")
                            .arg(self.username.as_str());
                        dispatch_fprint_call(conn_id, dispatcher, legacy_msg, move |result| {
                            FprintAction::DeleteFingersLegacyReply {
                                gen,
                                device_path: device_path.clone(),
                                result,
                            }
                        });
                    }
                    Err(err) => {
                        self.finish_delete_all(
                            conn_id,
                            dispatcher,
                            gen,
                            device_path,
                            Some(format_dbus_error(&err)),
                        );
                    }
                }
            }
            FprintAction::DeleteFingersLegacyReply { gen, device_path, result } => {
                if gen != self.op_gen {
                    return;
                }
                let delete_err = match result {
                    Ok(_) => None,
                    Err(err) if is_no_enrolled_prints_error(&err) => None,
                    Err(err) => Some(format_dbus_error(&err)),
                };
                self.finish_delete_all(conn_id, dispatcher, gen, device_path, delete_err);
            }
            FprintAction::DeleteListFingersReply { gen, delete_err, result } => {
                if gen != self.op_gen {
                    return;
                }
                let fingers_res = decode_list_enrolled_fingers_result(result);
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let prev = snap.fingerprint.clone();
                    snap.fingerprint.busy = false;
                    if let Ok(fingers) = fingers_res {
                        snap.fingerprint.enrolled_fingers = fingers;
                    }
                    match delete_err {
                        None => {
                            snap.fingerprint.error = None;
                            snap.fingerprint.enroll = FingerprintEnrollPhase::Idle;
                        }
                        Some(err_msg) => {
                            snap.fingerprint.error = Some(err_msg);
                        }
                    }
                    snap.fingerprint != prev
                });
            }
            FprintAction::PostEnrollListFingersReply { gen, result } => {
                if gen != self.op_gen {
                    return;
                }
                if let Ok(fingers) = decode_list_enrolled_fingers_result(result) {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.fingerprint.enrolled_fingers != fingers {
                            snap.fingerprint.enrolled_fingers = fingers;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            FprintAction::CleanupReply { op, result } => {
                if let Err(err) = result {
                    log::debug!("fprintd cleanup {op} failed: {err}");
                }
            }
            FprintAction::Command(_)
            | FprintAction::Signal(_)
            | FprintAction::Disconnected
            | FprintAction::Stop => {}
        }
    }

    pub(super) fn handle_signal(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) {
        if msg.kind != MessageType::Signal
            || msg.interface() != Some(FPRINT_DEVICE_IFACE)
            || msg.member() != Some("EnrollStatus")
        {
            return;
        }
        let Some(device_path) = self.claimed_device.clone() else {
            return;
        };
        if msg.path() != Some(device_path.as_str()) {
            return;
        }
        let Some(finger) = self.enrolling_finger.clone() else {
            return;
        };
        let [Value::String(result), Value::Boolean(done)] = msg.body() else {
            return;
        };

        let signal = parse_enroll_status(result);
        let is_completed = matches!(signal, EnrollSignal::Completed);
        let mut terminated = false;
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            let prev = snap.fingerprint.clone();
            terminated =
                apply_enroll_signal_to_state(&mut snap.fingerprint, &finger, signal, *done);
            snap.fingerprint != prev
        });

        if terminated {
            self.release_if_claimed(conn_id, dispatcher);
            if is_completed {
                if let Some(conn_id) = conn_id {
                    let gen = self.op_gen;
                    dispatch_fprint_call(
                        conn_id,
                        dispatcher,
                        msg_list_enrolled_fingers(&device_path, &self.username),
                        move |result| FprintAction::PostEnrollListFingersReply { gen, result },
                    );
                }
            }
        }
    }

    fn maybe_commit_refresh(&mut self, state: &SessionState) {
        if self
            .refresh
            .as_ref()
            .is_none_or(|in_flight| in_flight.pending_calls > 0)
        {
            return;
        }
        let refresh = self.refresh.take().unwrap();
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            let prev = snap.fingerprint.clone();
            snap.fingerprint.probed = true;
            snap.fingerprint.available = true;
            snap.fingerprint.num_enroll_stages = refresh.num_enroll_stages;
            snap.fingerprint.scan_type = refresh.scan_type;
            snap.fingerprint.busy = false;
            match refresh.fingers_res {
                Some(Ok(fingers)) => {
                    snap.fingerprint.enrolled_fingers = fingers;
                    snap.fingerprint.error = None;
                }
                Some(Err(err)) => {
                    snap.fingerprint.error = Some(format_dbus_error(&err));
                }
                None => {}
            }
            snap.fingerprint != prev
        });
    }

    fn maybe_start_enroll(
        &mut self,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let ready = self
            .enroll_props
            .as_ref()
            .is_some_and(|props| props.num_enroll_stages.is_some() && props.scan_type.is_some());
        if !ready {
            return;
        }
        let props = self.enroll_props.take().unwrap();
        let Some(conn_id) = conn_id else {
            return;
        };
        let gen = props.gen;
        let finger = props.finger;
        let device_path = props.device_path;
        let total_stages = props.num_enroll_stages.unwrap_or(DEFAULT_ENROLL_STAGES);
        let scan_type = props.scan_type.unwrap_or_default();
        let msg = msg_device_call(&device_path, "EnrollStart").arg(finger.as_str());
        dispatch_fprint_call(conn_id, dispatcher, msg, move |result| {
            FprintAction::StartEnrollStartReply {
                gen,
                finger: finger.clone(),
                device_path: device_path.clone(),
                total_stages,
                scan_type: scan_type.clone(),
                result,
            }
        });
    }

    fn finish_delete_all(
        &mut self,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        gen: u64,
        device_path: String,
        delete_err: Option<String>,
    ) {
        if self.claimed_device.as_deref() == Some(device_path.as_str()) {
            self.claimed_device = None;
        }
        let Some(conn_id) = conn_id else {
            return;
        };
        dispatch_cleanup_interactive(
            conn_id,
            dispatcher,
            msg_device_call(&device_path, "Release"),
            "Release",
        );
        dispatch_fprint_call(
            conn_id,
            dispatcher,
            msg_list_enrolled_fingers(&device_path, &self.username),
            move |result| FprintAction::DeleteListFingersReply {
                gen,
                delete_err: delete_err.clone(),
                result,
            },
        );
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

fn set_busy(state: &SessionState, busy: bool) {
    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
        let prev = snap.fingerprint.clone();
        snap.fingerprint.busy = busy;
        if busy {
            snap.fingerprint.error = None;
        }
        snap.fingerprint != prev
    });
}

fn set_enroll_failed(state: &SessionState, finger: String, message: String) {
    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
        let prev = snap.fingerprint.clone();
        snap.fingerprint.enroll = FingerprintEnrollPhase::Failed { finger, message };
        snap.fingerprint.busy = false;
        snap.fingerprint != prev
    });
}

fn is_no_enrolled_prints_error(err: &DbusError) -> bool {
    matches!(err, DbusError::RemoteError { name, .. } if name == FPRINT_ERROR_NO_ENROLLED_PRINTS)
}

fn is_unknown_method_error(err: &DbusError) -> bool {
    matches!(err, DbusError::RemoteError { name, .. } if name == DBUS_ERROR_UNKNOWN_METHOD)
}

fn parse_num_enroll_stages(raw: i32) -> u32 {
    if raw > 0 {
        raw as u32
    } else {
        DEFAULT_ENROLL_STAGES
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

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn decode_object_path_result(result: CallResult) -> Result<String, DbusError> {
    let reply = result?;
    match reply.msg.body() {
        [Value::ObjectPath(path)] => Ok(path.clone()),
        _ => Err(DbusError::Wire(WireError::InvalidSignature(
            "expected single object path (o)".to_string(),
        ))),
    }
}

fn decode_list_enrolled_fingers_result(result: CallResult) -> Result<Vec<String>, DbusError> {
    match result {
        Ok(reply) => bus::decode_string_array_reply(&reply.msg).map_err(DbusError::Wire),
        Err(err) if is_no_enrolled_prints_error(&err) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn decode_num_enroll_stages(result: CallResult) -> u32 {
    let Ok(reply) = result else {
        return DEFAULT_ENROLL_STAGES;
    };
    let Some(val) = reply.msg.body().first() else {
        return DEFAULT_ENROLL_STAGES;
    };
    match unwrap_variant(val) {
        Value::Int32(raw) => parse_num_enroll_stages(*raw),
        _ => DEFAULT_ENROLL_STAGES,
    }
}

fn decode_scan_type(result: CallResult) -> String {
    let Ok(reply) = result else {
        return String::new();
    };
    let Some(val) = reply.msg.body().first() else {
        return String::new();
    };
    match unwrap_variant(val) {
        Value::String(s) => s.clone(),
        Value::ObjectPath(p) => p.clone(),
        _ => String::new(),
    }
}

fn enroll_match_rule(device_path: &str) -> String {
    format!(
        "type='signal',sender='{FPRINT_DEST}',path='{device_path}',interface='{FPRINT_DEVICE_IFACE}',member='EnrollStatus'"
    )
}

fn msg_get_default_device() -> Message {
    Message::method_call(FPRINT_DEST, FPRINT_MANAGER_PATH, FPRINT_MANAGER_IFACE, "GetDefaultDevice")
}

fn msg_list_enrolled_fingers(device_path: &str, username: &str) -> Message {
    Message::method_call(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, "ListEnrolledFingers")
        .arg(username)
}

fn msg_get_device_prop(device_path: &str, prop: &str) -> Message {
    Message::property_get(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, prop)
}

fn msg_device_call(device_path: &str, method: &str) -> Message {
    Message::method_call(FPRINT_DEST, device_path, FPRINT_DEVICE_IFACE, method)
        .allow_interactive_auth()
}

fn dispatch_fprint_call(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
    map_fn: impl Fn(CallResult) -> FprintAction + 'static,
) {
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_INTERACTIVE_TIMEOUT,
            dispatch_to: Redispatcher::to::<FprintModel>(map_fn),
        },
    );
}

fn dispatch_bus_call(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
    map_fn: impl Fn(CallResult) -> FprintAction + 'static,
) {
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<FprintModel>(map_fn),
        },
    );
}

fn dispatch_cleanup_interactive(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
    op: &'static str,
) {
    dispatch_fprint_call(conn_id, dispatcher, msg, move |result| FprintAction::CleanupReply {
        op,
        result,
    });
}

fn dispatch_cleanup_bus(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
    op: &'static str,
) {
    dispatch_bus_call(conn_id, dispatcher, msg, move |result| FprintAction::CleanupReply {
        op,
        result,
    });
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::dbus::{
            create_wakeup_pipe, new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot,
        },
        std::{
            os::fd::{AsRawFd, OwnedFd},
            sync::Arc,
            time::Duration,
        },
        tema_dbus::{wire::FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, ReceivedMessage},
    };

    fn drain_wakeup_fd(read_fd: &OwnedFd) -> bool {
        let mut buf = [0u8; 64];
        let rc = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        rc > 0
    }

    const TEST_SYSTEM_CONN_ID: DbusConnectionId<SessionState> = DbusConnectionId::new(2);
    const TEST_DEVICE_PATH: &str = "/net/reactivated/Fprint/Device/0";

    fn make_state() -> (SessionState, OwnedFd) {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let state = SessionState::new_for_test(
            new_shared_snapshot(DbusSnapshot::default()),
            Some(Arc::new(write_fd)),
        );
        (state, read_fd)
    }

    fn take_calls(
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Vec<(Message, Duration, tema_runner::Redispatcher<CallResult>)> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(TEST_SYSTEM_CONN_ID)
            .into_iter()
            .filter_map(|action| match action {
                DbusAction::Call { msg, timeout, dispatch_to, .. } => {
                    Some((msg, timeout, dispatch_to))
                }
                _ => None,
            })
            .collect()
    }

    fn drain_actions(
        mgr: &mut FprintModel,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        for fprint_action in dispatcher.test_take_queued_actions::<FprintAction>() {
            mgr.handle_action(state, conn_id, dispatcher, fprint_action);
        }
    }

    fn ok_msg(body: Vec<Value>) -> CallResult {
        let mut msg = Message::method_return(1, None);
        for v in body {
            msg.add_value(v);
        }
        Ok(ReceivedMessage { msg, fds: Vec::new() })
    }

    fn err_msg(name: &str, message: &str) -> CallResult {
        Err(DbusError::RemoteError { name: name.to_string(), message: message.to_string() })
    }

    #[test]
    fn refresh_without_system_conn_marks_unavailable() {
        let (state, read_fd) = make_state();
        let mut mgr = FprintModel::new();
        let mut dispatcher = Dispatcher::default();

        mgr.handle_command(&state, None, &mut dispatcher, FingerprintCommand::Refresh);

        let fp = state.snapshot.lock().unwrap().fingerprint.clone();
        assert!(fp.probed);
        assert!(!fp.available);
        assert!(!fp.busy);
        assert!(fp.enrolled_fingers.is_empty());
        assert!(drain_wakeup_fd(&read_fd));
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
    fn handle_disconnect_transitions_enrolling_to_failed() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let snapshot = new_shared_snapshot(DbusSnapshot {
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
        });
        let state = SessionState::new_for_test(Arc::clone(&snapshot), Some(Arc::new(write_fd)));
        let mut mgr = FprintModel::new();
        mgr.enrolling_finger = Some("right-index-finger".to_string());
        mgr.claimed_device = Some(TEST_DEVICE_PATH.to_string());
        mgr.enroll_match_rule = Some(enroll_match_rule(TEST_DEVICE_PATH));

        mgr.handle_disconnect(&state);

        assert!(mgr.enrolling_finger.is_none());
        assert!(mgr.claimed_device.is_none());
        assert!(mgr.enroll_match_rule.is_none());
        let fp = snapshot.lock().unwrap().fingerprint.clone();
        assert!(!fp.busy);
        assert_eq!(
            fp.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "right-index-finger".to_string(),
                message: "Fingerprint enrollment connection interrupted".to_string(),
            }
        );
        assert!(drain_wakeup_fd(&read_fd));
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
        let unknown_err = DbusError::RemoteError {
            name: DBUS_ERROR_UNKNOWN_METHOD.to_string(),
            message: "missing".to_string(),
        };
        assert!(is_unknown_method_error(&unknown_err));

        let access_denied = DbusError::RemoteError {
            name: "org.freedesktop.DBus.Error.AccessDenied".to_string(),
            message: "denied".to_string(),
        };
        assert!(!is_unknown_method_error(&access_denied));

        let no_enrolled = DbusError::RemoteError {
            name: FPRINT_ERROR_NO_ENROLLED_PRINTS.to_string(),
            message: String::new(),
        };
        assert!(!is_unknown_method_error(&no_enrolled));
        assert!(is_no_enrolled_prints_error(&no_enrolled));
    }

    #[test]
    fn start_enroll_claim_failure_removes_match_and_sets_failed() {
        let (state, _read_fd) = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FprintModel::new();

        mgr.handle_command(
            &state,
            Some(TEST_SYSTEM_CONN_ID),
            &mut dispatcher,
            FingerprintCommand::StartEnroll("right-index-finger".to_string()),
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("GetDefaultDevice"));
        assert_eq!(calls[0].1, DBUS_INTERACTIVE_TIMEOUT);
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            ok_msg(vec![Value::ObjectPath(TEST_DEVICE_PATH.to_string())]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("AddMatch"));
        assert_eq!(calls[0].0.body(), &[Value::String(enroll_match_rule(TEST_DEVICE_PATH))]);
        dispatcher.redispatch_to(calls[0].2.clone(), ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("Claim"));
        assert_ne!(calls[0].0.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            err_msg("net.reactivated.Fprint.Error.PermissionDenied", "Auth canceled"),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let cleanup_calls = take_calls(&mut dispatcher);
        assert_eq!(cleanup_calls.len(), 1);
        assert_eq!(cleanup_calls[0].0.member(), Some("RemoveMatch"));
        assert_eq!(
            cleanup_calls[0].0.body(),
            &[Value::String(enroll_match_rule(TEST_DEVICE_PATH))]
        );
        assert!(mgr.enroll_match_rule.is_none());
        assert!(mgr.claimed_device.is_none());

        let fp = state.snapshot.lock().unwrap().fingerprint.clone();
        assert!(!fp.busy);
        assert_eq!(
            fp.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "right-index-finger".to_string(),
                message: "Auth canceled".to_string(),
            }
        );
    }

    #[test]
    fn start_enroll_enroll_start_failure_releases_and_removes_match() {
        let (state, _read_fd) = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FprintModel::new();

        mgr.handle_command(
            &state,
            Some(TEST_SYSTEM_CONN_ID),
            &mut dispatcher,
            FingerprintCommand::StartEnroll("left-thumb".to_string()),
        );
        let calls = take_calls(&mut dispatcher);
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            ok_msg(vec![Value::ObjectPath(TEST_DEVICE_PATH.to_string())]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        dispatcher.redispatch_to(calls[0].2.clone(), ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls[0].0.member(), Some("Claim"));
        dispatcher.redispatch_to(calls[0].2.clone(), ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let prop_calls = take_calls(&mut dispatcher);
        assert_eq!(prop_calls.len(), 2);
        dispatcher.redispatch_to(
            prop_calls[0].2.clone(),
            ok_msg(vec![Value::Variant(Box::new(Value::Int32(6)))]),
        );
        dispatcher.redispatch_to(
            prop_calls[1].2.clone(),
            ok_msg(vec![Value::Variant(Box::new(Value::String("press".to_string())))]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("EnrollStart"));
        assert_ne!(calls[0].0.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            err_msg("net.reactivated.Fprint.Error.AlreadyInUse", "Device busy"),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let cleanup_calls = take_calls(&mut dispatcher);
        assert_eq!(cleanup_calls.len(), 2);
        assert_eq!(cleanup_calls[0].0.member(), Some("Release"));
        assert_ne!(cleanup_calls[0].0.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        assert_eq!(cleanup_calls[1].0.member(), Some("RemoveMatch"));
        assert!(mgr.claimed_device.is_none());
        assert!(mgr.enroll_match_rule.is_none());
        assert!(mgr.enrolling_finger.is_none());

        let fp = state.snapshot.lock().unwrap().fingerprint.clone();
        assert!(!fp.busy);
        assert_eq!(
            fp.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "left-thumb".to_string(),
                message: "Device busy".to_string(),
            }
        );
    }

    #[test]
    fn enroll_signal_completed_releases_and_refreshes_fingers_while_failed_does_not() {
        let (state, _read_fd) = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FprintModel::new();

        // Simulate active enrollment.
        mgr.claimed_device = Some(TEST_DEVICE_PATH.to_string());
        mgr.enrolling_finger = Some("right-index-finger".to_string());
        mgr.enroll_match_rule = Some(enroll_match_rule(TEST_DEVICE_PATH));
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.fingerprint = FingerprintState {
                probed: true,
                available: true,
                num_enroll_stages: 3,
                enroll: FingerprintEnrollPhase::Enrolling {
                    finger: "right-index-finger".to_string(),
                    completed_stages: 2,
                    total_stages: 3,
                    status_message: "Scan accepted — lift and touch again".to_string(),
                },
                busy: true,
                ..Default::default()
            };
        });

        // Wrong path ignored.
        let wrong_sig = Message::signal("/wrong/path", FPRINT_DEVICE_IFACE, "EnrollStatus")
            .with_sender(":1.40")
            .arg("enroll-completed")
            .arg(true);
        mgr.handle_signal(&state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher, &wrong_sig);
        assert!(take_calls(&mut dispatcher).is_empty());
        assert!(mgr.claimed_device.is_some());

        // Completed signal releases (EnrollStop + Release + RemoveMatch) and refreshes ListEnrolledFingers.
        let ok_sig = Message::signal(TEST_DEVICE_PATH, FPRINT_DEVICE_IFACE, "EnrollStatus")
            .with_sender(":1.40")
            .arg("enroll-completed")
            .arg(true);
        mgr.handle_signal(&state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher, &ok_sig);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].0.member(), Some("EnrollStop"));
        assert_eq!(calls[1].0.member(), Some("Release"));
        assert_eq!(calls[2].0.member(), Some("RemoveMatch"));
        assert_eq!(calls[3].0.member(), Some("ListEnrolledFingers"));
        dispatcher.redispatch_to(
            calls[3].2.clone(),
            ok_msg(vec![Value::string_array(vec!["right-index-finger".to_string()])]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let fp = state.snapshot.lock().unwrap().fingerprint.clone();
        assert_eq!(
            fp.enroll,
            FingerprintEnrollPhase::Completed { finger: "right-index-finger".to_string() }
        );
        assert_eq!(fp.enrolled_fingers, vec!["right-index-finger"]);

        // Failed signal releases (EnrollStop + Release + RemoveMatch) and does NOT run Refresh/ListEnrolledFingers.
        mgr.claimed_device = Some(TEST_DEVICE_PATH.to_string());
        mgr.enrolling_finger = Some("left-thumb".to_string());
        mgr.enroll_match_rule = Some(enroll_match_rule(TEST_DEVICE_PATH));
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.fingerprint.enroll = FingerprintEnrollPhase::Enrolling {
                finger: "left-thumb".to_string(),
                completed_stages: 0,
                total_stages: 3,
                status_message: "Touch the sensor...".to_string(),
            };
        });

        let fail_sig = Message::signal(TEST_DEVICE_PATH, FPRINT_DEVICE_IFACE, "EnrollStatus")
            .with_sender(":1.40")
            .arg("enroll-failed")
            .arg(true);
        mgr.handle_signal(&state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher, &fail_sig);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0.member(), Some("EnrollStop"));
        assert_eq!(calls[1].0.member(), Some("Release"));
        assert_eq!(calls[2].0.member(), Some("RemoveMatch"));
        assert_eq!(
            state.snapshot.lock().unwrap().fingerprint.enroll,
            FingerprintEnrollPhase::Failed {
                finger: "left-thumb".to_string(),
                message: "Fingerprint enrollment failed".to_string(),
            }
        );
    }

    #[test]
    fn delete_all_falls_back_to_legacy_and_handles_no_enrolled_prints() {
        let (state, _read_fd) = make_state();
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.fingerprint.enrolled_fingers = vec!["right-index-finger".to_string()];
            snap.fingerprint.enroll =
                FingerprintEnrollPhase::Completed { finger: "right-index-finger".to_string() };
        });
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FprintModel::new();

        mgr.handle_command(
            &state,
            Some(TEST_SYSTEM_CONN_ID),
            &mut dispatcher,
            FingerprintCommand::DeleteAll,
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls[0].0.member(), Some("GetDefaultDevice"));
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            ok_msg(vec![Value::ObjectPath(TEST_DEVICE_PATH.to_string())]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls[0].0.member(), Some("Claim"));
        dispatcher.redispatch_to(calls[0].2.clone(), ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls[0].0.member(), Some("DeleteEnrolledFingers2"));
        assert_ne!(calls[0].0.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            err_msg(DBUS_ERROR_UNKNOWN_METHOD, "no DeleteEnrolledFingers2"),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("DeleteEnrolledFingers"));
        assert_ne!(calls[0].0.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        dispatcher
            .redispatch_to(calls[0].2.clone(), err_msg(FPRINT_ERROR_NO_ENROLLED_PRINTS, "none"));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0.member(), Some("Release"));
        assert_eq!(calls[1].0.member(), Some("ListEnrolledFingers"));
        dispatcher
            .redispatch_to(calls[1].2.clone(), err_msg(FPRINT_ERROR_NO_ENROLLED_PRINTS, "none"));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let fp = state.snapshot.lock().unwrap().fingerprint.clone();
        assert!(!fp.busy);
        assert!(fp.enrolled_fingers.is_empty());
        assert_eq!(fp.error, None);
        assert_eq!(fp.enroll, FingerprintEnrollPhase::Idle);
    }

    #[test]
    fn shutdown_dispatches_enroll_stop_release_and_remove_match() {
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FprintModel::new();
        mgr.claimed_device = Some(TEST_DEVICE_PATH.to_string());
        mgr.enrolling_finger = Some("right-index-finger".to_string());
        mgr.enroll_match_rule = Some(enroll_match_rule(TEST_DEVICE_PATH));

        mgr.shutdown(Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0.member(), Some("EnrollStop"));
        assert_eq!(calls[1].0.member(), Some("Release"));
        assert_eq!(calls[2].0.member(), Some("RemoveMatch"));
        assert!(mgr.claimed_device.is_none());
        assert!(mgr.enrolling_finger.is_none());
        assert!(mgr.enroll_match_rule.is_none());
    }

    #[test]
    fn refresh_queries_properties_and_treats_no_enrolled_prints_as_empty() {
        let (state, _read_fd) = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FprintModel::new();

        mgr.handle_command(
            &state,
            Some(TEST_SYSTEM_CONN_ID),
            &mut dispatcher,
            FingerprintCommand::Refresh,
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("GetDefaultDevice"));
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            ok_msg(vec![Value::ObjectPath(TEST_DEVICE_PATH.to_string())]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0.member(), Some("Get"));
        assert_eq!(calls[1].0.member(), Some("Get"));
        assert_eq!(calls[2].0.member(), Some("ListEnrolledFingers"));

        dispatcher.redispatch_to(
            calls[0].2.clone(),
            ok_msg(vec![Value::Variant(Box::new(Value::Int32(4)))]),
        );
        dispatcher.redispatch_to(
            calls[1].2.clone(),
            ok_msg(vec![Value::Variant(Box::new(Value::String("swipe".to_string())))]),
        );
        dispatcher.redispatch_to(
            calls[2].2.clone(),
            err_msg(FPRINT_ERROR_NO_ENROLLED_PRINTS, "no prints"),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let fp = state.snapshot.lock().unwrap().fingerprint.clone();
        assert!(fp.probed);
        assert!(fp.available);
        assert!(!fp.busy);
        assert_eq!(fp.num_enroll_stages, 4);
        assert_eq!(fp.scan_type, "swipe");
        assert!(fp.enrolled_fingers.is_empty());
        assert_eq!(fp.error, None);
    }

    #[test]
    fn delete_all_treats_no_enrolled_prints_on_v2_as_ok() {
        let (state, _read_fd) = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = FprintModel::new();

        mgr.handle_command(
            &state,
            Some(TEST_SYSTEM_CONN_ID),
            &mut dispatcher,
            FingerprintCommand::DeleteAll,
        );
        let calls = take_calls(&mut dispatcher);
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            ok_msg(vec![Value::ObjectPath(TEST_DEVICE_PATH.to_string())]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        dispatcher.redispatch_to(calls[0].2.clone(), ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls[0].0.member(), Some("DeleteEnrolledFingers2"));
        dispatcher.redispatch_to(
            calls[0].2.clone(),
            err_msg(FPRINT_ERROR_NO_ENROLLED_PRINTS, "no prints"),
        );
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0.member(), Some("Release"));
        assert_eq!(calls[1].0.member(), Some("ListEnrolledFingers"));
        dispatcher.redispatch_to(calls[1].2.clone(), ok_msg(vec![Value::string_array(Vec::new())]));
        drain_actions(&mut mgr, &state, Some(TEST_SYSTEM_CONN_ID), &mut dispatcher);

        let fp = state.snapshot.lock().unwrap().fingerprint.clone();
        assert!(!fp.busy);
        assert_eq!(fp.error, None);
        assert_eq!(fp.enroll, FingerprintEnrollPhase::Idle);
    }
}
