use std::{collections::BTreeMap, fmt, os::fd::OwnedFd};

use tema_runner::{Dispatcher, RunnerState};

use crate::{
    blocking::ReceivedMessage,
    connection::{DbusAction, DbusConnectionId},
    wire::{Message, Value, FLAG_NO_REPLY_EXPECTED},
};

pub const PEER_INTERFACE: &str = "org.freedesktop.DBus.Peer";
pub const INTROSPECTABLE_INTERFACE: &str = "org.freedesktop.DBus.Introspectable";
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

pub const ERR_UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";
pub const ERR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
pub const ERR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
pub const ERR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
pub const ERR_PROPERTY_READ_ONLY: &str = "org.freedesktop.DBus.Error.PropertyReadOnly";
pub const ERR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
pub const ERR_FAILED: &str = "org.freedesktop.DBus.Error.Failed";

/// Handle for emitting D-Bus signals over a [`DbusConnection`](crate::connection::DbusConnection).
pub struct SignalEmitter<S: RunnerState> {
    conn_id: DbusConnectionId<S>,
}

impl<S: RunnerState> Copy for SignalEmitter<S> {}

impl<S: RunnerState> Clone for SignalEmitter<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: RunnerState> fmt::Debug for SignalEmitter<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignalEmitter")
            .field("conn_id", &self.conn_id)
            .finish()
    }
}

impl<S: RunnerState> SignalEmitter<S> {
    /// Creates a signal emitter targeting `conn_id`.
    pub const fn new(conn_id: DbusConnectionId<S>) -> Self {
        Self { conn_id }
    }

    /// Emits a D-Bus signal with no file descriptors.
    pub fn emit(
        &self,
        dispatcher: &mut Dispatcher<S>,
        path: impl Into<String>,
        interface: impl Into<String>,
        member: impl Into<String>,
        body: Vec<Value>,
    ) {
        self.emit_with_fds(dispatcher, path, interface, member, body, Vec::new());
    }

    /// Emits a D-Bus signal carrying outbound file descriptors.
    pub fn emit_with_fds(
        &self,
        dispatcher: &mut Dispatcher<S>,
        path: impl Into<String>,
        interface: impl Into<String>,
        member: impl Into<String>,
        body: Vec<Value>,
        fds: Vec<OwnedFd>,
    ) {
        let mut msg = Message::signal(path, interface, member);
        msg.body = body;
        dispatcher.dispatch_to(self.conn_id, DbusAction::Send { msg, fds });
    }
}

/// One-shot handle for sending a deferred reply to an inbound `METHOD_CALL`.
pub struct ReplyHandle<S: RunnerState> {
    conn_id: DbusConnectionId<S>,
    reply_serial: u32,
    destination: Option<String>,
    no_reply_expected: bool,
}

impl<S: RunnerState> fmt::Debug for ReplyHandle<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyHandle")
            .field("conn_id", &self.conn_id)
            .field("reply_serial", &self.reply_serial)
            .field("destination", &self.destination)
            .field("no_reply_expected", &self.no_reply_expected)
            .finish()
    }
}

impl<S: RunnerState> ReplyHandle<S> {
    /// Sends a `METHOD_RETURN` reply with no file descriptors.
    pub fn reply(self, dispatcher: &mut Dispatcher<S>, body: Vec<Value>) {
        self.reply_with_fds(dispatcher, body, Vec::new());
    }

    /// Sends a `METHOD_RETURN` reply carrying outbound file descriptors.
    pub fn reply_with_fds(
        self,
        dispatcher: &mut Dispatcher<S>,
        body: Vec<Value>,
        fds: Vec<OwnedFd>,
    ) {
        if self.no_reply_expected {
            return;
        }
        let mut msg = Message::method_return(self.reply_serial, self.destination);
        msg.body = body;
        dispatcher.dispatch_to(self.conn_id, DbusAction::Send { msg, fds });
    }

    /// Sends a D-Bus `ERROR` reply.
    pub fn error(
        self,
        dispatcher: &mut Dispatcher<S>,
        name: impl Into<String>,
        message: impl Into<String>,
    ) {
        if self.no_reply_expected {
            return;
        }
        let msg = Message::error(self.reply_serial, name, self.destination).arg(message.into());
        dispatcher.dispatch_to(self.conn_id, DbusAction::Send { msg, fds: Vec::new() });
    }
}

/// Outcome returned by [`InterfaceHandler::call`].
#[derive(Debug)]
pub enum CallOutcome {
    Reply(Vec<Value>),
    ReplyWithFds {
        body: Vec<Value>,
        fds: Vec<OwnedFd>,
    },
    Error {
        name: String,
        message: String,
    },
    /// Handler took ownership of the reply via [`CallContext::defer_reply`].
    Deferred,
    UnknownMethod,
}

/// Error returned by property `get`/`set` methods on [`InterfaceHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyError {
    UnknownProperty,
    ReadOnly,
    InvalidArgs(String),
    Custom { name: String, message: String },
}

/// Context passed to [`InterfaceHandler::call`].
pub struct CallContext<'a, S: RunnerState> {
    conn_id: DbusConnectionId<S>,
    dispatcher: &'a mut Dispatcher<S>,
    path: &'a str,
    interface: &'a str,
    serial: u32,
    sender: Option<&'a str>,
    no_reply_expected: bool,
    reply_taken: bool,
    unexport_self: bool,
}

impl<'a, S: RunnerState> CallContext<'a, S> {
    pub fn conn_id(&self) -> DbusConnectionId<S> {
        self.conn_id
    }

    pub fn dispatcher(&mut self) -> &mut Dispatcher<S> {
        self.dispatcher
    }

    pub fn path(&self) -> &str {
        self.path
    }

    pub fn interface(&self) -> &str {
        self.interface
    }

    pub fn serial(&self) -> u32 {
        self.serial
    }

    pub fn sender(&self) -> Option<&str> {
        self.sender
    }

    pub fn no_reply_expected(&self) -> bool {
        self.no_reply_expected
    }

    pub fn signal_emitter(&self) -> SignalEmitter<S> {
        SignalEmitter::new(self.conn_id)
    }

    /// Marks the currently executing `(path, interface)` handler to be unexported when `call` returns.
    pub fn unexport_self(&mut self) {
        self.unexport_self = true;
    }

    /// Transfers reply responsibility to the caller, returning `None` if already deferred.
    pub fn defer_reply(&mut self) -> Option<ReplyHandle<S>> {
        if self.reply_taken {
            return None;
        }
        self.reply_taken = true;
        Some(ReplyHandle {
            conn_id: self.conn_id,
            reply_serial: self.serial,
            destination: self.sender.map(str::to_owned),
            no_reply_expected: self.no_reply_expected,
        })
    }
}

/// Trait implemented by exported D-Bus interface handlers on [`ObjectServer`].
pub trait InterfaceHandler<S: RunnerState>: 'static {
    fn call(
        &mut self,
        state: &mut S,
        ctx: &mut CallContext<'_, S>,
        member: &str,
        args: Vec<Value>,
        fds: Vec<OwnedFd>,
    ) -> CallOutcome;

    fn get_property(&self, _state: &S, _name: &str) -> Result<Value, PropertyError> {
        Err(PropertyError::UnknownProperty)
    }

    fn set_property(
        &mut self,
        _state: &mut S,
        _name: &str,
        _value: Value,
    ) -> Result<(), PropertyError> {
        Err(PropertyError::UnknownProperty)
    }

    fn get_all_properties(&self, _state: &S) -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    /// Optional XML body inside `<interface name="...">...</interface>` for `Introspect`.
    fn introspection_xml(&self) -> Option<&str> {
        None
    }
}

/// Server-side `(object_path, interface_name)` dispatcher on top of `DbusConnection`.
pub struct ObjectServer<S: RunnerState> {
    conn_id: DbusConnectionId<S>,
    handlers: BTreeMap<(String, String), Box<dyn InterfaceHandler<S>>>,
}

impl<S: RunnerState> ObjectServer<S> {
    /// Creates an empty `ObjectServer` bound to `conn_id`.
    pub fn new(conn_id: DbusConnectionId<S>) -> Self {
        Self { conn_id, handlers: BTreeMap::new() }
    }

    /// Returns a [`SignalEmitter`] bound to this server's connection.
    pub fn signal_emitter(&self) -> SignalEmitter<S> {
        SignalEmitter::new(self.conn_id)
    }

    /// Exports `handler` at `(path, interface)`, replacing any previous handler for that pair.
    pub fn at(
        &mut self,
        path: impl Into<String>,
        interface: impl Into<String>,
        handler: impl InterfaceHandler<S>,
    ) {
        self.handlers
            .insert((path.into(), interface.into()), Box::new(handler));
    }

    /// Unexports the handler at `(path, interface)`, returning whether one was present.
    pub fn remove(&mut self, path: &str, interface: &str) -> bool {
        self.handlers
            .remove(&(path.to_owned(), interface.to_owned()))
            .is_some()
    }

    /// Returns `true` if at least one interface is exported at `path`.
    pub fn has_path(&self, path: &str) -> bool {
        self.handlers.keys().any(|(p, _)| p == path)
    }

    /// Returns `true` if `interface` is exported at `path`.
    pub fn has_interface(&self, path: &str, interface: &str) -> bool {
        self.handlers
            .contains_key(&(path.to_owned(), interface.to_owned()))
    }

    /// Dispatches an inbound `METHOD_CALL` and sends the resulting reply via `dispatcher`.
    pub fn dispatch_method_call(
        &mut self,
        state: &mut S,
        received: ReceivedMessage,
        dispatcher: &mut Dispatcher<S>,
    ) {
        let msg = received.msg;
        let no_reply_expected = (msg.flags & FLAG_NO_REPLY_EXPECTED) != 0;
        let serial = msg.serial();
        let sender = msg.sender.clone();

        let (Some(path), Some(member)) = (msg.path, msg.member) else {
            self.reply_handle(serial, sender, no_reply_expected).error(
                dispatcher,
                ERR_INVALID_ARGS,
                "method call missing path or member",
            );
            return;
        };

        match msg.interface {
            Some(iface) => {
                let key = (path, iface);
                if let Some((reply_taken, outcome)) = self.invoke_handler(
                    key.clone(),
                    state,
                    dispatcher,
                    serial,
                    sender.as_deref(),
                    no_reply_expected,
                    &member,
                    msg.body,
                    received.fds,
                ) {
                    if reply_taken {
                        return;
                    }
                    send_reply(
                        self.conn_id,
                        serial,
                        sender,
                        no_reply_expected,
                        dispatcher,
                        &member,
                        outcome,
                    );
                } else {
                    let (path, iface) = key;
                    let handle = self.reply_handle(serial, sender, no_reply_expected);
                    if self.has_path(&path) {
                        handle.error(
                            dispatcher,
                            ERR_UNKNOWN_INTERFACE,
                            format!("unknown interface {iface}"),
                        );
                    } else {
                        handle.error(
                            dispatcher,
                            ERR_UNKNOWN_OBJECT,
                            format!("unknown object {path}"),
                        );
                    }
                }
            }
            None => {
                let keys: Vec<(String, String)> = self
                    .handlers
                    .keys()
                    .filter(|(p, _)| p == &path)
                    .cloned()
                    .collect();
                if keys.is_empty() {
                    self.reply_handle(serial, sender, no_reply_expected).error(
                        dispatcher,
                        ERR_UNKNOWN_OBJECT,
                        format!("unknown object {path}"),
                    );
                    return;
                }

                let mut fds_opt = (keys.len() == 1).then_some(received.fds);
                for key in keys {
                    let Some((reply_taken, outcome)) = self.invoke_handler(
                        key,
                        state,
                        dispatcher,
                        serial,
                        sender.as_deref(),
                        no_reply_expected,
                        &member,
                        msg.body.clone(),
                        fds_opt.take().unwrap_or_default(),
                    ) else {
                        continue;
                    };
                    if reply_taken {
                        return;
                    }
                    if !matches!(outcome, CallOutcome::UnknownMethod) {
                        send_reply(
                            self.conn_id,
                            serial,
                            sender,
                            no_reply_expected,
                            dispatcher,
                            &member,
                            outcome,
                        );
                        return;
                    }
                }

                self.reply_handle(serial, sender, no_reply_expected).error(
                    dispatcher,
                    ERR_UNKNOWN_METHOD,
                    format!("unknown method {member}"),
                );
            }
        }
    }

    fn reply_handle(
        &self,
        reply_serial: u32,
        destination: Option<String>,
        no_reply_expected: bool,
    ) -> ReplyHandle<S> {
        ReplyHandle {
            conn_id: self.conn_id,
            reply_serial,
            destination,
            no_reply_expected,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_handler(
        &mut self,
        key: (String, String),
        state: &mut S,
        dispatcher: &mut Dispatcher<S>,
        serial: u32,
        sender: Option<&str>,
        no_reply_expected: bool,
        member: &str,
        body: Vec<Value>,
        fds: Vec<OwnedFd>,
    ) -> Option<(bool, CallOutcome)> {
        // Temporarily remove the handler so `call` can mutate `state` / `ctx` (including self-unexport)
        // without aliasing `self.handlers`.
        let mut handler = self.handlers.remove(&key)?;
        let (reply_taken, unexport_self, outcome) = {
            let mut ctx = CallContext {
                conn_id: self.conn_id,
                dispatcher,
                path: &key.0,
                interface: &key.1,
                serial,
                sender,
                no_reply_expected,
                reply_taken: false,
                unexport_self: false,
            };
            let outcome = handler.call(state, &mut ctx, member, body, fds);
            (ctx.reply_taken, ctx.unexport_self, outcome)
        };
        if !unexport_self && !self.handlers.contains_key(&key) {
            self.handlers.insert(key, handler);
        }
        Some((reply_taken, outcome))
    }
}

fn send_reply<S: RunnerState>(
    conn_id: DbusConnectionId<S>,
    reply_serial: u32,
    destination: Option<String>,
    no_reply_expected: bool,
    dispatcher: &mut Dispatcher<S>,
    member: &str,
    outcome: CallOutcome,
) {
    let handle = ReplyHandle { conn_id, reply_serial, destination, no_reply_expected };
    match outcome {
        CallOutcome::Reply(body) => handle.reply(dispatcher, body),
        CallOutcome::ReplyWithFds { body, fds } => handle.reply_with_fds(dispatcher, body, fds),
        CallOutcome::Error { name, message } => handle.error(dispatcher, name, message),
        CallOutcome::Deferred => handle.error(
            dispatcher,
            ERR_FAILED,
            "handler returned Deferred without calling defer_reply",
        ),
        CallOutcome::UnknownMethod => {
            handle.error(dispatcher, ERR_UNKNOWN_METHOD, format!("unknown method {member}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::{fd::AsRawFd, unix::net::UnixStream};

    use tema_runner::{DefaultShutdown, Dispatcher, RunnerState};

    use {super::*, crate::wire::MessageType};

    #[derive(Default)]
    struct TestState {
        observed_senders: Vec<Option<String>>,
        deferred_reply: Option<ReplyHandle<TestState>>,
    }

    impl RunnerState for TestState {
        type Shutdown = DefaultShutdown;
    }

    struct EchoHandler {
        fail_with: Option<(String, String)>,
    }

    impl InterfaceHandler<TestState> for EchoHandler {
        fn call(
            &mut self,
            state: &mut TestState,
            ctx: &mut CallContext<'_, TestState>,
            member: &str,
            args: Vec<Value>,
            _fds: Vec<OwnedFd>,
        ) -> CallOutcome {
            state.observed_senders.push(ctx.sender().map(str::to_owned));
            match member {
                "Echo" => CallOutcome::Reply(args),
                "ReturnFd" => {
                    let (a, _b) = UnixStream::pair().unwrap();
                    CallOutcome::ReplyWithFds {
                        body: vec![Value::UnixFd(0)],
                        fds: vec![OwnedFd::from(a)],
                    }
                }
                "CustomError" => {
                    let (name, message) = self
                        .fail_with
                        .clone()
                        .unwrap_or_else(|| ("org.example.Error.Boom".into(), "boom".into()));
                    CallOutcome::Error { name, message }
                }
                _ => CallOutcome::UnknownMethod,
            }
        }
    }

    struct SelfClosingHandler;

    impl InterfaceHandler<TestState> for SelfClosingHandler {
        fn call(
            &mut self,
            _state: &mut TestState,
            ctx: &mut CallContext<'_, TestState>,
            member: &str,
            _args: Vec<Value>,
            _fds: Vec<OwnedFd>,
        ) -> CallOutcome {
            match member {
                "Close" => {
                    ctx.unexport_self();
                    CallOutcome::Reply(Vec::new())
                }
                _ => CallOutcome::UnknownMethod,
            }
        }
    }

    struct DeferredHandler;

    impl InterfaceHandler<TestState> for DeferredHandler {
        fn call(
            &mut self,
            state: &mut TestState,
            ctx: &mut CallContext<'_, TestState>,
            member: &str,
            _args: Vec<Value>,
            _fds: Vec<OwnedFd>,
        ) -> CallOutcome {
            match member {
                "Slow" => {
                    let handle = ctx.defer_reply().expect("first defer_reply succeeds");
                    assert!(ctx.defer_reply().is_none(), "second defer_reply returns None");
                    state.deferred_reply = Some(handle);
                    CallOutcome::Deferred
                }
                "ForgotDefer" => CallOutcome::Deferred,
                _ => CallOutcome::UnknownMethod,
            }
        }
    }

    fn received_call(
        serial: u32,
        sender: Option<&str>,
        path: &str,
        interface: Option<&str>,
        member: &str,
        flags: u8,
        body: Vec<Value>,
    ) -> ReceivedMessage {
        let mut msg =
            Message::method_call("org.example.Dest", path, interface.unwrap_or(""), member);
        msg.serial = serial;
        msg.interface = interface.map(str::to_owned);
        msg.sender = sender.map(str::to_owned);
        msg.flags = flags;
        msg.body = body;
        ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_sends(
        dispatcher: &mut Dispatcher<TestState>,
        conn_id: DbusConnectionId<TestState>,
    ) -> Vec<(Message, Vec<OwnedFd>)> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(conn_id)
            .into_iter()
            .map(|action| match action {
                DbusAction::Send { msg, fds } => (msg, fds),
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    #[test]
    fn dispatches_method_call_with_sender_custom_error_and_outbound_fds() {
        let conn_id = DbusConnectionId::<TestState>::new(7);
        let mut server = ObjectServer::new(conn_id);
        server.at(
            "/org/example/Obj",
            "org.example.Echo",
            EchoHandler {
                fail_with: Some(("org.example.Error.Denied".into(), "not allowed".into())),
            },
        );
        let mut state = TestState::default();
        let mut dispatcher = Dispatcher::<TestState>::default();

        // Standard method call with sender and body.
        server.dispatch_method_call(
            &mut state,
            received_call(
                11,
                Some(":1.42"),
                "/org/example/Obj",
                Some("org.example.Echo"),
                "Echo",
                0,
                vec![Value::String("hello".into())],
            ),
            &mut dispatcher,
        );
        // Outbound fd reply.
        server.dispatch_method_call(
            &mut state,
            received_call(
                12,
                Some(":1.42"),
                "/org/example/Obj",
                Some("org.example.Echo"),
                "ReturnFd",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        // Custom error reply.
        server.dispatch_method_call(
            &mut state,
            received_call(
                13,
                Some(":1.99"),
                "/org/example/Obj",
                Some("org.example.Echo"),
                "CustomError",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        // Interface-less dispatch resolves to the matching handler.
        server.dispatch_method_call(
            &mut state,
            received_call(14, None, "/org/example/Obj", None, "Echo", 0, vec![Value::Uint32(99)]),
            &mut dispatcher,
        );
        // Unknown interface on existing path.
        server.dispatch_method_call(
            &mut state,
            received_call(
                15,
                Some(":1.42"),
                "/org/example/Obj",
                Some("org.example.Missing"),
                "Foo",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );

        assert_eq!(
            state.observed_senders,
            vec![
                Some(":1.42".to_string()),
                Some(":1.42".to_string()),
                Some(":1.99".to_string()),
                None,
            ]
        );

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 5);

        assert_eq!(sent[0].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[0].0.reply_serial, Some(11));
        assert_eq!(sent[0].0.destination.as_deref(), Some(":1.42"));
        assert_eq!(sent[0].0.body, vec![Value::String("hello".into())]);
        assert!(sent[0].1.is_empty());

        assert_eq!(sent[1].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[1].0.reply_serial, Some(12));
        assert_eq!(sent[1].0.body, vec![Value::UnixFd(0)]);
        assert_eq!(sent[1].1.len(), 1);
        assert!(sent[1].1[0].as_raw_fd() >= 0);

        assert_eq!(sent[2].0.kind, MessageType::Error);
        assert_eq!(sent[2].0.reply_serial, Some(13));
        assert_eq!(sent[2].0.destination.as_deref(), Some(":1.99"));
        assert_eq!(sent[2].0.error_name.as_deref(), Some("org.example.Error.Denied"));
        assert_eq!(sent[2].0.body, vec![Value::String("not allowed".into())]);

        assert_eq!(sent[3].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[3].0.reply_serial, Some(14));
        assert_eq!(sent[3].0.destination, None);
        assert_eq!(sent[3].0.body, vec![Value::Uint32(99)]);

        assert_eq!(sent[4].0.kind, MessageType::Error);
        assert_eq!(sent[4].0.reply_serial, Some(15));
        assert_eq!(sent[4].0.error_name.as_deref(), Some(ERR_UNKNOWN_INTERFACE));
    }

    #[test]
    fn self_unexport_removes_handler_and_subsequent_call_returns_unknown_object() {
        let conn_id = DbusConnectionId::<TestState>::new(2);
        let mut server = ObjectServer::new(conn_id);
        server.at("/org/example/Req/1", "org.example.Request", SelfClosingHandler);
        assert!(server.has_path("/org/example/Req/1"));
        assert!(server.has_interface("/org/example/Req/1", "org.example.Request"));

        let mut state = TestState::default();
        let mut dispatcher = Dispatcher::<TestState>::default();

        server.dispatch_method_call(
            &mut state,
            received_call(
                1,
                Some(":1.10"),
                "/org/example/Req/1",
                Some("org.example.Request"),
                "Close",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );

        assert!(!server.has_path("/org/example/Req/1"));
        assert!(!server.has_interface("/org/example/Req/1", "org.example.Request"));

        server.dispatch_method_call(
            &mut state,
            received_call(
                2,
                Some(":1.10"),
                "/org/example/Req/1",
                Some("org.example.Request"),
                "Close",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[0].0.reply_serial, Some(1));
        assert_eq!(sent[1].0.kind, MessageType::Error);
        assert_eq!(sent[1].0.reply_serial, Some(2));
        assert_eq!(sent[1].0.error_name.as_deref(), Some(ERR_UNKNOWN_OBJECT));
    }

    #[test]
    fn deferred_reply_handle_sends_reply_later_and_respects_no_reply_expected() {
        let conn_id = DbusConnectionId::<TestState>::new(3);
        let mut server = ObjectServer::new(conn_id);
        server.at("/org/example/Deferred", "org.example.Async", DeferredHandler);

        let mut state = TestState::default();
        let mut dispatcher = Dispatcher::<TestState>::default();

        // Normal deferred call: nothing sent during dispatch, reply sent later via handle.
        server.dispatch_method_call(
            &mut state,
            received_call(
                21,
                Some(":1.77"),
                "/org/example/Deferred",
                Some("org.example.Async"),
                "Slow",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        assert!(take_sends(&mut dispatcher, conn_id).is_empty());

        let handle = state.deferred_reply.take().expect("deferred handle stored");
        handle.reply(&mut dispatcher, vec![Value::Boolean(true)]);
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[0].0.reply_serial, Some(21));
        assert_eq!(sent[0].0.destination.as_deref(), Some(":1.77"));
        assert_eq!(sent[0].0.body, vec![Value::Boolean(true)]);

        // Deferred call with FLAG_NO_REPLY_EXPECTED: resolving handle sends nothing.
        server.dispatch_method_call(
            &mut state,
            received_call(
                22,
                Some(":1.77"),
                "/org/example/Deferred",
                Some("org.example.Async"),
                "Slow",
                FLAG_NO_REPLY_EXPECTED,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        let handle = state.deferred_reply.take().expect("deferred handle stored");
        handle.reply(&mut dispatcher, vec![Value::Uint32(1)]);
        assert!(take_sends(&mut dispatcher, conn_id).is_empty());

        // Returning Deferred without calling defer_reply sends ERR_FAILED.
        server.dispatch_method_call(
            &mut state,
            received_call(
                23,
                Some(":1.77"),
                "/org/example/Deferred",
                Some("org.example.Async"),
                "ForgotDefer",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0.kind, MessageType::Error);
        assert_eq!(sent[0].0.reply_serial, Some(23));
        assert_eq!(sent[0].0.error_name.as_deref(), Some(ERR_FAILED));
    }

    #[test]
    fn signal_emitter_dispatches_signal_to_connection_id() {
        let conn_id = DbusConnectionId::<TestState>::new(99);
        let server = ObjectServer::new(conn_id);
        let emitter = server.signal_emitter();
        let mut dispatcher = Dispatcher::<TestState>::default();

        emitter.emit(
            &mut dispatcher,
            "/org/example/Session",
            "org.example.Session",
            "Closed",
            vec![Value::String("done".into())],
        );

        let (a, _b) = UnixStream::pair().unwrap();
        emitter.emit_with_fds(
            &mut dispatcher,
            "/org/example/Session",
            "org.example.Session",
            "PipeReady",
            vec![Value::UnixFd(0)],
            vec![OwnedFd::from(a)],
        );

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 2);

        assert_eq!(sent[0].0.kind, MessageType::Signal);
        assert_eq!(sent[0].0.path.as_deref(), Some("/org/example/Session"));
        assert_eq!(sent[0].0.interface.as_deref(), Some("org.example.Session"));
        assert_eq!(sent[0].0.member.as_deref(), Some("Closed"));
        assert_eq!(sent[0].0.body, vec![Value::String("done".into())]);
        assert!(sent[0].1.is_empty());

        assert_eq!(sent[1].0.kind, MessageType::Signal);
        assert_eq!(sent[1].0.member.as_deref(), Some("PipeReady"));
        assert_eq!(sent[1].0.body, vec![Value::UnixFd(0)]);
        assert_eq!(sent[1].1.len(), 1);
    }
}
