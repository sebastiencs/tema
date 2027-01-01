use std::{collections::HashMap, time::Instant};

use {
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction},
        server::{CallContext, CallOutcome, InterfaceHandler, SignalEmitter, ERR_INVALID_ARGS},
        wire::Value,
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{log_request_name_reply, SessionState, DBUS_CALL_TIMEOUT},
        update_snapshot,
    },
    crate::notifications::{
        extract_hints, parse_action_pairs, NotificationCommand, CLOSE_REASON_CLOSED,
        CLOSE_REASON_DISMISSED,
    },
};

const NOTIFICATIONS_IFACE: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

const NOTIFICATIONS_INTROSPECTION_XML: &str = "\
    <method name=\"GetCapabilities\">\n\
      <arg type=\"as\" name=\"capabilities\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"GetServerInformation\">\n\
      <arg type=\"s\" name=\"name\" direction=\"out\"/>\n\
      <arg type=\"s\" name=\"vendor\" direction=\"out\"/>\n\
      <arg type=\"s\" name=\"version\" direction=\"out\"/>\n\
      <arg type=\"s\" name=\"spec_version\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"Notify\">\n\
      <arg type=\"s\" name=\"app_name\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"replaces_id\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_icon\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"summary\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"body\" direction=\"in\"/>\n\
      <arg type=\"as\" name=\"actions\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"hints\" direction=\"in\"/>\n\
      <arg type=\"i\" name=\"expire_timeout\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"id\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"CloseNotification\">\n\
      <arg type=\"u\" name=\"id\" direction=\"in\"/>\n\
    </method>\n\
    <signal name=\"NotificationClosed\">\n\
      <arg type=\"u\" name=\"id\"/>\n\
      <arg type=\"u\" name=\"reason\"/>\n\
    </signal>\n\
    <signal name=\"ActionInvoked\">\n\
      <arg type=\"u\" name=\"id\"/>\n\
      <arg type=\"s\" name=\"action_key\"/>\n\
    </signal>";

pub(super) struct NotificationsHandler;

fn invalid_args(message: impl Into<String>) -> CallOutcome {
    CallOutcome::Error { name: ERR_INVALID_ARGS.to_owned(), message: message.into() }
}

fn decode_actions(val: Value) -> Option<Vec<String>> {
    let Value::Array { elem_sig, items } = val else {
        return None;
    };
    if elem_sig != "s" {
        return None;
    }
    items
        .into_iter()
        .map(|item| match item {
            Value::String(s) => Some(s),
            _ => None,
        })
        .collect()
}

fn decode_hints(val: Value) -> Option<HashMap<String, Value>> {
    let Value::Array { elem_sig, items } = val else {
        return None;
    };
    if elem_sig != "{sv}" {
        return None;
    }
    let mut hints = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = *key else {
            return None;
        };
        let v = match *val {
            Value::Variant(inner) => *inner,
            other => other,
        };
        hints.insert(k, v);
    }
    Some(hints)
}

impl InterfaceHandler<SessionState> for NotificationsHandler {
    fn introspection_xml(&self) -> Option<&str> {
        Some(NOTIFICATIONS_INTROSPECTION_XML)
    }

    fn call(
        &mut self,
        state: &mut SessionState,
        ctx: &mut CallContext<'_, SessionState>,
        member: &str,
        args: Vec<Value>,
        _fds: Vec<std::os::fd::OwnedFd>,
    ) -> CallOutcome {
        match member {
            "GetCapabilities" => {
                if !args.is_empty() {
                    return invalid_args("GetCapabilities expects no arguments");
                }
                CallOutcome::Reply(vec![Value::string_array(vec![
                    "body".into(),
                    "actions".into(),
                    "icon-static".into(),
                    "persistence".into(),
                ])])
            }
            "GetServerInformation" => {
                if !args.is_empty() {
                    return invalid_args("GetServerInformation expects no arguments");
                }
                CallOutcome::Reply(vec![
                    Value::String("tema-shell".into()),
                    Value::String("tema".into()),
                    Value::String("0.1.0".into()),
                    Value::String("1.2".into()),
                ])
            }
            "Notify" => {
                let Ok(
                    [app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout],
                ): Result<[Value; 8], _> = args.try_into()
                else {
                    return invalid_args("Notify expects (s, u, s, s, s, as, a{sv}, i)");
                };
                let (
                    Value::String(app_name),
                    Value::Uint32(replaces_id),
                    Value::String(app_icon),
                    Value::String(summary),
                    Value::String(body),
                    Some(actions),
                    Some(hints),
                    Value::Int32(expire_timeout),
                ) = (
                    app_name,
                    replaces_id,
                    app_icon,
                    summary,
                    body,
                    decode_actions(actions),
                    decode_hints(hints),
                    expire_timeout,
                )
                else {
                    return invalid_args("Notify expects (s, u, s, s, s, as, a{sv}, i)");
                };

                let (urgency, resident, suppress_sound, icon_rgba) =
                    extract_hints(&hints, &app_icon);
                let parsed_actions = parse_action_pairs(&actions);
                let now = Instant::now();
                let mut assigned_id = 0;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    assigned_id = snap.notifications_mut().push_or_replace_with_sound(
                        replaces_id,
                        app_name,
                        summary,
                        body,
                        urgency,
                        resident,
                        parsed_actions,
                        icon_rgba,
                        expire_timeout,
                        suppress_sound,
                        now,
                    );
                    true
                });
                CallOutcome::Reply(vec![Value::Uint32(assigned_id)])
            }
            "CloseNotification" => {
                let Ok([Value::Uint32(id)]) = <[Value; 1]>::try_from(args) else {
                    return invalid_args("CloseNotification expects (uint32 id)");
                };
                let mut removed = false;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if !snap
                        .notifications
                        .active
                        .iter()
                        .any(|n| n.id == id && !n.internal)
                    {
                        return false;
                    }
                    removed = snap.notifications_mut().dismiss_external(id);
                    removed
                });
                if removed {
                    ctx.signal_emitter().emit(
                        ctx.dispatcher(),
                        NOTIFICATIONS_PATH,
                        NOTIFICATIONS_IFACE,
                        "NotificationClosed",
                        vec![Value::Uint32(id), Value::Uint32(CLOSE_REASON_CLOSED)],
                    );
                }
                CallOutcome::Reply(Vec::new())
            }
            _ => CallOutcome::UnknownMethod,
        }
    }
}

#[derive(Default)]
pub(super) struct NotificationsModel;

#[derive(Debug)]
pub(super) enum NotificationsAction {
    Start,
    Command(NotificationCommand),
    RequestNameReply(CallResult),
    Stop,
}

impl ModelAction for NotificationsAction {}

impl Model for NotificationsModel {
    type State = SessionState;
    type Action = NotificationsAction;
    const START: Option<Self::Action> = Some(NotificationsAction::Start);
    const STOP: Option<Self::Action> = Some(NotificationsAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            NotificationsAction::Start => {
                if let Some(conn_id) = state.session_conn_id() {
                    state.with_session_server(|srv| {
                        srv.at(NOTIFICATIONS_PATH, NOTIFICATIONS_IFACE, NotificationsHandler);
                    });
                    dispatcher.dispatch_to(
                        conn_id,
                        DbusAction::Call {
                            msg: bus::request_name(
                                NOTIFICATIONS_IFACE,
                                bus::NAME_FLAG_ALLOW_REPLACEMENT | bus::NAME_FLAG_DO_NOT_QUEUE,
                            ),
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<NotificationsModel>(
                                NotificationsAction::RequestNameReply,
                            ),
                        },
                    );
                }
            }
            NotificationsAction::Command(cmd) => {
                handle_notification_command(state, state.session_signal_emitter(), dispatcher, cmd);
            }
            NotificationsAction::RequestNameReply(result) => {
                log_request_name_reply(NOTIFICATIONS_IFACE, result);
            }
            NotificationsAction::Stop => {}
        }
        Ok(())
    }
}

fn emit_notification_closed(
    emitter: Option<SignalEmitter<SessionState>>,
    dispatcher: &mut Dispatcher<SessionState>,
    id: u32,
    reason: u32,
) {
    if let Some(emitter) = emitter {
        emitter.emit(
            dispatcher,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS_IFACE,
            "NotificationClosed",
            vec![Value::Uint32(id), Value::Uint32(reason)],
        );
    }
}

fn emit_action_invoked(
    emitter: Option<SignalEmitter<SessionState>>,
    dispatcher: &mut Dispatcher<SessionState>,
    id: u32,
    action_key: &str,
) {
    if let Some(emitter) = emitter {
        emitter.emit(
            dispatcher,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS_IFACE,
            "ActionInvoked",
            vec![Value::Uint32(id), Value::String(action_key.to_owned())],
        );
    }
}

pub(super) fn handle_notification_command(
    state: &SessionState,
    emitter: Option<SignalEmitter<SessionState>>,
    dispatcher: &mut Dispatcher<SessionState>,
    cmd: NotificationCommand,
) {
    let snapshot = &state.snapshot;
    let wakeup_write_fd = state.wakeup_write_fd.as_deref();
    match cmd {
        NotificationCommand::Dismiss { id, reason } => {
            let mut removed = false;
            let mut was_internal = false;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if !snap.notifications.active.iter().any(|n| n.id == id) {
                    return false;
                }
                was_internal = snap.notifications.is_internal(id);
                removed = snap.notifications_mut().dismiss(id);
                removed
            });
            if removed && !was_internal {
                emit_notification_closed(emitter, dispatcher, id, reason);
            }
        }
        NotificationCommand::EmitClosed { id, reason } => {
            emit_notification_closed(emitter, dispatcher, id, reason);
        }
        NotificationCommand::InvokeAction { id, action_key } => {
            let mut matched = false;
            let mut should_dismiss = false;
            let mut was_internal = false;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                was_internal = snap.notifications.is_internal(id);
                if let Some(notif) = snap.notifications.active.iter().find(|n| n.id == id) {
                    matched = true;
                    should_dismiss = !notif.resident;
                }
                if should_dismiss {
                    snap.notifications_mut().dismiss(id)
                } else {
                    false
                }
            });
            if matched && !was_internal {
                emit_action_invoked(emitter, dispatcher, id, &action_key);
            }
            if should_dismiss && !was_internal {
                emit_notification_closed(emitter, dispatcher, id, CLOSE_REASON_DISMISSED);
            }
        }
        NotificationCommand::SetDnd(dnd) => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let (changed, pruned) = snap.notifications_mut().set_dnd(dnd);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(emitter, dispatcher, id, CLOSE_REASON_CLOSED);
            }
        }
        NotificationCommand::ToggleDnd => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let next_dnd = !snap.notifications.dnd;
                let (changed, pruned) = snap.notifications_mut().set_dnd(next_dnd);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(emitter, dispatcher, id, CLOSE_REASON_CLOSED);
            }
        }
        NotificationCommand::ClearHistory => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.notifications.history.is_empty() {
                    false
                } else {
                    snap.notifications_mut().history.clear();
                    true
                }
            });
        }
        NotificationCommand::SetPolicy(policy) => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let (changed, pruned) = snap.notifications_mut().set_policy(policy);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(emitter, dispatcher, id, CLOSE_REASON_CLOSED);
            }
        }
        NotificationCommand::SetFullscreen(fullscreen) => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let (changed, pruned) = snap.notifications_mut().set_fullscreen(fullscreen);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(emitter, dispatcher, id, CLOSE_REASON_CLOSED);
            }
        }
        NotificationCommand::SendTest => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.notifications_mut().push_test(Instant::now());
                true
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Read, sync::Arc};

    use tema_dbus::{
        connection::DbusConnectionId,
        server::{ObjectServer, ERR_UNKNOWN_METHOD},
        wire::{Message, MessageType},
        ReceivedMessage,
    };

    use {
        super::*,
        crate::{
            dbus::{
                create_wakeup_pipe, new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot,
            },
            notifications::{InternalNotificationSpec, NotificationAction, Urgency},
        },
    };

    fn received_call(serial: u32, member: &str, body: Vec<Value>) -> ReceivedMessage {
        let mut msg = Message::method_call(
            NOTIFICATIONS_IFACE,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS_IFACE,
            member,
        );
        msg.serial = serial;
        msg.sender = Some(":1.42".to_owned());
        msg.body = body;
        ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_sends(
        dispatcher: &mut Dispatcher<SessionState>,
        conn_id: DbusConnectionId<SessionState>,
    ) -> Vec<Message> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(conn_id)
            .into_iter()
            .map(|action| match action {
                DbusAction::Send { msg, .. } => msg,
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    #[test]
    fn notify_close_capabilities_and_server_info_round_trip() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        server.at(NOTIFICATIONS_PATH, NOTIFICATIONS_IFACE, NotificationsHandler);

        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let mut state = SessionState::new_for_test(
            new_shared_snapshot(DbusSnapshot::default()),
            Some(Arc::new(write_fd)),
        );
        let mut dispatcher = Dispatcher::<SessionState>::default();

        // GetCapabilities
        server.dispatch_method_call(
            &mut state,
            received_call(1, "GetCapabilities", Vec::new()),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(1));
        assert_eq!(
            sent[0].body,
            vec![Value::string_array(vec![
                "body".into(),
                "actions".into(),
                "icon-static".into(),
                "persistence".into(),
            ])]
        );

        // GetServerInformation returns 4 separate strings matching (ssss).
        server.dispatch_method_call(
            &mut state,
            received_call(2, "GetServerInformation", Vec::new()),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(2));
        assert_eq!(
            sent[0].body,
            vec![
                Value::String("tema-shell".into()),
                Value::String("tema".into()),
                Value::String("0.1.0".into()),
                Value::String("1.2".into()),
            ]
        );

        // Notify inserts into snapshot, wakes pipe, and returns assigned ID.
        let hints = Value::dict_sv(vec![
            ("urgency".to_owned(), Value::Byte(2)),
            ("resident".to_owned(), Value::Boolean(true)),
            ("suppress-sound".to_owned(), Value::Boolean(true)),
        ]);
        let actions = Value::string_array(vec![
            "reply".into(),
            "Reply".into(),
            "default".into(),
            "Default".into(),
        ]);
        server.dispatch_method_call(
            &mut state,
            received_call(
                3,
                "Notify",
                vec![
                    Value::String("chat-app".into()),
                    Value::Uint32(0),
                    Value::String(String::new()),
                    Value::String("Hello".into()),
                    Value::String("World".into()),
                    actions,
                    hints,
                    Value::Int32(5000),
                ],
            ),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(3));
        let [Value::Uint32(assigned_id)] = sent[0].body.as_slice() else {
            panic!("expected uint32 id, got {:?}", sent[0].body);
        };
        let assigned_id = *assigned_id;
        assert!(assigned_id > 0);

        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.notifications.active.len(), 1);
            let notif = &snap.notifications.active[0];
            assert_eq!(notif.id, assigned_id);
            assert_eq!(notif.app_name, "chat-app");
            assert_eq!(notif.summary, "Hello");
            assert_eq!(notif.body, "World");
            assert_eq!(notif.urgency, Urgency::Critical);
            assert!(notif.resident);
            assert_eq!(snap.notifications.sound_seq, 0);
            assert_eq!(
                notif.actions,
                vec![NotificationAction { key: "reply".into(), label: "Reply".into() }]
            );
        }
        let mut buf = [0u8; 8];
        let mut read_file = std::fs::File::from(read_fd);
        assert!(read_file.read(&mut buf).unwrap() > 0);

        // CloseNotification removes the notification and emits NotificationClosed.
        server.dispatch_method_call(
            &mut state,
            received_call(4, "CloseNotification", vec![Value::Uint32(assigned_id)]),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].kind, MessageType::Signal);
        assert_eq!(sent[0].path.as_deref(), Some(NOTIFICATIONS_PATH));
        assert_eq!(sent[0].interface.as_deref(), Some(NOTIFICATIONS_IFACE));
        assert_eq!(sent[0].member.as_deref(), Some("NotificationClosed"));
        assert_eq!(
            sent[0].body,
            vec![Value::Uint32(assigned_id), Value::Uint32(CLOSE_REASON_CLOSED)]
        );
        assert_eq!(sent[1].kind, MessageType::MethodReturn);
        assert_eq!(sent[1].reply_serial, Some(4));
        assert!(sent[1].body.is_empty());
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .notifications
            .active
            .is_empty());

        // Closing an already-closed ID returns MethodReturn without emitting a signal.
        server.dispatch_method_call(
            &mut state,
            received_call(5, "CloseNotification", vec![Value::Uint32(assigned_id)]),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(5));

        // Invalid args & unknown methods return D-Bus errors.
        server.dispatch_method_call(
            &mut state,
            received_call(6, "Notify", vec![Value::Uint32(1)]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(7, "DoesNotExist", Vec::new()),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[1].kind, MessageType::Error);
        assert_eq!(sent[1].error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));
    }

    #[test]
    fn handle_notification_command_invoke_action_and_dnd_emit_signals() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let emitter = Some(SignalEmitter::new(conn_id));
        let state = SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None);
        let mut dispatcher = Dispatcher::<SessionState>::default();

        let (id_transient, id_resident, id_internal) =
            with_snapshot_mut_for_test(&state.snapshot, |snap| {
                let now = Instant::now();
                let notifs = snap.notifications_mut();
                let id_transient = notifs.push_or_replace(
                    0,
                    "app1".into(),
                    "Transient".into(),
                    String::new(),
                    Urgency::Normal,
                    false,
                    vec![],
                    None,
                    -1,
                    now,
                );
                let id_resident = notifs.push_or_replace(
                    0,
                    "app2".into(),
                    "Resident".into(),
                    String::new(),
                    Urgency::Normal,
                    true,
                    vec![],
                    None,
                    -1,
                    now,
                );
                let id_internal = notifs
                    .push_internal(
                        InternalNotificationSpec {
                            replaces_id: 0,
                            app_name: "tema-shell".into(),
                            summary: "Internal".into(),
                            body: String::new(),
                            urgency: Urgency::Normal,
                            resident: false,
                            actions: vec![],
                            expire_timeout_ms: -1,
                            suppress_when_locked: false,
                            diagnostic: None,
                        },
                        false,
                        now,
                    )
                    .unwrap();
                (id_transient, id_resident, id_internal)
            });

        // Resident notification emits ActionInvoked without dismissing or emitting Closed.
        handle_notification_command(
            &state,
            emitter,
            &mut dispatcher,
            NotificationCommand::InvokeAction { id: id_resident, action_key: "open".into() },
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].member.as_deref(), Some("ActionInvoked"));
        assert_eq!(sent[0].body, vec![Value::Uint32(id_resident), Value::String("open".into())]);
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .notifications
            .active
            .iter()
            .any(|n| n.id == id_resident));

        // Non-resident external notification emits ActionInvoked + NotificationClosed(DISMISSED).
        handle_notification_command(
            &state,
            emitter,
            &mut dispatcher,
            NotificationCommand::InvokeAction { id: id_transient, action_key: "reply".into() },
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].member.as_deref(), Some("ActionInvoked"));
        assert_eq!(sent[0].body, vec![Value::Uint32(id_transient), Value::String("reply".into())]);
        assert_eq!(sent[1].member.as_deref(), Some("NotificationClosed"));
        assert_eq!(
            sent[1].body,
            vec![Value::Uint32(id_transient), Value::Uint32(CLOSE_REASON_DISMISSED)]
        );
        assert!(!state
            .snapshot
            .lock()
            .unwrap()
            .notifications
            .active
            .iter()
            .any(|n| n.id == id_transient));

        // Internal notification dismisses without emitting any D-Bus signal.
        handle_notification_command(
            &state,
            emitter,
            &mut dispatcher,
            NotificationCommand::InvokeAction { id: id_internal, action_key: "act".into() },
        );
        assert!(take_sends(&mut dispatcher, conn_id).is_empty());

        // Enabling DND prunes the remaining Normal notification and emits NotificationClosed(CLOSED).
        handle_notification_command(
            &state,
            emitter,
            &mut dispatcher,
            NotificationCommand::SetDnd(true),
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].member.as_deref(), Some("NotificationClosed"));
        assert_eq!(
            sent[0].body,
            vec![Value::Uint32(id_resident), Value::Uint32(CLOSE_REASON_CLOSED)]
        );
        assert!(state.snapshot.lock().unwrap().notifications.dnd);
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .notifications
            .active
            .is_empty());

        // ToggleDnd turns DND back off without error even with emitter = None.
        handle_notification_command(&state, None, &mut dispatcher, NotificationCommand::ToggleDnd);
        assert!(!state.snapshot.lock().unwrap().notifications.dnd);
        assert!(take_sends(&mut dispatcher, conn_id).is_empty());
    }
}
