use std::{
    collections::HashMap,
    env,
    ffi::OsStr,
    fs::{DirBuilder, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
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
    tema_ipc::{
        encode_line, socket_path, Event, GlobalShortcutSpec, LineBuffer, Reply, Request, Response,
        Topic,
    },
    zbus::{
        object_server::SignalEmitter,
        wire::{Array, Str},
        ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
    },
};

use {
    super::{
        request::{CloseCallback, PortalRegistry},
        wayland_worker::{ConsentReply, ConsentWork},
        PortalResponse, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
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
        let mut persisted = match std::fs::read_to_string(&path) {
            Ok(content) => {
                match serde_json::from_str::<HashMap<String, Vec<BoundShortcut>>>(&content) {
                    Ok(map) => map,
                    Err(err) => {
                        log::warn!(
                            "ignoring corrupt global shortcuts store {}: {err}",
                            path.display()
                        );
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

#[derive(Clone, Debug)]
struct RequestedShortcut {
    id: String,
    description: String,
    preferred_trigger: String,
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

fn ipc_register_shortcuts(session_id: &str, shortcuts: &[BoundShortcut]) {
    let req = Request::RegisterGlobalShortcuts {
        session_id: session_id.to_string(),
        shortcuts: shortcuts
            .iter()
            .map(|s| GlobalShortcutSpec { id: s.id.clone(), trigger: s.trigger.clone() })
            .collect(),
    };
    if let Err(err) = send_ipc_request(&socket_path(), &req) {
        log::debug!("RegisterGlobalShortcuts({session_id}) skipped: {err}");
    }
}

fn ipc_unregister_shortcuts(session_id: &str) {
    let req = Request::UnregisterGlobalShortcuts { session_id: session_id.to_string() };
    if let Err(err) = send_ipc_request(&socket_path(), &req) {
        log::debug!("UnregisterGlobalShortcuts({session_id}) skipped: {err}");
    }
}

/// D-Bus implementation of `org.freedesktop.impl.portal.GlobalShortcuts` (v2).
#[derive(Clone)]
pub struct GlobalShortcutsPortal {
    registry: PortalRegistry,
    store: GlobalShortcutsStore,
    consent_target: Option<(async_channel::Sender<ConsentWork>, Arc<OwnedFd>)>,
}

impl GlobalShortcutsPortal {
    /// Creates a new `org.freedesktop.impl.portal.GlobalShortcuts` v2 backend interface.
    pub fn new(
        registry: PortalRegistry,
        store: GlobalShortcutsStore,
        consent_target: Option<(async_channel::Sender<ConsentWork>, Arc<OwnedFd>)>,
    ) -> Self {
        Self { registry, store, consent_target }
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
        let close_consent = self.consent_target.clone();
        let close_session = session_handle.clone();
        let on_close: CloseCallback = Box::new(move || {
            if let Some((consent_tx, wakeup_fd)) = close_consent {
                let _ =
                    consent_tx.try_send(ConsentWork::Cancel { handle: close_session.to_string() });
                write_wakeup_byte(&wakeup_fd);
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
        let auto_approved = !app_id.is_empty()
            && persisted.as_ref().is_some_and(|saved| {
                requested
                    .iter()
                    .all(|req| saved.iter().any(|p| p.id == req.id))
            });

        if !auto_approved {
            let Some((consent_tx, wakeup_fd)) = &self.consent_target else {
                return (RESPONSE_OTHER, HashMap::new());
            };

            let (reply_tx, reply_rx) = async_channel::bounded::<ConsentReply>(1);
            let cancel_tx = consent_tx.clone();
            let cancel_wakeup = Arc::clone(wakeup_fd);
            let cancel_handle = handle.to_string();
            let on_close: CloseCallback = Box::new(move || {
                let _ = cancel_tx.try_send(ConsentWork::Cancel { handle: cancel_handle });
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

            let request = PortalConsentRequest {
                app_id: app_id.clone(),
                title: "Allow Global Shortcuts".to_string(),
                body: format_bind_consent_body(&requested),
                icon_glyph: None,
                allow_persist: false,
                confirm_label: "Allow".to_string(),
                deny_label: "Deny".to_string(),
            };

            if consent_tx
                .try_send(ConsentWork::Prompt { handle: handle.to_string(), request, reply_tx })
                .is_err()
            {
                self.registry.remove_request(conn, &handle).await;
                return (RESPONSE_OTHER, HashMap::new());
            }
            write_wakeup_byte(wakeup_fd);

            let reply = reply_rx.recv().await;
            self.registry.remove_request(conn, &handle).await;

            match reply {
                Ok(ConsentReply::Allowed { .. }) => {}
                Ok(ConsentReply::Denied) => return (RESPONSE_CANCELLED, HashMap::new()),
                Ok(ConsentReply::Error) | Err(_) => return (RESPONSE_OTHER, HashMap::new()),
            }
        }

        let bound: Vec<BoundShortcut> = requested
            .into_iter()
            .map(|req| {
                let saved_match = persisted
                    .as_ref()
                    .and_then(|list| list.iter().find(|p| p.id == req.id));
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
            .collect();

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

        let Some((consent_tx, wakeup_fd)) = &self.consent_target else {
            return Ok(());
        };

        let (reply_tx, reply_rx) = async_channel::bounded::<ConsentReply>(1);
        let request = PortalConsentRequest {
            app_id,
            title: "Configure Global Shortcuts".to_string(),
            body: format_configure_consent_body(&list),
            icon_glyph: None,
            allow_persist: false,
            confirm_label: "Allow".to_string(),
            deny_label: "Deny".to_string(),
        };

        if consent_tx
            .try_send(ConsentWork::Prompt { handle: session_handle.to_string(), request, reply_tx })
            .is_err()
        {
            return Ok(());
        }
        write_wakeup_byte(wakeup_fd);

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

fn process_watcher_lines(
    read_buf: &mut LineBuffer,
    store: &GlobalShortcutsStore,
    event_tx: &async_channel::Sender<GlobalShortcutSignalEvent>,
    saw_traffic: &mut bool,
) -> Result<bool, String> {
    while let Some(line) = read_buf
        .next_line()
        .map_err(|err| format!("IPC line error: {err}"))?
    {
        if let Ok(event) = serde_json::from_str::<Event>(&line) {
            *saw_traffic = true;
            let signal = match event {
                Event::GlobalShortcutActivated { session_id, shortcut_id, timestamp_ms } => store
                    .session_handle_for_id(&session_id)
                    .map(|session_handle| GlobalShortcutSignalEvent::Activated {
                        session_handle,
                        shortcut_id,
                        timestamp: timestamp_ms,
                    }),
                Event::GlobalShortcutDeactivated { session_id, shortcut_id, timestamp_ms } => store
                    .session_handle_for_id(&session_id)
                    .map(|session_handle| GlobalShortcutSignalEvent::Deactivated {
                        session_handle,
                        shortcut_id,
                        timestamp: timestamp_ms,
                    }),
                _ => None,
            };
            if let Some(sig) = signal {
                if event_tx.send_blocking(sig).is_err() {
                    return Ok(false);
                }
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
    store: &GlobalShortcutsStore,
    event_tx: &async_channel::Sender<GlobalShortcutSignalEvent>,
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
                    match process_watcher_lines(&mut read_buf, store, event_tx, &mut saw_traffic) {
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
    store: &GlobalShortcutsStore,
    event_tx: &async_channel::Sender<GlobalShortcutSignalEvent>,
    stop_flag: &AtomicBool,
) {
    let mut backoff_ms = WATCHER_INITIAL_BACKOFF_MS;
    while !stop_flag.load(Ordering::Acquire) {
        match watch_global_shortcuts_connection(sock_path, store, event_tx, stop_flag) {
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
/// is raised or `event_tx` closes.
pub fn spawn_global_shortcuts_watcher(
    store: GlobalShortcutsStore,
    event_tx: async_channel::Sender<GlobalShortcutSignalEvent>,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("portal-global-shortcuts".to_string())
        .spawn(move || {
            run_global_shortcuts_watcher_loop(&socket_path(), &store, &event_tx, &stop_flag);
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

        let (event_tx, event_rx) = async_channel::unbounded();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let store_bg = store.clone();
        let sock_bg = sock_path.clone();
        let watcher = std::thread::spawn(move || {
            run_global_shortcuts_watcher_loop(&sock_bg, &store_bg, &event_tx, &stop_bg);
        });

        match event_rx.recv_blocking().unwrap() {
            GlobalShortcutSignalEvent::Activated { session_handle, shortcut_id, timestamp } => {
                assert_eq!(session_handle, active_session);
                assert_eq!(shortcut_id, "toggle");
                assert_eq!(timestamp, 123);
            }
            other => panic!("expected Activated, got {other:?}"),
        }

        match event_rx.recv_blocking().unwrap() {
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
}
