use std::{
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::Arc,
    time::{Duration, Instant},
};

use {
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        server::{
            CallContext, CallOutcome, InterfaceHandler, ObjectServer, ReplyHandle, ERR_INVALID_ARGS,
        },
        wire::{Message, Value, FLAG_NO_REPLY_EXPECTED},
    },
    tema_runner::{
        io_uring::{
            model::IoUringAction,
            ring::{ReadWriteCompleted, RingId},
        },
        Dispatcher, Model, ModelAction, ModelFailure, Redispatcher,
    },
};

use {
    super::{
        bluetooth_wire::{
            self, format_bluez_dbus_error, is_bluez_object_manager_signal, is_valid_object_path,
            msg_adapter_method, msg_device_method, msg_get_managed_objects, msg_register_agent,
            msg_remove_device, msg_request_default_agent, msg_set_bool_property,
            msg_unregister_agent, parse_managed_objects, BLUEZ_AGENT_IFACE, BLUEZ_ERR_CANCELED,
            BLUEZ_ERR_REJECTED, MATCH_BLUEZ_ADAPTER_PROPS_CHANGED,
            MATCH_BLUEZ_BATTERY_PROPS_CHANGED, MATCH_BLUEZ_DEVICE_PROPS_CHANGED,
            MATCH_BLUEZ_INTERFACES_ADDED, MATCH_BLUEZ_INTERFACES_REMOVED, MATCH_BLUEZ_NAME_OWNER,
        },
        session_worker::{SessionState, DBUS_CALL_TIMEOUT, DBUS_INTERACTIVE_TIMEOUT},
        system::SystemAction,
        update_snapshot, DbusMode, SharedDbusSnapshot,
    },
    crate::bluetooth::{
        BluetoothBusyOp, BluetoothCommand, BluetoothPairingKind, BluetoothPairingPrompt,
        BluetoothState, BLUEZ_ADAPTER_IFACE, BLUEZ_AGENT_PATH, BLUEZ_DEST, BLUEZ_DEVICE_IFACE,
    },
};

const BT_SIGNAL_REFRESH_COALESCE: Duration = Duration::from_millis(250);

const BLUEZ_AGENT_INTROSPECTION_XML: &str = "\
    <method name=\"Release\"/>\n\
    <method name=\"RequestPinCode\">\n\
      <arg type=\"o\" name=\"device\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"pincode\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"DisplayPinCode\">\n\
      <arg type=\"o\" name=\"device\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"pincode\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"RequestPasskey\">\n\
      <arg type=\"o\" name=\"device\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"passkey\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"DisplayPasskey\">\n\
      <arg type=\"o\" name=\"device\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"passkey\" direction=\"in\"/>\n\
      <arg type=\"q\" name=\"entered\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"RequestConfirmation\">\n\
      <arg type=\"o\" name=\"device\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"passkey\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"RequestAuthorization\">\n\
      <arg type=\"o\" name=\"device\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"AuthorizeService\">\n\
      <arg type=\"o\" name=\"device\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"uuid\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"Cancel\"/>";

#[derive(Debug)]
pub(super) enum BluetoothAction {
    Start,
    Command(BluetoothCommand),
    Signal(Arc<Message>),
    Disconnected,
    MatchRuleReply {
        label: &'static str,
        result: CallResult,
    },
    RegisterAgentReply(CallResult),
    RequestDefaultAgentReply(CallResult),
    UnregisterAgentReply(CallResult),
    ManagedObjectsReply {
        gen: u64,
        result: CallResult,
    },
    CoalesceTimerFired(RingId, std::io::Result<ReadWriteCompleted>),
    AgentPrompt {
        device_path: String,
        kind: BluetoothPairingKind,
        reply: ReplyHandle<SessionState>,
    },
    AgentDisplayPasskey {
        device_path: String,
        passkey: u32,
        entered: u16,
    },
    AgentDisplayPinCode {
        device_path: String,
        pincode: String,
    },
    AgentRelease,
    AgentCancel,
    SetPoweredReply {
        path: String,
        powered: bool,
        result: CallResult,
    },
    StartDiscoveryReply {
        path: String,
        result: CallResult,
    },
    StopDiscoveryReply {
        path: String,
        result: CallResult,
    },
    SetPropertyReply {
        path: String,
        prop: &'static str,
        action: &'static str,
        result: CallResult,
    },
    DeviceOpReply {
        seq: u64,
        op_name: &'static str,
        action: &'static str,
        dev_path: String,
        result: CallResult,
    },
    PairReply {
        seq: u64,
        dev_path: String,
        result: CallResult,
    },
    PairTrustedReply {
        seq: u64,
        dev_path: String,
        result: CallResult,
    },
    PairConnectReply {
        seq: u64,
        dev_path: String,
        result: CallResult,
    },
    RemoveDeviceReply {
        seq: u64,
        adapter: String,
        dev_path: String,
        result: CallResult,
    },
    CancelOpReply {
        dev_path: String,
        method: &'static str,
        is_connecting: bool,
        result: CallResult,
    },
    Stop,
}

impl ModelAction for BluetoothAction {}

fn invalid_args(message: impl Into<String>) -> CallOutcome {
    CallOutcome::Error { name: ERR_INVALID_ARGS.to_owned(), message: message.into() }
}

fn defer_agent_prompt(
    ctx: &mut CallContext<'_, SessionState>,
    device_path: String,
    kind: BluetoothPairingKind,
) -> CallOutcome {
    let Some(reply) = ctx.defer_reply() else {
        return CallOutcome::Error {
            name: BLUEZ_ERR_CANCELED.to_owned(),
            message: "Pairing canceled".to_owned(),
        };
    };
    ctx.dispatcher()
        .dispatch(BluetoothAction::AgentPrompt { device_path, kind, reply });
    CallOutcome::Deferred
}

struct BluezAgentHandler;

impl InterfaceHandler<SessionState> for BluezAgentHandler {
    fn introspection_xml(&self) -> Option<&str> {
        Some(BLUEZ_AGENT_INTROSPECTION_XML)
    }

    fn call(
        &mut self,
        _state: &mut SessionState,
        ctx: &mut CallContext<'_, SessionState>,
        member: &str,
        args: Vec<Value>,
        _fds: Vec<OwnedFd>,
    ) -> CallOutcome {
        match member {
            "Release" => {
                if !args.is_empty() {
                    return invalid_args("Release expects ()");
                }
                ctx.dispatcher().dispatch(BluetoothAction::AgentRelease);
                CallOutcome::Reply(Vec::new())
            }
            "Cancel" => {
                if !args.is_empty() {
                    return invalid_args("Cancel expects ()");
                }
                ctx.dispatcher().dispatch(BluetoothAction::AgentCancel);
                CallOutcome::Reply(Vec::new())
            }
            "DisplayPasskey" => {
                let Ok(
                    [Value::ObjectPath(device_path), Value::Uint32(passkey), Value::Uint16(entered)],
                ) = <[Value; 3]>::try_from(args)
                else {
                    return invalid_args("DisplayPasskey expects (o, u, q)");
                };
                ctx.dispatcher()
                    .dispatch(BluetoothAction::AgentDisplayPasskey {
                        device_path,
                        passkey,
                        entered,
                    });
                CallOutcome::Reply(Vec::new())
            }
            "DisplayPinCode" => {
                let Ok([Value::ObjectPath(device_path), Value::String(pincode)]) =
                    <[Value; 2]>::try_from(args)
                else {
                    return invalid_args("DisplayPinCode expects (o, s)");
                };
                ctx.dispatcher()
                    .dispatch(BluetoothAction::AgentDisplayPinCode { device_path, pincode });
                CallOutcome::Reply(Vec::new())
            }
            "RequestConfirmation" => {
                let Ok([Value::ObjectPath(device_path), Value::Uint32(passkey)]) =
                    <[Value; 2]>::try_from(args)
                else {
                    return invalid_args("RequestConfirmation expects (o, u)");
                };
                defer_agent_prompt(ctx, device_path, BluetoothPairingKind::ConfirmPasskey(passkey))
            }
            "RequestPinCode" => {
                let Ok([Value::ObjectPath(device_path)]) = <[Value; 1]>::try_from(args) else {
                    return invalid_args("RequestPinCode expects (o)");
                };
                defer_agent_prompt(ctx, device_path, BluetoothPairingKind::RequestPinCode)
            }
            "RequestPasskey" => {
                let Ok([Value::ObjectPath(device_path)]) = <[Value; 1]>::try_from(args) else {
                    return invalid_args("RequestPasskey expects (o)");
                };
                defer_agent_prompt(ctx, device_path, BluetoothPairingKind::RequestPasskey)
            }
            "RequestAuthorization" => {
                let Ok([Value::ObjectPath(device_path)]) = <[Value; 1]>::try_from(args) else {
                    return invalid_args("RequestAuthorization expects (o)");
                };
                defer_agent_prompt(ctx, device_path, BluetoothPairingKind::Authorize)
            }
            "AuthorizeService" => {
                let Ok([Value::ObjectPath(device_path), Value::String(uuid)]) =
                    <[Value; 2]>::try_from(args)
                else {
                    return invalid_args("AuthorizeService expects (o, s)");
                };
                defer_agent_prompt(
                    ctx,
                    device_path,
                    BluetoothPairingKind::AuthorizeService { uuid },
                )
            }
            _ => CallOutcome::UnknownMethod,
        }
    }
}

struct PendingAgentReply {
    device_path: String,
    #[allow(dead_code)]
    kind: BluetoothPairingKind,
    reply: ReplyHandle<SessionState>,
}

pub(super) struct BluetoothModel {
    pending_agent_replies: HashMap<u64, PendingAgentReply>,
    next_request_id: u64,
    agent_registered: bool,
    refresh_gen: u64,
    refresh_in_flight: bool,
    refresh_queued: bool,
    last_signal_refresh: Option<Instant>,
    coalesce_timer_fd: Option<OwnedFd>,
    coalesce_ring_id: Option<RingId>,
    coalesce_armed: bool,
    op_seq: u64,
    discovery_owned: bool,
    discovery_starting: bool,
}

impl Default for BluetoothModel {
    fn default() -> Self {
        Self {
            pending_agent_replies: HashMap::new(),
            next_request_id: 1,
            agent_registered: false,
            refresh_gen: 0,
            refresh_in_flight: false,
            refresh_queued: false,
            last_signal_refresh: None,
            coalesce_timer_fd: None,
            coalesce_ring_id: None,
            coalesce_armed: false,
            op_seq: 0,
            discovery_owned: false,
            discovery_starting: false,
        }
    }
}

fn bt_signal_refresh_delay(last: &mut Option<Instant>, now: Instant) -> Option<Duration> {
    if let Some(prev) = *last {
        let elapsed = now.duration_since(prev);
        if elapsed < BT_SIGNAL_REFRESH_COALESCE {
            return Some(BT_SIGNAL_REFRESH_COALESCE - elapsed);
        }
    }
    *last = Some(now);
    None
}

fn duration_to_itimerspec(d: Duration) -> libc::itimerspec {
    let d = d.max(Duration::from_micros(1));
    libc::itimerspec {
        it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        },
    }
}

fn dispatch_bt_match(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    rule: &str,
    label: &'static str,
) {
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg: bus::add_match(rule),
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                BluetoothAction::MatchRuleReply { label, result }
            }),
        },
    );
}

fn validate_bluez_pin_str(pin: Option<&str>) -> Result<String, &'static str> {
    let trimmed = pin.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Err("PIN cannot be empty");
    }
    if trimmed.len() > 16 {
        return Err("PIN must be at most 16 characters");
    }
    Ok(trimmed.to_string())
}

impl Model for BluetoothModel {
    type State = SessionState;
    type Action = BluetoothAction;
    const START: Option<Self::Action> = Some(BluetoothAction::Start);
    const STOP: Option<Self::Action> = Some(BluetoothAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            BluetoothAction::Start => {
                let mode = state.mode;
                let conn_id = state.system_conn_id();
                state.with_system_server_and_state(|state, srv| {
                    self.setup(state, mode, conn_id, srv, dispatcher);
                });
            }
            BluetoothAction::Command(cmd) => {
                self.handle_command(state, state.system_conn_id(), dispatcher, cmd);
            }
            BluetoothAction::Signal(msg) => {
                if let Some(conn_id) = state.system_conn_id() {
                    let mode = state.mode;
                    if state.with_system_server_and_state(|state, srv| {
                        self.handle_signal(state, mode, conn_id, srv, dispatcher, &msg)
                    }) == Some(true)
                    {
                        dispatcher.dispatch(SystemAction::RefreshGamingBatteries);
                    }
                }
            }
            BluetoothAction::Disconnected => {
                state.with_system_server_and_state(|state, srv| {
                    self.handle_disconnect(state, srv, dispatcher);
                });
            }
            BluetoothAction::Stop => {
                let conn_id = state.system_conn_id();
                state.with_system_server_and_state(|state, srv| {
                    self.shutdown(state, conn_id, srv, dispatcher);
                });
            }
            other => {
                let conn_id = state.system_conn_id();
                state.with_system_server_and_state(|state, srv| {
                    self.handle_action(state, conn_id, srv, dispatcher, other);
                });
            }
        }
        Ok(())
    }
}

impl BluetoothModel {
    pub(super) fn setup(
        &mut self,
        state: &SessionState,
        mode: DbusMode,
        conn_id: Option<DbusConnectionId<SessionState>>,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(cid) = conn_id else {
            update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                if snap.bluetooth.available {
                    snap.bluetooth_mut().available = false;
                    true
                } else {
                    false
                }
            });
            return;
        };

        dispatch_bt_match(cid, dispatcher, MATCH_BLUEZ_INTERFACES_ADDED, "bluez-interfaces-added");
        dispatch_bt_match(
            cid,
            dispatcher,
            MATCH_BLUEZ_INTERFACES_REMOVED,
            "bluez-interfaces-removed",
        );
        dispatch_bt_match(
            cid,
            dispatcher,
            MATCH_BLUEZ_DEVICE_PROPS_CHANGED,
            "bluez-device-props-changed",
        );
        dispatch_bt_match(
            cid,
            dispatcher,
            MATCH_BLUEZ_BATTERY_PROPS_CHANGED,
            "bluez-battery-props-changed",
        );
        dispatch_bt_match(
            cid,
            dispatcher,
            MATCH_BLUEZ_ADAPTER_PROPS_CHANGED,
            "bluez-adapter-props-changed",
        );
        dispatch_bt_match(cid, dispatcher, MATCH_BLUEZ_NAME_OWNER, "bluez-name-owner");

        if !mode.owns_daemon_services() {
            self.register_agent(cid, system_server, dispatcher);
        }

        self.trigger_refresh(cid, dispatcher);
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: BluetoothAction,
    ) {
        match action {
            BluetoothAction::Start
            | BluetoothAction::Command(_)
            | BluetoothAction::Signal(_)
            | BluetoothAction::Disconnected
            | BluetoothAction::Stop => {}
            BluetoothAction::MatchRuleReply { label, result } => {
                if let Err(err) = result {
                    log::debug!("bluez match rule '{label}' failed: {err}");
                }
            }
            BluetoothAction::RegisterAgentReply(result) => match result {
                Ok(_) => {
                    self.agent_registered = true;
                    if let Some(cid) = conn_id {
                        dispatcher.dispatch_to(
                            cid,
                            DbusAction::Call {
                                msg: msg_request_default_agent(),
                                fds: Vec::new(),
                                timeout: DBUS_CALL_TIMEOUT,
                                dispatch_to: Redispatcher::to::<BluetoothModel>(
                                    BluetoothAction::RequestDefaultAgentReply,
                                ),
                            },
                        );
                    }
                }
                Err(err) => {
                    log::warn!("bluez AgentManager1.RegisterAgent failed: {err}");
                    self.agent_registered = false;
                    system_server.remove(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE);
                }
            },
            BluetoothAction::RequestDefaultAgentReply(result) => {
                if let Err(err) = result {
                    log::warn!("bluez AgentManager1.RequestDefaultAgent failed: {err}");
                }
            }
            BluetoothAction::UnregisterAgentReply(result) => {
                if let Err(err) = result {
                    log::debug!("bluez AgentManager1.UnregisterAgent failed: {err}");
                }
            }
            BluetoothAction::ManagedObjectsReply { gen, result } => {
                if gen != self.refresh_gen {
                    return;
                }
                let next = match result {
                    Ok(reply) => match parse_managed_objects(&reply.msg) {
                        Ok(parsed) => parsed,
                        Err(err) => {
                            log::debug!("bluez GetManagedObjects decode failed: {err}");
                            BluetoothState::default()
                        }
                    },
                    Err(err) => {
                        log::debug!("bluez GetManagedObjects failed: {err}");
                        BluetoothState::default()
                    }
                };
                self.apply_managed_objects_refresh(state, dispatcher, next);
                if self.refresh_queued {
                    self.refresh_queued = false;
                    if let Some(cid) = conn_id {
                        self.dispatch_get_managed_objects(cid, dispatcher);
                    } else {
                        self.refresh_in_flight = false;
                    }
                } else {
                    self.refresh_in_flight = false;
                }
            }
            BluetoothAction::CoalesceTimerFired(id, res) => {
                if self.coalesce_ring_id != Some(id) {
                    return;
                }
                self.coalesce_ring_id = None;
                self.coalesce_armed = false;
                if let Err(err) = res {
                    log::debug!("bluez coalesce timerfd read failed: {err}");
                }
                self.last_signal_refresh = Some(Instant::now());
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::AgentPrompt { device_path, kind, reply } => {
                self.cancel_all_pending_replies(state, dispatcher);
                let request_id = self.allocate_request_id();
                let device_name = resolve_device_name(&state.snapshot, &device_path);
                self.pending_agent_replies.insert(
                    request_id,
                    PendingAgentReply {
                        device_path: device_path.clone(),
                        kind: kind.clone(),
                        reply,
                    },
                );
                let prompt = BluetoothPairingPrompt { request_id, device_path, device_name, kind };
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    snap.bluetooth_mut().pending_pairing = Some(prompt);
                    true
                });
            }
            BluetoothAction::AgentDisplayPasskey { device_path, passkey, entered } => {
                let mut updated_in_place = false;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if let Some(existing) = snap.bluetooth.pending_pairing.as_ref() {
                        if existing.device_path == device_path
                            && matches!(
                                existing.kind,
                                BluetoothPairingKind::DisplayPasskey { passkey: p, .. }
                                    if p == passkey
                            )
                        {
                            updated_in_place = true;
                            let next_kind =
                                BluetoothPairingKind::DisplayPasskey { passkey, entered };
                            if existing.kind == next_kind {
                                return false;
                            }
                            if let Some(existing_mut) =
                                snap.bluetooth_mut().pending_pairing.as_mut()
                            {
                                existing_mut.kind = next_kind;
                            }
                            return true;
                        }
                    }
                    false
                });
                if !updated_in_place {
                    self.cancel_all_pending_replies(state, dispatcher);
                    let request_id = self.allocate_request_id();
                    let device_name = resolve_device_name(&state.snapshot, &device_path);
                    let prompt = BluetoothPairingPrompt {
                        request_id,
                        device_path,
                        device_name,
                        kind: BluetoothPairingKind::DisplayPasskey { passkey, entered },
                    };
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().pending_pairing = Some(prompt);
                        true
                    });
                }
            }
            BluetoothAction::AgentDisplayPinCode { device_path, pincode } => {
                self.cancel_all_pending_replies(state, dispatcher);
                let request_id = self.allocate_request_id();
                let device_name = resolve_device_name(&state.snapshot, &device_path);
                let prompt = BluetoothPairingPrompt {
                    request_id,
                    device_path,
                    device_name,
                    kind: BluetoothPairingKind::DisplayPinCode(pincode),
                };
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    snap.bluetooth_mut().pending_pairing = Some(prompt);
                    true
                });
            }
            BluetoothAction::AgentRelease | BluetoothAction::AgentCancel => {
                self.cancel_all_pending_replies(state, dispatcher);
            }
            BluetoothAction::SetPoweredReply { path, powered, result } => {
                let cmd_error = result.err().map(|err| {
                    log::warn!("bluez set Powered on {path} failed: {err}");
                    format_bluez_dbus_error("Bluetooth power", &err)
                });
                if !powered && cmd_error.is_none() {
                    self.discovery_owned = false;
                    self.discovery_starting = false;
                }
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let bt = snap.bluetooth_mut();
                    bt.power_busy = false;
                    if !powered && cmd_error.is_none() {
                        bt.discovery_owned = false;
                    }
                    if let Some(err) = cmd_error {
                        bt.last_error = Some(err);
                    }
                    true
                });
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::StartDiscoveryReply { path, result } => {
                let was_starting = std::mem::replace(&mut self.discovery_starting, false);
                let cmd_error = match result {
                    Ok(_) => {
                        if was_starting {
                            self.discovery_owned = true;
                        }
                        None
                    }
                    Err(err) => {
                        log::warn!("bluez Adapter1.StartDiscovery on {path} failed: {err}");
                        Some(format_bluez_dbus_error("Start scan", &err))
                    }
                };
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap.bluetooth.last_error != cmd_error {
                        snap.bluetooth_mut().last_error = cmd_error;
                        true
                    } else {
                        false
                    }
                });
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::StopDiscoveryReply { path, result } => {
                let cmd_error = match result {
                    Ok(_) => None,
                    Err(err) => {
                        let lower = err.to_string().to_ascii_lowercase();
                        if lower.contains("no discovery started") {
                            None
                        } else {
                            log::warn!("bluez Adapter1.StopDiscovery on {path} failed: {err}");
                            Some(format_bluez_dbus_error("Stop scan", &err))
                        }
                    }
                };
                if let Some(err) = cmd_error {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error = Some(err);
                        true
                    });
                }
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::SetPropertyReply { path, prop, action, result } => {
                let cmd_error = result.err().map(|err| {
                    log::warn!("bluez set {prop} on {path} failed: {err}");
                    format_bluez_dbus_error(action, &err)
                });
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap.bluetooth.last_error != cmd_error {
                        snap.bluetooth_mut().last_error = cmd_error;
                        true
                    } else {
                        false
                    }
                });
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::DeviceOpReply { seq, op_name, action, dev_path, result } => {
                let cmd_error = result.err().map(|err| {
                    log::warn!("bluez Device1.{op_name} on {dev_path} failed: {err}");
                    format_bluez_dbus_error(action, &err)
                });
                if seq == self.op_seq {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let clear_busy = snap.bluetooth.busy_device.is_some();
                        let err_changed = snap.bluetooth.last_error != cmd_error;
                        if !clear_busy && !err_changed {
                            return false;
                        }
                        let bt = snap.bluetooth_mut();
                        if clear_busy {
                            bt.busy_device = None;
                        }
                        if err_changed {
                            bt.last_error = cmd_error;
                        }
                        true
                    });
                }
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::PairReply { seq, dev_path, result } => {
                if seq != self.op_seq {
                    if let Some(cid) = conn_id {
                        self.trigger_refresh(cid, dispatcher);
                    }
                    return;
                }
                match result {
                    Ok(_) => {
                        if let Some(cid) = conn_id {
                            dispatcher.dispatch_to(
                                cid,
                                DbusAction::Call {
                                    msg: msg_set_bool_property(
                                        &dev_path,
                                        BLUEZ_DEVICE_IFACE,
                                        "Trusted",
                                        true,
                                    ),
                                    fds: Vec::new(),
                                    timeout: DBUS_INTERACTIVE_TIMEOUT,
                                    dispatch_to: Redispatcher::to::<BluetoothModel>(
                                        move |result| BluetoothAction::PairTrustedReply {
                                            seq,
                                            dev_path: dev_path.clone(),
                                            result,
                                        },
                                    ),
                                },
                            );
                        } else {
                            update_snapshot(
                                &state.snapshot,
                                state.wakeup_write_fd.as_deref(),
                                |snap| {
                                    if snap.bluetooth.busy_device.is_some() {
                                        snap.bluetooth_mut().busy_device = None;
                                        true
                                    } else {
                                        false
                                    }
                                },
                            );
                        }
                    }
                    Err(err) => {
                        log::warn!("bluez Device1.Pair on {dev_path} failed: {err}");
                        self.cancel_all_pending_replies(state, dispatcher);
                        let cmd_error = Some(format_bluez_dbus_error("Pair", &err));
                        update_snapshot(
                            &state.snapshot,
                            state.wakeup_write_fd.as_deref(),
                            |snap| {
                                let clear_busy = snap.bluetooth.busy_device.is_some();
                                let err_changed = snap.bluetooth.last_error != cmd_error;
                                if !clear_busy && !err_changed {
                                    return false;
                                }
                                let bt = snap.bluetooth_mut();
                                if clear_busy {
                                    bt.busy_device = None;
                                }
                                if err_changed {
                                    bt.last_error = cmd_error;
                                }
                                true
                            },
                        );
                        if let Some(cid) = conn_id {
                            self.trigger_refresh(cid, dispatcher);
                        }
                    }
                }
            }
            BluetoothAction::PairTrustedReply { seq, dev_path, result } => {
                if let Err(err) = result {
                    log::warn!("bluez set Trusted on {dev_path} failed: {err}");
                }
                if seq != self.op_seq {
                    if let Some(cid) = conn_id {
                        self.trigger_refresh(cid, dispatcher);
                    }
                    return;
                }
                set_bt_busy(
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                    &dev_path,
                    BluetoothBusyOp::Connecting,
                );
                if let Some(cid) = conn_id {
                    dispatcher.dispatch_to(
                        cid,
                        DbusAction::Call {
                            msg: msg_device_method(&dev_path, "Connect"),
                            fds: Vec::new(),
                            timeout: DBUS_INTERACTIVE_TIMEOUT,
                            dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                                BluetoothAction::PairConnectReply {
                                    seq,
                                    dev_path: dev_path.clone(),
                                    result,
                                }
                            }),
                        },
                    );
                } else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.bluetooth.busy_device.is_some() {
                            snap.bluetooth_mut().busy_device = None;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            BluetoothAction::PairConnectReply { seq, dev_path, result } => {
                if let Err(err) = result {
                    log::warn!("bluez Device1.Connect on {dev_path} failed: {err}");
                }
                if seq == self.op_seq {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.bluetooth.busy_device.is_some() {
                            snap.bluetooth_mut().busy_device = None;
                            true
                        } else {
                            false
                        }
                    });
                }
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::RemoveDeviceReply { seq, adapter, dev_path, result } => {
                let cmd_error = result.err().map(|err| {
                    log::warn!(
                        "bluez Adapter1.RemoveDevice for {dev_path} on {adapter} failed: {err}"
                    );
                    format_bluez_dbus_error("Remove device", &err)
                });
                if seq == self.op_seq {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let clear_busy = snap.bluetooth.busy_device.is_some();
                        let err_changed = snap.bluetooth.last_error != cmd_error;
                        if !clear_busy && !err_changed {
                            return false;
                        }
                        let bt = snap.bluetooth_mut();
                        if clear_busy {
                            bt.busy_device = None;
                        }
                        if err_changed {
                            bt.last_error = cmd_error;
                        }
                        true
                    });
                }
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
            BluetoothAction::CancelOpReply { dev_path, method, is_connecting, result } => {
                if let Err(err) = result {
                    let lower = err.to_string().to_ascii_lowercase();
                    let ignorable = if is_connecting {
                        lower.contains("notconnected")
                    } else {
                        lower.contains("doesnotexist") || lower.contains("notinprogress")
                    };
                    if ignorable {
                        log::debug!("bluez Device1.{method} on {dev_path} ignored: {err}");
                    } else {
                        log::warn!("bluez Device1.{method} on {dev_path} failed: {err}");
                    }
                }
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                }
            }
        }
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: BluetoothCommand,
    ) {
        match cmd {
            BluetoothCommand::RespondPairing { request_id, accepted, pin } => {
                self.handle_agent_respond(state, dispatcher, request_id, accepted, pin);
            }
            BluetoothCommand::ClearError => {
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap.bluetooth.last_error.is_some() {
                        snap.bluetooth_mut().last_error = None;
                        true
                    } else {
                        false
                    }
                });
            }
            BluetoothCommand::Refresh => {
                if let Some(cid) = conn_id {
                    self.trigger_refresh(cid, dispatcher);
                } else {
                    self.apply_managed_objects_refresh(
                        state,
                        dispatcher,
                        BluetoothState::default(),
                    );
                }
            }
            BluetoothCommand::SetPowered(powered) => {
                if !powered {
                    self.cancel_all_pending_replies(state, dispatcher);
                    self.op_seq = self.op_seq.wrapping_add(1);
                }
                let adapter_path = snapshot_adapter_path(&state.snapshot);
                let (Some(cid), Some(path)) = (conn_id, adapter_path) else {
                    if !powered {
                        self.discovery_owned = false;
                        self.discovery_starting = false;
                    }
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        if !powered {
                            bt.busy_device = None;
                            bt.discovery_owned = false;
                        }
                        bt.power_busy = false;
                        bt.last_error = Some("Bluetooth adapter unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&path) {
                    log::warn!("invalid BlueZ adapter object path {path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        if !powered {
                            bt.busy_device = None;
                        }
                        bt.power_busy = false;
                        bt.last_error = Some(format!("Invalid device path: {path}"));
                        true
                    });
                    return;
                }
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let bt = snap.bluetooth_mut();
                    if !powered {
                        bt.busy_device = None;
                    }
                    bt.power_busy = true;
                    bt.last_error = None;
                    true
                });
                let msg = msg_set_bool_property(&path, BLUEZ_ADAPTER_IFACE, "Powered", powered);
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::SetPoweredReply { path: path.clone(), powered, result }
                        }),
                    },
                );
            }
            BluetoothCommand::ToggleDiscovery => {
                let (adapter_path, discovering, powered) = state
                    .snapshot
                    .lock()
                    .map(|s| {
                        (
                            s.bluetooth.adapter_path.clone(),
                            s.bluetooth.discovering,
                            s.bluetooth.powered,
                        )
                    })
                    .unwrap_or_else(|poisoned| {
                        let guard = poisoned.into_inner();
                        (
                            guard.bluetooth.adapter_path.clone(),
                            guard.bluetooth.discovering,
                            guard.bluetooth.powered,
                        )
                    });
                if !powered {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let err = Some("Turn on Bluetooth before scanning".to_string());
                        if snap.bluetooth.last_error != err {
                            snap.bluetooth_mut().last_error = err;
                            true
                        } else {
                            false
                        }
                    });
                    return;
                }
                if self.discovery_owned {
                    self.handle_command(
                        state,
                        conn_id,
                        dispatcher,
                        BluetoothCommand::StopDiscovery,
                    );
                    return;
                }
                if discovering {
                    return;
                }
                let (Some(cid), Some(path)) = (conn_id, adapter_path) else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some("Bluetooth adapter unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&path) {
                    log::warn!("invalid BlueZ adapter object path {path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some(format!("Invalid device path: {path}"));
                        true
                    });
                    return;
                }
                if self.discovery_starting {
                    return;
                }
                self.discovery_starting = true;
                let msg = msg_adapter_method(&path, "StartDiscovery");
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::StartDiscoveryReply { path: path.clone(), result }
                        }),
                    },
                );
            }
            BluetoothCommand::StopDiscovery => {
                if !self.discovery_owned && !self.discovery_starting {
                    return;
                }
                self.discovery_owned = false;
                self.discovery_starting = false;
                let adapter_path = snapshot_adapter_path(&state.snapshot);
                let (Some(cid), Some(path)) = (conn_id, adapter_path) else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.bluetooth.discovery_owned {
                            snap.bluetooth_mut().discovery_owned = false;
                            true
                        } else {
                            false
                        }
                    });
                    return;
                };
                if !is_valid_object_path(&path) {
                    log::warn!("invalid BlueZ adapter object path {path:?}");
                    return;
                }
                let msg = msg_adapter_method(&path, "StopDiscovery");
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::StopDiscoveryReply { path: path.clone(), result }
                        }),
                    },
                );
            }
            BluetoothCommand::SetDiscoverable(discoverable) => {
                let adapter_path = snapshot_adapter_path(&state.snapshot);
                let (Some(cid), Some(path)) = (conn_id, adapter_path) else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some("Bluetooth adapter unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&path) {
                    log::warn!("invalid BlueZ adapter object path {path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some(format!("Invalid device path: {path}"));
                        true
                    });
                    return;
                }
                let msg =
                    msg_set_bool_property(&path, BLUEZ_ADAPTER_IFACE, "Discoverable", discoverable);
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::SetPropertyReply {
                                path: path.clone(),
                                prop: "Discoverable",
                                action: "Discoverable",
                                result,
                            }
                        }),
                    },
                );
            }
            BluetoothCommand::Connect(dev_path) => {
                self.op_seq = self.op_seq.wrapping_add(1);
                let seq = self.op_seq;
                let Some(cid) = conn_id else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some("System D-Bus unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&dev_path) {
                    log::warn!("invalid BlueZ device object path {dev_path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some(format!("Invalid device path: {dev_path}"));
                        true
                    });
                    return;
                }
                set_bt_busy(
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                    &dev_path,
                    BluetoothBusyOp::Connecting,
                );
                let msg = msg_device_method(&dev_path, "Connect");
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::DeviceOpReply {
                                seq,
                                op_name: "Connect",
                                action: "Connect",
                                dev_path: dev_path.clone(),
                                result,
                            }
                        }),
                    },
                );
            }
            BluetoothCommand::Disconnect(dev_path) => {
                self.op_seq = self.op_seq.wrapping_add(1);
                let seq = self.op_seq;
                let Some(cid) = conn_id else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some("System D-Bus unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&dev_path) {
                    log::warn!("invalid BlueZ device object path {dev_path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some(format!("Invalid device path: {dev_path}"));
                        true
                    });
                    return;
                }
                set_bt_busy(
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                    &dev_path,
                    BluetoothBusyOp::Disconnecting,
                );
                let msg = msg_device_method(&dev_path, "Disconnect");
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::DeviceOpReply {
                                seq,
                                op_name: "Disconnect",
                                action: "Disconnect",
                                dev_path: dev_path.clone(),
                                result,
                            }
                        }),
                    },
                );
            }
            BluetoothCommand::Pair(dev_path) => {
                self.op_seq = self.op_seq.wrapping_add(1);
                let seq = self.op_seq;
                let Some(cid) = conn_id else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some("System D-Bus unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&dev_path) {
                    log::warn!("invalid BlueZ device object path {dev_path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some(format!("Invalid device path: {dev_path}"));
                        true
                    });
                    return;
                }
                set_bt_busy(
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                    &dev_path,
                    BluetoothBusyOp::Pairing,
                );
                let msg = msg_device_method(&dev_path, "Pair");
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::PairReply { seq, dev_path: dev_path.clone(), result }
                        }),
                    },
                );
            }
            BluetoothCommand::Remove(dev_path) => {
                self.op_seq = self.op_seq.wrapping_add(1);
                let seq = self.op_seq;
                let Some(cid) = conn_id else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some("System D-Bus unavailable".to_string());
                        true
                    });
                    return;
                };
                let fallback_adapter = snapshot_adapter_path(&state.snapshot);
                let Some(adapter) =
                    resolve_device_adapter_path(&dev_path, fallback_adapter.as_deref())
                        .map(str::to_string)
                else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some("Bluetooth adapter unavailable".to_string());
                        true
                    });
                    self.trigger_refresh(cid, dispatcher);
                    return;
                };
                if !is_valid_object_path(&dev_path) || !is_valid_object_path(&adapter) {
                    log::warn!("invalid BlueZ object path dev={dev_path:?} adapter={adapter:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let bt = snap.bluetooth_mut();
                        bt.busy_device = None;
                        bt.last_error = Some(format!("Invalid device path: {dev_path}"));
                        true
                    });
                    self.trigger_refresh(cid, dispatcher);
                    return;
                }
                set_bt_busy(
                    &state.snapshot,
                    state.wakeup_write_fd.as_deref(),
                    &dev_path,
                    BluetoothBusyOp::Removing,
                );
                let msg = msg_remove_device(&adapter, &dev_path);
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_INTERACTIVE_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::RemoveDeviceReply {
                                seq,
                                adapter: adapter.clone(),
                                dev_path: dev_path.clone(),
                                result,
                            }
                        }),
                    },
                );
            }
            BluetoothCommand::CancelOp(dev_path) => {
                let prev_op = state
                    .snapshot
                    .lock()
                    .map(|s| s.bluetooth.busy_device.clone())
                    .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.busy_device.clone());
                if matches!(prev_op, Some((ref p, _)) if p != &dev_path) {
                    return;
                }
                self.op_seq = self.op_seq.wrapping_add(1);
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap.bluetooth.busy_device.is_some() {
                        snap.bluetooth_mut().busy_device = None;
                        true
                    } else {
                        false
                    }
                });

                let matching_ids: Vec<u64> = self
                    .pending_agent_replies
                    .iter()
                    .filter_map(|(&id, pending)| (pending.device_path == dev_path).then_some(id))
                    .collect();
                for id in matching_ids {
                    if let Some(pending) = self.pending_agent_replies.remove(&id) {
                        pending
                            .reply
                            .error(dispatcher, BLUEZ_ERR_CANCELED, "Pairing canceled");
                    }
                }
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap
                        .bluetooth
                        .pending_pairing
                        .as_ref()
                        .is_some_and(|p| p.device_path == dev_path)
                    {
                        snap.bluetooth_mut().pending_pairing = None;
                        true
                    } else {
                        false
                    }
                });

                if matches!(
                    prev_op,
                    Some((_, BluetoothBusyOp::Disconnecting | BluetoothBusyOp::Removing))
                ) {
                    return;
                }
                let Some(cid) = conn_id else {
                    return;
                };
                if !is_valid_object_path(&dev_path) {
                    self.trigger_refresh(cid, dispatcher);
                    return;
                }
                let is_connecting = matches!(prev_op, Some((_, BluetoothBusyOp::Connecting)));
                let method = if is_connecting { "Disconnect" } else { "CancelPairing" };
                let msg = msg_device_method(&dev_path, method);
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::CancelOpReply {
                                dev_path: dev_path.clone(),
                                method,
                                is_connecting,
                                result,
                            }
                        }),
                    },
                );
            }
            BluetoothCommand::SetTrusted { path, trusted } => {
                let Some(cid) = conn_id else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some("System D-Bus unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&path) {
                    log::warn!("invalid BlueZ device object path {path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some(format!("Invalid device path: {path}"));
                        true
                    });
                    return;
                }
                let msg = msg_set_bool_property(&path, BLUEZ_DEVICE_IFACE, "Trusted", trusted);
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::SetPropertyReply {
                                path: path.clone(),
                                prop: "Trusted",
                                action: "Trust device",
                                result,
                            }
                        }),
                    },
                );
            }
            BluetoothCommand::SetBlocked { path, blocked } => {
                let Some(cid) = conn_id else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some("System D-Bus unavailable".to_string());
                        true
                    });
                    return;
                };
                if !is_valid_object_path(&path) {
                    log::warn!("invalid BlueZ device object path {path:?}");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.bluetooth_mut().last_error =
                            Some(format!("Invalid device path: {path}"));
                        true
                    });
                    return;
                }
                let msg = msg_set_bool_property(&path, BLUEZ_DEVICE_IFACE, "Blocked", blocked);
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                            BluetoothAction::SetPropertyReply {
                                path: path.clone(),
                                prop: "Blocked",
                                action: "Block device",
                                result,
                            }
                        }),
                    },
                );
            }
        }
    }

    pub(super) fn handle_signal(
        &mut self,
        state: &SessionState,
        mode: DbusMode,
        conn_id: DbusConnectionId<SessionState>,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) -> bool {
        if let Some(noc) = bus::decode_name_owner_changed(msg) {
            if noc.name == BLUEZ_DEST {
                self.discovery_owned = false;
                self.discovery_starting = false;
                self.cancel_coalesce_timer(dispatcher);
                if noc.new_owner.is_empty() {
                    self.cancel_all_pending_replies(state, dispatcher);
                    self.agent_registered = false;
                    self.last_signal_refresh = None;
                    self.refresh_gen = self.refresh_gen.wrapping_add(1);
                    self.refresh_in_flight = false;
                    self.refresh_queued = false;
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if *snap.bluetooth != BluetoothState::default() {
                            snap.bluetooth = Arc::default();
                            true
                        } else {
                            false
                        }
                    });
                } else {
                    if !mode.owns_daemon_services() {
                        self.register_agent(conn_id, system_server, dispatcher);
                    }
                    self.last_signal_refresh = Some(Instant::now());
                    self.trigger_refresh(conn_id, dispatcher);
                }
            }
            return false;
        }

        if is_bluez_object_manager_signal(msg) {
            self.schedule_coalesced_refresh(conn_id, dispatcher);
            return false;
        }

        if bluetooth_wire::should_refresh_bluetooth_for_props_msg(msg) {
            let gaming_battery =
                mode.owns_daemon_services() && bluetooth_wire::is_gaming_battery_bt_props_msg(msg);
            if bluetooth_wire::is_critical_bt_props_msg(msg) {
                self.last_signal_refresh = Some(Instant::now());
                self.cancel_coalesce_timer(dispatcher);
                self.trigger_refresh(conn_id, dispatcher);
            } else {
                self.schedule_coalesced_refresh(conn_id, dispatcher);
            }
            return gaming_battery;
        }

        false
    }

    pub(super) fn handle_agent_respond(
        &mut self,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
        request_id: u64,
        accepted: bool,
        pin: Option<String>,
    ) {
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if snap
                .bluetooth
                .pending_pairing
                .as_ref()
                .is_some_and(|p| p.request_id == request_id)
            {
                snap.bluetooth_mut().pending_pairing = None;
                true
            } else {
                false
            }
        });

        let Some(pending) = self.pending_agent_replies.remove(&request_id) else {
            return;
        };

        if !accepted {
            pending
                .reply
                .error(dispatcher, BLUEZ_ERR_REJECTED, "Pairing rejected");
            return;
        }

        match pending.kind {
            BluetoothPairingKind::ConfirmPasskey(_)
            | BluetoothPairingKind::Authorize
            | BluetoothPairingKind::AuthorizeService { .. }
            | BluetoothPairingKind::DisplayPasskey { .. }
            | BluetoothPairingKind::DisplayPinCode(_) => {
                pending.reply.reply(dispatcher, Vec::new());
            }
            BluetoothPairingKind::RequestPinCode => match validate_bluez_pin_str(pin.as_deref()) {
                Ok(validated) => {
                    pending
                        .reply
                        .reply(dispatcher, vec![Value::String(validated)]);
                }
                Err(msg) => {
                    pending.reply.error(dispatcher, BLUEZ_ERR_REJECTED, msg);
                }
            },
            BluetoothPairingKind::RequestPasskey => {
                let trimmed = pin.as_deref().map(str::trim).unwrap_or("");
                match trimmed.parse::<u32>() {
                    Ok(passkey) if passkey <= 999_999 => {
                        pending
                            .reply
                            .reply(dispatcher, vec![Value::Uint32(passkey)]);
                    }
                    _ => {
                        pending.reply.error(
                            dispatcher,
                            BLUEZ_ERR_REJECTED,
                            "Passkey must be a 6-digit number",
                        );
                    }
                }
            }
        }
    }

    pub(super) fn handle_disconnect(
        &mut self,
        state: &SessionState,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.cancel_coalesce_timer(dispatcher);
        self.pending_agent_replies.clear();
        system_server.remove(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE);
        self.agent_registered = false;
        self.discovery_owned = false;
        self.discovery_starting = false;
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        self.refresh_in_flight = false;
        self.refresh_queued = false;
        self.op_seq = self.op_seq.wrapping_add(1);
        self.last_signal_refresh = None;
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if *snap.bluetooth != BluetoothState::default() {
                snap.bluetooth = Arc::default();
                true
            } else {
                false
            }
        });
    }

    pub(super) fn shutdown(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.cancel_coalesce_timer(dispatcher);
        self.cancel_all_pending_replies(state, dispatcher);

        let was_discovery_owned = std::mem::replace(&mut self.discovery_owned, false);
        self.discovery_starting = false;
        if was_discovery_owned {
            if let (Some(cid), Some(adapter_path)) =
                (conn_id, snapshot_adapter_path(&state.snapshot))
            {
                let mut msg = msg_adapter_method(&adapter_path, "StopDiscovery");
                msg.flags |= FLAG_NO_REPLY_EXPECTED;
                dispatcher.dispatch_to(cid, DbusAction::Send { msg, fds: Vec::new() });
            }
        }

        let was_agent_registered = std::mem::replace(&mut self.agent_registered, false);
        system_server.remove(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE);
        if was_agent_registered {
            if let Some(cid) = conn_id {
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg: msg_unregister_agent(),
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<BluetoothModel>(
                            BluetoothAction::UnregisterAgentReply,
                        ),
                    },
                );
            }
        }
    }

    fn allocate_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }

    fn register_agent(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        system_server.at(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE, BluezAgentHandler);
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: msg_register_agent(),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<BluetoothModel>(
                    BluetoothAction::RegisterAgentReply,
                ),
            },
        );
    }

    fn trigger_refresh(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        if self.refresh_in_flight {
            self.refresh_queued = true;
            return;
        }
        self.refresh_in_flight = true;
        self.dispatch_get_managed_objects(conn_id, dispatcher);
    }

    fn dispatch_get_managed_objects(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let gen = self.refresh_gen;
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: msg_get_managed_objects(),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<BluetoothModel>(move |result| {
                    BluetoothAction::ManagedObjectsReply { gen, result }
                }),
            },
        );
    }

    fn apply_managed_objects_refresh(
        &mut self,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
        mut next: BluetoothState,
    ) {
        let mut clear_pending_replies = false;
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if !next.available || !next.powered || (snap.bluetooth.discovering && !next.discovering)
            {
                self.discovery_owned = false;
            }
            next.power_busy = snap.bluetooth.power_busy;
            next.discovery_owned =
                self.discovery_owned && next.available && next.powered && next.discovering;
            let any_newly_connected = next.devices.iter().any(|d| {
                d.connected
                    && !snap
                        .bluetooth
                        .devices
                        .iter()
                        .any(|prev| prev.object_path == d.object_path && prev.connected)
            });
            next.last_error = if !next.available
                || (snap.bluetooth.powered && !next.powered)
                || any_newly_connected
            {
                None
            } else {
                snap.bluetooth.last_error.clone()
            };
            if !next.available || !next.powered {
                clear_pending_replies = true;
                next.pending_pairing = None;
            } else {
                next.pending_pairing = match &snap.bluetooth.pending_pairing {
                    Some(p)
                        if matches!(
                            p.kind,
                            BluetoothPairingKind::DisplayPasskey { .. }
                                | BluetoothPairingKind::DisplayPinCode(_)
                        ) && (next
                            .devices
                            .iter()
                            .any(|d| d.object_path == p.device_path && d.paired)
                            || (snap
                                .bluetooth
                                .devices
                                .iter()
                                .any(|prev| prev.object_path == p.device_path)
                                && !next
                                    .devices
                                    .iter()
                                    .any(|d| d.object_path == p.device_path))
                            || (snap.bluetooth.devices.iter().any(|prev| {
                                prev.object_path == p.device_path && prev.connected
                            }) && next.devices.iter().any(|d| {
                                d.object_path == p.device_path && !d.connected && !d.paired
                            }))) =>
                    {
                        None
                    }
                    other => other.clone(),
                };
            }
            next.busy_device = if next.available && next.powered {
                snap.bluetooth.busy_device.clone()
            } else {
                None
            };
            if *snap.bluetooth != next {
                snap.bluetooth = Arc::new(next);
                true
            } else {
                false
            }
        });
        if clear_pending_replies {
            self.cancel_all_pending_replies(state, dispatcher);
        }
    }

    fn cancel_all_pending_replies(
        &mut self,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        for (_, pending) in self.pending_agent_replies.drain() {
            pending
                .reply
                .error(dispatcher, BLUEZ_ERR_CANCELED, "Pairing canceled");
        }
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if snap.bluetooth.pending_pairing.is_some() {
                snap.bluetooth_mut().pending_pairing = None;
                true
            } else {
                false
            }
        });
    }

    fn ensure_coalesce_timer_fd(&mut self) -> Option<RawFd> {
        if let Some(fd) = self.coalesce_timer_fd.as_ref() {
            return Some(fd.as_raw_fd());
        }
        let raw = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC) };
        if raw < 0 {
            log::warn!("bluez coalesce timerfd_create failed: {}", std::io::Error::last_os_error());
            return None;
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let raw_fd = owned.as_raw_fd();
        self.coalesce_timer_fd = Some(owned);
        Some(raw_fd)
    }

    fn schedule_coalesced_refresh(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(delay) = bt_signal_refresh_delay(&mut self.last_signal_refresh, Instant::now())
        else {
            self.cancel_coalesce_timer(dispatcher);
            self.trigger_refresh(conn_id, dispatcher);
            return;
        };
        if self.coalesce_armed {
            return;
        }
        let Some(fd) = self.ensure_coalesce_timer_fd() else {
            self.last_signal_refresh = Some(Instant::now());
            self.trigger_refresh(conn_id, dispatcher);
            return;
        };
        let spec = duration_to_itimerspec(delay);
        let rc = unsafe { libc::timerfd_settime(fd, 0, &spec, std::ptr::null_mut()) };
        if rc < 0 {
            log::warn!(
                "bluez coalesce timerfd_settime failed: {}",
                std::io::Error::last_os_error()
            );
            self.last_signal_refresh = Some(Instant::now());
            self.trigger_refresh(conn_id, dispatcher);
            return;
        }
        let ring_id = RingId::fresh();
        self.coalesce_armed = true;
        self.coalesce_ring_id = Some(ring_id);
        dispatcher.dispatch(IoUringAction::Read {
            id: Some(ring_id),
            fd,
            offset: 0,
            length: 8,
            dispatch_to: Redispatcher::to::<BluetoothModel>(move |res| {
                BluetoothAction::CoalesceTimerFired(ring_id, res)
            }),
        });
    }

    fn cancel_coalesce_timer(&mut self, dispatcher: &mut Dispatcher<SessionState>) {
        if let Some(id) = self.coalesce_ring_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: id });
        }
        if self.coalesce_armed {
            if let Some(fd) = self.coalesce_timer_fd.as_ref() {
                let zero = libc::itimerspec {
                    it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
                    it_value: libc::timespec { tv_sec: 0, tv_nsec: 0 },
                };
                unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &zero, std::ptr::null_mut()) };
            }
            self.coalesce_armed = false;
        }
    }
}

fn resolve_device_name(snapshot: &SharedDbusSnapshot, device_path: &str) -> String {
    let from_snapshot = snapshot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .bluetooth
        .devices
        .iter()
        .find(|d| d.object_path == device_path && !d.name.is_empty())
        .map(|d| d.name.clone());
    from_snapshot.unwrap_or_else(|| {
        device_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(device_path)
            .to_string()
    })
}

/// Derive the BlueZ adapter object path from a device object path
/// (e.g. `"/org/bluez/hci1/dev_AA_BB"` -> `Some("/org/bluez/hci1")`),
/// falling back to `fallback_adapter`.
fn resolve_device_adapter_path<'a>(
    device_path: &'a str,
    fallback_adapter: Option<&'a str>,
) -> Option<&'a str> {
    if let Some((parent, leaf)) = device_path.rsplit_once('/') {
        if leaf.starts_with("dev_")
            && parent
                .strip_prefix("/org/bluez/")
                .is_some_and(|adapter| !adapter.is_empty() && !adapter.contains('/'))
        {
            return Some(parent);
        }
    }
    fallback_adapter
}

fn snapshot_adapter_path(snapshot: &SharedDbusSnapshot) -> Option<String> {
    snapshot
        .lock()
        .map(|s| s.bluetooth.adapter_path.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone())
}

fn set_bt_busy(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    path: &str,
    op: BluetoothBusyOp,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let next_busy = Some((path.to_string(), op));
        if snap.bluetooth.busy_device != next_busy || snap.bluetooth.last_error.is_some() {
            let bt = snap.bluetooth_mut();
            bt.busy_device = next_busy;
            bt.last_error = None;
            true
        } else {
            false
        }
    });
}

#[cfg(test)]
mod tests {
    use tema_dbus::{
        server::{ERR_UNKNOWN_METHOD, INTROSPECTABLE_INTERFACE},
        wire::{Message, MessageType},
        DbusError, ReceivedMessage,
    };

    use {
        super::{
            super::{
                bluetooth_wire::{
                    is_critical_bt_props_msg, is_gaming_battery_bt_props_msg,
                    should_refresh_bluetooth_for_props_msg, DBUS_OM_IFACE, DBUS_PROPS_IFACE,
                },
                new_shared_snapshot,
                session_worker::SYSTEM_CONN_ID,
                with_snapshot_mut_for_test, DbusSnapshot,
            },
            *,
        },
        crate::bluetooth::{BLUEZ_BATTERY_IFACE, BLUEZ_ROOT_PATH},
    };

    fn test_state() -> SessionState {
        SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None)
    }

    fn received_agent_call(serial: u32, member: &str, body: Vec<Value>) -> ReceivedMessage {
        let mut msg = Message::method_call(":1.60", BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE, member);
        msg.serial = serial;
        msg.sender = Some(":1.10".to_owned());
        msg.body = body;
        ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_system_sends(dispatcher: &mut Dispatcher<SessionState>) -> Vec<Message> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID)
            .into_iter()
            .filter_map(|action| match action {
                DbusAction::Send { msg, .. } => Some(msg),
                _ => None,
            })
            .collect()
    }

    fn take_system_calls(dispatcher: &mut Dispatcher<SessionState>) -> Vec<Message> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID)
            .into_iter()
            .filter_map(|action| match action {
                DbusAction::Call { msg, .. } => Some(msg),
                _ => None,
            })
            .collect()
    }

    fn managed_objects_reply_msg(
        serial: u32,
        objects: Vec<(&str, Vec<(&str, Vec<(&str, Value)>)>)>,
    ) -> Message {
        let array = Value::Array {
            elem_sig: "{oa{sa{sv}}}".to_string(),
            items: objects
                .into_iter()
                .map(|(path, ifaces)| {
                    Value::DictEntry(
                        Box::new(Value::ObjectPath(path.to_string())),
                        Box::new(Value::Array {
                            elem_sig: "{sa{sv}}".to_string(),
                            items: ifaces
                                .into_iter()
                                .map(|(iface, props)| {
                                    Value::DictEntry(
                                        Box::new(Value::String(iface.to_string())),
                                        Box::new(Value::dict_sv(
                                            props
                                                .into_iter()
                                                .map(|(k, v)| (k.to_string(), v))
                                                .collect(),
                                        )),
                                    )
                                })
                                .collect(),
                        }),
                    )
                })
                .collect(),
        };
        Message::method_return(serial, None).arg(array)
    }

    #[test]
    fn bluez_agent_handler_prompts_defer_reply_and_display_methods_reply_immediately() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        server.at(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE, BluezAgentHandler);
        let mut state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let dev = "/org/bluez/hci0/dev_11_22_33_44_55_66";

        // Introspect includes all 9 Agent1 methods.
        let mut introspect_msg =
            Message::method_call(":1.60", BLUEZ_AGENT_PATH, INTROSPECTABLE_INTERFACE, "Introspect");
        introspect_msg.serial = 100;
        introspect_msg.sender = Some(":1.10".to_owned());
        server.dispatch_method_call(
            &mut state,
            ReceivedMessage { msg: introspect_msg, fds: Vec::new() },
            &mut dispatcher,
        );
        let introspect_replies = take_system_sends(&mut dispatcher);
        assert_eq!(introspect_replies.len(), 1);
        let [Value::String(xml)] = introspect_replies[0].body.as_slice() else {
            panic!("expected Introspect XML string");
        };
        for m in [
            "Release",
            "RequestPinCode",
            "DisplayPinCode",
            "RequestPasskey",
            "DisplayPasskey",
            "RequestConfirmation",
            "RequestAuthorization",
            "AuthorizeService",
            "Cancel",
        ] {
            assert!(xml.contains(&format!("name=\"{m}\"")), "missing {m} in introspection XML");
        }

        // Immediate methods: Release, Cancel, DisplayPasskey, DisplayPinCode.
        server.dispatch_method_call(
            &mut state,
            received_agent_call(1, "Release", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(2, "Cancel", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(
                3,
                "DisplayPasskey",
                vec![Value::ObjectPath(dev.into()), Value::Uint32(123456), Value::Uint16(2)],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(
                4,
                "DisplayPinCode",
                vec![Value::ObjectPath(dev.into()), Value::String("9876".into())],
            ),
            &mut dispatcher,
        );
        let sends = take_system_sends(&mut dispatcher);
        assert_eq!(sends.len(), 4);
        for (idx, msg) in sends.iter().enumerate() {
            assert_eq!(msg.kind, MessageType::MethodReturn);
            assert_eq!(msg.reply_serial, Some((idx + 1) as u32));
            assert!(msg.body.is_empty());
        }
        let actions = dispatcher.test_take_queued_actions::<BluetoothAction>();
        assert_eq!(actions.len(), 4);
        assert!(matches!(actions[0], BluetoothAction::AgentRelease));
        assert!(matches!(actions[1], BluetoothAction::AgentCancel));
        assert!(matches!(
            &actions[2],
            BluetoothAction::AgentDisplayPasskey {
                device_path,
                passkey: 123456,
                entered: 2,
            } if device_path == dev
        ));
        assert!(matches!(
            &actions[3],
            BluetoothAction::AgentDisplayPinCode {
                device_path,
                pincode,
            } if device_path == dev && pincode == "9876"
        ));

        // 5 deferred prompt methods: no immediate reply sent; AgentPrompt queued.
        server.dispatch_method_call(
            &mut state,
            received_agent_call(
                5,
                "RequestConfirmation",
                vec![Value::ObjectPath(dev.into()), Value::Uint32(654321)],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(6, "RequestPinCode", vec![Value::ObjectPath(dev.into())]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(7, "RequestPasskey", vec![Value::ObjectPath(dev.into())]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(8, "RequestAuthorization", vec![Value::ObjectPath(dev.into())]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(
                9,
                "AuthorizeService",
                vec![Value::ObjectPath(dev.into()), Value::String("0000110b".into())],
            ),
            &mut dispatcher,
        );
        assert!(take_system_sends(&mut dispatcher).is_empty());
        let prompt_actions = dispatcher.test_take_queued_actions::<BluetoothAction>();
        assert_eq!(prompt_actions.len(), 5);
        assert!(matches!(
            &prompt_actions[0],
            BluetoothAction::AgentPrompt {
                device_path,
                kind: BluetoothPairingKind::ConfirmPasskey(654321),
                ..
            } if device_path == dev
        ));
        assert!(matches!(
            &prompt_actions[1],
            BluetoothAction::AgentPrompt { kind: BluetoothPairingKind::RequestPinCode, .. }
        ));
        assert!(matches!(
            &prompt_actions[2],
            BluetoothAction::AgentPrompt { kind: BluetoothPairingKind::RequestPasskey, .. }
        ));
        assert!(matches!(
            &prompt_actions[3],
            BluetoothAction::AgentPrompt { kind: BluetoothPairingKind::Authorize, .. }
        ));
        assert!(matches!(
            &prompt_actions[4],
            BluetoothAction::AgentPrompt {
                kind: BluetoothPairingKind::AuthorizeService { uuid },
                ..
            } if uuid == "0000110b"
        ));

        // Malformed args -> ERR_INVALID_ARGS; unknown method -> ERR_UNKNOWN_METHOD.
        server.dispatch_method_call(
            &mut state,
            received_agent_call(10, "RequestConfirmation", vec![Value::String("bad".into())]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_agent_call(11, "NoSuchMethod", vec![]),
            &mut dispatcher,
        );
        let err_sends = take_system_sends(&mut dispatcher);
        assert_eq!(err_sends.len(), 2);
        assert_eq!(err_sends[0].kind, MessageType::Error);
        assert_eq!(err_sends[0].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(err_sends[1].kind, MessageType::Error);
        assert_eq!(err_sends[1].error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));
    }

    #[test]
    fn bluetooth_manager_respond_pairing_validates_pin_and_passkey_and_replies() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        server.at(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE, BluezAgentHandler);
        let mut state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = BluetoothModel::default();
        let dev = "/org/bluez/hci0/dev_AA_BB";

        let prompt_and_take_id = |mgr: &mut BluetoothModel,
                                  server: &mut ObjectServer<SessionState>,
                                  state: &mut SessionState,
                                  dispatcher: &mut Dispatcher<SessionState>,
                                  serial: u32,
                                  member: &str,
                                  args: Vec<Value>|
         -> u64 {
            server.dispatch_method_call(
                state,
                received_agent_call(serial, member, args),
                dispatcher,
            );
            let queued = dispatcher.test_take_queued_actions::<BluetoothAction>();
            assert_eq!(queued.len(), 1);
            let action = queued.into_iter().next().unwrap();
            mgr.handle_action(state, Some(SYSTEM_CONN_ID), server, dispatcher, action);
            state
                .snapshot
                .lock()
                .unwrap()
                .bluetooth
                .pending_pairing
                .as_ref()
                .expect("pending_pairing should be set")
                .request_id
        };

        // RequestPinCode: empty PIN -> Rejected error.
        let req1 = prompt_and_take_id(
            &mut mgr,
            &mut server,
            &mut state,
            &mut dispatcher,
            1,
            "RequestPinCode",
            vec![Value::ObjectPath(dev.into())],
        );
        mgr.handle_agent_respond(&state, &mut dispatcher, req1, true, Some("   ".into()));
        let sent = take_system_sends(&mut dispatcher);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].reply_serial, Some(1));
        assert_eq!(sent[0].error_name.as_deref(), Some(BLUEZ_ERR_REJECTED));
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.pending_pairing, None);

        // RequestPinCode: > 16 UTF-8 bytes -> Rejected error.
        let req2 = prompt_and_take_id(
            &mut mgr,
            &mut server,
            &mut state,
            &mut dispatcher,
            2,
            "RequestPinCode",
            vec![Value::ObjectPath(dev.into())],
        );
        mgr.handle_agent_respond(&state, &mut dispatcher, req2, true, Some("ééééééééa".into()));
        let sent = take_system_sends(&mut dispatcher);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].error_name.as_deref(), Some(BLUEZ_ERR_REJECTED));

        // RequestPinCode: valid trimmed PIN -> MethodReturn(s).
        let req3 = prompt_and_take_id(
            &mut mgr,
            &mut server,
            &mut state,
            &mut dispatcher,
            3,
            "RequestPinCode",
            vec![Value::ObjectPath(dev.into())],
        );
        mgr.handle_agent_respond(&state, &mut dispatcher, req3, true, Some("  1234  ".into()));
        let sent = take_system_sends(&mut dispatcher);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(3));
        assert_eq!(sent[0].body, vec![Value::String("1234".into())]);

        // RequestPasskey: out-of-range -> Rejected error.
        let req4 = prompt_and_take_id(
            &mut mgr,
            &mut server,
            &mut state,
            &mut dispatcher,
            4,
            "RequestPasskey",
            vec![Value::ObjectPath(dev.into())],
        );
        mgr.handle_agent_respond(&state, &mut dispatcher, req4, true, Some("1000000".into()));
        let sent = take_system_sends(&mut dispatcher);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].error_name.as_deref(), Some(BLUEZ_ERR_REJECTED));

        // RequestPasskey: valid 6-digit number -> MethodReturn(u).
        let req5 = prompt_and_take_id(
            &mut mgr,
            &mut server,
            &mut state,
            &mut dispatcher,
            5,
            "RequestPasskey",
            vec![Value::ObjectPath(dev.into())],
        );
        mgr.handle_agent_respond(&state, &mut dispatcher, req5, true, Some("042000".into()));
        let sent = take_system_sends(&mut dispatcher);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(5));
        assert_eq!(sent[0].body, vec![Value::Uint32(42_000)]);

        // ConfirmPasskey: accepted=false -> Rejected error; accepted=true -> empty MethodReturn.
        let req6 = prompt_and_take_id(
            &mut mgr,
            &mut server,
            &mut state,
            &mut dispatcher,
            6,
            "RequestConfirmation",
            vec![Value::ObjectPath(dev.into()), Value::Uint32(111222)],
        );
        mgr.handle_agent_respond(&state, &mut dispatcher, req6, false, None);
        let sent = take_system_sends(&mut dispatcher);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].error_name.as_deref(), Some(BLUEZ_ERR_REJECTED));

        let req7 = prompt_and_take_id(
            &mut mgr,
            &mut server,
            &mut state,
            &mut dispatcher,
            7,
            "RequestAuthorization",
            vec![Value::ObjectPath(dev.into())],
        );
        mgr.handle_agent_respond(&state, &mut dispatcher, req7, true, None);
        let sent = take_system_sends(&mut dispatcher);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(7));
        assert!(sent[0].body.is_empty());
    }

    #[test]
    fn bluetooth_manager_name_owner_changed_cancels_pairing_and_reregisters_agent() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        let mut state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = BluetoothModel::default();

        mgr.setup(
            &state,
            DbusMode::SettingsClient,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
        );
        assert!(server.has_interface(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE));

        let startup_calls = take_system_calls(&mut dispatcher);
        let members: Vec<_> = startup_calls
            .iter()
            .filter_map(|m| m.member.as_deref())
            .collect();
        assert_eq!(
            members,
            vec![
                "AddMatch",
                "AddMatch",
                "AddMatch",
                "AddMatch",
                "AddMatch",
                "AddMatch",
                "RegisterAgent",
                "GetManagedObjects"
            ]
        );

        // Complete RegisterAgentReply -> RequestDefaultAgent dispatched.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::RegisterAgentReply(Ok(ReceivedMessage {
                msg: Message::method_return(1, None),
                fds: Vec::new(),
            })),
        );
        assert!(mgr.agent_registered);
        let req_default_calls = take_system_calls(&mut dispatcher);
        assert_eq!(req_default_calls.len(), 1);
        assert_eq!(req_default_calls[0].member.as_deref(), Some("RequestDefaultAgent"));

        // Complete ManagedObjectsReply -> snapshot becomes available.
        let reply_msg = managed_objects_reply_msg(
            2,
            vec![(
                "/org/bluez/hci0",
                vec![(
                    BLUEZ_ADAPTER_IFACE,
                    vec![
                        ("Powered", Value::Boolean(true)),
                        ("PowerState", Value::String("on".into())),
                    ],
                )],
            )],
        );
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::ManagedObjectsReply {
                gen: mgr.refresh_gen,
                result: Ok(ReceivedMessage { msg: reply_msg, fds: Vec::new() }),
            },
        );
        assert!(state.snapshot.lock().unwrap().bluetooth.available);

        // Queue a deferred pairing prompt.
        server.dispatch_method_call(
            &mut state,
            received_agent_call(
                20,
                "RequestConfirmation",
                vec![Value::ObjectPath("/org/bluez/hci0/dev_AA_BB".into()), Value::Uint32(123456)],
            ),
            &mut dispatcher,
        );
        let prompt_action = dispatcher
            .test_take_queued_actions::<BluetoothAction>()
            .into_iter()
            .next()
            .unwrap();
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            prompt_action,
        );
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .is_some());

        // org.bluez disappears -> pending pairing canceled with BLUEZ_ERR_CANCELED, snapshot cleared.
        let lost_owner =
            Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged")
                .arg(BLUEZ_DEST)
                .arg(":1.15")
                .arg("");
        assert!(!mgr.handle_signal(
            &state,
            DbusMode::SettingsClient,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &lost_owner,
        ));
        assert!(!mgr.agent_registered);
        assert_eq!(*state.snapshot.lock().unwrap().bluetooth, BluetoothState::default());
        let canceled_sends = take_system_sends(&mut dispatcher);
        assert_eq!(canceled_sends.len(), 1);
        assert_eq!(canceled_sends[0].kind, MessageType::Error);
        assert_eq!(canceled_sends[0].reply_serial, Some(20));
        assert_eq!(canceled_sends[0].error_name.as_deref(), Some(BLUEZ_ERR_CANCELED));

        // org.bluez returns -> re-registers agent and triggers immediate GetManagedObjects refresh.
        let gained_owner =
            Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged")
                .arg(BLUEZ_DEST)
                .arg("")
                .arg(":1.99");
        assert!(!mgr.handle_signal(
            &state,
            DbusMode::SettingsClient,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &gained_owner,
        ));
        assert!(server.has_interface(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE));
        let recovery_calls = take_system_calls(&mut dispatcher);
        let recovery_members: Vec<_> = recovery_calls
            .iter()
            .filter_map(|m| m.member.as_deref())
            .collect();
        assert_eq!(recovery_members, vec!["RegisterAgent", "GetManagedObjects"]);

        // Failed RegisterAgentReply unexports BluezAgentHandler.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::RegisterAgentReply(Err(tema_dbus::DbusError::Closed)),
        );
        assert!(!mgr.agent_registered);
        assert!(!server.has_interface(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE));

        // Test coalescing timer + shutdown idempotency.
        let mut props_sig =
            Message::signal("/org/bluez/hci0/dev_AA_BB", DBUS_PROPS_IFACE, "PropertiesChanged")
                .arg(BLUEZ_DEVICE_IFACE)
                .arg(Value::dict_sv(vec![("Alias".into(), Value::String("Headphones".into()))]))
                .arg(Value::string_array(Vec::new()));
        props_sig.kind = MessageType::Signal;
        // First non-critical signal within 250ms of gained_owner arms timerfd & IoUringAction::Read.
        assert!(!mgr.handle_signal(
            &state,
            DbusMode::Daemon,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &props_sig,
        ));
        assert!(mgr.coalesce_armed);
        let ring_id = mgr
            .coalesce_ring_id
            .expect("coalesce ring id should be set");
        let io_actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(io_actions.len(), 1);
        assert!(
            matches!(io_actions[0], IoUringAction::Read { id: Some(id), length: 8, .. } if id == ring_id)
        );

        // Shutdown cancels coalesce timer and is idempotent on second call.
        mgr.shutdown(&state, Some(SYSTEM_CONN_ID), &mut server, &mut dispatcher);
        assert!(!mgr.coalesce_armed);
        assert!(mgr.coalesce_ring_id.is_none());
        let cancel_actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(cancel_actions.len(), 1);
        assert!(matches!(cancel_actions[0], IoUringAction::Cancel { target } if target == ring_id));

        // Gaming battery signal returns true only in Daemon mode.
        let bat_sig =
            Message::signal("/org/bluez/hci0/dev_AA_BB", DBUS_PROPS_IFACE, "PropertiesChanged")
                .arg(BLUEZ_BATTERY_IFACE)
                .arg(Value::dict_sv(vec![("Percentage".into(), Value::Byte(75))]))
                .arg(Value::string_array(Vec::new()));
        assert!(!mgr.handle_signal(
            &state,
            DbusMode::SettingsClient,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &bat_sig,
        ));
        assert!(mgr.handle_signal(
            &state,
            DbusMode::Daemon,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &bat_sig,
        ));

        // ObjectManager signal triggers coalesced refresh.
        let om_sig = Message::signal(BLUEZ_ROOT_PATH, DBUS_OM_IFACE, "InterfacesAdded")
            .arg(Value::ObjectPath("/org/bluez/hci0/dev_CC_DD".into()))
            .arg(Value::Array { elem_sig: "{sa{sv}}".into(), items: Vec::new() });
        assert!(!mgr.handle_signal(
            &state,
            DbusMode::Daemon,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &om_sig,
        ));
        mgr.handle_disconnect(&state, &mut server, &mut dispatcher);
        assert!(!mgr.coalesce_armed);
        assert!(mgr.coalesce_ring_id.is_none());
    }

    #[test]
    fn bluetooth_manager_coalesce_timer_and_display_passkey_merge_rules() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        let state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = BluetoothModel::default();

        // First signal refreshes immediately; second arms timerfd; CoalesceTimerFired triggers refresh.
        let non_critical_sig =
            Message::signal("/org/bluez/hci0/dev_AA_BB", DBUS_PROPS_IFACE, "PropertiesChanged")
                .arg(BLUEZ_DEVICE_IFACE)
                .arg(Value::dict_sv(vec![("Alias".into(), Value::String("Keyboard".into()))]))
                .arg(Value::string_array(Vec::new()));

        mgr.handle_signal(
            &state,
            DbusMode::Daemon,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &non_critical_sig,
        );
        assert_eq!(take_system_calls(&mut dispatcher).len(), 1);
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::ManagedObjectsReply {
                gen: mgr.refresh_gen,
                result: Ok(ReceivedMessage {
                    msg: managed_objects_reply_msg(
                        1,
                        vec![(
                            "/org/bluez/hci0",
                            vec![(BLUEZ_ADAPTER_IFACE, vec![("Powered", Value::Boolean(true))])],
                        )],
                    ),
                    fds: Vec::new(),
                }),
            },
        );

        mgr.handle_signal(
            &state,
            DbusMode::Daemon,
            SYSTEM_CONN_ID,
            &mut server,
            &mut dispatcher,
            &non_critical_sig,
        );
        let ring_id = mgr.coalesce_ring_id.expect("expected coalesce timer armed");
        assert!(take_system_calls(&mut dispatcher).is_empty());

        // Stale timer id is ignored.
        let stale_id = RingId::fresh();
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::CoalesceTimerFired(
                stale_id,
                Ok(ReadWriteCompleted { fd: -1, offset: 0, buffer: vec![0; 8].into_boxed_slice() }),
            ),
        );
        assert!(mgr.coalesce_armed);
        assert!(take_system_calls(&mut dispatcher).is_empty());

        // Matching timer id disarms and triggers GetManagedObjects.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::CoalesceTimerFired(
                ring_id,
                Ok(ReadWriteCompleted { fd: -1, offset: 0, buffer: vec![0; 8].into_boxed_slice() }),
            ),
        );
        assert!(!mgr.coalesce_armed);
        assert_eq!(take_system_calls(&mut dispatcher).len(), 1);

        // AgentDisplayPasskey updates in-place preserving request_id, and auto-dismisses when Paired=true.
        let dev = "/org/bluez/hci0/dev_AA_BB".to_string();
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::AgentDisplayPasskey {
                device_path: dev.clone(),
                passkey: 424242,
                entered: 0,
            },
        );
        let first_id = state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .as_ref()
            .unwrap()
            .request_id;
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::AgentDisplayPasskey {
                device_path: dev.clone(),
                passkey: 424242,
                entered: 3,
            },
        );
        let updated = state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .unwrap();
        assert_eq!(updated.request_id, first_id);
        assert_eq!(
            updated.kind,
            BluetoothPairingKind::DisplayPasskey { passkey: 424242, entered: 3 }
        );

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::ManagedObjectsReply {
                gen: mgr.refresh_gen,
                result: Ok(ReceivedMessage {
                    msg: managed_objects_reply_msg(
                        2,
                        vec![
                            (
                                "/org/bluez/hci0",
                                vec![(
                                    BLUEZ_ADAPTER_IFACE,
                                    vec![("Powered", Value::Boolean(true))],
                                )],
                            ),
                            (
                                &dev,
                                vec![(
                                    BLUEZ_DEVICE_IFACE,
                                    vec![
                                        ("Address", Value::String("AA:BB:CC:DD:EE:FF".into())),
                                        ("Paired", Value::Boolean(true)),
                                    ],
                                )],
                            ),
                        ],
                    ),
                    fds: Vec::new(),
                }),
            },
        );
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.pending_pairing, None);

        // Shutdown dispatches StopDiscovery and UnregisterAgent once (idempotent on second call).
        mgr.discovery_owned = true;
        mgr.agent_registered = true;
        server.at(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE, BluezAgentHandler);
        mgr.shutdown(&state, Some(SYSTEM_CONN_ID), &mut server, &mut dispatcher);
        assert!(!server.has_interface(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE));
        let shutdown_actions = dispatcher.test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID);
        assert_eq!(shutdown_actions.len(), 2);
        assert!(matches!(
            &shutdown_actions[0],
            DbusAction::Send { msg, .. } if msg.member.as_deref() == Some("StopDiscovery")
        ));
        assert!(matches!(
            &shutdown_actions[1],
            DbusAction::Call { msg, .. } if msg.member.as_deref() == Some("UnregisterAgent")
        ));

        mgr.shutdown(&state, Some(SYSTEM_CONN_ID), &mut server, &mut dispatcher);
        assert!(dispatcher
            .test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID)
            .is_empty());
    }

    fn props_changed_msg(iface: &str, changed: Vec<(&str, Value)>) -> Message {
        Message::signal(
            "/org/bluez/hci0/dev_11_22_33_44_55_66",
            DBUS_PROPS_IFACE,
            "PropertiesChanged",
        )
        .arg(iface)
        .arg(Value::dict_sv(
            changed
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        ))
        .arg(Value::string_array(Vec::new()))
    }

    fn props_changed_msg_with_invalidated(
        iface: &str,
        changed: Vec<(&str, Value)>,
        invalidated: Vec<&str>,
    ) -> Message {
        Message::signal(
            "/org/bluez/hci0/dev_11_22_33_44_55_66",
            DBUS_PROPS_IFACE,
            "PropertiesChanged",
        )
        .arg(iface)
        .arg(Value::dict_sv(
            changed
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        ))
        .arg(Value::string_array(invalidated.into_iter().map(str::to_string).collect()))
    }

    #[test]
    fn should_refresh_bluetooth_filters_rssi_and_accepts_relevant_props() {
        let rssi_only = props_changed_msg(BLUEZ_DEVICE_IFACE, vec![("RSSI", Value::Int16(-52))]);
        assert!(!should_refresh_bluetooth_for_props_msg(&rssi_only));

        for key in ["Connected", "Paired", "Trusted", "Alias", "Name", "Icon"] {
            let msg = props_changed_msg(BLUEZ_DEVICE_IFACE, vec![(key, Value::Boolean(true))]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&msg),
                "expected Device1.{key} to trigger refresh"
            );
        }

        let bat_pct = props_changed_msg(BLUEZ_BATTERY_IFACE, vec![("Percentage", Value::Byte(85))]);
        assert!(should_refresh_bluetooth_for_props_msg(&bat_pct));

        let bat_other = props_changed_msg(BLUEZ_BATTERY_IFACE, vec![("Other", Value::Byte(1))]);
        assert!(!should_refresh_bluetooth_for_props_msg(&bat_other));

        let adapter_powered =
            props_changed_msg(BLUEZ_ADAPTER_IFACE, vec![("Powered", Value::Boolean(true))]);
        assert!(should_refresh_bluetooth_for_props_msg(&adapter_powered));

        let adapter_disc =
            props_changed_msg(BLUEZ_ADAPTER_IFACE, vec![("Discovering", Value::Boolean(false))]);
        assert!(should_refresh_bluetooth_for_props_msg(&adapter_disc));

        let adapter_other =
            props_changed_msg(BLUEZ_ADAPTER_IFACE, vec![("Alias", Value::String("hci0".into()))]);
        assert!(!should_refresh_bluetooth_for_props_msg(&adapter_other));

        let unrelated =
            props_changed_msg("org.example.Other", vec![("Connected", Value::Boolean(true))]);
        assert!(!should_refresh_bluetooth_for_props_msg(&unrelated));
    }

    #[test]
    fn should_refresh_bluetooth_accepts_new_props_and_invalidated() {
        for key in ["Blocked", "Bonded", "ServicesResolved"] {
            let changed_msg =
                props_changed_msg(BLUEZ_DEVICE_IFACE, vec![(key, Value::Boolean(true))]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&changed_msg),
                "expected Device1.{key} changed to trigger refresh"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(BLUEZ_DEVICE_IFACE, vec![], vec![key]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&invalidated_msg),
                "expected Device1.{key} invalidated to trigger refresh"
            );
        }

        for (key, val) in [
            ("PowerState", Value::String("off-blocked".into())),
            ("Discoverable", Value::Boolean(true)),
            ("Pairable", Value::Boolean(true)),
        ] {
            let changed_msg = props_changed_msg(BLUEZ_ADAPTER_IFACE, vec![(key, val)]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&changed_msg),
                "expected Adapter1.{key} changed to trigger refresh"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(BLUEZ_ADAPTER_IFACE, vec![], vec![key]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&invalidated_msg),
                "expected Adapter1.{key} invalidated to trigger refresh"
            );
        }

        let bat_invalidated =
            props_changed_msg_with_invalidated(BLUEZ_BATTERY_IFACE, vec![], vec!["Percentage"]);
        assert!(should_refresh_bluetooth_for_props_msg(&bat_invalidated));
    }

    #[test]
    fn format_bluez_error_maps_known_bluez_errors() {
        let mk_err = |name: &str, detail: Option<&str>| DbusError::RemoteError {
            name: name.to_string(),
            message: detail.unwrap_or("").to_string(),
        };

        assert_eq!(
            format_bluez_dbus_error(
                "Bluetooth power",
                &mk_err("org.bluez.Error.Failed", Some("Blocked through rfkill"))
            ),
            "Bluetooth is blocked by hardware switch (rfkill)"
        );
        assert_eq!(
            format_bluez_dbus_error("Pair", &mk_err("org.bluez.Error.AuthenticationFailed", None)),
            "Authentication failed"
        );
        assert_eq!(
            format_bluez_dbus_error(
                "Pair",
                &mk_err("org.bluez.Error.AuthenticationCanceled", None)
            ),
            "Pair canceled"
        );
        assert_eq!(
            format_bluez_dbus_error(
                "Connect",
                &mk_err("org.bluez.Error.Failed", Some("br-connection-page-timeout"))
            ),
            "Device did not respond (out of range or powered off)"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("org.bluez.Error.AlreadyConnected", None)),
            "Device is already connected"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("org.bluez.Error.NotReady", None)),
            "Bluetooth adapter is not ready"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("org.freedesktop.DBus.Error.NoReply", None)),
            "Connect timed out"
        );
        let generic = format_bluez_dbus_error(
            "Connect",
            &mk_err("org.bluez.Error.Failed", Some("Input/output error")),
        );
        assert!(generic.starts_with("Connect failed: "), "unexpected generic message: {generic}");
    }

    #[test]
    fn resolve_device_adapter_path_extracts_parent_adapter() {
        assert_eq!(
            resolve_device_adapter_path("/org/bluez/hci1/dev_AA_BB", Some("/org/bluez/hci0")),
            Some("/org/bluez/hci1")
        );
        assert_eq!(
            resolve_device_adapter_path("/org/bluez/hci0", Some("/org/bluez/hci0")),
            Some("/org/bluez/hci0")
        );
        assert_eq!(
            resolve_device_adapter_path("not/a/bluez/path", Some("/org/bluez/hci0")),
            Some("/org/bluez/hci0")
        );
        assert_eq!(resolve_device_adapter_path("not/a/bluez/path", None), None);
    }

    #[test]
    fn dispatch_clear_error_and_stop_discovery_without_ownership_are_sync_noops() {
        use super::super::create_wakeup_pipe;

        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let state = SessionState::new_for_test(
            new_shared_snapshot(DbusSnapshot::default()),
            Some(Arc::new(write_fd)),
        );
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            let bt = snap.bluetooth_mut();
            bt.last_error = Some("Old error".to_string());
            bt.discovering = true;
        });
        let mut mgr = BluetoothModel::default();
        let mut dispatcher = Dispatcher::<SessionState>::default();

        // ClearError clears last_error and wakes UI pipe.
        mgr.handle_command(&state, None, &mut dispatcher, BluetoothCommand::ClearError);
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.last_error, None);
        let mut buf = [0u8; 8];
        let rc = unsafe {
            libc::read(
                std::os::fd::AsRawFd::as_raw_fd(&read_fd),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert!(rc > 0, "expected ClearError to wake UI pipe");

        // StopDiscovery without ownership is a sync no-op (no error, no wakeup, no D-Bus calls).
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::StopDiscovery,
        );
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.last_error, None);
        assert!(!mgr.discovery_owned);
        assert!(take_system_calls(&mut dispatcher).is_empty());
        let rc2 = unsafe {
            libc::read(
                std::os::fd::AsRawFd::as_raw_fd(&read_fd),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert_eq!(rc2, -1);
    }

    #[test]
    fn cancel_op_clears_busy_and_invalidates_op_seq() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        server.at(BLUEZ_AGENT_PATH, BLUEZ_AGENT_IFACE, BluezAgentHandler);
        let mut state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = BluetoothModel::default();
        let dev_path = "/org/bluez/hci0/dev_11_22".to_string();

        mgr.op_seq = 5;
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.bluetooth_mut().busy_device = Some((dev_path.clone(), BluetoothBusyOp::Pairing));
        });

        server.dispatch_method_call(
            &mut state,
            received_agent_call(
                77,
                "RequestConfirmation",
                vec![Value::ObjectPath(dev_path.clone()), Value::Uint32(123456)],
            ),
            &mut dispatcher,
        );
        let prompt_action = dispatcher
            .test_take_queued_actions::<BluetoothAction>()
            .into_iter()
            .next()
            .unwrap();
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            prompt_action,
        );

        // Canceling a different device does nothing.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::CancelOp("/org/bluez/hci0/dev_99_88".to_string()),
        );
        assert_eq!(mgr.op_seq, 5);
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .busy_device
            .is_some());
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .is_some());
        assert!(take_system_sends(&mut dispatcher).is_empty());
        assert!(take_system_calls(&mut dispatcher).is_empty());

        // Canceling the matching device invalidates op_seq, clears busy_device, cancels pairing,
        // and dispatches CancelPairing.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::CancelOp(dev_path.clone()),
        );
        assert_eq!(mgr.op_seq, 6);
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.busy_device, None);
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.pending_pairing, None);
        let actions = dispatcher.test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID);
        let mut canceled = Vec::new();
        let mut calls = Vec::new();
        for action in actions {
            match action {
                DbusAction::Send { msg, .. } => canceled.push(msg),
                DbusAction::Call { msg, .. } => calls.push(msg),
                _ => {}
            }
        }
        assert_eq!(canceled.len(), 1);
        assert_eq!(canceled[0].kind, MessageType::Error);
        assert_eq!(canceled[0].reply_serial, Some(77));
        assert_eq!(canceled[0].error_name.as_deref(), Some(BLUEZ_ERR_CANCELED));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path.as_deref(), Some(dev_path.as_str()));
        assert_eq!(calls[0].member.as_deref(), Some("CancelPairing"));

        // Connecting op dispatches Disconnect on CancelOp; Disconnecting/Removing skip D-Bus call.
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.bluetooth_mut().busy_device =
                Some((dev_path.clone(), BluetoothBusyOp::Connecting));
        });
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::CancelOp(dev_path.clone()),
        );
        let calls = take_system_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].member.as_deref(), Some("Disconnect"));

        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.bluetooth_mut().busy_device = Some((dev_path.clone(), BluetoothBusyOp::Removing));
        });
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::CancelOp(dev_path),
        );
        assert!(take_system_calls(&mut dispatcher).is_empty());
    }

    #[test]
    fn pair_chains_trusted_and_connect_and_cancel_op_invalidates_op_seq() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        let state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = BluetoothModel::default();
        let dev = "/org/bluez/hci0/dev_AA_BB".to_string();

        // 1. Pair -> sets busy_device=Pairing, dispatches Device1.Pair.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::Pair(dev.clone()),
        );
        let seq1 = mgr.op_seq;
        assert_eq!(
            state.snapshot.lock().unwrap().bluetooth.busy_device,
            Some((dev.clone(), BluetoothBusyOp::Pairing))
        );
        let pair_calls = take_system_calls(&mut dispatcher);
        assert_eq!(pair_calls.len(), 1);
        assert_eq!(pair_calls[0].member.as_deref(), Some("Pair"));

        // 2. PairReply(Ok) -> dispatches Properties.Set(Device1, Trusted, true).
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::PairReply {
                seq: seq1,
                dev_path: dev.clone(),
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(1, None),
                    fds: Vec::new(),
                }),
            },
        );
        let trust_calls = take_system_calls(&mut dispatcher);
        assert_eq!(trust_calls.len(), 1);
        assert_eq!(trust_calls[0].member.as_deref(), Some("Set"));
        assert_eq!(trust_calls[0].body()[0], Value::String(BLUEZ_DEVICE_IFACE.into()));
        assert_eq!(trust_calls[0].body()[1], Value::String("Trusted".into()));
        assert_eq!(trust_calls[0].body()[2], Value::Variant(Box::new(Value::Boolean(true))));

        // 3. PairTrustedReply (even on non-fatal Err) -> updates busy_device=Connecting & dispatches Connect.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::PairTrustedReply {
                seq: seq1,
                dev_path: dev.clone(),
                result: Err(DbusError::RemoteError {
                    name: "org.freedesktop.DBus.Error.Failed".into(),
                    message: "trust warn".into(),
                }),
            },
        );
        assert_eq!(
            state.snapshot.lock().unwrap().bluetooth.busy_device,
            Some((dev.clone(), BluetoothBusyOp::Connecting))
        );
        let connect_calls = take_system_calls(&mut dispatcher);
        assert_eq!(connect_calls.len(), 1);
        assert_eq!(connect_calls[0].member.as_deref(), Some("Connect"));

        // 4. PairConnectReply (even on non-fatal Err) -> clears busy_device without setting last_error, triggers refresh.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::PairConnectReply {
                seq: seq1,
                dev_path: dev.clone(),
                result: Err(DbusError::RemoteError {
                    name: "org.bluez.Error.Failed".into(),
                    message: "connect warn".into(),
                }),
            },
        );
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.busy_device, None);
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.last_error, None);
        let refresh_calls = take_system_calls(&mut dispatcher);
        assert_eq!(refresh_calls.len(), 1);
        assert_eq!(refresh_calls[0].member.as_deref(), Some("GetManagedObjects"));

        // Complete the in-flight refresh so subsequent refreshes are dispatched directly.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::ManagedObjectsReply {
                gen: mgr.refresh_gen,
                result: Ok(ReceivedMessage {
                    msg: managed_objects_reply_msg(10, vec![]),
                    fds: Vec::new(),
                }),
            },
        );

        // 5. CancelOp invalidates op_seq so a stale PairReply(Ok) does NOT chain Trusted/Connect.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::Pair(dev.clone()),
        );
        let stale_seq = mgr.op_seq;
        let _ = take_system_calls(&mut dispatcher);

        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::CancelOp(dev.clone()),
        );
        assert!(mgr.op_seq > stale_seq);
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.busy_device, None);
        let cancel_calls = take_system_calls(&mut dispatcher);
        assert_eq!(cancel_calls.len(), 1);
        assert_eq!(cancel_calls[0].member.as_deref(), Some("CancelPairing"));

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::PairReply {
                seq: stale_seq,
                dev_path: dev,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(11, None),
                    fds: Vec::new(),
                }),
            },
        );
        let stale_followups = take_system_calls(&mut dispatcher);
        assert_eq!(stale_followups.len(), 1);
        assert_eq!(stale_followups[0].member.as_deref(), Some("GetManagedObjects"));
    }

    #[test]
    fn bluetooth_manager_commands_set_powered_discovery_connect_remove_and_props() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        let state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = BluetoothModel::default();
        let adapter = "/org/bluez/hci0".to_string();
        let dev = "/org/bluez/hci0/dev_AA_BB".to_string();

        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            let bt = snap.bluetooth_mut();
            bt.adapter_path = Some(adapter.clone());
            bt.powered = false;
        });

        // ToggleDiscovery while powered=false sets error without D-Bus calls.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::ToggleDiscovery,
        );
        assert_eq!(
            state
                .snapshot
                .lock()
                .unwrap()
                .bluetooth
                .last_error
                .as_deref(),
            Some("Turn on Bluetooth before scanning")
        );
        assert!(take_system_calls(&mut dispatcher).is_empty());

        // SetPowered(true) sets power_busy, clears last_error, dispatches Properties.Set(Powered).
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::SetPowered(true),
        );
        assert!(state.snapshot.lock().unwrap().bluetooth.power_busy);
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.last_error, None);
        let calls = take_system_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].member.as_deref(), Some("Set"));
        assert_eq!(calls[0].body()[1], Value::String("Powered".into()));

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::SetPoweredReply {
                path: adapter.clone(),
                powered: true,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(1, None),
                    fds: Vec::new(),
                }),
            },
        );
        assert!(!state.snapshot.lock().unwrap().bluetooth.power_busy);
        let _ = take_system_calls(&mut dispatcher);

        // ToggleDiscovery when powered=true and discovering=true (owned by another client) is a no-op.
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            let bt = snap.bluetooth_mut();
            bt.powered = true;
            bt.discovering = true;
        });
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::ToggleDiscovery,
        );
        assert!(take_system_calls(&mut dispatcher).is_empty());

        // ToggleDiscovery when powered=true and discovering=false starts discovery.
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.bluetooth_mut().discovering = false;
        });
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::ToggleDiscovery,
        );
        assert!(mgr.discovery_starting);
        let start_calls = take_system_calls(&mut dispatcher);
        assert_eq!(start_calls.len(), 1);
        assert_eq!(start_calls[0].member.as_deref(), Some("StartDiscovery"));

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::StartDiscoveryReply {
                path: adapter.clone(),
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(2, None),
                    fds: Vec::new(),
                }),
            },
        );
        assert!(!mgr.discovery_starting);
        assert!(mgr.discovery_owned);
        let _ = take_system_calls(&mut dispatcher);

        // ToggleDiscovery again stops discovery; "no discovery started" error is ignored.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::ToggleDiscovery,
        );
        assert!(!mgr.discovery_owned);
        let stop_calls = take_system_calls(&mut dispatcher);
        assert_eq!(stop_calls.len(), 1);
        assert_eq!(stop_calls[0].member.as_deref(), Some("StopDiscovery"));
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::StopDiscoveryReply {
                path: adapter,
                result: Err(DbusError::RemoteError {
                    name: "org.bluez.Error.Failed".into(),
                    message: "No discovery started".into(),
                }),
            },
        );
        assert_eq!(state.snapshot.lock().unwrap().bluetooth.last_error, None);
        let _ = take_system_calls(&mut dispatcher);

        // Remove resolves parent adapter path and calls Adapter1.RemoveDevice.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::Remove(dev.clone()),
        );
        assert_eq!(
            state.snapshot.lock().unwrap().bluetooth.busy_device,
            Some((dev.clone(), BluetoothBusyOp::Removing))
        );
        let rm_calls = take_system_calls(&mut dispatcher);
        assert_eq!(rm_calls.len(), 1);
        assert_eq!(rm_calls[0].path.as_deref(), Some("/org/bluez/hci0"));
        assert_eq!(rm_calls[0].member.as_deref(), Some("RemoveDevice"));
        assert_eq!(rm_calls[0].body(), &[Value::ObjectPath(dev.clone())]);

        // SetTrusted / SetBlocked / SetDiscoverable dispatch Properties.Set.
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::SetTrusted { path: dev.clone(), trusted: true },
        );
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::SetBlocked { path: dev, blocked: false },
        );
        mgr.handle_command(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            BluetoothCommand::SetDiscoverable(true),
        );
        let prop_calls = take_system_calls(&mut dispatcher);
        assert_eq!(prop_calls.len(), 3);
        assert_eq!(prop_calls[0].body()[1], Value::String("Trusted".into()));
        assert_eq!(prop_calls[1].body()[1], Value::String("Blocked".into()));
        assert_eq!(prop_calls[2].body()[1], Value::String("Discoverable".into()));
    }

    #[test]
    fn is_critical_bt_props_msg_identifies_power_and_connection_changes() {
        for (iface, key, val) in [
            (BLUEZ_DEVICE_IFACE, "Connected", Value::Boolean(true)),
            (BLUEZ_DEVICE_IFACE, "Paired", Value::Boolean(true)),
            (BLUEZ_ADAPTER_IFACE, "Powered", Value::Boolean(true)),
            (BLUEZ_ADAPTER_IFACE, "PowerState", Value::String("on".into())),
            (BLUEZ_ADAPTER_IFACE, "Discovering", Value::Boolean(true)),
        ] {
            let changed_msg = props_changed_msg(iface, vec![(key, val)]);
            assert!(
                is_critical_bt_props_msg(&changed_msg),
                "expected {iface}.{key} changed to be critical"
            );

            let invalidated_msg = props_changed_msg_with_invalidated(iface, vec![], vec![key]);
            assert!(
                is_critical_bt_props_msg(&invalidated_msg),
                "expected {iface}.{key} invalidated to be critical"
            );
        }

        for (iface, key, val) in [
            (BLUEZ_DEVICE_IFACE, "Alias", Value::String("Headphones".into())),
            (BLUEZ_DEVICE_IFACE, "Name", Value::String("Headphones".into())),
            (BLUEZ_DEVICE_IFACE, "Icon", Value::String("audio-headphones".into())),
            (BLUEZ_BATTERY_IFACE, "Percentage", Value::Byte(80)),
        ] {
            let msg = props_changed_msg(iface, vec![(key, val)]);
            assert!(!is_critical_bt_props_msg(&msg), "expected {iface}.{key} not to be critical");
        }
    }

    #[test]
    fn is_gaming_battery_bt_props_msg_matches_battery_and_connected() {
        let bat_msg = props_changed_msg(BLUEZ_BATTERY_IFACE, vec![("Percentage", Value::Byte(75))]);
        assert!(is_gaming_battery_bt_props_msg(&bat_msg));

        let bat_inv =
            props_changed_msg_with_invalidated(BLUEZ_BATTERY_IFACE, vec![], vec!["Percentage"]);
        assert!(is_gaming_battery_bt_props_msg(&bat_inv));

        let conn_msg =
            props_changed_msg(BLUEZ_DEVICE_IFACE, vec![("Connected", Value::Boolean(true))]);
        assert!(is_gaming_battery_bt_props_msg(&conn_msg));

        let conn_inv =
            props_changed_msg_with_invalidated(BLUEZ_DEVICE_IFACE, vec![], vec!["Connected"]);
        assert!(is_gaming_battery_bt_props_msg(&conn_inv));

        let alias_msg =
            props_changed_msg(BLUEZ_DEVICE_IFACE, vec![("Alias", Value::String("Mouse".into()))]);
        assert!(!is_gaming_battery_bt_props_msg(&alias_msg));

        let disc_msg =
            props_changed_msg(BLUEZ_ADAPTER_IFACE, vec![("Discovering", Value::Boolean(true))]);
        assert!(!is_gaming_battery_bt_props_msg(&disc_msg));
    }

    #[test]
    fn bluez_agent_display_passkey_updates_in_place_and_display_pin_code_sets_prompt() {
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        let state = test_state();
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = BluetoothModel::default();
        let dev = "/org/bluez/hci0/dev_AA_BB".to_string();

        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::AgentDisplayPasskey {
                device_path: dev.clone(),
                passkey: 42,
                entered: 0,
            },
        );
        let first = state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("first display_passkey should set pending_pairing");
        assert_eq!(first.kind, BluetoothPairingKind::DisplayPasskey { passkey: 42, entered: 0 });

        // Keystroke update for same (device, passkey) preserves request_id.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::AgentDisplayPasskey {
                device_path: dev.clone(),
                passkey: 42,
                entered: 3,
            },
        );
        let updated = state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("updated display_passkey should keep pending_pairing");
        assert_eq!(updated.request_id, first.request_id);
        assert_eq!(updated.kind, BluetoothPairingKind::DisplayPasskey { passkey: 42, entered: 3 });

        // Different passkey allocates a new request_id.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::AgentDisplayPasskey {
                device_path: dev.clone(),
                passkey: 99,
                entered: 0,
            },
        );
        let replaced = state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("different passkey should replace pending_pairing");
        assert_ne!(replaced.request_id, first.request_id);
        assert_eq!(replaced.kind, BluetoothPairingKind::DisplayPasskey { passkey: 99, entered: 0 });

        // DisplayPinCode replaces pending_pairing with a new request_id.
        mgr.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut server,
            &mut dispatcher,
            BluetoothAction::AgentDisplayPinCode { device_path: dev, pincode: "1234".to_string() },
        );
        let pin_prompt = state
            .snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("display_pin_code should set pending_pairing");
        assert_ne!(pin_prompt.request_id, replaced.request_id);
        assert_eq!(pin_prompt.kind, BluetoothPairingKind::DisplayPinCode("1234".to_string()));
    }

    #[test]
    fn format_bluez_error_covers_upstream_bluez_errors() {
        let mk_err = |msg: &str| DbusError::RemoteError {
            name: "org.bluez.Error.Failed".to_string(),
            message: msg.to_string(),
        };
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("Page Timeout")),
            "Device did not respond (out of range or powered off)"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("br-connection-key-missing")),
            "Pairing key missing — remove and re-pair the device"
        );
        assert_eq!(
            format_bluez_dbus_error(
                "Connect",
                &DbusError::RemoteError {
                    name: "org.bluez.Error.BREDR.ProfileUnavailable".into(),
                    message: String::new(),
                }
            ),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("br-connection-profile-unavailable")),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("No more profiles available")),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("br-connection-already-connected")),
            "Device is already connected"
        );
        assert_eq!(
            format_bluez_dbus_error(
                "Pair",
                &DbusError::RemoteError {
                    name: "org.bluez.Error.AlreadyExists".into(),
                    message: String::new(),
                }
            ),
            "Device is already paired"
        );
        assert_eq!(
            format_bluez_dbus_error("Pair", &mk_err("Already Paired")),
            "Device is already paired"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("le-connection-refused")),
            "Connection refused by device"
        );
        assert_eq!(
            format_bluez_dbus_error(
                "Connect",
                &DbusError::RemoteError {
                    name: "org.bluez.Error.Busy".into(),
                    message: String::new(),
                }
            ),
            "Bluetooth adapter or device is busy"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("br-connection-busy")),
            "Bluetooth adapter or device is busy"
        );
        assert_eq!(
            format_bluez_dbus_error("Connect", &mk_err("br-connection-adapter-not-powered")),
            "Bluetooth adapter is not ready"
        );
        assert_eq!(
            format_bluez_dbus_error(
                "Pair",
                &DbusError::RemoteError {
                    name: "org.bluez.Error.AuthenticationTimeout".into(),
                    message: String::new(),
                }
            ),
            "Pair timed out"
        );
    }

    #[test]
    fn validate_bluez_pin_code_enforces_1_to_16_bytes() {
        assert_eq!(validate_bluez_pin_str(None), Err("PIN cannot be empty"));
        assert_eq!(validate_bluez_pin_str(Some("   \t\n ")), Err("PIN cannot be empty"));
        assert_eq!(validate_bluez_pin_str(Some("  1234  ")).unwrap(), "1234");
        assert_eq!(validate_bluez_pin_str(Some("1234567890123456")).unwrap(), "1234567890123456");
        assert_eq!(
            validate_bluez_pin_str(Some("12345678901234567")),
            Err("PIN must be at most 16 characters")
        );
        // 17 bytes via multi-byte UTF-8 even though char count is < 16.
        assert_eq!(
            validate_bluez_pin_str(Some("ééééééééa")),
            Err("PIN must be at most 16 characters")
        );
    }

    #[test]
    fn bt_signal_refresh_coalescing_throttles_bursts() {
        let mut last = None;
        let t0 = Instant::now();
        assert_eq!(bt_signal_refresh_delay(&mut last, t0), None);
        assert_eq!(last, Some(t0));

        assert_eq!(
            bt_signal_refresh_delay(&mut last, t0 + Duration::from_millis(50)),
            Some(Duration::from_millis(200))
        );
        assert_eq!(last, Some(t0));

        assert_eq!(
            bt_signal_refresh_delay(&mut last, t0 + Duration::from_millis(200)),
            Some(Duration::from_millis(50))
        );
        assert_eq!(last, Some(t0));

        let t_next = t0 + Duration::from_millis(250);
        assert_eq!(bt_signal_refresh_delay(&mut last, t_next), None);
        assert_eq!(last, Some(t_next));
    }
}
