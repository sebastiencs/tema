use std::{
    collections::{BTreeMap, HashMap},
    env,
    ffi::OsStr,
    fs::{DirBuilder, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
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
    tema_ipc::{
        encode_line, socket_path, Event, GlobalShortcutSpec, LineBuffer, Reply, Request, Response,
        Topic,
    },
    tema_runner::Dispatcher,
    zbus::{
        object_server::SignalEmitter,
        wire::{Array, Str},
        ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
    },
};

use {
    super::{
        request::{CloseCallback, PortalRegistry},
        server::{
            arg_object_path, arg_str, arg_vardict, portal_response_body,
            CloseCallback as ServerCloseCallback, ConsentCancelFn, ConsentDispatchFn,
            PortalServerState, GLOBAL_SHORTCUTS_IFACE,
        },
        wayland_worker::{ConsentReply, ConsentReplyFn, ConsentWork},
        PortalResponse, PORTAL_OBJECT_PATH, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
    },
    crate::ui::PortalConsentRequest,
};

pub const GLOBAL_SHORTCUTS_VERSION: u32 = 2;

const IPC_REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const WATCHER_POLL_TIMEOUT_MS: u16 = 200;
const WATCHER_INITIAL_BACKOFF_MS: u64 = 200;
const WATCHER_MAX_BACKOFF_MS: u64 = 1_000;
const WATCHER_STOP_SLICE_MS: u64 = 100;
const WATCHER_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BoundShortcut {
    pub id: String,
    pub description: String,
    /// Raw XDG trigger string registered with `tema-ipc` (e.g. `"CTRL+ALT+k"`).
    pub trigger: String,
    /// Human-readable trigger description exposed over D-Bus (e.g. `"Ctrl+Alt+K"`).
    pub trigger_description: String,
}

#[derive(Clone, Debug)]
pub enum GlobalShortcutSignalEvent {
    Activated { session_handle: OwnedObjectPath, shortcut_id: String, timestamp: u64 },
    Deactivated { session_handle: OwnedObjectPath, shortcut_id: String, timestamp: u64 },
}

/// Resolves `$XDG_STATE_HOME/tema/portal-global-shortcuts.json` (falling back to
/// `$HOME/.local/state/tema/portal-global-shortcuts.json`).
pub fn default_shortcuts_store_path() -> PathBuf {
    default_shortcuts_store_path_from(
        env::var_os("XDG_STATE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn default_shortcuts_store_path_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(state_home) = xdg_state_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(state_home)
            .join("tema")
            .join("portal-global-shortcuts.json");
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("state")
            .join("tema")
            .join("portal-global-shortcuts.json");
    }
    PathBuf::from("/tmp/tema-portal-global-shortcuts.json")
}

/// Formats an XDG shortcut trigger string into a human-readable label (e.g. `"CTRL+ALT+k"` -> `"Ctrl+Alt+K"`).
pub fn format_trigger_description(trigger: &str) -> String {
    let tokens: Vec<&str> = trigger
        .split('+')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    let Some((&key_token, mod_tokens)) = tokens.split_last() else {
        return String::new();
    };

    let mut parts: Vec<String> = Vec::with_capacity(tokens.len());
    for &mod_token in mod_tokens {
        let formatted = match mod_token.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" => "Ctrl".to_string(),
            "ALT" => "Alt".to_string(),
            "SHIFT" => "Shift".to_string(),
            "LOGO" | "SUPER" | "META" => "Super".to_string(),
            _ => mod_token.to_string(),
        };
        parts.push(formatted);
    }

    let mut chars = key_token.chars();
    let key_formatted = match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_alphabetic() => ch.to_uppercase().collect(),
        _ => key_token.to_string(),
    };
    parts.push(key_formatted);

    parts.join("+")
}

/// Builds `Vec<(String, HashMap<String, OwnedVariant>)>` with dict keys `"description"` (`s`)
/// and `"trigger_description"` (`s`) — used directly by `ShortcutsChanged` (`(oa(sa{sv}))`)
/// and wrapped into `OwnedVariant` for `BindShortcuts`/`ListShortcuts` `results["shortcuts"]`.
pub fn build_shortcuts_dbus_list(
    shortcuts: &[BoundShortcut],
) -> Vec<(String, HashMap<String, OwnedVariant>)> {
    shortcuts
        .iter()
        .map(|shortcut| {
            let mut props = HashMap::new();
            props.insert(
                "description".to_string(),
                OwnedVariant::from(Str::from(shortcut.description.clone())),
            );
            props.insert(
                "trigger_description".to_string(),
                OwnedVariant::from(Str::from(shortcut.trigger_description.clone())),
            );
            (shortcut.id.clone(), props)
        })
        .collect()
}

/// Wraps [`build_shortcuts_dbus_list`] into an `a(sa{sv})` [`OwnedVariant`] for `BindShortcuts` / `ListShortcuts`.
pub fn encode_shortcuts_variant(shortcuts: &[BoundShortcut]) -> OwnedVariant {
    let entries = build_shortcuts_dbus_list(shortcuts);
    OwnedVariant::try_from(Array::from(entries)).expect("valid shortcuts array")
}

#[derive(Clone, Debug)]
struct GlobalShortcutSession {
    session_handle: OwnedObjectPath,
    app_id: String,
    bound: Option<Vec<BoundShortcut>>,
}

struct SessionBindContext {
    app_id: String,
    persisted: Option<Vec<BoundShortcut>>,
}

struct StoreInner {
    path: PathBuf,
    persisted: HashMap<String, Vec<BoundShortcut>>,
    sessions: HashMap<String, GlobalShortcutSession>,
}

/// Loads persisted shortcuts from `path`, returning an empty map on missing or corrupt files.
fn load_persisted_shortcuts(path: &Path) -> HashMap<String, Vec<BoundShortcut>> {
    let mut persisted = match std::fs::read_to_string(path) {
        Ok(content) => {
            match serde_json::from_str::<HashMap<String, Vec<BoundShortcut>>>(&content) {
                Ok(map) => map,
                Err(err) => {
                    log::warn!("ignoring corrupt global shortcuts store {}: {err}", path.display());
                    HashMap::new()
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            log::debug!("global shortcuts store {} missing; starting empty", path.display());
            HashMap::new()
        }
        Err(err) => {
            log::warn!(
                "failed to read global shortcuts store {}: {err}; starting empty",
                path.display()
            );
            HashMap::new()
        }
    };
    persisted.retain(|app_id, _| !app_id.is_empty());
    persisted
}

/// Persistent per-`app_id` shortcut store and active session registry for `GlobalShortcutsPortal`.
#[derive(Clone)]
pub struct GlobalShortcutsStore {
    inner: Arc<Mutex<StoreInner>>,
}

impl GlobalShortcutsStore {
    /// Loads the persistent shortcut store from [`default_shortcuts_store_path`].
    pub fn load_default() -> Self {
        Self::load_path(default_shortcuts_store_path())
    }

    /// Loads the persistent shortcut store from `path` (starting empty on missing/corrupt files).
    pub fn load_path(path: PathBuf) -> Self {
        let persisted = load_persisted_shortcuts(&path);
        Self {
            inner: Arc::new(Mutex::new(StoreInner { path, persisted, sessions: HashMap::new() })),
        }
    }

    /// Inserts a newly created session if `session_handle` is not already tracked.
    pub fn insert_session(&self, session_handle: OwnedObjectPath, app_id: String) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let key = session_handle.as_str().to_string();
        if guard.sessions.contains_key(&key) {
            return false;
        }
        guard
            .sessions
            .insert(key, GlobalShortcutSession { session_handle, app_id, bound: None });
        true
    }

    /// Removes `session_handle` when its `PortalSession` is closed.
    pub fn remove_session(&self, session_handle: &ObjectPath<'_>) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.remove(session_handle.as_str());
    }

    /// Returns the active [`OwnedObjectPath`] for an IPC `session_id`, if the session is still open.
    pub fn session_handle_for_id(&self, session_id: &str) -> Option<OwnedObjectPath> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .get(session_id)
            .map(|s| s.session_handle.clone())
    }

    fn session_bind_context(&self, session_handle: &ObjectPath<'_>) -> Option<SessionBindContext> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let session = guard.sessions.get(session_handle.as_str())?;
        let persisted = if session.app_id.is_empty() {
            None
        } else {
            guard.persisted.get(&session.app_id).cloned()
        };
        Some(SessionBindContext { app_id: session.app_id.clone(), persisted })
    }

    fn current_shortcuts_for_session(
        &self,
        session_handle: &ObjectPath<'_>,
    ) -> Option<(String, Vec<BoundShortcut>)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let session = guard.sessions.get(session_handle.as_str())?;
        let shortcuts = if let Some(bound) = &session.bound {
            bound.clone()
        } else if !session.app_id.is_empty() {
            guard
                .persisted
                .get(&session.app_id)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Some((session.app_id.clone(), shortcuts))
    }

    /// Updates `bound` on an open session and persists it for non-empty `app_id`.
    /// Returns `false` if the session was already closed.
    fn commit_bound_shortcuts(
        &self,
        session_handle: &ObjectPath<'_>,
        bound: Vec<BoundShortcut>,
    ) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = guard.sessions.get_mut(session_handle.as_str()) else {
            return false;
        };
        let app_id = session.app_id.clone();
        session.bound = Some(bound.clone());

        if !app_id.is_empty() {
            guard.persisted.insert(app_id, bound);
            if let Err(err) = save_store_atomic(&guard.path, &guard.persisted) {
                log::warn!(
                    "failed to persist global shortcuts store {}: {err}",
                    guard.path.display()
                );
            }
        }
        true
    }
}

fn save_store_atomic(
    path: &Path,
    persisted: &HashMap<String, Vec<BoundShortcut>>,
) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match DirBuilder::new().recursive(true).mode(0o700).create(parent) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!("create directory {}: {err}", parent.display()));
            }
        }
    }

    let json = serde_json::to_vec_pretty(persisted)
        .map_err(|err| format!("serialize global shortcuts store: {err}"))?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(".portal-global-shortcuts.{pid}.{seq}.tmp");
    let tmp_path = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
        .map_err(|err| format!("create temp file {}: {err}", tmp_path.display()))?;

    if let Err(err) = file.write_all(&json).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write temp file {}: {err}", tmp_path.display()));
    }
    drop(file);

    std::fs::rename(&tmp_path, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("rename {} -> {}: {err}", tmp_path.display(), path.display())
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestedShortcut {
    pub id: String,
    pub description: String,
    pub preferred_trigger: String,
}

fn is_bind_auto_approved(
    app_id: &str,
    persisted: Option<&[BoundShortcut]>,
    requested: &[RequestedShortcut],
) -> bool {
    !app_id.is_empty()
        && persisted.is_some_and(|saved| {
            requested
                .iter()
                .all(|req| saved.iter().any(|p| p.id == req.id))
        })
}

fn resolve_bound_shortcuts(
    requested: Vec<RequestedShortcut>,
    persisted: Option<&[BoundShortcut]>,
) -> Vec<BoundShortcut> {
    requested
        .into_iter()
        .map(|req| {
            let saved_match = persisted.and_then(|list| list.iter().find(|p| p.id == req.id));
            let trigger = saved_match
                .map(|p| p.trigger.clone())
                .unwrap_or(req.preferred_trigger);
            let description = if req.description.is_empty() {
                saved_match
                    .map(|p| p.description.clone())
                    .unwrap_or_default()
            } else {
                req.description
            };
            let trigger_description = format_trigger_description(&trigger);
            BoundShortcut { id: req.id, description, trigger, trigger_description }
        })
        .collect()
}

fn unwrap_variant<'a, 'b>(mut v: &'a Variant<'b>) -> &'a Variant<'b> {
    while let Variant::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn parse_requested_shortcuts(
    shortcuts: Vec<(String, HashMap<String, OwnedVariant>)>,
) -> Vec<RequestedShortcut> {
    shortcuts
        .into_iter()
        .map(|(id, props)| {
            let description = props
                .get("description")
                .and_then(|v| <&str>::try_from(unwrap_variant(v)).ok())
                .unwrap_or("")
                .to_string();
            let preferred_trigger = props
                .get("preferred_trigger")
                .and_then(|v| <&str>::try_from(unwrap_variant(v)).ok())
                .unwrap_or("")
                .to_string();
            RequestedShortcut { id, description, preferred_trigger }
        })
        .collect()
}

fn format_bind_consent_body(shortcuts: &[RequestedShortcut]) -> String {
    if shortcuts.is_empty() {
        return "Allow this application to register global shortcuts?".to_string();
    }
    let preview: Vec<String> = shortcuts
        .iter()
        .take(3)
        .map(|s| {
            let label = if s.description.is_empty() { &s.id } else { &s.description };
            if s.preferred_trigger.is_empty() {
                label.to_string()
            } else {
                format!("{label} ({})", format_trigger_description(&s.preferred_trigger))
            }
        })
        .collect();
    let suffix = if shortcuts.len() > 3 {
        format!(" and {} more", shortcuts.len() - 3)
    } else {
        String::new()
    };
    format!("Allow global shortcuts: {}{suffix}", preview.join(", "))
}

fn format_configure_consent_body(shortcuts: &[BoundShortcut]) -> String {
    if shortcuts.is_empty() {
        return "Review global shortcut access for this application.".to_string();
    }
    let preview: Vec<String> = shortcuts
        .iter()
        .take(3)
        .map(|s| {
            let label = if s.description.is_empty() { &s.id } else { &s.description };
            if s.trigger_description.is_empty() {
                label.to_string()
            } else {
                format!("{label} ({})", s.trigger_description)
            }
        })
        .collect();
    let suffix = if shortcuts.len() > 3 {
        format!(" and {} more", shortcuts.len() - 3)
    } else {
        String::new()
    };
    format!("Confirm global shortcuts: {}{suffix}", preview.join(", "))
}

fn send_ipc_request(sock_path: &Path, req: &Request) -> Result<(), String> {
    let mut stream =
        UnixStream::connect(sock_path).map_err(|err| format!("connect failed: {err}"))?;
    stream
        .set_read_timeout(Some(IPC_REQUEST_TIMEOUT))
        .map_err(|err| format!("set read timeout failed: {err}"))?;
    stream
        .set_write_timeout(Some(IPC_REQUEST_TIMEOUT))
        .map_err(|err| format!("set write timeout failed: {err}"))?;

    stream
        .write_all(&encode_line(req))
        .map_err(|err| format!("write request failed: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("flush request failed: {err}"))?;

    let mut read_buf = LineBuffer::default();
    let mut chunk = [0u8; 4096];
    let line = loop {
        if let Some(line) = read_buf
            .next_line()
            .map_err(|err| format!("IPC reply line error: {err}"))?
        {
            break line;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err("EOF before IPC reply".to_string()),
            Ok(n) => read_buf.push(&chunk[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read IPC reply failed: {err}")),
        }
    };

    match serde_json::from_str::<Reply>(&line) {
        Ok(Reply::Ok(Response::Done)) => Ok(()),
        Ok(Reply::Ok(other)) => Err(format!("unexpected IPC reply: {other:?}")),
        Ok(Reply::Error(msg)) => Err(format!("IPC error: {msg}")),
        Err(err) => Err(format!("invalid IPC reply: {err}")),
    }
}

pub fn ipc_register_shortcuts(session_handle: &str, shortcuts: &[BoundShortcut]) {
    let req = Request::RegisterGlobalShortcuts {
        session_id: session_handle.to_string(),
        shortcuts: shortcuts
            .iter()
            .map(|s| GlobalShortcutSpec { id: s.id.clone(), trigger: s.trigger.clone() })
            .collect(),
    };
    if let Err(err) = send_ipc_request(&socket_path(), &req) {
        log::debug!("RegisterGlobalShortcuts({session_handle}) skipped: {err}");
    }
}

pub fn ipc_unregister_shortcuts(session_handle: &str) {
    let req = Request::UnregisterGlobalShortcuts { session_id: session_handle.to_string() };
    if let Err(err) = send_ipc_request(&socket_path(), &req) {
        log::debug!("UnregisterGlobalShortcuts({session_handle}) skipped: {err}");
    }
}

/// D-Bus implementation of `org.freedesktop.impl.portal.GlobalShortcuts` (v2).
#[derive(Clone)]
pub struct GlobalShortcutsPortal {
    registry: PortalRegistry,
    store: GlobalShortcutsStore,
    consent_sender: Option<Arc<dyn Fn(ConsentWork) -> bool + Send + Sync>>,
}

impl GlobalShortcutsPortal {
    /// Creates a new `org.freedesktop.impl.portal.GlobalShortcuts` v2 backend interface.
    pub fn new(
        registry: PortalRegistry,
        store: GlobalShortcutsStore,
        consent_sender: Option<Arc<dyn Fn(ConsentWork) -> bool + Send + Sync>>,
    ) -> Self {
        Self { registry, store, consent_sender }
    }

    /// Returns a reference to the shared shortcut store.
    pub fn store(&self) -> &GlobalShortcutsStore {
        &self.store
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
impl GlobalShortcutsPortal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        GLOBAL_SHORTCUTS_VERSION
    }

    async fn create_session(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        if !self.store.insert_session(session_handle.clone(), app_id) {
            return (RESPONSE_OTHER, HashMap::new());
        }

        let close_store = self.store.clone();
        let close_consent = self.consent_sender.clone();
        let close_session = session_handle.clone();
        let on_close: CloseCallback = Box::new(move || {
            if let Some(send_consent) = close_consent {
                let _ = send_consent(ConsentWork::Cancel { handle: close_session.to_string() });
            }
            close_store.remove_session(&close_session);
            ipc_unregister_shortcuts(close_session.as_str());
        });

        if let Err(err) = self
            .registry
            .export_session(conn, session_handle.clone(), on_close)
            .await
        {
            self.store.remove_session(&session_handle);
            log::warn!("failed to export GlobalShortcuts session at {session_handle}: {err}");
            return (RESPONSE_OTHER, HashMap::new());
        }

        (RESPONSE_SUCCESS, HashMap::new())
    }

    async fn bind_shortcuts(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        shortcuts: Vec<(String, HashMap<String, OwnedVariant>)>,
        _parent_window: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let Some(SessionBindContext { app_id, persisted }) =
            self.store.session_bind_context(&session_handle)
        else {
            return (RESPONSE_OTHER, HashMap::new());
        };

        let requested = parse_requested_shortcuts(shortcuts);
        let auto_approved = is_bind_auto_approved(&app_id, persisted.as_deref(), &requested);

        if !auto_approved {
            let Some(send_consent) = &self.consent_sender else {
                return (RESPONSE_OTHER, HashMap::new());
            };

            let (reply_tx, reply_rx) = async_channel::bounded::<ConsentReply>(1);
            let cancel_consent = Arc::clone(send_consent);
            let cancel_handle = handle.to_string();
            let on_close: CloseCallback = Box::new(move || {
                let _ = cancel_consent(ConsentWork::Cancel { handle: cancel_handle });
            });

            if self
                .registry
                .export_request(conn, handle.clone(), on_close)
                .await
                .is_err()
            {
                return (RESPONSE_OTHER, HashMap::new());
            }

            let on_reply: ConsentReplyFn = Arc::new(move |reply| {
                let _ = reply_tx.try_send(reply);
            });
            let request = PortalConsentRequest {
                app_id: app_id.clone(),
                title: "Allow Global Shortcuts".to_string(),
                body: format_bind_consent_body(&requested),
                icon_glyph: None,
                allow_persist: false,
                confirm_label: "Allow".to_string(),
                deny_label: "Deny".to_string(),
            };

            if !send_consent(ConsentWork::Prompt { handle: handle.to_string(), request, on_reply })
            {
                self.registry.remove_request(conn, &handle).await;
                return (RESPONSE_OTHER, HashMap::new());
            }

            let reply = reply_rx.recv().await;
            self.registry.remove_request(conn, &handle).await;

            match reply {
                Ok(ConsentReply::Allowed { .. }) => {}
                Ok(ConsentReply::Denied) => return (RESPONSE_CANCELLED, HashMap::new()),
                Ok(ConsentReply::Error) | Err(_) => return (RESPONSE_OTHER, HashMap::new()),
            }
        }

        let bound = resolve_bound_shortcuts(requested, persisted.as_deref());

        if !self
            .store
            .commit_bound_shortcuts(&session_handle, bound.clone())
        {
            return (RESPONSE_CANCELLED, HashMap::new());
        }

        ipc_register_shortcuts(session_handle.as_str(), &bound);

        (
            RESPONSE_SUCCESS,
            HashMap::from([("shortcuts".to_string(), encode_shortcuts_variant(&bound))]),
        )
    }

    async fn list_shortcuts(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
    ) -> PortalResponse {
        let Some((_app_id, shortcuts)) = self.store.current_shortcuts_for_session(&session_handle)
        else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        (
            RESPONSE_SUCCESS,
            HashMap::from([("shortcuts".to_string(), encode_shortcuts_variant(&shortcuts))]),
        )
    }

    async fn configure_shortcuts(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        session_handle: OwnedObjectPath,
        _parent_window: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        let Some((app_id, list)) = self.store.current_shortcuts_for_session(&session_handle) else {
            return Err(zbus::fdo::Error::Failed("unknown session".to_string()));
        };

        let Some(send_consent) = &self.consent_sender else {
            return Ok(());
        };

        let (reply_tx, reply_rx) = async_channel::bounded::<ConsentReply>(1);
        let on_reply: ConsentReplyFn = Arc::new(move |reply| {
            let _ = reply_tx.try_send(reply);
        });
        let request = PortalConsentRequest {
            app_id,
            title: "Configure Global Shortcuts".to_string(),
            body: format_configure_consent_body(&list),
            icon_glyph: None,
            allow_persist: false,
            confirm_label: "Allow".to_string(),
            deny_label: "Deny".to_string(),
        };

        if !send_consent(ConsentWork::Prompt {
            handle: session_handle.to_string(),
            request,
            on_reply,
        }) {
            return Ok(());
        }

        if matches!(reply_rx.recv().await, Ok(ConsentReply::Allowed { .. })) {
            if let Some((_app_id, latest_list)) =
                self.store.current_shortcuts_for_session(&session_handle)
            {
                Self::shortcuts_changed(
                    &emitter,
                    session_handle.as_ref(),
                    build_shortcuts_dbus_list(&latest_list),
                )
                .await
                .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
            }
        }

        Ok(())
    }

    #[zbus(signal)]
    pub async fn activated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn deactivated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn shortcuts_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcuts: Vec<(String, HashMap<String, OwnedVariant>)>,
    ) -> zbus::Result<()>;
}

/// Callback registering bound shortcuts for a session over `tema-ipc`.
pub type RegisterShortcutsFn = Arc<dyn Fn(&str, &[BoundShortcut]) + Send + Sync>;
/// Callback unregistering bound shortcuts for a closed session over `tema-ipc`.
pub type UnregisterShortcutsFn = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Debug)]
struct GlobalShortcutPathSession {
    app_id: String,
    bound: Option<Vec<BoundShortcut>>,
}

struct PendingGsBind {
    session_handle: String,
    requested: Vec<RequestedShortcut>,
    persisted: Option<Vec<BoundShortcut>>,
    cancelled: Arc<AtomicBool>,
}

struct PathStoreInner {
    path: PathBuf,
    persisted: HashMap<String, Vec<BoundShortcut>>,
    sessions: HashMap<String, GlobalShortcutPathSession>,
    pending_binds: HashMap<String, PendingGsBind>,
}

/// Zero-`zbus` persistent per-`app_id` shortcut store and `String`-keyed session registry
/// for [`GlobalShortcutsPortalHandler`].
#[derive(Clone)]
pub struct GlobalShortcutsPathStore {
    inner: Arc<Mutex<PathStoreInner>>,
}

impl GlobalShortcutsPathStore {
    /// Loads the persistent shortcut store from [`default_shortcuts_store_path`].
    pub fn load_default() -> Self {
        Self::load_path(default_shortcuts_store_path())
    }

    /// Loads the persistent shortcut store from `path` (starting empty on missing/corrupt files).
    pub fn load_path(path: PathBuf) -> Self {
        let persisted = load_persisted_shortcuts(&path);
        Self {
            inner: Arc::new(Mutex::new(PathStoreInner {
                path,
                persisted,
                sessions: HashMap::new(),
                pending_binds: HashMap::new(),
            })),
        }
    }

    /// Inserts a newly created session if `session_handle` is not already tracked.
    pub fn insert_session(&self, session_handle: String, app_id: String) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.sessions.contains_key(&session_handle) {
            return false;
        }
        guard
            .sessions
            .insert(session_handle, GlobalShortcutPathSession { app_id, bound: None });
        true
    }

    /// Removes `session_handle` when its `PortalSessionHandler` is closed.
    pub fn remove_session(&self, session_handle: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.remove(session_handle);
    }

    /// Returns `true` if `session_handle` is currently tracked as an open session.
    pub fn has_session(&self, session_handle: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.contains_key(session_handle)
    }

    /// Returns the active session handle string for an IPC `session_id`, if the session is still open.
    pub fn session_handle_for_id(&self, session_id: &str) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .contains_key(session_id)
            .then(|| session_id.to_string())
    }

    fn session_bind_context(&self, session_handle: &str) -> Option<SessionBindContext> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let session = guard.sessions.get(session_handle)?;
        let persisted = if session.app_id.is_empty() {
            None
        } else {
            guard.persisted.get(&session.app_id).cloned()
        };
        Some(SessionBindContext { app_id: session.app_id.clone(), persisted })
    }

    fn current_shortcuts_for_session(
        &self,
        session_handle: &str,
    ) -> Option<(String, Vec<BoundShortcut>)> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let session = guard.sessions.get(session_handle)?;
        let shortcuts = if let Some(bound) = &session.bound {
            bound.clone()
        } else if !session.app_id.is_empty() {
            guard
                .persisted
                .get(&session.app_id)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Some((session.app_id.clone(), shortcuts))
    }

    /// Updates `bound` on an open session and persists it for non-empty `app_id`.
    /// Returns `false` if the session was already closed.
    fn commit_bound_shortcuts(&self, session_handle: &str, bound: Vec<BoundShortcut>) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = guard.sessions.get_mut(session_handle) else {
            return false;
        };
        let app_id = session.app_id.clone();
        session.bound = Some(bound.clone());

        if !app_id.is_empty() {
            guard.persisted.insert(app_id, bound);
            if let Err(err) = save_store_atomic(&guard.path, &guard.persisted) {
                log::warn!(
                    "failed to persist global shortcuts store {}: {err}",
                    guard.path.display()
                );
            }
        }
        true
    }

    fn insert_pending_bind(&self, handle: String, pending: PendingGsBind) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_binds.insert(handle, pending);
    }

    fn take_pending_bind(&self, handle: &str) -> Option<PendingGsBind> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_binds.remove(handle)
    }
}

/// Encodes `shortcuts` into a `tema-dbus` `a(sa{sv})` `Value::Array`.
pub fn build_shortcuts_value_array(shortcuts: &[BoundShortcut]) -> Value {
    let items = shortcuts
        .iter()
        .map(|shortcut| {
            Value::Struct(vec![
                Value::String(shortcut.id.clone()),
                Value::dict_sv(vec![
                    ("description".to_string(), Value::String(shortcut.description.clone())),
                    (
                        "trigger_description".to_string(),
                        Value::String(shortcut.trigger_description.clone()),
                    ),
                ]),
            ])
        })
        .collect();
    Value::Array { elem_sig: "(sa{sv})".to_string(), items }
}

/// Decodes a `tema-dbus` `a(sa{sv})` `Value` into requested shortcut descriptors.
pub fn parse_requested_shortcuts_value(val: &Value) -> Option<Vec<RequestedShortcut>> {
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
        if fields.len() != 2 {
            return None;
        }
        let Value::String(id) = &fields[0] else {
            return None;
        };
        let props = arg_vardict(std::slice::from_ref(&fields[1]), 0)?;
        let description = props
            .get("description")
            .and_then(|v| match v {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("")
            .to_string();
        let preferred_trigger = props
            .get("preferred_trigger")
            .and_then(|v| match v {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("")
            .to_string();
        out.push(RequestedShortcut { id: id.clone(), description, preferred_trigger });
    }
    Some(out)
}

/// Emits `org.freedesktop.impl.portal.GlobalShortcuts.ShortcutsChanged` on `/org/freedesktop/portal/desktop`.
pub fn emit_shortcuts_changed(
    emitter: tema_dbus::server::SignalEmitter<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    session_handle: &str,
    shortcuts: &[BoundShortcut],
) {
    emitter.emit(
        dispatcher,
        PORTAL_OBJECT_PATH,
        GLOBAL_SHORTCUTS_IFACE,
        "ShortcutsChanged",
        vec![Value::ObjectPath(session_handle.to_string()), build_shortcuts_value_array(shortcuts)],
    );
}

/// Emits `org.freedesktop.impl.portal.GlobalShortcuts.Activated` or `Deactivated` on
/// `/org/freedesktop/portal/desktop`.
pub fn emit_global_shortcut_event(
    emitter: tema_dbus::server::SignalEmitter<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    session_handle: &str,
    shortcut_id: &str,
    timestamp: u64,
    activated: bool,
) {
    let member = if activated { "Activated" } else { "Deactivated" };
    emitter.emit(
        dispatcher,
        PORTAL_OBJECT_PATH,
        GLOBAL_SHORTCUTS_IFACE,
        member,
        vec![
            Value::ObjectPath(session_handle.to_string()),
            Value::String(shortcut_id.to_string()),
            Value::Uint64(timestamp),
            Value::dict_sv(vec![]),
        ],
    );
}

const GLOBAL_SHORTCUTS_INTROSPECTION_XML: &str = "\
    <method name=\"CreateSession\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"BindShortcuts\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a(sa{sv})\" name=\"shortcuts\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"parent_window\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"ListShortcuts\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"ConfigureShortcuts\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"parent_window\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
    </method>\n\
    <signal name=\"Activated\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"s\" name=\"shortcut_id\"/>\n\
      <arg type=\"t\" name=\"timestamp\"/>\n\
      <arg type=\"a{sv}\" name=\"options\"/>\n\
    </signal>\n\
    <signal name=\"Deactivated\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"s\" name=\"shortcut_id\"/>\n\
      <arg type=\"t\" name=\"timestamp\"/>\n\
      <arg type=\"a{sv}\" name=\"options\"/>\n\
    </signal>\n\
    <signal name=\"ShortcutsChanged\">\n\
      <arg type=\"o\" name=\"session_handle\"/>\n\
      <arg type=\"a(sa{sv})\" name=\"shortcuts\"/>\n\
    </signal>\n\
    <property name=\"version\" type=\"u\" access=\"read\"/>";

/// `tema-dbus` `InterfaceHandler` for `org.freedesktop.impl.portal.GlobalShortcuts` (version = 2).
#[derive(Clone)]
pub struct GlobalShortcutsPortalHandler {
    store: GlobalShortcutsPathStore,
    consent_dispatch: Option<ConsentDispatchFn>,
    consent_cancel: Option<ConsentCancelFn>,
    register_ipc: RegisterShortcutsFn,
    unregister_ipc: UnregisterShortcutsFn,
}

impl GlobalShortcutsPortalHandler {
    /// Creates a new `GlobalShortcutsPortalHandler` with injected consent and IPC callbacks.
    pub fn new(
        store: GlobalShortcutsPathStore,
        consent_dispatch: Option<ConsentDispatchFn>,
        consent_cancel: Option<ConsentCancelFn>,
        register_ipc: RegisterShortcutsFn,
        unregister_ipc: UnregisterShortcutsFn,
    ) -> Self {
        Self {
            store,
            consent_dispatch,
            consent_cancel,
            register_ipc,
            unregister_ipc,
        }
    }

    /// Returns a reference to the shared shortcut store.
    pub fn store(&self) -> &GlobalShortcutsPathStore {
        &self.store
    }
}

impl InterfaceHandler<PortalServerState> for GlobalShortcutsPortalHandler {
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
                let close_cancel = self.consent_cancel.clone();
                let close_unregister = Arc::clone(&self.unregister_ipc);
                let close_session = session_handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    if let Some(cancel) = close_cancel {
                        cancel(close_session.clone());
                    }
                    close_store.remove_session(&close_session);
                    close_unregister(&close_session);
                });

                if let Err(err) = state.queue_export_session(session_handle.to_string(), on_close) {
                    log::warn!(
                        "failed to export GlobalShortcuts session at {session_handle}: {err}"
                    );
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }
                if !self
                    .store
                    .insert_session(session_handle.to_string(), app_id.to_string())
                {
                    state.cancel_queued_session(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                CallOutcome::Reply(portal_response_body(RESPONSE_SUCCESS, vec![]))
            }
            "BindShortcuts" => {
                let (
                    Some(handle),
                    Some(session_handle),
                    Some(requested),
                    Some(_parent_window),
                    Some(_options),
                ) = (
                    arg_object_path(&args, 0),
                    arg_object_path(&args, 1),
                    args.get(2).and_then(parse_requested_shortcuts_value),
                    arg_str(&args, 3),
                    arg_vardict(&args, 4),
                )
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (ooa(sa{sv})sa{sv})".into(),
                    };
                };

                let Some(SessionBindContext { app_id, persisted }) =
                    self.store.session_bind_context(session_handle)
                else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

                if is_bind_auto_approved(&app_id, persisted.as_deref(), &requested) {
                    let bound = resolve_bound_shortcuts(requested, persisted.as_deref());
                    if !self
                        .store
                        .commit_bound_shortcuts(session_handle, bound.clone())
                    {
                        return CallOutcome::Reply(portal_response_body(
                            RESPONSE_CANCELLED,
                            vec![],
                        ));
                    }
                    (self.register_ipc)(session_handle, &bound);
                    return CallOutcome::Reply(portal_response_body(
                        RESPONSE_SUCCESS,
                        vec![("shortcuts".to_string(), build_shortcuts_value_array(&bound))],
                    ));
                }

                let Some(consent_dispatch) = &self.consent_dispatch else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

                let cancelled = Arc::new(AtomicBool::new(false));
                let cancel_flag = Arc::clone(&cancelled);
                let close_cancel = self.consent_cancel.clone();
                let cancel_handle = handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    cancel_flag.store(true, Ordering::SeqCst);
                    if let Some(cancel) = close_cancel {
                        cancel(cancel_handle);
                    }
                });

                if state
                    .queue_export_request(handle.to_string(), on_close)
                    .is_err()
                {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let request = PortalConsentRequest {
                    app_id,
                    title: "Allow Global Shortcuts".to_string(),
                    body: format_bind_consent_body(&requested),
                    icon_glyph: None,
                    allow_persist: false,
                    confirm_label: "Allow".to_string(),
                    deny_label: "Deny".to_string(),
                };

                self.store.insert_pending_bind(
                    handle.to_string(),
                    PendingGsBind {
                        session_handle: session_handle.to_string(),
                        requested,
                        persisted,
                        cancelled,
                    },
                );

                if !consent_dispatch(handle.to_string(), request) {
                    self.store.take_pending_bind(handle);
                    state.cancel_queued_request(handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let Some(reply) = ctx.defer_reply() else {
                    self.store.take_pending_bind(handle);
                    state.cancel_queued_request(handle);
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: "failed to defer BindShortcuts reply".into(),
                    };
                };
                state.pending_gs_binds.insert(handle.to_string(), reply);
                CallOutcome::Deferred
            }
            "ListShortcuts" => {
                let (Some(_handle), Some(session_handle)) =
                    (arg_object_path(&args, 0), arg_object_path(&args, 1))
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (oo)".into(),
                    };
                };

                let Some((_app_id, shortcuts)) =
                    self.store.current_shortcuts_for_session(session_handle)
                else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

                CallOutcome::Reply(portal_response_body(
                    RESPONSE_SUCCESS,
                    vec![("shortcuts".to_string(), build_shortcuts_value_array(&shortcuts))],
                ))
            }
            "ConfigureShortcuts" => {
                let (Some(session_handle), Some(_parent_window), Some(_options)) =
                    (arg_object_path(&args, 0), arg_str(&args, 1), arg_vardict(&args, 2))
                else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: "expected (osa{sv})".into(),
                    };
                };

                let Some((app_id, list)) = self.store.current_shortcuts_for_session(session_handle)
                else {
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: "unknown session".into(),
                    };
                };

                if state.pending_gs_configures.contains_key(session_handle) {
                    return CallOutcome::Reply(vec![]);
                }

                let Some(consent_dispatch) = &self.consent_dispatch else {
                    return CallOutcome::Reply(vec![]);
                };

                let request = PortalConsentRequest {
                    app_id,
                    title: "Configure Global Shortcuts".to_string(),
                    body: format_configure_consent_body(&list),
                    icon_glyph: None,
                    allow_persist: false,
                    confirm_label: "Allow".to_string(),
                    deny_label: "Deny".to_string(),
                };

                if !consent_dispatch(session_handle.to_string(), request) {
                    return CallOutcome::Reply(vec![]);
                }

                let Some(reply) = ctx.defer_reply() else {
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: "failed to defer ConfigureShortcuts reply".into(),
                    };
                };
                state
                    .pending_gs_configures
                    .insert(session_handle.to_string(), reply);
                CallOutcome::Deferred
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn get_property(&self, _state: &PortalServerState, name: &str) -> Result<Value, PropertyError> {
        match name {
            "version" => Ok(Value::Uint32(GLOBAL_SHORTCUTS_VERSION)),
            _ => Err(PropertyError::UnknownProperty),
        }
    }

    fn get_all_properties(&self, _state: &PortalServerState) -> BTreeMap<String, Value> {
        BTreeMap::from([("version".to_string(), Value::Uint32(GLOBAL_SHORTCUTS_VERSION))])
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(GLOBAL_SHORTCUTS_INTROSPECTION_XML)
    }
}

/// Completes a deferred `BindShortcuts` call, unexporting its `Request` object and persisting
/// or cancelling shortcut registration.
pub fn complete_global_shortcuts_bind(
    state: &mut PortalServerState,
    server: &mut ObjectServer<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    handler: &GlobalShortcutsPortalHandler,
    handle: &str,
    reply: Option<ConsentReply>,
) {
    let pending = handler.store.take_pending_bind(handle);
    state.remove_request(server, handle);
    let reply_handle = state.pending_gs_binds.remove(handle);

    let body = match pending {
        Some(pending) => {
            if pending.cancelled.load(Ordering::SeqCst) {
                portal_response_body(RESPONSE_CANCELLED, vec![])
            } else {
                match reply {
                    Some(ConsentReply::Allowed { .. }) => {
                        let bound = resolve_bound_shortcuts(
                            pending.requested,
                            pending.persisted.as_deref(),
                        );
                        if !handler
                            .store
                            .commit_bound_shortcuts(&pending.session_handle, bound.clone())
                        {
                            portal_response_body(RESPONSE_CANCELLED, vec![])
                        } else {
                            (handler.register_ipc)(&pending.session_handle, &bound);
                            portal_response_body(
                                RESPONSE_SUCCESS,
                                vec![(
                                    "shortcuts".to_string(),
                                    build_shortcuts_value_array(&bound),
                                )],
                            )
                        }
                    }
                    Some(ConsentReply::Denied) => portal_response_body(RESPONSE_CANCELLED, vec![]),
                    Some(ConsentReply::Error) | None => {
                        portal_response_body(RESPONSE_OTHER, vec![])
                    }
                }
            }
        }
        None => portal_response_body(RESPONSE_OTHER, vec![]),
    };

    if let Some(rh) = reply_handle {
        rh.reply(dispatcher, body);
    }
}

/// Completes a deferred `ConfigureShortcuts` call, emitting `ShortcutsChanged` when allowed.
pub fn complete_global_shortcuts_configure(
    state: &mut PortalServerState,
    server: &mut ObjectServer<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    handler: &GlobalShortcutsPortalHandler,
    session_handle: &str,
    reply: Option<ConsentReply>,
) {
    let reply_handle = state.pending_gs_configures.remove(session_handle);
    if matches!(reply, Some(ConsentReply::Allowed { .. })) {
        if let Some((_app_id, latest_list)) =
            handler.store.current_shortcuts_for_session(session_handle)
        {
            emit_shortcuts_changed(
                server.signal_emitter(),
                dispatcher,
                session_handle,
                &latest_list,
            );
        }
    }
    if let Some(rh) = reply_handle {
        rh.reply(dispatcher, vec![]);
    }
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GlobalShortcutPathEvent {
    pub session_handle: String,
    pub shortcut_id: String,
    pub timestamp: u64,
    pub activated: bool,
}

fn process_watcher_lines(
    read_buf: &mut LineBuffer,
    on_raw_event: &impl Fn(&str, String, u64, bool) -> bool,
    saw_traffic: &mut bool,
) -> Result<bool, String> {
    while let Some(line) = read_buf
        .next_line()
        .map_err(|err| format!("IPC line error: {err}"))?
    {
        if let Ok(event) = serde_json::from_str::<Event>(&line) {
            *saw_traffic = true;
            let delivered = match event {
                Event::GlobalShortcutActivated { session_id, shortcut_id, timestamp_ms } => {
                    on_raw_event(&session_id, shortcut_id, timestamp_ms, true)
                }
                Event::GlobalShortcutDeactivated { session_id, shortcut_id, timestamp_ms } => {
                    on_raw_event(&session_id, shortcut_id, timestamp_ms, false)
                }
                _ => true,
            };
            if !delivered {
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
                log::debug!(
                    "ignoring unparseable tema IPC line in global-shortcuts watcher: {err}"
                );
            }
        }
    }
    Ok(true)
}

fn watch_global_shortcuts_connection(
    sock_path: &Path,
    on_raw_event: &impl Fn(&str, String, u64, bool) -> bool,
    stop_flag: &AtomicBool,
) -> Result<WatchConnectionOutcome, String> {
    let mut stream =
        UnixStream::connect(sock_path).map_err(|err| format!("connect failed: {err}"))?;
    stream
        .set_write_timeout(Some(WATCHER_WRITE_TIMEOUT))
        .map_err(|err| format!("set write timeout failed: {err}"))?;

    let req = Request::Subscribe { events: vec![Topic::GlobalShortcuts] };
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
                log::debug!("global-shortcuts watcher poll failed: {err}");
                return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
            }
        }

        loop {
            match stream.read(&mut buf) {
                Ok(0) => {
                    return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                }
                Ok(n) => {
                    read_buf.push(&buf[..n]);
                    match process_watcher_lines(&mut read_buf, on_raw_event, &mut saw_traffic) {
                        Ok(true) => {}
                        Ok(false) => return Ok(WatchConnectionOutcome::ChannelClosed),
                        Err(err) => {
                            log::debug!("global-shortcuts watcher stream error: {err}");
                            return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => {
                    log::debug!("global-shortcuts watcher read error: {err}");
                    return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                }
            }
        }
    }

    Ok(WatchConnectionOutcome::Disconnected { saw_traffic })
}

fn run_global_shortcuts_watcher_loop(
    sock_path: &Path,
    on_raw_event: &impl Fn(&str, String, u64, bool) -> bool,
    stop_flag: &AtomicBool,
) {
    let mut backoff_ms = WATCHER_INITIAL_BACKOFF_MS;
    while !stop_flag.load(Ordering::Acquire) {
        match watch_global_shortcuts_connection(sock_path, on_raw_event, stop_flag) {
            Ok(WatchConnectionOutcome::ChannelClosed) => break,
            Ok(WatchConnectionOutcome::Disconnected { saw_traffic }) => {
                if saw_traffic {
                    backoff_ms = WATCHER_INITIAL_BACKOFF_MS;
                }
            }
            Err(err) => {
                log::debug!("global-shortcuts watcher connect ({}): {err}", sock_path.display());
            }
        }

        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        sleep_interruptible(Duration::from_millis(backoff_ms), stop_flag);
        backoff_ms = (backoff_ms * 2).min(WATCHER_MAX_BACKOFF_MS);
    }
}

/// Spawns a background thread subscribing to `tema-ipc` `Topic::GlobalShortcuts` and
/// forwarding `Activated` / `Deactivated` events for active sessions until `stop_flag`
/// is raised or `on_event` returns `false`.
pub fn spawn_global_shortcuts_watcher(
    store: GlobalShortcutsStore,
    on_event: impl Fn(GlobalShortcutSignalEvent) -> bool + Send + 'static,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("portal-global-shortcuts".to_string())
        .spawn(move || {
            let emit =
                move |session_id: &str, shortcut_id: String, timestamp: u64, activated: bool| {
                    if let Some(session_handle) = store.session_handle_for_id(session_id) {
                        let sig = if activated {
                            GlobalShortcutSignalEvent::Activated {
                                session_handle,
                                shortcut_id,
                                timestamp,
                            }
                        } else {
                            GlobalShortcutSignalEvent::Deactivated {
                                session_handle,
                                shortcut_id,
                                timestamp,
                            }
                        };
                        on_event(sig)
                    } else {
                        true
                    }
                };
            run_global_shortcuts_watcher_loop(&socket_path(), &emit, &stop_flag);
        })
        .expect("spawn portal-global-shortcuts watcher thread")
}

/// Spawns a background thread subscribing to `tema-ipc` `Topic::GlobalShortcuts` and
/// forwarding [`GlobalShortcutPathEvent`] notifications for active sessions in `store`
/// until `stop_flag` is raised or `on_event` returns `false`.
pub fn spawn_global_shortcuts_path_watcher(
    store: GlobalShortcutsPathStore,
    on_event: impl Fn(GlobalShortcutPathEvent) -> bool + Send + 'static,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("portal-global-shortcuts".to_string())
        .spawn(move || {
            let emit =
                move |session_id: &str, shortcut_id: String, timestamp: u64, activated: bool| {
                    if let Some(session_handle) = store.session_handle_for_id(session_id) {
                        on_event(GlobalShortcutPathEvent {
                            session_handle,
                            shortcut_id,
                            timestamp,
                            activated,
                        })
                    } else {
                        true
                    }
                };
            run_global_shortcuts_watcher_loop(&socket_path(), &emit, &stop_flag);
        })
        .expect("spawn portal-global-shortcuts watcher thread")
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{fs::MetadataExt, net::UnixListener},
    };

    use super::*;

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn shortcuts_store_persists_with_0600_skips_empty_app_id_and_list_falls_back_to_persisted() {
        let tmp_dir = unique_temp_dir("tema-gs-store-test");
        let store_path = tmp_dir.join("nested").join("portal-global-shortcuts.json");
        let store = GlobalShortcutsStore::load_path(store_path.clone());

        let app_id = "org.example.Recorder".to_string();
        let sess1 =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/gs1").unwrap();
        assert!(store.insert_session(sess1.clone(), app_id.clone()));

        let bound_app = vec![BoundShortcut {
            id: "toggle-mic".to_string(),
            description: "Toggle Microphone".to_string(),
            trigger: "CTRL+ALT+m".to_string(),
            trigger_description: "Ctrl+Alt+M".to_string(),
        }];
        assert!(store.commit_bound_shortcuts(&sess1, bound_app.clone()));
        assert!(store_path.exists());

        let meta = std::fs::metadata(&store_path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);

        // Empty app_id binds on its active session, but never persists or auto-approves.
        let empty_sess =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/gs_empty")
                .unwrap();
        assert!(store.insert_session(empty_sess.clone(), String::new()));
        let bound_empty = vec![BoundShortcut {
            id: "push-to-talk".to_string(),
            description: "Push To Talk".to_string(),
            trigger: "F9".to_string(),
            trigger_description: "F9".to_string(),
        }];
        assert!(store.commit_bound_shortcuts(&empty_sess, bound_empty.clone()));

        let portal = GlobalShortcutsPortal::new(PortalRegistry::new(), store.clone(), None);
        assert_eq!(portal.version(), GLOBAL_SHORTCUTS_VERSION);

        let handle =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/r1").unwrap();
        let (code, res) = zbus::block_on(portal.list_shortcuts(handle.clone(), empty_sess.clone()));
        assert_eq!(code, RESPONSE_SUCCESS);
        let decoded = Vec::<(String, HashMap<String, OwnedVariant>)>::try_from(
            res.get("shortcuts").unwrap().clone(),
        )
        .unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].0, "push-to-talk");

        // Reload from disk into a fresh store: non-empty app_id persisted, empty app_id absent.
        let reloaded = GlobalShortcutsStore::load_path(store_path);
        let portal2 = GlobalShortcutsPortal::new(PortalRegistry::new(), reloaded.clone(), None);

        let sess2 =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/gs2").unwrap();
        assert!(reloaded.insert_session(sess2.clone(), app_id));

        // ListShortcuts before BindShortcuts falls back to persisted bindings.
        let (code, res) = zbus::block_on(portal2.list_shortcuts(handle.clone(), sess2.clone()));
        assert_eq!(code, RESPONSE_SUCCESS);
        let decoded2 = Vec::<(String, HashMap<String, OwnedVariant>)>::try_from(
            res.get("shortcuts").unwrap().clone(),
        )
        .unwrap();
        assert_eq!(decoded2.len(), 1);
        assert_eq!(decoded2[0].0, "toggle-mic");
        assert_eq!(<&str>::try_from(&decoded2[0].1["description"]).unwrap(), "Toggle Microphone");
        assert_eq!(<&str>::try_from(&decoded2[0].1["trigger_description"]).unwrap(), "Ctrl+Alt+M");

        // New session with empty app_id has no persisted fallback.
        let empty_sess2 =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/gs_empty2")
                .unwrap();
        assert!(reloaded.insert_session(empty_sess2.clone(), String::new()));
        let (code, res) =
            zbus::block_on(portal2.list_shortcuts(handle.clone(), empty_sess2.clone()));
        assert_eq!(code, RESPONSE_SUCCESS);
        let decoded_empty = Vec::<(String, HashMap<String, OwnedVariant>)>::try_from(
            res.get("shortcuts").unwrap().clone(),
        )
        .unwrap();
        assert!(decoded_empty.is_empty());

        // ListShortcuts after BindShortcuts (active bound overrides persisted fallback).
        let updated = vec![BoundShortcut {
            id: "clip".to_string(),
            description: "Save Clip".to_string(),
            trigger: "SUPER+SHIFT+c".to_string(),
            trigger_description: "Super+Shift+C".to_string(),
        }];
        assert!(reloaded.commit_bound_shortcuts(&sess2, updated));
        let (code, res) = zbus::block_on(portal2.list_shortcuts(handle.clone(), sess2));
        assert_eq!(code, RESPONSE_SUCCESS);
        let decoded3 = Vec::<(String, HashMap<String, OwnedVariant>)>::try_from(
            res.get("shortcuts").unwrap().clone(),
        )
        .unwrap();
        assert_eq!(decoded3.len(), 1);
        assert_eq!(decoded3[0].0, "clip");

        // Unknown session returns RESPONSE_OTHER.
        let unknown =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/missing").unwrap();
        let (code, res) = zbus::block_on(portal2.list_shortcuts(handle, unknown));
        assert_eq!(code, RESPONSE_OTHER);
        assert!(res.is_empty());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn encode_shortcuts_variant_and_format_trigger_description() {
        assert_eq!(format_trigger_description("CTRL+ALT+k"), "Ctrl+Alt+K");
        assert_eq!(format_trigger_description("control+shift+m"), "Ctrl+Shift+M");
        assert_eq!(format_trigger_description("SUPER+SHIFT+m"), "Super+Shift+M");
        assert_eq!(format_trigger_description("LOGO+p"), "Super+P");
        assert_eq!(format_trigger_description("meta+Tab"), "Super+Tab");
        assert_eq!(format_trigger_description("F9"), "F9");
        assert_eq!(format_trigger_description("XF86AudioMute"), "XF86AudioMute");
        assert_eq!(format_trigger_description("k"), "K");
        assert_eq!(format_trigger_description(""), "");

        let shortcuts = vec![
            BoundShortcut {
                id: "mute".to_string(),
                description: "Mute Audio".to_string(),
                trigger: "CTRL+ALT+k".to_string(),
                trigger_description: format_trigger_description("CTRL+ALT+k"),
            },
            BoundShortcut {
                id: "ptt".to_string(),
                description: "Push to Talk".to_string(),
                trigger: "F9".to_string(),
                trigger_description: format_trigger_description("F9"),
            },
        ];

        let encoded = encode_shortcuts_variant(&shortcuts);
        assert_eq!(encoded.value_signature().to_string(), "a(sa{sv})");

        let decoded = Vec::<(String, HashMap<String, OwnedVariant>)>::try_from(encoded).unwrap();
        assert_eq!(decoded.len(), 2);

        assert_eq!(decoded[0].0, "mute");
        assert_eq!(decoded[0].1.len(), 2);
        assert_eq!(<&str>::try_from(&decoded[0].1["description"]).unwrap(), "Mute Audio");
        assert_eq!(<&str>::try_from(&decoded[0].1["trigger_description"]).unwrap(), "Ctrl+Alt+K");

        assert_eq!(decoded[1].0, "ptt");
        assert_eq!(decoded[1].1.len(), 2);
        assert_eq!(<&str>::try_from(&decoded[1].1["description"]).unwrap(), "Push to Talk");
        assert_eq!(<&str>::try_from(&decoded[1].1["trigger_description"]).unwrap(), "F9");

        let empty = encode_shortcuts_variant(&[]);
        assert_eq!(empty.value_signature().to_string(), "a(sa{sv})");
        let empty_decoded =
            Vec::<(String, HashMap<String, OwnedVariant>)>::try_from(empty).unwrap();
        assert!(empty_decoded.is_empty());
    }

    #[test]
    fn global_shortcuts_watcher_forwards_active_session_events_and_stops_cleanly() {
        let tmp_dir = unique_temp_dir("tema-gs-watcher-test");
        let sock_path = tmp_dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let active_session =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/s_active")
                .unwrap();
        let active_id = active_session.as_str().to_string();
        let active_id_srv = active_id.clone();

        let store = GlobalShortcutsStore::load_path(tmp_dir.join("store.json"));
        assert!(store.insert_session(active_session.clone(), "org.example.App".to_string()));

        let server_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Request = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(req, Request::Subscribe { events: vec![Topic::GlobalShortcuts] });

            stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .unwrap();
            // Inactive session event should be filtered out by the watcher.
            stream
                .write_all(&encode_line(&Event::GlobalShortcutActivated {
                    session_id: "/org/freedesktop/portal/desktop/session/1/unknown".to_string(),
                    shortcut_id: "ignored".to_string(),
                    timestamp_ms: 10,
                }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutActivated {
                    session_id: active_id_srv.clone(),
                    shortcut_id: "toggle".to_string(),
                    timestamp_ms: 123,
                }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutDeactivated {
                    session_id: active_id_srv,
                    shortcut_id: "toggle".to_string(),
                    timestamp_ms: 456,
                }))
                .unwrap();
            stream.flush().unwrap();

            std::thread::sleep(Duration::from_millis(250));
        });

        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let store_bg = store.clone();
        let sock_bg = sock_path.clone();
        let watcher = std::thread::spawn(move || {
            let emit =
                move |session_id: &str, shortcut_id: String, timestamp: u64, activated: bool| {
                    if let Some(session_handle) = store_bg.session_handle_for_id(session_id) {
                        let sig = if activated {
                            GlobalShortcutSignalEvent::Activated {
                                session_handle,
                                shortcut_id,
                                timestamp,
                            }
                        } else {
                            GlobalShortcutSignalEvent::Deactivated {
                                session_handle,
                                shortcut_id,
                                timestamp,
                            }
                        };
                        event_tx.send(sig).is_ok()
                    } else {
                        true
                    }
                };
            run_global_shortcuts_watcher_loop(&sock_bg, &emit, &stop_bg);
        });

        match event_rx.recv().unwrap() {
            GlobalShortcutSignalEvent::Activated { session_handle, shortcut_id, timestamp } => {
                assert_eq!(session_handle, active_session);
                assert_eq!(shortcut_id, "toggle");
                assert_eq!(timestamp, 123);
            }
            other => panic!("expected Activated, got {other:?}"),
        }

        match event_rx.recv().unwrap() {
            GlobalShortcutSignalEvent::Deactivated { session_handle, shortcut_id, timestamp } => {
                assert_eq!(session_handle, active_session);
                assert_eq!(shortcut_id, "toggle");
                assert_eq!(timestamp, 456);
            }
            other => panic!("expected Deactivated, got {other:?}"),
        }

        stop_flag.store(true, Ordering::Release);
        watcher.join().unwrap();
        server_handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn ipc_requests_send_raw_trigger_and_unregister() {
        let tmp_dir = unique_temp_dir("tema-gs-ipc-test");
        let sock_path = tmp_dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server_handle = std::thread::spawn(move || {
            for expected in [
                Request::RegisterGlobalShortcuts {
                    session_id: "/org/freedesktop/portal/desktop/session/1/s1".to_string(),
                    shortcuts: vec![GlobalShortcutSpec {
                        id: "toggle".to_string(),
                        trigger: "CTRL+ALT+k".to_string(),
                    }],
                },
                Request::UnregisterGlobalShortcuts {
                    session_id: "/org/freedesktop/portal/desktop/session/1/s1".to_string(),
                },
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let req: Request = serde_json::from_str(line.trim_end()).unwrap();
                assert_eq!(req, expected);
                stream
                    .write_all(&encode_line(&Reply::Ok(Response::Done)))
                    .unwrap();
                stream.flush().unwrap();
            }
        });

        let bound = [BoundShortcut {
            id: "toggle".to_string(),
            description: "Toggle".to_string(),
            trigger: "CTRL+ALT+k".to_string(),
            trigger_description: "Ctrl+Alt+K".to_string(),
        }];
        send_ipc_request(
            &sock_path,
            &Request::RegisterGlobalShortcuts {
                session_id: "/org/freedesktop/portal/desktop/session/1/s1".to_string(),
                shortcuts: bound
                    .iter()
                    .map(|s| GlobalShortcutSpec { id: s.id.clone(), trigger: s.trigger.clone() })
                    .collect(),
            },
        )
        .unwrap();
        send_ipc_request(
            &sock_path,
            &Request::UnregisterGlobalShortcuts {
                session_id: "/org/freedesktop/portal/desktop/session/1/s1".to_string(),
            },
        )
        .unwrap();

        server_handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn received_gs_call(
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

    fn take_gs_sends(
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

    fn requested_shortcut_value(id: &str, description: &str, preferred_trigger: &str) -> Value {
        Value::Struct(vec![
            Value::String(id.to_string()),
            Value::dict_sv(vec![
                ("description".to_string(), Value::String(description.to_string())),
                ("preferred_trigger".to_string(), Value::String(preferred_trigger.to_string())),
            ]),
        ])
    }

    fn requested_shortcuts_arg(items: Vec<Value>) -> Value {
        Value::Array { elem_sig: "(sa{sv})".to_string(), items }
    }

    #[test]
    fn global_shortcuts_handler_create_bind_list_configure_and_signals() {
        use tema_dbus::{
            connection::DbusConnectionId,
            server::{
                ObjectServer, ERR_UNKNOWN_METHOD, ERR_UNKNOWN_PROPERTY, INTROSPECTABLE_INTERFACE,
                PROPERTIES_INTERFACE,
            },
            wire::MessageType,
        };

        let tmp_dir = unique_temp_dir("tema-gs-handler-test");
        let store_path = tmp_dir.join("portal-global-shortcuts.json");
        let store = GlobalShortcutsPathStore::load_path(store_path.clone());

        let conn_id = DbusConnectionId::<PortalServerState>::new(10);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let consents = Arc::new(Mutex::new(Vec::<(String, PortalConsentRequest)>::new()));
        let consents_cb = Arc::clone(&consents);
        let registered = Arc::new(Mutex::new(Vec::<(String, Vec<BoundShortcut>)>::new()));
        let registered_cb = Arc::clone(&registered);
        let unregistered = Arc::new(Mutex::new(Vec::<String>::new()));
        let unregistered_cb = Arc::clone(&unregistered);
        let dispatch_allow = Arc::new(AtomicBool::new(true));
        let dispatch_allow_cb = Arc::clone(&dispatch_allow);

        let handler = GlobalShortcutsPortalHandler::new(
            store.clone(),
            Some(Arc::new(move |handle, req| {
                if !dispatch_allow_cb.load(Ordering::SeqCst) {
                    return false;
                }
                consents_cb.lock().unwrap().push((handle, req));
                true
            })),
            Some(Arc::new(|_| {})),
            Arc::new(move |session_id, shortcuts| {
                registered_cb
                    .lock()
                    .unwrap()
                    .push((session_id.to_string(), shortcuts.to_vec()));
            }),
            Arc::new(move |session_id| {
                unregistered_cb.lock().unwrap().push(session_id.to_string());
            }),
        );
        server.at(PORTAL_OBJECT_PATH, GLOBAL_SHORTCUTS_IFACE, handler.clone());

        // Malformed requested shortcuts array is rejected.
        assert!(parse_requested_shortcuts_value(&Value::String("bad".into())).is_none());
        assert!(parse_requested_shortcuts_value(&Value::Array {
            elem_sig: "(ss)".into(),
            items: vec![],
        })
        .is_none());

        // Properties, Introspect, invalid args, unknown method.
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                1,
                PORTAL_OBJECT_PATH,
                PROPERTIES_INTERFACE,
                "Get",
                vec![Value::String(GLOBAL_SHORTCUTS_IFACE.into()), Value::String("version".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                2,
                PORTAL_OBJECT_PATH,
                PROPERTIES_INTERFACE,
                "GetAll",
                vec![Value::String(GLOBAL_SHORTCUTS_IFACE.into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                3,
                PORTAL_OBJECT_PATH,
                PROPERTIES_INTERFACE,
                "Get",
                vec![Value::String(GLOBAL_SHORTCUTS_IFACE.into()), Value::String("missing".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_gs_call(4, PORTAL_OBJECT_PATH, INTROSPECTABLE_INTERFACE, "Introspect", vec![]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                5,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "BindShortcuts",
                vec![Value::Uint32(99)],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_gs_call(6, PORTAL_OBJECT_PATH, GLOBAL_SHORTCUTS_IFACE, "Bogus", vec![]),
            &mut dispatcher,
        );

        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[0].body, vec![Value::Variant(Box::new(Value::Uint32(2)))]);
        assert_eq!(
            sent[1].body,
            vec![Value::dict_sv(vec![("version".to_string(), Value::Uint32(2))])]
        );
        assert_eq!(sent[2].error_name.as_deref(), Some(ERR_UNKNOWN_PROPERTY));
        let Value::String(xml) = &sent[3].body[0] else {
            panic!("expected introspection xml");
        };
        assert!(!xml.contains("<method name=\"CreateSession\"/>"));
        assert!(xml.contains("<method name=\"CreateSession\">"));
        assert!(xml.contains("<method name=\"BindShortcuts\">"));
        assert!(xml.contains("<method name=\"ListShortcuts\">"));
        assert!(xml.contains("<method name=\"ConfigureShortcuts\">"));
        assert!(xml.contains("<signal name=\"Activated\">"));
        assert!(xml.contains("<signal name=\"Deactivated\">"));
        assert!(xml.contains("<signal name=\"ShortcutsChanged\">"));
        assert_eq!(sent[4].error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[5].error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));

        // CreateSession + duplicate rejection.
        let sess1 = "/org/freedesktop/portal/desktop/session/1/gs1";
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                10,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/cs1".into()),
                    Value::ObjectPath(sess1.into()),
                    Value::String("org.example.Recorder".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(sess1, super::super::server::SESSION_IFACE));
        assert!(store.has_session(sess1));

        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                11,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/cs2".into()),
                    Value::ObjectPath(sess1.into()),
                    Value::String("org.example.Other".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(sent[0].body, portal_response_body(RESPONSE_SUCCESS, vec![]));
        assert_eq!(sent[1].body, portal_response_body(RESPONSE_OTHER, vec![]));
        assert!(store.has_session(sess1));

        // BindShortcuts first time -> dispatches consent prompt & defers reply.
        let req_bind1 = "/org/freedesktop/portal/desktop/request/1/bind1";
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                12,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "BindShortcuts",
                vec![
                    Value::ObjectPath(req_bind1.into()),
                    Value::ObjectPath(sess1.into()),
                    requested_shortcuts_arg(vec![requested_shortcut_value(
                        "toggle-mic",
                        "Toggle Mic",
                        "CTRL+ALT+k",
                    )]),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(req_bind1, super::super::server::REQUEST_IFACE));
        assert_eq!(state.pending_gs_binds.len(), 1);
        assert_eq!(consents.lock().unwrap().len(), 1);
        assert_eq!(consents.lock().unwrap()[0].0, req_bind1);
        assert!(consents.lock().unwrap()[0]
            .1
            .body
            .contains("Toggle Mic (Ctrl+Alt+K)"));

        complete_global_shortcuts_bind(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req_bind1,
            Some(ConsentReply::Allowed { remember: false }),
        );
        assert!(!server.has_path(req_bind1));
        assert!(state.pending_gs_binds.is_empty());
        assert_eq!(std::fs::metadata(&store_path).unwrap().mode() & 0o777, 0o600);

        let expected_bound = vec![BoundShortcut {
            id: "toggle-mic".to_string(),
            description: "Toggle Mic".to_string(),
            trigger: "CTRL+ALT+k".to_string(),
            trigger_description: "Ctrl+Alt+K".to_string(),
        }];
        assert_eq!(*registered.lock().unwrap(), vec![(sess1.to_string(), expected_bound.clone())]);

        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].reply_serial, Some(12));
        assert_eq!(
            sent[0].body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![("shortcuts".to_string(), build_shortcuts_value_array(&expected_bound))],
            )
        );

        // ListShortcuts returns bound shortcuts (and RESPONSE_OTHER for unknown session).
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                13,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "ListShortcuts",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/list1".into()),
                    Value::ObjectPath(sess1.into()),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                14,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "ListShortcuts",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/list2".into()),
                    Value::ObjectPath("/org/freedesktop/portal/desktop/session/1/missing".into()),
                ],
            ),
            &mut dispatcher,
        );
        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(
            sent[0].body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![("shortcuts".to_string(), build_shortcuts_value_array(&expected_bound))],
            )
        );
        assert_eq!(sent[1].body, portal_response_body(RESPONSE_OTHER, vec![]));

        // Second session for same app_id auto-approves from persisted store without consent.
        let sess2 = "/org/freedesktop/portal/desktop/session/1/gs2";
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                15,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/cs3".into()),
                    Value::ObjectPath(sess2.into()),
                    Value::String("org.example.Recorder".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                16,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "BindShortcuts",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/bind2".into()),
                    Value::ObjectPath(sess2.into()),
                    requested_shortcuts_arg(vec![requested_shortcut_value("toggle-mic", "", "F9")]),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        // No new consent dispatched; saved trigger & description kept.
        assert_eq!(consents.lock().unwrap().len(), 1);
        assert_eq!(registered.lock().unwrap().len(), 2);
        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(sent[1].reply_serial, Some(16));
        assert_eq!(
            sent[1].body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![("shortcuts".to_string(), build_shortcuts_value_array(&expected_bound))],
            )
        );

        // BindShortcuts with consent_dispatch failing rolls back queued Request + pending bind.
        dispatch_allow.store(false, Ordering::SeqCst);
        let req_fail = "/org/freedesktop/portal/desktop/request/1/bind_fail";
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                17,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "BindShortcuts",
                vec![
                    Value::ObjectPath(req_fail.into()),
                    Value::ObjectPath(sess1.into()),
                    requested_shortcuts_arg(vec![requested_shortcut_value("new-id", "New", "F8")]),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(!server.has_path(req_fail));
        assert!(state.pending_gs_binds.is_empty());
        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(sent[0].body, portal_response_body(RESPONSE_OTHER, vec![]));
        dispatch_allow.store(true, Ordering::SeqCst);

        // ConfigureShortcuts: unknown session -> ERR_FAILED; known -> deferred + ShortcutsChanged on Allow.
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                18,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "ConfigureShortcuts",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/session/1/missing".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                19,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "ConfigureShortcuts",
                vec![
                    Value::ObjectPath(sess1.into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        // Duplicate ConfigureShortcuts while pending returns immediate empty reply.
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                20,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "ConfigureShortcuts",
                vec![
                    Value::ObjectPath(sess1.into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        assert_eq!(state.pending_gs_configures.len(), 1);
        assert_eq!(consents.lock().unwrap().len(), 2);
        assert_eq!(consents.lock().unwrap()[1].0, sess1);

        complete_global_shortcuts_configure(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            sess1,
            Some(ConsentReply::Allowed { remember: false }),
        );
        assert!(state.pending_gs_configures.is_empty());

        // Activated / Deactivated signal emission.
        emit_global_shortcut_event(
            server.signal_emitter(),
            &mut dispatcher,
            sess1,
            "toggle-mic",
            1234,
            true,
        );
        emit_global_shortcut_event(
            server.signal_emitter(),
            &mut dispatcher,
            sess1,
            "toggle-mic",
            5678,
            false,
        );

        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 6);

        assert_eq!(sent[0].kind, MessageType::Error);
        assert_eq!(sent[0].error_name.as_deref(), Some(ERR_FAILED));

        assert_eq!(sent[1].kind, MessageType::MethodReturn);
        assert_eq!(sent[1].reply_serial, Some(20));
        assert!(sent[1].body.is_empty());

        // ShortcutsChanged emitted before ConfigureShortcuts reply.
        assert_eq!(sent[2].kind, MessageType::Signal);
        assert_eq!(sent[2].path.as_deref(), Some(PORTAL_OBJECT_PATH));
        assert_eq!(sent[2].interface.as_deref(), Some(GLOBAL_SHORTCUTS_IFACE));
        assert_eq!(sent[2].member.as_deref(), Some("ShortcutsChanged"));
        assert_eq!(
            sent[2].body,
            vec![Value::ObjectPath(sess1.into()), build_shortcuts_value_array(&expected_bound),]
        );

        assert_eq!(sent[3].kind, MessageType::MethodReturn);
        assert_eq!(sent[3].reply_serial, Some(19));
        assert!(sent[3].body.is_empty());

        assert_eq!(sent[4].kind, MessageType::Signal);
        assert_eq!(sent[4].member.as_deref(), Some("Activated"));
        assert_eq!(
            sent[4].body,
            vec![
                Value::ObjectPath(sess1.into()),
                Value::String("toggle-mic".into()),
                Value::Uint64(1234),
                Value::dict_sv(vec![]),
            ]
        );

        assert_eq!(sent[5].kind, MessageType::Signal);
        assert_eq!(sent[5].member.as_deref(), Some("Deactivated"));
        assert_eq!(
            sent[5].body,
            vec![
                Value::ObjectPath(sess1.into()),
                Value::String("toggle-mic".into()),
                Value::Uint64(5678),
                Value::dict_sv(vec![]),
            ]
        );

        assert!(unregistered.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn global_shortcuts_handler_session_close_cancels_consent_and_unregisters_ipc() {
        use tema_dbus::{connection::DbusConnectionId, server::ObjectServer, wire::MessageType};

        let tmp_dir = unique_temp_dir("tema-gs-close-test");
        let store = GlobalShortcutsPathStore::load_path(tmp_dir.join("store.json"));

        let conn_id = DbusConnectionId::<PortalServerState>::new(11);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let cancelled = Arc::new(Mutex::new(Vec::<String>::new()));
        let cancelled_cb = Arc::clone(&cancelled);
        let registered = Arc::new(Mutex::new(Vec::<String>::new()));
        let registered_cb = Arc::clone(&registered);
        let unregistered = Arc::new(Mutex::new(Vec::<String>::new()));
        let unregistered_cb = Arc::clone(&unregistered);

        let handler = GlobalShortcutsPortalHandler::new(
            store.clone(),
            Some(Arc::new(|_, _| true)),
            Some(Arc::new(move |handle| {
                cancelled_cb.lock().unwrap().push(handle);
            })),
            Arc::new(move |session_id, _| {
                registered_cb.lock().unwrap().push(session_id.to_string());
            }),
            Arc::new(move |session_id| {
                unregistered_cb.lock().unwrap().push(session_id.to_string());
            }),
        );
        server.at(PORTAL_OBJECT_PATH, GLOBAL_SHORTCUTS_IFACE, handler.clone());

        let sess = "/org/freedesktop/portal/desktop/session/1/close_gs";
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                1,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/cs".into()),
                    Value::ObjectPath(sess.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);

        // Request.Close cancels BindShortcuts even if a stale Allowed reply later arrives.
        let req1 = "/org/freedesktop/portal/desktop/request/1/bind_close";
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                2,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "BindShortcuts",
                vec![
                    Value::ObjectPath(req1.into()),
                    Value::ObjectPath(sess.into()),
                    requested_shortcuts_arg(vec![requested_shortcut_value("mute", "Mute", "F9")]),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        server.dispatch_method_call(
            &mut state,
            received_gs_call(3, req1, super::super::server::REQUEST_IFACE, "Close", vec![]),
            &mut dispatcher,
        );
        assert_eq!(*cancelled.lock().unwrap(), vec![req1.to_string()]);
        assert!(!server.has_path(req1));

        complete_global_shortcuts_bind(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req1,
            Some(ConsentReply::Allowed { remember: false }),
        );
        assert!(registered.lock().unwrap().is_empty());

        // Start a ConfigureShortcuts + second BindShortcuts, then close the Session before completion.
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                4,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "ConfigureShortcuts",
                vec![
                    Value::ObjectPath(sess.into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        let req2 = "/org/freedesktop/portal/desktop/request/1/bind_session_closed";
        server.dispatch_method_call(
            &mut state,
            received_gs_call(
                5,
                PORTAL_OBJECT_PATH,
                GLOBAL_SHORTCUTS_IFACE,
                "BindShortcuts",
                vec![
                    Value::ObjectPath(req2.into()),
                    Value::ObjectPath(sess.into()),
                    requested_shortcuts_arg(vec![requested_shortcut_value("mute", "Mute", "F9")]),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);

        server.dispatch_method_call(
            &mut state,
            received_gs_call(6, sess, super::super::server::SESSION_IFACE, "Close", vec![]),
            &mut dispatcher,
        );
        assert!(!server.has_path(sess));
        assert!(!store.has_session(sess));
        assert_eq!(*cancelled.lock().unwrap(), vec![req1.to_string(), sess.to_string()]);
        assert_eq!(*unregistered.lock().unwrap(), vec![sess.to_string()]);

        // Completing pending BindShortcuts and ConfigureShortcuts after Session.Close must not
        // commit/register or emit ShortcutsChanged.
        complete_global_shortcuts_bind(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req2,
            Some(ConsentReply::Allowed { remember: false }),
        );
        complete_global_shortcuts_configure(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            sess,
            Some(ConsentReply::Allowed { remember: false }),
        );
        assert!(registered.lock().unwrap().is_empty());

        let sent = take_gs_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[0].body, portal_response_body(RESPONSE_SUCCESS, vec![]));
        assert_eq!(sent[1].reply_serial, Some(3));
        assert_eq!(sent[2].reply_serial, Some(2));
        assert_eq!(sent[2].body, portal_response_body(RESPONSE_CANCELLED, vec![]));
        assert_eq!(sent[3].reply_serial, Some(6));
        assert_eq!(sent[4].reply_serial, Some(5));
        assert_eq!(sent[4].body, portal_response_body(RESPONSE_CANCELLED, vec![]));
        assert_eq!(sent[5].kind, MessageType::MethodReturn);
        assert_eq!(sent[5].reply_serial, Some(4));
        assert!(sent[5].body.is_empty());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn path_store_session_handle_for_id_and_watcher_loop() {
        let tmp_dir = unique_temp_dir("tema-gs-path-watcher-test");
        let store = GlobalShortcutsPathStore::load_path(tmp_dir.join("store.json"));
        let active_session = "/org/freedesktop/portal/desktop/session/1/s_path".to_string();
        assert_eq!(store.session_handle_for_id(&active_session), None);
        assert!(store.insert_session(active_session.clone(), "org.example.App".to_string()));
        assert_eq!(store.session_handle_for_id(&active_session), Some(active_session.clone()));

        let sock_path = tmp_dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let active_id_srv = active_session.clone();
        let server_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Request = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(req, Request::Subscribe { events: vec![Topic::GlobalShortcuts] });

            stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutActivated {
                    session_id: "/org/freedesktop/portal/desktop/session/1/unknown".to_string(),
                    shortcut_id: "ignored".to_string(),
                    timestamp_ms: 10,
                }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutActivated {
                    session_id: active_id_srv.clone(),
                    shortcut_id: "toggle".to_string(),
                    timestamp_ms: 321,
                }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutDeactivated {
                    session_id: active_id_srv,
                    shortcut_id: "toggle".to_string(),
                    timestamp_ms: 654,
                }))
                .unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(250));
        });

        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let store_bg = store.clone();
        let sock_bg = sock_path.clone();
        let watcher = std::thread::spawn(move || {
            let emit =
                move |session_id: &str, shortcut_id: String, timestamp: u64, activated: bool| {
                    if let Some(session_handle) = store_bg.session_handle_for_id(session_id) {
                        event_tx
                            .send(GlobalShortcutPathEvent {
                                session_handle,
                                shortcut_id,
                                timestamp,
                                activated,
                            })
                            .is_ok()
                    } else {
                        true
                    }
                };
            run_global_shortcuts_watcher_loop(&sock_bg, &emit, &stop_bg);
        });

        assert_eq!(
            event_rx.recv().unwrap(),
            GlobalShortcutPathEvent {
                session_handle: active_session.clone(),
                shortcut_id: "toggle".to_string(),
                timestamp: 321,
                activated: true,
            }
        );
        assert_eq!(
            event_rx.recv().unwrap(),
            GlobalShortcutPathEvent {
                session_handle: active_session.clone(),
                shortcut_id: "toggle".to_string(),
                timestamp: 654,
                activated: false,
            }
        );

        stop_flag.store(true, Ordering::Release);
        watcher.join().unwrap();
        server_handle.join().unwrap();
        store.remove_session(&active_session);
        assert_eq!(store.session_handle_for_id(&active_session), None);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
