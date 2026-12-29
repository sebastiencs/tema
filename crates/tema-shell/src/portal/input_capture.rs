use std::{
    collections::{BTreeMap, HashMap},
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use {
    nix::poll::{poll, PollFd, PollFlags, PollTimeout},
    serde::{Deserialize, Serialize},
    tema_dbus::{
        server::{
            CallContext, CallOutcome, InterfaceHandler, ObjectServer, PropertyError, ERR_FAILED,
            ERR_INVALID_ARGS,
        },
        wire::Value,
    },
    tema_ipc::{encode_line, socket_path, Event, LineBuffer, Reply, Request, Response, Topic},
    tema_runner::Dispatcher,
    zbus::{
        object_server::SignalEmitter,
        wire::{Array, Str, Structure},
        ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
    },
};

use {
    super::{
        eis_client::{EisBarrierSpec, EisCaptureEvent, EisControlClient, EisSessionMode},
        request::{CloseCallback, PortalRegistry},
        screencast::{RESTORE_VENDOR, RESTORE_VERSION},
        server::{
            arg_object_path, arg_str, arg_u32, arg_vardict, arg_vardict_array,
            portal_response_body, CloseCallback as ServerCloseCallback, ConsentCancelFn,
            ConsentDispatchFn, PortalServerState, INPUT_CAPTURE_IFACE,
        },
        wayland_worker::{ConsentReply, ConsentWork},
        PortalResponse, PORTAL_OBJECT_PATH, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
    },
    crate::ui::PortalConsentRequest,
};

pub const CAPABILITY_KEYBOARD: u32 = 1;
pub const CAPABILITY_POINTER: u32 = 2;
pub const SUPPORTED_CAPABILITIES: u32 = CAPABILITY_KEYBOARD | CAPABILITY_POINTER;
pub const INPUT_CAPTURE_VERSION: u32 = 2;

const IPC_QUERY_TIMEOUT: Duration = Duration::from_millis(500);
const WATCHER_POLL_TIMEOUT_MS: u16 = 200;
const WATCHER_INITIAL_BACKOFF_MS: u64 = 200;
const WATCHER_MAX_BACKOFF_MS: u64 = 1_000;
const WATCHER_STOP_SLICE_MS: u64 = 100;
const WATCHER_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Serializable `restore_data` payload for `InputCapture` sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputCaptureRestoreData {
    pub capabilities: u32,
}

impl InputCaptureRestoreData {
    /// Returns `true` when `requested_caps` is non-zero and every requested capability was previously granted.
    pub fn matches(&self, requested_caps: u32) -> bool {
        requested_caps != 0 && (self.capabilities & requested_caps) == requested_caps
    }
}

fn unwrap_variant<'a, 'b>(mut v: &'a Variant<'b>) -> &'a Variant<'b> {
    while let Variant::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

/// Encodes an [`InputCaptureRestoreData`] into the `(suv)` `restore_data` D-Bus variant.
pub fn encode_ic_restore_data(desc: &InputCaptureRestoreData) -> OwnedVariant {
    let json = serde_json::to_string(desc).expect("InputCaptureRestoreData serializes to JSON");
    let data_variant = Variant::Variant(Box::new(Variant::Str(Str::from(json))));
    let structure = Structure::builder()
        .add_field(RESTORE_VENDOR)
        .add_field(RESTORE_VERSION)
        .append_field(data_variant)
        .build()
        .expect("valid input_capture restore_data structure");
    OwnedVariant::try_from(structure).expect("valid input_capture restore_data OwnedVariant")
}

/// Decodes a `(suv)` `restore_data` D-Bus variant, returning `None` on foreign vendor,
/// unsupported version, wrong D-Bus shape, or invalid JSON.
pub fn decode_ic_restore_data(val: &OwnedVariant) -> Option<InputCaptureRestoreData> {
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

/// Events forwarded from per-session EIS capture bridges and zone updates to the D-Bus daemon loop.
#[derive(Clone, Debug)]
pub enum InputCaptureEvent {
    Activated {
        session_handle: OwnedObjectPath,
        activation_id: u32,
        barrier_id: u32,
        cursor_pos: (f64, f64),
    },
    Deactivated {
        session_handle: OwnedObjectPath,
        activation_id: u32,
        cursor_pos: Option<(f64, f64)>,
    },
    Disabled {
        session_handle: OwnedObjectPath,
    },
    ZonesChanged {
        session_handle: OwnedObjectPath,
    },
}

/// Logical output zone `(width, height, x, y)` matching `org.freedesktop.impl.portal.InputCapture` `a(uuii)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputCaptureZone {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
}

/// Derives logical `InputCapture` zones from `tema_ipc::Output` slices, filtering
/// `o.enabled && o.mirror_of.is_none()` and dividing physical dimensions by `scale` to match
/// `src/eis/barriers.rs`.
pub fn zones_from_ipc_outputs(outputs: &[tema_ipc::Output]) -> Vec<InputCaptureZone> {
    outputs
        .iter()
        .filter(|o| o.enabled && o.mirror_of.is_none())
        .map(|o| {
            let scale = if o.scale.is_finite() && o.scale > 0.0 { o.scale } else { 1.0 };
            let width = ((o.width.max(0) as f64) / scale).round().max(1.0) as u32;
            let height = ((o.height.max(0) as f64) / scale).round().max(1.0) as u32;
            InputCaptureZone { width, height, x: o.x, y: o.y }
        })
        .collect()
}

/// Encodes [`InputCaptureZone`]s into an `a(uuii)` D-Bus variant in `(width, height, x, y)` order.
pub fn encode_zones_variant(zones: &[InputCaptureZone]) -> OwnedVariant {
    let entries: Vec<(u32, u32, i32, i32)> = zones
        .iter()
        .map(|z| (z.width, z.height, z.x, z.y))
        .collect();
    OwnedVariant::try_from(Array::from(entries)).expect("valid zones array")
}

/// Builds the `Activated` signal options vardict.
pub fn build_activated_options(
    activation_id: u32,
    barrier_id: u32,
    cursor_pos: (f64, f64),
) -> HashMap<String, OwnedVariant> {
    HashMap::from([
        ("activation_id".to_string(), OwnedVariant::from(activation_id)),
        ("barrier_id".to_string(), OwnedVariant::from(barrier_id)),
        (
            "cursor_position".to_string(),
            OwnedVariant::try_from(Structure::from(cursor_pos))
                .expect("valid cursor_position tuple"),
        ),
    ])
}

/// Builds the `Deactivated` signal options vardict, omitting `"cursor_position"` when `None`.
pub fn build_deactivated_options(
    activation_id: u32,
    cursor_pos: Option<(f64, f64)>,
) -> HashMap<String, OwnedVariant> {
    let mut map = HashMap::from([("activation_id".to_string(), OwnedVariant::from(activation_id))]);
    if let Some(pos) = cursor_pos {
        map.insert(
            "cursor_position".to_string(),
            OwnedVariant::try_from(Structure::from(pos)).expect("valid cursor_position tuple"),
        );
    }
    map
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionStartState {
    Idle,
    Starting,
    Started,
}

type DisabledTx = async_channel::Sender<async_channel::Sender<()>>;

struct RemovedInputCaptureSession {
    eis_client: Option<Arc<Mutex<EisControlClient>>>,
    eis_fd: Option<OwnedFd>,
    disabled_tx: Option<DisabledTx>,
}

struct InputCaptureSessionEntry {
    session_handle: OwnedObjectPath,
    start_state: SessionStartState,
    eis_client: Option<Arc<Mutex<EisControlClient>>>,
    eis_fd: Option<OwnedFd>,
    disabled_tx: Option<DisabledTx>,
}

#[derive(Default)]
struct InputCaptureStoreState {
    zones: Vec<InputCaptureZone>,
    zone_set: u32,
    sessions: HashMap<String, InputCaptureSessionEntry>,
}

/// Shared zone-set and session registry for `InputCapturePortal`.
#[derive(Clone, Default)]
pub struct InputCaptureStore {
    inner: Arc<Mutex<InputCaptureStoreState>>,
}

impl InputCaptureStore {
    /// Creates an empty `InputCaptureStore`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates cached zones from `outputs`; increments `zone_set` if zones changed and returns
    /// active (started) session handles to notify with `ZonesChanged`.
    pub fn update_zones(&self, outputs: &[tema_ipc::Output]) -> Vec<OwnedObjectPath> {
        let next_zones = zones_from_ipc_outputs(outputs);
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.zones == next_zones {
            return Vec::new();
        }
        guard.zones = next_zones;
        guard.zone_set = guard.zone_set.wrapping_add(1).max(1);
        guard
            .sessions
            .values()
            .filter(|s| s.start_state == SessionStartState::Started)
            .map(|s| s.session_handle.clone())
            .collect()
    }

    /// Returns a snapshot of `(zones, zone_set)`.
    pub fn current_zones(&self) -> (Vec<InputCaptureZone>, u32) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (guard.zones.clone(), guard.zone_set)
    }

    fn insert_session(&self, session_handle: OwnedObjectPath) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let key = session_handle.as_str().to_string();
        if guard.sessions.contains_key(&key) {
            return false;
        }
        guard.sessions.insert(
            key,
            InputCaptureSessionEntry {
                session_handle,
                start_state: SessionStartState::Idle,
                eis_client: None,
                eis_fd: None,
                disabled_tx: None,
            },
        );
        true
    }

    fn has_session(&self, session_handle: &OwnedObjectPath) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.contains_key(session_handle.as_str())
    }

    fn begin_start(&self, session_handle: &OwnedObjectPath) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle.as_str()) else {
            return false;
        };
        if entry.start_state != SessionStartState::Idle {
            return false;
        }
        entry.start_state = SessionStartState::Starting;
        true
    }

    fn abort_start(&self, session_handle: &OwnedObjectPath) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.sessions.get_mut(session_handle.as_str()) {
            if entry.start_state == SessionStartState::Starting {
                entry.start_state = SessionStartState::Idle;
            }
        }
    }

    fn finish_start(
        &self,
        session_handle: &OwnedObjectPath,
        eis_client: Arc<Mutex<EisControlClient>>,
        eis_fd: OwnedFd,
        disabled_tx: DisabledTx,
    ) -> Result<(), (Arc<Mutex<EisControlClient>>, OwnedFd)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle.as_str()) else {
            return Err((eis_client, eis_fd));
        };
        entry.start_state = SessionStartState::Started;
        entry.eis_client = Some(eis_client);
        entry.eis_fd = Some(eis_fd);
        entry.disabled_tx = Some(disabled_tx);
        Ok(())
    }

    fn started_client(
        &self,
        session_handle: &OwnedObjectPath,
    ) -> Option<(Arc<Mutex<EisControlClient>>, Option<DisabledTx>)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(session_handle.as_str())?;
        if entry.start_state != SessionStartState::Started {
            return None;
        }
        Some((Arc::clone(entry.eis_client.as_ref()?), entry.disabled_tx.clone()))
    }

    fn take_eis_fd(&self, session_handle: &OwnedObjectPath) -> Result<OwnedFd, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle.as_str()) else {
            return Err(format!("unknown InputCapture session {session_handle}"));
        };
        if entry.start_state != SessionStartState::Started {
            return Err(format!("InputCapture session {session_handle} is not started"));
        }
        entry
            .eis_fd
            .take()
            .ok_or_else(|| format!("EIS fd already claimed or unavailable for {session_handle}"))
    }

    fn remove_session(
        &self,
        session_handle: &OwnedObjectPath,
    ) -> Option<RemovedInputCaptureSession> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .remove(session_handle.as_str())
            .map(|entry| RemovedInputCaptureSession {
                eis_client: entry.eis_client,
                eis_fd: entry.eis_fd,
                disabled_tx: entry.disabled_tx,
            })
    }
}

struct ParsedBarriers {
    all_ids: Vec<u32>,
    valid_specs: Vec<EisBarrierSpec>,
    failed_ids: Vec<u32>,
}

fn parse_pointer_barriers(barriers: &[HashMap<String, OwnedVariant>]) -> ParsedBarriers {
    let mut all_ids = Vec::with_capacity(barriers.len());
    let mut valid_specs = Vec::with_capacity(barriers.len());
    let mut failed_ids = Vec::new();

    for entry in barriers {
        let Some(id) = entry
            .get("barrier_id")
            .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
        else {
            continue;
        };
        all_ids.push(id);
        let position = entry
            .get("position")
            .and_then(|v| <(i32, i32, i32, i32)>::try_from(unwrap_variant(v)).ok());
        match position {
            Some((x1, y1, x2, y2)) if id != 0 => {
                valid_specs.push(EisBarrierSpec { id, x1, y1, x2, y2 });
            }
            _ => {
                failed_ids.push(id);
            }
        }
    }

    ParsedBarriers { all_ids, valid_specs, failed_ids }
}

fn query_ipc_outputs_with_timeout(sock_path: &Path) -> Result<Vec<tema_ipc::Output>, String> {
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|err| format!("connect tema IPC {}: {err}", sock_path.display()))?;
    stream
        .set_write_timeout(Some(IPC_QUERY_TIMEOUT))
        .map_err(|err| format!("set IPC write timeout: {err}"))?;
    stream
        .set_read_timeout(Some(IPC_QUERY_TIMEOUT))
        .map_err(|err| format!("set IPC read timeout: {err}"))?;

    stream
        .write_all(&encode_line(&Request::Outputs))
        .map_err(|err| format!("write IPC Outputs request: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("flush IPC Outputs request: {err}"))?;

    let mut line_buf = LineBuffer::default();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + IPC_QUERY_TIMEOUT;

    loop {
        while let Some(line) = line_buf
            .next_line()
            .map_err(|err| format!("IPC line error: {err}"))?
        {
            match serde_json::from_str::<Reply>(&line) {
                Ok(Reply::Ok(Response::Outputs(outputs))) => return Ok(outputs),
                Ok(Reply::Error(msg)) => return Err(format!("IPC Outputs error: {msg}")),
                Ok(Reply::Ok(other)) => {
                    return Err(format!("unexpected IPC reply to Outputs: {other:?}"));
                }
                Err(err) => return Err(format!("invalid IPC Outputs reply JSON: {err}")),
            }
        }

        if Instant::now() >= deadline {
            return Err("timed out waiting for IPC Outputs reply".to_string());
        }

        match stream.read(&mut buf) {
            Ok(0) => return Err("IPC socket closed before Outputs reply".to_string()),
            Ok(n) => line_buf.push(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read IPC Outputs reply: {err}")),
        }
    }
}

fn forward_eis_event(
    session_handle: &OwnedObjectPath,
    ev: EisCaptureEvent,
    event_tx: &async_channel::Sender<InputCaptureEvent>,
) -> bool {
    match ev {
        EisCaptureEvent::Activated { barrier_id, activation_id, cursor_pos, .. } => {
            let _ = event_tx.send_blocking(InputCaptureEvent::Activated {
                session_handle: session_handle.clone(),
                activation_id,
                barrier_id,
                cursor_pos,
            });
            true
        }
        EisCaptureEvent::Deactivated { activation_id, .. } => {
            let _ = event_tx.send_blocking(InputCaptureEvent::Deactivated {
                session_handle: session_handle.clone(),
                activation_id,
                cursor_pos: None,
            });
            true
        }
        EisCaptureEvent::Disconnected { .. } => {
            let _ = event_tx.send_blocking(InputCaptureEvent::Disabled {
                session_handle: session_handle.clone(),
            });
            false
        }
    }
}

/// Bridges a session's `EisCaptureEvent` stream and explicit `Disable` calls into `event_tx`
/// in strict FIFO order so `Deactivated` always precedes `Disabled`.
fn run_session_event_bridge(
    session_handle: OwnedObjectPath,
    eis_rx: std::sync::mpsc::Receiver<EisCaptureEvent>,
    disabled_rx: async_channel::Receiver<async_channel::Sender<()>>,
    event_tx: async_channel::Sender<InputCaptureEvent>,
) {
    loop {
        while let Ok(ev) = eis_rx.try_recv() {
            if !forward_eis_event(&session_handle, ev, &event_tx) {
                return;
            }
        }
        while let Ok(ack_tx) = disabled_rx.try_recv() {
            let _ = event_tx.send_blocking(InputCaptureEvent::Disabled {
                session_handle: session_handle.clone(),
            });
            let _ = ack_tx.try_send(());
        }

        match eis_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(ev) => {
                if !forward_eis_event(&session_handle, ev, &event_tx) {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// D-Bus implementation of `org.freedesktop.impl.portal.InputCapture` (v2).
#[derive(Clone)]
pub struct InputCapturePortal {
    registry: PortalRegistry,
    store: InputCaptureStore,
    consent_target: Option<(async_channel::Sender<ConsentWork>, Arc<OwnedFd>)>,
    event_tx: async_channel::Sender<InputCaptureEvent>,
}

impl InputCapturePortal {
    /// Creates a new `org.freedesktop.impl.portal.InputCapture` v2 backend interface.
    pub fn new(
        registry: PortalRegistry,
        store: InputCaptureStore,
        consent_target: Option<(async_channel::Sender<ConsentWork>, Arc<OwnedFd>)>,
        event_tx: async_channel::Sender<InputCaptureEvent>,
    ) -> Self {
        Self { registry, store, consent_target, event_tx }
    }

    /// Returns a handle to the shared [`InputCaptureStore`].
    pub fn store(&self) -> &InputCaptureStore {
        &self.store
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.InputCapture")]
impl InputCapturePortal {
    #[zbus(property, name = "SupportedCapabilities")]
    fn supported_capabilities(&self) -> u32 {
        SUPPORTED_CAPABILITIES
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        INPUT_CAPTURE_VERSION
    }

    #[zbus(name = "CreateSession2")]
    async fn create_session2(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<HashMap<String, OwnedVariant>> {
        if !self.store.insert_session(session_handle.clone()) {
            return Err(zbus::fdo::Error::Failed(format!(
                "InputCapture session already exists: {session_handle}"
            )));
        }

        let close_store = self.store.clone();
        let close_session = session_handle.clone();
        let on_close: CloseCallback = Box::new(move || {
            if let Some(removed) = close_store.remove_session(&close_session) {
                drop(removed.disabled_tx);
                drop(removed.eis_fd);
                if let Some(client) = removed.eis_client {
                    client.lock().unwrap_or_else(|p| p.into_inner()).close();
                }
            }
        });

        if let Err(err) = self
            .registry
            .export_session(conn, session_handle.clone(), on_close)
            .await
        {
            self.store.remove_session(&session_handle);
            return Err(zbus::fdo::Error::Failed(format!(
                "failed to export InputCapture session {session_handle}: {err}"
            )));
        }

        Ok(HashMap::new())
    }

    async fn start(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let Some(raw_caps) = options
            .get("capabilities")
            .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
        else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        let caps = raw_caps & SUPPORTED_CAPABILITIES;
        if caps == 0 {
            return (RESPONSE_OTHER, HashMap::new());
        }

        if !self.store.begin_start(&session_handle) {
            return (RESPONSE_OTHER, HashMap::new());
        }

        let persist_mode = options
            .get("persist_mode")
            .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
            .unwrap_or(0)
            .min(2);
        let restore_data = options.get("restore_data").and_then(decode_ic_restore_data);

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancelled);
        let cancel_consent = self.consent_target.clone();
        let cancel_handle = handle.to_string();
        let on_close: CloseCallback = Box::new(move || {
            cancel_flag.store(true, Ordering::Release);
            if let Some((tx, wakeup)) = cancel_consent {
                let _ = tx.try_send(ConsentWork::Cancel { handle: cancel_handle });
                write_wakeup_byte(&wakeup);
            }
        });

        if self
            .registry
            .export_request(conn, handle.clone(), on_close)
            .await
            .is_err()
        {
            self.store.abort_start(&session_handle);
            return (RESPONSE_OTHER, HashMap::new());
        }

        let restore_matches = restore_data.as_ref().is_some_and(|r| r.matches(caps));
        let effective_persist_mode = if restore_matches {
            persist_mode
        } else {
            let Some((consent_tx, consent_wakeup)) = &self.consent_target else {
                self.registry.remove_request(conn, &handle).await;
                self.store.abort_start(&session_handle);
                return (RESPONSE_OTHER, HashMap::new());
            };

            let (reply_tx, reply_rx) = async_channel::bounded::<ConsentReply>(1);
            let req = PortalConsentRequest {
                app_id,
                title: "Allow Input Capture".to_string(),
                body: "Allow this application to capture keyboard and mouse input at screen edges."
                    .to_string(),
                icon_glyph: None,
                allow_persist: persist_mode > 0,
                confirm_label: "Allow".to_string(),
                deny_label: "Deny".to_string(),
            };
            if consent_tx
                .send(ConsentWork::Prompt { handle: handle.to_string(), request: req, reply_tx })
                .await
                .is_err()
            {
                self.registry.remove_request(conn, &handle).await;
                self.store.abort_start(&session_handle);
                return (RESPONSE_OTHER, HashMap::new());
            }
            write_wakeup_byte(consent_wakeup);

            match reply_rx.recv().await {
                Ok(ConsentReply::Allowed { remember }) => {
                    if cancelled.load(Ordering::Acquire) {
                        self.registry.remove_request(conn, &handle).await;
                        self.store.abort_start(&session_handle);
                        return (RESPONSE_CANCELLED, HashMap::new());
                    }
                    if remember {
                        persist_mode
                    } else {
                        0
                    }
                }
                Ok(ConsentReply::Denied) => {
                    self.registry.remove_request(conn, &handle).await;
                    self.store.abort_start(&session_handle);
                    return (RESPONSE_CANCELLED, HashMap::new());
                }
                Ok(ConsentReply::Error) | Err(_) => {
                    self.registry.remove_request(conn, &handle).await;
                    self.store.abort_start(&session_handle);
                    return (RESPONSE_OTHER, HashMap::new());
                }
            }
        };

        let (eis_tx, eis_rx) = std::sync::mpsc::channel();
        let pointer = (caps & CAPABILITY_POINTER) != 0;
        let keyboard = (caps & CAPABILITY_KEYBOARD) != 0;
        let (client, eis_fd) = match EisControlClient::connect_default(
            EisSessionMode::Receiver,
            pointer,
            keyboard,
            false,
            Some(eis_tx),
        ) {
            Ok(pair) => pair,
            Err(err) => {
                log::warn!("InputCapture EIS connect failed for {session_handle}: {err}");
                self.registry.remove_request(conn, &handle).await;
                self.store.abort_start(&session_handle);
                return (RESPONSE_OTHER, HashMap::new());
            }
        };

        let eis_session_id = client.session_id();
        let client_arc = Arc::new(Mutex::new(client));
        let (disabled_tx, disabled_rx) = async_channel::unbounded();

        let bridge_session = session_handle.clone();
        let bridge_event_tx = self.event_tx.clone();
        if let Err(err) = std::thread::Builder::new()
            .name(format!("ic-eis-bridge-{eis_session_id}"))
            .spawn(move || {
                run_session_event_bridge(bridge_session, eis_rx, disabled_rx, bridge_event_tx);
            })
        {
            log::warn!("failed to spawn InputCapture event bridge: {err}");
            drop(eis_fd);
            client_arc.lock().unwrap_or_else(|p| p.into_inner()).close();
            self.registry.remove_request(conn, &handle).await;
            self.store.abort_start(&session_handle);
            return (RESPONSE_OTHER, HashMap::new());
        }

        if let Err((orphan_client, orphan_fd)) =
            self.store
                .finish_start(&session_handle, client_arc, eis_fd, disabled_tx)
        {
            drop(orphan_fd);
            orphan_client
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .close();
            self.registry.remove_request(conn, &handle).await;
            return (RESPONSE_OTHER, HashMap::new());
        }

        let mut results = HashMap::from([
            ("capabilities".to_string(), OwnedVariant::from(caps)),
            ("clipboard_enabled".to_string(), OwnedVariant::from(false)),
        ]);
        if effective_persist_mode > 0 {
            results.insert(
                "restore_data".to_string(),
                encode_ic_restore_data(&InputCaptureRestoreData { capabilities: caps }),
            );
        }

        self.registry.remove_request(conn, &handle).await;
        (RESPONSE_SUCCESS, results)
    }

    async fn get_zones(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        if !self.store.has_session(&session_handle) {
            return (RESPONSE_OTHER, HashMap::new());
        }

        let (mut zones, mut zone_set) = self.store.current_zones();
        if zones.is_empty() {
            match query_ipc_outputs_with_timeout(&socket_path()) {
                Ok(outputs) => {
                    let _ = self.store.update_zones(&outputs);
                    (zones, zone_set) = self.store.current_zones();
                }
                Err(err) => {
                    log::warn!("InputCapture.GetZones IPC query failed: {err}");
                    return (RESPONSE_OTHER, HashMap::new());
                }
            }
        }

        (
            RESPONSE_SUCCESS,
            HashMap::from([
                ("zones".to_string(), encode_zones_variant(&zones)),
                ("zone_set".to_string(), OwnedVariant::from(zone_set)),
            ]),
        )
    }

    async fn set_pointer_barriers(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
        barriers: Vec<HashMap<String, OwnedVariant>>,
        zone_set: u32,
    ) -> PortalResponse {
        let Some((client, _)) = self.store.started_client(&session_handle) else {
            return (RESPONSE_OTHER, HashMap::new());
        };

        let parsed = parse_pointer_barriers(&barriers);
        let (_, current_zone_set) = self.store.current_zones();
        if zone_set != current_zone_set {
            return (
                RESPONSE_SUCCESS,
                HashMap::from([(
                    "failed_barriers".to_string(),
                    OwnedVariant::try_from(Array::from(parsed.all_ids))
                        .expect("valid failed_barriers array"),
                )]),
            );
        }

        let mut failed_barriers = parsed.failed_ids;
        let eis_failed = {
            let guard = client.lock().unwrap_or_else(|p| p.into_inner());
            guard.set_barriers(parsed.valid_specs)
        };
        match eis_failed {
            Ok(ids) => failed_barriers.extend(ids),
            Err(err) => {
                log::warn!("InputCapture.SetPointerBarriers failed for {session_handle}: {err}");
                return (RESPONSE_OTHER, HashMap::new());
            }
        }

        (
            RESPONSE_SUCCESS,
            HashMap::from([(
                "failed_barriers".to_string(),
                OwnedVariant::try_from(Array::from(failed_barriers))
                    .expect("valid failed_barriers array"),
            )]),
        )
    }

    async fn enable(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let Some((client, _)) = self.store.started_client(&session_handle) else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        let res = client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .enable_capture();
        match res {
            Ok(()) => (RESPONSE_SUCCESS, HashMap::new()),
            Err(err) => {
                log::warn!("InputCapture.Enable failed for {session_handle}: {err}");
                (RESPONSE_OTHER, HashMap::new())
            }
        }
    }

    async fn disable(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let Some((client, disabled_tx)) = self.store.started_client(&session_handle) else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        let res = client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .disable_capture();
        if let Err(err) = res {
            log::warn!("InputCapture.Disable failed for {session_handle}: {err}");
            return (RESPONSE_OTHER, HashMap::new());
        }

        if let Some(tx) = disabled_tx {
            let (ack_tx, ack_rx) = async_channel::bounded(1);
            if tx.send(ack_tx).await.is_ok() {
                let _ = ack_rx.recv().await;
            }
        }
        (RESPONSE_SUCCESS, HashMap::new())
    }

    async fn release(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let Some((client, _)) = self.store.started_client(&session_handle) else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        let cursor_pos = options
            .get("cursor_position")
            .and_then(|v| <(f64, f64)>::try_from(unwrap_variant(v)).ok());
        let res = client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .release_capture(cursor_pos);
        match res {
            Ok(()) => (RESPONSE_SUCCESS, HashMap::new()),
            Err(err) => {
                log::warn!("InputCapture.Release failed for {session_handle}: {err}");
                (RESPONSE_OTHER, HashMap::new())
            }
        }
    }

    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<zbus::OwnedFd> {
        let fd = self
            .store
            .take_eis_fd(&session_handle)
            .map_err(zbus::fdo::Error::Failed)?;
        Ok(zbus::OwnedFd::from(fd))
    }

    #[zbus(signal)]
    pub async fn disabled(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn activated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn deactivated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn zones_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;
}

enum WatchConnectionOutcome {
    Disconnected { saw_traffic: bool },
    ChannelClosed,
}

fn sleep_interruptible(duration: Duration, stop_flag: &AtomicBool) {
    let slice = Duration::from_millis(WATCHER_STOP_SLICE_MS);
    let deadline = Instant::now() + duration;
    while !stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(slice));
    }
}

fn process_outputs_watcher_lines(
    read_buf: &mut LineBuffer,
    outputs_tx: &async_channel::Sender<Vec<tema_ipc::Output>>,
    saw_traffic: &mut bool,
) -> Result<bool, String> {
    while let Some(line) = read_buf
        .next_line()
        .map_err(|err| format!("IPC line error: {err}"))?
    {
        if let Ok(Event::Outputs { outputs }) = serde_json::from_str::<Event>(&line) {
            *saw_traffic = true;
            if outputs_tx.send_blocking(outputs).is_err() {
                return Ok(false);
            }
            continue;
        }
        match serde_json::from_str::<Reply>(&line) {
            Ok(Reply::Ok(Response::Subscribed)) | Ok(Reply::Ok(_)) => {
                *saw_traffic = true;
            }
            Ok(Reply::Error(msg)) => {
                return Err(format!("subscribe rejected: {msg}"));
            }
            Err(err) => {
                log::debug!("ignoring unparseable tema IPC line in outputs watcher: {err}");
            }
        }
    }
    Ok(true)
}

fn watch_outputs_connection(
    sock_path: &Path,
    outputs_tx: &async_channel::Sender<Vec<tema_ipc::Output>>,
    stop_flag: &AtomicBool,
) -> Result<WatchConnectionOutcome, String> {
    let mut stream =
        UnixStream::connect(sock_path).map_err(|err| format!("connect failed: {err}"))?;
    stream
        .set_write_timeout(Some(WATCHER_WRITE_TIMEOUT))
        .map_err(|err| format!("set write timeout failed: {err}"))?;

    let req = Request::Subscribe { events: vec![Topic::Outputs] };
    stream
        .write_all(&encode_line(&req))
        .map_err(|err| format!("write subscribe failed: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("flush subscribe failed: {err}"))?;
    stream
        .set_nonblocking(true)
        .map_err(|err| format!("set nonblocking failed: {err}"))?;

    let mut read_buf = LineBuffer::default();
    let mut buf = [0u8; 4096];
    let mut saw_traffic = false;

    while !stop_flag.load(Ordering::Acquire) {
        let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, PollTimeout::from(WATCHER_POLL_TIMEOUT_MS)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(err) => {
                log::debug!("outputs watcher poll failed: {err}");
                return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
            }
        }

        loop {
            match stream.read(&mut buf) {
                Ok(0) => return Ok(WatchConnectionOutcome::Disconnected { saw_traffic }),
                Ok(n) => {
                    read_buf.push(&buf[..n]);
                    match process_outputs_watcher_lines(&mut read_buf, outputs_tx, &mut saw_traffic)
                    {
                        Ok(true) => {}
                        Ok(false) => return Ok(WatchConnectionOutcome::ChannelClosed),
                        Err(err) => {
                            log::debug!("outputs watcher stream error: {err}");
                            return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => {
                    log::debug!("outputs watcher read error: {err}");
                    return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                }
            }
        }
    }

    Ok(WatchConnectionOutcome::Disconnected { saw_traffic })
}

fn run_outputs_watcher_loop(
    sock_path: &Path,
    outputs_tx: &async_channel::Sender<Vec<tema_ipc::Output>>,
    stop_flag: &AtomicBool,
) {
    let mut backoff_ms = WATCHER_INITIAL_BACKOFF_MS;
    while !stop_flag.load(Ordering::Acquire) {
        match watch_outputs_connection(sock_path, outputs_tx, stop_flag) {
            Ok(WatchConnectionOutcome::ChannelClosed) => break,
            Ok(WatchConnectionOutcome::Disconnected { saw_traffic }) => {
                if saw_traffic {
                    backoff_ms = WATCHER_INITIAL_BACKOFF_MS;
                }
            }
            Err(err) => {
                log::debug!("outputs watcher connect ({}): {err}", sock_path.display());
            }
        }

        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        sleep_interruptible(Duration::from_millis(backoff_ms), stop_flag);
        backoff_ms = (backoff_ms * 2).min(WATCHER_MAX_BACKOFF_MS);
    }
}

/// Spawns a background thread subscribing to `tema-ipc` `Topic::Outputs` and forwarding
/// output layout updates to `outputs_tx` until `stop_flag` is raised or `outputs_tx` closes.
pub fn spawn_outputs_watcher(
    outputs_tx: async_channel::Sender<Vec<tema_ipc::Output>>,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("portal-outputs-watcher".to_string())
        .spawn(move || {
            run_outputs_watcher_loop(&socket_path(), &outputs_tx, &stop_flag);
        })
        .expect("spawn portal-outputs-watcher thread")
}

/// EIS receiver control client abstraction for `InputCapturePortalHandler` (testable without sockets).
pub trait InputCaptureEisClient: Send {
    fn session_id(&self) -> u64;
    fn set_barriers(&self, barriers: Vec<EisBarrierSpec>) -> Result<Vec<u32>, String>;
    fn enable_capture(&self) -> Result<(), String>;
    fn disable_capture(&self) -> Result<(), String>;
    fn release_capture(&self, cursor_pos: Option<(f64, f64)>) -> Result<(), String>;
    fn close(&self);
}

impl InputCaptureEisClient for EisControlClient {
    fn session_id(&self) -> u64 {
        EisControlClient::session_id(self)
    }

    fn set_barriers(&self, barriers: Vec<EisBarrierSpec>) -> Result<Vec<u32>, String> {
        EisControlClient::set_barriers(self, barriers)
    }

    fn enable_capture(&self) -> Result<(), String> {
        EisControlClient::enable_capture(self)
    }

    fn disable_capture(&self) -> Result<(), String> {
        EisControlClient::disable_capture(self)
    }

    fn release_capture(&self, cursor_pos: Option<(f64, f64)>) -> Result<(), String> {
        EisControlClient::release_capture(self, cursor_pos)
    }

    fn close(&self) {
        EisControlClient::close(self);
    }
}

/// Args: `(pointer, keyboard)`.
pub type EisReceiverConnectFn = Arc<
    dyn Fn(
            bool,
            bool,
        ) -> Result<
            (
                Box<dyn InputCaptureEisClient>,
                OwnedFd,
                Option<std::sync::mpsc::Receiver<EisCaptureEvent>>,
            ),
            String,
        > + Send
        + Sync,
>;

/// Queries active compositor outputs for `InputCapture.GetZones`.
pub type QueryOutputsFn = Arc<dyn Fn() -> Result<Vec<tema_ipc::Output>, String> + Send + Sync>;

/// Sink receiving `InputCapturePathEvent` notifications from bridges and zone updates.
pub type InputCaptureEventSink = Arc<dyn Fn(InputCapturePathEvent) + Send + Sync>;

/// Events forwarded from per-session EIS capture bridges and zone updates to the `tema-dbus` loop.
#[derive(Clone, Debug, PartialEq)]
pub enum InputCapturePathEvent {
    Activated {
        session_handle: String,
        activation_id: u32,
        barrier_id: u32,
        cursor_pos: (f64, f64),
    },
    Deactivated {
        session_handle: String,
        activation_id: u32,
        cursor_pos: Option<(f64, f64)>,
    },
    Disabled {
        session_handle: String,
    },
    ZonesChanged {
        session_handle: String,
    },
}

/// Emits an `org.freedesktop.impl.portal.InputCapture` D-Bus signal at `PORTAL_OBJECT_PATH`.
pub fn emit_input_capture_event(
    emitter: tema_dbus::server::SignalEmitter<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    ev: &InputCapturePathEvent,
) {
    match ev {
        InputCapturePathEvent::Disabled { session_handle } => {
            emitter.emit(
                dispatcher,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Disabled",
                vec![Value::ObjectPath(session_handle.clone()), Value::dict_sv(vec![])],
            );
        }
        InputCapturePathEvent::Activated {
            session_handle,
            activation_id,
            barrier_id,
            cursor_pos: (x, y),
        } => {
            let opts = Value::dict_sv(vec![
                ("activation_id".into(), Value::Uint32(*activation_id)),
                ("barrier_id".into(), Value::Uint32(*barrier_id)),
                (
                    "cursor_position".into(),
                    Value::Struct(vec![Value::Double(*x), Value::Double(*y)]),
                ),
            ]);
            emitter.emit(
                dispatcher,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Activated",
                vec![Value::ObjectPath(session_handle.clone()), opts],
            );
        }
        InputCapturePathEvent::Deactivated { session_handle, activation_id, cursor_pos } => {
            let mut entries = vec![("activation_id".into(), Value::Uint32(*activation_id))];
            if let Some((x, y)) = cursor_pos {
                entries.push((
                    "cursor_position".into(),
                    Value::Struct(vec![Value::Double(*x), Value::Double(*y)]),
                ));
            }
            emitter.emit(
                dispatcher,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Deactivated",
                vec![Value::ObjectPath(session_handle.clone()), Value::dict_sv(entries)],
            );
        }
        InputCapturePathEvent::ZonesChanged { session_handle } => {
            emitter.emit(
                dispatcher,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "ZonesChanged",
                vec![Value::ObjectPath(session_handle.clone()), Value::dict_sv(vec![])],
            );
        }
    }
}

/// Encodes an [`InputCaptureRestoreData`] into a `(suv)` `tema_dbus::wire::Value`.
pub fn encode_ic_restore_data_value(desc: &InputCaptureRestoreData) -> Value {
    let json = serde_json::to_string(desc).expect("InputCaptureRestoreData serializes to JSON");
    Value::Struct(vec![
        Value::String(RESTORE_VENDOR.into()),
        Value::Uint32(RESTORE_VERSION),
        Value::Variant(Box::new(Value::String(json))),
    ])
}

/// Decodes a `(suv)` `restore_data` `Value`, returning `None` on foreign vendor, unsupported
/// version, wrong shape, or invalid JSON.
pub fn decode_ic_restore_data_value(v: &Value) -> Option<InputCaptureRestoreData> {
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
    serde_json::from_str(json).ok()
}

/// Encodes [`InputCaptureZone`]s into an `a(uuii)` `Value` in `(width, height, x, y)` order.
pub fn encode_zones_value(zones: &[InputCaptureZone]) -> Value {
    let items = zones
        .iter()
        .map(|z| {
            Value::Struct(vec![
                Value::Uint32(z.width),
                Value::Uint32(z.height),
                Value::Int32(z.x),
                Value::Int32(z.y),
            ])
        })
        .collect();
    Value::Array { elem_sig: "(uuii)".into(), items }
}

/// Parses `SetPointerBarriers` `aa{sv}` entries into `(valid_specs, invalid_ids, all_ids)`.
pub fn parse_pointer_barriers_value(
    barriers: &[HashMap<&str, &Value>],
) -> (Vec<EisBarrierSpec>, Vec<u32>, Vec<u32>) {
    let mut valid_specs = Vec::with_capacity(barriers.len());
    let mut invalid_ids = Vec::new();
    let mut all_ids = Vec::with_capacity(barriers.len());

    for entry in barriers {
        let Some(id) =
            entry
                .get("barrier_id")
                .and_then(|v| match super::server::unwrap_variant(v) {
                    Value::Uint32(id) => Some(*id),
                    _ => None,
                })
        else {
            continue;
        };
        all_ids.push(id);
        let position = entry.get("position").and_then(|v| {
            let Value::Struct(fields) = super::server::unwrap_variant(v) else {
                return None;
            };
            if fields.len() != 4 {
                return None;
            }
            match (
                super::server::unwrap_variant(&fields[0]),
                super::server::unwrap_variant(&fields[1]),
                super::server::unwrap_variant(&fields[2]),
                super::server::unwrap_variant(&fields[3]),
            ) {
                (Value::Int32(x1), Value::Int32(y1), Value::Int32(x2), Value::Int32(y2)) => {
                    Some((*x1, *y1, *x2, *y2))
                }
                _ => None,
            }
        });
        match position {
            Some((x1, y1, x2, y2)) if id != 0 => {
                valid_specs.push(EisBarrierSpec { id, x1, y1, x2, y2 });
            }
            _ => {
                invalid_ids.push(id);
            }
        }
    }

    (valid_specs, invalid_ids, all_ids)
}

type PathDisabledTx = std::sync::mpsc::Sender<std::sync::mpsc::SyncSender<()>>;
type PathEisClient = Arc<Mutex<Box<dyn InputCaptureEisClient>>>;

#[derive(Clone)]
struct PendingIcStart {
    session_handle: String,
    #[allow(dead_code)]
    app_id: String,
    capabilities: u32,
    persist_mode: u32,
    cancelled: Arc<AtomicBool>,
}

struct InputCapturePathSessionEntry {
    app_id: String,
    start_state: SessionStartState,
    capabilities: u32,
    eis_client: Option<PathEisClient>,
    eis_fd: Option<OwnedFd>,
    disabled_tx: Option<PathDisabledTx>,
}

#[derive(Default)]
struct InputCapturePathStoreState {
    zones: Vec<InputCaptureZone>,
    zone_set: u32,
    sessions: HashMap<String, InputCapturePathSessionEntry>,
    pending_starts: HashMap<String, PendingIcStart>,
}

/// `String`-keyed zone-set and session registry for [`InputCapturePortalHandler`].
#[derive(Clone, Default)]
pub struct InputCapturePathStore {
    inner: Arc<Mutex<InputCapturePathStoreState>>,
}

impl InputCapturePathStore {
    /// Creates an empty `InputCapturePathStore`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a new session at `session_handle`; returns `false` if it already exists.
    pub fn create_session(&self, session_handle: String, app_id: String) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.sessions.contains_key(&session_handle) {
            return false;
        }
        guard.sessions.insert(
            session_handle,
            InputCapturePathSessionEntry {
                app_id,
                start_state: SessionStartState::Idle,
                capabilities: 0,
                eis_client: None,
                eis_fd: None,
                disabled_tx: None,
            },
        );
        true
    }

    /// Returns `true` if `session_handle` is currently registered.
    pub fn has_session(&self, session_handle: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.contains_key(session_handle)
    }

    /// Transitions an `Idle` session to `Starting` and returns its `app_id`, or `None`.
    pub fn begin_start(&self, session_handle: &str) -> Option<String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get_mut(session_handle)?;
        if entry.start_state != SessionStartState::Idle {
            return None;
        }
        entry.start_state = SessionStartState::Starting;
        Some(entry.app_id.clone())
    }

    /// Reverts a `Starting` session back to `Idle`.
    pub fn abort_start(&self, session_handle: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.sessions.get_mut(session_handle) {
            if entry.start_state == SessionStartState::Starting {
                entry.start_state = SessionStartState::Idle;
            }
        }
    }

    /// Completes session start, returning `Err((client, eis_fd))` if the session disappeared.
    pub fn finish_start(
        &self,
        session_handle: &str,
        capabilities: u32,
        client: PathEisClient,
        eis_fd: OwnedFd,
        disabled_tx: Option<PathDisabledTx>,
    ) -> Result<(), (PathEisClient, OwnedFd)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle) else {
            return Err((client, eis_fd));
        };
        if entry.start_state != SessionStartState::Starting {
            return Err((client, eis_fd));
        }
        entry.start_state = SessionStartState::Started;
        entry.capabilities = capabilities;
        entry.eis_client = Some(client);
        entry.eis_fd = Some(eis_fd);
        entry.disabled_tx = disabled_tx;
        Ok(())
    }

    /// Returns cloned EIS client and optional `disabled_tx` for a `Started` session.
    pub fn started_client(
        &self,
        session_handle: &str,
    ) -> Option<(PathEisClient, Option<PathDisabledTx>)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(session_handle)?;
        if entry.start_state != SessionStartState::Started {
            return None;
        }
        Some((Arc::clone(entry.eis_client.as_ref()?), entry.disabled_tx.clone()))
    }

    /// Claims the EIS file descriptor once for a `Started` session.
    pub fn take_eis_fd(&self, session_handle: &str) -> Result<OwnedFd, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle) else {
            return Err(format!("unknown InputCapture session {session_handle}"));
        };
        if entry.start_state != SessionStartState::Started {
            return Err(format!("InputCapture session {session_handle} is not started"));
        }
        entry
            .eis_fd
            .take()
            .ok_or_else(|| format!("EIS fd already claimed or unavailable for {session_handle}"))
    }

    /// Removes `session_handle` and returns its `(eis_client, eis_fd, disabled_tx)` resources.
    pub fn remove_session(
        &self,
        session_handle: &str,
    ) -> Option<(Option<PathEisClient>, Option<OwnedFd>, Option<PathDisabledTx>)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .remove(session_handle)
            .map(|entry| (entry.eis_client, entry.eis_fd, entry.disabled_tx))
    }

    /// Returns a snapshot of `(zones, zone_set)`.
    pub fn current_zones(&self) -> (Vec<InputCaptureZone>, u32) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (guard.zones.clone(), guard.zone_set)
    }

    /// Updates cached zones; increments `zone_set` if changed and returns started session handles.
    pub fn update_zones(&self, zones: Vec<InputCaptureZone>) -> Vec<String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.zones == zones {
            return Vec::new();
        }
        guard.zones = zones;
        guard.zone_set = guard.zone_set.wrapping_add(1).max(1);
        guard
            .sessions
            .iter()
            .filter(|(_, s)| s.start_state == SessionStartState::Started)
            .map(|(handle, _)| handle.clone())
            .collect()
    }

    fn store_pending_start(&self, handle: String, pending: PendingIcStart) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_starts.insert(handle, pending);
    }

    fn take_pending_start(&self, handle: &str) -> Option<PendingIcStart> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_starts.remove(handle)
    }
}

fn forward_path_eis_event(
    session_handle: &str,
    ev: EisCaptureEvent,
    event_sink: &InputCaptureEventSink,
) -> bool {
    match ev {
        EisCaptureEvent::Activated { barrier_id, activation_id, cursor_pos, .. } => {
            event_sink(InputCapturePathEvent::Activated {
                session_handle: session_handle.to_string(),
                activation_id,
                barrier_id,
                cursor_pos,
            });
            true
        }
        EisCaptureEvent::Deactivated { activation_id, .. } => {
            event_sink(InputCapturePathEvent::Deactivated {
                session_handle: session_handle.to_string(),
                activation_id,
                cursor_pos: None,
            });
            true
        }
        EisCaptureEvent::Disconnected { .. } => {
            event_sink(InputCapturePathEvent::Disabled {
                session_handle: session_handle.to_string(),
            });
            false
        }
    }
}

fn run_path_event_bridge(
    session_handle: String,
    eis_rx: std::sync::mpsc::Receiver<EisCaptureEvent>,
    disabled_rx: std::sync::mpsc::Receiver<std::sync::mpsc::SyncSender<()>>,
    event_sink: InputCaptureEventSink,
) {
    loop {
        while let Ok(ev) = eis_rx.try_recv() {
            if !forward_path_eis_event(&session_handle, ev, &event_sink) {
                return;
            }
        }
        while let Ok(ack_tx) = disabled_rx.try_recv() {
            event_sink(InputCapturePathEvent::Disabled { session_handle: session_handle.clone() });
            let _ = ack_tx.try_send(());
        }

        match eis_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(ev) => {
                if !forward_path_eis_event(&session_handle, ev, &event_sink) {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn finish_input_capture_start(
    store: &InputCapturePathStore,
    event_sink: &InputCaptureEventSink,
    eis_connect: &EisReceiverConnectFn,
    session_handle: &str,
    caps: u32,
    effective_persist_mode: u32,
) -> (u32, Vec<(String, Value)>) {
    let pointer = (caps & CAPABILITY_POINTER) != 0;
    let keyboard = (caps & CAPABILITY_KEYBOARD) != 0;
    let (client, eis_fd, eis_rx_opt) = match eis_connect(pointer, keyboard) {
        Ok(res) => res,
        Err(err) => {
            log::warn!("InputCapture EIS connect failed for {session_handle}: {err}");
            store.abort_start(session_handle);
            return (RESPONSE_OTHER, vec![]);
        }
    };

    let eis_session_id = client.session_id();
    let client_arc: PathEisClient = Arc::new(Mutex::new(client));

    let disabled_tx = if let Some(eis_rx) = eis_rx_opt {
        let (tx, disabled_rx) = std::sync::mpsc::channel();
        let bridge_session = session_handle.to_string();
        let bridge_sink = Arc::clone(event_sink);
        if let Err(err) = std::thread::Builder::new()
            .name(format!("ic-eis-bridge-{eis_session_id}"))
            .spawn(move || {
                run_path_event_bridge(bridge_session, eis_rx, disabled_rx, bridge_sink);
            })
        {
            log::warn!("failed to spawn InputCapture event bridge: {err}");
            drop(eis_fd);
            client_arc.lock().unwrap_or_else(|p| p.into_inner()).close();
            store.abort_start(session_handle);
            return (RESPONSE_OTHER, vec![]);
        }
        Some(tx)
    } else {
        None
    };

    if let Err((orphan_client, orphan_fd)) =
        store.finish_start(session_handle, caps, client_arc, eis_fd, disabled_tx)
    {
        drop(orphan_fd);
        orphan_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .close();
        return (RESPONSE_OTHER, vec![]);
    }

    let mut results = vec![
        ("capabilities".into(), Value::Uint32(caps)),
        ("clipboard_enabled".into(), Value::Boolean(false)),
    ];
    if effective_persist_mode > 0 {
        results.push((
            "restore_data".into(),
            encode_ic_restore_data_value(&InputCaptureRestoreData { capabilities: caps }),
        ));
    }

    (RESPONSE_SUCCESS, results)
}

const INPUT_CAPTURE_INTROSPECTION_XML: &str = "\
    <method name=\"CreateSession2\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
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
    <method name=\"GetZones\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"SetPointerBarriers\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"aa{sv}\" name=\"barriers\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"zone_set\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"Enable\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"Disable\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"Release\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"ConnectToEIS\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"h\" name=\"fd\" direction=\"out\"/>\n\
    </method>\n\
    <signal name=\"Disabled\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"a{sv}\" name=\"options\"/>\n\
    </signal>\n\
    <signal name=\"Activated\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"a{sv}\" name=\"options\"/>\n\
    </signal>\n\
    <signal name=\"Deactivated\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"a{sv}\" name=\"options\"/>\n\
    </signal>\n\
    <signal name=\"ZonesChanged\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"a{sv}\" name=\"options\"/>\n\
    </signal>\n\
    <property name=\"SupportedCapabilities\" type=\"u\" access=\"read\"/>\n\
    <property name=\"version\" type=\"u\" access=\"read\"/>";

/// `tema-dbus` `InterfaceHandler` for `org.freedesktop.impl.portal.InputCapture` (v2).
#[derive(Clone)]
pub struct InputCapturePortalHandler {
    store: InputCapturePathStore,
    event_sink: InputCaptureEventSink,
    consent_dispatch: Option<ConsentDispatchFn>,
    consent_cancel: Option<ConsentCancelFn>,
    eis_connect: EisReceiverConnectFn,
    query_outputs: QueryOutputsFn,
}

impl InputCapturePortalHandler {
    /// Creates a new `InputCapturePortalHandler`.
    pub fn new(
        store: InputCapturePathStore,
        event_sink: InputCaptureEventSink,
        consent_dispatch: Option<ConsentDispatchFn>,
        consent_cancel: Option<ConsentCancelFn>,
        eis_connect: EisReceiverConnectFn,
        query_outputs: QueryOutputsFn,
    ) -> Self {
        Self {
            store,
            event_sink,
            consent_dispatch,
            consent_cancel,
            eis_connect,
            query_outputs,
        }
    }

    /// Returns a handle to the shared [`InputCapturePathStore`].
    pub fn store(&self) -> &InputCapturePathStore {
        &self.store
    }
}

impl InterfaceHandler<PortalServerState> for InputCapturePortalHandler {
    fn call(
        &mut self,
        state: &mut PortalServerState,
        ctx: &mut CallContext<'_, PortalServerState>,
        member: &str,
        args: Vec<Value>,
        _fds: Vec<OwnedFd>,
    ) -> CallOutcome {
        match member {
            "CreateSession2" => {
                let (Some(session_handle), Some(app_id), Some(_options)) =
                    (arg_object_path(&args, 0), arg_str(&args, 1), arg_vardict(&args, 2))
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (osa{sv})".into(),
                    };
                };

                let close_store = self.store.clone();
                let close_session = session_handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    if let Some((client, eis_fd, disabled_tx)) =
                        close_store.remove_session(&close_session)
                    {
                        drop(disabled_tx);
                        drop(eis_fd);
                        if let Some(client) = client {
                            client.lock().unwrap_or_else(|p| p.into_inner()).close();
                        }
                    }
                });

                if let Err(message) =
                    state.queue_export_session(session_handle.to_string(), on_close)
                {
                    return CallOutcome::Error { name: ERR_FAILED.into(), message };
                }

                if !self
                    .store
                    .create_session(session_handle.to_string(), app_id.to_string())
                {
                    state.cancel_queued_session(session_handle);
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: format!("InputCapture session already exists: {session_handle}"),
                    };
                }

                CallOutcome::Reply(vec![Value::dict_sv(vec![])])
            }
            "Start" => {
                let (
                    Some(handle),
                    Some(session_handle),
                    Some(app_id),
                    Some(_parent_window),
                    Some(options),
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

                let Some(raw_caps) = options.get("capabilities").and_then(|v| {
                    match super::server::unwrap_variant(v) {
                        Value::Uint32(n) => Some(*n),
                        _ => None,
                    }
                }) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };
                let caps = raw_caps & SUPPORTED_CAPABILITIES;
                if caps == 0 {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let Some(_stored_app_id) = self.store.begin_start(session_handle) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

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
                    .and_then(|v| decode_ic_restore_data_value(v));
                let restore_matches = restore_data.as_ref().is_some_and(|r| r.matches(caps));

                if restore_matches {
                    let (code, results) = finish_input_capture_start(
                        &self.store,
                        &self.event_sink,
                        &self.eis_connect,
                        session_handle,
                        caps,
                        persist_mode,
                    );
                    return CallOutcome::Reply(portal_response_body(code, results));
                }

                let Some(consent_dispatch) = &self.consent_dispatch else {
                    self.store.abort_start(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

                let cancelled = Arc::new(AtomicBool::new(false));
                let cancel_flag = Arc::clone(&cancelled);
                let cancel_fn = self.consent_cancel.clone();
                let cancel_handle = handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    cancel_flag.store(true, Ordering::SeqCst);
                    if let Some(cancel) = cancel_fn {
                        cancel(cancel_handle);
                    }
                });

                if state
                    .queue_export_request(handle.to_string(), on_close)
                    .is_err()
                {
                    self.store.abort_start(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let req = PortalConsentRequest {
                    app_id: app_id.to_string(),
                    title: "Allow Input Capture".to_string(),
                    body:
                        "Allow this application to capture keyboard and mouse input at screen edges."
                            .to_string(),
                    icon_glyph: None,
                    allow_persist: persist_mode > 0,
                    confirm_label: "Allow".to_string(),
                    deny_label: "Deny".to_string(),
                };
                if !consent_dispatch(handle.to_string(), req) {
                    state.cancel_queued_request(handle);
                    self.store.abort_start(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let Some(reply) = ctx.defer_reply() else {
                    state.cancel_queued_request(handle);
                    self.store.abort_start(session_handle);
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: "failed to defer InputCapture.Start reply".into(),
                    };
                };

                self.store.store_pending_start(
                    handle.to_string(),
                    PendingIcStart {
                        session_handle: session_handle.to_string(),
                        app_id: app_id.to_string(),
                        capabilities: caps,
                        persist_mode,
                        cancelled,
                    },
                );
                state
                    .pending_input_captures
                    .insert(handle.to_string(), reply);
                CallOutcome::Deferred
            }
            "GetZones" => {
                let (Some(_handle), Some(session_handle), Some(_app_id), Some(_options)) = (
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

                if !self.store.has_session(session_handle) {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let (mut zones, mut zone_set) = self.store.current_zones();
                if zones.is_empty() {
                    match (self.query_outputs)() {
                        Ok(outputs) => {
                            let _ = self.store.update_zones(zones_from_ipc_outputs(&outputs));
                            (zones, zone_set) = self.store.current_zones();
                        }
                        Err(err) => {
                            log::warn!("InputCapture.GetZones IPC query failed: {err}");
                            return CallOutcome::Reply(portal_response_body(
                                RESPONSE_OTHER,
                                vec![],
                            ));
                        }
                    }
                }

                CallOutcome::Reply(portal_response_body(
                    RESPONSE_SUCCESS,
                    vec![
                        ("zones".into(), encode_zones_value(&zones)),
                        ("zone_set".into(), Value::Uint32(zone_set)),
                    ],
                ))
            }
            "SetPointerBarriers" => {
                let (
                    Some(_handle),
                    Some(session_handle),
                    Some(_app_id),
                    Some(_options),
                    Some(barriers),
                    Some(zone_set),
                ) = (
                    arg_object_path(&args, 0),
                    arg_object_path(&args, 1),
                    arg_str(&args, 2),
                    arg_vardict(&args, 3),
                    arg_vardict_array(&args, 4),
                    arg_u32(&args, 5),
                )
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (oosa{sv}aa{sv}u)".into(),
                    };
                };

                let Some((client, _)) = self.store.started_client(session_handle) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

                let (valid_specs, invalid_ids, all_ids) = parse_pointer_barriers_value(&barriers);
                let (_, current_zone_set) = self.store.current_zones();
                if zone_set != current_zone_set {
                    let failed = Value::Array {
                        elem_sig: "u".into(),
                        items: all_ids.into_iter().map(Value::Uint32).collect(),
                    };
                    return CallOutcome::Reply(portal_response_body(
                        RESPONSE_SUCCESS,
                        vec![("failed_barriers".into(), failed)],
                    ));
                }

                let mut failed_barriers = invalid_ids;
                let eis_failed = {
                    let guard = client.lock().unwrap_or_else(|p| p.into_inner());
                    guard.set_barriers(valid_specs)
                };
                match eis_failed {
                    Ok(ids) => failed_barriers.extend(ids),
                    Err(err) => {
                        log::warn!(
                            "InputCapture.SetPointerBarriers failed for {session_handle}: {err}"
                        );
                        return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                    }
                }

                let failed = Value::Array {
                    elem_sig: "u".into(),
                    items: failed_barriers.into_iter().map(Value::Uint32).collect(),
                };
                CallOutcome::Reply(portal_response_body(
                    RESPONSE_SUCCESS,
                    vec![("failed_barriers".into(), failed)],
                ))
            }
            "Enable" => {
                let (Some(session_handle), Some(_app_id), Some(_options)) =
                    (arg_object_path(&args, 0), arg_str(&args, 1), arg_vardict(&args, 2))
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (osa{sv})".into(),
                    };
                };

                let Some((client, _)) = self.store.started_client(session_handle) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };
                let res = client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .enable_capture();
                match res {
                    Ok(()) => CallOutcome::Reply(portal_response_body(RESPONSE_SUCCESS, vec![])),
                    Err(err) => {
                        log::warn!("InputCapture.Enable failed for {session_handle}: {err}");
                        CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]))
                    }
                }
            }
            "Disable" => {
                let (Some(session_handle), Some(_app_id), Some(_options)) =
                    (arg_object_path(&args, 0), arg_str(&args, 1), arg_vardict(&args, 2))
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (osa{sv})".into(),
                    };
                };

                let Some((client, disabled_tx)) = self.store.started_client(session_handle) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };
                let res = client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .disable_capture();
                if let Err(err) = res {
                    log::warn!("InputCapture.Disable failed for {session_handle}: {err}");
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                if let Some(tx) = disabled_tx {
                    let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    if tx.send(ack_tx).is_ok() {
                        let _ = ack_rx.recv();
                    }
                } else {
                    (self.event_sink)(InputCapturePathEvent::Disabled {
                        session_handle: session_handle.to_string(),
                    });
                }

                CallOutcome::Reply(portal_response_body(RESPONSE_SUCCESS, vec![]))
            }
            "Release" => {
                let (Some(session_handle), Some(_app_id), Some(options)) =
                    (arg_object_path(&args, 0), arg_str(&args, 1), arg_vardict(&args, 2))
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (osa{sv})".into(),
                    };
                };

                let Some((client, _)) = self.store.started_client(session_handle) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };
                let cursor_pos = options.get("cursor_position").and_then(|v| {
                    let Value::Struct(fields) = super::server::unwrap_variant(v) else {
                        return None;
                    };
                    if fields.len() != 2 {
                        return None;
                    }
                    match (
                        super::server::unwrap_variant(&fields[0]),
                        super::server::unwrap_variant(&fields[1]),
                    ) {
                        (Value::Double(x), Value::Double(y)) => Some((*x, *y)),
                        _ => None,
                    }
                });

                let res = client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .release_capture(cursor_pos);
                match res {
                    Ok(()) => CallOutcome::Reply(portal_response_body(RESPONSE_SUCCESS, vec![])),
                    Err(err) => {
                        log::warn!("InputCapture.Release failed for {session_handle}: {err}");
                        CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]))
                    }
                }
            }
            "ConnectToEIS" => {
                let (Some(session_handle), Some(_app_id), Some(_options)) =
                    (arg_object_path(&args, 0), arg_str(&args, 1), arg_vardict(&args, 2))
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (osa{sv})".into(),
                    };
                };

                match self.store.take_eis_fd(session_handle) {
                    Ok(fd) => {
                        CallOutcome::ReplyWithFds { body: vec![Value::UnixFd(0)], fds: vec![fd] }
                    }
                    Err(message) => CallOutcome::Error { name: ERR_FAILED.into(), message },
                }
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn get_property(&self, _state: &PortalServerState, name: &str) -> Result<Value, PropertyError> {
        match name {
            "SupportedCapabilities" => Ok(Value::Uint32(SUPPORTED_CAPABILITIES)),
            "version" => Ok(Value::Uint32(INPUT_CAPTURE_VERSION)),
            _ => Err(PropertyError::UnknownProperty),
        }
    }

    fn get_all_properties(&self, _state: &PortalServerState) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("SupportedCapabilities".to_string(), Value::Uint32(SUPPORTED_CAPABILITIES)),
            ("version".to_string(), Value::Uint32(INPUT_CAPTURE_VERSION)),
        ])
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(INPUT_CAPTURE_INTROSPECTION_XML)
    }
}

/// Completes a deferred `InputCapture.Start` call after user consent resolves.
pub fn complete_input_capture_consent(
    state: &mut PortalServerState,
    server: &mut ObjectServer<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    handler: &InputCapturePortalHandler,
    handle: &str,
    reply: Option<ConsentReply>,
) {
    state.remove_request(server, handle);
    let Some(pending) = handler.store.take_pending_start(handle) else {
        return;
    };
    let reply_handle = state.pending_input_captures.remove(handle);

    if pending.cancelled.load(Ordering::SeqCst) {
        handler.store.abort_start(&pending.session_handle);
        if let Some(rh) = reply_handle {
            rh.reply(dispatcher, portal_response_body(RESPONSE_CANCELLED, vec![]));
        }
        return;
    }

    let (code, results) = match reply {
        Some(ConsentReply::Allowed { remember }) => {
            let effective_persist_mode = if remember { pending.persist_mode } else { 0 };
            finish_input_capture_start(
                &handler.store,
                &handler.event_sink,
                &handler.eis_connect,
                &pending.session_handle,
                pending.capabilities,
                effective_persist_mode,
            )
        }
        Some(ConsentReply::Denied) => {
            handler.store.abort_start(&pending.session_handle);
            (RESPONSE_CANCELLED, vec![])
        }
        Some(ConsentReply::Error) | None => {
            handler.store.abort_start(&pending.session_handle);
            (RESPONSE_OTHER, vec![])
        }
    };

    if let Some(rh) = reply_handle {
        rh.reply(dispatcher, portal_response_body(code, results));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
        path::PathBuf,
    };

    use super::*;

    fn make_output(
        name: &str,
        enabled: bool,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        scale: f64,
        mirror_of: Option<&str>,
    ) -> tema_ipc::Output {
        tema_ipc::Output {
            name: name.to_string(),
            make: "Test".to_string(),
            model: "Monitor".to_string(),
            description: "Test Monitor".to_string(),
            enabled,
            x,
            y,
            width,
            height,
            refresh_mhz: 60_000,
            scale,
            active_workspace: None,
            powered: true,
            modes: Vec::new(),
            mirror_of: mirror_of.map(str::to_string),
            supersample: None,
        }
    }

    #[test]
    fn input_capture_zones_logical_scaling_mirror_filtering_and_barrier_parsing() {
        let outputs = vec![
            make_output("eDP-1", true, 0, 0, 2880, 1800, 2.0, None),
            make_output("DP-1", true, 1440, 0, 2560, 1440, 1.0, None),
            make_output("HDMI-A-1", true, 0, 0, 1920, 1080, 1.0, Some("eDP-1")),
            make_output("DP-2", false, 4000, 0, 1920, 1080, 1.0, None),
        ];

        let zones = zones_from_ipc_outputs(&outputs);
        assert_eq!(
            zones,
            vec![
                InputCaptureZone { width: 1440, height: 900, x: 0, y: 0 },
                InputCaptureZone { width: 2560, height: 1440, x: 1440, y: 0 },
            ]
        );

        let encoded = encode_zones_variant(&zones);
        assert_eq!(encoded.value_signature().to_string(), "a(uuii)");
        let decoded = Vec::<(u32, u32, i32, i32)>::try_from(encoded).unwrap();
        assert_eq!(decoded, vec![(1440, 900, 0, 0), (2560, 1440, 1440, 0)]);

        // Zone store increments zone_set only on changes and returns started sessions.
        let store = InputCaptureStore::new();
        assert_eq!(store.current_zones(), (Vec::new(), 0));
        assert!(store.update_zones(&outputs).is_empty());
        assert_eq!(store.current_zones(), (zones.clone(), 1));
        assert!(store.update_zones(&outputs).is_empty());
        assert_eq!(store.current_zones().1, 1);

        // Barrier parsing: valid, zero-id, missing-position, and missing-id entries.
        let raw_barriers = vec![
            HashMap::from([
                ("barrier_id".to_string(), OwnedVariant::from(10u32)),
                (
                    "position".to_string(),
                    OwnedVariant::try_from(Structure::from((0i32, 0i32, 0i32, 900i32))).unwrap(),
                ),
            ]),
            HashMap::from([
                ("barrier_id".to_string(), OwnedVariant::from(0u32)),
                (
                    "position".to_string(),
                    OwnedVariant::try_from(Structure::from((0i32, 0i32, 100i32, 0i32))).unwrap(),
                ),
            ]),
            HashMap::from([("barrier_id".to_string(), OwnedVariant::from(20u32))]),
            HashMap::from([(
                "position".to_string(),
                OwnedVariant::try_from(Structure::from((1i32, 2i32, 3i32, 4i32))).unwrap(),
            )]),
        ];
        let parsed = parse_pointer_barriers(&raw_barriers);
        assert_eq!(parsed.all_ids, vec![10, 0, 20]);
        assert_eq!(
            parsed.valid_specs,
            vec![EisBarrierSpec { id: 10, x1: 0, y1: 0, x2: 0, y2: 900 }]
        );
        assert_eq!(parsed.failed_ids, vec![0, 20]);

        // Stale zone_set check via InputCapturePortal::set_pointer_barriers.
        let (event_tx, _event_rx) = async_channel::unbounded();
        let portal = InputCapturePortal::new(PortalRegistry::new(), store.clone(), None, event_tx);
        assert_eq!(portal.supported_capabilities(), SUPPORTED_CAPABILITIES);
        assert_eq!(portal.version(), INPUT_CAPTURE_VERSION);

        let sess =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/ic1").unwrap();
        assert!(store.insert_session(sess.clone()));
        assert!(store.begin_start(&sess));
        assert!(!store.begin_start(&sess));

        let (eis_client, eis_fd, _req_handle, _server_thread) = spawn_mock_eis_client();
        let (disabled_tx, _disabled_rx) = async_channel::unbounded();
        assert!(store
            .finish_start(&sess, Arc::new(Mutex::new(eis_client)), eis_fd, disabled_tx)
            .is_ok());
        assert!(!store.begin_start(&sess));

        let stale_handle =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/b1").unwrap();
        let (code, mut res) = futures_lite::future::block_on(portal.set_pointer_barriers(
            stale_handle,
            sess.clone(),
            "org.example.InputLeap".to_string(),
            HashMap::new(),
            raw_barriers,
            999, // stale zone_set != 1
        ));
        assert_eq!(code, RESPONSE_SUCCESS);
        let failed = Vec::<u32>::try_from(res.remove("failed_barriers").unwrap()).unwrap();
        assert_eq!(failed, vec![10, 0, 20]);

        // ConnectToEIS moves fd once.
        assert!(store.take_eis_fd(&sess).is_ok());
        assert!(store.take_eis_fd(&sess).is_err());
    }

    fn spawn_mock_eis_client() -> (EisControlClient, OwnedFd, PathBuf, std::thread::JoinHandle<()>)
    {
        use std::os::fd::FromRawFd;
        let tmp_dir = std::env::temp_dir().join(format!(
            "tema-ic-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let sock_path = tmp_dir.join("tema-eis.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();

            let mut pipe_fds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            let dummy_r = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
            let dummy_w = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
            let reply =
                crate::portal::eis_client::EisControlReply::SessionCreated { session_id: 7 };
            let payload = encode_line(&reply);
            let raw_fds = [dummy_r.as_raw_fd()];
            let cmsgs = [nix::sys::socket::ControlMessage::ScmRights(&raw_fds)];
            let iov = [std::io::IoSlice::new(&payload)];
            nix::sys::socket::sendmsg::<()>(
                stream.as_raw_fd(),
                &iov,
                &cmsgs,
                nix::sys::socket::MsgFlags::empty(),
                None,
            )
            .unwrap();
            drop(dummy_r);
            drop(dummy_w);

            // Drain until client closes.
            line.clear();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                line.clear();
            }
            let _ = std::fs::remove_dir_all(&tmp_dir);
        });

        let (eis_tx, _eis_rx) = std::sync::mpsc::channel();
        let (client, fd) = EisControlClient::connect_path(
            &sock_path,
            EisSessionMode::Receiver,
            true,
            true,
            false,
            Some(eis_tx),
        )
        .unwrap();
        (client, fd, sock_path, server)
    }

    #[test]
    fn input_capture_restore_data_and_signal_options() {
        let data = InputCaptureRestoreData { capabilities: SUPPORTED_CAPABILITIES };
        let encoded = encode_ic_restore_data(&data);
        assert_eq!(encoded.value_signature().to_string(), "(suv)");
        assert_eq!(decode_ic_restore_data(&encoded), Some(data.clone()));
        assert!(data.matches(CAPABILITY_KEYBOARD));
        assert!(data.matches(CAPABILITY_POINTER));
        assert!(!data.matches(0));

        let act = build_activated_options(42, 7, (100.5, 200.25));
        assert_eq!(u32::try_from(&act["activation_id"]).unwrap(), 42);
        assert_eq!(u32::try_from(&act["barrier_id"]).unwrap(), 7);
        assert_eq!(<(f64, f64)>::try_from(&*act["cursor_position"]).unwrap(), (100.5, 200.25));

        let deact_none = build_deactivated_options(42, None);
        assert_eq!(u32::try_from(&deact_none["activation_id"]).unwrap(), 42);
        assert!(!deact_none.contains_key("cursor_position"));

        let deact_pos = build_deactivated_options(42, Some((10.0, 20.0)));
        assert_eq!(<(f64, f64)>::try_from(&*deact_pos["cursor_position"]).unwrap(), (10.0, 20.0));
    }

    #[test]
    fn input_capture_bridge_preserves_deactivated_before_disabled_fifo_order() {
        let sess =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/ic_fifo").unwrap();
        let (eis_tx, eis_rx) = std::sync::mpsc::channel();
        let (disabled_tx, disabled_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();

        eis_tx
            .send(EisCaptureEvent::Activated {
                session_id: 1,
                barrier_id: 3,
                activation_id: 9,
                cursor_pos: (0.0, 50.0),
            })
            .unwrap();
        eis_tx
            .send(EisCaptureEvent::Deactivated { session_id: 1, activation_id: 9 })
            .unwrap();
        let (ack_tx, ack_rx) = async_channel::bounded(1);
        disabled_tx.try_send(ack_tx).unwrap();
        drop(disabled_tx);
        drop(eis_tx);

        futures_lite::future::block_on(async move {
            run_session_event_bridge(sess, eis_rx, disabled_rx, event_tx);
            ack_rx.recv().await.unwrap();

            assert!(matches!(
                event_rx.recv().await.unwrap(),
                InputCaptureEvent::Activated { activation_id: 9, barrier_id: 3, .. }
            ));
            assert!(matches!(
                event_rx.recv().await.unwrap(),
                InputCaptureEvent::Deactivated { activation_id: 9, cursor_pos: None, .. }
            ));
            assert!(matches!(event_rx.recv().await.unwrap(), InputCaptureEvent::Disabled { .. }));
            assert!(event_rx.try_recv().is_err());
        });
    }

    #[test]
    fn outputs_watcher_forwards_events_and_stops_cleanly() {
        let tmp_dir = std::env::temp_dir()
            .join(format!("tema-ic-outputs-watcher-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let sock_path: PathBuf = tmp_dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Request = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(req, Request::Subscribe { events: vec![Topic::Outputs] });

            stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .unwrap();
            let out = make_output("DP-1", true, 0, 0, 1920, 1080, 1.0, None);
            stream
                .write_all(&encode_line(&Event::Outputs { outputs: vec![out] }))
                .unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(250));
        });

        let (outputs_tx, outputs_rx) = async_channel::unbounded();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let sock_bg = sock_path.clone();
        let watcher = std::thread::spawn(move || {
            run_outputs_watcher_loop(&sock_bg, &outputs_tx, &stop_bg);
        });

        let received = outputs_rx.recv_blocking().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].name, "DP-1");

        stop_flag.store(true, Ordering::Release);
        watcher.join().unwrap();
        server_handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn received_ic_call(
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
        msg.sender = Some(":1.77".to_string());
        msg.body = body;
        tema_dbus::ReceivedMessage { msg, fds: Vec::new() }
    }

    fn take_ic_sends(
        dispatcher: &mut Dispatcher<PortalServerState>,
        conn_id: tema_dbus::connection::DbusConnectionId<PortalServerState>,
    ) -> Vec<(tema_dbus::wire::Message, Vec<OwnedFd>)> {
        dispatcher
            .test_take_actions_for::<tema_dbus::connection::DbusAction, _>(conn_id)
            .into_iter()
            .map(|action| match action {
                tema_dbus::connection::DbusAction::Send { msg, fds } => (msg, fds),
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    fn make_pipe_write_fd() -> OwnedFd {
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        drop(read_fd);
        write_fd
    }

    #[derive(Default)]
    struct FakeIcEisLog {
        barriers_calls: Vec<Vec<EisBarrierSpec>>,
        enable_calls: usize,
        disable_calls: usize,
        release_calls: Vec<Option<(f64, f64)>>,
        closed_calls: usize,
    }

    struct FakeIcEisClient {
        id: u64,
        log: Arc<Mutex<FakeIcEisLog>>,
        eis_failed_ids: Vec<u32>,
    }

    impl InputCaptureEisClient for FakeIcEisClient {
        fn session_id(&self) -> u64 {
            self.id
        }

        fn set_barriers(&self, barriers: Vec<EisBarrierSpec>) -> Result<Vec<u32>, String> {
            self.log.lock().unwrap().barriers_calls.push(barriers);
            Ok(self.eis_failed_ids.clone())
        }

        fn enable_capture(&self) -> Result<(), String> {
            self.log.lock().unwrap().enable_calls += 1;
            Ok(())
        }

        fn disable_capture(&self) -> Result<(), String> {
            self.log.lock().unwrap().disable_calls += 1;
            Ok(())
        }

        fn release_capture(&self, cursor_pos: Option<(f64, f64)>) -> Result<(), String> {
            self.log.lock().unwrap().release_calls.push(cursor_pos);
            Ok(())
        }

        fn close(&self) {
            self.log.lock().unwrap().closed_calls += 1;
        }
    }

    #[test]
    fn input_capture_handler_create_start_zones_barriers_enable_disable_release_and_eis_fd() {
        use tema_dbus::{
            connection::DbusConnectionId,
            server::{
                ObjectServer, ERR_UNKNOWN_METHOD, ERR_UNKNOWN_PROPERTY, INTROSPECTABLE_INTERFACE,
                PROPERTIES_INTERFACE,
            },
            wire::MessageType,
        };

        let conn_id = DbusConnectionId::<PortalServerState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = InputCapturePathStore::new();
        let events = Arc::new(Mutex::new(Vec::<InputCapturePathEvent>::new()));
        let events_cb = Arc::clone(&events);
        let event_sink: InputCaptureEventSink = Arc::new(move |ev| {
            events_cb.lock().unwrap().push(ev);
        });

        let prompts = Arc::new(Mutex::new(Vec::<(String, PortalConsentRequest)>::new()));
        let prompts_cb = Arc::clone(&prompts);
        let consent_dispatch: ConsentDispatchFn = Arc::new(move |handle, req| {
            prompts_cb.lock().unwrap().push((handle, req));
            true
        });
        let cancelled = Arc::new(Mutex::new(Vec::<String>::new()));
        let cancelled_cb = Arc::clone(&cancelled);
        let consent_cancel: ConsentCancelFn = Arc::new(move |handle| {
            cancelled_cb.lock().unwrap().push(handle);
        });

        let eis_log = Arc::new(Mutex::new(FakeIcEisLog::default()));
        let eis_log_cb = Arc::clone(&eis_log);
        let eis_connect: EisReceiverConnectFn = Arc::new(move |pointer, keyboard| {
            assert!(pointer && keyboard);
            let client: Box<dyn InputCaptureEisClient> = Box::new(FakeIcEisClient {
                id: 42,
                log: Arc::clone(&eis_log_cb),
                eis_failed_ids: vec![77],
            });
            Ok((client, make_pipe_write_fd(), None))
        });

        let query_outputs: QueryOutputsFn = Arc::new(|| {
            Ok(vec![
                make_output("eDP-1", true, 0, 0, 2880, 1800, 2.0, None),
                make_output("HDMI-A-1", true, 0, 0, 1920, 1080, 1.0, Some("eDP-1")),
            ])
        });

        let handler = InputCapturePortalHandler::new(
            store.clone(),
            event_sink.clone(),
            Some(consent_dispatch),
            Some(consent_cancel),
            eis_connect,
            query_outputs,
        );
        server.at(PORTAL_OBJECT_PATH, INPUT_CAPTURE_IFACE, handler.clone());

        // Properties & Introspect
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                1,
                PORTAL_OBJECT_PATH,
                PROPERTIES_INTERFACE,
                "GetAll",
                vec![Value::String(INPUT_CAPTURE_IFACE.into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                2,
                PORTAL_OBJECT_PATH,
                PROPERTIES_INTERFACE,
                "Get",
                vec![
                    Value::String(INPUT_CAPTURE_IFACE.into()),
                    Value::String("MissingProp".into()),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_ic_call(3, PORTAL_OBJECT_PATH, INTROSPECTABLE_INTERFACE, "Introspect", vec![]),
            &mut dispatcher,
        );

        // CreateSession2
        let sess_path = "/org/freedesktop/portal/desktop/session/1/ic_main";
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                4,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "CreateSession2",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(store.has_session(sess_path));
        assert!(server.has_interface(sess_path, super::super::server::SESSION_IFACE));

        // Duplicate CreateSession2 fails without clobbering existing session
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                5,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "CreateSession2",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.Other".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        assert!(state.pending_ops.is_empty());

        // Start (deferred for consent)
        let req_start = "/org/freedesktop/portal/desktop/request/1/ic_start";
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                6,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Start",
                vec![
                    Value::ObjectPath(req_start.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::String("wayland:1".into()),
                    Value::dict_sv(vec![
                        ("capabilities".into(), Value::Uint32(SUPPORTED_CAPABILITIES)),
                        ("persist_mode".into(), Value::Uint32(2)),
                    ]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert_eq!(prompts.lock().unwrap().len(), 1);
        assert_eq!(prompts.lock().unwrap()[0].0, req_start);
        assert!(prompts.lock().unwrap()[0].1.allow_persist);
        assert!(server.has_interface(req_start, super::super::server::REQUEST_IFACE));

        complete_input_capture_consent(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req_start,
            Some(ConsentReply::Allowed { remember: true }),
        );
        assert!(!server.has_path(req_start));
        assert!(cancelled.lock().unwrap().is_empty());

        // GetZones
        let req_zones = "/org/freedesktop/portal/desktop/request/1/ic_zones";
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                7,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "GetZones",
                vec![
                    Value::ObjectPath(req_zones.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );

        // SetPointerBarriers: stale zone_set short-circuits; matching zone_set merges invalid + EIS failed IDs.
        let barriers_arg = Value::Array {
            elem_sig: "a{sv}".into(),
            items: vec![
                Value::dict_sv(vec![
                    ("barrier_id".into(), Value::Uint32(10)),
                    (
                        "position".into(),
                        Value::Struct(vec![
                            Value::Int32(0),
                            Value::Int32(0),
                            Value::Int32(0),
                            Value::Int32(900),
                        ]),
                    ),
                ]),
                Value::dict_sv(vec![
                    ("barrier_id".into(), Value::Uint32(0)),
                    (
                        "position".into(),
                        Value::Struct(vec![
                            Value::Int32(0),
                            Value::Int32(0),
                            Value::Int32(100),
                            Value::Int32(0),
                        ]),
                    ),
                ]),
                Value::dict_sv(vec![("barrier_id".into(), Value::Uint32(20))]),
            ],
        };
        let req_b_stale = "/org/freedesktop/portal/desktop/request/1/ic_b_stale";
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                8,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "SetPointerBarriers",
                vec![
                    Value::ObjectPath(req_b_stale.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                    barriers_arg.clone(),
                    Value::Uint32(99),
                ],
            ),
            &mut dispatcher,
        );
        let req_b_ok = "/org/freedesktop/portal/desktop/request/1/ic_b_ok";
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                9,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "SetPointerBarriers",
                vec![
                    Value::ObjectPath(req_b_ok.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                    barriers_arg,
                    Value::Uint32(1),
                ],
            ),
            &mut dispatcher,
        );

        // Enable, Disable (emits Disabled via event_sink when disabled_tx is None), Release
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                10,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Enable",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                11,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Disable",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                12,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Release",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![(
                        "cursor_position".into(),
                        Value::Struct(vec![Value::Double(12.5), Value::Double(34.25)]),
                    )]),
                ],
            ),
            &mut dispatcher,
        );

        // ConnectToEIS once succeeds with 1 fd; second call fails with ERR_FAILED
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                13,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "ConnectToEIS",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                14,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "ConnectToEIS",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.InputLeap".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );

        // Invalid args & unknown method
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                15,
                PORTAL_OBJECT_PATH,
                INPUT_CAPTURE_IFACE,
                "Enable",
                vec![Value::Uint32(1)],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_ic_call(16, PORTAL_OBJECT_PATH, INPUT_CAPTURE_IFACE, "Bogus", vec![]),
            &mut dispatcher,
        );

        // Session.Close removes session and closes fake EIS client
        server.dispatch_method_call(
            &mut state,
            received_ic_call(17, sess_path, super::super::server::SESSION_IFACE, "Close", vec![]),
            &mut dispatcher,
        );
        assert!(!store.has_session(sess_path));
        assert!(!server.has_path(sess_path));

        // Verify EIS client interactions
        {
            let log = eis_log.lock().unwrap();
            assert_eq!(
                log.barriers_calls,
                vec![vec![EisBarrierSpec { id: 10, x1: 0, y1: 0, x2: 0, y2: 900 }]]
            );
            assert_eq!(log.enable_calls, 1);
            assert_eq!(log.disable_calls, 1);
            assert_eq!(log.release_calls, vec![Some((12.5, 34.25))]);
            assert_eq!(log.closed_calls, 1);
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec![InputCapturePathEvent::Disabled { session_handle: sess_path.to_string() }]
        );

        let sent = take_ic_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 17);

        // 1: GetAll properties
        assert_eq!(sent[0].0.kind, MessageType::MethodReturn);
        assert_eq!(
            sent[0].0.body,
            vec![Value::dict_sv(vec![
                ("SupportedCapabilities".into(), Value::Uint32(SUPPORTED_CAPABILITIES)),
                ("version".into(), Value::Uint32(INPUT_CAPTURE_VERSION)),
            ])]
        );
        // 2: Unknown property
        assert_eq!(sent[1].0.kind, MessageType::Error);
        assert_eq!(sent[1].0.error_name.as_deref(), Some(ERR_UNKNOWN_PROPERTY));
        // 3: Introspect XML
        let Value::String(xml) = &sent[2].0.body[0] else {
            panic!("expected introspection xml");
        };
        for name in [
            "CreateSession2",
            "Start",
            "GetZones",
            "SetPointerBarriers",
            "Enable",
            "Disable",
            "Release",
            "ConnectToEIS",
            "Disabled",
            "Activated",
            "Deactivated",
            "ZonesChanged",
            "SupportedCapabilities",
            "version",
        ] {
            assert!(xml.contains(name), "missing {name} in introspection xml");
        }
        // 4: CreateSession2 ok
        assert_eq!(sent[3].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[3].0.body, vec![Value::dict_sv(vec![])]);
        // 5: Duplicate CreateSession2 error
        assert_eq!(sent[4].0.kind, MessageType::Error);
        assert_eq!(sent[4].0.error_name.as_deref(), Some(ERR_FAILED));
        // 6: Start reply (sent at index 5 after complete_input_capture_consent)
        assert_eq!(sent[5].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[5].0.reply_serial, Some(6));
        assert_eq!(
            sent[5].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![
                    ("capabilities".into(), Value::Uint32(SUPPORTED_CAPABILITIES)),
                    ("clipboard_enabled".into(), Value::Boolean(false)),
                    (
                        "restore_data".into(),
                        encode_ic_restore_data_value(&InputCaptureRestoreData {
                            capabilities: SUPPORTED_CAPABILITIES,
                        }),
                    ),
                ],
            )
        );
        // 7: GetZones
        assert_eq!(sent[6].0.kind, MessageType::MethodReturn);
        assert_eq!(
            sent[6].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![
                    (
                        "zones".into(),
                        encode_zones_value(&[InputCaptureZone {
                            width: 1440,
                            height: 900,
                            x: 0,
                            y: 0,
                        }]),
                    ),
                    ("zone_set".into(), Value::Uint32(1)),
                ],
            )
        );
        // 8: SetPointerBarriers stale
        assert_eq!(
            sent[7].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![(
                    "failed_barriers".into(),
                    Value::Array {
                        elem_sig: "u".into(),
                        items: vec![Value::Uint32(10), Value::Uint32(0), Value::Uint32(20)],
                    },
                )],
            )
        );
        // 9: SetPointerBarriers matching zone_set (invalid [0, 20] + EIS [77])
        assert_eq!(
            sent[8].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![(
                    "failed_barriers".into(),
                    Value::Array {
                        elem_sig: "u".into(),
                        items: vec![Value::Uint32(0), Value::Uint32(20), Value::Uint32(77)],
                    },
                )],
            )
        );
        // 10-12: Enable, Disable, Release
        assert_eq!(sent[9].0.body, portal_response_body(RESPONSE_SUCCESS, vec![]));
        assert_eq!(sent[10].0.body, portal_response_body(RESPONSE_SUCCESS, vec![]));
        assert_eq!(sent[11].0.body, portal_response_body(RESPONSE_SUCCESS, vec![]));
        // 13: ConnectToEIS with FD
        assert_eq!(sent[12].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[12].0.body, vec![Value::UnixFd(0)]);
        assert_eq!(sent[12].1.len(), 1);
        // 14: Second ConnectToEIS fails
        assert_eq!(sent[13].0.kind, MessageType::Error);
        assert_eq!(sent[13].0.error_name.as_deref(), Some(ERR_FAILED));
        // 15: Invalid args
        assert_eq!(sent[14].0.kind, MessageType::Error);
        assert_eq!(sent[14].0.error_name.as_deref(), Some(ERR_INVALID_ARGS));
        // 16: Unknown method
        assert_eq!(sent[15].0.kind, MessageType::Error);
        assert_eq!(sent[15].0.error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));
        // 17: Session.Close
        assert_eq!(sent[16].0.kind, MessageType::MethodReturn);
        assert!(sent[16].0.body.is_empty());

        // Restore-data fast-path test + eis_rx bridge FIFO ordering
        let sess_fast = "/org/freedesktop/portal/desktop/session/1/ic_fast";
        let (eis_tx, eis_rx) = std::sync::mpsc::channel();
        let eis_rx_slot = Arc::new(Mutex::new(Some(eis_rx)));
        let eis_rx_slot_cb = Arc::clone(&eis_rx_slot);
        let eis_log_fast = Arc::clone(&eis_log);
        let fast_handler = InputCapturePortalHandler::new(
            store.clone(),
            event_sink,
            None,
            None,
            Arc::new(move |_, _| {
                let client: Box<dyn InputCaptureEisClient> = Box::new(FakeIcEisClient {
                    id: 99,
                    log: Arc::clone(&eis_log_fast),
                    eis_failed_ids: vec![],
                });
                Ok((client, make_pipe_write_fd(), eis_rx_slot_cb.lock().unwrap().take()))
            }),
            Arc::new(|| Ok(vec![])),
        );
        server.at("/org/freedesktop/portal/desktop/fast", INPUT_CAPTURE_IFACE, fast_handler);
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                20,
                "/org/freedesktop/portal/desktop/fast",
                INPUT_CAPTURE_IFACE,
                "CreateSession2",
                vec![
                    Value::ObjectPath(sess_fast.into()),
                    Value::String("org.example.Fast".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                21,
                "/org/freedesktop/portal/desktop/fast",
                INPUT_CAPTURE_IFACE,
                "Start",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/ic_fast".into()),
                    Value::ObjectPath(sess_fast.into()),
                    Value::String("org.example.Fast".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![
                        ("capabilities".into(), Value::Uint32(CAPABILITY_POINTER)),
                        ("persist_mode".into(), Value::Uint32(2)),
                        (
                            "restore_data".into(),
                            encode_ic_restore_data_value(&InputCaptureRestoreData {
                                capabilities: SUPPORTED_CAPABILITIES,
                            }),
                        ),
                    ]),
                ],
            ),
            &mut dispatcher,
        );

        events.lock().unwrap().clear();
        eis_tx
            .send(EisCaptureEvent::Activated {
                session_id: 99,
                barrier_id: 10,
                activation_id: 5,
                cursor_pos: (1.0, 2.0),
            })
            .unwrap();
        eis_tx
            .send(EisCaptureEvent::Deactivated { session_id: 99, activation_id: 5 })
            .unwrap();
        server.dispatch_method_call(
            &mut state,
            received_ic_call(
                22,
                "/org/freedesktop/portal/desktop/fast",
                INPUT_CAPTURE_IFACE,
                "Disable",
                vec![
                    Value::ObjectPath(sess_fast.into()),
                    Value::String("org.example.Fast".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        drop(eis_tx);
        // Cleanup session so bridge thread exits cleanly
        server.dispatch_method_call(
            &mut state,
            received_ic_call(23, sess_fast, super::super::server::SESSION_IFACE, "Close", vec![]),
            &mut dispatcher,
        );

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                InputCapturePathEvent::Activated {
                    session_handle: sess_fast.to_string(),
                    activation_id: 5,
                    barrier_id: 10,
                    cursor_pos: (1.0, 2.0),
                },
                InputCapturePathEvent::Deactivated {
                    session_handle: sess_fast.to_string(),
                    activation_id: 5,
                    cursor_pos: None,
                },
                InputCapturePathEvent::Disabled { session_handle: sess_fast.to_string() },
            ]
        );
        let fast_sent = take_ic_sends(&mut dispatcher, conn_id);
        assert_eq!(fast_sent.len(), 4);
        assert_eq!(
            fast_sent[1].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![
                    ("capabilities".into(), Value::Uint32(CAPABILITY_POINTER)),
                    ("clipboard_enabled".into(), Value::Boolean(false)),
                    (
                        "restore_data".into(),
                        encode_ic_restore_data_value(&InputCaptureRestoreData {
                            capabilities: CAPABILITY_POINTER,
                        }),
                    ),
                ],
            )
        );
    }

    #[test]
    fn input_capture_handler_emit_signals_encodes_expected_wire_bodies() {
        use tema_dbus::{connection::DbusConnectionId, server::ObjectServer, wire::MessageType};

        let conn_id = DbusConnectionId::<PortalServerState>::new(2);
        let server = ObjectServer::new(conn_id);
        let mut dispatcher = Dispatcher::<PortalServerState>::default();
        let sess = "/org/freedesktop/portal/desktop/session/1/ic_sig";

        emit_input_capture_event(
            server.signal_emitter(),
            &mut dispatcher,
            &InputCapturePathEvent::Disabled { session_handle: sess.to_string() },
        );
        emit_input_capture_event(
            server.signal_emitter(),
            &mut dispatcher,
            &InputCapturePathEvent::Activated {
                session_handle: sess.to_string(),
                activation_id: 11,
                barrier_id: 3,
                cursor_pos: (100.5, 200.25),
            },
        );
        emit_input_capture_event(
            server.signal_emitter(),
            &mut dispatcher,
            &InputCapturePathEvent::Deactivated {
                session_handle: sess.to_string(),
                activation_id: 11,
                cursor_pos: None,
            },
        );
        emit_input_capture_event(
            server.signal_emitter(),
            &mut dispatcher,
            &InputCapturePathEvent::Deactivated {
                session_handle: sess.to_string(),
                activation_id: 12,
                cursor_pos: Some((10.0, 20.0)),
            },
        );
        emit_input_capture_event(
            server.signal_emitter(),
            &mut dispatcher,
            &InputCapturePathEvent::ZonesChanged { session_handle: sess.to_string() },
        );

        let sent = take_ic_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 5);

        for (msg, fds) in &sent {
            assert_eq!(msg.kind, MessageType::Signal);
            assert_eq!(msg.path.as_deref(), Some(PORTAL_OBJECT_PATH));
            assert_eq!(msg.interface.as_deref(), Some(INPUT_CAPTURE_IFACE));
            assert!(fds.is_empty());
        }

        assert_eq!(sent[0].0.member.as_deref(), Some("Disabled"));
        assert_eq!(sent[0].0.body, vec![Value::ObjectPath(sess.into()), Value::dict_sv(vec![])]);

        assert_eq!(sent[1].0.member.as_deref(), Some("Activated"));
        assert_eq!(
            sent[1].0.body,
            vec![
                Value::ObjectPath(sess.into()),
                Value::dict_sv(vec![
                    ("activation_id".into(), Value::Uint32(11)),
                    ("barrier_id".into(), Value::Uint32(3)),
                    (
                        "cursor_position".into(),
                        Value::Struct(vec![Value::Double(100.5), Value::Double(200.25)]),
                    ),
                ]),
            ]
        );

        assert_eq!(sent[2].0.member.as_deref(), Some("Deactivated"));
        assert_eq!(
            sent[2].0.body,
            vec![
                Value::ObjectPath(sess.into()),
                Value::dict_sv(vec![("activation_id".into(), Value::Uint32(11))]),
            ]
        );

        assert_eq!(sent[3].0.member.as_deref(), Some("Deactivated"));
        assert_eq!(
            sent[3].0.body,
            vec![
                Value::ObjectPath(sess.into()),
                Value::dict_sv(vec![
                    ("activation_id".into(), Value::Uint32(12)),
                    (
                        "cursor_position".into(),
                        Value::Struct(vec![Value::Double(10.0), Value::Double(20.0)]),
                    ),
                ]),
            ]
        );

        assert_eq!(sent[4].0.member.as_deref(), Some("ZonesChanged"));
        assert_eq!(sent[4].0.body, vec![Value::ObjectPath(sess.into()), Value::dict_sv(vec![])]);
    }
}
