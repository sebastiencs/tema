use std::{
    collections::HashMap,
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
    tema_ipc::{encode_line, socket_path, Event, LineBuffer, Reply, Request, Response, Topic},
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
        wayland_worker::{ConsentReply, ConsentWork},
        PortalResponse, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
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

async fn forward_eis_event(
    session_handle: &OwnedObjectPath,
    ev: EisCaptureEvent,
    event_tx: &async_channel::Sender<InputCaptureEvent>,
) -> bool {
    match ev {
        EisCaptureEvent::Activated { barrier_id, activation_id, cursor_pos, .. } => {
            let _ = event_tx
                .send(InputCaptureEvent::Activated {
                    session_handle: session_handle.clone(),
                    activation_id,
                    barrier_id,
                    cursor_pos,
                })
                .await;
            true
        }
        EisCaptureEvent::Deactivated { activation_id, .. } => {
            let _ = event_tx
                .send(InputCaptureEvent::Deactivated {
                    session_handle: session_handle.clone(),
                    activation_id,
                    cursor_pos: None,
                })
                .await;
            true
        }
        EisCaptureEvent::Disconnected { .. } => {
            let _ = event_tx
                .send(InputCaptureEvent::Disabled { session_handle: session_handle.clone() })
                .await;
            false
        }
    }
}

/// Bridges a session's `EisCaptureEvent` stream and explicit `Disable` calls into `event_tx`
/// in strict FIFO order so `Deactivated` always precedes `Disabled`.
async fn run_session_event_bridge(
    session_handle: OwnedObjectPath,
    eis_rx: async_channel::Receiver<EisCaptureEvent>,
    disabled_rx: async_channel::Receiver<async_channel::Sender<()>>,
    event_tx: async_channel::Sender<InputCaptureEvent>,
) {
    loop {
        while let Ok(ev) = eis_rx.try_recv() {
            if !forward_eis_event(&session_handle, ev, &event_tx).await {
                return;
            }
        }
        while let Ok(ack_tx) = disabled_rx.try_recv() {
            let _ = event_tx
                .send(InputCaptureEvent::Disabled { session_handle: session_handle.clone() })
                .await;
            let _ = ack_tx.try_send(());
        }

        enum BridgeWake {
            Eis(Result<EisCaptureEvent, async_channel::RecvError>),
            Disable(Result<async_channel::Sender<()>, async_channel::RecvError>),
        }

        let wake =
            futures_lite::future::or(async { BridgeWake::Eis(eis_rx.recv().await) }, async {
                BridgeWake::Disable(disabled_rx.recv().await)
            })
            .await;

        match wake {
            BridgeWake::Eis(Ok(ev)) => {
                if !forward_eis_event(&session_handle, ev, &event_tx).await {
                    return;
                }
            }
            BridgeWake::Eis(Err(_)) => return,
            BridgeWake::Disable(Ok(ack_tx)) => {
                while let Ok(ev) = eis_rx.try_recv() {
                    if !forward_eis_event(&session_handle, ev, &event_tx).await {
                        let _ = ack_tx.try_send(());
                        return;
                    }
                }
                let _ = event_tx
                    .send(InputCaptureEvent::Disabled { session_handle: session_handle.clone() })
                    .await;
                let _ = ack_tx.try_send(());
            }
            BridgeWake::Disable(Err(_)) => {
                while let Ok(ev) = eis_rx.recv().await {
                    if !forward_eis_event(&session_handle, ev, &event_tx).await {
                        return;
                    }
                }
                return;
            }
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

        let (eis_tx, eis_rx) = async_channel::unbounded();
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
                futures_lite::future::block_on(run_session_event_bridge(
                    bridge_session,
                    eis_rx,
                    disabled_rx,
                    bridge_event_tx,
                ));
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

        let (eis_tx, _eis_rx) = async_channel::unbounded();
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
        let (eis_tx, eis_rx) = async_channel::unbounded();
        let (disabled_tx, disabled_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();

        eis_tx
            .try_send(EisCaptureEvent::Activated {
                session_id: 1,
                barrier_id: 3,
                activation_id: 9,
                cursor_pos: (0.0, 50.0),
            })
            .unwrap();
        eis_tx
            .try_send(EisCaptureEvent::Deactivated { session_id: 1, activation_id: 9 })
            .unwrap();
        let (ack_tx, ack_rx) = async_channel::bounded(1);
        disabled_tx.try_send(ack_tx).unwrap();
        drop(disabled_tx);
        drop(eis_tx);

        futures_lite::future::block_on(async move {
            run_session_event_bridge(sess, eis_rx, disabled_rx, event_tx).await;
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
}
