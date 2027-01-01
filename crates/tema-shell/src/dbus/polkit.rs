use std::{
    collections::HashMap,
    ffi::CStr,
    os::{fd::OwnedFd, raw::c_char},
    ptr,
};

use {
    tema_dbus::{
        connection::{CallResult, DbusAction, DbusConnectionId},
        server::{
            CallContext, CallOutcome, InterfaceHandler, ObjectServer, ReplyHandle, ERR_INVALID_ARGS,
        },
        wire::{Message, Value},
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{SessionCommand, SessionState, DBUS_CALL_TIMEOUT},
        update_snapshot, SharedDbusSnapshot,
    },
    crate::{
        pam::current_username,
        polkit::{
            find_helper_binary, resolve_session_id, PolkitCommand, PolkitHelperEvent,
            PolkitHelperSession, PolkitPrompt, PolkitRequest,
        },
    },
};

/// PolicyKit D-Bus destination service name.
pub const POLKIT_DEST: &str = "org.freedesktop.PolicyKit1";

/// PolicyKit Authority D-Bus object path.
pub const POLKIT_AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";

/// PolicyKit Authority D-Bus interface name.
pub const POLKIT_AUTHORITY_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";

/// Object path where `tema-shell` exports `org.freedesktop.PolicyKit1.AuthenticationAgent`.
pub const POLKIT_AGENT_PATH: &str = "/org/tema/PolkitAgent";

const POLKIT_AGENT_IFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";

const POLKIT_AGENT_INTROSPECTION_XML: &str = "\
    <method name=\"BeginAuthentication\">\n\
      <arg type=\"s\" name=\"action_id\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"message\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"icon_name\" direction=\"in\"/>\n\
      <arg type=\"a{ss}\" name=\"details\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"cookie\" direction=\"in\"/>\n\
      <arg type=\"a(sa{sv})\" name=\"identities\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"CancelAuthentication\">\n\
      <arg type=\"s\" name=\"cookie\" direction=\"in\"/>\n\
    </method>";

/// D-Bus error returned by the Polkit AuthenticationAgent interface.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolkitError {
    #[error("{0}")]
    Cancelled(String),
    #[error("{0}")]
    Failed(String),
}

impl PolkitError {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Cancelled(_) => "org.freedesktop.PolicyKit1.Error.Cancelled",
            Self::Failed(_) => "org.freedesktop.PolicyKit1.Error.Failed",
        }
    }
}

#[derive(Debug)]
pub(super) enum PolkitAction {
    Start,
    Command(PolkitCommand),
    HelperEvent {
        cookie: String,
        session_id: u64,
        event: PolkitHelperEvent,
    },
    RegisterReply {
        session_id: String,
        result: CallResult,
    },
    BeginAuth {
        cookie: String,
        action_id: String,
        message: String,
        username: String,
        reply: ReplyHandle<SessionState>,
    },
    CancelAuth {
        cookie: String,
    },
    Stop,
}

impl ModelAction for PolkitAction {}

fn invalid_args(message: impl Into<String>) -> CallOutcome {
    CallOutcome::Error { name: ERR_INVALID_ARGS.to_owned(), message: message.into() }
}

fn validate_details_dict(val: &Value) -> Option<()> {
    let Value::Array { elem_sig, items } = val else {
        return None;
    };
    if elem_sig != "{ss}" {
        return None;
    }
    for item in items {
        let Value::DictEntry(key, value) = item else {
            return None;
        };
        if !matches!(key.as_ref(), Value::String(_)) || !matches!(value.as_ref(), Value::String(_))
        {
            return None;
        }
    }
    Some(())
}

fn decode_identities(val: Value) -> Option<Vec<(String, HashMap<String, Value>)>> {
    let Value::Array { elem_sig, items } = val else {
        return None;
    };
    if elem_sig != "(sa{sv})" {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::Struct(fields) = item else {
            return None;
        };
        let Ok([Value::String(kind), Value::Array { elem_sig: props_sig, items: prop_items }]) =
            <[Value; 2]>::try_from(fields)
        else {
            return None;
        };
        if props_sig != "{sv}" {
            return None;
        }
        let mut props = HashMap::with_capacity(prop_items.len());
        for prop_item in prop_items {
            let Value::DictEntry(k, v) = prop_item else {
                return None;
            };
            let Value::String(prop_name) = *k else {
                return None;
            };
            let prop_val = match *v {
                Value::Variant(inner) => *inner,
                other => other,
            };
            props.insert(prop_name, prop_val);
        }
        out.push((kind, props));
    }
    Some(out)
}

struct PolkitAgentHandler;

impl InterfaceHandler<SessionState> for PolkitAgentHandler {
    fn introspection_xml(&self) -> Option<&str> {
        Some(POLKIT_AGENT_INTROSPECTION_XML)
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
            "BeginAuthentication" => {
                let Ok([action_id, message, icon_name, details, cookie, identities]): Result<
                    [Value; 6],
                    _,
                > = args.try_into() else {
                    return invalid_args(
                        "BeginAuthentication expects (s, s, s, a{ss}, s, a(sa{sv}))",
                    );
                };
                let (
                    Value::String(action_id),
                    Value::String(message),
                    Value::String(_icon_name),
                    Some(()),
                    Value::String(cookie),
                    Some(identities),
                ) = (
                    action_id,
                    message,
                    icon_name,
                    validate_details_dict(&details),
                    cookie,
                    decode_identities(identities),
                )
                else {
                    return invalid_args(
                        "BeginAuthentication expects (s, s, s, a{ss}, s, a(sa{sv}))",
                    );
                };

                let username = resolve_identity_username(&identities);
                let Some(reply) = ctx.defer_reply() else {
                    let err = PolkitError::Failed("Failed to defer polkit reply".to_string());
                    return CallOutcome::Error {
                        name: err.name().to_owned(),
                        message: err.to_string(),
                    };
                };

                ctx.dispatcher().dispatch(PolkitAction::BeginAuth {
                    cookie,
                    action_id,
                    message,
                    username,
                    reply,
                });
                CallOutcome::Deferred
            }
            "CancelAuthentication" => {
                let Ok([Value::String(cookie)]) = <[Value; 1]>::try_from(args) else {
                    return invalid_args("CancelAuthentication expects (string cookie)");
                };
                ctx.dispatcher()
                    .dispatch(PolkitAction::CancelAuth { cookie });
                CallOutcome::Reply(Vec::new())
            }
            _ => CallOutcome::UnknownMethod,
        }
    }
}

fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

pub(super) fn extract_unix_user_uid(
    identities: &[(String, HashMap<String, Value>)],
) -> Option<u32> {
    identities.iter().find_map(|(kind, props)| {
        if kind == "unix-user" {
            props.get("uid").and_then(|v| match unwrap_variant(v) {
                Value::Uint32(uid) => Some(*uid),
                _ => None,
            })
        } else {
            None
        }
    })
}

fn username_for_uid(uid: u32) -> Option<String> {
    let initial = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if initial > 0 { (initial as usize).clamp(1024, 16384) } else { 4096 };

    loop {
        let mut buf = vec![0u8; buf_len];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if !result.is_null() {
                let pwd = unsafe { pwd.assume_init() };
                if !pwd.pw_name.is_null() {
                    let name = unsafe { CStr::from_ptr(pwd.pw_name) }
                        .to_string_lossy()
                        .into_owned();
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
            }
            return None;
        }
        if rc == libc::ERANGE && buf_len < 65536 {
            buf_len *= 2;
            continue;
        }
        return None;
    }
}

pub(super) fn resolve_identity_username(identities: &[(String, HashMap<String, Value>)]) -> String {
    extract_unix_user_uid(identities)
        .and_then(username_for_uid)
        .unwrap_or_else(current_username)
}

fn set_polkit_error(
    snapshot: &SharedDbusSnapshot,
    write_fd: Option<&OwnedFd>,
    cookie: &str,
    msg: String,
) {
    update_snapshot(snapshot, write_fd, |snap| {
        if snap
            .polkit
            .active
            .as_ref()
            .is_some_and(|req| req.cookie == cookie)
        {
            snap.polkit.last_error = Some(msg);
            snap.polkit.error_seq = snap.polkit.error_seq.wrapping_add(1);
            true
        } else {
            false
        }
    });
}

#[derive(Default)]
pub(super) struct PolkitModel {
    pending: HashMap<String, ReplyHandle<SessionState>>,
    helpers: HashMap<String, PolkitHelperSession>,
}

impl Model for PolkitModel {
    type State = SessionState;
    type Action = PolkitAction;
    const START: Option<Self::Action> = Some(PolkitAction::Start);
    const STOP: Option<Self::Action> = Some(PolkitAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            PolkitAction::Start => {
                if let Some(conn_id) = state.system_conn_id() {
                    state.with_system_server_and_state(|_state, srv| {
                        self.setup(srv, conn_id, dispatcher);
                    });
                }
            }
            PolkitAction::Command(cmd) => {
                self.handle_command(state, dispatcher, cmd);
            }
            PolkitAction::HelperEvent { cookie, session_id, event } => {
                self.handle_helper_event(state, dispatcher, cookie, Some(session_id), event);
            }
            PolkitAction::Stop => {
                state.with_system_server_and_state(|state, srv| {
                    self.shutdown(state, srv, dispatcher);
                });
            }
            other => {
                state.with_system_server_and_state(|state, srv| {
                    self.handle_action(state, srv, dispatcher, other);
                });
            }
        }
        Ok(())
    }
}

impl PolkitModel {
    pub(super) fn setup(
        &mut self,
        system_server: &mut ObjectServer<SessionState>,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(session_id) = resolve_session_id() else {
            log::debug!("polkit agent skipped: no session ID available");
            return;
        };

        system_server.at(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE, PolkitAgentHandler);

        let subject = Value::Struct(vec![
            Value::String("unix-session".to_owned()),
            Value::dict_sv(vec![("session-id".to_owned(), Value::String(session_id.clone()))]),
        ]);
        let msg = Message::method_call(
            POLKIT_DEST,
            POLKIT_AUTHORITY_PATH,
            POLKIT_AUTHORITY_IFACE,
            "RegisterAuthenticationAgent",
        )
        .arg(subject)
        .arg("")
        .arg(POLKIT_AGENT_PATH);

        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg,
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<PolkitModel>(move |result| {
                    PolkitAction::RegisterReply { session_id: session_id.clone(), result }
                }),
            },
        );
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: PolkitAction,
    ) {
        match action {
            PolkitAction::Start
            | PolkitAction::Command(_)
            | PolkitAction::HelperEvent { .. }
            | PolkitAction::Stop => {}
            PolkitAction::RegisterReply { session_id, result } => match result {
                Ok(_) => {
                    log::info!("registered polkit authentication agent for session {session_id}");
                }
                Err(err) => {
                    log::warn!(
                        "RegisterAuthenticationAgent failed for session {session_id}: {err}"
                    );
                    system_server.remove(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE);
                }
            },
            PolkitAction::BeginAuth { cookie, action_id, message, username, reply } => {
                self.handle_begin_auth(
                    state, dispatcher, cookie, action_id, message, username, reply,
                );
            }
            PolkitAction::CancelAuth { cookie } => {
                let err = PolkitError::Cancelled("Cancelled by polkitd".to_string());
                self.resolve_pending(state, dispatcher, &cookie, Err(err));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_begin_auth(
        &mut self,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
        cookie: String,
        action_id: String,
        message: String,
        username: String,
        reply: ReplyHandle<SessionState>,
    ) {
        if let Some(old_reply) = self.pending.insert(cookie.clone(), reply) {
            let err = PolkitError::Cancelled("Replaced by new authentication request".to_string());
            old_reply.error(dispatcher, err.name(), err.to_string());
        }
        if let Some(old_helper) = self.helpers.remove(&cookie) {
            old_helper.cancel();
        }

        let request = PolkitRequest {
            cookie: cookie.clone(),
            action_id,
            message,
            username: username.clone(),
        };
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            snap.polkit.active = Some(request);
            snap.polkit.prompt = None;
            snap.polkit.info_message = None;
            snap.polkit.last_error = None;
            true
        });

        self.spawn_and_insert_session(state, &username, &cookie, None);
    }

    fn spawn_and_insert_session(
        &mut self,
        state: &SessionState,
        username: &str,
        cookie: &str,
        initial_password: Option<&mut String>,
    ) {
        let Some(cmd_tx) = state.cmd_tx.as_ref() else {
            return;
        };
        let Some(helper) = find_helper_binary() else {
            if let Some(old) = self.helpers.remove(cookie) {
                old.cancel();
            }
            set_polkit_error(
                &state.snapshot,
                state.wakeup_write_fd.as_deref(),
                cookie,
                "polkit-agent-helper-1 not found".to_string(),
            );
            return;
        };

        let tx = cmd_tx.clone();
        match PolkitHelperSession::spawn(&helper, username, cookie, move |c, s, e| {
            tx.send(SessionCommand::PolkitHelper(c, s, e)).is_ok()
        }) {
            Ok(session) => {
                if let Some(password) = initial_password {
                    let _ = session.respond(std::mem::take(password));
                }
                if let Some(old) = self.helpers.insert(cookie.to_string(), session) {
                    old.cancel();
                }
            }
            Err(err) => {
                if let Some(old) = self.helpers.remove(cookie) {
                    old.cancel();
                }
                log::warn!("failed to start polkit helper: {err}");
                set_polkit_error(&state.snapshot, state.wakeup_write_fd.as_deref(), cookie, err);
            }
        }
    }

    fn resolve_pending(
        &mut self,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
        cookie: &str,
        result: Result<(), PolkitError>,
    ) {
        if let Some(helper) = self.helpers.remove(cookie) {
            helper.cancel();
        }
        if let Some(reply) = self.pending.remove(cookie) {
            match result {
                Ok(()) => reply.reply(dispatcher, Vec::new()),
                Err(err) => reply.error(dispatcher, err.name(), err.to_string()),
            }
        }
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if snap
                .polkit
                .active
                .as_ref()
                .is_some_and(|req| req.cookie == cookie)
            {
                snap.polkit.active = None;
                snap.polkit.prompt = None;
                snap.polkit.info_message = None;
                snap.polkit.last_error = None;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
        mut cmd: PolkitCommand,
    ) {
        match &mut cmd {
            PolkitCommand::Cancel { cookie } => {
                let err = PolkitError::Cancelled("Authentication cancelled".to_string());
                self.resolve_pending(state, dispatcher, cookie, Err(err));
            }
            PolkitCommand::Submit { cookie, password } => {
                let active_username = state
                    .snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .polkit
                    .active
                    .as_ref()
                    .filter(|req| req.cookie == *cookie)
                    .map(|req| req.username.clone());
                let Some(username) = active_username else {
                    return;
                };

                if let Some(session) = self.helpers.get(cookie) {
                    let _ = session.respond(std::mem::take(password));
                    return;
                }

                self.spawn_and_insert_session(state, &username, cookie, Some(password));
            }
        }
    }

    pub(super) fn handle_helper_event(
        &mut self,
        state: &SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
        cookie: String,
        session_id: Option<u64>,
        event: PolkitHelperEvent,
    ) {
        if let Some(sid) = session_id {
            let current_sid = self
                .helpers
                .get(&cookie)
                .map(PolkitHelperSession::session_id);
            if current_sid != Some(sid) {
                return;
            }
        }

        match event {
            PolkitHelperEvent::Prompt { message, echo_visible } => {
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap
                        .polkit
                        .active
                        .as_ref()
                        .is_some_and(|req| req.cookie == cookie)
                    {
                        snap.polkit.prompt =
                            Some(PolkitPrompt { message, echo_visible, allow_empty_submit: true });
                        snap.polkit.prompt_seq = snap.polkit.prompt_seq.wrapping_add(1);
                        true
                    } else {
                        false
                    }
                });
            }
            PolkitHelperEvent::Info(msg) => {
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap
                        .polkit
                        .active
                        .as_ref()
                        .is_some_and(|req| req.cookie == cookie)
                    {
                        snap.polkit.info_message = Some(msg);
                        snap.polkit.last_error = None;
                        true
                    } else {
                        false
                    }
                });
            }
            PolkitHelperEvent::Error(msg) => {
                set_polkit_error(&state.snapshot, state.wakeup_write_fd.as_deref(), &cookie, msg);
            }
            PolkitHelperEvent::Finished(Ok(())) => {
                self.resolve_pending(state, dispatcher, &cookie, Ok(()));
            }
            PolkitHelperEvent::Finished(Err(maybe_msg)) => {
                let removed = self.helpers.remove(&cookie);
                let saw_progress = removed
                    .as_ref()
                    .is_some_and(PolkitHelperSession::saw_progress);

                let mut active_username = None;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap
                        .polkit
                        .active
                        .as_ref()
                        .is_some_and(|req| req.cookie == cookie)
                    {
                        active_username =
                            snap.polkit.active.as_ref().map(|req| req.username.clone());
                        snap.polkit.info_message = None;
                        snap.polkit.prompt = None;
                        if let Some(msg) = maybe_msg {
                            snap.polkit.last_error = Some(msg);
                            snap.polkit.error_seq = snap.polkit.error_seq.wrapping_add(1);
                        }
                        true
                    } else {
                        false
                    }
                });

                if saw_progress && removed.is_some() {
                    if let Some(username) = active_username {
                        self.spawn_and_insert_session(state, &username, &cookie, None);
                    }
                }
            }
        }
    }

    pub(super) fn shutdown(
        &mut self,
        state: &SessionState,
        system_server: &mut ObjectServer<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        for (_, helper) in self.helpers.drain() {
            helper.cancel();
        }
        let err = PolkitError::Cancelled("Authentication agent shutting down".to_string());
        let err_name = err.name();
        let err_msg = err.to_string();
        for (_, reply) in self.pending.drain() {
            reply.error(dispatcher, err_name, err_msg.as_str());
        }
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if snap.polkit.active.is_some()
                || snap.polkit.prompt.is_some()
                || snap.polkit.info_message.is_some()
                || snap.polkit.last_error.is_some()
            {
                snap.polkit.active = None;
                snap.polkit.prompt = None;
                snap.polkit.info_message = None;
                snap.polkit.last_error = None;
                true
            } else {
                false
            }
        });
        system_server.remove(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE);
    }
}

#[cfg(test)]
mod tests {
    use tema_dbus::{wire::MessageType, ReceivedMessage};

    use super::{super::session_worker::SYSTEM_CONN_ID, *};

    fn received_call(serial: u32, member: &str, body: Vec<Value>) -> ReceivedMessage {
        let mut msg = Message::method_call(":1.50", POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE, member);
        msg.serial = serial;
        msg.sender = Some(":1.10".to_owned());
        msg.body = body;
        ReceivedMessage { msg, fds: Vec::new() }
    }

    fn begin_auth_args(cookie: &str, uid: u32) -> Vec<Value> {
        let details = Value::Array { elem_sig: "{ss}".to_owned(), items: Vec::new() };
        let identities = Value::Array {
            elem_sig: "(sa{sv})".to_owned(),
            items: vec![Value::Struct(vec![
                Value::String("unix-user".to_owned()),
                Value::dict_sv(vec![("uid".to_owned(), Value::Uint32(uid))]),
            ])],
        };
        vec![
            Value::String("org.example.action".to_owned()),
            Value::String("Authenticate".to_owned()),
            Value::String(String::new()),
            details,
            Value::String(cookie.to_owned()),
            identities,
        ]
    }

    fn take_sends(dispatcher: &mut Dispatcher<SessionState>) -> Vec<Message> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID)
            .into_iter()
            .map(|action| match action {
                DbusAction::Send { msg, .. } => msg,
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    #[test]
    fn polkit_error_name_and_unix_user_identity_extraction() {
        let cancelled = PolkitError::Cancelled("user dismissed".to_string());
        assert_eq!(cancelled.name(), "org.freedesktop.PolicyKit1.Error.Cancelled");
        assert!(cancelled.to_string().contains("user dismissed"));

        let failed = PolkitError::Failed("helper failed".to_string());
        assert_eq!(failed.name(), "org.freedesktop.PolicyKit1.Error.Failed");
        assert!(failed.to_string().contains("helper failed"));

        let euid = unsafe { libc::geteuid() };
        let identities = vec![
            ("unix-group".to_string(), HashMap::from([("gid".to_string(), Value::Uint32(100))])),
            ("unix-user".to_string(), HashMap::from([("uid".to_string(), Value::Uint32(euid))])),
            ("unix-user".to_string(), HashMap::from([("uid".to_string(), Value::Uint32(0))])),
        ];
        assert_eq!(extract_unix_user_uid(&identities), Some(euid));
        assert_eq!(resolve_identity_username(&identities), current_username());

        let missing_uid = vec![(
            "unix-group".to_string(),
            HashMap::from([("gid".to_string(), Value::Uint32(100))]),
        )];
        assert_eq!(extract_unix_user_uid(&missing_uid), None);
        assert_eq!(resolve_identity_username(&missing_uid), current_username());
    }

    #[test]
    fn polkit_command_cancel_and_helper_result_update_state() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        server.at(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE, PolkitAgentHandler);
        let mut state =
            SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None);
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut manager = PolkitModel::default();
        let euid = unsafe { libc::geteuid() };

        // Dispatch BeginAuthentication and extract deferred ReplyHandle without spawning real helper.
        server.dispatch_method_call(
            &mut state,
            received_call(1, "BeginAuthentication", begin_auth_args("cookie-1", euid)),
            &mut dispatcher,
        );
        assert!(take_sends(&mut dispatcher).is_empty());
        let queued = dispatcher.test_take_queued_actions::<PolkitAction>();
        assert_eq!(queued.len(), 1);
        let PolkitAction::BeginAuth { cookie, action_id, message, username, reply } =
            queued.into_iter().next().unwrap()
        else {
            panic!("expected PolkitAction::BeginAuth");
        };
        assert_eq!(cookie, "cookie-1");
        assert_eq!(username, current_username());
        manager.pending.insert(cookie.clone(), reply);
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.polkit.active = Some(PolkitRequest { cookie, action_id, message, username });
        });

        // Wrong password keeps BeginAuthentication pending and bumps error_seq.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-1".to_string(),
            None,
            PolkitHelperEvent::Finished(Err(Some("Authentication failure".to_string()))),
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.polkit.active.is_some());
            assert_eq!(snap.polkit.last_error.as_deref(), Some("Authentication failure"));
            assert_eq!(snap.polkit.error_seq, 1);
        }
        assert!(take_sends(&mut dispatcher).is_empty());

        // Second identical error still increments error_seq.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-1".to_string(),
            None,
            PolkitHelperEvent::Finished(Err(Some("Authentication failure".to_string()))),
        );
        assert_eq!(state.snapshot.lock().unwrap().polkit.error_seq, 2);

        // Success clears active & last_error and resolves BeginAuthentication.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-1".to_string(),
            None,
            PolkitHelperEvent::Finished(Ok(())),
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.polkit.active, None);
            assert_eq!(snap.polkit.prompt, None);
            assert_eq!(snap.polkit.info_message, None);
            assert_eq!(snap.polkit.last_error, None);
        }
        let sent = take_sends(&mut dispatcher);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(1));
        assert!(sent[0].body.is_empty());

        // Cancel command resolves BeginAuthentication with PolkitError::Cancelled.
        server.dispatch_method_call(
            &mut state,
            received_call(2, "BeginAuthentication", begin_auth_args("cookie-2", euid)),
            &mut dispatcher,
        );
        let queued = dispatcher.test_take_queued_actions::<PolkitAction>();
        let PolkitAction::BeginAuth { cookie, action_id, message, username, reply } =
            queued.into_iter().next().unwrap()
        else {
            panic!("expected PolkitAction::BeginAuth");
        };
        manager.pending.insert(cookie.clone(), reply);
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.polkit.active = Some(PolkitRequest { cookie, action_id, message, username });
        });

        manager.handle_command(
            &state,
            &mut dispatcher,
            PolkitCommand::Cancel { cookie: "cookie-2".to_string() },
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.polkit.active, None);
            assert_eq!(snap.polkit.prompt, None);
            assert_eq!(snap.polkit.info_message, None);
        }
        let sent = take_sends(&mut dispatcher);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].reply_serial, Some(2));
        assert_eq!(
            sent[0].error_name.as_deref(),
            Some("org.freedesktop.PolicyKit1.Error.Cancelled")
        );

        // CancelAuthentication method call returns empty reply and dispatches CancelAuth.
        server.dispatch_method_call(
            &mut state,
            received_call(3, "BeginAuthentication", begin_auth_args("cookie-3", euid)),
            &mut dispatcher,
        );
        let PolkitAction::BeginAuth { cookie, action_id, message, username, reply } = dispatcher
            .test_take_queued_actions::<PolkitAction>()
            .into_iter()
            .next()
            .unwrap()
        else {
            panic!("expected PolkitAction::BeginAuth");
        };
        manager.pending.insert(cookie.clone(), reply);
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.polkit.active = Some(PolkitRequest { cookie, action_id, message, username });
        });

        server.dispatch_method_call(
            &mut state,
            received_call(4, "CancelAuthentication", vec![Value::String("cookie-3".to_owned())]),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].reply_serial, Some(4));

        let action = dispatcher
            .test_take_queued_actions::<PolkitAction>()
            .into_iter()
            .next()
            .unwrap();
        manager.handle_action(&state, &mut server, &mut dispatcher, action);
        let sent = take_sends(&mut dispatcher);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].reply_serial, Some(3));
        assert_eq!(
            sent[0].error_name.as_deref(),
            Some("org.freedesktop.PolicyKit1.Error.Cancelled")
        );
        assert_eq!(state.snapshot.lock().unwrap().polkit.active, None);

        // Failed RegisterAuthenticationAgent reply unexports the agent interface.
        assert!(server.has_interface(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE));
        manager.handle_action(
            &state,
            &mut server,
            &mut dispatcher,
            PolkitAction::RegisterReply {
                session_id: "c1".to_string(),
                result: Err(tema_dbus::DbusError::Closed),
            },
        );
        assert!(!server.has_interface(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE));
    }

    #[test]
    fn polkit_helper_event_updates_prompt_info_and_error_seq() {
        use crate::dbus::{new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot};
        let mut server = ObjectServer::new(SYSTEM_CONN_ID);
        server.at(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE, PolkitAgentHandler);
        let mut state =
            SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None);
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut manager = PolkitModel::default();
        let euid = unsafe { libc::geteuid() };

        server.dispatch_method_call(
            &mut state,
            received_call(10, "BeginAuthentication", begin_auth_args("cookie-stream", euid)),
            &mut dispatcher,
        );
        let PolkitAction::BeginAuth { cookie, action_id, message, username, reply } = dispatcher
            .test_take_queued_actions::<PolkitAction>()
            .into_iter()
            .next()
            .unwrap()
        else {
            panic!("expected PolkitAction::BeginAuth");
        };
        manager.pending.insert(cookie.clone(), reply);
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.polkit.active = Some(PolkitRequest { cookie, action_id, message, username });
            snap.polkit.last_error = Some("Stale error".to_string());
        });

        // Info sets info_message and clears previous last_error.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Info("Touch security key".to_string()),
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.polkit.info_message.as_deref(), Some("Touch security key"));
            assert_eq!(snap.polkit.last_error, None);
            assert_eq!(snap.polkit.prompt_seq, 0);
            assert_eq!(snap.polkit.error_seq, 0);
        }

        // Prompt sets prompt with allow_empty_submit = true and bumps prompt_seq.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Prompt {
                message: "Verification code: ".to_string(),
                echo_visible: true,
            },
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(
                snap.polkit.prompt,
                Some(PolkitPrompt {
                    message: "Verification code: ".to_string(),
                    echo_visible: true,
                    allow_empty_submit: true,
                })
            );
            assert_eq!(snap.polkit.prompt_seq, 1);
            assert_eq!(snap.polkit.info_message.as_deref(), Some("Touch security key"));
        }

        // Error sets last_error and increments error_seq.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Error("Invalid code".to_string()),
        );
        assert_eq!(
            state.snapshot.lock().unwrap().polkit.last_error.as_deref(),
            Some("Invalid code")
        );
        assert_eq!(state.snapshot.lock().unwrap().polkit.error_seq, 1);

        // Finished(Err(None)) clears prompt and info_message without double-incrementing error_seq.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Finished(Err(None)),
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.polkit.active.is_some());
            assert_eq!(snap.polkit.prompt, None);
            assert_eq!(snap.polkit.info_message, None);
            assert_eq!(snap.polkit.last_error.as_deref(), Some("Invalid code"));
            assert_eq!(snap.polkit.error_seq, 1);
        }

        // Mismatched cookie and stale session_id are ignored.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "other-cookie".to_string(),
            None,
            PolkitHelperEvent::Info("Ignored".to_string()),
        );
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-stream".to_string(),
            Some(42),
            PolkitHelperEvent::Error("Stale session".to_string()),
        );
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.polkit.info_message, None);
            assert_eq!(snap.polkit.last_error.as_deref(), Some("Invalid code"));
            assert_eq!(snap.polkit.error_seq, 1);
        }

        // shutdown clears prompt/info/error/active, cancels pending reply, and unexports agent.
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Info("Waiting...".to_string()),
        );
        manager.handle_helper_event(
            &state,
            &mut dispatcher,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Prompt { message: "Password: ".to_string(), echo_visible: false },
        );
        manager.shutdown(&state, &mut server, &mut dispatcher);
        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.polkit.active, None);
            assert_eq!(snap.polkit.prompt, None);
            assert_eq!(snap.polkit.info_message, None);
            assert_eq!(snap.polkit.last_error, None);
        }
        assert!(!server.has_interface(POLKIT_AGENT_PATH, POLKIT_AGENT_IFACE));
        let sent = take_sends(&mut dispatcher);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].reply_serial, Some(10));
        assert_eq!(
            sent[0].error_name.as_deref(),
            Some("org.freedesktop.PolicyKit1.Error.Cancelled")
        );
    }
}
