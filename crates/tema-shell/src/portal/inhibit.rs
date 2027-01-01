use std::{
    collections::HashSet,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use {
    tema_dbus::{
        server::{
            CallContext, CallOutcome, InterfaceHandler, ObjectServer, SignalEmitter, ERR_FAILED,
            ERR_INVALID_ARGS,
        },
        wire::Value,
    },
    tema_runner::Dispatcher,
};

use super::{
    server::{
        arg_object_path, arg_str, arg_u32, arg_vardict, CloseCallback, PendingLogin1Inhibit,
        PortalServerState, INHIBIT_IFACE,
    },
    PORTAL_OBJECT_PATH, RESPONSE_OTHER, RESPONSE_SUCCESS,
};

pub const INHIBIT_FLAG_LOGOUT: u32 = 1;
pub const INHIBIT_FLAG_USER_SWITCH: u32 = 2;
pub const INHIBIT_FLAG_SUSPEND: u32 = 4;
pub const INHIBIT_FLAG_IDLE: u32 = 8;

pub const SESSION_STATE_RUNNING: u32 = 1;

#[derive(Debug)]
pub enum InhibitWork {
    AcquireIdle { token: String },
    ReleaseIdle { token: String },
}

pub type IdleWorkSender = Arc<dyn Fn(InhibitWork) + Send + Sync>;

/// Maps `Inhibit` flags to `org.freedesktop.login1.Manager.Inhibit`'s `what` string.
/// Returns `None` if none of `LOGOUT | USER_SWITCH | SUSPEND` are set.
pub fn login1_what_for_flags(flags: u32) -> Option<&'static str> {
    let want_shutdown = (flags & (INHIBIT_FLAG_LOGOUT | INHIBIT_FLAG_USER_SWITCH)) != 0;
    let want_sleep = (flags & INHIBIT_FLAG_SUSPEND) != 0;
    match (want_shutdown, want_sleep) {
        (true, true) => Some("shutdown:sleep"),
        (true, false) => Some("shutdown"),
        (false, true) => Some("sleep"),
        (false, false) => None,
    }
}

#[derive(Default)]
struct IdleAcquireState {
    acquired: bool,
    closed: bool,
}

impl IdleAcquireState {
    fn acquire_if_open_with(state: &Mutex<Self>, send: &IdleWorkSender, token: String) {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        if !guard.closed {
            send(InhibitWork::AcquireIdle { token });
            guard.acquired = true;
        }
    }

    fn close_with(state: &Mutex<Self>, send: &IdleWorkSender, token: String) {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.closed = true;
        if guard.acquired {
            send(InhibitWork::ReleaseIdle { token });
        }
    }
}

#[derive(Default)]
struct InhibitMonitorPathState {
    sessions: HashSet<String>,
    screensaver_active: bool,
}

/// `String`-keyed monitor session store for [`InhibitPortalHandler`].
#[derive(Clone, Default)]
pub struct InhibitMonitorPathStore {
    inner: Arc<Mutex<InhibitMonitorPathState>>,
}

impl InhibitMonitorPathStore {
    /// Creates an empty `InhibitMonitorPathStore` with `screensaver_active = false`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an exported `session_handle` path as an active monitor session.
    pub fn insert_session(&self, path: String) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.insert(path);
    }

    /// Removes `path` when its `PortalSessionHandler` is closed.
    pub fn remove_session(&self, path: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.remove(path);
    }

    /// Returns the current `screensaver_active` state.
    pub fn screensaver_active(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.screensaver_active
    }

    /// Updates `screensaver_active`; returns `Some(active_sessions)` if the value changed,
    /// or `None` if unchanged.
    pub fn set_screensaver_active(&self, locked: bool) -> Option<Vec<String>> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.screensaver_active == locked {
            return None;
        }
        guard.screensaver_active = locked;
        Some(guard.sessions.iter().cloned().collect())
    }

    /// Returns a snapshot of all currently registered monitor session paths.
    pub fn active_sessions(&self) -> Vec<String> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.iter().cloned().collect()
    }
}

/// Builds the `StateChanged` `a{sv}` vardict as a `tema_dbus::wire::Value`.
pub fn build_state_changed_value(screensaver_active: bool) -> Value {
    Value::dict_sv(vec![
        ("screensaver-active".into(), Value::Boolean(screensaver_active)),
        ("session-state".into(), Value::Uint32(SESSION_STATE_RUNNING)),
    ])
}

/// Emits `org.freedesktop.impl.portal.Inhibit.StateChanged` on `/org/freedesktop/portal/desktop`.
pub fn emit_state_changed(
    emitter: SignalEmitter<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    session_handle: &str,
    screensaver_active: bool,
) {
    emitter.emit(
        dispatcher,
        PORTAL_OBJECT_PATH,
        INHIBIT_IFACE,
        "StateChanged",
        vec![
            Value::ObjectPath(session_handle.to_string()),
            build_state_changed_value(screensaver_active),
        ],
    );
}

const INHIBIT_INTROSPECTION_XML: &str = "\
    <method name=\"Inhibit\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"window\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"flags\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"CreateMonitor\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"window\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"QueryEndResponse\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
    </method>\n\
    <signal name=\"StateChanged\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"a{sv}\" name=\"state\"/>\n\
    </signal>";

/// `tema-dbus` `InterfaceHandler` for `org.freedesktop.impl.portal.Inhibit`.
#[derive(Clone)]
pub struct InhibitPortalHandler {
    monitor_store: InhibitMonitorPathStore,
    idle_sender: Option<IdleWorkSender>,
}

impl InhibitPortalHandler {
    /// Creates a new `InhibitPortalHandler` using `monitor_store` and optional `idle_sender`.
    pub fn new(
        monitor_store: InhibitMonitorPathStore,
        idle_sender: Option<IdleWorkSender>,
    ) -> Self {
        Self { monitor_store, idle_sender }
    }

    /// Returns a reference to the shared monitor path store.
    pub fn monitor_store(&self) -> &InhibitMonitorPathStore {
        &self.monitor_store
    }
}

impl InterfaceHandler<PortalServerState> for InhibitPortalHandler {
    fn call(
        &mut self,
        state: &mut PortalServerState,
        ctx: &mut CallContext<'_, PortalServerState>,
        member: &str,
        args: Vec<Value>,
        _fds: Vec<OwnedFd>,
    ) -> CallOutcome {
        match member {
            "Inhibit" => {
                let (Some(handle), Some(app_id), Some(_window), Some(flags), Some(options)) = (
                    arg_object_path(&args, 0),
                    arg_str(&args, 1),
                    arg_str(&args, 2),
                    arg_u32(&args, 3),
                    arg_vardict(&args, 4),
                ) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (ossua{sv})".into(),
                    };
                };

                let reason = options
                    .get("reason")
                    .and_then(|v| match v {
                        Value::String(s) if !s.is_empty() => Some(s.as_str()),
                        _ => None,
                    })
                    .unwrap_or("Application requested inhibition")
                    .to_string();
                let who = if app_id.is_empty() { "xdg-desktop-portal-tema" } else { app_id };

                if let Some(what) = login1_what_for_flags(flags) {
                    let Some(reply) = ctx.defer_reply() else {
                        return CallOutcome::Error {
                            name: ERR_FAILED.into(),
                            message: "failed to defer Inhibit reply".into(),
                        };
                    };
                    state
                        .pending_login1_inhibits
                        .push_back(PendingLogin1Inhibit {
                            handle: handle.to_string(),
                            what,
                            who: who.to_string(),
                            why: reason,
                            idle_token: ((flags & INHIBIT_FLAG_IDLE) != 0)
                                .then(|| handle.to_string()),
                            reply,
                        });
                    CallOutcome::Deferred
                } else {
                    let idle_state = Arc::new(Mutex::new(IdleAcquireState::default()));
                    let idle_sender = ((flags & INHIBIT_FLAG_IDLE) != 0)
                        .then(|| self.idle_sender.clone())
                        .flatten();
                    let token = handle.to_string();
                    let close_state = Arc::clone(&idle_state);
                    let close_sender = idle_sender.clone();
                    let close_token = token.clone();
                    let on_close: CloseCallback = Box::new(move || {
                        if let Some(send) = close_sender {
                            IdleAcquireState::close_with(&close_state, &send, close_token);
                        }
                    });
                    if let Err(err) = state.queue_export_request(handle.to_string(), on_close) {
                        return CallOutcome::Error { name: ERR_FAILED.into(), message: err };
                    }
                    if let Some(send) = idle_sender {
                        IdleAcquireState::acquire_if_open_with(&idle_state, &send, token);
                    }
                    CallOutcome::Reply(vec![])
                }
            }
            "CreateMonitor" => {
                let (Some(_handle), Some(session_handle), Some(_app_id), Some(_window)) = (
                    arg_object_path(&args, 0),
                    arg_object_path(&args, 1),
                    arg_str(&args, 2),
                    arg_str(&args, 3),
                ) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (ooss)".into(),
                    };
                };

                let close_store = self.monitor_store.clone();
                let close_session = session_handle.to_string();
                let on_close: CloseCallback = Box::new(move || {
                    close_store.remove_session(&close_session);
                });

                if let Err(err) = state.queue_export_session(session_handle.to_string(), on_close) {
                    log::warn!(
                        "failed to export Inhibit monitor session at {session_handle}: {err}"
                    );
                    return CallOutcome::Reply(vec![Value::Uint32(RESPONSE_OTHER)]);
                }

                self.monitor_store
                    .insert_session(session_handle.to_string());
                emit_state_changed(
                    ctx.signal_emitter(),
                    ctx.dispatcher(),
                    session_handle,
                    self.monitor_store.screensaver_active(),
                );
                CallOutcome::Reply(vec![Value::Uint32(RESPONSE_SUCCESS)])
            }
            "QueryEndResponse" => {
                let Some(session_handle) = arg_object_path(&args, 0) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (o)".into(),
                    };
                };
                log::debug!("Inhibit.QueryEndResponse acknowledged for {session_handle}");
                CallOutcome::Reply(vec![])
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(INHIBIT_INTROSPECTION_XML)
    }
}

/// Completes a deferred `Inhibit` call after `org.freedesktop.login1.Manager.Inhibit` resolves.
pub fn complete_inhibit_with_login1_fd(
    state: &mut PortalServerState,
    server: &mut ObjectServer<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    pending: PendingLogin1Inhibit,
    login1_fd: Option<OwnedFd>,
    idle_sender: Option<&IdleWorkSender>,
) {
    let idle_state = Arc::new(Mutex::new(IdleAcquireState::default()));
    let idle_pair = pending.idle_token.zip(idle_sender.cloned());
    let close_state = Arc::clone(&idle_state);
    let close_idle = idle_pair.clone();
    let on_close: CloseCallback = Box::new(move || {
        drop(login1_fd);
        if let Some((token, send)) = close_idle {
            IdleAcquireState::close_with(&close_state, &send, token);
        }
    });

    if let Err(err) = state.queue_export_request(pending.handle.clone(), on_close) {
        pending.reply.error(dispatcher, ERR_FAILED, err);
        return;
    }

    state.apply_pending_ops(server);
    if let Some((token, send)) = idle_pair {
        IdleAcquireState::acquire_if_open_with(&idle_state, &send, token);
    }
    pending.reply.reply(dispatcher, vec![]);
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;

    #[test]
    fn login1_what_for_flags_maps_all_combinations() {
        assert_eq!(login1_what_for_flags(0), None);
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_IDLE), None);
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_LOGOUT), Some("shutdown"));
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_USER_SWITCH), Some("shutdown"));
        assert_eq!(
            login1_what_for_flags(INHIBIT_FLAG_LOGOUT | INHIBIT_FLAG_USER_SWITCH),
            Some("shutdown")
        );
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_SUSPEND), Some("sleep"));
        assert_eq!(
            login1_what_for_flags(INHIBIT_FLAG_LOGOUT | INHIBIT_FLAG_SUSPEND),
            Some("shutdown:sleep")
        );
        assert_eq!(
            login1_what_for_flags(
                INHIBIT_FLAG_LOGOUT
                    | INHIBIT_FLAG_USER_SWITCH
                    | INHIBIT_FLAG_SUSPEND
                    | INHIBIT_FLAG_IDLE
            ),
            Some("shutdown:sleep")
        );
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_SUSPEND | INHIBIT_FLAG_IDLE), Some("sleep"));
    }

    #[test]
    fn build_state_changed_value_contains_screensaver_active_and_running_state() {
        assert_eq!(
            build_state_changed_value(false),
            Value::dict_sv(vec![
                ("screensaver-active".into(), Value::Boolean(false)),
                ("session-state".into(), Value::Uint32(SESSION_STATE_RUNNING)),
            ])
        );
        assert_eq!(
            build_state_changed_value(true),
            Value::dict_sv(vec![
                ("screensaver-active".into(), Value::Boolean(true)),
                ("session-state".into(), Value::Uint32(SESSION_STATE_RUNNING)),
            ])
        );
    }

    #[test]
    fn monitor_store_tracks_sessions_and_screensaver_state() {
        let store = InhibitMonitorPathStore::new();
        assert!(!store.screensaver_active());
        assert!(store.active_sessions().is_empty());

        let s1 = "/org/freedesktop/portal/desktop/session/1/s1".to_string();
        let s2 = "/org/freedesktop/portal/desktop/session/1/s2".to_string();
        store.insert_session(s1.clone());
        store.insert_session(s2.clone());
        assert_eq!(store.active_sessions().len(), 2);

        // Unchanged value returns None.
        assert_eq!(store.set_screensaver_active(false), None);
        assert!(!store.screensaver_active());

        // Transition returns all active sessions.
        let notified = store
            .set_screensaver_active(true)
            .expect("changed false -> true");
        assert_eq!(notified.len(), 2);
        assert!(notified.contains(&s1));
        assert!(notified.contains(&s2));
        assert!(store.screensaver_active());

        // Duplicate true returns None.
        assert_eq!(store.set_screensaver_active(true), None);

        // Removing a session updates the notified set on subsequent transition.
        store.remove_session(&s1);
        assert_eq!(store.active_sessions(), vec![s2.clone()]);
        let notified2 = store
            .set_screensaver_active(false)
            .expect("changed true -> false");
        assert_eq!(notified2, vec![s2]);
    }

    #[test]
    fn idle_acquire_state_normal_acquire_then_close() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sender: IdleWorkSender = Arc::new(move |work| {
            let _ = tx.send(work);
        });
        let state = Mutex::new(IdleAcquireState::default());

        IdleAcquireState::acquire_if_open_with(&state, &sender, "req-1".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(InhibitWork::AcquireIdle { ref token }) if token == "req-1")
        );

        IdleAcquireState::close_with(&state, &sender, "req-1".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(InhibitWork::ReleaseIdle { ref token }) if token == "req-1")
        );
    }

    #[test]
    fn idle_acquire_state_close_before_acquire_drops_both_messages() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sender: IdleWorkSender = Arc::new(move |work| {
            let _ = tx.send(work);
        });
        let state = Mutex::new(IdleAcquireState::default());

        // Close arrives before acquire_if_open: neither ReleaseIdle nor AcquireIdle is sent.
        IdleAcquireState::close_with(&state, &sender, "req-2".to_string());
        assert!(rx.try_recv().is_err());

        IdleAcquireState::acquire_if_open_with(&state, &sender, "req-2".to_string());
        assert!(rx.try_recv().is_err());
    }

    fn make_wakeup_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        use std::os::fd::FromRawFd;
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn received_inhibit_call(
        serial: u32,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<Value>,
    ) -> tema_dbus::ReceivedMessage {
        let mut msg = tema_dbus::wire::Message::method_call(
            "org.freedesktop.impl.portal.desktop.tema",
            path,
            interface,
            member,
        );
        msg.serial = serial;
        msg.sender = Some(":1.42".to_string());
        msg.body = body;
        tema_dbus::ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_inhibit_sends(
        dispatcher: &mut Dispatcher<PortalServerState>,
        conn_id: tema_dbus::connection::DbusConnectionId<PortalServerState>,
    ) -> Vec<tema_dbus::wire::Message> {
        dispatcher
            .test_take_actions_for::<tema_dbus::connection::DbusAction, _>(conn_id)
            .into_iter()
            .map(|action| match action {
                tema_dbus::connection::DbusAction::Send { msg, .. } => msg,
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    #[test]
    fn inhibit_handler_idle_only_exports_request_and_releases_on_close() {
        use tema_dbus::{
            connection::DbusConnectionId,
            server::{ObjectServer, PROPERTIES_INTERFACE},
            wire::MessageType,
        };

        let conn_id = DbusConnectionId::<PortalServerState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let idle_events = Arc::new(Mutex::new(Vec::<String>::new()));
        let idle_log = Arc::clone(&idle_events);
        let idle_sender: IdleWorkSender = Arc::new(move |work| {
            let entry = match work {
                InhibitWork::AcquireIdle { token } => format!("acquire:{token}"),
                InhibitWork::ReleaseIdle { token } => format!("release:{token}"),
            };
            idle_log.lock().unwrap().push(entry);
        });

        let store = InhibitMonitorPathStore::new();
        server.at(
            PORTAL_OBJECT_PATH,
            INHIBIT_IFACE,
            InhibitPortalHandler::new(store, Some(idle_sender)),
        );

        // InhibitPortalHandler exposes no properties.
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                1,
                PORTAL_OBJECT_PATH,
                PROPERTIES_INTERFACE,
                "GetAll",
                vec![Value::String(INHIBIT_IFACE.into())],
            ),
            &mut dispatcher,
        );

        let req_path = "/org/freedesktop/portal/desktop/request/1/idle";
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                2,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "Inhibit",
                vec![
                    Value::ObjectPath(req_path.into()),
                    Value::String("org.example.Player".into()),
                    Value::String("wayland:1".into()),
                    Value::Uint32(INHIBIT_FLAG_IDLE),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);

        assert!(state.pending_login1_inhibits.is_empty());
        assert_eq!(state.registry.active_counts(), (1, 0));
        assert!(server.has_interface(req_path, super::super::server::REQUEST_IFACE));
        assert_eq!(*idle_events.lock().unwrap(), vec![format!("acquire:{req_path}")]);

        // Closing the exported Request releases the idle inhibitor and unexports it.
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                3,
                req_path,
                super::super::server::REQUEST_IFACE,
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );

        assert_eq!(state.registry.active_counts(), (0, 0));
        assert!(!server.has_path(req_path));
        assert_eq!(
            *idle_events.lock().unwrap(),
            vec![format!("acquire:{req_path}"), format!("release:{req_path}")]
        );

        let sent = take_inhibit_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].body, vec![Value::dict_sv(vec![])]);
        assert_eq!(sent[1].kind, MessageType::MethodReturn);
        assert!(sent[1].body.is_empty());
        assert_eq!(sent[2].kind, MessageType::MethodReturn);
        assert!(sent[2].body.is_empty());
    }

    #[test]
    fn inhibit_handler_login1_flags_defers_reply_uses_default_who_and_reason_and_completes_with_fd()
    {
        use tema_dbus::{connection::DbusConnectionId, server::ObjectServer, wire::MessageType};

        let conn_id = DbusConnectionId::<PortalServerState>::new(2);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let idle_events = Arc::new(Mutex::new(Vec::<String>::new()));
        let idle_log = Arc::clone(&idle_events);
        let idle_sender: IdleWorkSender = Arc::new(move |work| {
            let entry = match work {
                InhibitWork::AcquireIdle { token } => format!("acquire:{token}"),
                InhibitWork::ReleaseIdle { token } => format!("release:{token}"),
            };
            idle_log.lock().unwrap().push(entry);
        });

        server.at(
            PORTAL_OBJECT_PATH,
            INHIBIT_IFACE,
            InhibitPortalHandler::new(InhibitMonitorPathStore::new(), Some(idle_sender.clone())),
        );

        let req_path = "/org/freedesktop/portal/desktop/request/1/login1";
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                10,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "Inhibit",
                vec![
                    Value::ObjectPath(req_path.into()),
                    Value::String(String::new()),
                    Value::String(String::new()),
                    Value::Uint32(INHIBIT_FLAG_LOGOUT | INHIBIT_FLAG_SUSPEND | INHIBIT_FLAG_IDLE),
                    Value::dict_sv(vec![("reason".into(), Value::String(String::new()))]),
                ],
            ),
            &mut dispatcher,
        );

        // Reply is deferred; nothing sent yet.
        assert!(take_inhibit_sends(&mut dispatcher, conn_id).is_empty());
        assert_eq!(state.pending_login1_inhibits.len(), 1);
        let pending = state.pending_login1_inhibits.pop_front().unwrap();
        assert_eq!(pending.handle, req_path);
        assert_eq!(pending.what, "shutdown:sleep");
        assert_eq!(pending.who, "xdg-desktop-portal-tema");
        assert_eq!(pending.why, "Application requested inhibition");
        assert_eq!(pending.idle_token.as_deref(), Some(req_path));

        let (read_fd, write_fd) = make_wakeup_pipe();
        complete_inhibit_with_login1_fd(
            &mut state,
            &mut server,
            &mut dispatcher,
            pending,
            Some(write_fd),
            Some(&idle_sender),
        );

        let sent = take_inhibit_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(10));
        assert!(sent[0].body.is_empty());
        assert!(server.has_interface(req_path, super::super::server::REQUEST_IFACE));
        assert_eq!(*idle_events.lock().unwrap(), vec![format!("acquire:{req_path}")]);

        // Closing the request drops login1_fd (closing write_fd -> EOF on read_fd) and releases idle.
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                11,
                req_path,
                super::super::server::REQUEST_IFACE,
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );
        let mut buf = [0u8; 4];
        let n = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        assert_eq!(n, 0, "write_fd must have been dropped on Request.Close");
        assert_eq!(
            *idle_events.lock().unwrap(),
            vec![format!("acquire:{req_path}"), format!("release:{req_path}")]
        );
    }

    #[test]
    fn inhibit_handler_create_monitor_exports_session_emits_state_changed_and_cleans_up_on_close() {
        use tema_dbus::{connection::DbusConnectionId, server::ObjectServer, wire::MessageType};

        let conn_id = DbusConnectionId::<PortalServerState>::new(3);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = InhibitMonitorPathStore::new();
        assert!(store.set_screensaver_active(true).is_some());
        assert!(store.set_screensaver_active(true).is_none());

        server.at(
            PORTAL_OBJECT_PATH,
            INHIBIT_IFACE,
            InhibitPortalHandler::new(store.clone(), None),
        );

        let req_path = "/org/freedesktop/portal/desktop/request/1/mon";
        let sess_path = "/org/freedesktop/portal/desktop/session/1/mon";
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                1,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "CreateMonitor",
                vec![
                    Value::ObjectPath(req_path.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::String(String::new()),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);

        assert_eq!(store.active_sessions(), vec![sess_path.to_string()]);
        assert!(server.has_interface(sess_path, super::super::server::SESSION_IFACE));

        // Duplicate CreateMonitor for same session_handle returns RESPONSE_OTHER without clobbering.
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                2,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "CreateMonitor",
                vec![
                    Value::ObjectPath(req_path.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::String(String::new()),
                ],
            ),
            &mut dispatcher,
        );
        assert_eq!(store.active_sessions(), vec![sess_path.to_string()]);

        // Session.Close removes session from monitor_store.
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                3,
                sess_path,
                super::super::server::SESSION_IFACE,
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );
        assert!(store.active_sessions().is_empty());
        assert!(!server.has_path(sess_path));

        let sent = take_inhibit_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 4);

        // Initial StateChanged signal emitted before CreateMonitor reply.
        assert_eq!(sent[0].kind, MessageType::Signal);
        assert_eq!(sent[0].path.as_deref(), Some(PORTAL_OBJECT_PATH));
        assert_eq!(sent[0].interface.as_deref(), Some(INHIBIT_IFACE));
        assert_eq!(sent[0].member.as_deref(), Some("StateChanged"));
        assert_eq!(
            sent[0].body,
            vec![Value::ObjectPath(sess_path.into()), build_state_changed_value(true)]
        );

        assert_eq!(sent[1].kind, MessageType::MethodReturn);
        assert_eq!(sent[1].body, vec![Value::Uint32(RESPONSE_SUCCESS)]);

        assert_eq!(sent[2].kind, MessageType::MethodReturn);
        assert_eq!(sent[2].body, vec![Value::Uint32(RESPONSE_OTHER)]);

        assert_eq!(sent[3].kind, MessageType::MethodReturn);
        assert!(sent[3].body.is_empty());
    }

    #[test]
    fn inhibit_handler_query_end_response_and_invalid_args() {
        use tema_dbus::{
            connection::DbusConnectionId,
            server::{ObjectServer, ERR_UNKNOWN_METHOD, INTROSPECTABLE_INTERFACE},
            wire::MessageType,
        };

        let conn_id = DbusConnectionId::<PortalServerState>::new(4);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        server.at(
            PORTAL_OBJECT_PATH,
            INHIBIT_IFACE,
            InhibitPortalHandler::new(InhibitMonitorPathStore::new(), None),
        );

        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                1,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "QueryEndResponse",
                vec![Value::ObjectPath("/org/freedesktop/portal/desktop/session/1/s1".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                2,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "QueryEndResponse",
                vec![Value::Uint32(42)],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                3,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "Inhibit",
                vec![Value::String("bad".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                4,
                PORTAL_OBJECT_PATH,
                INHIBIT_IFACE,
                "CreateMonitor",
                vec![Value::Uint32(1)],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(5, PORTAL_OBJECT_PATH, INHIBIT_IFACE, "Bogus", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_inhibit_call(
                6,
                PORTAL_OBJECT_PATH,
                INTROSPECTABLE_INTERFACE,
                "Introspect",
                vec![],
            ),
            &mut dispatcher,
        );

        let sent = take_inhibit_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 6);

        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert!(sent[0].body.is_empty());
        assert_eq!(sent[1].kind, MessageType::Error);
        assert_eq!(sent[1].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[2].kind, MessageType::Error);
        assert_eq!(sent[2].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[3].kind, MessageType::Error);
        assert_eq!(sent[3].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[4].kind, MessageType::Error);
        assert_eq!(sent[4].error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));

        let Value::String(xml) = &sent[5].body[0] else {
            panic!("expected introspection xml string");
        };
        assert!(xml.contains("<method name=\"Inhibit\">"));
        assert!(xml.contains("<method name=\"CreateMonitor\">"));
        assert!(xml.contains("<method name=\"QueryEndResponse\">"));
        assert!(xml.contains("<signal name=\"StateChanged\">"));
    }
}
