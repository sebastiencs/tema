use std::{
    cmp::Reverse,
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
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
        Dispatcher, Redispatcher,
    },
    zbus::{
        fdo::{
            InterfacesAddedStream, InterfacesRemovedStream, ObjectManagerProxy, PropertiesProxy,
        },
        names::InterfaceName,
        Connection, MatchRule, ObjectPath, OwnedVariant, Variant,
    },
};

use {
    super::{
        bluetooth_wire::{
            self, is_bluez_object_manager_signal, msg_adapter_method, msg_get_managed_objects,
            msg_register_agent, msg_request_default_agent, msg_unregister_agent,
            parse_managed_objects, BLUEZ_AGENT_IFACE, BLUEZ_ERR_CANCELED, BLUEZ_ERR_REJECTED,
            MATCH_BLUEZ_INTERFACES_ADDED, MATCH_BLUEZ_INTERFACES_REMOVED, MATCH_BLUEZ_NAME_OWNER,
            MATCH_BLUEZ_PROPS_CHANGED,
        },
        extract_str,
        session_worker::{
            SessionState, SessionWorkerAction, SessionWorkerModel, DBUS_CALL_TIMEOUT,
        },
        update_snapshot, DbusMode, DbusSnapshot,
    },
    crate::bluetooth::{
        sort_bt_devices, BluetoothBusyOp, BluetoothCommand, BluetoothDevice, BluetoothPairingKind,
        BluetoothPairingPrompt, BluetoothPowerState, BluetoothState, BLUEZ_ADAPTER_IFACE,
        BLUEZ_AGENT_MANAGER_IFACE, BLUEZ_AGENT_MANAGER_PATH, BLUEZ_AGENT_PATH, BLUEZ_BATTERY_IFACE,
        BLUEZ_DEST, BLUEZ_DEVICE_IFACE, BLUEZ_ROOT_PATH,
    },
};

const BT_SIGNAL_REFRESH_COALESCE: Duration = Duration::from_millis(250);

#[allow(dead_code)]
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
#[allow(dead_code)]
pub(super) enum BluetoothAction {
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
}

#[allow(dead_code)]
fn invalid_args(message: impl Into<String>) -> CallOutcome {
    CallOutcome::Error { name: ERR_INVALID_ARGS.to_owned(), message: message.into() }
}

#[allow(dead_code)]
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
        .dispatch(SessionWorkerAction::Bluetooth(BluetoothAction::AgentPrompt {
            device_path,
            kind,
            reply,
        }));
    CallOutcome::Deferred
}

#[allow(dead_code)]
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
                ctx.dispatcher()
                    .dispatch(SessionWorkerAction::Bluetooth(BluetoothAction::AgentRelease));
                CallOutcome::Reply(Vec::new())
            }
            "Cancel" => {
                if !args.is_empty() {
                    return invalid_args("Cancel expects ()");
                }
                ctx.dispatcher()
                    .dispatch(SessionWorkerAction::Bluetooth(BluetoothAction::AgentCancel));
                CallOutcome::Reply(Vec::new())
            }
            "DisplayPasskey" => {
                let Ok(
                    [Value::ObjectPath(device_path), Value::Uint32(passkey), Value::Uint16(entered)],
                ) = <[Value; 3]>::try_from(args)
                else {
                    return invalid_args("DisplayPasskey expects (o, u, q)");
                };
                ctx.dispatcher().dispatch(SessionWorkerAction::Bluetooth(
                    BluetoothAction::AgentDisplayPasskey { device_path, passkey, entered },
                ));
                CallOutcome::Reply(Vec::new())
            }
            "DisplayPinCode" => {
                let Ok([Value::ObjectPath(device_path), Value::String(pincode)]) =
                    <[Value; 2]>::try_from(args)
                else {
                    return invalid_args("DisplayPinCode expects (o, s)");
                };
                ctx.dispatcher().dispatch(SessionWorkerAction::Bluetooth(
                    BluetoothAction::AgentDisplayPinCode { device_path, pincode },
                ));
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

#[allow(dead_code)]
struct PendingAgentReply {
    device_path: String,
    kind: BluetoothPairingKind,
    reply: ReplyHandle<SessionState>,
}

#[allow(dead_code)]
pub(super) struct BluetoothManager {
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

impl Default for BluetoothManager {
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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
            dispatch_to: Redispatcher::to::<SessionWorkerModel>(move |result| {
                SessionWorkerAction::Bluetooth(BluetoothAction::MatchRuleReply { label, result })
            }),
        },
    );
}

#[allow(dead_code)]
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

#[allow(dead_code)]
impl BluetoothManager {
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
                    snap.bluetooth.available = false;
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
        dispatch_bt_match(cid, dispatcher, MATCH_BLUEZ_PROPS_CHANGED, "bluez-props-changed");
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
                                dispatch_to: Redispatcher::to::<SessionWorkerModel>(|result| {
                                    SessionWorkerAction::Bluetooth(
                                        BluetoothAction::RequestDefaultAgentReply(result),
                                    )
                                }),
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
                    snap.bluetooth.pending_pairing = Some(prompt);
                    true
                });
            }
            BluetoothAction::AgentDisplayPasskey { device_path, passkey, entered } => {
                let mut updated_in_place = false;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if let Some(existing) = snap.bluetooth.pending_pairing.as_mut() {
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
                            let changed = existing.kind != next_kind;
                            existing.kind = next_kind;
                            return changed;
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
                        snap.bluetooth.pending_pairing = Some(prompt);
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
                    snap.bluetooth.pending_pairing = Some(prompt);
                    true
                });
            }
            BluetoothAction::AgentRelease | BluetoothAction::AgentCancel => {
                self.cancel_all_pending_replies(state, dispatcher);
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
                        if snap.bluetooth != BluetoothState::default() {
                            snap.bluetooth = BluetoothState::default();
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
                snap.bluetooth.pending_pairing = None;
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
            if snap.bluetooth != BluetoothState::default() {
                snap.bluetooth = BluetoothState::default();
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
                        dispatch_to: Redispatcher::to::<SessionWorkerModel>(|result| {
                            SessionWorkerAction::Bluetooth(BluetoothAction::UnregisterAgentReply(
                                result,
                            ))
                        }),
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
                dispatch_to: Redispatcher::to::<SessionWorkerModel>(|result| {
                    SessionWorkerAction::Bluetooth(BluetoothAction::RegisterAgentReply(result))
                }),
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
                dispatch_to: Redispatcher::to::<SessionWorkerModel>(move |result| {
                    SessionWorkerAction::Bluetooth(BluetoothAction::ManagedObjectsReply {
                        gen,
                        result,
                    })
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
            if snap.bluetooth != next {
                snap.bluetooth = next;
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
                snap.bluetooth.pending_pairing = None;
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
            dispatch_to: Redispatcher::to::<SessionWorkerModel>(move |res| {
                SessionWorkerAction::Bluetooth(BluetoothAction::CoalesceTimerFired(ring_id, res))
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

/// D-Bus error returned by `org.bluez.Agent1` callbacks.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error", impl_display = true)]
pub enum BluezAgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
    Canceled(String),
}

pub(super) enum PairingReply {
    Accepted(Option<String>),
    Rejected,
    Canceled,
}

#[derive(Clone)]
pub(super) struct PendingPairingReplies {
    pending: Arc<Mutex<HashMap<u64, async_channel::Sender<PairingReply>>>>,
    next_id: Arc<AtomicU64>,
}

impl PendingPairingReplies {
    pub(super) fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(super) fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn insert(
        &self,
    ) -> (u64, async_channel::Sender<PairingReply>, async_channel::Receiver<PairingReply>) {
        let request_id = self.next_id();
        let (tx, rx) = async_channel::bounded(1);
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(request_id, tx.clone());
        (request_id, tx, rx)
    }

    pub(super) fn remove_if_same(&self, request_id: u64, tx: &async_channel::Sender<PairingReply>) {
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .get(&request_id)
            .is_some_and(|existing| existing.same_channel(tx))
        {
            guard.remove(&request_id);
        }
    }

    pub(super) fn respond(
        &self,
        request_id: u64,
        accepted: bool,
        pin: Option<String>,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_write_fd: Option<&OwnedFd>,
    ) {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&request_id);
        if let Some(tx) = tx {
            let reply = if accepted { PairingReply::Accepted(pin) } else { PairingReply::Rejected };
            let _ = tx.try_send(reply);
        }
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap
                .bluetooth
                .pending_pairing
                .as_ref()
                .is_some_and(|p| p.request_id == request_id)
            {
                snap.bluetooth.pending_pairing = None;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn cancel_all(
        &self,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_write_fd: Option<&OwnedFd>,
    ) {
        let txs: Vec<_> = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, tx)| tx).collect()
        };
        for tx in txs {
            let _ = tx.try_send(PairingReply::Canceled);
        }
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap.bluetooth.pending_pairing.is_some() {
                snap.bluetooth.pending_pairing = None;
                true
            } else {
                false
            }
        });
    }
}

fn resolve_device_name(snapshot: &Arc<Mutex<DbusSnapshot>>, device_path: &str) -> String {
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

struct BluezAgent {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    replies: PendingPairingReplies,
}

impl BluezAgent {
    async fn prompt_user(
        &self,
        device: ObjectPath<'_>,
        kind: BluetoothPairingKind,
    ) -> Result<Option<String>, BluezAgentError> {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());

        let device_path = device.as_str().to_string();
        let device_name = resolve_device_name(&self.snapshot, &device_path);
        let (request_id, tx, rx) = self.replies.insert();
        let prompt = BluetoothPairingPrompt { request_id, device_path, device_name, kind };

        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            snap.bluetooth.pending_pairing = Some(prompt);
            true
        });

        let reply = rx.recv().await;
        self.replies.remove_if_same(request_id, &tx);

        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            if snap
                .bluetooth
                .pending_pairing
                .as_ref()
                .is_some_and(|p| p.request_id == request_id)
            {
                snap.bluetooth.pending_pairing = None;
                true
            } else {
                false
            }
        });

        match reply {
            Ok(PairingReply::Accepted(pin)) => Ok(pin),
            Ok(PairingReply::Rejected) => {
                Err(BluezAgentError::Rejected("Pairing rejected".to_string()))
            }
            Ok(PairingReply::Canceled) | Err(_) => {
                Err(BluezAgentError::Canceled("Pairing canceled".to_string()))
            }
        }
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl BluezAgent {
    fn release(&self) {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
    }

    fn cancel(&self) {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
    }

    async fn request_confirmation(
        &self,
        device: ObjectPath<'_>,
        passkey: u32,
    ) -> Result<(), BluezAgentError> {
        self.prompt_user(device, BluetoothPairingKind::ConfirmPasskey(passkey))
            .await
            .map(|_| ())
    }

    async fn request_pin_code(&self, device: ObjectPath<'_>) -> Result<String, BluezAgentError> {
        let pin = self
            .prompt_user(device, BluetoothPairingKind::RequestPinCode)
            .await?;
        validate_bluez_pin_code(pin.as_deref())
    }

    async fn request_passkey(&self, device: ObjectPath<'_>) -> Result<u32, BluezAgentError> {
        let pin = self
            .prompt_user(device, BluetoothPairingKind::RequestPasskey)
            .await?;
        let trimmed = pin.as_deref().map(str::trim).unwrap_or("");
        match trimmed.parse::<u32>() {
            Ok(passkey) if passkey <= 999_999 => Ok(passkey),
            _ => Err(BluezAgentError::Rejected("Passkey must be a 6-digit number".to_string())),
        }
    }

    fn display_passkey(&self, device: ObjectPath<'_>, passkey: u32, entered: u16) {
        let device_path = device.as_str().to_string();
        let mut updated_in_place = false;
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            if let Some(existing) = snap.bluetooth.pending_pairing.as_mut() {
                if existing.device_path == device_path
                    && matches!(
                        existing.kind,
                        BluetoothPairingKind::DisplayPasskey { passkey: p, .. } if p == passkey
                    )
                {
                    updated_in_place = true;
                    let next_kind = BluetoothPairingKind::DisplayPasskey { passkey, entered };
                    let changed = existing.kind != next_kind;
                    existing.kind = next_kind;
                    return changed;
                }
            }
            false
        });
        if !updated_in_place {
            self.replies
                .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
            let request_id = self.replies.next_id();
            let device_name = resolve_device_name(&self.snapshot, &device_path);
            let prompt = BluetoothPairingPrompt {
                request_id,
                device_path,
                device_name,
                kind: BluetoothPairingKind::DisplayPasskey { passkey, entered },
            };
            update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
                snap.bluetooth.pending_pairing = Some(prompt);
                true
            });
        }
    }

    fn display_pin_code(&self, device: ObjectPath<'_>, pincode: &str) {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
        let request_id = self.replies.next_id();
        let device_path = device.as_str().to_string();
        let device_name = resolve_device_name(&self.snapshot, &device_path);
        let prompt = BluetoothPairingPrompt {
            request_id,
            device_path,
            device_name,
            kind: BluetoothPairingKind::DisplayPinCode(pincode.to_string()),
        };
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            snap.bluetooth.pending_pairing = Some(prompt);
            true
        });
    }

    async fn request_authorization(&self, device: ObjectPath<'_>) -> Result<(), BluezAgentError> {
        self.prompt_user(device, BluetoothPairingKind::Authorize)
            .await
            .map(|_| ())
    }

    async fn authorize_service(
        &self,
        device: ObjectPath<'_>,
        uuid: &str,
    ) -> Result<(), BluezAgentError> {
        self.prompt_user(device, BluetoothPairingKind::AuthorizeService { uuid: uuid.to_string() })
            .await
            .map(|_| ())
    }
}

fn validate_bluez_pin_code(pin: Option<&str>) -> Result<String, BluezAgentError> {
    let trimmed = pin.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Err(BluezAgentError::Rejected("PIN cannot be empty".to_string()));
    }
    if trimmed.len() > 16 {
        return Err(BluezAgentError::Rejected("PIN must be at most 16 characters".to_string()));
    }
    Ok(trimmed.to_string())
}

/// Re-export / re-register `org.bluez.Agent1` safely (idempotent if the object
/// is already exported on `conn.object_server()`).
pub(super) async fn register_bluez_agent(
    conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    replies: PendingPairingReplies,
) -> bool {
    let Some(conn) = conn else {
        return false;
    };

    let agent = BluezAgent { snapshot: Arc::clone(snapshot), wakeup_write_fd, replies };

    let _ = conn
        .object_server()
        .remove::<BluezAgent, _>(BLUEZ_AGENT_PATH)
        .await;
    if let Err(err) = conn.object_server().at(BLUEZ_AGENT_PATH, agent).await {
        log::warn!("failed to export BlueZ Agent1 at {BLUEZ_AGENT_PATH}: {err}");
        return false;
    }

    let agent_path = ObjectPath::from_static_str_unchecked(BLUEZ_AGENT_PATH);
    if let Err(err) = conn
        .call_method(
            Some(BLUEZ_DEST),
            BLUEZ_AGENT_MANAGER_PATH,
            Some(BLUEZ_AGENT_MANAGER_IFACE),
            "RegisterAgent",
            &(&agent_path, "KeyboardDisplay"),
        )
        .await
    {
        log::warn!("bluez AgentManager1.RegisterAgent failed: {err}");
        let _ = conn
            .object_server()
            .remove::<BluezAgent, _>(BLUEZ_AGENT_PATH)
            .await;
        return false;
    }

    if let Err(err) = conn
        .call_method(
            Some(BLUEZ_DEST),
            BLUEZ_AGENT_MANAGER_PATH,
            Some(BLUEZ_AGENT_MANAGER_IFACE),
            "RequestDefaultAgent",
            &(&agent_path,),
        )
        .await
    {
        log::warn!("bluez AgentManager1.RequestDefaultAgent failed: {err}");
    }

    true
}

pub(super) async fn unregister_bluez_agent(
    conn: Option<&Connection>,
    replies: &PendingPairingReplies,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    replies.cancel_all(snapshot, wakeup_write_fd);
    let Some(conn) = conn else {
        return;
    };

    let agent_path = ObjectPath::from_static_str_unchecked(BLUEZ_AGENT_PATH);
    if let Err(err) = conn
        .call_method(
            Some(BLUEZ_DEST),
            BLUEZ_AGENT_MANAGER_PATH,
            Some(BLUEZ_AGENT_MANAGER_IFACE),
            "UnregisterAgent",
            &(&agent_path,),
        )
        .await
    {
        log::debug!("bluez AgentManager1.UnregisterAgent failed: {err}");
    }
    let _ = conn
        .object_server()
        .remove::<BluezAgent, _>(BLUEZ_AGENT_PATH)
        .await;
}

const BLUEZ_ADAPTER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(BLUEZ_ADAPTER_IFACE);
const BLUEZ_DEVICE_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(BLUEZ_DEVICE_IFACE);

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedAdapter {
    path: String,
    powered: bool,
    power_state: BluetoothPowerState,
    discovering: bool,
    discoverable: bool,
    pairable: bool,
}

fn select_best_adapter(adapters: &[ParsedAdapter]) -> Option<&ParsedAdapter> {
    adapters
        .iter()
        .max_by_key(|a| (a.powered, !a.power_state.is_blocked(), Reverse(a.path.as_str())))
}

fn device_belongs_to_adapter(
    device_path: &str,
    device_adapter_prop: Option<&str>,
    adapter_path: &str,
) -> bool {
    if let Some(prop) = device_adapter_prop {
        return prop == adapter_path;
    }
    device_path.starts_with(adapter_path)
        && device_path.as_bytes().get(adapter_path.len()) == Some(&b'/')
}

async fn fetch_bluetooth_state(conn: &Connection) -> BluetoothState {
    let obj_mgr = match ObjectManagerProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(BLUEZ_ROOT_PATH)
        .build()
        .await
    {
        Ok(proxy) => proxy,
        Err(err) => {
            log::debug!("bluez ObjectManagerProxy unavailable: {err}");
            return BluetoothState::default();
        }
    };

    let objects = match obj_mgr.get_managed_objects().await {
        Ok(objs) => objs,
        Err(err) => {
            log::debug!("bluez GetManagedObjects failed: {err}");
            return BluetoothState::default();
        }
    };

    let mut adapters = Vec::new();
    let mut all_devices = Vec::new();

    for (obj_path, ifaces) in &objects {
        let path_str = obj_path.as_str();
        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_ADAPTER_IFACE)
        {
            let powered = props
                .get("Powered")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let power_state_raw = props.get("PowerState").and_then(|v| extract_str(v));
            let power_state = BluetoothPowerState::from_bluez(power_state_raw.as_deref(), powered);
            let discovering = props
                .get("Discovering")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let discoverable = props
                .get("Discoverable")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let pairable = props
                .get("Pairable")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            adapters.push(ParsedAdapter {
                path: path_str.to_string(),
                powered,
                power_state,
                discovering,
                discoverable,
                pairable,
            });
        }

        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_DEVICE_IFACE)
        {
            let adapter_prop = props
                .get("Adapter")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let address = props
                .get("Address")
                .and_then(|v| extract_str(v))
                .unwrap_or_default();
            let alias = props
                .get("Alias")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let dev_name = props
                .get("Name")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let has_name = dev_name.is_some()
                || alias.as_deref().is_some_and(|a| {
                    !a.eq_ignore_ascii_case(&address)
                        && !a.replace('-', ":").eq_ignore_ascii_case(&address)
                });
            let name = alias.or(dev_name).unwrap_or_else(|| address.clone());
            let icon = props
                .get("Icon")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let paired = props
                .get("Paired")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let bonded = props
                .get("Bonded")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let trusted = props
                .get("Trusted")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let blocked = props
                .get("Blocked")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let connected = props
                .get("Connected")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let services_resolved = props
                .get("ServicesResolved")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let battery_pct = ifaces
                .iter()
                .find(|(iface, _)| iface.as_str() == BLUEZ_BATTERY_IFACE)
                .and_then(|(_, bat_props)| bat_props.get("Percentage"))
                .and_then(|v| u8::try_from(&**v).ok())
                .map(|pct| pct.min(100));
            all_devices.push((
                adapter_prop,
                BluetoothDevice {
                    object_path: path_str.to_string(),
                    address,
                    name,
                    icon,
                    paired,
                    bonded,
                    trusted,
                    blocked,
                    connected,
                    services_resolved,
                    has_name,
                    battery_pct,
                },
            ));
        }
    }

    let Some(adapter) = select_best_adapter(&adapters) else {
        return BluetoothState::default();
    };

    let mut devices: Vec<BluetoothDevice> = all_devices
        .into_iter()
        .filter(|(adapter_prop, dev)| {
            device_belongs_to_adapter(&dev.object_path, adapter_prop.as_deref(), &adapter.path)
        })
        .map(|(_, dev)| dev)
        .collect();

    sort_bt_devices(&mut devices);

    BluetoothState {
        available: true,
        powered: adapter.powered,
        power_state: adapter.power_state,
        power_busy: false,
        discovering: adapter.discovering,
        discovery_owned: false,
        discoverable: adapter.discoverable,
        pairable: adapter.pairable,
        adapter_path: Some(adapter.path.clone()),
        devices,
        last_error: None,
        pending_pairing: None,
        busy_device: None,
    }
}

pub(super) async fn setup_bluetooth_streams(
    conn: &Connection,
) -> (Option<InterfacesAddedStream>, Option<InterfacesRemovedStream>) {
    let Ok(proxy) = ObjectManagerProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(BLUEZ_ROOT_PATH)
        .build()
        .await
    else {
        return (None, None);
    };
    let added = proxy.receive_interfaces_added().await.ok();
    let removed = proxy.receive_interfaces_removed().await.ok();
    (added, removed)
}

pub(super) async fn setup_bluetooth_props_stream(conn: &Connection) -> Option<zbus::MessageStream> {
    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(BLUEZ_DEST)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            log::debug!("bluez PropertiesChanged match rule failed: {err}");
            return None;
        }
    };
    zbus::MessageStream::for_match_rule(rule, conn, None)
        .await
        .ok()
}

fn props_msg_matches(msg: &zbus::Message, rules: &[(&str, &[&str])]) -> bool {
    let Ok((iface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
    else {
        return false;
    };
    rules.iter().any(|(target_iface, keys)| {
        iface == *target_iface
            && keys
                .iter()
                .any(|key| changed.contains_key(*key) || invalidated.iter().any(|k| k == *key))
    })
}

pub(super) fn should_refresh_bluetooth_for_props_msg(msg: &zbus::Message) -> bool {
    props_msg_matches(
        msg,
        &[
            (
                BLUEZ_DEVICE_IFACE,
                &[
                    "Connected",
                    "Paired",
                    "Bonded",
                    "Trusted",
                    "Blocked",
                    "ServicesResolved",
                    "Alias",
                    "Name",
                    "Icon",
                ],
            ),
            (BLUEZ_BATTERY_IFACE, &["Percentage"]),
            (
                BLUEZ_ADAPTER_IFACE,
                &["Powered", "PowerState", "Discovering", "Discoverable", "Pairable"],
            ),
        ],
    )
}

/// Returns `true` for high-priority BlueZ `PropertiesChanged` signals that
/// should refresh immediately without coalescing:
/// - `Device1`: `Connected`, `Paired`
/// - `Adapter1`: `Powered`, `PowerState`, `Discovering`
/// (checked in both `changed` and `invalidated`).
pub(super) fn is_critical_bt_props_msg(msg: &zbus::Message) -> bool {
    props_msg_matches(
        msg,
        &[
            (BLUEZ_DEVICE_IFACE, &["Connected", "Paired"]),
            (BLUEZ_ADAPTER_IFACE, &["Powered", "PowerState", "Discovering"]),
        ],
    )
}

/// Returns `true` for BlueZ `PropertiesChanged` signals that can affect
/// peripheral/gaming battery state (`Battery1.Percentage` or `Device1.Connected`
/// in `changed` or `invalidated`).
pub(super) fn is_gaming_battery_bt_props_msg(msg: &zbus::Message) -> bool {
    props_msg_matches(
        msg,
        &[(BLUEZ_BATTERY_IFACE, &["Percentage"]), (BLUEZ_DEVICE_IFACE, &["Connected"])],
    )
}

/// Tracks per-runtime Bluetooth worker coordination shared between `run_dbus_loop`
/// and off-loop `tema-bt-op` worker threads.
#[derive(Clone, Default)]
pub(super) struct BluetoothOpState {
    /// Monotonic sequence number of the latest device-level busy operation
    /// (`Connect`, `Disconnect`, `Pair`, `Remove`). Only the worker holding the
    /// current sequence clears `busy_device` on completion.
    op_seq: Arc<AtomicU64>,
    /// Whether this D-Bus client currently owns an active `Adapter1.StartDiscovery`
    /// reference count in BlueZ.
    discovery_owned: Arc<AtomicBool>,
    /// Whether a `StartDiscovery` D-Bus call is currently in flight.
    discovery_starting: Arc<AtomicBool>,
}

impl BluetoothOpState {
    pub(super) fn take_discovery_owned(&self) -> bool {
        self.discovery_owned.swap(false, Ordering::AcqRel)
    }

    pub(super) fn clear_discovery_owned(&self) {
        self.discovery_owned.store(false, Ordering::Relaxed);
        self.discovery_starting.store(false, Ordering::Release);
    }
}

/// Format a BlueZ D-Bus error into a concise user-facing message.
pub(super) fn format_bluez_error(action: &str, err: &zbus::Error) -> String {
    format_bluez_error_msg(action, &err.to_string())
}

fn format_bluez_error_msg(action: &str, msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rfkill")
        || lower.contains("rf-kill")
        || lower.contains("blocked through rfkill")
    {
        return "Bluetooth is blocked by hardware switch (rfkill)".to_string();
    }
    if lower.contains("authenticationcanceled") || lower.contains("canceled") {
        return format!("{action} canceled");
    }
    if lower.contains("authenticationrejected") || lower.contains("rejected") {
        return format!("{action} rejected by device");
    }
    if lower.contains("authenticationfailed") {
        return "Authentication failed".to_string();
    }
    if lower.contains("pagetimeout")
        || lower.contains("page timeout")
        || lower.contains("br-connection-page-timeout")
    {
        return "Device did not respond (out of range or powered off)".to_string();
    }
    if lower.contains("key-missing") {
        return "Pairing key missing — remove and re-pair the device".to_string();
    }
    if lower.contains("profileunavailable")
        || lower.contains("profile-unavailable")
        || lower.contains("no more profiles")
    {
        return "No compatible Bluetooth audio/profile service available".to_string();
    }
    if lower.contains("alreadyconnected") || lower.contains("already-connected") {
        return "Device is already connected".to_string();
    }
    if lower.contains("alreadyexists") || lower.contains("already paired") {
        return "Device is already paired".to_string();
    }
    if lower.contains("connection-refused") {
        return "Connection refused by device".to_string();
    }
    if lower.contains("inprogress") {
        return "Another Bluetooth operation is already in progress".to_string();
    }
    if lower.contains("error.busy") || lower.contains("connection-busy") {
        return "Bluetooth adapter or device is busy".to_string();
    }
    if lower.contains("notready") || lower.contains("adapter-not-powered") {
        return "Bluetooth adapter is not ready".to_string();
    }
    if lower.contains("doesnotexist") {
        return "Bluetooth device no longer available".to_string();
    }
    if lower.contains("noreply") || lower.contains("timed out") || lower.contains("timeout") {
        return format!("{action} timed out");
    }
    format!("{action} failed: {msg}")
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

pub(super) async fn refresh_bluetooth(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    op_state: &BluetoothOpState,
) {
    let mut next = match system_conn {
        Some(conn) => fetch_bluetooth_state(conn).await,
        None => BluetoothState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if !next.available || !next.powered || (snap.bluetooth.discovering && !next.discovering) {
            op_state.discovery_owned.store(false, Ordering::Relaxed);
        }
        next.power_busy = snap.bluetooth.power_busy;
        next.discovery_owned = op_state.discovery_owned.load(Ordering::Relaxed)
            && next.available
            && next.powered
            && next.discovering;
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
        next.pending_pairing = if !next.available || !next.powered {
            None
        } else {
            match &snap.bluetooth.pending_pairing {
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
                            && !next.devices.iter().any(|d| d.object_path == p.device_path))
                        || (snap
                            .bluetooth
                            .devices
                            .iter()
                            .any(|prev| prev.object_path == p.device_path && prev.connected)
                            && next.devices.iter().any(|d| {
                                d.object_path == p.device_path && !d.connected && !d.paired
                            }))) =>
                {
                    None
                }
                other => other.clone(),
            }
        };
        next.busy_device =
            if next.available && next.powered { snap.bluetooth.busy_device.clone() } else { None };
        if snap.bluetooth != next {
            snap.bluetooth = next;
            true
        } else {
            false
        }
    });
}

fn snapshot_adapter_path(snapshot: &Arc<Mutex<DbusSnapshot>>) -> Option<String> {
    snapshot
        .lock()
        .map(|s| s.bluetooth.adapter_path.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone())
}

fn spawn_bt_worker(
    name: &str,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup: Option<&Arc<OwnedFd>>,
    clear_busy: bool,
    clear_power_busy: bool,
    f: impl FnOnce() + Send + 'static,
) -> bool {
    match std::thread::Builder::new().name(name.to_string()).spawn(f) {
        Ok(_) => true,
        Err(err) => {
            log::warn!("failed to spawn {name} thread: {err}");
            update_snapshot(snapshot, wakeup.map(Arc::as_ref), |snap| {
                if clear_busy {
                    snap.bluetooth.busy_device = None;
                }
                if clear_power_busy {
                    snap.bluetooth.power_busy = false;
                }
                snap.bluetooth.last_error = Some("Failed to start Bluetooth worker".to_string());
                true
            });
            false
        }
    }
}

pub(super) fn dispatch_bluetooth_command(
    system_conn: Option<&Connection>,
    system_interactive_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    replies: &PendingPairingReplies,
    op_state: &BluetoothOpState,
    cmd: BluetoothCommand,
) {
    match cmd {
        BluetoothCommand::RespondPairing { request_id, accepted, pin } => {
            replies.respond(request_id, accepted, pin, snapshot, wakeup_write_fd.map(Arc::as_ref));
        }
        BluetoothCommand::ClearError => {
            update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                if snap.bluetooth.last_error.is_some() {
                    snap.bluetooth.last_error = None;
                    true
                } else {
                    false
                }
            });
        }
        BluetoothCommand::Refresh => {
            let conn = system_conn.cloned();
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker(
                "tema-bt-refresh",
                snapshot,
                wakeup_write_fd,
                false,
                false,
                move || {
                    zbus::block_on(refresh_bluetooth(
                        conn.as_ref(),
                        &snap_bg,
                        wakeup_bg.as_deref(),
                        &op_state_bg,
                    ));
                },
            );
        }
        BluetoothCommand::SetPowered(powered) => {
            if !powered {
                replies.cancel_all(snapshot, wakeup_write_fd.map(Arc::as_ref));
                op_state.op_seq.fetch_add(1, Ordering::AcqRel);
            }
            let adapter_path = snapshot_adapter_path(snapshot);
            let op_conn = system_interactive_conn.or(system_conn).cloned();
            let (Some(op_conn), Some(path)) = (op_conn, adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    if !powered {
                        snap.bluetooth.busy_device = None;
                        snap.bluetooth.discovery_owned = false;
                    }
                    snap.bluetooth.power_busy = false;
                    snap.bluetooth.last_error = Some("Bluetooth adapter unavailable".to_string());
                    true
                });
                return;
            };
            update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                if !powered {
                    snap.bluetooth.busy_device = None;
                }
                snap.bluetooth.power_busy = true;
                snap.bluetooth.last_error = None;
                true
            });
            let fast_conn = system_conn.cloned();
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, true, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &op_conn,
                        &path,
                        BLUEZ_ADAPTER_IFACE_NAME,
                        "Powered",
                        &Variant::from(powered),
                        "Bluetooth power",
                    )
                    .await;
                    if !powered && cmd_error.is_none() {
                        op_state_bg.clear_discovery_owned();
                    }
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        snap.bluetooth.power_busy = false;
                        if !powered && cmd_error.is_none() {
                            snap.bluetooth.discovery_owned = false;
                        }
                        if let Some(err) = cmd_error {
                            snap.bluetooth.last_error = Some(err);
                        }
                        true
                    });
                    refresh_bluetooth(
                        fast_conn.as_ref(),
                        &snap_bg,
                        wakeup_bg.as_deref(),
                        &op_state_bg,
                    )
                    .await;
                });
            });
        }
        BluetoothCommand::ToggleDiscovery => {
            let (adapter_path, discovering, powered) = snapshot
                .lock()
                .map(|s| {
                    (s.bluetooth.adapter_path.clone(), s.bluetooth.discovering, s.bluetooth.powered)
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
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    let err = Some("Turn on Bluetooth before scanning".to_string());
                    if snap.bluetooth.last_error != err {
                        snap.bluetooth.last_error = err;
                        true
                    } else {
                        false
                    }
                });
                return;
            }
            if op_state.discovery_owned.load(Ordering::Acquire) {
                dispatch_bluetooth_command(
                    system_conn,
                    system_interactive_conn,
                    snapshot,
                    wakeup_write_fd,
                    replies,
                    op_state,
                    BluetoothCommand::StopDiscovery,
                );
                return;
            }
            if discovering {
                return;
            }
            let (Some(conn), Some(path)) = (system_conn.cloned(), adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("Bluetooth adapter unavailable".to_string());
                    true
                });
                return;
            };
            if op_state.discovery_starting.swap(true, Ordering::AcqRel) {
                return;
            }
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            if !spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = match conn
                        .call_method(
                            Some(BLUEZ_DEST),
                            path.as_str(),
                            Some(BLUEZ_ADAPTER_IFACE),
                            "StartDiscovery",
                            &(),
                        )
                        .await
                    {
                        Ok(_) => {
                            op_state_bg.discovery_owned.store(true, Ordering::Release);
                            op_state_bg
                                .discovery_starting
                                .store(false, Ordering::Release);
                            None
                        }
                        Err(err) => {
                            op_state_bg
                                .discovery_starting
                                .store(false, Ordering::Release);
                            log::warn!("bluez Adapter1.StartDiscovery on {path} failed: {err}");
                            Some(format_bluez_error("Start scan", &err))
                        }
                    };
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            }) {
                op_state.discovery_starting.store(false, Ordering::Release);
            }
        }
        BluetoothCommand::StopDiscovery => {
            if !op_state.discovery_owned.swap(false, Ordering::AcqRel) {
                return;
            }
            let adapter_path = snapshot_adapter_path(snapshot);
            let (Some(conn), Some(path)) = (system_conn.cloned(), adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    if snap.bluetooth.discovery_owned {
                        snap.bluetooth.discovery_owned = false;
                        true
                    } else {
                        false
                    }
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = match conn
                        .call_method(
                            Some(BLUEZ_DEST),
                            path.as_str(),
                            Some(BLUEZ_ADAPTER_IFACE),
                            "StopDiscovery",
                            &(),
                        )
                        .await
                    {
                        Ok(_) => None,
                        Err(err) => {
                            let lower = err.to_string().to_ascii_lowercase();
                            if lower.contains("no discovery started") {
                                None
                            } else {
                                log::warn!("bluez Adapter1.StopDiscovery on {path} failed: {err}");
                                Some(format_bluez_error("Stop scan", &err))
                            }
                        }
                    };
                    if let Some(err) = cmd_error {
                        update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                            snap.bluetooth.last_error = Some(err);
                            true
                        });
                    }
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::SetDiscoverable(discoverable) => {
            let adapter_path = snapshot_adapter_path(snapshot);
            let (Some(conn), Some(path)) = (system_conn.cloned(), adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("Bluetooth adapter unavailable".to_string());
                    true
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &conn,
                        &path,
                        BLUEZ_ADAPTER_IFACE_NAME,
                        "Discoverable",
                        &Variant::from(discoverable),
                        "Discoverable",
                    )
                    .await;
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::Connect(ref path)
        | BluetoothCommand::Disconnect(ref path)
        | BluetoothCommand::Pair(ref path)
        | BluetoothCommand::Remove(ref path) => {
            let op = match &cmd {
                BluetoothCommand::Connect(_) => BluetoothBusyOp::Connecting,
                BluetoothCommand::Disconnect(_) => BluetoothBusyOp::Disconnecting,
                BluetoothCommand::Pair(_) => BluetoothBusyOp::Pairing,
                BluetoothCommand::Remove(_) => BluetoothBusyOp::Removing,
                _ => unreachable!(),
            };
            let seq = op_state.op_seq.fetch_add(1, Ordering::AcqRel) + 1;
            let Some(op_conn) = system_interactive_conn.or(system_conn).cloned() else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.busy_device = None;
                    snap.bluetooth.last_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };
            let fallback_adapter = snapshot_adapter_path(snapshot);
            set_bt_busy(snapshot, wakeup_write_fd.map(Arc::as_ref), path, op);
            let fast_conn = system_conn.cloned();
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let replies_bg = replies.clone();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, true, false, move || {
                zbus::block_on(async move {
                    let cmd_error = match cmd {
                        BluetoothCommand::Connect(dev_path) => {
                            call_bt_device_method(&op_conn, &dev_path, "Connect", "Connect").await
                        }
                        BluetoothCommand::Disconnect(dev_path) => {
                            call_bt_device_method(&op_conn, &dev_path, "Disconnect", "Disconnect")
                                .await
                        }
                        BluetoothCommand::Pair(dev_path) => {
                            let pair_err =
                                call_bt_device_method(&op_conn, &dev_path, "Pair", "Pair").await;
                            if pair_err.is_none() {
                                if op_state_bg.op_seq.load(Ordering::Acquire) == seq {
                                    let _ = set_dbus_property(
                                        &op_conn,
                                        &dev_path,
                                        BLUEZ_DEVICE_IFACE_NAME,
                                        "Trusted",
                                        &Variant::from(true),
                                        "Trust device",
                                    )
                                    .await;
                                    let mut still_current = false;
                                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                                        if op_state_bg.op_seq.load(Ordering::Acquire) == seq {
                                            still_current = true;
                                            snap.bluetooth.busy_device = Some((
                                                dev_path.clone(),
                                                BluetoothBusyOp::Connecting,
                                            ));
                                            true
                                        } else {
                                            false
                                        }
                                    });
                                    if still_current {
                                        let _ = call_bt_device_method(
                                            &op_conn, &dev_path, "Connect", "Connect",
                                        )
                                        .await;
                                    }
                                }
                            } else if op_state_bg.op_seq.load(Ordering::Acquire) == seq {
                                replies_bg.cancel_all(&snap_bg, wakeup_bg.as_deref());
                            }
                            pair_err
                        }
                        BluetoothCommand::Remove(dev_path) => {
                            match resolve_device_adapter_path(
                                &dev_path,
                                fallback_adapter.as_deref(),
                            ) {
                                None => Some("Bluetooth adapter unavailable".to_string()),
                                Some(adapter) => match ObjectPath::try_from(dev_path.as_str()) {
                                    Ok(obj_path) => {
                                        if let Err(err) = op_conn
                                            .call_method(
                                                Some(BLUEZ_DEST),
                                                adapter,
                                                Some(BLUEZ_ADAPTER_IFACE),
                                                "RemoveDevice",
                                                &(&obj_path,),
                                            )
                                            .await
                                        {
                                            log::warn!(
                                                "bluez Adapter1.RemoveDevice for {dev_path} on {adapter} failed: {err}"
                                            );
                                            Some(format_bluez_error("Remove device", &err))
                                        } else {
                                            None
                                        }
                                    }
                                    Err(err) => {
                                        log::warn!(
                                            "invalid BlueZ device object path {dev_path:?}: {err}"
                                        );
                                        Some(format!("Invalid device path: {err}"))
                                    }
                                },
                            }
                        }
                        _ => unreachable!(),
                    };

                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if op_state_bg.op_seq.load(Ordering::Acquire) != seq {
                            return false;
                        }
                        let mut changed = false;
                        if snap.bluetooth.busy_device.is_some() {
                            snap.bluetooth.busy_device = None;
                            changed = true;
                        }
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            changed = true;
                        }
                        changed
                    });
                    refresh_bluetooth(
                        fast_conn.as_ref(),
                        &snap_bg,
                        wakeup_bg.as_deref(),
                        &op_state_bg,
                    )
                    .await;
                });
            });
        }
        BluetoothCommand::CancelOp(path) => {
            let prev_op = snapshot
                .lock()
                .map(|s| s.bluetooth.busy_device.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.busy_device.clone());
            if matches!(prev_op, Some((ref p, _)) if p != &path) {
                return;
            }
            op_state.op_seq.fetch_add(1, Ordering::AcqRel);
            update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                if snap.bluetooth.busy_device.is_some() {
                    snap.bluetooth.busy_device = None;
                    true
                } else {
                    false
                }
            });
            replies.cancel_all(snapshot, wakeup_write_fd.map(Arc::as_ref));

            if matches!(
                prev_op,
                Some((_, BluetoothBusyOp::Disconnecting | BluetoothBusyOp::Removing))
            ) {
                return;
            }
            let Some(conn) = system_conn.cloned() else {
                return;
            };
            let is_connecting = matches!(prev_op, Some((_, BluetoothBusyOp::Connecting)));
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-cancel", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    if let Ok(dev_path) = ObjectPath::try_from(path.as_str()) {
                        let method = if is_connecting { "Disconnect" } else { "CancelPairing" };
                        if let Err(err) = conn
                            .call_method(
                                Some(BLUEZ_DEST),
                                dev_path,
                                Some(BLUEZ_DEVICE_IFACE),
                                method,
                                &(),
                            )
                            .await
                        {
                            let lower = err.to_string().to_ascii_lowercase();
                            let ignorable = if is_connecting {
                                lower.contains("notconnected")
                            } else {
                                lower.contains("doesnotexist") || lower.contains("notinprogress")
                            };
                            if ignorable {
                                log::debug!("bluez Device1.{method} on {path} ignored: {err}");
                            } else {
                                log::warn!("bluez Device1.{method} on {path} failed: {err}");
                            }
                        }
                    }
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::SetTrusted { path, trusted } => {
            let Some(conn) = system_conn.cloned() else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &conn,
                        &path,
                        BLUEZ_DEVICE_IFACE_NAME,
                        "Trusted",
                        &Variant::from(trusted),
                        "Trust device",
                    )
                    .await;
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::SetBlocked { path, blocked } => {
            let Some(conn) = system_conn.cloned() else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &conn,
                        &path,
                        BLUEZ_DEVICE_IFACE_NAME,
                        "Blocked",
                        &Variant::from(blocked),
                        "Block device",
                    )
                    .await;
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
    }
}

async fn set_dbus_property(
    conn: &Connection,
    path: &str,
    iface: InterfaceName<'static>,
    prop: &str,
    value: &Variant<'_>,
    action: &str,
) -> Option<String> {
    let obj_path = match ObjectPath::try_from(path) {
        Ok(obj_path) => obj_path,
        Err(err) => {
            log::warn!("invalid BlueZ object path {path:?}: {err}");
            return Some(format!("Invalid device path: {err}"));
        }
    };
    match PropertiesProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(obj_path)
        .build()
        .await
    {
        Ok(proxy) => {
            if let Err(err) = proxy.set(iface, prop, value).await {
                log::warn!("bluez set {prop} on {path} failed: {err}");
                Some(format_bluez_error_msg(action, &err.to_string()))
            } else {
                None
            }
        }
        Err(err) => {
            log::warn!("bluez properties proxy failed for {path}: {err}");
            Some(format_bluez_error(action, &err))
        }
    }
}

fn set_bt_busy(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    path: &str,
    op: BluetoothBusyOp,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let next_busy = Some((path.to_string(), op));
        if snap.bluetooth.busy_device != next_busy || snap.bluetooth.last_error.is_some() {
            snap.bluetooth.busy_device = next_busy;
            snap.bluetooth.last_error = None;
            true
        } else {
            false
        }
    });
}

async fn call_bt_device_method(
    conn: &Connection,
    path: &str,
    method: &str,
    action: &str,
) -> Option<String> {
    match ObjectPath::try_from(path) {
        Ok(dev_path) => {
            if let Err(err) = conn
                .call_method(Some(BLUEZ_DEST), dev_path, Some(BLUEZ_DEVICE_IFACE), method, &())
                .await
            {
                log::warn!("bluez Device1.{method} on {path} failed: {err}");
                Some(format_bluez_error(action, &err))
            } else {
                None
            }
        }
        Err(err) => {
            log::warn!("invalid BlueZ device object path {path:?}: {err}");
            Some(format!("Invalid device path: {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use tema_dbus::{
        server::{ERR_UNKNOWN_METHOD, INTROSPECTABLE_INTERFACE},
        wire::MessageType,
        ReceivedMessage,
    };

    use super::{
        super::{
            bluetooth_wire::{DBUS_OM_IFACE, DBUS_PROPS_IFACE},
            session_worker::SYSTEM_CONN_ID,
        },
        *,
    };

    fn test_state() -> SessionState {
        SessionState {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_write_fd: None,
        }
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
        let actions = dispatcher.test_take_queued_actions::<SessionWorkerAction>();
        assert_eq!(actions.len(), 4);
        assert!(matches!(
            actions[0],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentRelease)
        ));
        assert!(matches!(actions[1], SessionWorkerAction::Bluetooth(BluetoothAction::AgentCancel)));
        assert!(matches!(
            &actions[2],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentDisplayPasskey {
                device_path,
                passkey: 123456,
                entered: 2,
            }) if device_path == dev
        ));
        assert!(matches!(
            &actions[3],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentDisplayPinCode {
                device_path,
                pincode,
            }) if device_path == dev && pincode == "9876"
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
        let prompt_actions = dispatcher.test_take_queued_actions::<SessionWorkerAction>();
        assert_eq!(prompt_actions.len(), 5);
        assert!(matches!(
            &prompt_actions[0],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentPrompt {
                device_path,
                kind: BluetoothPairingKind::ConfirmPasskey(654321),
                ..
            }) if device_path == dev
        ));
        assert!(matches!(
            &prompt_actions[1],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentPrompt {
                kind: BluetoothPairingKind::RequestPinCode,
                ..
            })
        ));
        assert!(matches!(
            &prompt_actions[2],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentPrompt {
                kind: BluetoothPairingKind::RequestPasskey,
                ..
            })
        ));
        assert!(matches!(
            &prompt_actions[3],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentPrompt {
                kind: BluetoothPairingKind::Authorize,
                ..
            })
        ));
        assert!(matches!(
            &prompt_actions[4],
            SessionWorkerAction::Bluetooth(BluetoothAction::AgentPrompt {
                kind: BluetoothPairingKind::AuthorizeService { uuid },
                ..
            }) if uuid == "0000110b"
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
        let mut mgr = BluetoothManager::default();
        let dev = "/org/bluez/hci0/dev_AA_BB";

        let prompt_and_take_id = |mgr: &mut BluetoothManager,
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
            let queued = dispatcher.test_take_queued_actions::<SessionWorkerAction>();
            assert_eq!(queued.len(), 1);
            let SessionWorkerAction::Bluetooth(action) = queued.into_iter().next().unwrap() else {
                panic!("expected BluetoothAction");
            };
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
        let mut mgr = BluetoothManager::default();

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
        let SessionWorkerAction::Bluetooth(prompt_action) = dispatcher
            .test_take_queued_actions::<SessionWorkerAction>()
            .into_iter()
            .next()
            .unwrap()
        else {
            panic!("expected AgentPrompt");
        };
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
        assert_eq!(state.snapshot.lock().unwrap().bluetooth, BluetoothState::default());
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
        let mut mgr = BluetoothManager::default();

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

    fn props_changed_msg(iface: &str, changed: HashMap<&str, Variant<'_>>) -> zbus::Message {
        zbus::Message::signal(
            "/org/bluez/hci0/dev_11_22_33_44_55_66",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .build(&(iface, changed, Vec::<&str>::new()))
        .expect("build signal")
    }

    #[test]
    fn should_refresh_bluetooth_filters_rssi_and_accepts_relevant_props() {
        let rssi_only = props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            HashMap::from([("RSSI", Variant::from(-52_i16))]),
        );
        assert!(!should_refresh_bluetooth_for_props_msg(&rssi_only));

        for key in ["Connected", "Paired", "Trusted", "Alias", "Name", "Icon"] {
            let msg =
                props_changed_msg(BLUEZ_DEVICE_IFACE, HashMap::from([(key, Variant::from(true))]));
            assert!(
                should_refresh_bluetooth_for_props_msg(&msg),
                "expected Device1.{key} to trigger refresh"
            );
        }

        let bat_pct = props_changed_msg(
            BLUEZ_BATTERY_IFACE,
            HashMap::from([("Percentage", Variant::from(85_u8))]),
        );
        assert!(should_refresh_bluetooth_for_props_msg(&bat_pct));

        let bat_other =
            props_changed_msg(BLUEZ_BATTERY_IFACE, HashMap::from([("Other", Variant::from(1_u8))]));
        assert!(!should_refresh_bluetooth_for_props_msg(&bat_other));

        let adapter_powered = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Powered", Variant::from(true))]),
        );
        assert!(should_refresh_bluetooth_for_props_msg(&adapter_powered));

        let adapter_disc = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Discovering", Variant::from(false))]),
        );
        assert!(should_refresh_bluetooth_for_props_msg(&adapter_disc));

        let adapter_other = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Alias", Variant::from("hci0"))]),
        );
        assert!(!should_refresh_bluetooth_for_props_msg(&adapter_other));

        let unrelated = props_changed_msg(
            "org.example.Other",
            HashMap::from([("Connected", Variant::from(true))]),
        );
        assert!(!should_refresh_bluetooth_for_props_msg(&unrelated));
    }

    fn props_changed_msg_with_invalidated(
        iface: &str,
        changed: HashMap<&str, Variant<'_>>,
        invalidated: Vec<&str>,
    ) -> zbus::Message {
        zbus::Message::signal(
            "/org/bluez/hci0/dev_11_22_33_44_55_66",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .build(&(iface, changed, invalidated))
        .expect("build signal")
    }

    #[test]
    fn select_best_adapter_prefers_powered_then_unblocked_then_path() {
        let mk = |path: &str, powered: bool, power_state: BluetoothPowerState| ParsedAdapter {
            path: path.to_string(),
            powered,
            power_state,
            discovering: false,
            discoverable: false,
            pairable: false,
        };

        assert_eq!(select_best_adapter(&[]), None);

        // Unpowered hci0 vs powered hci1 -> hci1 wins.
        let adapters = [
            mk("/org/bluez/hci0", false, BluetoothPowerState::Off),
            mk("/org/bluez/hci1", true, BluetoothPowerState::On),
        ];
        assert_eq!(
            select_best_adapter(&adapters).map(|a| a.path.as_str()),
            Some("/org/bluez/hci1")
        );

        // Blocked hci0 vs unpowered (non-blocked) hci1 -> hci1 wins.
        let adapters = [
            mk("/org/bluez/hci0", false, BluetoothPowerState::Blocked),
            mk("/org/bluez/hci1", false, BluetoothPowerState::Off),
        ];
        assert_eq!(
            select_best_adapter(&adapters).map(|a| a.path.as_str()),
            Some("/org/bluez/hci1")
        );

        // Tie-break on same power & unblocked status -> smaller path wins.
        let adapters = [
            mk("/org/bluez/hci1", true, BluetoothPowerState::On),
            mk("/org/bluez/hci0", true, BluetoothPowerState::On),
        ];
        assert_eq!(
            select_best_adapter(&adapters).map(|a| a.path.as_str()),
            Some("/org/bluez/hci0")
        );
    }

    #[test]
    fn device_belongs_to_adapter_filters_by_prop_or_prefix() {
        assert!(device_belongs_to_adapter(
            "/org/bluez/hci0/dev_11_22",
            Some("/org/bluez/hci0"),
            "/org/bluez/hci0"
        ));
        assert!(!device_belongs_to_adapter(
            "/org/bluez/hci0/dev_11_22",
            Some("/org/bluez/hci1"),
            "/org/bluez/hci0"
        ));
        assert!(device_belongs_to_adapter("/org/bluez/hci1/dev_11_22", None, "/org/bluez/hci1"));
        assert!(!device_belongs_to_adapter("/org/bluez/hci10/dev_11_22", None, "/org/bluez/hci1"));
    }

    #[test]
    fn should_refresh_bluetooth_accepts_new_props_and_invalidated() {
        for key in ["Blocked", "Bonded", "ServicesResolved"] {
            let changed_msg =
                props_changed_msg(BLUEZ_DEVICE_IFACE, HashMap::from([(key, Variant::from(true))]));
            assert!(
                should_refresh_bluetooth_for_props_msg(&changed_msg),
                "expected Device1.{key} changed to trigger refresh"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(BLUEZ_DEVICE_IFACE, HashMap::new(), vec![key]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&invalidated_msg),
                "expected Device1.{key} invalidated to trigger refresh"
            );
        }

        for (key, val) in [
            ("PowerState", Variant::from("off-blocked")),
            ("Discoverable", Variant::from(true)),
            ("Pairable", Variant::from(true)),
        ] {
            let changed_msg = props_changed_msg(BLUEZ_ADAPTER_IFACE, HashMap::from([(key, val)]));
            assert!(
                should_refresh_bluetooth_for_props_msg(&changed_msg),
                "expected Adapter1.{key} changed to trigger refresh"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(BLUEZ_ADAPTER_IFACE, HashMap::new(), vec![key]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&invalidated_msg),
                "expected Adapter1.{key} invalidated to trigger refresh"
            );
        }

        let bat_invalidated = props_changed_msg_with_invalidated(
            BLUEZ_BATTERY_IFACE,
            HashMap::new(),
            vec!["Percentage"],
        );
        assert!(should_refresh_bluetooth_for_props_msg(&bat_invalidated));
    }

    #[test]
    fn format_bluez_error_maps_known_bluez_errors() {
        use zbus::names::OwnedErrorName;

        let dummy_msg = zbus::Message::method_call("/org/bluez/hci0", "StartDiscovery")
            .build(&())
            .expect("valid dummy message");
        let mk_err = |name: &str, detail: Option<&str>| {
            zbus::Error::MethodError(
                OwnedErrorName::try_from(name).expect("valid error name"),
                detail.map(str::to_string),
                dummy_msg.clone(),
            )
        };

        assert_eq!(
            format_bluez_error(
                "Bluetooth power",
                &mk_err("org.bluez.Error.Failed", Some("Blocked through rfkill"))
            ),
            "Bluetooth is blocked by hardware switch (rfkill)"
        );
        assert_eq!(
            format_bluez_error("Pair", &mk_err("org.bluez.Error.AuthenticationFailed", None)),
            "Authentication failed"
        );
        assert_eq!(
            format_bluez_error("Pair", &mk_err("org.bluez.Error.AuthenticationCanceled", None)),
            "Pair canceled"
        );
        assert_eq!(
            format_bluez_error(
                "Connect",
                &mk_err("org.bluez.Error.Failed", Some("br-connection-page-timeout"))
            ),
            "Device did not respond (out of range or powered off)"
        );
        assert_eq!(
            format_bluez_error("Connect", &mk_err("org.bluez.Error.AlreadyConnected", None)),
            "Device is already connected"
        );
        assert_eq!(
            format_bluez_error("Connect", &mk_err("org.bluez.Error.NotReady", None)),
            "Bluetooth adapter is not ready"
        );
        assert_eq!(
            format_bluez_error("Connect", &mk_err("org.freedesktop.DBus.Error.NoReply", None)),
            "Connect timed out"
        );
        let generic = format_bluez_error(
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
        let write_arc = Arc::new(write_fd);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        snapshot.lock().unwrap().bluetooth.last_error = Some("Old error".to_string());
        snapshot.lock().unwrap().bluetooth.discovering = true;
        let replies = PendingPairingReplies::new();
        let op_state = BluetoothOpState::default();

        // ClearError clears last_error and wakes UI pipe.
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            Some(&write_arc),
            &replies,
            &op_state,
            BluetoothCommand::ClearError,
        );
        assert_eq!(snapshot.lock().unwrap().bluetooth.last_error, None);
        let mut buf = [0u8; 8];
        let rc = unsafe {
            libc::read(
                std::os::fd::AsRawFd::as_raw_fd(&read_fd),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert!(rc > 0, "expected ClearError to wake UI pipe");

        // StopDiscovery without ownership is a sync no-op (no error, no wakeup).
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            Some(&write_arc),
            &replies,
            &op_state,
            BluetoothCommand::StopDiscovery,
        );
        assert_eq!(snapshot.lock().unwrap().bluetooth.last_error, None);
        assert!(!op_state.discovery_owned.load(Ordering::Relaxed));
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
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let replies = PendingPairingReplies::new();
        let op_state = BluetoothOpState::default();
        let dev_path = "/org/bluez/hci0/dev_11_22".to_string();

        op_state.op_seq.store(5, Ordering::Release);
        snapshot.lock().unwrap().bluetooth.busy_device =
            Some((dev_path.clone(), BluetoothBusyOp::Pairing));
        let (req_id, _tx, rx) = replies.insert();
        snapshot.lock().unwrap().bluetooth.pending_pairing = Some(BluetoothPairingPrompt {
            request_id: req_id,
            device_path: dev_path.clone(),
            device_name: "Keyboard".to_string(),
            kind: BluetoothPairingKind::ConfirmPasskey(123456),
        });

        // Canceling a different device does nothing.
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            None,
            &replies,
            &op_state,
            BluetoothCommand::CancelOp("/org/bluez/hci0/dev_99_88".to_string()),
        );
        assert_eq!(op_state.op_seq.load(Ordering::Acquire), 5);
        assert!(snapshot.lock().unwrap().bluetooth.busy_device.is_some());
        assert!(rx.try_recv().is_err());

        // Canceling the matching device invalidates op_seq, clears busy_device, and cancels pairing.
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            None,
            &replies,
            &op_state,
            BluetoothCommand::CancelOp(dev_path),
        );
        assert_eq!(op_state.op_seq.load(Ordering::Acquire), 6);
        assert_eq!(snapshot.lock().unwrap().bluetooth.busy_device, None);
        assert_eq!(snapshot.lock().unwrap().bluetooth.pending_pairing, None);
        assert!(matches!(rx.try_recv(), Ok(PairingReply::Canceled)));
    }

    #[test]
    fn is_critical_bt_props_msg_identifies_power_and_connection_changes() {
        for (iface, key, val) in [
            (BLUEZ_DEVICE_IFACE, "Connected", Variant::from(true)),
            (BLUEZ_DEVICE_IFACE, "Paired", Variant::from(true)),
            (BLUEZ_ADAPTER_IFACE, "Powered", Variant::from(true)),
            (BLUEZ_ADAPTER_IFACE, "PowerState", Variant::from("on")),
            (BLUEZ_ADAPTER_IFACE, "Discovering", Variant::from(true)),
        ] {
            let changed_msg = props_changed_msg(iface, HashMap::from([(key, val)]));
            assert!(
                is_critical_bt_props_msg(&changed_msg),
                "expected {iface}.{key} changed to be critical"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(iface, HashMap::new(), vec![key]);
            assert!(
                is_critical_bt_props_msg(&invalidated_msg),
                "expected {iface}.{key} invalidated to be critical"
            );
        }

        for (iface, key, val) in [
            (BLUEZ_DEVICE_IFACE, "Alias", Variant::from("Headphones")),
            (BLUEZ_DEVICE_IFACE, "Name", Variant::from("Headphones")),
            (BLUEZ_DEVICE_IFACE, "Icon", Variant::from("audio-headphones")),
            (BLUEZ_BATTERY_IFACE, "Percentage", Variant::from(80_u8)),
        ] {
            let msg = props_changed_msg(iface, HashMap::from([(key, val)]));
            assert!(!is_critical_bt_props_msg(&msg), "expected {iface}.{key} not to be critical");
        }
    }

    #[test]
    fn is_gaming_battery_bt_props_msg_matches_battery_and_connected() {
        let bat_msg = props_changed_msg(
            BLUEZ_BATTERY_IFACE,
            HashMap::from([("Percentage", Variant::from(75_u8))]),
        );
        assert!(is_gaming_battery_bt_props_msg(&bat_msg));

        let bat_inv = props_changed_msg_with_invalidated(
            BLUEZ_BATTERY_IFACE,
            HashMap::new(),
            vec!["Percentage"],
        );
        assert!(is_gaming_battery_bt_props_msg(&bat_inv));

        let conn_msg = props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            HashMap::from([("Connected", Variant::from(true))]),
        );
        assert!(is_gaming_battery_bt_props_msg(&conn_msg));

        let conn_inv = props_changed_msg_with_invalidated(
            BLUEZ_DEVICE_IFACE,
            HashMap::new(),
            vec!["Connected"],
        );
        assert!(is_gaming_battery_bt_props_msg(&conn_inv));

        let alias_msg = props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            HashMap::from([("Alias", Variant::from("Mouse"))]),
        );
        assert!(!is_gaming_battery_bt_props_msg(&alias_msg));

        let disc_msg = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Discovering", Variant::from(true))]),
        );
        assert!(!is_gaming_battery_bt_props_msg(&disc_msg));
    }

    #[test]
    fn bluez_agent_display_passkey_updates_in_place_and_display_pin_code_sets_prompt() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let replies = PendingPairingReplies::new();
        let agent = BluezAgent {
            snapshot: Arc::clone(&snapshot),
            wakeup_write_fd: None,
            replies,
        };
        let dev = ObjectPath::try_from("/org/bluez/hci0/dev_AA_BB").unwrap();

        agent.display_passkey(dev.as_ref(), 42, 0);
        let first = snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("first display_passkey should set pending_pairing");
        assert_eq!(first.kind, BluetoothPairingKind::DisplayPasskey { passkey: 42, entered: 0 });

        // Keystroke update for same (device, passkey) preserves request_id.
        agent.display_passkey(dev.as_ref(), 42, 3);
        let updated = snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("updated display_passkey should keep pending_pairing");
        assert_eq!(updated.request_id, first.request_id);
        assert_eq!(updated.kind, BluetoothPairingKind::DisplayPasskey { passkey: 42, entered: 3 });

        // Different passkey allocates a new request_id.
        agent.display_passkey(dev.as_ref(), 99, 0);
        let replaced = snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("different passkey should replace pending_pairing");
        assert_ne!(replaced.request_id, first.request_id);
        assert_eq!(replaced.kind, BluetoothPairingKind::DisplayPasskey { passkey: 99, entered: 0 });

        // DisplayPinCode replaces pending_pairing with a new request_id.
        agent.display_pin_code(dev.as_ref(), "1234");
        let pin_prompt = snapshot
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
        assert_eq!(
            format_bluez_error_msg("Connect", "org.bluez.Error.Failed: Page Timeout"),
            "Device did not respond (out of range or powered off)"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-key-missing"),
            "Pairing key missing — remove and re-pair the device"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "org.bluez.Error.BREDR.ProfileUnavailable"),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-profile-unavailable"),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "No more profiles available"),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-already-connected"),
            "Device is already connected"
        );
        assert_eq!(
            format_bluez_error_msg("Pair", "org.bluez.Error.AlreadyExists"),
            "Device is already paired"
        );
        assert_eq!(format_bluez_error_msg("Pair", "Already Paired"), "Device is already paired");
        assert_eq!(
            format_bluez_error_msg("Connect", "le-connection-refused"),
            "Connection refused by device"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "org.bluez.Error.Busy"),
            "Bluetooth adapter or device is busy"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-busy"),
            "Bluetooth adapter or device is busy"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-adapter-not-powered"),
            "Bluetooth adapter is not ready"
        );
        assert_eq!(
            format_bluez_error_msg("Pair", "org.bluez.Error.AuthenticationTimeout"),
            "Pair timed out"
        );
    }

    #[test]
    fn validate_bluez_pin_code_enforces_1_to_16_bytes() {
        assert!(matches!(
            validate_bluez_pin_code(None),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN cannot be empty"
        ));
        assert!(matches!(
            validate_bluez_pin_code(Some("   \t\n ")),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN cannot be empty"
        ));
        assert_eq!(validate_bluez_pin_code(Some("  1234  ")).unwrap(), "1234");
        assert_eq!(validate_bluez_pin_code(Some("1234567890123456")).unwrap(), "1234567890123456");
        assert!(matches!(
            validate_bluez_pin_code(Some("12345678901234567")),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN must be at most 16 characters"
        ));
        // 17 bytes via multi-byte UTF-8 even though char count is < 16.
        assert!(matches!(
            validate_bluez_pin_code(Some("ééééééééa")),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN must be at most 16 characters"
        ));
    }
}
