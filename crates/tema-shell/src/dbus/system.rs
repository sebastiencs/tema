use std::{
    collections::VecDeque,
    os::fd::OwnedFd,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use {
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, MessageType, Value},
        ReceivedMessage,
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{SessionState, DBUS_CALL_TIMEOUT, DBUS_INTERACTIVE_TIMEOUT},
        update_snapshot, DbusMode, PeripheralBattery,
    },
    crate::{
        battery::{apply_upower_properties, UPOWER_DEST, UPOWER_DEVICE_IFACE, UPOWER_DISPLAY_PATH},
        system::{
            apply_upower_root_properties, read_system_backlight, DateTimeState, PowerAction,
            PowerProfileState, SystemCommand, LOGIN1_DEST, LOGIN1_MANAGER_IFACE,
            LOGIN1_MANAGER_PATH, LOGIN1_SESSION_AUTO_PATH, LOGIN1_SESSION_IFACE, PPD_HADESS_DEST,
            PPD_HADESS_IFACE, PPD_HADESS_PATH, PPD_UPOWER_DEST, PPD_UPOWER_IFACE, PPD_UPOWER_PATH,
            SD_LOGIND_SKIP_INHIBITORS, TIMEDATE1_DEST, TIMEDATE1_IFACE, TIMEDATE1_PATH,
        },
    },
};

const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";
const UPOWER_ROOT_PATH: &str = "/org/freedesktop/UPower";
const UPOWER_IFACE: &str = "org.freedesktop.UPower";
const UPOWER_DEVICE_TYPE_GAMING_INPUT: u32 = 12;

static POWER_ERROR_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_power_error_seq() -> u64 {
    POWER_ERROR_SEQ.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PowerCapKind {
    Suspend,
    Hibernate,
    HybridSleep,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PpdEndpoint {
    UPower,
    Hadess,
}

impl PpdEndpoint {
    fn dest(self) -> &'static str {
        match self {
            Self::UPower => PPD_UPOWER_DEST,
            Self::Hadess => PPD_HADESS_DEST,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::UPower => PPD_UPOWER_PATH,
            Self::Hadess => PPD_HADESS_PATH,
        }
    }

    fn iface(self) -> &'static str {
        match self {
            Self::UPower => PPD_UPOWER_IFACE,
            Self::Hadess => PPD_HADESS_IFACE,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum DateTimeOp {
    SetNtp(bool),
    SetTimezone(String),
}

#[derive(Debug)]
pub(super) enum SystemAction {
    Start,
    Command(SystemCommand),
    Signal(Arc<Message>),
    RefreshGamingBatteries,
    MatchRuleReply(CallResult),
    UpowerDisplayGetAllReply(CallResult),
    UpowerRootGetAllReply(CallResult),
    CanPowerReply {
        cap: PowerCapKind,
        result: CallResult,
    },
    SetBrightnessReply {
        device: String,
        value: u32,
        result: CallResult,
    },
    PowerReply {
        action: PowerAction,
        method: &'static str,
        result: CallResult,
    },
    PowerWithFlagsReply {
        action: PowerAction,
        method: &'static str,
        wf_method: &'static str,
        result: CallResult,
    },
    LidInhibitReply(CallResult),
    PpdProbeReply {
        endpoint: PpdEndpoint,
        pending_set: Option<String>,
        result: CallResult,
    },
    PpdGetAllReply {
        endpoint: PpdEndpoint,
        result: CallResult,
    },
    SetPowerProfileReply {
        profile: String,
        result: CallResult,
    },
    DateTimeGetAllReply {
        cmd_error: Option<String>,
        is_op_finish: bool,
        result: CallResult,
    },
    DateTimeOpReply {
        op: DateTimeOp,
        result: CallResult,
    },
    UpowerEnumerateDevicesReply {
        gen: u64,
        result: CallResult,
    },
    UpowerDevicePropsReply {
        gen: u64,
        idx: usize,
        result: CallResult,
    },
    Stop,
}

impl ModelAction for SystemAction {}

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn extract_str(v: &Value) -> Option<String> {
    match unwrap_variant(v) {
        Value::String(s) | Value::ObjectPath(s) => Some(s.clone()),
        _ => None,
    }
}

fn decode_props_array(val: &Value) -> Option<Vec<(&str, &Value)>> {
    let Value::Array { elem_sig, items } = unwrap_variant(val) else {
        return None;
    };
    if elem_sig != "{sv}" {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = key.as_ref() else {
            return None;
        };
        let inner = match val.as_ref() {
            Value::Variant(v) => v.as_ref(),
            other => other,
        };
        out.push((k.as_str(), inner));
    }
    Some(out)
}

fn decode_properties_changed(msg: &Message) -> Option<(&str, Vec<(&str, &Value)>, Vec<&str>)> {
    if msg.kind != MessageType::Signal
        || msg.interface() != Some(PROPERTIES_IFACE)
        || msg.member() != Some("PropertiesChanged")
    {
        return None;
    }
    let [Value::String(iface), changed_val, ..] = msg.body() else {
        return None;
    };
    let changed = decode_props_array(changed_val)?;
    let invalidated = match msg.body().get(2) {
        Some(Value::Array { elem_sig, items }) if elem_sig == "s" => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Some((iface.as_str(), changed, invalidated))
}

fn default_ppd_profiles() -> Vec<String> {
    vec!["power-saver".to_string(), "balanced".to_string(), "performance".to_string()]
}

fn decode_ppd_profiles(val: &Value) -> Vec<String> {
    let mut profiles = Vec::new();
    if let Value::Array { items, .. } = unwrap_variant(val) {
        for entry in items {
            if let Some(dict) = decode_props_array(entry) {
                if let Some(name) = dict
                    .into_iter()
                    .find(|(k, _)| *k == "Profile")
                    .and_then(|(_, v)| extract_str(v))
                {
                    if !name.is_empty() && !profiles.contains(&name) {
                        profiles.push(name);
                    }
                }
            }
        }
    }
    profiles
}

fn parse_power_profile_props(reply: &ReceivedMessage) -> Option<PowerProfileState> {
    let [arr] = reply.msg.body() else {
        return None;
    };
    let props = decode_props_array(arr)?;
    let active = props
        .iter()
        .find(|(k, _)| *k == "ActiveProfile")
        .and_then(|(_, v)| extract_str(v))?;
    let mut profiles = props
        .iter()
        .find(|(k, _)| *k == "Profiles")
        .map(|(_, v)| decode_ppd_profiles(v))
        .unwrap_or_default();
    if profiles.is_empty() {
        profiles = default_ppd_profiles();
    }
    let performance_degraded = props
        .iter()
        .find(|(k, _)| *k == "PerformanceDegraded")
        .and_then(|(_, v)| extract_str(v))
        .and_then(|s| if s.trim().is_empty() { None } else { Some(s) });
    Some(PowerProfileState { available: true, active, profiles, performance_degraded })
}

fn decode_datetime_props(reply: &ReceivedMessage) -> Option<DateTimeState> {
    let [arr] = reply.msg.body() else {
        return None;
    };
    let props = decode_props_array(arr)?;
    let ntp_val = props.iter().find(|(k, _)| *k == "NTP").map(|(_, v)| *v)?;
    let tz_val = props
        .iter()
        .find(|(k, _)| *k == "Timezone")
        .map(|(_, v)| *v)?;
    let ntp = match unwrap_variant(ntp_val) {
        Value::Boolean(b) => *b,
        _ => false,
    };
    let timezone = extract_str(tz_val).unwrap_or_default();
    Some(DateTimeState { available: true, ntp, timezone, last_error: None })
}

fn decode_object_paths_reply(msg: &Message) -> Option<Vec<String>> {
    let [Value::Array { elem_sig, items }] = msg.body() else {
        return None;
    };
    if elem_sig != "o" {
        return None;
    }
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let Value::ObjectPath(path) = item else {
            return None;
        };
        paths.push(path.clone());
    }
    Some(paths)
}

fn parse_gaming_battery(reply: &ReceivedMessage) -> Option<PeripheralBattery> {
    let [arr] = reply.msg.body() else {
        return None;
    };
    let props = decode_props_array(arr)?;
    let is_gaming_input =
        props
            .iter()
            .find(|(k, _)| *k == "Type")
            .and_then(|(_, v)| match unwrap_variant(v) {
                Value::Uint32(t) => Some(*t),
                _ => None,
            })
            == Some(UPOWER_DEVICE_TYPE_GAMING_INPUT);
    if !is_gaming_input {
        return None;
    }
    let is_present = props
        .iter()
        .find(|(k, _)| *k == "IsPresent")
        .and_then(|(_, v)| match unwrap_variant(v) {
            Value::Boolean(b) => Some(*b),
            _ => None,
        })
        .unwrap_or(false);
    if !is_present {
        return None;
    }
    let model = props
        .iter()
        .find(|(k, _)| *k == "Model")
        .and_then(|(_, v)| extract_str(v))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let pct =
        props
            .iter()
            .find(|(k, _)| *k == "Percentage")
            .and_then(|(_, v)| match unwrap_variant(v) {
                Value::Double(p) => Some(*p),
                _ => None,
            })?;
    let percentage = pct.round().clamp(0.0, 100.0) as u8;
    Some(PeripheralBattery { model, percentage })
}

pub(super) fn should_refresh_gaming_batteries(msg: &Message) -> bool {
    if msg.kind != MessageType::Signal {
        return false;
    }
    let iface = msg.interface();
    let member = msg.member();
    if iface == Some(UPOWER_IFACE) {
        return matches!(member, Some("DeviceAdded" | "DeviceRemoved"));
    }
    if iface == Some(PROPERTIES_IFACE) && member == Some("PropertiesChanged") {
        let Some(path) = msg.path() else {
            return false;
        };
        return path.starts_with("/org/freedesktop/UPower/devices/") && path != UPOWER_DISPLAY_PATH;
    }
    false
}

fn dispatch_add_match(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    rule: &str,
) {
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg: bus::add_match(rule),
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<SystemModel>(SystemAction::MatchRuleReply),
        },
    );
}

fn record_power_error(state: &SessionState, action: PowerAction, message: String) {
    let seq = next_power_error_seq();
    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
        snap.last_power_error = Some((seq, action, message));
        true
    });
}

fn refresh_brightness(state: &SessionState) {
    let next = read_system_backlight();
    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
        if snap.brightness != next {
            snap.brightness = next;
            true
        } else {
            false
        }
    });
}

#[derive(Default)]
pub(super) struct SystemModel {
    ppd_endpoint: Option<PpdEndpoint>,
    ppd_match_endpoint: Option<PpdEndpoint>,
    lid_inhibit_wanted: bool,
    lid_inhibit_in_flight: bool,
    lid_inhibitor: Option<OwnedFd>,
    datetime_queue: VecDeque<DateTimeOp>,
    datetime_in_flight: bool,
    gaming_bat_gen: u64,
    gaming_bat_pending: usize,
    gaming_bat_results: Vec<Option<PeripheralBattery>>,
}

impl Model for SystemModel {
    type State = SessionState;
    type Action = SystemAction;
    const START: Option<Self::Action> = Some(SystemAction::Start);
    const STOP: Option<Self::Action> = Some(SystemAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            SystemAction::Start => {
                self.setup(state, state.mode, state.system_conn_id(), dispatcher);
            }
            SystemAction::Command(cmd) => {
                self.handle_command(state, state.mode, state.system_conn_id(), dispatcher, cmd);
            }
            SystemAction::Signal(msg) => {
                self.handle_signal(state, state.mode, state.system_conn_id(), dispatcher, &msg);
            }
            SystemAction::RefreshGamingBatteries => {
                if let Some(conn_id) = state.system_conn_id() {
                    self.refresh_gaming_batteries(conn_id, dispatcher);
                }
            }
            SystemAction::Stop => {
                self.shutdown();
            }
            other => {
                self.handle_action(state, state.system_conn_id(), dispatcher, other);
            }
        }
        Ok(())
    }
}

impl SystemModel {
    pub(super) fn setup(
        &mut self,
        state: &SessionState,
        mode: DbusMode,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        refresh_brightness(state);

        let Some(cid) = conn_id else {
            return;
        };

        // UPower DisplayDevice
        dispatch_add_match(
            cid,
            dispatcher,
            &format!(
                "type='signal',sender='{UPOWER_DEST}',path='{UPOWER_DISPLAY_PATH}',interface='{PROPERTIES_IFACE}',member='PropertiesChanged',arg0='{UPOWER_DEVICE_IFACE}'"
            ),
        );
        dispatcher.dispatch_to(
            cid,
            DbusAction::Call {
                msg: Message::method_call(
                    UPOWER_DEST,
                    UPOWER_DISPLAY_PATH,
                    PROPERTIES_IFACE,
                    "GetAll",
                )
                .arg(UPOWER_DEVICE_IFACE),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(
                    SystemAction::UpowerDisplayGetAllReply,
                ),
            },
        );

        // UPower root
        dispatch_add_match(
            cid,
            dispatcher,
            &format!(
                "type='signal',sender='{UPOWER_DEST}',path='{UPOWER_ROOT_PATH}',interface='{PROPERTIES_IFACE}',member='PropertiesChanged',arg0='{UPOWER_IFACE}'"
            ),
        );
        dispatcher.dispatch_to(
            cid,
            DbusAction::Call {
                msg: Message::method_call(
                    UPOWER_DEST,
                    UPOWER_ROOT_PATH,
                    PROPERTIES_IFACE,
                    "GetAll",
                )
                .arg(UPOWER_IFACE),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(SystemAction::UpowerRootGetAllReply),
            },
        );

        // login1 sleep capabilities
        for (method, cap) in [
            ("CanSuspend", PowerCapKind::Suspend),
            ("CanHibernate", PowerCapKind::Hibernate),
            ("CanHybridSleep", PowerCapKind::HybridSleep),
        ] {
            dispatcher.dispatch_to(
                cid,
                DbusAction::Call {
                    msg: Message::method_call(
                        LOGIN1_DEST,
                        LOGIN1_MANAGER_PATH,
                        LOGIN1_MANAGER_IFACE,
                        method,
                    ),
                    fds: Vec::new(),
                    timeout: DBUS_CALL_TIMEOUT,
                    dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                        SystemAction::CanPowerReply { cap, result }
                    }),
                },
            );
        }

        // timedate1 initial state
        self.dispatch_datetime_get_all(cid, dispatcher, None, false);

        // power-profiles-daemon probe + initial fetch
        self.dispatch_ppd_probe(cid, dispatcher, PpdEndpoint::UPower, None);

        // UPower peripheral gaming batteries (Daemon only)
        if mode.owns_daemon_services() {
            for rule in [
                format!(
                    "type='signal',sender='{UPOWER_DEST}',interface='{UPOWER_IFACE}',member='DeviceAdded'"
                ),
                format!(
                    "type='signal',sender='{UPOWER_DEST}',interface='{UPOWER_IFACE}',member='DeviceRemoved'"
                ),
                format!(
                    "type='signal',sender='{UPOWER_DEST}',interface='{PROPERTIES_IFACE}',member='PropertiesChanged',path_namespace='/org/freedesktop/UPower/devices',arg0='{UPOWER_DEVICE_IFACE}'"
                ),
            ] {
                dispatch_add_match(cid, dispatcher, &rule);
            }
            self.refresh_gaming_batteries(cid, dispatcher);
        }
    }

    pub(super) fn shutdown(&mut self) {
        self.lid_inhibit_wanted = false;
        self.lid_inhibitor = None;
        self.datetime_queue.clear();
        self.datetime_in_flight = false;
    }

    pub(super) fn refresh_gaming_batteries(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.gaming_bat_gen = self.gaming_bat_gen.wrapping_add(1);
        let gen = self.gaming_bat_gen;
        self.gaming_bat_pending = 0;
        self.gaming_bat_results.clear();
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: Message::method_call(
                    UPOWER_DEST,
                    UPOWER_ROOT_PATH,
                    UPOWER_IFACE,
                    "EnumerateDevices",
                ),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                    SystemAction::UpowerEnumerateDevicesReply { gen, result }
                }),
            },
        );
    }

    fn dispatch_ppd_probe(
        &self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        endpoint: PpdEndpoint,
        pending_set: Option<String>,
    ) {
        let msg =
            Message::method_call(endpoint.dest(), endpoint.path(), PROPERTIES_IFACE, "GetAll")
                .arg(endpoint.iface());
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                    SystemAction::PpdProbeReply {
                        endpoint,
                        pending_set: pending_set.clone(),
                        result,
                    }
                }),
            },
        );
    }

    fn refresh_power_profile(
        &self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(endpoint) = self.ppd_endpoint else {
            self.dispatch_ppd_probe(conn_id, dispatcher, PpdEndpoint::UPower, None);
            return;
        };
        let msg =
            Message::method_call(endpoint.dest(), endpoint.path(), PROPERTIES_IFACE, "GetAll")
                .arg(endpoint.iface());
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                    SystemAction::PpdGetAllReply { endpoint, result }
                }),
            },
        );
    }

    fn dispatch_set_power_profile(
        &self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        endpoint: PpdEndpoint,
        profile: String,
    ) {
        let msg = Message::method_call(endpoint.dest(), endpoint.path(), PROPERTIES_IFACE, "Set")
            .arg(endpoint.iface())
            .arg("ActiveProfile")
            .arg(Value::Variant(Box::new(Value::String(profile.clone()))));
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                    SystemAction::SetPowerProfileReply { profile: profile.clone(), result }
                }),
            },
        );
    }

    fn dispatch_datetime_get_all(
        &self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd_error: Option<String>,
        is_op_finish: bool,
    ) {
        let msg = Message::method_call(TIMEDATE1_DEST, TIMEDATE1_PATH, PROPERTIES_IFACE, "GetAll")
            .arg(TIMEDATE1_IFACE);
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                    SystemAction::DateTimeGetAllReply {
                        cmd_error: cmd_error.clone(),
                        is_op_finish,
                        result,
                    }
                }),
            },
        );
    }

    fn pump_datetime_queue(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        if self.datetime_in_flight {
            return;
        }
        let Some(op) = self.datetime_queue.pop_front() else {
            return;
        };
        self.datetime_in_flight = true;
        let msg = match &op {
            DateTimeOp::SetNtp(enabled) => {
                Message::method_call(TIMEDATE1_DEST, TIMEDATE1_PATH, TIMEDATE1_IFACE, "SetNTP")
                    .arg(*enabled)
                    .arg(true)
            }
            DateTimeOp::SetTimezone(tz) => {
                Message::method_call(TIMEDATE1_DEST, TIMEDATE1_PATH, TIMEDATE1_IFACE, "SetTimezone")
                    .arg(tz.as_str())
                    .arg(true)
            }
        };
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout: DBUS_INTERACTIVE_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                    SystemAction::DateTimeOpReply { op: op.clone(), result }
                }),
            },
        );
    }

    fn dispatch_power_method(
        &self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: PowerAction,
        method: &'static str,
    ) {
        let msg =
            Message::method_call(LOGIN1_DEST, LOGIN1_MANAGER_PATH, LOGIN1_MANAGER_IFACE, method)
                .arg(false);
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                    SystemAction::PowerReply { action, method, result }
                }),
            },
        );
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        mode: DbusMode,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: SystemCommand,
    ) {
        match cmd {
            SystemCommand::RefreshBrightness => {
                refresh_brightness(state);
            }
            SystemCommand::SetBrightnessPct(pct) => {
                let current_brightness = state
                    .snapshot
                    .lock()
                    .map(|s| s.brightness.clone())
                    .unwrap_or_else(|poisoned| poisoned.into_inner().brightness.clone());
                let Some(device) = current_brightness.device.clone() else {
                    return;
                };
                let value = current_brightness.value_for_percent(pct);
                if let Some(cid) = conn_id {
                    let msg = Message::method_call(
                        LOGIN1_DEST,
                        LOGIN1_SESSION_AUTO_PATH,
                        LOGIN1_SESSION_IFACE,
                        "SetBrightness",
                    )
                    .arg("backlight")
                    .arg(device.as_str())
                    .arg(value);
                    dispatcher.dispatch_to(
                        cid,
                        DbusAction::Call {
                            msg,
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                                SystemAction::SetBrightnessReply {
                                    device: device.clone(),
                                    value,
                                    result,
                                }
                            }),
                        },
                    );
                } else {
                    log::warn!("login1 SetBrightness skipped: system D-Bus unavailable");
                    refresh_brightness(state);
                }
            }
            SystemCommand::RefreshPowerProfile => {
                if let Some(cid) = conn_id {
                    self.refresh_power_profile(cid, dispatcher);
                } else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next = PowerProfileState::default();
                        if snap.power_profile != next {
                            snap.power_profile = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemCommand::SetPowerProfile(profile) => {
                if let Some(cid) = conn_id {
                    if let Some(endpoint) = self.ppd_endpoint {
                        self.dispatch_set_power_profile(cid, dispatcher, endpoint, profile);
                    } else {
                        self.dispatch_ppd_probe(
                            cid,
                            dispatcher,
                            PpdEndpoint::UPower,
                            Some(profile),
                        );
                    }
                } else {
                    log::warn!("power-profiles SetPowerProfile skipped: system D-Bus unavailable");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next = PowerProfileState::default();
                        if snap.power_profile != next {
                            snap.power_profile = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemCommand::RefreshDateTime => {
                if let Some(cid) = conn_id {
                    self.dispatch_datetime_get_all(cid, dispatcher, None, false);
                } else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next = DateTimeState::default();
                        if snap.datetime != next {
                            snap.datetime = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemCommand::SetNtp(enabled) => {
                if let Some(cid) = conn_id {
                    self.datetime_queue.push_back(DateTimeOp::SetNtp(enabled));
                    self.pump_datetime_queue(cid, dispatcher);
                } else {
                    log::warn!("timedate1 SetNTP skipped: system D-Bus unavailable");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next = DateTimeState {
                            last_error: Some("System D-Bus unavailable".to_string()),
                            ..DateTimeState::default()
                        };
                        if snap.datetime != next {
                            snap.datetime = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemCommand::SetTimezone(tz) => {
                if let Some(cid) = conn_id {
                    self.datetime_queue.push_back(DateTimeOp::SetTimezone(tz));
                    self.pump_datetime_queue(cid, dispatcher);
                } else {
                    log::warn!("timedate1 SetTimezone skipped: system D-Bus unavailable");
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next = DateTimeState {
                            last_error: Some("System D-Bus unavailable".to_string()),
                            ..DateTimeState::default()
                        };
                        if snap.datetime != next {
                            snap.datetime = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemCommand::Power(action) => {
                let Some(method) = action.login1_method() else {
                    return;
                };
                let Some(cid) = conn_id else {
                    log::warn!("login1 {method} skipped: system D-Bus unavailable");
                    record_power_error(state, action, "system D-Bus unavailable".to_string());
                    return;
                };
                self.dispatch_power_method(cid, dispatcher, action, method);
            }
            SystemCommand::PowerWithFlags { action, skip_inhibitors } => {
                let Some(method) = action.login1_method() else {
                    return;
                };
                let Some(cid) = conn_id else {
                    log::warn!("login1 {method} skipped: system D-Bus unavailable");
                    record_power_error(state, action, "system D-Bus unavailable".to_string());
                    return;
                };
                if skip_inhibitors {
                    if let Some(wf_method) = action.login1_with_flags_method() {
                        let msg = Message::method_call(
                            LOGIN1_DEST,
                            LOGIN1_MANAGER_PATH,
                            LOGIN1_MANAGER_IFACE,
                            wf_method,
                        )
                        .arg(SD_LOGIND_SKIP_INHIBITORS);
                        dispatcher.dispatch_to(
                            cid,
                            DbusAction::Call {
                                msg,
                                fds: Vec::new(),
                                timeout: DBUS_CALL_TIMEOUT,
                                dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                                    SystemAction::PowerWithFlagsReply {
                                        action,
                                        method,
                                        wf_method,
                                        result,
                                    }
                                }),
                            },
                        );
                        return;
                    }
                }
                self.dispatch_power_method(cid, dispatcher, action, method);
            }
            SystemCommand::SetLidInhibit(enable) => {
                if !mode.owns_daemon_services() {
                    log::debug!("ignoring SetLidInhibit({enable}) in settings-client mode");
                    return;
                }
                self.lid_inhibit_wanted = enable;
                if enable {
                    if self.lid_inhibitor.is_none() && !self.lid_inhibit_in_flight {
                        if let Some(cid) = conn_id {
                            self.lid_inhibit_in_flight = true;
                            let msg = Message::method_call(
                                LOGIN1_DEST,
                                LOGIN1_MANAGER_PATH,
                                LOGIN1_MANAGER_IFACE,
                                "Inhibit",
                            )
                            .arg("handle-lid-switch")
                            .arg("tema-shell")
                            .arg("Managing lid-close policy")
                            .arg("block");
                            dispatcher.dispatch_to(
                                cid,
                                DbusAction::Call {
                                    msg,
                                    fds: Vec::new(),
                                    timeout: DBUS_CALL_TIMEOUT,
                                    dispatch_to: Redispatcher::to::<SystemModel>(
                                        SystemAction::LidInhibitReply,
                                    ),
                                },
                            );
                        } else {
                            log::warn!("login1 Inhibit skipped: system D-Bus unavailable");
                        }
                    }
                } else {
                    self.lid_inhibitor = None;
                }
            }
        }
    }

    pub(super) fn handle_signal(
        &mut self,
        state: &SessionState,
        mode: DbusMode,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) {
        if let Some((iface, props, invalidated)) = decode_properties_changed(msg) {
            match (msg.path(), iface) {
                (Some(UPOWER_DISPLAY_PATH), UPOWER_DEVICE_IFACE) => {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        apply_upower_properties(&mut snap.battery, props)
                    });
                    return;
                }
                (Some(UPOWER_ROOT_PATH), UPOWER_IFACE) => {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        apply_upower_root_properties(&mut snap.upower_root, props)
                    });
                    return;
                }
                (Some(PPD_UPOWER_PATH), PPD_UPOWER_IFACE)
                | (Some(PPD_HADESS_PATH), PPD_HADESS_IFACE) => {
                    let ep = if iface == PPD_UPOWER_IFACE {
                        PpdEndpoint::UPower
                    } else {
                        PpdEndpoint::Hadess
                    };
                    if self.ppd_endpoint.is_none() {
                        self.ppd_endpoint = Some(ep);
                    }
                    let mut applied = false;
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let before = snap.power_profile.clone();
                        for (k, v) in &props {
                            match *k {
                                "ActiveProfile" => {
                                    if let Some(active) = extract_str(v) {
                                        snap.power_profile.available = true;
                                        snap.power_profile.active = active;
                                        if snap.power_profile.profiles.is_empty() {
                                            snap.power_profile.profiles = default_ppd_profiles();
                                        }
                                        applied = true;
                                    }
                                }
                                "Profiles" => {
                                    let mut profiles = decode_ppd_profiles(v);
                                    if profiles.is_empty() {
                                        profiles = default_ppd_profiles();
                                    }
                                    snap.power_profile.profiles = profiles;
                                    applied = true;
                                }
                                "PerformanceDegraded" => {
                                    if let Some(reason) = extract_str(v) {
                                        snap.power_profile.performance_degraded =
                                            if reason.trim().is_empty() {
                                                None
                                            } else {
                                                Some(reason)
                                            };
                                        applied = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        snap.power_profile != before
                    });
                    if !applied
                        && invalidated.iter().any(|k| {
                            *k == "ActiveProfile" || *k == "Profiles" || *k == "PerformanceDegraded"
                        })
                    {
                        if let Some(cid) = conn_id {
                            self.refresh_power_profile(cid, dispatcher);
                        }
                    }
                    return;
                }
                _ => {}
            }
        }

        if mode.owns_daemon_services() && should_refresh_gaming_batteries(msg) {
            if let Some(cid) = conn_id {
                self.refresh_gaming_batteries(cid, dispatcher);
            }
        }
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: SystemAction,
    ) {
        match action {
            SystemAction::Start
            | SystemAction::Command(_)
            | SystemAction::Signal(_)
            | SystemAction::RefreshGamingBatteries
            | SystemAction::Stop => {}
            SystemAction::MatchRuleReply(result) => {
                if let Err(err) = result {
                    log::debug!("system match rule failed: {err}");
                }
            }
            SystemAction::UpowerDisplayGetAllReply(result) => match result {
                Ok(reply) => {
                    if let Some(props) = reply.msg.body().first().and_then(decode_props_array) {
                        update_snapshot(
                            &state.snapshot,
                            state.wakeup_write_fd.as_deref(),
                            |snap| apply_upower_properties(&mut snap.battery, props),
                        );
                    }
                }
                Err(err) => {
                    log::debug!("upower DisplayDevice get_all failed: {err}");
                }
            },
            SystemAction::UpowerRootGetAllReply(result) => match result {
                Ok(reply) => {
                    if let Some(props) = reply.msg.body().first().and_then(decode_props_array) {
                        update_snapshot(
                            &state.snapshot,
                            state.wakeup_write_fd.as_deref(),
                            |snap| apply_upower_root_properties(&mut snap.upower_root, props),
                        );
                    }
                }
                Err(err) => {
                    log::debug!("upower root get_all failed: {err}");
                }
            },
            SystemAction::CanPowerReply { cap, result } => {
                let supported = result
                    .ok()
                    .and_then(|reply| bus::decode_string_reply(&reply.msg).ok())
                    .is_some_and(|s| s == "yes");
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let field = match cap {
                        PowerCapKind::Suspend => &mut snap.power_capabilities.can_suspend,
                        PowerCapKind::Hibernate => &mut snap.power_capabilities.can_hibernate,
                        PowerCapKind::HybridSleep => &mut snap.power_capabilities.can_hybrid_sleep,
                    };
                    if *field != supported {
                        *field = supported;
                        true
                    } else {
                        false
                    }
                });
            }
            SystemAction::SetBrightnessReply { device, value, result } => {
                if let Err(err) = result {
                    log::warn!("login1 SetBrightness({device}, {value}) failed: {err}");
                }
                refresh_brightness(state);
            }
            SystemAction::PowerReply { action, method, result } => match result {
                Ok(_) => {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.last_power_error.take().is_some()
                    });
                }
                Err(err) => {
                    log::warn!("login1 Manager.{method}(false) failed: {err}");
                    record_power_error(state, action, err.to_string());
                }
            },
            SystemAction::PowerWithFlagsReply { action, method, wf_method, result } => match result
            {
                Ok(_) => {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        snap.last_power_error.take().is_some()
                    });
                }
                Err(err) => {
                    log::warn!(
                        "login1 Manager.{wf_method}({SD_LOGIND_SKIP_INHIBITORS:#x}) failed, falling back to {method}(false): {err}"
                    );
                    if let Some(cid) = conn_id {
                        self.dispatch_power_method(cid, dispatcher, action, method);
                    } else {
                        record_power_error(state, action, err.to_string());
                    }
                }
            },
            SystemAction::LidInhibitReply(result) => {
                self.lid_inhibit_in_flight = false;
                match result {
                    Ok(mut reply) => {
                        if !self.lid_inhibit_wanted {
                            return;
                        }
                        let fd = match reply.msg.body() {
                            [Value::UnixFd(idx)] => {
                                let idx = *idx as usize;
                                if idx < reply.fds.len() {
                                    Some(reply.fds.swap_remove(idx))
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let Some(owned_fd) = fd {
                            self.lid_inhibitor = Some(owned_fd);
                        } else {
                            log::warn!(
                                "login1 Manager.Inhibit(handle-lid-switch) FD deserialize failed"
                            );
                        }
                    }
                    Err(err) => {
                        log::warn!("login1 Manager.Inhibit(handle-lid-switch) failed: {err}");
                    }
                }
            }
            SystemAction::PpdProbeReply { endpoint, pending_set, result } => {
                if let Some(next_state) = result.ok().and_then(|r| parse_power_profile_props(&r)) {
                    self.ppd_endpoint = Some(endpoint);
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.power_profile != next_state {
                            snap.power_profile = next_state;
                            true
                        } else {
                            false
                        }
                    });
                    if let Some(cid) = conn_id {
                        if self.ppd_match_endpoint != Some(endpoint) {
                            self.ppd_match_endpoint = Some(endpoint);
                            dispatch_add_match(
                                cid,
                                dispatcher,
                                &format!(
                                    "type='signal',sender='{}',path='{}',interface='{PROPERTIES_IFACE}',member='PropertiesChanged'",
                                    endpoint.dest(),
                                    endpoint.path()
                                ),
                            );
                        }
                        if let Some(profile) = pending_set {
                            self.dispatch_set_power_profile(cid, dispatcher, endpoint, profile);
                        }
                    }
                } else if endpoint == PpdEndpoint::UPower {
                    if let Some(cid) = conn_id {
                        self.dispatch_ppd_probe(cid, dispatcher, PpdEndpoint::Hadess, pending_set);
                    }
                } else {
                    self.ppd_endpoint = None;
                    if let Some(profile) = pending_set {
                        log::debug!(
                            "power-profiles SetPowerProfile({profile}) skipped: service unavailable"
                        );
                    }
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next = PowerProfileState::default();
                        if snap.power_profile != next {
                            snap.power_profile = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemAction::PpdGetAllReply { endpoint, result } => {
                if let Some(next_state) = result.ok().and_then(|r| parse_power_profile_props(&r)) {
                    self.ppd_endpoint = Some(endpoint);
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.power_profile != next_state {
                            snap.power_profile = next_state;
                            true
                        } else {
                            false
                        }
                    });
                } else {
                    self.ppd_endpoint = None;
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next = PowerProfileState::default();
                        if snap.power_profile != next {
                            snap.power_profile = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemAction::SetPowerProfileReply { profile, result } => {
                if let Err(err) = result {
                    log::warn!("power-profiles Set ActiveProfile({profile}) failed: {err}");
                }
                if let Some(cid) = conn_id {
                    self.refresh_power_profile(cid, dispatcher);
                }
            }
            SystemAction::DateTimeGetAllReply { cmd_error, is_op_finish, result } => {
                let mut next = result
                    .ok()
                    .and_then(|reply| decode_datetime_props(&reply))
                    .unwrap_or_default();
                next.last_error = cmd_error;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap.datetime != next {
                        snap.datetime = next;
                        true
                    } else {
                        false
                    }
                });
                if is_op_finish {
                    self.datetime_in_flight = false;
                    if let Some(cid) = conn_id {
                        self.pump_datetime_queue(cid, dispatcher);
                    }
                }
            }
            SystemAction::DateTimeOpReply { op, result } => {
                let cmd_error = match result {
                    Ok(_) => None,
                    Err(err) => match op {
                        DateTimeOp::SetNtp(enabled) => {
                            log::warn!("timedate1 SetNTP({enabled}, true) failed: {err}");
                            Some(format!("Failed to update automatic time: {err}"))
                        }
                        DateTimeOp::SetTimezone(tz) => {
                            log::warn!("timedate1 SetTimezone({tz:?}, true) failed: {err}");
                            Some(format!("Failed to set time zone \"{tz}\": {err}"))
                        }
                    },
                };
                if let Some(cid) = conn_id {
                    self.dispatch_datetime_get_all(cid, dispatcher, cmd_error, true);
                } else {
                    self.datetime_in_flight = false;
                    self.datetime_queue.clear();
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let next =
                            DateTimeState { last_error: cmd_error, ..DateTimeState::default() };
                        if snap.datetime != next {
                            snap.datetime = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            SystemAction::UpowerEnumerateDevicesReply { gen, result } => {
                if gen != self.gaming_bat_gen {
                    return;
                }
                let paths = match result {
                    Ok(reply) => match decode_object_paths_reply(&reply.msg) {
                        Some(paths) => paths,
                        None => {
                            log::debug!("upower EnumerateDevices decode failed");
                            Vec::new()
                        }
                    },
                    Err(err) => {
                        log::debug!("upower EnumerateDevices failed: {err}");
                        Vec::new()
                    }
                };
                if paths.is_empty() {
                    self.gaming_bat_pending = 0;
                    self.gaming_bat_results.clear();
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if !snap.gaming_batteries.is_empty() {
                            snap.gaming_batteries.clear();
                            true
                        } else {
                            false
                        }
                    });
                    return;
                }
                let Some(cid) = conn_id else {
                    return;
                };
                self.gaming_bat_pending = paths.len();
                self.gaming_bat_results = vec![None; paths.len()];
                for (idx, path) in paths.into_iter().enumerate() {
                    let msg = Message::method_call(UPOWER_DEST, path, PROPERTIES_IFACE, "GetAll")
                        .arg(UPOWER_DEVICE_IFACE);
                    dispatcher.dispatch_to(
                        cid,
                        DbusAction::Call {
                            msg,
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<SystemModel>(move |result| {
                                SystemAction::UpowerDevicePropsReply { gen, idx, result }
                            }),
                        },
                    );
                }
            }
            SystemAction::UpowerDevicePropsReply { gen, idx, result } => {
                if gen != self.gaming_bat_gen {
                    return;
                }
                if idx < self.gaming_bat_results.len() {
                    self.gaming_bat_results[idx] =
                        result.ok().and_then(|reply| parse_gaming_battery(&reply));
                }
                self.gaming_bat_pending = self.gaming_bat_pending.saturating_sub(1);
                if self.gaming_bat_pending == 0 {
                    let next: Vec<PeripheralBattery> =
                        self.gaming_bat_results.drain(..).flatten().collect();
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.gaming_batteries != next {
                            snap.gaming_batteries = next;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{super::session_worker::SYSTEM_CONN_ID, *},
        crate::{
            battery::BatteryStatus,
            dbus::{
                create_wakeup_pipe, new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot,
            },
        },
        std::{
            io::Read,
            os::{fd::AsRawFd, unix::net::UnixStream},
            sync::Arc,
            time::Duration,
        },
    };

    fn drain_fd(read_fd: &OwnedFd) -> usize {
        let mut buf = [0u8; 64];
        let mut total = 0;
        loop {
            let rc = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                total += rc as usize;
            } else {
                break;
            }
        }
        total
    }

    fn test_state(write_fd: Option<Arc<OwnedFd>>) -> SessionState {
        SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), write_fd)
    }

    fn take_calls(dispatcher: &mut Dispatcher<SessionState>) -> Vec<(Message, Duration)> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID)
            .into_iter()
            .map(|action| match action {
                DbusAction::Call { msg, timeout, .. } => (msg, timeout),
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    #[test]
    fn execute_datetime_op_reports_unavailable_without_connection() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let state = test_state(Some(Arc::new(write_fd)));
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.datetime.available = true;
            snap.datetime.ntp = true;
            snap.datetime.timezone = "Europe/Paris".to_string();
        });
        let mut manager = SystemModel::default();
        let mut dispatcher = Dispatcher::default();

        manager.handle_command(
            &state,
            DbusMode::SettingsClient,
            None,
            &mut dispatcher,
            SystemCommand::SetNtp(true),
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(!snap.datetime.available);
            assert_eq!(snap.datetime.last_error, Some("System D-Bus unavailable".to_string()));
        }
        assert!(drain_fd(&read_fd) > 0);

        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.datetime = DateTimeState {
                available: true,
                ntp: false,
                timezone: "America/New_York".to_string(),
                last_error: None,
            };
        });

        manager.handle_command(
            &state,
            DbusMode::SettingsClient,
            None,
            &mut dispatcher,
            SystemCommand::SetTimezone("UTC".to_string()),
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(!snap.datetime.available);
            assert_eq!(snap.datetime.last_error, Some("System D-Bus unavailable".to_string()));
        }
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn power_command_records_error_when_system_dbus_unavailable() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let state = test_state(Some(Arc::new(write_fd)));
        let mut manager = SystemModel::default();
        let mut dispatcher = Dispatcher::default();

        manager.handle_command(
            &state,
            DbusMode::Daemon,
            None,
            &mut dispatcher,
            SystemCommand::Power(PowerAction::Suspend),
        );

        {
            let snap = state.snapshot.lock().unwrap();
            let err = snap
                .last_power_error
                .as_ref()
                .expect("last_power_error should be set");
            assert_eq!(err.1, PowerAction::Suspend);
            assert_eq!(err.2, "system D-Bus unavailable");
        }
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn should_refresh_gaming_batteries_filters_device_signals_and_excludes_display_device() {
        let signal = |path: &str, iface: &str, member: &str| Message::signal(path, iface, member);

        assert!(should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower",
            UPOWER_IFACE,
            "DeviceAdded",
        )));
        assert!(should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower",
            UPOWER_IFACE,
            "DeviceRemoved",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower",
            UPOWER_IFACE,
            "NotifyResume",
        )));
        assert!(should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower/devices/mouse_hidpp_battery_0",
            PROPERTIES_IFACE,
            "PropertiesChanged",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            UPOWER_DISPLAY_PATH,
            PROPERTIES_IFACE,
            "PropertiesChanged",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            UPOWER_ROOT_PATH,
            PROPERTIES_IFACE,
            "PropertiesChanged",
        )));
        assert!(!should_refresh_gaming_batteries(&signal(
            "/org/freedesktop/UPower/devices/mouse_hidpp_battery_0",
            PROPERTIES_IFACE,
            "OtherSignal",
        )));
    }

    #[test]
    fn handle_signal_updates_upower_battery_root_and_ppd() {
        let state = test_state(None);
        let mut manager = SystemModel::default();
        let mut dispatcher = Dispatcher::default();

        let bat_sig = Message::signal(UPOWER_DISPLAY_PATH, PROPERTIES_IFACE, "PropertiesChanged")
            .arg(UPOWER_DEVICE_IFACE)
            .arg(Value::dict_sv(vec![
                ("IsPresent".to_string(), Value::Boolean(true)),
                ("Percentage".to_string(), Value::Double(72.0)),
                ("State".to_string(), Value::Uint32(2)),
            ]))
            .arg(Value::string_array(Vec::new()));
        manager.handle_signal(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            &bat_sig,
        );

        let root_sig = Message::signal(UPOWER_ROOT_PATH, PROPERTIES_IFACE, "PropertiesChanged")
            .arg(UPOWER_IFACE)
            .arg(Value::dict_sv(vec![
                ("LidIsPresent".to_string(), Value::Boolean(true)),
                ("LidIsClosed".to_string(), Value::Boolean(true)),
                ("OnBattery".to_string(), Value::Boolean(true)),
            ]))
            .arg(Value::string_array(Vec::new()));
        manager.handle_signal(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            &root_sig,
        );

        let ppd_sig = Message::signal(PPD_UPOWER_PATH, PROPERTIES_IFACE, "PropertiesChanged")
            .arg(PPD_UPOWER_IFACE)
            .arg(Value::dict_sv(vec![(
                "ActiveProfile".to_string(),
                Value::String("performance".to_string()),
            )]))
            .arg(Value::string_array(Vec::new()));
        manager.handle_signal(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            &ppd_sig,
        );

        let snap = state.snapshot.lock().unwrap();
        assert!(snap.battery.is_present);
        assert_eq!(snap.battery.percentage, 72.0);
        assert_eq!(snap.battery.status, BatteryStatus::Discharging);
        assert!(snap.upower_root.synced);
        assert!(snap.upower_root.lid_is_present);
        assert!(snap.upower_root.lid_is_closed);
        assert!(snap.upower_root.on_battery);
        assert!(snap.power_profile.available);
        assert_eq!(snap.power_profile.active, "performance");
        assert!(!snap.power_profile.profiles.is_empty());
        assert!(take_calls(&mut dispatcher).is_empty());
    }

    #[test]
    fn lid_inhibit_drops_fd_if_disabled_while_in_flight() {
        let state = test_state(None);
        let mut manager = SystemModel::default();
        let mut dispatcher = Dispatcher::default();

        manager.handle_command(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemCommand::SetLidInhibit(true),
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("Inhibit"));

        // Disable before Inhibit reply returns.
        manager.handle_command(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemCommand::SetLidInhibit(false),
        );

        let (fd_inhibit, mut fd_peer) = UnixStream::pair().unwrap();
        fd_peer
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let reply = ReceivedMessage {
            msg: Message::method_return(1, None).arg(Value::UnixFd(0)),
            fds: vec![OwnedFd::from(fd_inhibit)],
        };
        manager.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemAction::LidInhibitReply(Ok(reply)),
        );

        assert!(manager.lid_inhibitor.is_none());
        let mut buf = [0u8; 8];
        // Peer immediately sees EOF because fd_inhibit was dropped on receipt.
        assert_eq!(fd_peer.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn datetime_queue_serializes_interactive_calls() {
        let state = test_state(None);
        let mut manager = SystemModel::default();
        let mut dispatcher = Dispatcher::default();

        manager.handle_command(
            &state,
            DbusMode::SettingsClient,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemCommand::SetNtp(true),
        );
        manager.handle_command(
            &state,
            DbusMode::SettingsClient,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemCommand::SetTimezone("Europe/Paris".to_string()),
        );

        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("SetNTP"));
        assert_eq!(calls[0].1, DBUS_INTERACTIVE_TIMEOUT);

        manager.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemAction::DateTimeOpReply {
                op: DateTimeOp::SetNtp(true),
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(1, None),
                    fds: Vec::new(),
                }),
            },
        );
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("GetAll"));

        let dt_reply = ReceivedMessage {
            msg: Message::method_return(2, None).arg(Value::dict_sv(vec![
                ("NTP".to_string(), Value::Boolean(true)),
                ("Timezone".to_string(), Value::String("UTC".to_string())),
            ])),
            fds: Vec::new(),
        };
        manager.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemAction::DateTimeGetAllReply {
                cmd_error: None,
                is_op_finish: true,
                result: Ok(dt_reply),
            },
        );

        // Now the queued SetTimezone call dispatches with interactive timeout.
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("SetTimezone"));
        assert_eq!(calls[0].1, DBUS_INTERACTIVE_TIMEOUT);
    }

    #[test]
    fn gaming_batteries_accumulator_handles_empty_and_out_of_order_replies() {
        let state = test_state(None);
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.gaming_batteries =
                vec![PeripheralBattery { model: "Stale".to_string(), percentage: 50 }];
        });
        let mut manager = SystemModel::default();
        let mut dispatcher = Dispatcher::default();

        manager.refresh_gaming_batteries(SYSTEM_CONN_ID, &mut dispatcher);
        let calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.member(), Some("EnumerateDevices"));
        let gen1 = manager.gaming_bat_gen;

        // Empty list clears existing gaming batteries atomically.
        manager.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemAction::UpowerEnumerateDevicesReply {
                gen: gen1,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(1, None)
                        .arg(Value::Array { elem_sig: "o".to_string(), items: Vec::new() }),
                    fds: Vec::new(),
                }),
            },
        );
        assert!(state.snapshot.lock().unwrap().gaming_batteries.is_empty());

        // Non-empty list aggregates replies out of order and updates snapshot once all complete.
        manager.refresh_gaming_batteries(SYSTEM_CONN_ID, &mut dispatcher);
        let _ = take_calls(&mut dispatcher);
        let gen2 = manager.gaming_bat_gen;
        let paths = Value::Array {
            elem_sig: "o".to_string(),
            items: vec![
                Value::ObjectPath("/org/freedesktop/UPower/devices/mouse_0".to_string()),
                Value::ObjectPath("/org/freedesktop/UPower/devices/bat_0".to_string()),
            ],
        };
        manager.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemAction::UpowerEnumerateDevicesReply {
                gen: gen2,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(2, None).arg(paths),
                    fds: Vec::new(),
                }),
            },
        );
        assert_eq!(take_calls(&mut dispatcher).len(), 2);

        // Second reply arrives first (not gaming input).
        manager.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemAction::UpowerDevicePropsReply {
                gen: gen2,
                idx: 1,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(3, None).arg(Value::dict_sv(vec![
                        ("Type".to_string(), Value::Uint32(2)),
                        ("IsPresent".to_string(), Value::Boolean(true)),
                        ("Model".to_string(), Value::String("Laptop Battery".to_string())),
                        ("Percentage".to_string(), Value::Double(90.0)),
                    ])),
                    fds: Vec::new(),
                }),
            },
        );
        assert!(state.snapshot.lock().unwrap().gaming_batteries.is_empty());

        // First reply arrives second -> atomic update.
        manager.handle_action(
            &state,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            SystemAction::UpowerDevicePropsReply {
                gen: gen2,
                idx: 0,
                result: Ok(ReceivedMessage {
                    msg: Message::method_return(4, None).arg(Value::dict_sv(vec![
                        ("Type".to_string(), Value::Uint32(UPOWER_DEVICE_TYPE_GAMING_INPUT)),
                        ("IsPresent".to_string(), Value::Boolean(true)),
                        ("Model".to_string(), Value::String("Pro Mouse".to_string())),
                        ("Percentage".to_string(), Value::Double(64.6)),
                    ])),
                    fds: Vec::new(),
                }),
            },
        );
        assert_eq!(
            state.snapshot.lock().unwrap().gaming_batteries,
            vec![PeripheralBattery { model: "Pro Mouse".to_string(), percentage: 65 }]
        );
    }

    #[test]
    fn ppd_performance_degraded_decodes_getall_and_properties_changed() {
        let reply = ReceivedMessage {
            msg: Message::method_return(1, None).arg(Value::dict_sv(vec![
                ("ActiveProfile".to_string(), Value::String("performance".to_string())),
                (
                    "PerformanceDegraded".to_string(),
                    Value::String("high-operating-temperature".to_string()),
                ),
            ])),
            fds: Vec::new(),
        };
        let parsed = parse_power_profile_props(&reply).expect("valid PPD props");
        assert_eq!(parsed.performance_degraded.as_deref(), Some("high-operating-temperature"));

        let empty_reply = ReceivedMessage {
            msg: Message::method_return(2, None).arg(Value::dict_sv(vec![
                ("ActiveProfile".to_string(), Value::String("balanced".to_string())),
                ("PerformanceDegraded".to_string(), Value::String("   ".to_string())),
            ])),
            fds: Vec::new(),
        };
        let parsed_empty = parse_power_profile_props(&empty_reply).expect("valid PPD props");
        assert_eq!(parsed_empty.performance_degraded, None);

        let state = test_state(None);
        let mut manager = SystemModel::default();
        let mut dispatcher = Dispatcher::default();

        let degraded_sig = Message::signal(PPD_UPOWER_PATH, PROPERTIES_IFACE, "PropertiesChanged")
            .arg(PPD_UPOWER_IFACE)
            .arg(Value::dict_sv(vec![(
                "PerformanceDegraded".to_string(),
                Value::String("high-operating-temperature".to_string()),
            )]))
            .arg(Value::string_array(Vec::new()));
        manager.handle_signal(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            &degraded_sig,
        );
        assert_eq!(
            state
                .snapshot
                .lock()
                .unwrap()
                .power_profile
                .performance_degraded
                .as_deref(),
            Some("high-operating-temperature")
        );

        let cleared_sig = Message::signal(PPD_UPOWER_PATH, PROPERTIES_IFACE, "PropertiesChanged")
            .arg(PPD_UPOWER_IFACE)
            .arg(Value::dict_sv(vec![(
                "PerformanceDegraded".to_string(),
                Value::String(String::new()),
            )]))
            .arg(Value::string_array(Vec::new()));
        manager.handle_signal(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            &cleared_sig,
        );
        assert_eq!(
            state
                .snapshot
                .lock()
                .unwrap()
                .power_profile
                .performance_degraded,
            None
        );

        let invalidated_sig =
            Message::signal(PPD_UPOWER_PATH, PROPERTIES_IFACE, "PropertiesChanged")
                .arg(PPD_UPOWER_IFACE)
                .arg(Value::dict_sv(Vec::new()))
                .arg(Value::string_array(vec!["PerformanceDegraded".to_string()]));
        manager.handle_signal(
            &state,
            DbusMode::Daemon,
            Some(SYSTEM_CONN_ID),
            &mut dispatcher,
            &invalidated_sig,
        );
        assert_eq!(take_calls(&mut dispatcher).len(), 1);
    }
}
