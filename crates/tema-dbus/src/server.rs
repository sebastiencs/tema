use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    os::fd::OwnedFd,
};

use tema_runner::{Dispatcher, RunnerState};

use crate::{
    blocking::ReceivedMessage,
    connection::{DbusAction, DbusConnectionId},
    wire::{Message, Value, FLAG_NO_REPLY_EXPECTED},
};

pub const PEER_INTERFACE: &str = "org.freedesktop.DBus.Peer";
pub const INTROSPECTABLE_INTERFACE: &str = "org.freedesktop.DBus.Introspectable";
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

const INTROSPECT_DOCTYPE: &str = "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\" \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n";

const STANDARD_INTERFACES_XML: &str = "\
  <interface name=\"org.freedesktop.DBus.Peer\">\n\
    <method name=\"Ping\"/>\n\
    <method name=\"GetMachineId\">\n\
      <arg type=\"s\" name=\"machine_uuid\" direction=\"out\"/>\n\
    </method>\n\
  </interface>\n\
  <interface name=\"org.freedesktop.DBus.Introspectable\">\n\
    <method name=\"Introspect\">\n\
      <arg type=\"s\" name=\"xml_data\" direction=\"out\"/>\n\
    </method>\n\
  </interface>\n\
  <interface name=\"org.freedesktop.DBus.Properties\">\n\
    <method name=\"Get\">\n\
      <arg type=\"s\" name=\"interface_name\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"property_name\" direction=\"in\"/>\n\
      <arg type=\"v\" name=\"value\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"Set\">\n\
      <arg type=\"s\" name=\"interface_name\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"property_name\" direction=\"in\"/>\n\
      <arg type=\"v\" name=\"value\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"GetAll\">\n\
      <arg type=\"s\" name=\"interface_name\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"properties\" direction=\"out\"/>\n\
    </method>\n\
    <signal name=\"PropertiesChanged\">\n\
      <arg type=\"s\" name=\"interface_name\"/>\n\
      <arg type=\"a{sv}\" name=\"changed_properties\"/>\n\
      <arg type=\"as\" name=\"invalidated_properties\"/>\n\
    </signal>\n\
  </interface>\n";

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

    /// Emits an `org.freedesktop.DBus.Properties.PropertiesChanged` signal.
    pub fn properties_changed(
        &self,
        dispatcher: &mut Dispatcher<S>,
        path: impl Into<String>,
        interface: impl Into<String>,
        changed: BTreeMap<String, Value>,
        invalidated: Vec<String>,
    ) {
        let changed_dict = Value::dict_sv(changed.into_iter().collect());
        let invalidated_arr = Value::string_array(invalidated);
        self.emit(
            dispatcher,
            path,
            PROPERTIES_INTERFACE,
            "PropertiesChanged",
            vec![Value::String(interface.into()), changed_dict, invalidated_arr],
        );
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

    fn path_exists_or_is_ancestor(&self, path: &str) -> bool {
        if self.has_path(path) {
            return true;
        }
        if !path.starts_with('/') {
            return false;
        }
        if path == "/" {
            return self.handlers.keys().any(|(p, _)| p.starts_with('/'));
        }
        let prefix = format!("{path}/");
        self.handlers.keys().any(|(p, _)| p.starts_with(&prefix))
    }

    fn child_nodes(&self, path: &str) -> BTreeSet<&str> {
        let mut children = BTreeSet::new();
        let prefix_owned = (path != "/").then(|| format!("{path}/"));
        let prefix = prefix_owned.as_deref().unwrap_or("/");
        for (exported_path, _) in self.handlers.keys() {
            let Some(rest) = exported_path.strip_prefix(prefix) else {
                continue;
            };
            if let Some(child) = rest.split('/').next() {
                if !child.is_empty() {
                    children.insert(child);
                }
            }
        }
        children
    }

    fn build_introspection_xml(&self, path: &str) -> String {
        let mut xml = String::from(INTROSPECT_DOCTYPE);
        xml.push_str("<node>\n");
        if self.has_path(path) {
            xml.push_str(STANDARD_INTERFACES_XML);
            for ((p, iface), handler) in &self.handlers {
                if p != path {
                    continue;
                }
                if let Some(body) = handler.introspection_xml() {
                    xml.push_str(&format!(
                        "  <interface name=\"{iface}\">\n{body}\n  </interface>\n"
                    ));
                } else {
                    xml.push_str(&format!("  <interface name=\"{iface}\"/>\n"));
                }
            }
        }
        for child in self.child_nodes(path) {
            xml.push_str(&format!("  <node name=\"{child}\"/>\n"));
        }
        xml.push_str("</node>\n");
        xml
    }

    fn dispatch_peer(&self, path: &str, member: &str) -> CallOutcome {
        if !self.path_exists_or_is_ancestor(path) {
            return CallOutcome::Error {
                name: ERR_UNKNOWN_OBJECT.to_owned(),
                message: format!("unknown object {path}"),
            };
        }
        match member {
            "Ping" => CallOutcome::Reply(Vec::new()),
            "GetMachineId" => match read_machine_id() {
                Ok(id) => CallOutcome::Reply(vec![Value::String(id)]),
                Err(message) => CallOutcome::Error { name: ERR_FAILED.to_owned(), message },
            },
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn dispatch_introspectable(&self, path: &str, member: &str) -> CallOutcome {
        if !self.path_exists_or_is_ancestor(path) {
            return CallOutcome::Error {
                name: ERR_UNKNOWN_OBJECT.to_owned(),
                message: format!("unknown object {path}"),
            };
        }
        match member {
            "Introspect" => {
                CallOutcome::Reply(vec![Value::String(self.build_introspection_xml(path))])
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn dispatch_properties(
        &mut self,
        state: &mut S,
        path: &str,
        member: &str,
        body: Vec<Value>,
    ) -> CallOutcome {
        if !self.has_path(path) {
            return CallOutcome::Error {
                name: ERR_UNKNOWN_OBJECT.to_owned(),
                message: format!("unknown object {path}"),
            };
        }
        let mut args = body.into_iter();
        match member {
            "Get" => match (args.next(), args.next(), args.next()) {
                (Some(Value::String(iface)), Some(Value::String(prop)), None) => {
                    let Some(handler) = self.handlers.get(&(path.to_owned(), iface.clone())) else {
                        return CallOutcome::Error {
                            name: ERR_UNKNOWN_INTERFACE.to_owned(),
                            message: format!("unknown interface {iface}"),
                        };
                    };
                    match handler.get_property(state, &prop) {
                        Ok(val) => CallOutcome::Reply(vec![Value::Variant(Box::new(val))]),
                        Err(err) => property_error_outcome(&prop, err),
                    }
                }
                _ => CallOutcome::Error {
                    name: ERR_INVALID_ARGS.to_owned(),
                    message: "Properties.Get expects (string interface_name, string property_name)"
                        .to_owned(),
                },
            },
            "Set" => match (args.next(), args.next(), args.next(), args.next()) {
                (
                    Some(Value::String(iface)),
                    Some(Value::String(prop)),
                    Some(Value::Variant(inner)),
                    None,
                ) => {
                    let Some(handler) = self.handlers.get_mut(&(path.to_owned(), iface.clone()))
                    else {
                        return CallOutcome::Error {
                            name: ERR_UNKNOWN_INTERFACE.to_owned(),
                            message: format!("unknown interface {iface}"),
                        };
                    };
                    match handler.set_property(state, &prop, *inner) {
                        Ok(()) => CallOutcome::Reply(Vec::new()),
                        Err(err) => property_error_outcome(&prop, err),
                    }
                }
                _ => CallOutcome::Error {
                    name: ERR_INVALID_ARGS.to_owned(),
                    message: "Properties.Set expects (string interface_name, string property_name, variant value)"
                        .to_owned(),
                },
            },
            "GetAll" => match (args.next(), args.next()) {
                (Some(Value::String(iface)), None) => {
                    let props = if iface.is_empty() {
                        let mut merged = BTreeMap::new();
                        for ((p, _), handler) in &self.handlers {
                            if p == path {
                                merged.extend(handler.get_all_properties(state));
                            }
                        }
                        merged
                    } else if matches!(
                        iface.as_str(),
                        PEER_INTERFACE | INTROSPECTABLE_INTERFACE | PROPERTIES_INTERFACE
                    ) {
                        BTreeMap::new()
                    } else {
                        let Some(handler) = self.handlers.get(&(path.to_owned(), iface.clone()))
                        else {
                            return CallOutcome::Error {
                                name: ERR_UNKNOWN_INTERFACE.to_owned(),
                                message: format!("unknown interface {iface}"),
                            };
                        };
                        handler.get_all_properties(state)
                    };
                    CallOutcome::Reply(vec![Value::dict_sv(props.into_iter().collect())])
                }
                _ => CallOutcome::Error {
                    name: ERR_INVALID_ARGS.to_owned(),
                    message: "Properties.GetAll expects (string interface_name)".to_owned(),
                },
            },
            _ => CallOutcome::UnknownMethod,
        }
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
                match iface.as_str() {
                    PEER_INTERFACE | INTROSPECTABLE_INTERFACE | PROPERTIES_INTERFACE => {
                        let outcome = match iface.as_str() {
                            PEER_INTERFACE => self.dispatch_peer(&path, &member),
                            INTROSPECTABLE_INTERFACE => {
                                self.dispatch_introspectable(&path, &member)
                            }
                            PROPERTIES_INTERFACE => {
                                self.dispatch_properties(state, &path, &member, msg.body)
                            }
                            _ => unreachable!(),
                        };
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
                    _ => {}
                }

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
                if !self.path_exists_or_is_ancestor(&path) {
                    self.reply_handle(serial, sender, no_reply_expected).error(
                        dispatcher,
                        ERR_UNKNOWN_OBJECT,
                        format!("unknown object {path}"),
                    );
                    return;
                }

                let keys: Vec<(String, String)> = self
                    .handlers
                    .keys()
                    .filter(|(p, _)| p == &path)
                    .cloned()
                    .collect();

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

                let outcome = match self.dispatch_peer(&path, &member) {
                    CallOutcome::UnknownMethod => {
                        match self.dispatch_introspectable(&path, &member) {
                            CallOutcome::UnknownMethod if self.has_path(&path) => {
                                self.dispatch_properties(state, &path, &member, msg.body)
                            }
                            other => other,
                        }
                    }
                    other => other,
                };
                send_reply(
                    self.conn_id,
                    serial,
                    sender,
                    no_reply_expected,
                    dispatcher,
                    &member,
                    outcome,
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

fn read_machine_id() -> Result<String, String> {
    for candidate in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(contents) = std::fs::read_to_string(candidate) {
            let trimmed = contents.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    }
    Err("failed to read machine-id from /etc/machine-id or /var/lib/dbus/machine-id".to_owned())
}

fn property_error_outcome(prop: &str, err: PropertyError) -> CallOutcome {
    match err {
        PropertyError::UnknownProperty => CallOutcome::Error {
            name: ERR_UNKNOWN_PROPERTY.to_owned(),
            message: format!("unknown property {prop}"),
        },
        PropertyError::ReadOnly => CallOutcome::Error {
            name: ERR_PROPERTY_READ_ONLY.to_owned(),
            message: format!("property {prop} is read-only"),
        },
        PropertyError::InvalidArgs(message) => {
            CallOutcome::Error { name: ERR_INVALID_ARGS.to_owned(), message }
        }
        PropertyError::Custom { name, message } => CallOutcome::Error { name, message },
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

    struct IntrospectableHandler {
        xml: Option<&'static str>,
    }

    impl InterfaceHandler<TestState> for IntrospectableHandler {
        fn call(
            &mut self,
            _state: &mut TestState,
            _ctx: &mut CallContext<'_, TestState>,
            _member: &str,
            _args: Vec<Value>,
            _fds: Vec<OwnedFd>,
        ) -> CallOutcome {
            CallOutcome::UnknownMethod
        }

        fn introspection_xml(&self) -> Option<&str> {
            self.xml
        }
    }

    struct PropertiesHandler {
        title: String,
        version: u32,
    }

    impl InterfaceHandler<TestState> for PropertiesHandler {
        fn call(
            &mut self,
            _state: &mut TestState,
            _ctx: &mut CallContext<'_, TestState>,
            _member: &str,
            _args: Vec<Value>,
            _fds: Vec<OwnedFd>,
        ) -> CallOutcome {
            CallOutcome::UnknownMethod
        }

        fn get_property(&self, _state: &TestState, name: &str) -> Result<Value, PropertyError> {
            match name {
                "Title" => Ok(Value::String(self.title.clone())),
                "Version" => Ok(Value::Uint32(self.version)),
                "CustomFail" => Err(PropertyError::Custom {
                    name: "org.example.Error.Unavailable".to_owned(),
                    message: "not ready".to_owned(),
                }),
                _ => Err(PropertyError::UnknownProperty),
            }
        }

        fn set_property(
            &mut self,
            _state: &mut TestState,
            name: &str,
            value: Value,
        ) -> Result<(), PropertyError> {
            match name {
                "Title" => match value {
                    Value::String(s) => {
                        self.title = s;
                        Ok(())
                    }
                    _ => Err(PropertyError::InvalidArgs("Title expects string".to_owned())),
                },
                "Version" => Err(PropertyError::ReadOnly),
                _ => Err(PropertyError::UnknownProperty),
            }
        }

        fn get_all_properties(&self, _state: &TestState) -> BTreeMap<String, Value> {
            BTreeMap::from([
                ("Title".to_owned(), Value::String(self.title.clone())),
                ("Version".to_owned(), Value::Uint32(self.version)),
            ])
        }
    }

    struct ExtraPropsHandler {
        enabled: bool,
    }

    impl InterfaceHandler<TestState> for ExtraPropsHandler {
        fn call(
            &mut self,
            _state: &mut TestState,
            _ctx: &mut CallContext<'_, TestState>,
            _member: &str,
            _args: Vec<Value>,
            _fds: Vec<OwnedFd>,
        ) -> CallOutcome {
            CallOutcome::UnknownMethod
        }

        fn get_property(&self, _state: &TestState, name: &str) -> Result<Value, PropertyError> {
            match name {
                "Enabled" => Ok(Value::Boolean(self.enabled)),
                _ => Err(PropertyError::UnknownProperty),
            }
        }

        fn get_all_properties(&self, _state: &TestState) -> BTreeMap<String, Value> {
            BTreeMap::from([("Enabled".to_owned(), Value::Boolean(self.enabled))])
        }
    }

    #[test]
    fn peer_ping_and_get_machine_id_work_on_exported_path() {
        let conn_id = DbusConnectionId::<TestState>::new(10);
        let mut server = ObjectServer::new(conn_id);
        server.at("/org/example/Obj", "org.example.Echo", EchoHandler { fail_with: None });

        let mut state = TestState::default();
        let mut dispatcher = Dispatcher::<TestState>::default();

        // Ping on exported path, ancestor paths, interface-less Ping, unknown path, and GetMachineId.
        server.dispatch_method_call(
            &mut state,
            received_call(
                1,
                Some(":1.5"),
                "/org/example/Obj",
                Some(PEER_INTERFACE),
                "Ping",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(2, Some(":1.5"), "/org", Some(PEER_INTERFACE), "Ping", 0, Vec::new()),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(3, Some(":1.5"), "/", None, "Ping", 0, Vec::new()),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                4,
                Some(":1.5"),
                "/org/other",
                Some(PEER_INTERFACE),
                "Ping",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                5,
                Some(":1.5"),
                "/org/example/Obj",
                Some(PEER_INTERFACE),
                "GetMachineId",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                6,
                Some(":1.5"),
                "/org/example/Obj",
                Some(PEER_INTERFACE),
                "Bogus",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 6);

        assert_eq!(sent[0].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[0].0.reply_serial, Some(1));
        assert!(sent[0].0.body.is_empty());

        assert_eq!(sent[1].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[1].0.reply_serial, Some(2));
        assert!(sent[1].0.body.is_empty());

        assert_eq!(sent[2].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[2].0.reply_serial, Some(3));
        assert!(sent[2].0.body.is_empty());

        assert_eq!(sent[3].0.kind, MessageType::Error);
        assert_eq!(sent[3].0.reply_serial, Some(4));
        assert_eq!(sent[3].0.error_name.as_deref(), Some(ERR_UNKNOWN_OBJECT));

        match read_machine_id() {
            Ok(expected_id) => {
                assert_eq!(sent[4].0.kind, MessageType::MethodReturn);
                assert_eq!(sent[4].0.reply_serial, Some(5));
                assert_eq!(sent[4].0.body, vec![Value::String(expected_id)]);
            }
            Err(_) => {
                assert_eq!(sent[4].0.kind, MessageType::Error);
                assert_eq!(sent[4].0.reply_serial, Some(5));
                assert_eq!(sent[4].0.error_name.as_deref(), Some(ERR_FAILED));
            }
        }

        assert_eq!(sent[5].0.kind, MessageType::Error);
        assert_eq!(sent[5].0.reply_serial, Some(6));
        assert_eq!(sent[5].0.error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));
    }

    #[test]
    fn introspect_lists_interfaces_custom_xml_and_ancestor_child_nodes() {
        let conn_id = DbusConnectionId::<TestState>::new(11);
        let mut server = ObjectServer::new(conn_id);
        server.at(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Screenshot",
            IntrospectableHandler { xml: Some("    <method name=\"Screenshot\"/>") },
        );
        server.at(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Empty",
            IntrospectableHandler { xml: None },
        );
        server.at(
            "/org/freedesktop/portal/desktop/child",
            "org.example.Child",
            IntrospectableHandler { xml: None },
        );
        server.at("/org/other/Thing", "org.example.Thing", IntrospectableHandler { xml: None });

        let mut state = TestState::default();
        let mut dispatcher = Dispatcher::<TestState>::default();

        server.dispatch_method_call(
            &mut state,
            received_call(
                1,
                Some(":1.6"),
                "/",
                Some(INTROSPECTABLE_INTERFACE),
                "Introspect",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                2,
                Some(":1.6"),
                "/org",
                Some(INTROSPECTABLE_INTERFACE),
                "Introspect",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                3,
                Some(":1.6"),
                "/org/freedesktop/portal/desktop",
                None,
                "Introspect",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                4,
                Some(":1.6"),
                "/missing",
                Some(INTROSPECTABLE_INTERFACE),
                "Introspect",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                5,
                Some(":1.6"),
                "/",
                Some(INTROSPECTABLE_INTERFACE),
                "Bogus",
                0,
                Vec::new(),
            ),
            &mut dispatcher,
        );

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 5);

        let Value::String(root_xml) = &sent[0].0.body[0] else {
            panic!("expected XML string for /");
        };
        assert!(root_xml.starts_with(INTROSPECT_DOCTYPE));
        assert!(root_xml.contains("<node name=\"org\"/>"));
        assert!(!root_xml.contains("org.freedesktop.DBus.Properties"));
        assert!(!root_xml.contains("<node name=\"freedesktop\"/>"));

        let Value::String(org_xml) = &sent[1].0.body[0] else {
            panic!("expected XML string for /org");
        };
        assert!(org_xml.contains("<node name=\"freedesktop\"/>"));
        assert!(org_xml.contains("<node name=\"other\"/>"));
        assert!(!org_xml.contains("org.freedesktop.DBus.Properties"));

        let Value::String(desktop_xml) = &sent[2].0.body[0] else {
            panic!("expected XML string for desktop");
        };
        assert!(desktop_xml.contains("<interface name=\"org.freedesktop.DBus.Peer\">"));
        assert!(desktop_xml.contains("<interface name=\"org.freedesktop.DBus.Introspectable\">"));
        assert!(desktop_xml.contains("<interface name=\"org.freedesktop.DBus.Properties\">"));
        assert!(desktop_xml.contains("PropertiesChanged"));
        assert!(desktop_xml.contains(
            "<interface name=\"org.freedesktop.portal.Screenshot\">\n    <method name=\"Screenshot\"/>\n  </interface>"
        ));
        assert!(desktop_xml.contains("<interface name=\"org.freedesktop.portal.Empty\"/>"));
        assert!(desktop_xml.contains("<node name=\"child\"/>"));

        assert_eq!(sent[3].0.kind, MessageType::Error);
        assert_eq!(sent[3].0.error_name.as_deref(), Some(ERR_UNKNOWN_OBJECT));

        assert_eq!(sent[4].0.kind, MessageType::Error);
        assert_eq!(sent[4].0.error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));
    }

    #[test]
    fn properties_get_set_get_all_and_error_mapping() {
        let conn_id = DbusConnectionId::<TestState>::new(12);
        let mut server = ObjectServer::new(conn_id);
        server.at(
            "/org/example/Doc",
            "org.example.Doc",
            PropertiesHandler { title: "Initial".to_owned(), version: 3 },
        );
        server.at("/org/example/Doc", "org.example.Extra", ExtraPropsHandler { enabled: true });

        let mut state = TestState::default();
        let mut dispatcher = Dispatcher::<TestState>::default();

        // 1: Get valid property.
        server.dispatch_method_call(
            &mut state,
            received_call(
                1,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Get",
                0,
                vec![Value::String("org.example.Doc".into()), Value::String("Title".into())],
            ),
            &mut dispatcher,
        );
        // 2: Set valid property.
        server.dispatch_method_call(
            &mut state,
            received_call(
                2,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Set",
                0,
                vec![
                    Value::String("org.example.Doc".into()),
                    Value::String("Title".into()),
                    Value::Variant(Box::new(Value::String("Updated".into()))),
                ],
            ),
            &mut dispatcher,
        );
        // 3: GetAll for specific interface sees updated property.
        server.dispatch_method_call(
            &mut state,
            received_call(
                3,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                0,
                vec![Value::String("org.example.Doc".into())],
            ),
            &mut dispatcher,
        );
        // 4: GetAll with empty interface merges across all interfaces at path.
        server.dispatch_method_call(
            &mut state,
            received_call(
                4,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                0,
                vec![Value::String(String::new())],
            ),
            &mut dispatcher,
        );
        // 5: GetAll for standard built-in interface returns empty dict.
        server.dispatch_method_call(
            &mut state,
            received_call(
                5,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                0,
                vec![Value::String(PROPERTIES_INTERFACE.into())],
            ),
            &mut dispatcher,
        );
        // 6: Unknown property.
        server.dispatch_method_call(
            &mut state,
            received_call(
                6,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Get",
                0,
                vec![Value::String("org.example.Doc".into()), Value::String("Missing".into())],
            ),
            &mut dispatcher,
        );
        // 7: Read-only property on Set.
        server.dispatch_method_call(
            &mut state,
            received_call(
                7,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Set",
                0,
                vec![
                    Value::String("org.example.Doc".into()),
                    Value::String("Version".into()),
                    Value::Variant(Box::new(Value::Uint32(4))),
                ],
            ),
            &mut dispatcher,
        );
        // 8: Handler InvalidArgs on Set (wrong variant type for Title).
        server.dispatch_method_call(
            &mut state,
            received_call(
                8,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Set",
                0,
                vec![
                    Value::String("org.example.Doc".into()),
                    Value::String("Title".into()),
                    Value::Variant(Box::new(Value::Uint32(99))),
                ],
            ),
            &mut dispatcher,
        );
        // 9: Custom error on Get.
        server.dispatch_method_call(
            &mut state,
            received_call(
                9,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Get",
                0,
                vec![Value::String("org.example.Doc".into()), Value::String("CustomFail".into())],
            ),
            &mut dispatcher,
        );
        // 10: Unknown interface.
        server.dispatch_method_call(
            &mut state,
            received_call(
                10,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Get",
                0,
                vec![Value::String("org.example.Nope".into()), Value::String("Title".into())],
            ),
            &mut dispatcher,
        );
        // 11: Malformed Get args.
        server.dispatch_method_call(
            &mut state,
            received_call(
                11,
                Some(":1.8"),
                "/org/example/Doc",
                Some(PROPERTIES_INTERFACE),
                "Get",
                0,
                vec![Value::String("org.example.Doc".into())],
            ),
            &mut dispatcher,
        );
        // 12: Properties on ancestor-only path returns UnknownObject.
        server.dispatch_method_call(
            &mut state,
            received_call(
                12,
                Some(":1.8"),
                "/org",
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                0,
                vec![Value::String(String::new())],
            ),
            &mut dispatcher,
        );
        // 13: Interface-less GetAll on ancestor-only path falls through to UnknownMethod.
        server.dispatch_method_call(
            &mut state,
            received_call(
                13,
                Some(":1.8"),
                "/org",
                None,
                "GetAll",
                0,
                vec![Value::String(String::new())],
            ),
            &mut dispatcher,
        );

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 13);

        assert_eq!(sent[0].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[0].0.body, vec![Value::Variant(Box::new(Value::String("Initial".into())))]);

        assert_eq!(sent[1].0.kind, MessageType::MethodReturn);
        assert!(sent[1].0.body.is_empty());

        assert_eq!(sent[2].0.kind, MessageType::MethodReturn);
        assert_eq!(
            sent[2].0.body,
            vec![Value::dict_sv(vec![
                ("Title".to_owned(), Value::String("Updated".into())),
                ("Version".to_owned(), Value::Uint32(3)),
            ])]
        );

        assert_eq!(sent[3].0.kind, MessageType::MethodReturn);
        assert_eq!(
            sent[3].0.body,
            vec![Value::dict_sv(vec![
                ("Enabled".to_owned(), Value::Boolean(true)),
                ("Title".to_owned(), Value::String("Updated".into())),
                ("Version".to_owned(), Value::Uint32(3)),
            ])]
        );

        assert_eq!(sent[4].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[4].0.body, vec![Value::dict_sv(Vec::new())]);

        assert_eq!(sent[5].0.kind, MessageType::Error);
        assert_eq!(sent[5].0.error_name.as_deref(), Some(ERR_UNKNOWN_PROPERTY));

        assert_eq!(sent[6].0.kind, MessageType::Error);
        assert_eq!(sent[6].0.error_name.as_deref(), Some(ERR_PROPERTY_READ_ONLY));

        assert_eq!(sent[7].0.kind, MessageType::Error);
        assert_eq!(sent[7].0.error_name.as_deref(), Some(ERR_INVALID_ARGS));

        assert_eq!(sent[8].0.kind, MessageType::Error);
        assert_eq!(sent[8].0.error_name.as_deref(), Some("org.example.Error.Unavailable"));
        assert_eq!(sent[8].0.body, vec![Value::String("not ready".into())]);

        assert_eq!(sent[9].0.kind, MessageType::Error);
        assert_eq!(sent[9].0.error_name.as_deref(), Some(ERR_UNKNOWN_INTERFACE));

        assert_eq!(sent[10].0.kind, MessageType::Error);
        assert_eq!(sent[10].0.error_name.as_deref(), Some(ERR_INVALID_ARGS));

        assert_eq!(sent[11].0.kind, MessageType::Error);
        assert_eq!(sent[11].0.error_name.as_deref(), Some(ERR_UNKNOWN_OBJECT));

        assert_eq!(sent[12].0.kind, MessageType::Error);
        assert_eq!(sent[12].0.error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));
    }

    #[test]
    fn properties_changed_signal_encodes_as_expected_wire_format() {
        let conn_id = DbusConnectionId::<TestState>::new(13);
        let server = ObjectServer::new(conn_id);
        let emitter = server.signal_emitter();
        let mut dispatcher = Dispatcher::<TestState>::default();

        let changed = BTreeMap::from([
            ("Count".to_owned(), Value::Uint32(42)),
            ("Title".to_owned(), Value::String("Updated".into())),
        ]);
        let invalidated = vec!["Cache".to_owned()];

        emitter.properties_changed(
            &mut dispatcher,
            "/org/example/Doc",
            "org.example.Doc",
            changed,
            invalidated,
        );

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        let (msg, fds) = &sent[0];
        assert!(fds.is_empty());
        assert_eq!(msg.kind, MessageType::Signal);
        assert_eq!(msg.path.as_deref(), Some("/org/example/Doc"));
        assert_eq!(msg.interface.as_deref(), Some(PROPERTIES_INTERFACE));
        assert_eq!(msg.member.as_deref(), Some("PropertiesChanged"));

        let wire_bytes = msg
            .encode()
            .expect("PropertiesChanged signal encodes cleanly");
        let (decoded, consumed) = Message::decode(&wire_bytes).expect("PropertiesChanged decodes");
        assert_eq!(consumed, wire_bytes.len());
        assert_eq!(
            decoded.body,
            vec![
                Value::String("org.example.Doc".into()),
                Value::dict_sv(vec![
                    ("Count".to_owned(), Value::Uint32(42)),
                    ("Title".to_owned(), Value::String("Updated".into())),
                ]),
                Value::string_array(vec!["Cache".to_owned()]),
            ]
        );
    }
}
