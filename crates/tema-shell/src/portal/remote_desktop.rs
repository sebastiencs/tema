use std::{
    collections::HashMap,
    os::fd::{AsRawFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use {
    serde::{Deserialize, Serialize},
    zbus::{
        wire::{Str, Structure},
        OwnedObjectPath, OwnedVariant, Variant,
    },
};

use {
    super::{
        eis_client::{EisControlClient, EisSessionMode},
        request::{CloseCallback, PortalRegistry},
        screencast::{
            encode_streams_variant, ScreenCastSessionStore, ScreenCastStartReply, ScreenCastWork,
            RESTORE_VENDOR, RESTORE_VERSION,
        },
        wayland_worker::{ConsentReply, ConsentWork},
        PortalResponse, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
    },
    crate::ui::PortalConsentRequest,
};

pub const DEVICE_TYPE_KEYBOARD: u32 = 1;
pub const DEVICE_TYPE_POINTER: u32 = 2;
pub const AVAILABLE_DEVICE_TYPES: u32 = DEVICE_TYPE_KEYBOARD | DEVICE_TYPE_POINTER;
pub const REMOTE_DESKTOP_VERSION: u32 = 2;

/// D-Bus error type returned by `org.freedesktop.impl.portal.RemoteDesktop` methods
/// (including `org.freedesktop.portal.Error.NotSupported` for legacy `Notify*` methods).
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.portal.Error")]
pub enum RemoteDesktopPortalError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotSupported(String),
    Failed(String),
}

/// Serializable `restore_data` payload for `RemoteDesktop` sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDesktopRestoreData {
    pub devices: u32,
}

impl RemoteDesktopRestoreData {
    /// Returns `true` when `requested_devices` is non-zero and every requested bit was previously granted.
    pub fn matches(&self, requested_devices: u32) -> bool {
        requested_devices != 0 && (self.devices & requested_devices) == requested_devices
    }
}

fn unwrap_variant<'a, 'b>(mut v: &'a Variant<'b>) -> &'a Variant<'b> {
    while let Variant::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

/// Encodes a [`RemoteDesktopRestoreData`] into the `(suv)` `restore_data` D-Bus variant.
pub fn encode_rd_restore_data(desc: &RemoteDesktopRestoreData) -> OwnedVariant {
    let json = serde_json::to_string(desc).expect("RemoteDesktopRestoreData serializes to JSON");
    let data_variant = Variant::Variant(Box::new(Variant::Str(Str::from(json))));
    let structure = Structure::builder()
        .add_field(RESTORE_VENDOR)
        .add_field(RESTORE_VERSION)
        .append_field(data_variant)
        .build()
        .expect("valid remote_desktop restore_data structure");
    OwnedVariant::try_from(structure).expect("valid remote_desktop restore_data OwnedVariant")
}

/// Decodes a `(suv)` `restore_data` D-Bus variant, returning `None` on foreign vendor,
/// unsupported version, wrong D-Bus shape, or invalid JSON.
pub fn decode_rd_restore_data(val: &OwnedVariant) -> Option<RemoteDesktopRestoreData> {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionStartState {
    Idle,
    Starting,
    Started,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectDevicesOptions {
    devices: u32,
    persist_mode: u32,
    restore_data: Option<RemoteDesktopRestoreData>,
}

struct RemoteDesktopSessionEntry {
    select_devices_called: bool,
    devices: u32,
    select_persist_mode: u32,
    restore_data: Option<RemoteDesktopRestoreData>,
    start_state: SessionStartState,
    eis_client: Option<EisControlClient>,
    eis_fd: Option<OwnedFd>,
}

#[derive(Clone, Default)]
struct RemoteDesktopSessionStore {
    inner: Arc<Mutex<HashMap<String, RemoteDesktopSessionEntry>>>,
}

#[derive(Clone, Copy)]
struct StartSessionSnapshot {
    devices: u32,
    select_persist_mode: u32,
    restore_data: Option<RemoteDesktopRestoreData>,
}

impl RemoteDesktopSessionStore {
    fn new() -> Self {
        Self::default()
    }

    fn insert_session(&self, session_handle: &OwnedObjectPath) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let key = session_handle.as_str().to_string();
        if guard.contains_key(&key) {
            return false;
        }
        guard.insert(
            key,
            RemoteDesktopSessionEntry {
                select_devices_called: false,
                devices: AVAILABLE_DEVICE_TYPES,
                select_persist_mode: 0,
                restore_data: None,
                start_state: SessionStartState::Idle,
                eis_client: None,
                eis_fd: None,
            },
        );
        true
    }

    fn update_select_devices(
        &self,
        session_handle: &OwnedObjectPath,
        opts: SelectDevicesOptions,
    ) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(session_handle.as_str()) else {
            return false;
        };
        entry.select_devices_called = true;
        entry.devices = opts.devices;
        entry.select_persist_mode = opts.persist_mode;
        entry.restore_data = opts.restore_data;
        true
    }

    fn begin_start(&self, session_handle: &OwnedObjectPath) -> Option<StartSessionSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.get_mut(session_handle.as_str())?;
        if entry.start_state != SessionStartState::Idle {
            return None;
        }
        entry.start_state = SessionStartState::Starting;
        let devices =
            if entry.select_devices_called { entry.devices } else { AVAILABLE_DEVICE_TYPES };
        Some(StartSessionSnapshot {
            devices,
            select_persist_mode: entry.select_persist_mode,
            restore_data: entry.restore_data,
        })
    }

    fn abort_start(&self, session_handle: &OwnedObjectPath) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.get_mut(session_handle.as_str()) {
            if entry.start_state == SessionStartState::Starting {
                entry.start_state = SessionStartState::Idle;
            }
        }
    }

    fn finish_start(
        &self,
        session_handle: &OwnedObjectPath,
        eis_client: Option<EisControlClient>,
        eis_fd: Option<OwnedFd>,
    ) -> Result<(), (Option<EisControlClient>, Option<OwnedFd>)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(session_handle.as_str()) else {
            return Err((eis_client, eis_fd));
        };
        entry.start_state = SessionStartState::Started;
        entry.eis_client = eis_client;
        entry.eis_fd = eis_fd;
        Ok(())
    }

    fn take_eis_fd(&self, session_handle: &OwnedObjectPath) -> Result<OwnedFd, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(session_handle.as_str()) else {
            return Err(format!("unknown RemoteDesktop session {session_handle}"));
        };
        if entry.start_state != SessionStartState::Started {
            return Err(format!("RemoteDesktop session {session_handle} is not started"));
        }
        entry
            .eis_fd
            .take()
            .ok_or_else(|| format!("EIS fd already claimed or unavailable for {session_handle}"))
    }

    fn remove_session(
        &self,
        session_handle: &OwnedObjectPath,
    ) -> Option<(Option<EisControlClient>, Option<OwnedFd>)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .remove(session_handle.as_str())
            .map(|entry| (entry.eis_client, entry.eis_fd))
    }
}

/// Parses `SelectDevices` options, masking `types` to [`AVAILABLE_DEVICE_TYPES`].
fn parse_select_devices_options(options: &HashMap<String, OwnedVariant>) -> SelectDevicesOptions {
    let raw_types = options
        .get("types")
        .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
        .unwrap_or(AVAILABLE_DEVICE_TYPES);
    let devices = raw_types & AVAILABLE_DEVICE_TYPES;
    let persist_mode = options
        .get("persist_mode")
        .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
        .unwrap_or(0)
        .min(2);
    let restore_data = options.get("restore_data").and_then(decode_rd_restore_data);
    SelectDevicesOptions { devices, persist_mode, restore_data }
}

/// D-Bus implementation of `org.freedesktop.impl.portal.RemoteDesktop` (v2).
#[derive(Clone)]
pub struct RemoteDesktopPortal {
    registry: PortalRegistry,
    store: RemoteDesktopSessionStore,
    screencast_store: ScreenCastSessionStore,
    screencast_target: Option<(async_channel::Sender<ScreenCastWork>, Arc<OwnedFd>)>,
    consent_target: Option<(async_channel::Sender<ConsentWork>, Arc<OwnedFd>)>,
}

impl RemoteDesktopPortal {
    /// Creates a new `org.freedesktop.impl.portal.RemoteDesktop` v2 backend interface.
    pub fn new(
        registry: PortalRegistry,
        screencast_store: ScreenCastSessionStore,
        screencast_target: Option<(async_channel::Sender<ScreenCastWork>, Arc<OwnedFd>)>,
        consent_target: Option<(async_channel::Sender<ConsentWork>, Arc<OwnedFd>)>,
    ) -> Self {
        Self {
            registry,
            store: RemoteDesktopSessionStore::new(),
            screencast_store,
            screencast_target,
            consent_target,
        }
    }

    fn stop_paired_screencast(&self, session_handle: &OwnedObjectPath) {
        if let Some((sc_tx, sc_wakeup)) = &self.screencast_target {
            let _ = sc_tx.try_send(ScreenCastWork::StopSession {
                session_handle: session_handle.to_string(),
            });
            write_wakeup_byte(sc_wakeup);
        }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.RemoteDesktop")]
impl RemoteDesktopPortal {
    #[zbus(property, name = "AvailableDeviceTypes")]
    fn available_device_types(&self) -> u32 {
        AVAILABLE_DEVICE_TYPES
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        REMOTE_DESKTOP_VERSION
    }

    async fn create_session(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        if !self.store.insert_session(&session_handle) {
            return (RESPONSE_OTHER, HashMap::new());
        }
        if !self
            .screencast_store
            .insert_session(session_handle.clone(), app_id)
        {
            self.store.remove_session(&session_handle);
            return (RESPONSE_OTHER, HashMap::new());
        }

        let close_store = self.store.clone();
        let close_sc_store = self.screencast_store.clone();
        let close_sc_target = self.screencast_target.clone();
        let close_session = session_handle.clone();
        let on_close: CloseCallback = Box::new(move || {
            if let Some((eis_client, eis_fd)) = close_store.remove_session(&close_session) {
                drop(eis_fd);
                if let Some(client) = eis_client {
                    client.close();
                }
            }
            close_sc_store.remove_session(&close_session);
            if let Some((sc_tx, sc_wakeup)) = close_sc_target {
                let _ = sc_tx.try_send(ScreenCastWork::StopSession {
                    session_handle: close_session.to_string(),
                });
                write_wakeup_byte(&sc_wakeup);
            }
        });

        if self
            .registry
            .export_session(conn, session_handle.clone(), on_close)
            .await
            .is_err()
        {
            self.store.remove_session(&session_handle);
            self.screencast_store.remove_session(&session_handle);
            return (RESPONSE_OTHER, HashMap::new());
        }

        (
            RESPONSE_SUCCESS,
            HashMap::from([(
                "session".to_string(),
                OwnedVariant::from(Str::from(session_handle.as_str().to_string())),
            )]),
        )
    }

    async fn select_devices(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let parsed = parse_select_devices_options(&options);
        if !self.store.update_select_devices(&session_handle, parsed) {
            return (RESPONSE_OTHER, HashMap::new());
        }
        (RESPONSE_SUCCESS, HashMap::new())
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
        let Some(snapshot) = self.store.begin_start(&session_handle) else {
            return (RESPONSE_OTHER, HashMap::new());
        };

        let persist_mode = options
            .get("persist_mode")
            .and_then(|v| u32::try_from(unwrap_variant(v)).ok())
            .unwrap_or(snapshot.select_persist_mode)
            .min(2);
        let devices = snapshot.devices;
        let sc_entry = self.screencast_store.get_session(&session_handle);
        let has_paired_screencast = sc_entry.as_ref().is_some_and(|e| e.sources_selected);

        if devices == 0 && !has_paired_screencast {
            self.store.abort_start(&session_handle);
            return (RESPONSE_OTHER, HashMap::new());
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancelled);
        let cancel_consent = self.consent_target.clone();
        let cancel_sc = self.screencast_target.clone();
        let cancel_handle = handle.to_string();
        let on_close: CloseCallback = Box::new(move || {
            cancel_flag.store(true, Ordering::Release);
            if let Some((tx, wakeup)) = cancel_consent {
                let _ = tx.try_send(ConsentWork::Cancel { handle: cancel_handle.clone() });
                write_wakeup_byte(&wakeup);
            }
            if let Some((tx, wakeup)) = cancel_sc {
                let _ = tx.try_send(ScreenCastWork::CancelRequest { handle: cancel_handle });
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

        let restore_matches = snapshot
            .restore_data
            .as_ref()
            .is_some_and(|r| r.matches(devices));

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
                app_id: app_id.clone(),
                title: "Allow Remote Control".to_string(),
                body: "Allow this application to control your mouse and keyboard.".to_string(),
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

        let started_streams = if let Some(entry) = sc_entry.filter(|e| e.sources_selected) {
            let Some((sc_tx, sc_wakeup)) = &self.screencast_target else {
                self.registry.remove_request(conn, &handle).await;
                self.store.abort_start(&session_handle);
                return (RESPONSE_OTHER, HashMap::new());
            };
            let (sc_reply_tx, sc_reply_rx) = async_channel::bounded::<ScreenCastStartReply>(1);
            if sc_tx
                .send(ScreenCastWork::StartSession {
                    handle: handle.to_string(),
                    session_handle: session_handle.to_string(),
                    app_id,
                    options: entry.options,
                    reply_tx: sc_reply_tx,
                })
                .await
                .is_err()
            {
                self.registry.remove_request(conn, &handle).await;
                self.store.abort_start(&session_handle);
                return (RESPONSE_OTHER, HashMap::new());
            }
            write_wakeup_byte(sc_wakeup);

            match sc_reply_rx.recv().await {
                Ok(ScreenCastStartReply::Started { streams, .. }) => {
                    if cancelled.load(Ordering::Acquire) {
                        self.stop_paired_screencast(&session_handle);
                        self.registry.remove_request(conn, &handle).await;
                        self.store.abort_start(&session_handle);
                        return (RESPONSE_CANCELLED, HashMap::new());
                    }
                    Some(streams)
                }
                Ok(ScreenCastStartReply::Cancelled) => {
                    self.registry.remove_request(conn, &handle).await;
                    self.store.abort_start(&session_handle);
                    return (RESPONSE_CANCELLED, HashMap::new());
                }
                Ok(ScreenCastStartReply::Error(err)) => {
                    log::warn!("paired ScreenCast start failed for RemoteDesktop: {err}");
                    self.registry.remove_request(conn, &handle).await;
                    self.store.abort_start(&session_handle);
                    return (RESPONSE_OTHER, HashMap::new());
                }
                Err(_) => {
                    self.registry.remove_request(conn, &handle).await;
                    self.store.abort_start(&session_handle);
                    return (RESPONSE_OTHER, HashMap::new());
                }
            }
        } else {
            None
        };

        let (eis_client, eis_fd) = if devices != 0 {
            let pointer = (devices & DEVICE_TYPE_POINTER) != 0;
            let keyboard = (devices & DEVICE_TYPE_KEYBOARD) != 0;
            match EisControlClient::connect_default(
                EisSessionMode::Sender,
                pointer,
                keyboard,
                true,
                None,
            ) {
                Ok((client, fd)) => (Some(client), Some(fd)),
                Err(err) => {
                    log::warn!("RemoteDesktop EIS connect failed for {session_handle}: {err}");
                    if started_streams.is_some() {
                        self.stop_paired_screencast(&session_handle);
                    }
                    self.registry.remove_request(conn, &handle).await;
                    self.store.abort_start(&session_handle);
                    return (RESPONSE_OTHER, HashMap::new());
                }
            }
        } else {
            (None, None)
        };

        if let Err((orphan_client, orphan_fd)) =
            self.store.finish_start(&session_handle, eis_client, eis_fd)
        {
            drop(orphan_fd);
            if let Some(client) = orphan_client {
                client.close();
            }
            if started_streams.is_some() {
                self.stop_paired_screencast(&session_handle);
            }
            self.registry.remove_request(conn, &handle).await;
            return (RESPONSE_OTHER, HashMap::new());
        }

        let mut results = HashMap::from([
            ("devices".to_string(), OwnedVariant::from(devices)),
            ("clipboard_enabled".to_string(), OwnedVariant::from(false)),
        ]);
        if let Some(streams) = started_streams {
            results.insert("streams".to_string(), encode_streams_variant(&streams));
        }
        if effective_persist_mode > 0 && devices != 0 {
            results.insert(
                "restore_data".to_string(),
                encode_rd_restore_data(&RemoteDesktopRestoreData { devices }),
            );
        }

        self.registry.remove_request(conn, &handle).await;
        (RESPONSE_SUCCESS, results)
    }

    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> Result<zbus::OwnedFd, RemoteDesktopPortalError> {
        let fd = self
            .store
            .take_eis_fd(&session_handle)
            .map_err(RemoteDesktopPortalError::Failed)?;
        Ok(zbus::OwnedFd::from(fd))
    }

    async fn notify_pointer_motion(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _dx: f64,
        _dy: f64,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_pointer_motion_absolute(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _stream: u32,
        _x: f64,
        _y: f64,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_pointer_button(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _button: i32,
        _state: u32,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_pointer_axis(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _dx: f64,
        _dy: f64,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_pointer_axis_discrete(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _axis: u32,
        _steps: i32,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_keyboard_keycode(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _keycode: i32,
        _state: u32,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_keyboard_keysym(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _keysym: i32,
        _state: u32,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_touch_down(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _stream: u32,
        _slot: u32,
        _x: f64,
        _y: f64,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_touch_motion(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _stream: u32,
        _slot: u32,
        _x: f64,
        _y: f64,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }

    async fn notify_touch_up(
        &self,
        _session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _slot: u32,
    ) -> Result<(), RemoteDesktopPortalError> {
        Err(RemoteDesktopPortalError::NotSupported("Use ConnectToEIS instead".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_desktop_restore_data_and_device_masking() {
        let data = RemoteDesktopRestoreData { devices: AVAILABLE_DEVICE_TYPES };
        let encoded = encode_rd_restore_data(&data);
        assert_eq!(encoded.value_signature().to_string(), "(suv)");
        assert_eq!(decode_rd_restore_data(&encoded), Some(data.clone()));

        assert!(data.matches(DEVICE_TYPE_KEYBOARD));
        assert!(data.matches(DEVICE_TYPE_POINTER));
        assert!(data.matches(AVAILABLE_DEVICE_TYPES));
        assert!(!data.matches(0));

        let kbd_only = RemoteDesktopRestoreData { devices: DEVICE_TYPE_KEYBOARD };
        assert!(kbd_only.matches(DEVICE_TYPE_KEYBOARD));
        assert!(!kbd_only.matches(DEVICE_TYPE_POINTER));
        assert!(!kbd_only.matches(AVAILABLE_DEVICE_TYPES));

        let json = serde_json::to_string(&data).unwrap();
        let wrong_vendor = OwnedVariant::try_from(
            Structure::builder()
                .add_field("gnome")
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::Str(Str::from(json.clone())))))
                .build()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decode_rd_restore_data(&wrong_vendor), None);

        let wrong_version = OwnedVariant::try_from(
            Structure::builder()
                .add_field(RESTORE_VENDOR)
                .add_field(RESTORE_VERSION + 1)
                .append_field(Variant::Variant(Box::new(Variant::Str(Str::from(json)))))
                .build()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decode_rd_restore_data(&wrong_version), None);

        // Device masking strips unsupported bits (e.g. TOUCHSCREEN = 4) and clamps persist_mode.
        let opts = HashMap::from([
            ("types".to_string(), OwnedVariant::from(DEVICE_TYPE_POINTER | 4u32)),
            ("persist_mode".to_string(), OwnedVariant::from(99u32)),
            ("restore_data".to_string(), encoded),
        ]);
        let parsed = parse_select_devices_options(&opts);
        assert_eq!(parsed.devices, DEVICE_TYPE_POINTER);
        assert_eq!(parsed.persist_mode, 2);
        assert_eq!(parsed.restore_data, Some(data));

        // Touchscreen-only masks down to 0.
        let touch_only = HashMap::from([("types".to_string(), OwnedVariant::from(4u32))]);
        assert_eq!(parse_select_devices_options(&touch_only).devices, 0);

        // Defaults when options are empty.
        let defaults = parse_select_devices_options(&HashMap::new());
        assert_eq!(defaults.devices, AVAILABLE_DEVICE_TYPES);
        assert_eq!(defaults.persist_mode, 0);
        assert_eq!(defaults.restore_data, None);

        let portal = RemoteDesktopPortal::new(
            PortalRegistry::new(),
            ScreenCastSessionStore::new(),
            None,
            None,
        );
        assert_eq!(portal.available_device_types(), AVAILABLE_DEVICE_TYPES);
        assert_eq!(portal.version(), REMOTE_DESKTOP_VERSION);
    }

    #[test]
    fn remote_desktop_store_moves_eis_fd_once_and_guards_double_start() {
        let store = RemoteDesktopSessionStore::new();
        let sess =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/rd1").unwrap();
        assert!(store.insert_session(&sess));
        assert!(!store.insert_session(&sess));

        let snap = store
            .begin_start(&sess)
            .expect("first begin_start succeeds");
        assert_eq!(snap.devices, AVAILABLE_DEVICE_TYPES);
        assert!(store.begin_start(&sess).is_none());

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        use std::os::fd::FromRawFd;
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        drop(read_fd);

        assert!(store.finish_start(&sess, None, Some(write_fd)).is_ok());
        assert!(store.begin_start(&sess).is_none());
        assert!(store.take_eis_fd(&sess).is_ok());
        assert!(store.take_eis_fd(&sess).is_err());
    }

    #[test]
    fn remote_desktop_headless_without_restore_never_auto_grants() {
        let sc_store = ScreenCastSessionStore::new();
        let portal = RemoteDesktopPortal::new(PortalRegistry::new(), sc_store, None, None);

        futures_lite::future::block_on(async {
            let conn = match zbus::Connection::session().await {
                Ok(c) => c,
                Err(_) => {
                    // No session bus available in sandbox; verify store/consent gate logic directly.
                    assert!(portal.consent_target.is_none());
                    return;
                }
            };
            let handle =
                OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/request/1/rd_headless")
                    .unwrap();
            let sess =
                OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/rd_headless")
                    .unwrap();

            let (code, res) = portal
                .create_session(
                    &conn,
                    handle.clone(),
                    sess.clone(),
                    "org.example.App".into(),
                    HashMap::new(),
                )
                .await;
            assert_eq!(code, RESPONSE_SUCCESS);
            assert_eq!(<&str>::try_from(&res["session"]).unwrap(), sess.as_str());

            let start_handle = OwnedObjectPath::try_from(
                "/org/freedesktop/portal/desktop/request/1/rd_headless_start",
            )
            .unwrap();
            let (code, res) = portal
                .start(
                    &conn,
                    start_handle,
                    sess.clone(),
                    "org.example.App".into(),
                    String::new(),
                    HashMap::new(),
                )
                .await;
            assert_eq!(code, RESPONSE_OTHER);
            assert!(res.is_empty());

            portal.registry.close_all(&conn).await;
        });
    }

    #[test]
    fn remote_desktop_legacy_notify_methods_return_not_supported() {
        let portal = RemoteDesktopPortal::new(
            PortalRegistry::new(),
            ScreenCastSessionStore::new(),
            None,
            None,
        );
        let sess = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/rd_notify")
            .unwrap();

        futures_lite::future::block_on(async {
            let results = [
                portal
                    .notify_pointer_motion(sess.clone(), HashMap::new(), 1.0, 2.0)
                    .await,
                portal
                    .notify_pointer_motion_absolute(sess.clone(), HashMap::new(), 1, 1.0, 2.0)
                    .await,
                portal
                    .notify_pointer_button(sess.clone(), HashMap::new(), 272, 1)
                    .await,
                portal
                    .notify_pointer_axis(sess.clone(), HashMap::new(), 0.0, 1.0)
                    .await,
                portal
                    .notify_pointer_axis_discrete(sess.clone(), HashMap::new(), 0, 1)
                    .await,
                portal
                    .notify_keyboard_keycode(sess.clone(), HashMap::new(), 30, 1)
                    .await,
                portal
                    .notify_keyboard_keysym(sess.clone(), HashMap::new(), 0x61, 1)
                    .await,
                portal
                    .notify_touch_down(sess.clone(), HashMap::new(), 1, 0, 1.0, 2.0)
                    .await,
                portal
                    .notify_touch_motion(sess.clone(), HashMap::new(), 1, 0, 2.0, 3.0)
                    .await,
                portal.notify_touch_up(sess, HashMap::new(), 0).await,
            ];
            for res in results {
                assert!(matches!(res, Err(RemoteDesktopPortalError::NotSupported(_))));
            }
        });
    }
}
