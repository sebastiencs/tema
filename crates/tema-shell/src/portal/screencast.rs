use std::{
    collections::{BTreeMap, HashMap},
    os::fd::{AsRawFd, OwnedFd},
    sync::{Arc, Mutex},
};

use {
    serde::{Deserialize, Serialize},
    tema_dbus::{
        server::{
            CallContext, CallOutcome, InterfaceHandler, ObjectServer, PropertyError, ERR_FAILED,
            ERR_INVALID_ARGS,
        },
        wire::Value,
    },
    tema_runner::Dispatcher,
    zbus::{
        wire::{Array, Str, Structure},
        OwnedVariant, Variant,
    },
};

use super::{
    request::{CloseCallback, PortalRegistry},
    server::{
        arg_object_path, arg_str, arg_vardict, portal_response_body,
        CloseCallback as ServerCloseCallback, PortalServerState,
    },
    PortalResponse, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
};

pub const SOURCE_TYPE_MONITOR: u32 = 1;
pub const SOURCE_TYPE_WINDOW: u32 = 2;

pub const CURSOR_MODE_HIDDEN: u32 = 1;
pub const CURSOR_MODE_EMBEDDED: u32 = 2;
pub const CURSOR_MODE_METADATA: u32 = 4;

pub const RESTORE_VENDOR: &str = "tema";
pub const RESTORE_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScreenCastSourceTarget {
    Monitor { output_name: String },
    Window { identifier: String, app_id: String, title: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSourceDescriptor {
    pub sources: Vec<ScreenCastSourceTarget>,
    pub cursor_mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedStreamInfo {
    pub node_id: u32,
    pub source_type: u32,
    pub position: Option<(i32, i32)>,
    pub size: (i32, i32),
    pub mapping_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenCastSelectOptions {
    pub source_types: u32,
    pub multiple: bool,
    pub cursor_mode: u32,
    pub persist_mode: u32,
    pub restore_data: Option<RestoreSourceDescriptor>,
}

impl Default for ScreenCastSelectOptions {
    fn default() -> Self {
        Self {
            source_types: SOURCE_TYPE_MONITOR,
            multiple: false,
            cursor_mode: CURSOR_MODE_HIDDEN,
            persist_mode: 0,
            restore_data: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScreenCastSessionEntry {
    pub session_handle: zbus::OwnedObjectPath,
    pub app_id: String,
    pub options: ScreenCastSelectOptions,
    pub sources_selected: bool,
}

/// Shared session state so M5's `RemoteDesktop` can read/start paired `ScreenCast`
/// selections on the same `session_handle`.
#[derive(Clone, Default)]
pub struct ScreenCastSessionStore {
    inner: Arc<Mutex<HashMap<String, ScreenCastSessionEntry>>>,
}

impl ScreenCastSessionStore {
    /// Creates an empty `ScreenCast` session store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a newly created session if `session_handle` is not already present.
    pub fn insert_session(&self, session_handle: zbus::OwnedObjectPath, app_id: String) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let key = session_handle.as_str().to_string();
        if guard.contains_key(&key) {
            return false;
        }
        guard.insert(
            key,
            ScreenCastSessionEntry {
                session_handle,
                app_id,
                options: ScreenCastSelectOptions::default(),
                sources_selected: false,
            },
        );
        true
    }

    /// Updates `SelectSources` options for an existing session; returns `false` if unknown.
    pub fn update_select_options(
        &self,
        session_handle: &zbus::ObjectPath<'_>,
        options: ScreenCastSelectOptions,
    ) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(session_handle.as_str()) else {
            return false;
        };
        entry.options = options;
        entry.sources_selected = true;
        true
    }

    /// Returns a snapshot of the session entry for `session_handle`, if present.
    pub fn get_session(
        &self,
        session_handle: &zbus::ObjectPath<'_>,
    ) -> Option<ScreenCastSessionEntry> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.get(session_handle.as_str()).cloned()
    }

    /// Removes and returns the session entry for `session_handle`, if present.
    pub fn remove_session(
        &self,
        session_handle: &zbus::ObjectPath<'_>,
    ) -> Option<ScreenCastSessionEntry> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(session_handle.as_str())
    }
}

pub enum ScreenCastWork {
    StartSession {
        handle: String,
        session_handle: String,
        app_id: String,
        options: ScreenCastSelectOptions,
        reply_tx: async_channel::Sender<ScreenCastStartReply>,
    },
    CancelRequest {
        handle: String,
    },
    StopSession {
        session_handle: String,
    },
}

#[derive(Clone, Debug)]
pub enum ScreenCastStartReply {
    Started {
        streams: Vec<StartedStreamInfo>,
        restore_descriptor: Option<RestoreSourceDescriptor>,
        effective_persist_mode: u32,
    },
    Cancelled,
    Error(String),
}

fn unwrap_variant<'a, 'b>(mut v: &'a Variant<'b>) -> &'a Variant<'b> {
    while let Variant::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

/// Encodes a [`RestoreSourceDescriptor`] into the `(suv)` `restore_data` D-Bus variant.
pub fn encode_restore_data(desc: &RestoreSourceDescriptor) -> OwnedVariant {
    let json = serde_json::to_string(desc).expect("RestoreSourceDescriptor serializes to JSON");
    let data_variant = Variant::Variant(Box::new(Variant::Str(Str::from(json))));
    let structure = Structure::builder()
        .add_field(RESTORE_VENDOR)
        .add_field(RESTORE_VERSION)
        .append_field(data_variant)
        .build()
        .expect("valid restore_data structure");
    OwnedVariant::try_from(structure).expect("valid restore_data OwnedVariant")
}

/// Decodes a `(suv)` `restore_data` D-Bus variant, returning `None` on foreign vendor,
/// unsupported version, wrong D-Bus shape, or invalid JSON.
pub fn decode_restore_data(val: &OwnedVariant) -> Option<RestoreSourceDescriptor> {
    let Variant::Structure(structure) = unwrap_variant(val) else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() != 3 {
        return None;
    }

    let vendor = <&str>::try_from(unwrap_variant(&fields[0])).ok()?;
    if vendor != RESTORE_VENDOR {
        return None;
    }

    let version = u32::try_from(unwrap_variant(&fields[1])).ok()?;
    if version != RESTORE_VERSION {
        return None;
    }

    let json = <&str>::try_from(unwrap_variant(&fields[2])).ok()?;
    serde_json::from_str(json).ok()
}

/// Encodes started PipeWire streams as the `a(ua{sv})` `streams` result variant,
/// omitting `position` when `None` and omitting `mapping_id` when empty.
pub fn encode_streams_variant(streams: &[StartedStreamInfo]) -> OwnedVariant {
    let entries: Vec<(u32, HashMap<String, OwnedVariant>)> = streams
        .iter()
        .map(|stream| {
            let mut props = HashMap::new();
            props.insert("source_type".to_string(), OwnedVariant::from(stream.source_type));
            props.insert(
                "size".to_string(),
                OwnedVariant::try_from(Structure::from(stream.size)).expect("valid stream size"),
            );
            if let Some(pos) = stream.position {
                props.insert(
                    "position".to_string(),
                    OwnedVariant::try_from(Structure::from(pos)).expect("valid stream position"),
                );
            }
            if !stream.mapping_id.is_empty() {
                props.insert(
                    "mapping_id".to_string(),
                    OwnedVariant::from(Str::from(stream.mapping_id.clone())),
                );
            }
            (stream.node_id, props)
        })
        .collect();

    OwnedVariant::try_from(Array::from(entries)).expect("valid streams array")
}

/// Parses `SelectSources` options, applying spec defaults and validating `cursor_mode`.
pub fn parse_select_options(
    options: &HashMap<String, OwnedVariant>,
) -> Result<ScreenCastSelectOptions, String> {
    let source_types = options
        .get("types")
        .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
        .unwrap_or(SOURCE_TYPE_MONITOR);
    let multiple = options
        .get("multiple")
        .and_then(|v| bool::try_from(unwrap_variant(v)).ok())
        .unwrap_or(false);
    let cursor_mode = options
        .get("cursor_mode")
        .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
        .unwrap_or(CURSOR_MODE_HIDDEN);
    if !matches!(cursor_mode, CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED | CURSOR_MODE_METADATA) {
        return Err(format!("unsupported cursor_mode {cursor_mode}"));
    }
    let persist_mode = options
        .get("persist_mode")
        .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
        .unwrap_or(0);
    let restore_data = options.get("restore_data").and_then(decode_restore_data);

    Ok(ScreenCastSelectOptions {
        source_types,
        multiple,
        cursor_mode,
        persist_mode,
        restore_data,
    })
}

fn write_wakeup_byte(write_fd: &OwnedFd) {
    let byte = [1u8; 1];
    loop {
        let n = unsafe { libc::write(write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn map_start_reply(
    reply: Result<ScreenCastStartReply, async_channel::RecvError>,
    requested_persist_mode: u32,
) -> PortalResponse {
    match reply {
        Ok(ScreenCastStartReply::Started {
            streams,
            restore_descriptor,
            effective_persist_mode,
        }) => {
            let mut results = HashMap::new();
            results.insert("streams".to_string(), encode_streams_variant(&streams));
            if requested_persist_mode > 0 {
                results
                    .insert("persist_mode".to_string(), OwnedVariant::from(effective_persist_mode));
            }
            if effective_persist_mode > 0 {
                if let Some(desc) = restore_descriptor {
                    results.insert("restore_data".to_string(), encode_restore_data(&desc));
                }
            }
            (RESPONSE_SUCCESS, results)
        }
        Ok(ScreenCastStartReply::Cancelled) => (RESPONSE_CANCELLED, HashMap::new()),
        Ok(ScreenCastStartReply::Error(err)) => {
            log::warn!("portal screencast failed: {err}");
            (RESPONSE_OTHER, HashMap::new())
        }
        Err(_) => (RESPONSE_OTHER, HashMap::new()),
    }
}

#[derive(Clone)]
pub struct ScreenCastPortal {
    registry: PortalRegistry,
    store: ScreenCastSessionStore,
    work_tx: async_channel::Sender<ScreenCastWork>,
    wakeup_fd: Arc<OwnedFd>,
}

impl ScreenCastPortal {
    /// Creates a new `org.freedesktop.impl.portal.ScreenCast` v5 backend interface.
    pub fn new(
        registry: PortalRegistry,
        store: ScreenCastSessionStore,
        work_tx: async_channel::Sender<ScreenCastWork>,
        wakeup_fd: Arc<OwnedFd>,
    ) -> Self {
        Self { registry, store, work_tx, wakeup_fd }
    }

    /// Returns a handle to the shared `ScreenCast` session store.
    pub fn store(&self) -> &ScreenCastSessionStore {
        &self.store
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCastPortal {
    #[zbus(property, name = "AvailableSourceTypes")]
    fn available_source_types(&self) -> u32 {
        SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW
    }

    #[zbus(property, name = "AvailableCursorModes")]
    fn available_cursor_modes(&self) -> u32 {
        CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED | CURSOR_MODE_METADATA
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        5
    }

    async fn create_session(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        _handle: zbus::OwnedObjectPath,
        session_handle: zbus::OwnedObjectPath,
        app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        if !self.store.insert_session(session_handle.clone(), app_id) {
            return (RESPONSE_OTHER, HashMap::new());
        }

        let close_store = self.store.clone();
        let close_tx = self.work_tx.clone();
        let close_wakeup = Arc::clone(&self.wakeup_fd);
        let close_session = session_handle.clone();
        let on_close: CloseCallback = Box::new(move || {
            close_store.remove_session(&close_session);
            let _ = close_tx.try_send(ScreenCastWork::StopSession {
                session_handle: close_session.to_string(),
            });
            write_wakeup_byte(&close_wakeup);
        });

        if self
            .registry
            .export_session(conn, session_handle.clone(), on_close)
            .await
            .is_err()
        {
            self.store.remove_session(&session_handle);
            return (RESPONSE_OTHER, HashMap::new());
        }

        (
            RESPONSE_SUCCESS,
            HashMap::from([(
                "session_id".to_string(),
                OwnedVariant::from(Str::from(session_handle.as_str().to_string())),
            )]),
        )
    }

    async fn select_sources(
        &self,
        _handle: zbus::OwnedObjectPath,
        session_handle: zbus::OwnedObjectPath,
        _app_id: String,
        options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let Ok(parsed) = parse_select_options(&options) else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        if !self.store.update_select_options(&session_handle, parsed) {
            return (RESPONSE_OTHER, HashMap::new());
        }
        (RESPONSE_SUCCESS, HashMap::new())
    }

    async fn start(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: zbus::OwnedObjectPath,
        session_handle: zbus::OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let Some(session) = self.store.get_session(&session_handle) else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        let requested_persist_mode = session.options.persist_mode;

        let (reply_tx, reply_rx) = async_channel::bounded::<ScreenCastStartReply>(1);

        let cancel_tx = self.work_tx.clone();
        let cancel_wakeup = Arc::clone(&self.wakeup_fd);
        let cancel_handle = handle.to_string();
        let on_close: CloseCallback = Box::new(move || {
            let _ = cancel_tx.try_send(ScreenCastWork::CancelRequest { handle: cancel_handle });
            write_wakeup_byte(&cancel_wakeup);
        });

        if self
            .registry
            .export_request(conn, handle.clone(), on_close)
            .await
            .is_err()
        {
            return (RESPONSE_OTHER, HashMap::new());
        }

        if self
            .work_tx
            .send(ScreenCastWork::StartSession {
                handle: handle.to_string(),
                session_handle: session_handle.to_string(),
                app_id,
                options: session.options,
                reply_tx,
            })
            .await
            .is_err()
        {
            self.registry.remove_request(conn, &handle).await;
            return (RESPONSE_OTHER, HashMap::new());
        }
        write_wakeup_byte(&self.wakeup_fd);

        let reply = reply_rx.recv().await;
        self.registry.remove_request(conn, &handle).await;
        map_start_reply(reply, requested_persist_mode)
    }
}

/// Args: `(request_handle, session_handle, app_id, select_options)`.
pub type ScreenCastStartFn =
    Arc<dyn Fn(String, String, String, ScreenCastSelectOptions) -> bool + Send + Sync>;
/// Arg: `request_handle`.
pub type ScreenCastCancelFn = Arc<dyn Fn(String) + Send + Sync>;
/// Arg: `session_handle`.
pub type ScreenCastStopFn = Arc<dyn Fn(String) + Send + Sync>;

/// Path-keyed `ScreenCast` session entry shared with `RemoteDesktopPortalHandler`.
#[derive(Clone, Debug)]
pub struct ScreenCastPathSession {
    pub app_id: String,
    pub options: ScreenCastSelectOptions,
    pub sources_selected: bool,
}

#[derive(Default)]
struct ScreenCastPathStoreInner {
    sessions: HashMap<String, ScreenCastPathSession>,
    pending_persist_modes: HashMap<String, u32>,
}

/// Shared `String`-keyed `ScreenCast` session and pending `persist_mode` store.
#[derive(Clone, Default)]
pub struct ScreenCastPathStore {
    inner: Arc<Mutex<ScreenCastPathStoreInner>>,
}

impl ScreenCastPathStore {
    /// Creates an empty `ScreenCastPathStore`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a newly created session if `session_handle` is not already present.
    pub fn create_session(&self, session_handle: String, app_id: String) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.sessions.contains_key(&session_handle) {
            return false;
        }
        guard.sessions.insert(
            session_handle,
            ScreenCastPathSession {
                app_id,
                options: ScreenCastSelectOptions::default(),
                sources_selected: false,
            },
        );
        true
    }

    /// Returns a snapshot of the session entry for `session_handle`, if present.
    pub fn get_session(&self, session_handle: &str) -> Option<ScreenCastPathSession> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.get(session_handle).cloned()
    }

    /// Updates `SelectSources` options for an existing session; returns `false` if unknown.
    pub fn update_select_options(
        &self,
        session_handle: &str,
        options: ScreenCastSelectOptions,
    ) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle) else {
            return false;
        };
        entry.options = options;
        entry.sources_selected = true;
        true
    }

    /// Removes the session entry for `session_handle`, if present.
    pub fn remove_session(&self, session_handle: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.remove(session_handle);
    }

    /// Stores the requested `persist_mode` for a pending `Start` request handle.
    pub fn store_pending_persist_mode(&self, request_handle: String, mode: u32) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_persist_modes.insert(request_handle, mode);
    }

    /// Takes and removes the pending `persist_mode` for `request_handle` (defaults to `0`).
    pub fn take_pending_persist_mode(&self, request_handle: &str) -> u32 {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .pending_persist_modes
            .remove(request_handle)
            .unwrap_or(0)
    }
}

/// Encodes a [`RestoreSourceDescriptor`] into the `(suv)` `restore_data` wire `Value`.
pub fn encode_restore_data_value(desc: &RestoreSourceDescriptor) -> Value {
    let json = serde_json::to_string(desc).expect("RestoreSourceDescriptor serializes to JSON");
    Value::Struct(vec![
        Value::String(RESTORE_VENDOR.into()),
        Value::Uint32(RESTORE_VERSION),
        Value::Variant(Box::new(Value::String(json))),
    ])
}

/// Decodes a `(suv)` `restore_data` wire `Value`, returning `None` on foreign vendor,
/// unsupported version, wrong shape, or invalid JSON.
pub fn decode_restore_data_value(v: &Value) -> Option<RestoreSourceDescriptor> {
    let Value::Struct(fields) = super::server::unwrap_variant(v) else {
        return None;
    };
    if fields.len() != 3 {
        return None;
    }

    let Value::String(vendor) = super::server::unwrap_variant(&fields[0]) else {
        return None;
    };
    if vendor != RESTORE_VENDOR {
        return None;
    }

    let Value::Uint32(version) = super::server::unwrap_variant(&fields[1]) else {
        return None;
    };
    if *version != RESTORE_VERSION {
        return None;
    }

    let Value::String(json) = super::server::unwrap_variant(&fields[2]) else {
        return None;
    };
    if json.is_empty() {
        return None;
    }
    serde_json::from_str(json).ok()
}

/// Encodes started PipeWire streams as the `a(ua{sv})` `streams` result `Value`.
pub fn encode_streams_value(streams: &[StartedStreamInfo]) -> Value {
    let items = streams
        .iter()
        .map(|s| {
            let mut props = vec![
                ("source_type".to_string(), Value::Uint32(s.source_type)),
                (
                    "size".to_string(),
                    Value::Struct(vec![Value::Int32(s.size.0), Value::Int32(s.size.1)]),
                ),
            ];
            if let Some((x, y)) = s.position {
                props.push((
                    "position".to_string(),
                    Value::Struct(vec![Value::Int32(x), Value::Int32(y)]),
                ));
            }
            if !s.mapping_id.is_empty() {
                props.push(("mapping_id".to_string(), Value::String(s.mapping_id.clone())));
            }
            Value::Struct(vec![Value::Uint32(s.node_id), Value::dict_sv(props)])
        })
        .collect();

    Value::Array { elem_sig: "(ua{sv})".into(), items }
}

/// Parses `SelectSources` options from a decoded `a{sv}` `Value` map.
pub fn parse_select_options_value(
    options: &HashMap<&str, &Value>,
) -> Result<ScreenCastSelectOptions, String> {
    let source_types = options
        .get("types")
        .and_then(|v| match super::server::unwrap_variant(v) {
            Value::Uint32(n) => Some(*n),
            _ => None,
        })
        .unwrap_or(SOURCE_TYPE_MONITOR);
    let multiple = options
        .get("multiple")
        .and_then(|v| match super::server::unwrap_variant(v) {
            Value::Boolean(b) => Some(*b),
            _ => None,
        })
        .unwrap_or(false);
    let cursor_mode = options
        .get("cursor_mode")
        .and_then(|v| match super::server::unwrap_variant(v) {
            Value::Uint32(n) => Some(*n),
            _ => None,
        })
        .unwrap_or(CURSOR_MODE_HIDDEN);
    if !matches!(cursor_mode, CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED | CURSOR_MODE_METADATA) {
        return Err(format!("unsupported cursor_mode {cursor_mode}"));
    }
    let persist_mode = options
        .get("persist_mode")
        .and_then(|v| match super::server::unwrap_variant(v) {
            Value::Uint32(n) => Some(*n),
            _ => None,
        })
        .unwrap_or(0)
        .min(2);
    let restore_data = options
        .get("restore_data")
        .and_then(|v| decode_restore_data_value(v));

    Ok(ScreenCastSelectOptions {
        source_types,
        multiple,
        cursor_mode,
        persist_mode,
        restore_data,
    })
}

const SCREENCAST_INTROSPECTION_XML: &str = "\
    <method name=\"CreateSession\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"SelectSources\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"Start\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"parent_window\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <property name=\"AvailableSourceTypes\" type=\"u\" access=\"read\"/>\n\
    <property name=\"AvailableCursorModes\" type=\"u\" access=\"read\"/>\n\
    <property name=\"version\" type=\"u\" access=\"read\"/>";

/// `tema-dbus` `InterfaceHandler` for `org.freedesktop.impl.portal.ScreenCast` (version = 5).
#[derive(Clone)]
pub struct ScreenCastPortalHandler {
    store: ScreenCastPathStore,
    start_session: ScreenCastStartFn,
    cancel_request: ScreenCastCancelFn,
    stop_session: ScreenCastStopFn,
}

impl ScreenCastPortalHandler {
    /// Creates a new `ScreenCastPortalHandler` backed by `store` and session/request callbacks.
    pub fn new(
        store: ScreenCastPathStore,
        start_session: ScreenCastStartFn,
        cancel_request: ScreenCastCancelFn,
        stop_session: ScreenCastStopFn,
    ) -> Self {
        Self { store, start_session, cancel_request, stop_session }
    }
}

impl InterfaceHandler<PortalServerState> for ScreenCastPortalHandler {
    fn call(
        &mut self,
        state: &mut PortalServerState,
        ctx: &mut CallContext<'_, PortalServerState>,
        member: &str,
        args: Vec<Value>,
        _fds: Vec<OwnedFd>,
    ) -> CallOutcome {
        match member {
            "CreateSession" => {
                let (Some(_handle), Some(session_handle), Some(app_id), Some(_options)) = (
                    arg_object_path(&args, 0),
                    arg_object_path(&args, 1),
                    arg_str(&args, 2),
                    arg_vardict(&args, 3),
                ) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (oosa{sv})".into(),
                    };
                };

                let close_store = self.store.clone();
                let close_stop = Arc::clone(&self.stop_session);
                let close_session = session_handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    close_store.remove_session(&close_session);
                    close_stop(close_session);
                });
                if state
                    .queue_export_session(session_handle.to_string(), on_close)
                    .is_err()
                {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                if !self
                    .store
                    .create_session(session_handle.to_string(), app_id.to_string())
                {
                    state.cancel_queued_session(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                CallOutcome::Reply(portal_response_body(
                    RESPONSE_SUCCESS,
                    vec![("session_id".to_string(), Value::String(session_handle.to_string()))],
                ))
            }
            "SelectSources" => {
                let (Some(_handle), Some(session_handle), Some(_app_id), Some(options)) = (
                    arg_object_path(&args, 0),
                    arg_object_path(&args, 1),
                    arg_str(&args, 2),
                    arg_vardict(&args, 3),
                ) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (oosa{sv})".into(),
                    };
                };

                let Ok(opts) = parse_select_options_value(&options) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };
                if !self.store.update_select_options(session_handle, opts) {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }
                CallOutcome::Reply(portal_response_body(RESPONSE_SUCCESS, vec![]))
            }
            "Start" => {
                let (
                    Some(handle),
                    Some(session_handle),
                    Some(app_id),
                    Some(_parent_window),
                    Some(_options),
                ) = (
                    arg_object_path(&args, 0),
                    arg_object_path(&args, 1),
                    arg_str(&args, 2),
                    arg_str(&args, 3),
                    arg_vardict(&args, 4),
                )
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (oossa{sv})".into(),
                    };
                };

                let Some(session) = self.store.get_session(session_handle) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

                let cancel_request = Arc::clone(&self.cancel_request);
                let cancel_handle = handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    cancel_request(cancel_handle);
                });
                if state
                    .queue_export_request(handle.to_string(), on_close)
                    .is_err()
                {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                self.store
                    .store_pending_persist_mode(handle.to_string(), session.options.persist_mode);

                if !(self.start_session)(
                    handle.to_string(),
                    session_handle.to_string(),
                    app_id.to_string(),
                    session.options,
                ) {
                    self.store.take_pending_persist_mode(handle);
                    state.cancel_queued_request(handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let Some(reply) = ctx.defer_reply() else {
                    self.store.take_pending_persist_mode(handle);
                    state.cancel_queued_request(handle);
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: "failed to defer ScreenCast reply".into(),
                    };
                };
                state.pending_screencasts.insert(handle.to_string(), reply);
                CallOutcome::Deferred
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn get_property(&self, _state: &PortalServerState, name: &str) -> Result<Value, PropertyError> {
        match name {
            "AvailableSourceTypes" => Ok(Value::Uint32(SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW)),
            "AvailableCursorModes" => {
                Ok(Value::Uint32(CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED | CURSOR_MODE_METADATA))
            }
            "version" => Ok(Value::Uint32(5)),
            _ => Err(PropertyError::UnknownProperty),
        }
    }

    fn get_all_properties(&self, _state: &PortalServerState) -> BTreeMap<String, Value> {
        BTreeMap::from([
            (
                "AvailableSourceTypes".to_string(),
                Value::Uint32(SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW),
            ),
            (
                "AvailableCursorModes".to_string(),
                Value::Uint32(CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED | CURSOR_MODE_METADATA),
            ),
            ("version".to_string(), Value::Uint32(5)),
        ])
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(SCREENCAST_INTROSPECTION_XML)
    }
}

/// Completes a deferred `ScreenCast.Start` call and unexports its `Request` object.
pub fn complete_screencast_start(
    state: &mut PortalServerState,
    server: &mut ObjectServer<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    store: &ScreenCastPathStore,
    handle: &str,
    reply: Option<ScreenCastStartReply>,
) {
    state.remove_request(server, handle);
    let requested_persist_mode = store.take_pending_persist_mode(handle);
    let (code, results) = match reply {
        Some(ScreenCastStartReply::Started {
            streams,
            restore_descriptor,
            effective_persist_mode,
        }) => {
            let mut results = vec![("streams".to_string(), encode_streams_value(&streams))];
            if requested_persist_mode > 0 {
                results.push(("persist_mode".to_string(), Value::Uint32(effective_persist_mode)));
            }
            if effective_persist_mode > 0 {
                if let Some(desc) = restore_descriptor {
                    results.push(("restore_data".to_string(), encode_restore_data_value(&desc)));
                }
            }
            (RESPONSE_SUCCESS, results)
        }
        Some(ScreenCastStartReply::Cancelled) => (RESPONSE_CANCELLED, vec![]),
        Some(ScreenCastStartReply::Error(err)) => {
            log::warn!("portal screencast failed: {err}");
            (RESPONSE_OTHER, vec![])
        }
        None => (RESPONSE_OTHER, vec![]),
    };
    if let Some(rh) = state.pending_screencasts.remove(handle) {
        rh.reply(dispatcher, portal_response_body(code, results));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_data_round_trips_and_rejects_wrong_vendor_or_version() {
        let desc = RestoreSourceDescriptor {
            sources: vec![
                ScreenCastSourceTarget::Monitor { output_name: "DP-1".to_string() },
                ScreenCastSourceTarget::Window {
                    identifier: "win-42".to_string(),
                    app_id: "org.example.App".to_string(),
                    title: "Example Window".to_string(),
                },
            ],
            cursor_mode: CURSOR_MODE_METADATA,
        };

        let encoded = encode_restore_data(&desc);
        assert_eq!(encoded.value_signature().to_string(), "(suv)");
        assert_eq!(decode_restore_data(&encoded), Some(desc.clone()));

        let json = serde_json::to_string(&desc).unwrap();

        let wrong_vendor = OwnedVariant::try_from(
            Structure::builder()
                .add_field("gnome")
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::Str(Str::from(json.clone())))))
                .build()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decode_restore_data(&wrong_vendor), None);

        let wrong_version = OwnedVariant::try_from(
            Structure::builder()
                .add_field(RESTORE_VENDOR)
                .add_field(RESTORE_VERSION + 1)
                .append_field(Variant::Variant(Box::new(Variant::Str(Str::from(json)))))
                .build()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decode_restore_data(&wrong_version), None);

        let wrong_payload_type = OwnedVariant::try_from(
            Structure::builder()
                .add_field(RESTORE_VENDOR)
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::U32(42))))
                .build()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decode_restore_data(&wrong_payload_type), None);

        let invalid_json = OwnedVariant::try_from(
            Structure::builder()
                .add_field(RESTORE_VENDOR)
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::Str(Str::from("{not-json")))))
                .build()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decode_restore_data(&invalid_json), None);

        assert_eq!(decode_restore_data(&OwnedVariant::from(Str::from("tema"))), None);
    }

    #[test]
    fn encode_streams_variant_includes_node_id_size_position_source_type_and_mapping_id() {
        let streams = vec![
            StartedStreamInfo {
                node_id: 42,
                source_type: SOURCE_TYPE_MONITOR,
                position: Some((1920, 0)),
                size: (2560, 1440),
                mapping_id: "DP-1".to_string(),
            },
            StartedStreamInfo {
                node_id: 99,
                source_type: SOURCE_TYPE_WINDOW,
                position: None,
                size: (1280, 720),
                mapping_id: String::new(),
            },
        ];

        let encoded = encode_streams_variant(&streams);
        assert_eq!(encoded.value_signature().to_string(), "a(ua{sv})");

        let decoded = Vec::<(u32, HashMap<String, OwnedVariant>)>::try_from(encoded).unwrap();
        assert_eq!(decoded.len(), 2);

        assert_eq!(decoded[0].0, 42);
        assert_eq!(u32::try_from(&decoded[0].1["source_type"]).unwrap(), SOURCE_TYPE_MONITOR);
        assert_eq!(<(i32, i32)>::try_from(&*decoded[0].1["size"]).unwrap(), (2560, 1440));
        assert_eq!(<(i32, i32)>::try_from(&*decoded[0].1["position"]).unwrap(), (1920, 0));
        assert_eq!(<&str>::try_from(&decoded[0].1["mapping_id"]).unwrap(), "DP-1");

        assert_eq!(decoded[1].0, 99);
        assert_eq!(u32::try_from(&decoded[1].1["source_type"]).unwrap(), SOURCE_TYPE_WINDOW);
        assert_eq!(<(i32, i32)>::try_from(&*decoded[1].1["size"]).unwrap(), (1280, 720));
        assert!(!decoded[1].1.contains_key("position"));
        assert!(!decoded[1].1.contains_key("mapping_id"));

        let empty = encode_streams_variant(&[]);
        assert_eq!(empty.value_signature().to_string(), "a(ua{sv})");
        let empty_decoded = Vec::<(u32, HashMap<String, OwnedVariant>)>::try_from(empty).unwrap();
        assert!(empty_decoded.is_empty());
    }

    #[test]
    fn parse_select_options_applies_defaults_and_reads_all_keys() {
        let defaults = parse_select_options(&HashMap::new()).expect("defaults valid");
        assert_eq!(defaults.source_types, SOURCE_TYPE_MONITOR);
        assert!(!defaults.multiple);
        assert_eq!(defaults.cursor_mode, CURSOR_MODE_HIDDEN);
        assert_eq!(defaults.persist_mode, 0);
        assert_eq!(defaults.restore_data, None);

        let desc = RestoreSourceDescriptor {
            sources: vec![ScreenCastSourceTarget::Monitor { output_name: "HDMI-A-1".to_string() }],
            cursor_mode: CURSOR_MODE_EMBEDDED,
        };
        let opts = HashMap::from([
            ("types".to_string(), OwnedVariant::from(SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW)),
            ("multiple".to_string(), OwnedVariant::from(true)),
            ("cursor_mode".to_string(), OwnedVariant::from(CURSOR_MODE_METADATA)),
            ("persist_mode".to_string(), OwnedVariant::from(2u32)),
            ("restore_data".to_string(), encode_restore_data(&desc)),
        ]);
        let parsed = parse_select_options(&opts).expect("all keys valid");
        assert_eq!(parsed.source_types, SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW);
        assert!(parsed.multiple);
        assert_eq!(parsed.cursor_mode, CURSOR_MODE_METADATA);
        assert_eq!(parsed.persist_mode, 2);
        assert_eq!(parsed.restore_data, Some(desc));

        // Invalid cursor modes are rejected.
        for bad_mode in [0u32, 3, 5, 8] {
            let bad_opts =
                HashMap::from([("cursor_mode".to_string(), OwnedVariant::from(bad_mode))]);
            assert!(parse_select_options(&bad_opts).is_err());
        }

        // Foreign restore_data is ignored gracefully.
        let foreign_opts = HashMap::from([(
            "restore_data".to_string(),
            OwnedVariant::from(Str::from("not-a-struct")),
        )]);
        let parsed_foreign = parse_select_options(&foreign_opts).expect("foreign restore_data ok");
        assert_eq!(parsed_foreign.restore_data, None);
    }

    #[test]
    fn screencast_portal_properties_store_and_reply_mapping() {
        let (work_tx, _work_rx) = async_channel::unbounded();
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read_fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fds[0]) };
        let write_fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fds[1]) };

        let store = ScreenCastSessionStore::new();
        let portal = ScreenCastPortal::new(
            PortalRegistry::new(),
            store.clone(),
            work_tx,
            Arc::new(write_fd),
        );
        assert_eq!(portal.available_source_types(), SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW);
        assert_eq!(
            portal.available_cursor_modes(),
            CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED | CURSOR_MODE_METADATA
        );
        assert_eq!(portal.version(), 5);
        drop(read_fd);

        let sess_path =
            zbus::OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/sc1")
                .unwrap();
        assert!(store.insert_session(sess_path.clone(), "org.obsproject.Studio".to_string()));
        assert!(!store.insert_session(sess_path.clone(), "org.obsproject.Studio".to_string()));
        let entry = store.get_session(&sess_path).unwrap();
        assert!(!entry.sources_selected);
        assert_eq!(entry.options, ScreenCastSelectOptions::default());

        let unknown_path =
            zbus::OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/unknown")
                .unwrap();
        assert!(!store.update_select_options(&unknown_path, ScreenCastSelectOptions::default()));

        let desc = RestoreSourceDescriptor {
            sources: vec![ScreenCastSourceTarget::Monitor { output_name: "DP-1".to_string() }],
            cursor_mode: CURSOR_MODE_HIDDEN,
        };
        let stream = StartedStreamInfo {
            node_id: 7,
            source_type: SOURCE_TYPE_MONITOR,
            position: None,
            size: (1920, 1080),
            mapping_id: "DP-1".to_string(),
        };

        // persist_mode == 0 omits both persist_mode and restore_data.
        let (code, res) = map_start_reply(
            Ok(ScreenCastStartReply::Started {
                streams: vec![stream.clone()],
                restore_descriptor: Some(desc.clone()),
                effective_persist_mode: 0,
            }),
            0,
        );
        assert_eq!(code, RESPONSE_SUCCESS);
        assert!(res.contains_key("streams"));
        assert!(!res.contains_key("persist_mode"));
        assert!(!res.contains_key("restore_data"));

        // Requested persist_mode > 0 but downgraded to effective 0 includes persist_mode=0, no restore_data.
        let (code, res) = map_start_reply(
            Ok(ScreenCastStartReply::Started {
                streams: vec![stream.clone()],
                restore_descriptor: Some(desc.clone()),
                effective_persist_mode: 0,
            }),
            2,
        );
        assert_eq!(code, RESPONSE_SUCCESS);
        assert_eq!(u32::try_from(&res["persist_mode"]).unwrap(), 0);
        assert!(!res.contains_key("restore_data"));

        // Requested persist_mode > 0 and effective > 0 includes both persist_mode and restore_data.
        let (code, res) = map_start_reply(
            Ok(ScreenCastStartReply::Started {
                streams: vec![stream],
                restore_descriptor: Some(desc),
                effective_persist_mode: 2,
            }),
            2,
        );
        assert_eq!(code, RESPONSE_SUCCESS);
        assert_eq!(u32::try_from(&res["persist_mode"]).unwrap(), 2);
        assert!(decode_restore_data(&res["restore_data"]).is_some());

        let (code, res) = map_start_reply(Ok(ScreenCastStartReply::Cancelled), 0);
        assert_eq!(code, RESPONSE_CANCELLED);
        assert!(res.is_empty());

        let (code, res) = map_start_reply(Ok(ScreenCastStartReply::Error("err".to_string())), 0);
        assert_eq!(code, RESPONSE_OTHER);
        assert!(res.is_empty());

        let (code, res) = map_start_reply(Err(async_channel::RecvError), 0);
        assert_eq!(code, RESPONSE_OTHER);
        assert!(res.is_empty());
    }

    fn received_screencast_call(
        serial: u32,
        path: &str,
        interface: Option<&str>,
        member: &str,
        body: Vec<Value>,
    ) -> tema_dbus::ReceivedMessage {
        let mut msg = tema_dbus::wire::Message::method_call(
            super::super::PORTAL_BUS_NAME,
            path,
            interface.unwrap_or(""),
            member,
        );
        msg.serial = serial;
        msg.interface = interface.map(str::to_owned);
        msg.sender = Some(":1.42".to_string());
        msg.body = body;
        tema_dbus::ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_screencast_sends(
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
    fn screencast_handler_properties_create_select_start_and_complete() {
        use tema_dbus::{
            connection::DbusConnectionId,
            server::{
                ERR_UNKNOWN_METHOD, ERR_UNKNOWN_PROPERTY, INTROSPECTABLE_INTERFACE,
                PROPERTIES_INTERFACE,
            },
            wire::MessageType,
        };

        let desc = RestoreSourceDescriptor {
            sources: vec![ScreenCastSourceTarget::Monitor { output_name: "DP-1".to_string() }],
            cursor_mode: CURSOR_MODE_METADATA,
        };
        let encoded_desc = encode_restore_data_value(&desc);
        assert_eq!(decode_restore_data_value(&encoded_desc), Some(desc.clone()));
        let wrong_vendor = Value::Struct(vec![
            Value::String("gnome".into()),
            Value::Uint32(RESTORE_VERSION),
            Value::Variant(Box::new(Value::String(serde_json::to_string(&desc).unwrap()))),
        ]);
        assert_eq!(decode_restore_data_value(&wrong_vendor), None);

        let conn_id = DbusConnectionId::<PortalServerState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = ScreenCastPathStore::new();
        let started =
            Arc::new(Mutex::new(Vec::<(String, String, String, ScreenCastSelectOptions)>::new()));
        let started_cb = Arc::clone(&started);
        let cancelled = Arc::new(Mutex::new(Vec::<String>::new()));
        let cancelled_cb = Arc::clone(&cancelled);
        let stopped = Arc::new(Mutex::new(Vec::<String>::new()));
        let stopped_cb = Arc::clone(&stopped);

        server.at(
            super::super::PORTAL_OBJECT_PATH,
            super::super::server::SCREENCAST_IFACE,
            ScreenCastPortalHandler::new(
                store.clone(),
                Arc::new(move |req, sess, app_id, opts| {
                    started_cb.lock().unwrap().push((req, sess, app_id, opts));
                    true
                }),
                Arc::new(move |req| {
                    cancelled_cb.lock().unwrap().push(req);
                }),
                Arc::new(move |sess| {
                    stopped_cb.lock().unwrap().push(sess);
                }),
            ),
        );

        // Properties (Get, GetAll, Unknown) & Introspect
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                1,
                super::super::PORTAL_OBJECT_PATH,
                Some(PROPERTIES_INTERFACE),
                "Get",
                vec![
                    Value::String(super::super::server::SCREENCAST_IFACE.into()),
                    Value::String("AvailableSourceTypes".into()),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                2,
                super::super::PORTAL_OBJECT_PATH,
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                vec![Value::String(super::super::server::SCREENCAST_IFACE.into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                3,
                super::super::PORTAL_OBJECT_PATH,
                Some(PROPERTIES_INTERFACE),
                "Get",
                vec![
                    Value::String(super::super::server::SCREENCAST_IFACE.into()),
                    Value::String("Bogus".into()),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                4,
                super::super::PORTAL_OBJECT_PATH,
                Some(INTROSPECTABLE_INTERFACE),
                "Introspect",
                vec![],
            ),
            &mut dispatcher,
        );

        // Invalid args & Unknown method
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                5,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "CreateSession",
                vec![Value::Uint32(1)],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                6,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "UnknownMethod",
                vec![],
            ),
            &mut dispatcher,
        );

        // CreateSession + duplicate CreateSession
        let req_create = "/org/freedesktop/portal/desktop/request/1/create";
        let sess_path = "/org/freedesktop/portal/desktop/session/1/sc1";
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                7,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "CreateSession",
                vec![
                    Value::ObjectPath(req_create.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.obsproject.Studio".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                8,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/create2".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.other.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(sess_path, super::super::server::SESSION_IFACE));
        assert_eq!(store.get_session(sess_path).unwrap().app_id, "org.obsproject.Studio");

        // SelectSources (invalid cursor_mode, then valid with clamped persist_mode and restore_data)
        let req_select = "/org/freedesktop/portal/desktop/request/1/select";
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                9,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "SelectSources",
                vec![
                    Value::ObjectPath(req_select.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.obsproject.Studio".into()),
                    Value::dict_sv(vec![("cursor_mode".into(), Value::Uint32(99))]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                10,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "SelectSources",
                vec![
                    Value::ObjectPath(req_select.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.obsproject.Studio".into()),
                    Value::dict_sv(vec![
                        ("types".into(), Value::Uint32(SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW)),
                        ("multiple".into(), Value::Boolean(true)),
                        ("cursor_mode".into(), Value::Uint32(CURSOR_MODE_METADATA)),
                        ("persist_mode".into(), Value::Uint32(5)),
                        ("restore_data".into(), encoded_desc.clone()),
                    ]),
                ],
            ),
            &mut dispatcher,
        );
        let session = store.get_session(sess_path).unwrap();
        assert!(session.sources_selected);
        assert_eq!(session.options.persist_mode, 2);
        assert_eq!(session.options.restore_data, Some(desc.clone()));

        // Start + complete_screencast_start
        let req_start = "/org/freedesktop/portal/desktop/request/1/start";
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                11,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "Start",
                vec![
                    Value::ObjectPath(req_start.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.obsproject.Studio".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(req_start, super::super::server::REQUEST_IFACE));
        assert_eq!(started.lock().unwrap().len(), 1);
        assert_eq!(state.pending_screencasts.len(), 1);

        let streams = vec![
            StartedStreamInfo {
                node_id: 42,
                source_type: SOURCE_TYPE_MONITOR,
                position: Some((1920, 0)),
                size: (2560, 1440),
                mapping_id: "DP-1".to_string(),
            },
            StartedStreamInfo {
                node_id: 99,
                source_type: SOURCE_TYPE_WINDOW,
                position: None,
                size: (1280, 720),
                mapping_id: String::new(),
            },
        ];
        complete_screencast_start(
            &mut state,
            &mut server,
            &mut dispatcher,
            &store,
            req_start,
            Some(ScreenCastStartReply::Started {
                streams: streams.clone(),
                restore_descriptor: Some(desc.clone()),
                effective_persist_mode: 2,
            }),
        );
        assert!(!server.has_path(req_start));
        assert!(state.pending_screencasts.is_empty());
        assert!(cancelled.lock().unwrap().is_empty());
        assert!(stopped.lock().unwrap().is_empty());

        let sent = take_screencast_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 11);

        assert_eq!(sent[0].kind, MessageType::MethodReturn);
        assert_eq!(sent[0].body, vec![Value::Variant(Box::new(Value::Uint32(3)))]);

        assert_eq!(sent[1].kind, MessageType::MethodReturn);
        assert_eq!(
            sent[1].body,
            vec![Value::dict_sv(vec![
                ("AvailableCursorModes".into(), Value::Uint32(7)),
                ("AvailableSourceTypes".into(), Value::Uint32(3)),
                ("version".into(), Value::Uint32(5)),
            ])]
        );

        assert_eq!(sent[2].kind, MessageType::Error);
        assert_eq!(sent[2].error_name.as_deref(), Some(ERR_UNKNOWN_PROPERTY));

        let Value::String(xml) = &sent[3].body[0] else {
            panic!("expected introspection xml");
        };
        assert!(xml.contains("<method name=\"CreateSession\">"));
        assert!(xml.contains("<method name=\"SelectSources\">"));
        assert!(xml.contains("<method name=\"Start\">"));
        assert!(
            xml.contains("<property name=\"AvailableSourceTypes\" type=\"u\" access=\"read\"/>")
        );

        assert_eq!(sent[4].kind, MessageType::Error);
        assert_eq!(sent[4].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[5].kind, MessageType::Error);
        assert_eq!(sent[5].error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));

        assert_eq!(
            sent[6].body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![("session_id".into(), Value::String(sess_path.into()))],
            )
        );
        assert_eq!(sent[7].body, portal_response_body(RESPONSE_OTHER, vec![]));
        assert_eq!(sent[8].body, portal_response_body(RESPONSE_OTHER, vec![]));
        assert_eq!(sent[9].body, portal_response_body(RESPONSE_SUCCESS, vec![]));

        assert_eq!(sent[10].reply_serial, Some(11));
        assert_eq!(
            sent[10].body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![
                    ("streams".into(), encode_streams_value(&streams)),
                    ("persist_mode".into(), Value::Uint32(2)),
                    ("restore_data".into(), encoded_desc),
                ],
            )
        );
    }

    #[test]
    fn screencast_handler_request_close_and_session_close_invoke_callbacks() {
        use tema_dbus::{connection::DbusConnectionId, wire::MessageType};

        let conn_id = DbusConnectionId::<PortalServerState>::new(2);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = ScreenCastPathStore::new();
        let cancelled = Arc::new(Mutex::new(Vec::<String>::new()));
        let cancelled_cb = Arc::clone(&cancelled);
        let stopped = Arc::new(Mutex::new(Vec::<String>::new()));
        let stopped_cb = Arc::clone(&stopped);

        server.at(
            super::super::PORTAL_OBJECT_PATH,
            super::super::server::SCREENCAST_IFACE,
            ScreenCastPortalHandler::new(
                store.clone(),
                Arc::new(|_, _, _, _| true),
                Arc::new(move |req| {
                    cancelled_cb.lock().unwrap().push(req);
                }),
                Arc::new(move |sess| {
                    stopped_cb.lock().unwrap().push(sess);
                }),
            ),
        );

        let sess_path = "/org/freedesktop/portal/desktop/session/1/sc_close";
        let req_start = "/org/freedesktop/portal/desktop/request/1/sc_close_req";
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                1,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/create".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                2,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "SelectSources",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/select".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                3,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "Start",
                vec![
                    Value::ObjectPath(req_start.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(req_start, super::super::server::REQUEST_IFACE));
        assert!(server.has_interface(sess_path, super::super::server::SESSION_IFACE));

        // Request.Close triggers cancel_request and unexports Request.
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                4,
                req_start,
                Some(super::super::server::REQUEST_IFACE),
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );
        assert_eq!(*cancelled.lock().unwrap(), vec![req_start.to_string()]);
        assert!(!server.has_path(req_start));

        complete_screencast_start(
            &mut state,
            &mut server,
            &mut dispatcher,
            &store,
            req_start,
            Some(ScreenCastStartReply::Cancelled),
        );

        // Session.Close removes session from store, triggers stop_session, and unexports Session.
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                5,
                sess_path,
                Some(super::super::server::SESSION_IFACE),
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );
        assert!(store.get_session(sess_path).is_none());
        assert_eq!(*stopped.lock().unwrap(), vec![sess_path.to_string()]);
        assert!(!server.has_path(sess_path));
        assert_eq!(state.registry.active_counts(), (0, 0));

        let sent = take_screencast_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[2].kind, MessageType::MethodReturn);
        assert_eq!(sent[2].reply_serial, Some(4));
        assert_eq!(sent[3].kind, MessageType::MethodReturn);
        assert_eq!(sent[3].reply_serial, Some(3));
        assert_eq!(sent[3].body, portal_response_body(RESPONSE_CANCELLED, vec![]));
        assert_eq!(sent[4].kind, MessageType::MethodReturn);
        assert_eq!(sent[4].reply_serial, Some(5));
    }

    #[test]
    fn screencast_handler_dispatch_failure_rolls_back_request() {
        use tema_dbus::{connection::DbusConnectionId, wire::MessageType};

        let conn_id = DbusConnectionId::<PortalServerState>::new(3);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = ScreenCastPathStore::new();
        server.at(
            super::super::PORTAL_OBJECT_PATH,
            super::super::server::SCREENCAST_IFACE,
            ScreenCastPortalHandler::new(
                store.clone(),
                Arc::new(|_, _, _, _| false),
                Arc::new(|_| {}),
                Arc::new(|_| {}),
            ),
        );

        let sess_path = "/org/freedesktop/portal/desktop/session/1/sc_fail";
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                1,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/create".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                2,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "SelectSources",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/select".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![("persist_mode".into(), Value::Uint32(2))]),
                ],
            ),
            &mut dispatcher,
        );

        let req_fail = "/org/freedesktop/portal/desktop/request/1/sc_fail_req";
        server.dispatch_method_call(
            &mut state,
            received_screencast_call(
                3,
                super::super::PORTAL_OBJECT_PATH,
                Some(super::super::server::SCREENCAST_IFACE),
                "Start",
                vec![
                    Value::ObjectPath(req_fail.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);

        assert!(!server.has_path(req_fail));
        assert!(server.has_interface(sess_path, super::super::server::SESSION_IFACE));
        assert_eq!(state.registry.active_counts(), (0, 1));
        assert!(state.pending_ops.is_empty());
        assert!(state.pending_screencasts.is_empty());
        assert_eq!(store.take_pending_persist_mode(req_fail), 0);

        let sent = take_screencast_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2].kind, MessageType::MethodReturn);
        assert_eq!(sent[2].reply_serial, Some(3));
        assert_eq!(sent[2].body, portal_response_body(RESPONSE_OTHER, vec![]));
    }
}
