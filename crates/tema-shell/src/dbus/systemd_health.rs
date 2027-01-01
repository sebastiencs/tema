use std::{sync::Arc, time::Duration};

use {
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, MessageType, Value},
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{SessionState, DBUS_CALL_TIMEOUT, DBUS_INTERACTIVE_TIMEOUT},
        update_snapshot,
    },
    crate::systemd_health::{
        FailedSystemdUnit, SystemdHealthCommand, SystemdManagerState, SystemdScope,
    },
};

pub const SYSTEMD_DEST: &str = "org.freedesktop.systemd1";
pub const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
pub const SYSTEMD_MANAGER_IFACE: &str = "org.freedesktop.systemd1.Manager";
const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const MATCH_SYSTEMD_MANAGER_PROPS: &str =
    "type='signal',sender='org.freedesktop.systemd1',path='/org/freedesktop/systemd1',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.freedesktop.systemd1.Manager'";

#[derive(Debug)]
pub(super) enum SystemdHealthAction {
    Start,
    Command(SystemdHealthCommand),
    Signal { scope: SystemdScope, msg: Arc<Message> },
    Disconnected(SystemdScope),
    SubscribeReply { scope: SystemdScope, result: CallResult },
    MatchReply { scope: SystemdScope, result: CallResult },
    SystemStateReply { scope: SystemdScope, result: CallResult },
    FailedUnitsReply { scope: SystemdScope, result: CallResult },
    CommandReply { scope: SystemdScope, op: &'static str, result: CallResult },
    Stop,
}

impl ModelAction for SystemdHealthAction {}

#[derive(Default)]
pub(super) struct SystemdHealthModel {
    stopped: bool,
    system_in_flight: u8,
    system_pending_refresh: bool,
    user_in_flight: u8,
    user_pending_refresh: bool,
}

impl SystemdHealthModel {
    fn in_flight_mut(&mut self, scope: SystemdScope) -> &mut u8 {
        match scope {
            SystemdScope::System => &mut self.system_in_flight,
            SystemdScope::User => &mut self.user_in_flight,
        }
    }

    fn pending_refresh_mut(&mut self, scope: SystemdScope) -> &mut bool {
        match scope {
            SystemdScope::System => &mut self.system_pending_refresh,
            SystemdScope::User => &mut self.user_pending_refresh,
        }
    }

    fn refresh_scope(
        &mut self,
        scope: SystemdScope,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        if *self.in_flight_mut(scope) > 0 {
            *self.pending_refresh_mut(scope) = true;
            return;
        }
        *self.in_flight_mut(scope) = 2;
        *self.pending_refresh_mut(scope) = false;

        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: Message::property_get(
                    SYSTEMD_DEST,
                    SYSTEMD_PATH,
                    SYSTEMD_MANAGER_IFACE,
                    "SystemState",
                ),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<Self>(move |result| {
                    SystemdHealthAction::SystemStateReply { scope, result }
                }),
            },
        );
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: Message::method_call(
                    SYSTEMD_DEST,
                    SYSTEMD_PATH,
                    SYSTEMD_MANAGER_IFACE,
                    "ListUnitsFiltered",
                )
                .arg(Value::string_array(vec!["failed".to_string()])),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<Self>(move |result| {
                    SystemdHealthAction::FailedUnitsReply { scope, result }
                }),
            },
        );
    }

    fn maybe_run_pending_refresh(
        &mut self,
        scope: SystemdScope,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        if *self.in_flight_mut(scope) == 0 && *self.pending_refresh_mut(scope) {
            if let Some(conn_id) = conn_for_scope(state, scope) {
                self.refresh_scope(scope, conn_id, dispatcher);
            }
        }
    }

    fn dispatch_unit_call(
        &self,
        conn_id: DbusConnectionId<SessionState>,
        scope: SystemdScope,
        op: &'static str,
        msg: Message,
        timeout: Duration,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout,
                dispatch_to: Redispatcher::to::<Self>(move |result| {
                    SystemdHealthAction::CommandReply { scope, op, result }
                }),
            },
        );
    }
}

impl Model for SystemdHealthModel {
    type State = SessionState;
    type Action = SystemdHealthAction;
    const START: Option<Self::Action> = Some(SystemdHealthAction::Start);
    const STOP: Option<Self::Action> = Some(SystemdHealthAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            SystemdHealthAction::Start => {
                if self.stopped {
                    return Ok(());
                }
                for scope in [SystemdScope::System, SystemdScope::User] {
                    let Some(conn_id) = conn_for_scope(state, scope) else {
                        continue;
                    };
                    dispatcher.dispatch_to(
                        conn_id,
                        DbusAction::Call {
                            msg: Message::method_call(
                                SYSTEMD_DEST,
                                SYSTEMD_PATH,
                                SYSTEMD_MANAGER_IFACE,
                                "Subscribe",
                            ),
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<Self>(move |result| {
                                SystemdHealthAction::SubscribeReply { scope, result }
                            }),
                        },
                    );
                    dispatcher.dispatch_to(
                        conn_id,
                        DbusAction::Call {
                            msg: bus::add_match(MATCH_SYSTEMD_MANAGER_PROPS),
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<Self>(move |result| {
                                SystemdHealthAction::MatchReply { scope, result }
                            }),
                        },
                    );
                    self.refresh_scope(scope, conn_id, dispatcher);
                }
            }
            SystemdHealthAction::Signal { scope, msg } => {
                if self.stopped {
                    return Ok(());
                }
                if is_relevant_systemd_props_signal(&msg) {
                    if let Some(conn_id) = conn_for_scope(state, scope) {
                        self.refresh_scope(scope, conn_id, dispatcher);
                    }
                }
            }
            SystemdHealthAction::SubscribeReply { scope, result } => {
                if let Err(err) = result {
                    log::debug!("systemd1 ({}) Subscribe failed: {err}", scope.label());
                }
            }
            SystemdHealthAction::MatchReply { scope, result } => {
                if let Err(err) = result {
                    log::debug!("systemd1 ({}) AddMatch failed: {err}", scope.label());
                }
            }
            SystemdHealthAction::SystemStateReply { scope, result } => {
                let in_flight = self.in_flight_mut(scope);
                *in_flight = in_flight.saturating_sub(1);

                if self.stopped || conn_for_scope(state, scope).is_none() {
                    return Ok(());
                }

                match result {
                    Ok(reply) => {
                        if let Some(raw) = extract_variant_str(&reply.msg) {
                            let parsed = SystemdManagerState::parse(raw);
                            update_snapshot(
                                &state.snapshot,
                                state.wakeup_write_fd.as_deref(),
                                |snap| {
                                    let current = match scope {
                                        SystemdScope::System => snap.systemd_health.system_state,
                                        SystemdScope::User => snap.systemd_health.user_state,
                                    };
                                    if current == parsed {
                                        return false;
                                    }
                                    let health = snap.systemd_health_mut();
                                    match scope {
                                        SystemdScope::System => health.system_state = parsed,
                                        SystemdScope::User => health.user_state = parsed,
                                    }
                                    true
                                },
                            );
                        } else {
                            log::debug!(
                                "systemd1 ({}) Get(SystemState) returned unexpected body",
                                scope.label()
                            );
                        }
                    }
                    Err(err) => {
                        log::debug!("systemd1 ({}) Get(SystemState) failed: {err}", scope.label());
                    }
                }

                self.maybe_run_pending_refresh(scope, state, dispatcher);
            }
            SystemdHealthAction::FailedUnitsReply { scope, result } => {
                let in_flight = self.in_flight_mut(scope);
                *in_flight = in_flight.saturating_sub(1);

                if self.stopped || conn_for_scope(state, scope).is_none() {
                    return Ok(());
                }

                match result {
                    Ok(reply) => match decode_failed_units_reply(scope, &reply.msg) {
                        Ok(units) => {
                            update_snapshot(
                                &state.snapshot,
                                state.wakeup_write_fd.as_deref(),
                                |snap| {
                                    let mut next = (*snap.systemd_health).clone();
                                    next.failed_units.retain(|u| u.scope != scope);
                                    next.failed_units.extend(units);
                                    next.failed_units.sort_by(|a, b| {
                                        a.scope.cmp(&b.scope).then_with(|| a.name.cmp(&b.name))
                                    });
                                    match scope {
                                        SystemdScope::System => {
                                            next.system_initialized = true;
                                        }
                                        SystemdScope::User => {
                                            next.user_initialized = true;
                                        }
                                    }
                                    if *snap.systemd_health != next {
                                        snap.systemd_health = Arc::new(next);
                                        true
                                    } else {
                                        false
                                    }
                                },
                            );
                        }
                        Err(err) => {
                            log::debug!(
                                "systemd1 ({}) ListUnitsFiltered decode failed: {err}",
                                scope.label()
                            );
                        }
                    },
                    Err(err) => {
                        log::debug!("systemd1 ({}) ListUnitsFiltered failed: {err}", scope.label());
                    }
                }

                self.maybe_run_pending_refresh(scope, state, dispatcher);
            }
            SystemdHealthAction::CommandReply { scope, op, result } => {
                if let Err(err) = result {
                    log::warn!("systemd1 ({}) {op} failed: {err}", scope.label());
                }
                if !self.stopped {
                    if let Some(conn_id) = conn_for_scope(state, scope) {
                        self.refresh_scope(scope, conn_id, dispatcher);
                    }
                }
            }
            SystemdHealthAction::Command(cmd) => {
                if self.stopped {
                    return Ok(());
                }
                match cmd {
                    SystemdHealthCommand::RestartUnit { scope, unit } => {
                        if let Some(conn_id) = conn_for_scope(state, scope) {
                            let (msg, timeout) = build_restart_unit_call(scope, &unit);
                            self.dispatch_unit_call(
                                conn_id,
                                scope,
                                "RestartUnit",
                                msg,
                                timeout,
                                dispatcher,
                            );
                        }
                    }
                    SystemdHealthCommand::ResetFailedUnit { scope, unit } => {
                        if let Some(conn_id) = conn_for_scope(state, scope) {
                            let (msg, timeout) = build_reset_failed_unit_call(scope, &unit);
                            self.dispatch_unit_call(
                                conn_id,
                                scope,
                                "ResetFailedUnit",
                                msg,
                                timeout,
                                dispatcher,
                            );
                        }
                    }
                    SystemdHealthCommand::ResetAllFailed => {
                        let (sys_failed, user_failed) = state
                            .snapshot
                            .lock()
                            .map(|s| {
                                (
                                    s.systemd_health.failed_count_for(SystemdScope::System) > 0,
                                    s.systemd_health.failed_count_for(SystemdScope::User) > 0,
                                )
                            })
                            .unwrap_or_else(|poisoned| {
                                let s = poisoned.into_inner();
                                (
                                    s.systemd_health.failed_count_for(SystemdScope::System) > 0,
                                    s.systemd_health.failed_count_for(SystemdScope::User) > 0,
                                )
                            });
                        for (scope, has_failed) in
                            [(SystemdScope::System, sys_failed), (SystemdScope::User, user_failed)]
                        {
                            if !has_failed {
                                continue;
                            }
                            if let Some(conn_id) = conn_for_scope(state, scope) {
                                let (msg, timeout) = build_reset_all_failed_call(scope);
                                self.dispatch_unit_call(
                                    conn_id,
                                    scope,
                                    "ResetFailed",
                                    msg,
                                    timeout,
                                    dispatcher,
                                );
                            }
                        }
                    }
                    SystemdHealthCommand::Refresh => {
                        for scope in [SystemdScope::System, SystemdScope::User] {
                            if let Some(conn_id) = conn_for_scope(state, scope) {
                                self.refresh_scope(scope, conn_id, dispatcher);
                            }
                        }
                    }
                }
            }
            SystemdHealthAction::Disconnected(scope) => {
                *self.in_flight_mut(scope) = 0;
                *self.pending_refresh_mut(scope) = false;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let mut next = (*snap.systemd_health).clone();
                    match scope {
                        SystemdScope::System => {
                            next.system_state = SystemdManagerState::Unknown;
                            next.system_initialized = false;
                        }
                        SystemdScope::User => {
                            next.user_state = SystemdManagerState::Unknown;
                            next.user_initialized = false;
                        }
                    }
                    next.failed_units.retain(|u| u.scope != scope);
                    if *snap.systemd_health != next {
                        snap.systemd_health = Arc::new(next);
                        true
                    } else {
                        false
                    }
                });
            }
            SystemdHealthAction::Stop => {
                self.stopped = true;
            }
        }
        Ok(())
    }
}

fn conn_for_scope(
    state: &SessionState,
    scope: SystemdScope,
) -> Option<DbusConnectionId<SessionState>> {
    match scope {
        SystemdScope::System => state.system_conn_id(),
        SystemdScope::User => state.session_conn_id(),
    }
}

fn extract_variant_str(msg: &Message) -> Option<&str> {
    let [first] = msg.body() else {
        return None;
    };
    let mut val = first;
    while let Value::Variant(inner) = val {
        val = inner.as_ref();
    }
    match val {
        Value::String(s) => Some(s.as_str()),
        _ => None,
    }
}

pub(super) fn is_relevant_systemd_props_signal(msg: &Message) -> bool {
    if msg.kind != MessageType::Signal
        || msg.interface() != Some(DBUS_PROPS_IFACE)
        || msg.member() != Some("PropertiesChanged")
        || msg.path() != Some(SYSTEMD_PATH)
    {
        return false;
    }
    let [Value::String(iface_name), Value::Array { elem_sig: changed_sig, items: changed_items }, Value::Array { elem_sig: inv_sig, items: inv_items }] =
        msg.body()
    else {
        return false;
    };
    if iface_name != SYSTEMD_MANAGER_IFACE || changed_sig != "{sv}" || inv_sig != "s" {
        return false;
    }
    let changed_match = changed_items.iter().any(|item| {
        matches!(
            item,
            Value::DictEntry(k, _)
                if matches!(k.as_ref(), Value::String(prop) if prop == "SystemState" || prop == "NFailedUnits")
        )
    });
    if changed_match {
        return true;
    }
    inv_items.iter().any(|item| {
        matches!(item, Value::String(prop) if prop == "SystemState" || prop == "NFailedUnits")
    })
}

pub(super) fn decode_failed_units_reply(
    scope: SystemdScope,
    msg: &Message,
) -> Result<Vec<FailedSystemdUnit>, String> {
    let [Value::Array { elem_sig, items }] = msg.body() else {
        return Err("expected single array body argument a(ssssssouso)".to_string());
    };
    if elem_sig != "(ssssssouso)" {
        return Err(format!("expected array element signature (ssssssouso), got {elem_sig}"));
    }
    let mut units = Vec::new();
    for item in items {
        let Value::Struct(fields) = item else {
            continue;
        };
        let (
            Some(Value::String(name)),
            Some(Value::String(description)),
            Some(Value::String(sub_state)),
        ) = (fields.first(), fields.get(1), fields.get(4))
        else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        units.push(FailedSystemdUnit {
            scope,
            name: name.clone(),
            description: description.clone(),
            sub_state: sub_state.clone(),
        });
    }
    units.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(units)
}

fn finish_unit_call(scope: SystemdScope, msg: Message) -> (Message, Duration) {
    match scope {
        SystemdScope::System => (msg.allow_interactive_auth(), DBUS_INTERACTIVE_TIMEOUT),
        SystemdScope::User => (msg, DBUS_CALL_TIMEOUT),
    }
}

pub(super) fn build_restart_unit_call(scope: SystemdScope, unit: &str) -> (Message, Duration) {
    let msg =
        Message::method_call(SYSTEMD_DEST, SYSTEMD_PATH, SYSTEMD_MANAGER_IFACE, "RestartUnit")
            .arg(unit)
            .arg("replace");
    finish_unit_call(scope, msg)
}

pub(super) fn build_reset_failed_unit_call(scope: SystemdScope, unit: &str) -> (Message, Duration) {
    let msg =
        Message::method_call(SYSTEMD_DEST, SYSTEMD_PATH, SYSTEMD_MANAGER_IFACE, "ResetFailedUnit")
            .arg(unit);
    finish_unit_call(scope, msg)
}

pub(super) fn build_reset_all_failed_call(scope: SystemdScope) -> (Message, Duration) {
    let msg =
        Message::method_call(SYSTEMD_DEST, SYSTEMD_PATH, SYSTEMD_MANAGER_IFACE, "ResetFailed");
    finish_unit_call(scope, msg)
}

#[cfg(test)]
mod tests {
    use tema_dbus::{
        wire::{FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, FLAG_NO_REPLY_EXPECTED},
        ReceivedMessage,
    };

    use {
        super::*,
        crate::dbus::{create_wakeup_pipe, new_shared_snapshot, DbusRuntime, DbusSnapshot},
    };

    fn unit_struct(name: &str, desc: &str, sub_state: &str) -> Value {
        Value::Struct(vec![
            Value::String(name.to_string()),
            Value::String(desc.to_string()),
            Value::String("loaded".to_string()),
            Value::String("failed".to_string()),
            Value::String(sub_state.to_string()),
            Value::String(String::new()),
            Value::ObjectPath("/org/freedesktop/systemd1/unit/test".to_string()),
            Value::Uint32(0),
            Value::String(String::new()),
            Value::ObjectPath("/".to_string()),
        ])
    }

    #[test]
    fn decode_failed_units_reply_parses_and_sorts_entries() {
        let valid_msg = Message::method_return(1, None).arg(Value::Array {
            elem_sig: "(ssssssouso)".to_string(),
            items: vec![
                unit_struct("zeta.service", "Zeta service", "failed"),
                Value::Struct(vec![Value::String("short".to_string())]),
                Value::String("not-a-struct".to_string()),
                unit_struct("", "Empty name", "failed"),
                unit_struct("alpha.service", "Alpha service", "start-limit-hit"),
            ],
        });

        let parsed = decode_failed_units_reply(SystemdScope::System, &valid_msg).unwrap();
        assert_eq!(
            parsed,
            vec![
                FailedSystemdUnit {
                    scope: SystemdScope::System,
                    name: "alpha.service".to_string(),
                    description: "Alpha service".to_string(),
                    sub_state: "start-limit-hit".to_string(),
                },
                FailedSystemdUnit {
                    scope: SystemdScope::System,
                    name: "zeta.service".to_string(),
                    description: "Zeta service".to_string(),
                    sub_state: "failed".to_string(),
                },
            ]
        );

        let empty_msg = Message::method_return(2, None)
            .arg(Value::Array { elem_sig: "(ssssssouso)".to_string(), items: Vec::new() });
        assert!(decode_failed_units_reply(SystemdScope::User, &empty_msg)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn is_relevant_systemd_props_signal_filters_manager_state_and_failed_count() {
        let make_props_sig =
            |path: &str, iface_name: &str, changed: Vec<(&str, Value)>, invalidated: Vec<&str>| {
                Message::signal(path, DBUS_PROPS_IFACE, "PropertiesChanged")
                    .arg(iface_name)
                    .arg(Value::dict_sv(
                        changed
                            .into_iter()
                            .map(|(k, v)| (k.to_string(), v))
                            .collect(),
                    ))
                    .arg(Value::string_array(invalidated.into_iter().map(str::to_string).collect()))
            };

        assert!(is_relevant_systemd_props_signal(&make_props_sig(
            SYSTEMD_PATH,
            SYSTEMD_MANAGER_IFACE,
            vec![("SystemState", Value::String("degraded".to_string()))],
            vec![],
        )));
        assert!(is_relevant_systemd_props_signal(&make_props_sig(
            SYSTEMD_PATH,
            SYSTEMD_MANAGER_IFACE,
            vec![("NFailedUnits", Value::Uint32(2))],
            vec![],
        )));
        assert!(is_relevant_systemd_props_signal(&make_props_sig(
            SYSTEMD_PATH,
            SYSTEMD_MANAGER_IFACE,
            vec![],
            vec!["SystemState"],
        )));
        assert!(is_relevant_systemd_props_signal(&make_props_sig(
            SYSTEMD_PATH,
            SYSTEMD_MANAGER_IFACE,
            vec![],
            vec!["NFailedUnits"],
        )));

        // Unrelated property on Manager
        assert!(!is_relevant_systemd_props_signal(&make_props_sig(
            SYSTEMD_PATH,
            SYSTEMD_MANAGER_IFACE,
            vec![("Progress", Value::Double(0.5))],
            vec![],
        )));
        // Wrong interface arg0
        assert!(!is_relevant_systemd_props_signal(&make_props_sig(
            SYSTEMD_PATH,
            "org.freedesktop.systemd1.Unit",
            vec![("SystemState", Value::String("degraded".to_string()))],
            vec![],
        )));
        // Wrong object path
        assert!(!is_relevant_systemd_props_signal(&make_props_sig(
            "/org/freedesktop/systemd1/unit/foo_2eservice",
            SYSTEMD_MANAGER_IFACE,
            vec![("SystemState", Value::String("degraded".to_string()))],
            vec![],
        )));
    }

    #[test]
    fn restart_and_reset_on_system_scope_set_allow_interactive_auth() {
        let (sys_restart, sys_restart_timeout) =
            build_restart_unit_call(SystemdScope::System, "foo.service");
        assert_eq!(sys_restart.member.as_deref(), Some("RestartUnit"));
        assert_eq!(
            sys_restart.body(),
            &[Value::String("foo.service".to_string()), Value::String("replace".to_string())]
        );
        assert_ne!(sys_restart.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        assert_eq!(sys_restart.flags & FLAG_NO_REPLY_EXPECTED, 0);
        assert_eq!(sys_restart_timeout, DBUS_INTERACTIVE_TIMEOUT);

        let (user_restart, user_restart_timeout) =
            build_restart_unit_call(SystemdScope::User, "bar.service");
        assert_eq!(user_restart.member.as_deref(), Some("RestartUnit"));
        assert_eq!(user_restart.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        assert_eq!(user_restart_timeout, DBUS_CALL_TIMEOUT);

        let (sys_reset_unit, sys_reset_unit_timeout) =
            build_reset_failed_unit_call(SystemdScope::System, "foo.service");
        assert_eq!(sys_reset_unit.member.as_deref(), Some("ResetFailedUnit"));
        assert_eq!(sys_reset_unit.body(), &[Value::String("foo.service".to_string())]);
        assert_ne!(sys_reset_unit.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        assert_eq!(sys_reset_unit_timeout, DBUS_INTERACTIVE_TIMEOUT);

        let (user_reset_unit, user_reset_unit_timeout) =
            build_reset_failed_unit_call(SystemdScope::User, "bar.service");
        assert_eq!(user_reset_unit.member.as_deref(), Some("ResetFailedUnit"));
        assert_eq!(user_reset_unit.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        assert_eq!(user_reset_unit_timeout, DBUS_CALL_TIMEOUT);

        let (sys_reset_all, sys_reset_all_timeout) =
            build_reset_all_failed_call(SystemdScope::System);
        assert_eq!(sys_reset_all.member.as_deref(), Some("ResetFailed"));
        assert!(sys_reset_all.body().is_empty());
        assert_ne!(sys_reset_all.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        assert_eq!(sys_reset_all_timeout, DBUS_INTERACTIVE_TIMEOUT);

        let (user_reset_all, user_reset_all_timeout) =
            build_reset_all_failed_call(SystemdScope::User);
        assert_eq!(user_reset_all.member.as_deref(), Some("ResetFailed"));
        assert!(user_reset_all.body().is_empty());
        assert_eq!(user_reset_all.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, 0);
        assert_eq!(user_reset_all_timeout, DBUS_CALL_TIMEOUT);
    }

    #[test]
    fn failed_units_reply_wakes_on_initial_empty_and_system_state_does_not_seed_early() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_arc = Arc::new(write_fd);
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        let mut state =
            SessionState::new_for_test(Arc::clone(&snapshot), Some(Arc::clone(&write_arc)));
        state.system_connected = true;
        state.session_connected = true;

        let runtime_stub = DbusRuntime::new_wakeup_stub_for_test(
            Arc::clone(&snapshot),
            read_fd,
            Arc::downgrade(&write_arc),
        );

        let mut model = SystemdHealthModel::default();
        let mut dispatcher = Dispatcher::default();

        // SystemStateReply updates system_state and wakes UI, without setting system_initialized.
        model
            .process(
                &mut state,
                SystemdHealthAction::SystemStateReply {
                    scope: SystemdScope::System,
                    result: Ok(ReceivedMessage {
                        msg: Message::method_return(1, None)
                            .arg(Value::Variant(Box::new(Value::String("running".to_string())))),
                        fds: Vec::new(),
                    }),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(runtime_stub.drain_wakeup());
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.systemd_health.system_state, SystemdManagerState::Running);
            assert!(!snap.systemd_health.system_initialized);
        }

        // Empty FailedUnitsReply flips system_initialized to true and wakes UI so tracker seeds.
        model
            .process(
                &mut state,
                SystemdHealthAction::FailedUnitsReply {
                    scope: SystemdScope::System,
                    result: Ok(ReceivedMessage {
                        msg: Message::method_return(2, None).arg(Value::Array {
                            elem_sig: "(ssssssouso)".to_string(),
                            items: Vec::new(),
                        }),
                        fds: Vec::new(),
                    }),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(runtime_stub.drain_wakeup());
        assert!(snapshot.lock().unwrap().systemd_health.system_initialized);

        // User FailedUnitsReply adds user unit without clearing system state; Disconnected(User) resets only User.
        model
            .process(
                &mut state,
                SystemdHealthAction::FailedUnitsReply {
                    scope: SystemdScope::User,
                    result: Ok(ReceivedMessage {
                        msg: Message::method_return(3, None).arg(Value::Array {
                            elem_sig: "(ssssssouso)".to_string(),
                            items: vec![unit_struct("u.service", "User unit", "failed")],
                        }),
                        fds: Vec::new(),
                    }),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(runtime_stub.drain_wakeup());
        assert_eq!(snapshot.lock().unwrap().systemd_health.failed_units.len(), 1);

        model
            .process(
                &mut state,
                SystemdHealthAction::Disconnected(SystemdScope::User),
                &mut dispatcher,
            )
            .unwrap();
        assert!(runtime_stub.drain_wakeup());
        let snap = snapshot.lock().unwrap();
        assert!(snap.systemd_health.system_initialized);
        assert!(!snap.systemd_health.user_initialized);
        assert!(snap.systemd_health.failed_units.is_empty());
    }
}
