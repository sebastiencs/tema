use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use {
    tema_dbus::{
        server::{
            CallContext, CallOutcome, InterfaceHandler, ObjectServer, PropertyError, ReplyHandle,
        },
        wire::Value,
    },
    tema_runner::{DefaultShutdown, Dispatcher, RunnerState},
};

pub const REQUEST_IFACE: &str = "org.freedesktop.impl.portal.Request";
pub const SESSION_IFACE: &str = "org.freedesktop.impl.portal.Session";
pub const SETTINGS_IFACE: &str = "org.freedesktop.impl.portal.Settings";
pub const INHIBIT_IFACE: &str = "org.freedesktop.impl.portal.Inhibit";
pub const SCREENSHOT_IFACE: &str = "org.freedesktop.impl.portal.Screenshot";
pub const SCREENCAST_IFACE: &str = "org.freedesktop.impl.portal.ScreenCast";
pub const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.impl.portal.RemoteDesktop";
pub const INPUT_CAPTURE_IFACE: &str = "org.freedesktop.impl.portal.InputCapture";
pub const GLOBAL_SHORTCUTS_IFACE: &str = "org.freedesktop.impl.portal.GlobalShortcuts";

pub const PORTAL_ERR_FAILED: &str = "org.freedesktop.portal.Error.Failed";
pub const PORTAL_ERR_NOT_SUPPORTED: &str = "org.freedesktop.portal.Error.NotSupported";

const REQUEST_INTROSPECTION_XML: &str = "    <method name=\"Close\"/>";
const SESSION_INTROSPECTION_XML: &str = "\
    <method name=\"Close\"/>\n\
    <signal name=\"Closed\"/>\n\
    <property name=\"version\" type=\"u\" access=\"read\"/>";

/// Callback invoked when a portal `Request` or `Session` is closed.
pub type CloseCallback = Box<dyn FnOnce() + Send + 'static>;
pub type CloseSlot = Arc<Mutex<Option<CloseCallback>>>;

/// Dispatches a portal permission consent prompt; returns `false` if unavailable.
pub type ConsentDispatchFn =
    Arc<dyn Fn(String, crate::ui::PortalConsentRequest) -> bool + Send + Sync>;
/// Cancels a pending portal permission consent prompt by request handle.
pub type ConsentCancelFn = Arc<dyn Fn(String) + Send + Sync>;

/// Invokes the callback inside `slot` at most once.
pub fn invoke_slot_once(slot: &CloseSlot) {
    if let Some(cb) = slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
        cb();
    }
}

/// Drops any pending callback inside `slot` without invoking it.
pub fn drop_slot_callback(slot: &CloseSlot) {
    let _ = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
}

#[derive(Default)]
struct ObjectRegistryInner {
    requests: HashMap<String, CloseSlot>,
    sessions: HashMap<String, CloseSlot>,
}

/// Tracks active exported `Request` and `Session` paths and their one-shot close callbacks.
#[derive(Clone, Default)]
pub struct PortalObjectRegistry {
    inner: Arc<Mutex<ObjectRegistryInner>>,
}

fn reserve_entry(
    map: &mut HashMap<String, CloseSlot>,
    path: &str,
    on_close: CloseCallback,
) -> Result<CloseSlot, String> {
    if map.contains_key(path) {
        return Err(format!("object already exported at {path}"));
    }
    let slot = Arc::new(Mutex::new(Some(on_close)));
    map.insert(path.to_owned(), Arc::clone(&slot));
    Ok(slot)
}

fn has_entry(map: &HashMap<String, CloseSlot>, path: &str, slot: &CloseSlot) -> bool {
    map.get(path)
        .is_some_and(|existing| Arc::ptr_eq(existing, slot))
}

fn rollback_entry(map: &mut HashMap<String, CloseSlot>, path: &str, slot: &CloseSlot) {
    if has_entry(map, path, slot) {
        map.remove(path);
    }
}

impl PortalObjectRegistry {
    /// Creates an empty portal object registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves a `Request` entry at `path`, rejecting duplicates without clobbering.
    pub fn reserve_request(
        &self,
        path: &str,
        on_close: CloseCallback,
    ) -> Result<CloseSlot, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        reserve_entry(&mut guard.requests, path, on_close)
    }

    /// Reserves a `Session` entry at `path`, rejecting duplicates without clobbering.
    pub fn reserve_session(
        &self,
        path: &str,
        on_close: CloseCallback,
    ) -> Result<CloseSlot, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        reserve_entry(&mut guard.sessions, path, on_close)
    }

    /// Returns `true` iff `path` is registered for `Request` with the exact `slot`.
    pub fn has_request(&self, path: &str, slot: &CloseSlot) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        has_entry(&guard.requests, path, slot)
    }

    /// Returns `true` iff `path` is registered for `Session` with the exact `slot`.
    pub fn has_session(&self, path: &str, slot: &CloseSlot) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        has_entry(&guard.sessions, path, slot)
    }

    /// Removes and returns the `Request` close slot at `path`, if present.
    pub fn remove_request_entry(&self, path: &str) -> Option<CloseSlot> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.requests.remove(path)
    }

    /// Removes and returns the `Session` close slot at `path`, if present.
    pub fn remove_session_entry(&self, path: &str) -> Option<CloseSlot> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.remove(path)
    }

    /// Removes the `Request` entry at `path` only if it matches `slot`.
    pub fn rollback_request(&self, path: &str, slot: &CloseSlot) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        rollback_entry(&mut guard.requests, path, slot);
    }

    /// Removes the `Session` entry at `path` only if it matches `slot`.
    pub fn rollback_session(&self, path: &str, slot: &CloseSlot) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        rollback_entry(&mut guard.sessions, path, slot);
    }

    /// Returns `(active_requests, active_sessions)`.
    pub fn active_counts(&self) -> (usize, usize) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (guard.requests.len(), guard.sessions.len())
    }

    /// Drains all tracked `(path, slot)` pairs for requests and sessions.
    pub fn drain_all(&self) -> (Vec<(String, CloseSlot)>, Vec<(String, CloseSlot)>) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let requests = guard.requests.drain().collect();
        let sessions = guard.sessions.drain().collect();
        (requests, sessions)
    }
}

/// Deferred `ObjectServer` mutations queued inside `InterfaceHandler::call`.
pub enum PortalServerOp {
    ExportRequest { path: String, on_close: CloseSlot },
    ExportSession { path: String, on_close: CloseSlot },
}

/// Pending `Inhibit.Inhibit` call waiting for `org.freedesktop.login1.Manager.Inhibit`.
pub struct PendingLogin1Inhibit {
    pub handle: String,
    pub what: &'static str,
    pub who: String,
    pub why: String,
    pub idle_token: Option<String>,
    pub reply: ReplyHandle<PortalServerState>,
}

/// Runner state shared across portal `InterfaceHandler` implementations.
#[derive(Default)]
pub struct PortalServerState {
    pub registry: PortalObjectRegistry,
    pub pending_ops: VecDeque<PortalServerOp>,
    pub pending_login1_inhibits: VecDeque<PendingLogin1Inhibit>,
    pub pending_screenshots: HashMap<String, ReplyHandle<PortalServerState>>,
    pub pending_screencasts: HashMap<String, ReplyHandle<PortalServerState>>,
    pub pending_remote_desktops: HashMap<String, ReplyHandle<PortalServerState>>,
    pub pending_input_captures: HashMap<String, ReplyHandle<PortalServerState>>,
    pub pending_gs_binds: HashMap<String, ReplyHandle<PortalServerState>>,
    pub pending_gs_configures: HashMap<String, ReplyHandle<PortalServerState>>,
}

impl RunnerState for PortalServerState {
    type Shutdown = DefaultShutdown;
}

impl PortalServerState {
    /// Creates an empty `PortalServerState`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves `path` in the registry and queues exporting a `PortalRequestHandler`.
    pub fn queue_export_request(
        &mut self,
        path: String,
        on_close: CloseCallback,
    ) -> Result<(), String> {
        let slot = self.registry.reserve_request(&path, on_close)?;
        self.pending_ops
            .push_back(PortalServerOp::ExportRequest { path, on_close: slot });
        Ok(())
    }

    /// Cancels a queued `Request` export before `apply_pending_ops`, dropping its callback.
    pub fn cancel_queued_request(&mut self, path: &str) {
        if let Some(slot) = self.registry.remove_request_entry(path) {
            drop_slot_callback(&slot);
        }
        self.pending_ops
            .retain(|op| !matches!(op, PortalServerOp::ExportRequest { path: p, .. } if p == path));
    }

    /// Reserves `path` in the registry and queues exporting a `PortalSessionHandler`.
    pub fn queue_export_session(
        &mut self,
        path: String,
        on_close: CloseCallback,
    ) -> Result<(), String> {
        let slot = self.registry.reserve_session(&path, on_close)?;
        self.pending_ops
            .push_back(PortalServerOp::ExportSession { path, on_close: slot });
        Ok(())
    }

    /// Cancels a queued `Session` export before `apply_pending_ops`, dropping its callback.
    pub fn cancel_queued_session(&mut self, path: &str) {
        if let Some(slot) = self.registry.remove_session_entry(path) {
            drop_slot_callback(&slot);
        }
        self.pending_ops
            .retain(|op| !matches!(op, PortalServerOp::ExportSession { path: p, .. } if p == path));
    }

    /// Removes a completed `Request`, dropping its close callback without invoking it.
    pub fn remove_request(&mut self, server: &mut ObjectServer<Self>, path: &str) {
        self.cancel_queued_request(path);
        server.remove(path, REQUEST_IFACE);
    }

    /// Closes an active `Session` from the backend, emitting `Closed` before unexporting.
    pub fn close_session_from_backend(
        &mut self,
        server: &mut ObjectServer<Self>,
        dispatcher: &mut Dispatcher<Self>,
        path: &str,
    ) {
        if server.has_interface(path, SESSION_IFACE) {
            server
                .signal_emitter()
                .emit(dispatcher, path, SESSION_IFACE, "Closed", vec![]);
        }
        if let Some(slot) = self.registry.remove_session_entry(path) {
            invoke_slot_once(&slot);
        }
        self.pending_ops
            .retain(|op| !matches!(op, PortalServerOp::ExportSession { path: p, .. } if p == path));
        server.remove(path, SESSION_IFACE);
    }

    /// Clears pending ops, invokes every remaining close callback once, and unexports all objects.
    pub fn close_all(&mut self, server: &mut ObjectServer<Self>) {
        self.pending_ops.clear();
        let (requests, sessions) = self.registry.drain_all();
        for (path, slot) in requests {
            invoke_slot_once(&slot);
            server.remove(&path, REQUEST_IFACE);
        }
        for (path, slot) in sessions {
            invoke_slot_once(&slot);
            server.remove(&path, SESSION_IFACE);
        }
    }

    /// Applies queued `ExportRequest` and `ExportSession` ops whose reservations are still active.
    pub fn apply_pending_ops(&mut self, server: &mut ObjectServer<Self>) {
        while let Some(op) = self.pending_ops.pop_front() {
            match op {
                PortalServerOp::ExportRequest { path, on_close } => {
                    if self.registry.has_request(&path, &on_close) {
                        server.at(path, REQUEST_IFACE, PortalRequestHandler::new(on_close));
                    }
                }
                PortalServerOp::ExportSession { path, on_close } => {
                    if self.registry.has_session(&path, &on_close) {
                        server.at(path, SESSION_IFACE, PortalSessionHandler::new(on_close));
                    }
                }
            }
        }
    }
}

/// `org.freedesktop.impl.portal.Request` handler exported on `ObjectServer`.
pub struct PortalRequestHandler {
    on_close: CloseSlot,
}

impl PortalRequestHandler {
    pub fn new(on_close: CloseSlot) -> Self {
        Self { on_close }
    }
}

impl InterfaceHandler<PortalServerState> for PortalRequestHandler {
    fn call(
        &mut self,
        state: &mut PortalServerState,
        ctx: &mut CallContext<'_, PortalServerState>,
        member: &str,
        _args: Vec<Value>,
        _fds: Vec<OwnedFd>,
    ) -> CallOutcome {
        match member {
            "Close" => {
                state.registry.remove_request_entry(ctx.path());
                invoke_slot_once(&self.on_close);
                ctx.unexport_self();
                CallOutcome::Reply(vec![])
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(REQUEST_INTROSPECTION_XML)
    }
}

/// `org.freedesktop.impl.portal.Session` handler exported on `ObjectServer` (version = 1).
pub struct PortalSessionHandler {
    on_close: CloseSlot,
}

impl PortalSessionHandler {
    pub fn new(on_close: CloseSlot) -> Self {
        Self { on_close }
    }
}

impl InterfaceHandler<PortalServerState> for PortalSessionHandler {
    fn call(
        &mut self,
        state: &mut PortalServerState,
        ctx: &mut CallContext<'_, PortalServerState>,
        member: &str,
        _args: Vec<Value>,
        _fds: Vec<OwnedFd>,
    ) -> CallOutcome {
        match member {
            "Close" => {
                state.registry.remove_session_entry(ctx.path());
                invoke_slot_once(&self.on_close);
                ctx.unexport_self();
                CallOutcome::Reply(vec![])
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn get_property(&self, _state: &PortalServerState, name: &str) -> Result<Value, PropertyError> {
        match name {
            "version" => Ok(Value::Uint32(1)),
            _ => Err(PropertyError::UnknownProperty),
        }
    }

    fn get_all_properties(&self, _state: &PortalServerState) -> BTreeMap<String, Value> {
        BTreeMap::from([("version".to_string(), Value::Uint32(1))])
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(SESSION_INTROSPECTION_XML)
    }
}

/// Strips nested `Value::Variant` wrappers and returns the innermost `Value`.
pub fn unwrap_variant(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner;
    }
    v
}

/// Extracts an object path (or string) argument at `idx`.
pub fn arg_object_path(body: &[Value], idx: usize) -> Option<&str> {
    match body.get(idx)? {
        Value::ObjectPath(s) | Value::String(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Extracts a string argument at `idx`.
pub fn arg_str(body: &[Value], idx: usize) -> Option<&str> {
    match body.get(idx)? {
        Value::String(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Extracts a `u32` argument at `idx`.
pub fn arg_u32(body: &[Value], idx: usize) -> Option<u32> {
    match body.get(idx)? {
        Value::Uint32(n) => Some(*n),
        _ => None,
    }
}

/// Extracts a string array (`as`) argument at `idx`.
pub fn arg_string_array(body: &[Value], idx: usize) -> Option<Vec<String>> {
    let Value::Array { elem_sig, items } = body.get(idx)? else {
        return None;
    };
    if elem_sig != "s" {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(s) = item else {
            return None;
        };
        out.push(s.clone());
    }
    Some(out)
}

fn parse_vardict<'a>(val: &'a Value) -> Option<HashMap<&'a str, &'a Value>> {
    let Value::Array { elem_sig, items } = val else {
        return None;
    };
    if elem_sig != "{sv}" {
        return None;
    }
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = key.as_ref() else {
            return None;
        };
        let Value::Variant(v) = val.as_ref() else {
            return None;
        };
        map.insert(k.as_str(), unwrap_variant(v));
    }
    Some(map)
}

/// Extracts a `a{sv}` dictionary at `idx`, unwrapping nested variant values.
pub fn arg_vardict<'a>(body: &'a [Value], idx: usize) -> Option<HashMap<&'a str, &'a Value>> {
    parse_vardict(body.get(idx)?)
}

/// Extracts an array of `a{sv}` dictionaries (`aa{sv}`) at `idx`, unwrapping nested variant values.
pub fn arg_vardict_array<'a>(
    body: &'a [Value],
    idx: usize,
) -> Option<Vec<HashMap<&'a str, &'a Value>>> {
    let Value::Array { elem_sig, items } = body.get(idx)? else {
        return None;
    };
    if elem_sig != "a{sv}" {
        return None;
    }
    items.iter().map(parse_vardict).collect()
}

/// Encodes a standard `(ua{sv})` portal response body.
pub fn portal_response_body(code: u32, results: Vec<(String, Value)>) -> Vec<Value> {
    vec![Value::Uint32(code), Value::dict_sv(results)]
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tema_dbus::{
        connection::{DbusAction, DbusConnectionId},
        server::{
            ERR_UNKNOWN_METHOD, ERR_UNKNOWN_OBJECT, ERR_UNKNOWN_PROPERTY, INTROSPECTABLE_INTERFACE,
            PROPERTIES_INTERFACE,
        },
        wire::{Message, MessageType},
        ReceivedMessage,
    };

    use super::*;

    struct DropCounter(Arc<AtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn received_call(
        serial: u32,
        path: &str,
        interface: Option<&str>,
        member: &str,
        body: Vec<Value>,
    ) -> ReceivedMessage {
        let mut msg = Message::method_call(
            "org.freedesktop.impl.portal.desktop.tema",
            path,
            interface.unwrap_or(""),
            member,
        );
        msg.serial = serial;
        msg.interface = interface.map(str::to_owned);
        msg.sender = Some(":1.42".to_string());
        msg.body = body;
        ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_sends(
        dispatcher: &mut Dispatcher<PortalServerState>,
        conn_id: DbusConnectionId<PortalServerState>,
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
    fn request_close_invokes_callback_once_and_unexports_self() {
        let conn_id = DbusConnectionId::<PortalServerState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let path = "/org/freedesktop/portal/desktop/request/1/r1";
        let closed = Arc::new(AtomicUsize::new(0));
        let closed_cb = Arc::clone(&closed);
        state
            .queue_export_request(
                path.to_string(),
                Box::new(move || {
                    closed_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        state.apply_pending_ops(&mut server);

        assert_eq!(state.registry.active_counts(), (1, 0));
        assert!(server.has_interface(path, REQUEST_IFACE));

        server.dispatch_method_call(
            &mut state,
            received_call(1, path, Some(INTROSPECTABLE_INTERFACE), "Introspect", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(2, path, Some(REQUEST_IFACE), "Bogus", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(3, path, Some(REQUEST_IFACE), "Close", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(4, path, Some(REQUEST_IFACE), "Close", vec![]),
            &mut dispatcher,
        );

        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(state.registry.active_counts(), (0, 0));
        assert!(!server.has_path(path));

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 4);

        let Value::String(xml) = &sent[0].body[0] else {
            panic!("expected introspection xml string");
        };
        assert!(xml.contains("<method name=\"Close\"/>"));

        assert_eq!(sent[1].kind, MessageType::Error);
        assert_eq!(sent[1].error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));

        assert_eq!(sent[2].kind, MessageType::MethodReturn);
        assert_eq!(sent[2].reply_serial, Some(3));
        assert!(sent[2].body.is_empty());

        assert_eq!(sent[3].kind, MessageType::Error);
        assert_eq!(sent[3].reply_serial, Some(4));
        assert_eq!(sent[3].error_name.as_deref(), Some(ERR_UNKNOWN_OBJECT));
    }

    #[test]
    fn session_version_property_and_close_unexports_self() {
        let conn_id = DbusConnectionId::<PortalServerState>::new(2);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let path = "/org/freedesktop/portal/desktop/session/1/s1";
        let closed = Arc::new(AtomicUsize::new(0));
        let closed_cb = Arc::clone(&closed);
        state
            .queue_export_session(
                path.to_string(),
                Box::new(move || {
                    closed_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        state.apply_pending_ops(&mut server);

        assert_eq!(state.registry.active_counts(), (0, 1));
        assert!(server.has_interface(path, SESSION_IFACE));

        server.dispatch_method_call(
            &mut state,
            received_call(
                1,
                path,
                Some(PROPERTIES_INTERFACE),
                "Get",
                vec![Value::String(SESSION_IFACE.into()), Value::String("version".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                2,
                path,
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                vec![Value::String(SESSION_IFACE.into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(
                3,
                path,
                Some(PROPERTIES_INTERFACE),
                "Get",
                vec![Value::String(SESSION_IFACE.into()), Value::String("missing".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(4, path, Some(INTROSPECTABLE_INTERFACE), "Introspect", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_call(5, path, Some(SESSION_IFACE), "Close", vec![]),
            &mut dispatcher,
        );

        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(state.registry.active_counts(), (0, 0));
        assert!(!server.has_path(path));

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 5);

        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].body, vec![Value::Variant(Box::new(Value::Uint32(1)))]);

        assert_eq!(sent[1].kind, MessageType::MethodReturn);
        assert_eq!(
            sent[1].body,
            vec![Value::dict_sv(vec![("version".to_string(), Value::Uint32(1))])]
        );

        assert_eq!(sent[2].kind, MessageType::Error);
        assert_eq!(sent[2].error_name.as_deref(), Some(ERR_UNKNOWN_PROPERTY));

        let Value::String(xml) = &sent[3].body[0] else {
            panic!("expected introspection xml string");
        };
        assert!(xml.contains("<method name=\"Close\"/>"));
        assert!(xml.contains("<signal name=\"Closed\"/>"));
        assert!(xml.contains("<property name=\"version\" type=\"u\" access=\"read\"/>"));

        assert_eq!(sent[4].kind, MessageType::MethodReturn);
        assert_eq!(sent[4].reply_serial, Some(5));
        assert!(sent[4].body.is_empty());
    }

    #[test]
    fn remove_request_and_cancel_queued_request_drop_callback_without_invoking() {
        let conn_id = DbusConnectionId::<PortalServerState>::new(3);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();

        let queued_invoked = Arc::new(AtomicUsize::new(0));
        let queued_dropped = Arc::new(AtomicUsize::new(0));
        let queued_invoked_cb = Arc::clone(&queued_invoked);
        let queued_guard = DropCounter(Arc::clone(&queued_dropped));
        let queued_path = "/org/freedesktop/portal/desktop/request/1/queued";
        state
            .queue_export_request(
                queued_path.to_string(),
                Box::new(move || {
                    let _keep = &queued_guard;
                    queued_invoked_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        assert_eq!(state.pending_ops.len(), 1);
        state.cancel_queued_request(queued_path);
        assert!(state.pending_ops.is_empty());
        assert_eq!(state.registry.active_counts(), (0, 0));
        assert_eq!(queued_invoked.load(Ordering::SeqCst), 0);
        assert_eq!(queued_dropped.load(Ordering::SeqCst), 1);

        state.apply_pending_ops(&mut server);
        assert!(!server.has_path(queued_path));

        let exported_invoked = Arc::new(AtomicUsize::new(0));
        let exported_dropped = Arc::new(AtomicUsize::new(0));
        let exported_invoked_cb = Arc::clone(&exported_invoked);
        let exported_guard = DropCounter(Arc::clone(&exported_dropped));
        let exported_path = "/org/freedesktop/portal/desktop/request/1/exported";
        state
            .queue_export_request(
                exported_path.to_string(),
                Box::new(move || {
                    let _keep = &exported_guard;
                    exported_invoked_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(exported_path, REQUEST_IFACE));

        state.remove_request(&mut server, exported_path);
        assert!(!server.has_path(exported_path));
        assert_eq!(state.registry.active_counts(), (0, 0));
        assert_eq!(exported_invoked.load(Ordering::SeqCst), 0);
        assert_eq!(exported_dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn close_session_from_backend_emits_closed_signal_invokes_callback_and_unexports() {
        let conn_id = DbusConnectionId::<PortalServerState>::new(4);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let sess_path = "/org/freedesktop/portal/desktop/session/1/backend";
        let closed = Arc::new(AtomicUsize::new(0));
        let closed_cb = Arc::clone(&closed);
        state
            .queue_export_session(
                sess_path.to_string(),
                Box::new(move || {
                    closed_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(sess_path, SESSION_IFACE));

        state.close_session_from_backend(&mut server, &mut dispatcher, sess_path);

        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(state.registry.active_counts(), (0, 0));
        assert!(!server.has_path(sess_path));

        let sent = take_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, MessageType::Signal);
        assert_eq!(sent[0].path.as_deref(), Some(sess_path));
        assert_eq!(sent[0].interface.as_deref(), Some(SESSION_IFACE));
        assert_eq!(sent[0].member.as_deref(), Some("Closed"));
        assert!(sent[0].body.is_empty());
    }

    #[test]
    fn duplicate_reserve_rejected_and_close_all_drains_everything_including_pending_ops() {
        let conn_id = DbusConnectionId::<PortalServerState>::new(5);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();

        let dup_req_path = "/org/freedesktop/portal/desktop/request/1/dup";
        let first_req_calls = Arc::new(AtomicUsize::new(0));
        let first_req_cb = Arc::clone(&first_req_calls);
        let first_slot = state
            .registry
            .reserve_request(
                dup_req_path,
                Box::new(move || {
                    first_req_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();

        let dup_calls = Arc::new(AtomicUsize::new(0));
        let dup_cb = Arc::clone(&dup_calls);
        let err = state
            .registry
            .reserve_request(
                dup_req_path,
                Box::new(move || {
                    dup_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .err()
            .expect("duplicate reserve_request should fail");
        assert!(err.contains("object already exported"));
        assert_eq!(state.registry.active_counts(), (1, 0));

        // Rollback with a mismatched slot must not touch the original entry.
        let other_slot: CloseSlot = Arc::new(Mutex::new(Some(Box::new(|| {}))));
        state.registry.rollback_request(dup_req_path, &other_slot);
        assert!(state.registry.has_request(dup_req_path, &first_slot));
        state.registry.rollback_request(dup_req_path, &first_slot);
        assert_eq!(state.registry.active_counts(), (0, 0));

        // Duplicate session reserve rejected without clobbering.
        let dup_sess_path = "/org/freedesktop/portal/desktop/session/1/dup";
        let sess_slot = state
            .registry
            .reserve_session(dup_sess_path, Box::new(|| {}))
            .unwrap();
        assert!(state
            .registry
            .reserve_session(dup_sess_path, Box::new(|| {}))
            .is_err());
        state.registry.rollback_session(dup_sess_path, &other_slot);
        assert!(state.registry.has_session(dup_sess_path, &sess_slot));
        state.registry.rollback_session(dup_sess_path, &sess_slot);
        assert_eq!(state.registry.active_counts(), (0, 0));

        // Mix exported and queued requests & sessions, then close_all.
        let total_closed = Arc::new(AtomicUsize::new(0));
        let bump = || {
            let c = Arc::clone(&total_closed);
            Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }) as CloseCallback
        };

        let exp_req = "/org/freedesktop/portal/desktop/request/1/exp";
        let exp_sess = "/org/freedesktop/portal/desktop/session/1/exp";
        state
            .queue_export_request(exp_req.to_string(), bump())
            .unwrap();
        state
            .queue_export_session(exp_sess.to_string(), bump())
            .unwrap();
        state.apply_pending_ops(&mut server);

        let pend_req = "/org/freedesktop/portal/desktop/request/1/pend";
        let pend_sess = "/org/freedesktop/portal/desktop/session/1/pend";
        state
            .queue_export_request(pend_req.to_string(), bump())
            .unwrap();
        state
            .queue_export_session(pend_sess.to_string(), bump())
            .unwrap();
        assert!(state
            .queue_export_request(pend_req.to_string(), bump())
            .is_err());
        assert!(state
            .queue_export_session(pend_sess.to_string(), bump())
            .is_err());

        assert_eq!(state.registry.active_counts(), (2, 2));
        assert_eq!(state.pending_ops.len(), 2);

        state.close_all(&mut server);
        assert_eq!(total_closed.load(Ordering::SeqCst), 4);
        assert_eq!(state.registry.active_counts(), (0, 0));
        assert!(state.pending_ops.is_empty());
        assert!(!server.has_path(exp_req));
        assert!(!server.has_path(exp_sess));

        // Applying after close_all must not export anything.
        state.apply_pending_ops(&mut server);
        assert!(!server.has_path(pend_req));
        assert!(!server.has_path(pend_sess));
        assert_eq!(dup_calls.load(Ordering::SeqCst), 0);
        assert_eq!(first_req_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn value_arg_helpers_decode_valid_and_reject_invalid_inputs() {
        let nested = Value::Variant(Box::new(Value::Variant(Box::new(Value::Uint32(7)))));
        assert_eq!(unwrap_variant(&nested), &Value::Uint32(7));

        let body = vec![
            Value::ObjectPath("/org/example/Obj".into()),
            Value::String("app.id".into()),
            Value::Uint32(42),
            Value::string_array(vec!["org.freedesktop.*".into()]),
            Value::dict_sv(vec![
                ("reason".into(), Value::String("busy".into())),
                ("nested".into(), Value::Variant(Box::new(Value::Boolean(true)))),
            ]),
        ];

        assert_eq!(arg_object_path(&body, 0), Some("/org/example/Obj"));
        assert_eq!(arg_object_path(&body, 1), Some("app.id"));
        assert_eq!(arg_object_path(&body, 2), None);
        assert_eq!(arg_str(&body, 1), Some("app.id"));
        assert_eq!(arg_str(&body, 0), None);
        assert_eq!(arg_u32(&body, 2), Some(42));
        assert_eq!(arg_u32(&body, 1), None);
        assert_eq!(arg_string_array(&body, 3), Some(vec!["org.freedesktop.*".to_string()]));
        assert_eq!(arg_string_array(&body, 4), None);

        let dict = arg_vardict(&body, 4).unwrap();
        assert_eq!(dict.get("reason"), Some(&&Value::String("busy".into())));
        assert_eq!(dict.get("nested"), Some(&&Value::Boolean(true)));

        let bad_dict = vec![Value::Array {
            elem_sig: "{sv}".into(),
            items: vec![Value::DictEntry(
                Box::new(Value::String("k".into())),
                Box::new(Value::Uint32(1)),
            )],
        }];
        assert!(arg_vardict(&bad_dict, 0).is_none());

        assert_eq!(
            portal_response_body(0, vec![("uri".into(), Value::String("file:///a.png".into()))]),
            vec![
                Value::Uint32(0),
                Value::dict_sv(vec![("uri".into(), Value::String("file:///a.png".into()))]),
            ]
        );
    }

    #[test]
    fn cancel_queued_session_drops_callback_without_invoking_and_skips_export() {
        let conn_id = DbusConnectionId::<PortalServerState>::new(6);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();

        let invoked = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let invoked_cb = Arc::clone(&invoked);
        let guard = DropCounter(Arc::clone(&dropped));

        let queued_path = "/org/freedesktop/portal/desktop/session/1/queued";
        let kept_path = "/org/freedesktop/portal/desktop/session/1/kept";
        state
            .queue_export_session(
                queued_path.to_string(),
                Box::new(move || {
                    let _keep = &guard;
                    invoked_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        state
            .queue_export_session(kept_path.to_string(), Box::new(|| {}))
            .unwrap();
        assert_eq!(state.pending_ops.len(), 2);

        state.cancel_queued_session(queued_path);
        assert_eq!(state.pending_ops.len(), 1);
        assert_eq!(state.registry.active_counts(), (0, 1));
        assert_eq!(invoked.load(Ordering::SeqCst), 0);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);

        state.apply_pending_ops(&mut server);
        assert!(!server.has_path(queued_path));
        assert!(server.has_interface(kept_path, SESSION_IFACE));
    }

    #[test]
    fn arg_vardict_array_decodes_valid_and_rejects_malformed() {
        let body = vec![
            Value::Array {
                elem_sig: "a{sv}".into(),
                items: vec![
                    Value::dict_sv(vec![
                        ("id".into(), Value::String("toggle".into())),
                        ("nested".into(), Value::Variant(Box::new(Value::Uint32(9)))),
                    ]),
                    Value::dict_sv(vec![("barrier_id".into(), Value::Uint32(1))]),
                ],
            },
            Value::Array { elem_sig: "a{sv}".into(), items: vec![] },
            Value::Array { elem_sig: "{sv}".into(), items: vec![] },
            Value::Array {
                elem_sig: "a{sv}".into(),
                items: vec![Value::Array {
                    elem_sig: "{sv}".into(),
                    items: vec![Value::DictEntry(
                        Box::new(Value::String("bad".into())),
                        Box::new(Value::Uint32(1)),
                    )],
                }],
            },
            Value::Array {
                elem_sig: "a{sv}".into(),
                items: vec![Value::String("not-a-dict".into())],
            },
        ];

        let parsed = arg_vardict_array(&body, 0).expect("valid aa{sv}");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].get("id"), Some(&&Value::String("toggle".into())));
        assert_eq!(parsed[0].get("nested"), Some(&&Value::Uint32(9)));
        assert_eq!(parsed[1].get("barrier_id"), Some(&&Value::Uint32(1)));

        assert_eq!(arg_vardict_array(&body, 1).expect("empty aa{sv}").len(), 0);
        assert!(arg_vardict_array(&body, 2).is_none());
        assert!(arg_vardict_array(&body, 3).is_none());
        assert!(arg_vardict_array(&body, 4).is_none());
        assert!(arg_vardict_array(&body, 5).is_none());
    }
}
