use std::{
    collections::{BTreeMap, HashMap},
    os::fd::{AsRawFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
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
        wire::{Str, Structure},
        OwnedObjectPath, OwnedVariant, Variant,
    },
};

use {
    super::{
        eis_client::{EisControlClient, EisSessionMode},
        request::{CloseCallback, PortalRegistry},
        screencast::{
            encode_streams_value, encode_streams_variant, ScreenCastCancelFn, ScreenCastPathStore,
            ScreenCastSelectOptions, ScreenCastSessionStore, ScreenCastStartFn,
            ScreenCastStartReply, ScreenCastStopFn, ScreenCastWork, StartedStreamInfo,
            RESTORE_VENDOR, RESTORE_VERSION,
        },
        server::{
            arg_object_path, arg_str, arg_u32, arg_vardict, portal_response_body,
            CloseCallback as ServerCloseCallback, ConsentCancelFn, ConsentDispatchFn,
            PortalServerState, PORTAL_ERR_FAILED, PORTAL_ERR_NOT_SUPPORTED,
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
pub struct SelectDevicesOptions {
    pub devices: u32,
    pub persist_mode: u32,
    pub restore_data: Option<RemoteDesktopRestoreData>,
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

#[derive(Clone, Copy, Debug)]
pub struct StartSessionSnapshot {
    pub devices: u32,
    pub select_persist_mode: u32,
    pub restore_data: Option<RemoteDesktopRestoreData>,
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

/// EIS client abstraction used by [`RemoteDesktopPortalHandler`] for testability.
pub trait RemoteDesktopEisClient: Send {
    fn close(&self);
}

impl RemoteDesktopEisClient for EisControlClient {
    fn close(&self) {
        EisControlClient::close(self);
    }
}

/// Args: `(pointer, keyboard)`.
pub type EisSenderConnectFn = Arc<
    dyn Fn(bool, bool) -> Result<(Box<dyn RemoteDesktopEisClient>, OwnedFd), String> + Send + Sync,
>;

/// Encodes a [`RemoteDesktopRestoreData`] into the `(suv)` `restore_data` wire `Value`.
pub fn encode_rd_restore_data_value(desc: &RemoteDesktopRestoreData) -> Value {
    let json = serde_json::to_string(desc).expect("RemoteDesktopRestoreData serializes to JSON");
    Value::Struct(vec![
        Value::String(RESTORE_VENDOR.into()),
        Value::Uint32(RESTORE_VERSION),
        Value::Variant(Box::new(Value::String(json))),
    ])
}

/// Decodes a `(suv)` `restore_data` wire `Value`, returning `None` on foreign vendor,
/// unsupported version, wrong shape, or invalid JSON.
pub fn decode_rd_restore_data_value(v: &Value) -> Option<RemoteDesktopRestoreData> {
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

fn parse_select_devices_options_value(options: &HashMap<&str, &Value>) -> SelectDevicesOptions {
    let raw_types = options
        .get("types")
        .and_then(|v| match super::server::unwrap_variant(v) {
            Value::Uint32(n) => Some(*n),
            _ => None,
        })
        .unwrap_or(AVAILABLE_DEVICE_TYPES);
    let devices = raw_types & AVAILABLE_DEVICE_TYPES;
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
        .and_then(|v| decode_rd_restore_data_value(v));
    SelectDevicesOptions { devices, persist_mode, restore_data }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RdStartStage {
    AwaitingConsent,
    AwaitingScreenCast,
}

#[derive(Clone)]
struct PendingRdStart {
    session_handle: String,
    app_id: String,
    devices: u32,
    persist_mode: u32,
    effective_persist_mode: u32,
    has_paired_screencast: bool,
    sc_options: Option<ScreenCastSelectOptions>,
    cancelled: Arc<AtomicBool>,
    stage: RdStartStage,
}

struct RemoteDesktopPathSession {
    select_devices_called: bool,
    devices: u32,
    select_persist_mode: u32,
    restore_data: Option<RemoteDesktopRestoreData>,
    start_state: SessionStartState,
    eis_client: Option<Box<dyn RemoteDesktopEisClient>>,
    eis_fd: Option<OwnedFd>,
}

#[derive(Default)]
struct RemoteDesktopPathStoreInner {
    sessions: HashMap<String, RemoteDesktopPathSession>,
    pending_starts: HashMap<String, PendingRdStart>,
}

/// Shared `String`-keyed `RemoteDesktop` session and pending `Start` request store.
#[derive(Clone, Default)]
pub struct RemoteDesktopPathStore {
    inner: Arc<Mutex<RemoteDesktopPathStoreInner>>,
}

impl RemoteDesktopPathStore {
    /// Creates an empty `RemoteDesktopPathStore`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a newly created session if `session_handle` is not already present.
    pub fn create_session(&self, session_handle: String) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.sessions.contains_key(&session_handle) {
            return false;
        }
        guard.sessions.insert(
            session_handle,
            RemoteDesktopPathSession {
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

    /// Removes the session for `session_handle` and returns its EIS client/fd, if any.
    pub fn remove_session(
        &self,
        session_handle: &str,
    ) -> Option<(Option<Box<dyn RemoteDesktopEisClient>>, Option<OwnedFd>)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .remove(session_handle)
            .map(|entry| (entry.eis_client, entry.eis_fd))
    }

    /// Updates `SelectDevices` options for an existing session; returns `false` if unknown.
    pub fn select_devices(&self, session_handle: &str, opts: SelectDevicesOptions) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle) else {
            return false;
        };
        entry.select_devices_called = true;
        entry.devices = opts.devices;
        entry.select_persist_mode = opts.persist_mode;
        entry.restore_data = opts.restore_data;
        true
    }

    /// Transitions an `Idle` session to `Starting` and returns a snapshot of its configuration.
    pub fn begin_start(&self, session_handle: &str) -> Option<StartSessionSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get_mut(session_handle)?;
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

    /// Reverts a `Starting` session back to `Idle` when `Start` fails or is cancelled.
    pub fn abort_start(&self, session_handle: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.sessions.get_mut(session_handle) {
            if entry.start_state == SessionStartState::Starting {
                entry.start_state = SessionStartState::Idle;
            }
        }
    }

    /// Completes `Start`, returning the EIS client and fd back on error if the session vanished.
    pub fn finish_start(
        &self,
        session_handle: &str,
        eis_client: Option<Box<dyn RemoteDesktopEisClient>>,
        eis_fd: Option<OwnedFd>,
    ) -> Result<(), (Option<Box<dyn RemoteDesktopEisClient>>, Option<OwnedFd>)> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle) else {
            return Err((eis_client, eis_fd));
        };
        entry.start_state = SessionStartState::Started;
        entry.eis_client = eis_client;
        entry.eis_fd = eis_fd;
        Ok(())
    }

    /// Claims the one-shot EIS file descriptor for a started session.
    pub fn take_eis_fd(&self, session_handle: &str) -> Result<OwnedFd, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(session_handle) else {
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

    fn insert_pending_start(&self, handle: String, pending: PendingRdStart) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_starts.insert(handle, pending);
    }

    fn take_pending_start(
        &self,
        handle: &str,
        expected_stage: RdStartStage,
    ) -> Option<PendingRdStart> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .pending_starts
            .get(handle)
            .is_some_and(|p| p.stage == expected_stage)
        {
            guard.pending_starts.remove(handle)
        } else {
            None
        }
    }
}

const REMOTE_DESKTOP_INTROSPECTION_XML: &str = "\
    <method name=\"CreateSession\">\n\
      <arg type=\"o\" name=\"handle\" direction=\"in\"/>\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"response\" direction=\"out\"/>\n\
      <arg type=\"a{sv}\" name=\"results\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"SelectDevices\">\n\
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
    <method name=\"ConnectToEIS\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"s\" name=\"app_id\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"h\" name=\"fd\" direction=\"out\"/>\n\
    </method>\n\
    <method name=\"NotifyPointerMotion\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"dx\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"dy\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyPointerMotionAbsolute\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"stream\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"x\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"y\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyPointerButton\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"i\" name=\"button\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"state\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyPointerAxis\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"dx\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"dy\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyPointerAxisDiscrete\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"axis\" direction=\"in\"/>\n\
      <arg type=\"i\" name=\"steps\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyKeyboardKeycode\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"i\" name=\"keycode\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"state\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyKeyboardKeysym\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"i\" name=\"keysym\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"state\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyTouchDown\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"stream\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"slot\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"x\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"y\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyTouchMotion\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"stream\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"slot\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"x\" direction=\"in\"/>\n\
      <arg type=\"d\" name=\"y\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"NotifyTouchUp\">\n\
      <arg type=\"o\" name=\"session_handle\" direction=\"in\"/>\n\
      <arg type=\"a{sv}\" name=\"options\" direction=\"in\"/>\n\
      <arg type=\"u\" name=\"slot\" direction=\"in\"/>\n\
    </method>\n\
    <property name=\"AvailableDeviceTypes\" type=\"u\" access=\"read\"/>\n\
    <property name=\"version\" type=\"u\" access=\"read\"/>";

fn arg_i32(body: &[Value], idx: usize) -> Option<i32> {
    match body.get(idx)? {
        Value::Int32(n) => Some(*n),
        _ => None,
    }
}

fn arg_f64(body: &[Value], idx: usize) -> Option<f64> {
    match body.get(idx)? {
        Value::Double(n) => Some(*n),
        _ => None,
    }
}

fn validate_notify_args(member: &str, args: &[Value]) -> Option<()> {
    let valid = match member {
        "NotifyPointerMotion" | "NotifyPointerAxis" => {
            arg_object_path(args, 0).is_some()
                && arg_vardict(args, 1).is_some()
                && arg_f64(args, 2).is_some()
                && arg_f64(args, 3).is_some()
        }
        "NotifyPointerMotionAbsolute" => {
            arg_object_path(args, 0).is_some()
                && arg_vardict(args, 1).is_some()
                && arg_u32(args, 2).is_some()
                && arg_f64(args, 3).is_some()
                && arg_f64(args, 4).is_some()
        }
        "NotifyPointerButton" | "NotifyKeyboardKeycode" | "NotifyKeyboardKeysym" => {
            arg_object_path(args, 0).is_some()
                && arg_vardict(args, 1).is_some()
                && arg_i32(args, 2).is_some()
                && arg_u32(args, 3).is_some()
        }
        "NotifyPointerAxisDiscrete" => {
            arg_object_path(args, 0).is_some()
                && arg_vardict(args, 1).is_some()
                && arg_u32(args, 2).is_some()
                && arg_i32(args, 3).is_some()
        }
        "NotifyTouchDown" | "NotifyTouchMotion" => {
            arg_object_path(args, 0).is_some()
                && arg_vardict(args, 1).is_some()
                && arg_u32(args, 2).is_some()
                && arg_u32(args, 3).is_some()
                && arg_f64(args, 4).is_some()
                && arg_f64(args, 5).is_some()
        }
        "NotifyTouchUp" => {
            arg_object_path(args, 0).is_some()
                && arg_vardict(args, 1).is_some()
                && arg_u32(args, 2).is_some()
        }
        _ => return None,
    };
    valid.then_some(())
}

/// `tema-dbus` `InterfaceHandler` for `org.freedesktop.impl.portal.RemoteDesktop` (version = 2).
#[derive(Clone)]
pub struct RemoteDesktopPortalHandler {
    store: RemoteDesktopPathStore,
    screencast_store: ScreenCastPathStore,
    consent_dispatch: Option<ConsentDispatchFn>,
    consent_cancel: Option<ConsentCancelFn>,
    screencast_start: Option<ScreenCastStartFn>,
    screencast_cancel: Option<ScreenCastCancelFn>,
    screencast_stop: Option<ScreenCastStopFn>,
    eis_connect: EisSenderConnectFn,
}

impl RemoteDesktopPortalHandler {
    /// Creates a new `RemoteDesktopPortalHandler` backed by `store`, `screencast_store`, and callbacks.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: RemoteDesktopPathStore,
        screencast_store: ScreenCastPathStore,
        consent_dispatch: Option<ConsentDispatchFn>,
        consent_cancel: Option<ConsentCancelFn>,
        screencast_start: Option<ScreenCastStartFn>,
        screencast_cancel: Option<ScreenCastCancelFn>,
        screencast_stop: Option<ScreenCastStopFn>,
        eis_connect: EisSenderConnectFn,
    ) -> Self {
        Self {
            store,
            screencast_store,
            consent_dispatch,
            consent_cancel,
            screencast_start,
            screencast_cancel,
            screencast_stop,
            eis_connect,
        }
    }
}

fn finish_rd_start_body(
    store: &RemoteDesktopPathStore,
    eis_connect: &EisSenderConnectFn,
    session_handle: &str,
    devices: u32,
    effective_persist_mode: u32,
    streams: Option<Vec<StartedStreamInfo>>,
    screencast_stop: Option<&ScreenCastStopFn>,
) -> Vec<Value> {
    let (eis_client, eis_fd) = if devices != 0 {
        let pointer = (devices & DEVICE_TYPE_POINTER) != 0;
        let keyboard = (devices & DEVICE_TYPE_KEYBOARD) != 0;
        match eis_connect(pointer, keyboard) {
            Ok((client, fd)) => (Some(client), Some(fd)),
            Err(err) => {
                log::warn!("RemoteDesktop EIS connect failed for {session_handle}: {err}");
                if streams.is_some() {
                    if let Some(stop) = screencast_stop {
                        stop(session_handle.to_string());
                    }
                }
                store.abort_start(session_handle);
                return portal_response_body(RESPONSE_OTHER, vec![]);
            }
        }
    } else {
        (None, None)
    };

    if let Err((orphan_client, orphan_fd)) = store.finish_start(session_handle, eis_client, eis_fd)
    {
        drop(orphan_fd);
        if let Some(client) = orphan_client {
            client.close();
        }
        if streams.is_some() {
            if let Some(stop) = screencast_stop {
                stop(session_handle.to_string());
            }
        }
        return portal_response_body(RESPONSE_OTHER, vec![]);
    }

    let mut results = vec![
        ("devices".to_string(), Value::Uint32(devices)),
        ("clipboard_enabled".to_string(), Value::Boolean(false)),
    ];
    if let Some(streams) = streams {
        results.push(("streams".to_string(), encode_streams_value(&streams)));
    }
    if effective_persist_mode > 0 && devices != 0 {
        results.push((
            "restore_data".to_string(),
            encode_rd_restore_data_value(&RemoteDesktopRestoreData { devices }),
        ));
    }
    portal_response_body(RESPONSE_SUCCESS, results)
}

impl InterfaceHandler<PortalServerState> for RemoteDesktopPortalHandler {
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
                let close_sc_store = self.screencast_store.clone();
                let close_sc_stop = self.screencast_stop.clone();
                let close_session = session_handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    if let Some((eis_client, eis_fd)) = close_store.remove_session(&close_session) {
                        drop(eis_fd);
                        if let Some(client) = eis_client {
                            client.close();
                        }
                    }
                    close_sc_store.remove_session(&close_session);
                    if let Some(stop) = close_sc_stop {
                        stop(close_session);
                    }
                });
                if state
                    .queue_export_session(session_handle.to_string(), on_close)
                    .is_err()
                {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                if !self.store.create_session(session_handle.to_string()) {
                    state.cancel_queued_session(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }
                if !self
                    .screencast_store
                    .create_session(session_handle.to_string(), app_id.to_string())
                {
                    self.store.remove_session(session_handle);
                    state.cancel_queued_session(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                CallOutcome::Reply(portal_response_body(
                    RESPONSE_SUCCESS,
                    vec![("session".to_string(), Value::String(session_handle.to_string()))],
                ))
            }
            "SelectDevices" => {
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

                let parsed = parse_select_devices_options_value(&options);
                if !self.store.select_devices(session_handle, parsed) {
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

                let Some(snapshot) = self.store.begin_start(session_handle) else {
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                };

                let persist_mode = options
                    .get("persist_mode")
                    .and_then(|v| match super::server::unwrap_variant(v) {
                        Value::Uint32(n) => Some(*n),
                        _ => None,
                    })
                    .unwrap_or(snapshot.select_persist_mode)
                    .min(2);
                let devices = snapshot.devices;

                let sc_session = self.screencast_store.get_session(session_handle);
                let has_paired_screencast = sc_session.as_ref().is_some_and(|s| s.sources_selected);
                let sc_options = sc_session.filter(|s| s.sources_selected).map(|s| s.options);

                if devices == 0 && !has_paired_screencast {
                    self.store.abort_start(session_handle);
                    return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                }

                let restore_matches = snapshot
                    .restore_data
                    .as_ref()
                    .is_some_and(|r| r.matches(devices));

                if restore_matches && !has_paired_screencast {
                    return CallOutcome::Reply(finish_rd_start_body(
                        &self.store,
                        &self.eis_connect,
                        session_handle,
                        devices,
                        persist_mode,
                        None,
                        None,
                    ));
                }

                let cancelled = Arc::new(AtomicBool::new(false));
                let cancel_flag = Arc::clone(&cancelled);
                let cancel_consent = self.consent_cancel.clone();
                let cancel_sc = self.screencast_cancel.clone();
                let cancel_handle = handle.to_string();
                let on_close: ServerCloseCallback = Box::new(move || {
                    cancel_flag.store(true, Ordering::SeqCst);
                    if let Some(cancel) = cancel_consent {
                        cancel(cancel_handle.clone());
                    }
                    if let Some(cancel) = cancel_sc {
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

                let stage = if !restore_matches {
                    let Some(consent_dispatch) = &self.consent_dispatch else {
                        state.cancel_queued_request(handle);
                        self.store.abort_start(session_handle);
                        return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                    };
                    let req = PortalConsentRequest {
                        app_id: app_id.to_string(),
                        title: "Allow Remote Control".to_string(),
                        body: "Allow this application to control your mouse and keyboard."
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
                    RdStartStage::AwaitingConsent
                } else {
                    let (Some(screencast_start), Some(opts)) =
                        (&self.screencast_start, sc_options.clone())
                    else {
                        state.cancel_queued_request(handle);
                        self.store.abort_start(session_handle);
                        return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                    };
                    if !screencast_start(
                        handle.to_string(),
                        session_handle.to_string(),
                        app_id.to_string(),
                        opts,
                    ) {
                        state.cancel_queued_request(handle);
                        self.store.abort_start(session_handle);
                        return CallOutcome::Reply(portal_response_body(RESPONSE_OTHER, vec![]));
                    }
                    RdStartStage::AwaitingScreenCast
                };

                let Some(reply) = ctx.defer_reply() else {
                    match stage {
                        RdStartStage::AwaitingConsent => {
                            if let Some(cancel) = &self.consent_cancel {
                                cancel(handle.to_string());
                            }
                        }
                        RdStartStage::AwaitingScreenCast => {
                            if let Some(cancel) = &self.screencast_cancel {
                                cancel(handle.to_string());
                            }
                        }
                    }
                    state.cancel_queued_request(handle);
                    self.store.abort_start(session_handle);
                    return CallOutcome::Error {
                        name: ERR_FAILED.into(),
                        message: "failed to defer RemoteDesktop reply".into(),
                    };
                };

                self.store.insert_pending_start(
                    handle.to_string(),
                    PendingRdStart {
                        session_handle: session_handle.to_string(),
                        app_id: app_id.to_string(),
                        devices,
                        persist_mode,
                        effective_persist_mode: persist_mode,
                        has_paired_screencast,
                        sc_options,
                        cancelled,
                        stage,
                    },
                );
                state
                    .pending_remote_desktops
                    .insert(handle.to_string(), reply);
                CallOutcome::Deferred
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
                    Err(message) => CallOutcome::Error { name: PORTAL_ERR_FAILED.into(), message },
                }
            }
            "NotifyPointerMotion"
            | "NotifyPointerMotionAbsolute"
            | "NotifyPointerButton"
            | "NotifyPointerAxis"
            | "NotifyPointerAxisDiscrete"
            | "NotifyKeyboardKeycode"
            | "NotifyKeyboardKeysym"
            | "NotifyTouchDown"
            | "NotifyTouchMotion"
            | "NotifyTouchUp" => {
                if validate_notify_args(member, &args).is_none() {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.into(),
                        message: format!("invalid arguments for {member}"),
                    };
                }
                CallOutcome::Error {
                    name: PORTAL_ERR_NOT_SUPPORTED.into(),
                    message: "Use ConnectToEIS instead".into(),
                }
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn get_property(&self, _state: &PortalServerState, name: &str) -> Result<Value, PropertyError> {
        match name {
            "AvailableDeviceTypes" => Ok(Value::Uint32(AVAILABLE_DEVICE_TYPES)),
            "version" => Ok(Value::Uint32(REMOTE_DESKTOP_VERSION)),
            _ => Err(PropertyError::UnknownProperty),
        }
    }

    fn get_all_properties(&self, _state: &PortalServerState) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("AvailableDeviceTypes".to_string(), Value::Uint32(AVAILABLE_DEVICE_TYPES)),
            ("version".to_string(), Value::Uint32(REMOTE_DESKTOP_VERSION)),
        ])
    }

    fn introspection_xml(&self) -> Option<&str> {
        Some(REMOTE_DESKTOP_INTROSPECTION_XML)
    }
}

/// Completes the consent stage of a deferred `RemoteDesktop.Start` call.
pub fn complete_remote_desktop_consent(
    state: &mut PortalServerState,
    server: &mut ObjectServer<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    handler: &RemoteDesktopPortalHandler,
    handle: &str,
    reply: Option<ConsentReply>,
) {
    let Some(mut pending) = handler
        .store
        .take_pending_start(handle, RdStartStage::AwaitingConsent)
    else {
        return;
    };

    if pending.cancelled.load(Ordering::SeqCst) {
        state.remove_request(server, handle);
        handler.store.abort_start(&pending.session_handle);
        if let Some(rh) = state.pending_remote_desktops.remove(handle) {
            rh.reply(dispatcher, portal_response_body(RESPONSE_CANCELLED, vec![]));
        }
        return;
    }

    match reply {
        Some(ConsentReply::Allowed { remember }) => {
            pending.effective_persist_mode = if remember { pending.persist_mode } else { 0 };
            if pending.has_paired_screencast {
                let dispatched = match (&handler.screencast_start, pending.sc_options.take()) {
                    (Some(screencast_start), Some(sc_opts)) => screencast_start(
                        handle.to_string(),
                        pending.session_handle.clone(),
                        pending.app_id.clone(),
                        sc_opts,
                    ),
                    _ => false,
                };
                if !dispatched {
                    state.remove_request(server, handle);
                    handler.store.abort_start(&pending.session_handle);
                    if let Some(rh) = state.pending_remote_desktops.remove(handle) {
                        rh.reply(dispatcher, portal_response_body(RESPONSE_OTHER, vec![]));
                    }
                    return;
                }
                pending.stage = RdStartStage::AwaitingScreenCast;
                handler
                    .store
                    .insert_pending_start(handle.to_string(), pending);
                return;
            }

            state.remove_request(server, handle);
            let body = finish_rd_start_body(
                &handler.store,
                &handler.eis_connect,
                &pending.session_handle,
                pending.devices,
                pending.effective_persist_mode,
                None,
                None,
            );
            if let Some(rh) = state.pending_remote_desktops.remove(handle) {
                rh.reply(dispatcher, body);
            }
        }
        Some(ConsentReply::Denied) => {
            state.remove_request(server, handle);
            handler.store.abort_start(&pending.session_handle);
            if let Some(rh) = state.pending_remote_desktops.remove(handle) {
                rh.reply(dispatcher, portal_response_body(RESPONSE_CANCELLED, vec![]));
            }
        }
        Some(ConsentReply::Error) | None => {
            state.remove_request(server, handle);
            handler.store.abort_start(&pending.session_handle);
            if let Some(rh) = state.pending_remote_desktops.remove(handle) {
                rh.reply(dispatcher, portal_response_body(RESPONSE_OTHER, vec![]));
            }
        }
    }
}

/// Completes the paired `ScreenCast` stage of a deferred `RemoteDesktop.Start` call.
pub fn complete_remote_desktop_screencast(
    state: &mut PortalServerState,
    server: &mut ObjectServer<PortalServerState>,
    dispatcher: &mut Dispatcher<PortalServerState>,
    handler: &RemoteDesktopPortalHandler,
    handle: &str,
    reply: Option<ScreenCastStartReply>,
) {
    let Some(pending) = handler
        .store
        .take_pending_start(handle, RdStartStage::AwaitingScreenCast)
    else {
        return;
    };

    state.remove_request(server, handle);

    if pending.cancelled.load(Ordering::SeqCst)
        || matches!(reply, Some(ScreenCastStartReply::Cancelled))
    {
        if matches!(reply, Some(ScreenCastStartReply::Started { .. })) {
            if let Some(stop) = &handler.screencast_stop {
                stop(pending.session_handle.clone());
            }
        }
        handler.store.abort_start(&pending.session_handle);
        if let Some(rh) = state.pending_remote_desktops.remove(handle) {
            rh.reply(dispatcher, portal_response_body(RESPONSE_CANCELLED, vec![]));
        }
        return;
    }

    let streams = match reply {
        Some(ScreenCastStartReply::Started { streams, .. }) => streams,
        Some(ScreenCastStartReply::Error(err)) => {
            log::warn!("paired ScreenCast start failed for RemoteDesktop: {err}");
            handler.store.abort_start(&pending.session_handle);
            if let Some(rh) = state.pending_remote_desktops.remove(handle) {
                rh.reply(dispatcher, portal_response_body(RESPONSE_OTHER, vec![]));
            }
            return;
        }
        Some(ScreenCastStartReply::Cancelled) | None => {
            handler.store.abort_start(&pending.session_handle);
            if let Some(rh) = state.pending_remote_desktops.remove(handle) {
                rh.reply(dispatcher, portal_response_body(RESPONSE_OTHER, vec![]));
            }
            return;
        }
    };

    let body = finish_rd_start_body(
        &handler.store,
        &handler.eis_connect,
        &pending.session_handle,
        pending.devices,
        pending.effective_persist_mode,
        Some(streams),
        handler.screencast_stop.as_ref(),
    );
    if let Some(rh) = state.pending_remote_desktops.remove(handle) {
        rh.reply(dispatcher, body);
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

    struct FakeRdEisClient {
        closed: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl RemoteDesktopEisClient for FakeRdEisClient {
        fn close(&self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn make_pipe_write_fd() -> OwnedFd {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        use std::os::fd::FromRawFd;
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        drop(read_fd);
        write_fd
    }

    fn received_rd_call(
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

    fn take_rd_sends(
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

    #[test]
    fn remote_desktop_handler_properties_notify_errors_and_connect_to_eis_fd() {
        use {
            std::sync::atomic::AtomicUsize,
            tema_dbus::{
                connection::DbusConnectionId,
                server::{
                    ERR_UNKNOWN_METHOD, ERR_UNKNOWN_PROPERTY, INTROSPECTABLE_INTERFACE,
                    PROPERTIES_INTERFACE,
                },
                wire::MessageType,
            },
        };

        let restore = RemoteDesktopRestoreData { devices: DEVICE_TYPE_POINTER };
        let encoded_restore = encode_rd_restore_data_value(&restore);
        assert_eq!(decode_rd_restore_data_value(&encoded_restore), Some(restore));
        let wrong_vendor = Value::Struct(vec![
            Value::String("gnome".into()),
            Value::Uint32(RESTORE_VERSION),
            Value::Variant(Box::new(Value::String(serde_json::to_string(&restore).unwrap()))),
        ]);
        assert_eq!(decode_rd_restore_data_value(&wrong_vendor), None);

        let conn_id = DbusConnectionId::<PortalServerState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = RemoteDesktopPathStore::new();
        let sc_store = ScreenCastPathStore::new();
        let eis_closed = Arc::new(AtomicUsize::new(0));
        let eis_closed_cb = Arc::clone(&eis_closed);
        let eis_connect_calls = Arc::new(Mutex::new(Vec::<(bool, bool)>::new()));
        let eis_connect_calls_cb = Arc::clone(&eis_connect_calls);
        let sc_stopped = Arc::new(Mutex::new(Vec::<String>::new()));
        let sc_stopped_cb = Arc::clone(&sc_stopped);

        server.at(
            super::super::PORTAL_OBJECT_PATH,
            super::super::server::REMOTE_DESKTOP_IFACE,
            RemoteDesktopPortalHandler::new(
                store.clone(),
                sc_store.clone(),
                None,
                None,
                None,
                None,
                Some(Arc::new(move |sess| {
                    sc_stopped_cb.lock().unwrap().push(sess);
                })),
                Arc::new(move |pointer, keyboard| {
                    eis_connect_calls_cb
                        .lock()
                        .unwrap()
                        .push((pointer, keyboard));
                    Ok((
                        Box::new(FakeRdEisClient { closed: Arc::clone(&eis_closed_cb) }),
                        make_pipe_write_fd(),
                    ))
                }),
            ),
        );

        let obj = super::super::PORTAL_OBJECT_PATH;
        let iface = super::super::server::REMOTE_DESKTOP_IFACE;

        // Properties & Introspect
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                1,
                obj,
                Some(PROPERTIES_INTERFACE),
                "Get",
                vec![Value::String(iface.into()), Value::String("AvailableDeviceTypes".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                2,
                obj,
                Some(PROPERTIES_INTERFACE),
                "GetAll",
                vec![Value::String(iface.into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                3,
                obj,
                Some(PROPERTIES_INTERFACE),
                "Get",
                vec![Value::String(iface.into()), Value::String("Missing".into())],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(4, obj, Some(INTROSPECTABLE_INTERFACE), "Introspect", vec![]),
            &mut dispatcher,
        );

        // Invalid args & Unknown method
        server.dispatch_method_call(
            &mut state,
            received_rd_call(5, obj, Some(iface), "CreateSession", vec![Value::Uint32(1)]),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(6, obj, Some(iface), "Bogus", vec![]),
            &mut dispatcher,
        );

        // All 10 legacy Notify* methods -> PORTAL_ERR_NOT_SUPPORTED
        let sess_path = "/org/freedesktop/portal/desktop/session/1/rd_sync";
        let notify_calls: Vec<(&str, Vec<Value>)> = vec![
            (
                "NotifyPointerMotion",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Double(1.0),
                    Value::Double(2.0),
                ],
            ),
            (
                "NotifyPointerMotionAbsolute",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Uint32(1),
                    Value::Double(10.0),
                    Value::Double(20.0),
                ],
            ),
            (
                "NotifyPointerButton",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Int32(272),
                    Value::Uint32(1),
                ],
            ),
            (
                "NotifyPointerAxis",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Double(0.0),
                    Value::Double(1.0),
                ],
            ),
            (
                "NotifyPointerAxisDiscrete",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Uint32(0),
                    Value::Int32(1),
                ],
            ),
            (
                "NotifyKeyboardKeycode",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Int32(30),
                    Value::Uint32(1),
                ],
            ),
            (
                "NotifyKeyboardKeysym",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Int32(0x61),
                    Value::Uint32(1),
                ],
            ),
            (
                "NotifyTouchDown",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Uint32(1),
                    Value::Uint32(0),
                    Value::Double(1.0),
                    Value::Double(2.0),
                ],
            ),
            (
                "NotifyTouchMotion",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::dict_sv(vec![]),
                    Value::Uint32(1),
                    Value::Uint32(0),
                    Value::Double(2.0),
                    Value::Double(3.0),
                ],
            ),
            (
                "NotifyTouchUp",
                vec![Value::ObjectPath(sess_path.into()), Value::dict_sv(vec![]), Value::Uint32(0)],
            ),
        ];
        let mut serial = 7u32;
        for (member, args) in notify_calls {
            server.dispatch_method_call(
                &mut state,
                received_rd_call(serial, obj, Some(iface), member, args),
                &mut dispatcher,
            );
            serial += 1;
        }

        // CreateSession + duplicate CreateSession
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                serial,
                obj,
                Some(iface),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/c1".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        serial += 1;
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                serial,
                obj,
                Some(iface),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/c2".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.other.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        serial += 1;
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(sess_path, super::super::server::SESSION_IFACE));
        assert_eq!(sc_store.get_session(sess_path).unwrap().app_id, "org.example.App");

        // SelectDevices with unsupported bit + clamped persist_mode + restore_data
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                serial,
                obj,
                Some(iface),
                "SelectDevices",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/sd".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![
                        ("types".into(), Value::Uint32(DEVICE_TYPE_POINTER | 4)),
                        ("persist_mode".into(), Value::Uint32(99)),
                        ("restore_data".into(), encoded_restore.clone()),
                    ]),
                ],
            ),
            &mut dispatcher,
        );
        serial += 1;

        // Start sync fast-path (restore_data matches pointer, no paired screencast)
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                serial,
                obj,
                Some(iface),
                "Start",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/st".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        serial += 1;

        // ConnectToEIS succeeds once with 1 FD, then fails on second call
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                serial,
                obj,
                Some(iface),
                "ConnectToEIS",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        serial += 1;
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                serial,
                obj,
                Some(iface),
                "ConnectToEIS",
                vec![
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.App".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        serial += 1;

        // Session.Close cleans up both stores, closes EIS client, and calls screencast_stop
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                serial,
                sess_path,
                Some(super::super::server::SESSION_IFACE),
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );

        assert_eq!(*eis_connect_calls.lock().unwrap(), vec![(true, false)]);
        assert_eq!(eis_closed.load(Ordering::SeqCst), 1);
        assert!(sc_store.get_session(sess_path).is_none());
        assert_eq!(*sc_stopped.lock().unwrap(), vec![sess_path.to_string()]);
        assert!(!server.has_path(sess_path));

        let sent = take_rd_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 23);

        assert_eq!(
            sent[0].0.body,
            vec![Value::Variant(Box::new(Value::Uint32(AVAILABLE_DEVICE_TYPES)))]
        );
        assert_eq!(
            sent[1].0.body,
            vec![Value::dict_sv(vec![
                ("AvailableDeviceTypes".into(), Value::Uint32(AVAILABLE_DEVICE_TYPES)),
                ("version".into(), Value::Uint32(REMOTE_DESKTOP_VERSION)),
            ])]
        );
        assert_eq!(sent[2].0.kind, MessageType::Error);
        assert_eq!(sent[2].0.error_name.as_deref(), Some(ERR_UNKNOWN_PROPERTY));

        let Value::String(xml) = &sent[3].0.body[0] else {
            panic!("expected introspection xml");
        };
        assert!(xml.contains("<method name=\"CreateSession\">"));
        assert!(xml.contains("<method name=\"ConnectToEIS\">"));
        assert!(xml.contains("<method name=\"NotifyPointerMotion\">"));
        assert!(xml.contains("<method name=\"NotifyTouchUp\">"));
        assert!(
            xml.contains("<property name=\"AvailableDeviceTypes\" type=\"u\" access=\"read\"/>")
        );

        assert_eq!(sent[4].0.error_name.as_deref(), Some(ERR_INVALID_ARGS));
        assert_eq!(sent[5].0.error_name.as_deref(), Some(ERR_UNKNOWN_METHOD));

        for (msg, _) in &sent[6..16] {
            assert_eq!(msg.kind, MessageType::Error);
            assert_eq!(msg.error_name.as_deref(), Some(PORTAL_ERR_NOT_SUPPORTED));
        }

        assert_eq!(
            sent[16].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![("session".into(), Value::String(sess_path.into()))],
            )
        );
        assert_eq!(sent[17].0.body, portal_response_body(RESPONSE_OTHER, vec![]));
        assert_eq!(sent[18].0.body, portal_response_body(RESPONSE_SUCCESS, vec![]));

        // Sync Start reply
        assert_eq!(
            sent[19].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![
                    ("devices".into(), Value::Uint32(DEVICE_TYPE_POINTER)),
                    ("clipboard_enabled".into(), Value::Boolean(false)),
                    ("restore_data".into(), encoded_restore),
                ],
            )
        );

        // ConnectToEIS #1 (fd) & #2 (Failed)
        assert_eq!(sent[20].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[20].0.body, vec![Value::UnixFd(0)]);
        assert_eq!(sent[20].1.len(), 1);
        assert_eq!(sent[21].0.kind, MessageType::Error);
        assert_eq!(sent[21].0.error_name.as_deref(), Some(PORTAL_ERR_FAILED));
        assert_eq!(sent[22].0.kind, MessageType::MethodReturn);
    }

    #[test]
    fn remote_desktop_handler_consent_and_paired_screencast_start_flow() {
        use {
            std::sync::atomic::AtomicUsize,
            tema_dbus::{connection::DbusConnectionId, wire::MessageType},
        };

        let conn_id = DbusConnectionId::<PortalServerState>::new(2);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = RemoteDesktopPathStore::new();
        let sc_store = ScreenCastPathStore::new();
        let consent_reqs = Arc::new(Mutex::new(Vec::<(String, PortalConsentRequest)>::new()));
        let consent_reqs_cb = Arc::clone(&consent_reqs);
        let consent_cancelled = Arc::new(Mutex::new(Vec::<String>::new()));
        let consent_cancelled_cb = Arc::clone(&consent_cancelled);
        let sc_started = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let sc_started_cb = Arc::clone(&sc_started);
        let sc_cancelled = Arc::new(Mutex::new(Vec::<String>::new()));
        let sc_cancelled_cb = Arc::clone(&sc_cancelled);
        let sc_stopped = Arc::new(Mutex::new(Vec::<String>::new()));
        let sc_stopped_cb = Arc::clone(&sc_stopped);
        let eis_closed = Arc::new(AtomicUsize::new(0));
        let eis_closed_cb = Arc::clone(&eis_closed);

        let handler = RemoteDesktopPortalHandler::new(
            store.clone(),
            sc_store.clone(),
            Some(Arc::new(move |req, consent| {
                consent_reqs_cb.lock().unwrap().push((req, consent));
                true
            })),
            Some(Arc::new(move |req| {
                consent_cancelled_cb.lock().unwrap().push(req);
            })),
            Some(Arc::new(move |req, sess, _, _| {
                sc_started_cb.lock().unwrap().push((req, sess));
                true
            })),
            Some(Arc::new(move |req| {
                sc_cancelled_cb.lock().unwrap().push(req);
            })),
            Some(Arc::new(move |sess| {
                sc_stopped_cb.lock().unwrap().push(sess);
            })),
            Arc::new(move |_, _| {
                Ok((
                    Box::new(FakeRdEisClient { closed: Arc::clone(&eis_closed_cb) }),
                    make_pipe_write_fd(),
                ))
            }),
        );

        let obj = super::super::PORTAL_OBJECT_PATH;
        let iface = super::super::server::REMOTE_DESKTOP_IFACE;
        server.at(obj, iface, handler.clone());

        let sess_path = "/org/freedesktop/portal/desktop/session/1/rd_paired";
        let req_start = "/org/freedesktop/portal/desktop/request/1/rd_paired_start";

        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                1,
                obj,
                Some(iface),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/cs".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.Paired".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                2,
                obj,
                Some(iface),
                "SelectDevices",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/sd".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.Paired".into()),
                    Value::dict_sv(vec![
                        ("types".into(), Value::Uint32(AVAILABLE_DEVICE_TYPES)),
                        ("persist_mode".into(), Value::Uint32(2)),
                    ]),
                ],
            ),
            &mut dispatcher,
        );
        assert!(sc_store.update_select_options(
            sess_path,
            super::super::screencast::ScreenCastSelectOptions::default(),
        ));

        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                3,
                obj,
                Some(iface),
                "Start",
                vec![
                    Value::ObjectPath(req_start.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.Paired".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        assert!(server.has_interface(req_start, super::super::server::REQUEST_IFACE));
        assert_eq!(consent_reqs.lock().unwrap().len(), 1);
        assert!(consent_reqs.lock().unwrap()[0].1.allow_persist);
        assert!(sc_started.lock().unwrap().is_empty());

        // Stage 1 -> Stage 2: consent Allowed transitions to AwaitingScreenCast (Request stays exported)
        complete_remote_desktop_consent(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req_start,
            Some(ConsentReply::Allowed { remember: true }),
        );
        assert!(server.has_interface(req_start, super::super::server::REQUEST_IFACE));
        assert_eq!(
            *sc_started.lock().unwrap(),
            vec![(req_start.to_string(), sess_path.to_string())]
        );
        assert_eq!(state.pending_remote_desktops.len(), 1);

        // Stage 2 completion: ScreenCast Started -> replies with devices + streams + restore_data
        let streams = vec![StartedStreamInfo {
            node_id: 55,
            source_type: super::super::screencast::SOURCE_TYPE_MONITOR,
            position: Some((0, 0)),
            size: (1920, 1080),
            mapping_id: "DP-1".to_string(),
        }];
        complete_remote_desktop_screencast(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req_start,
            Some(ScreenCastStartReply::Started {
                streams: streams.clone(),
                restore_descriptor: None,
                effective_persist_mode: 2,
            }),
        );
        assert!(!server.has_path(req_start));
        assert!(state.pending_remote_desktops.is_empty());
        assert!(store.take_eis_fd(sess_path).is_ok());

        // Request.Close cancellation path on a second session
        let sess_cancel = "/org/freedesktop/portal/desktop/session/1/rd_cancel";
        let req_cancel = "/org/freedesktop/portal/desktop/request/1/rd_cancel_start";
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                4,
                obj,
                Some(iface),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/cs2".into()),
                    Value::ObjectPath(sess_cancel.into()),
                    Value::String("org.example.Cancel".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                5,
                obj,
                Some(iface),
                "Start",
                vec![
                    Value::ObjectPath(req_cancel.into()),
                    Value::ObjectPath(sess_cancel.into()),
                    Value::String("org.example.Cancel".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                6,
                req_cancel,
                Some(super::super::server::REQUEST_IFACE),
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );
        assert_eq!(*consent_cancelled.lock().unwrap(), vec![req_cancel.to_string()]);
        assert_eq!(*sc_cancelled.lock().unwrap(), vec![req_cancel.to_string()]);
        complete_remote_desktop_consent(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req_cancel,
            Some(ConsentReply::Allowed { remember: false }),
        );
        // Session was aborted back to Idle so another Start can proceed; test orphan EIS close
        // when Session.Close happens while AwaitingScreenCast.
        let req_orphan = "/org/freedesktop/portal/desktop/request/1/rd_orphan_start";
        assert!(sc_store.update_select_options(
            sess_cancel,
            super::super::screencast::ScreenCastSelectOptions::default(),
        ));
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                7,
                obj,
                Some(iface),
                "Start",
                vec![
                    Value::ObjectPath(req_orphan.into()),
                    Value::ObjectPath(sess_cancel.into()),
                    Value::String("org.example.Cancel".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);
        complete_remote_desktop_consent(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req_orphan,
            Some(ConsentReply::Allowed { remember: false }),
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                8,
                sess_cancel,
                Some(super::super::server::SESSION_IFACE),
                "Close",
                vec![],
            ),
            &mut dispatcher,
        );
        complete_remote_desktop_screencast(
            &mut state,
            &mut server,
            &mut dispatcher,
            &handler,
            req_orphan,
            Some(ScreenCastStartReply::Started {
                streams: streams.clone(),
                restore_descriptor: None,
                effective_persist_mode: 0,
            }),
        );
        assert_eq!(eis_closed.load(Ordering::SeqCst), 1);
        assert_eq!(
            *sc_stopped.lock().unwrap(),
            vec![sess_cancel.to_string(), sess_cancel.to_string()]
        );

        let sent = take_rd_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 8);
        assert_eq!(sent[2].0.reply_serial, Some(3));
        assert_eq!(
            sent[2].0.body,
            portal_response_body(
                RESPONSE_SUCCESS,
                vec![
                    ("devices".into(), Value::Uint32(AVAILABLE_DEVICE_TYPES)),
                    ("clipboard_enabled".into(), Value::Boolean(false)),
                    ("streams".into(), encode_streams_value(&streams)),
                    (
                        "restore_data".into(),
                        encode_rd_restore_data_value(&RemoteDesktopRestoreData {
                            devices: AVAILABLE_DEVICE_TYPES,
                        }),
                    ),
                ],
            )
        );
        assert_eq!(sent[4].0.kind, MessageType::MethodReturn);
        assert_eq!(sent[4].0.reply_serial, Some(6));
        assert_eq!(sent[5].0.reply_serial, Some(5));
        assert_eq!(sent[5].0.body, portal_response_body(RESPONSE_CANCELLED, vec![]));
        assert_eq!(sent[6].0.reply_serial, Some(8));
        assert_eq!(sent[7].0.reply_serial, Some(7));
        assert_eq!(sent[7].0.body, portal_response_body(RESPONSE_OTHER, vec![]));
    }

    #[test]
    fn remote_desktop_handler_headless_without_restore_never_auto_grants() {
        use {std::sync::atomic::AtomicUsize, tema_dbus::connection::DbusConnectionId};

        let conn_id = DbusConnectionId::<PortalServerState>::new(3);
        let mut server = ObjectServer::new(conn_id);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let store = RemoteDesktopPathStore::new();
        let sc_store = ScreenCastPathStore::new();
        let eis_attempts = Arc::new(AtomicUsize::new(0));
        let eis_attempts_cb = Arc::clone(&eis_attempts);

        let obj = super::super::PORTAL_OBJECT_PATH;
        let iface = super::super::server::REMOTE_DESKTOP_IFACE;
        server.at(
            obj,
            iface,
            RemoteDesktopPortalHandler::new(
                store.clone(),
                sc_store,
                None,
                None,
                None,
                None,
                None,
                Arc::new(move |_, _| {
                    eis_attempts_cb.fetch_add(1, Ordering::SeqCst);
                    Err("no eis socket".to_string())
                }),
            ),
        );

        let sess_path = "/org/freedesktop/portal/desktop/session/1/rd_headless_handler";
        let req_start = "/org/freedesktop/portal/desktop/request/1/rd_headless_start";
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                1,
                obj,
                Some(iface),
                "CreateSession",
                vec![
                    Value::ObjectPath("/org/freedesktop/portal/desktop/request/1/cs".into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.Headless".into()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        server.dispatch_method_call(
            &mut state,
            received_rd_call(
                2,
                obj,
                Some(iface),
                "Start",
                vec![
                    Value::ObjectPath(req_start.into()),
                    Value::ObjectPath(sess_path.into()),
                    Value::String("org.example.Headless".into()),
                    Value::String(String::new()),
                    Value::dict_sv(vec![]),
                ],
            ),
            &mut dispatcher,
        );
        state.apply_pending_ops(&mut server);

        assert!(!server.has_path(req_start));
        assert!(state.pending_remote_desktops.is_empty());
        assert_eq!(eis_attempts.load(Ordering::SeqCst), 0);
        // Start state was aborted back to Idle.
        assert!(store.begin_start(sess_path).is_some());

        let sent = take_rd_sends(&mut dispatcher, conn_id);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].0.reply_serial, Some(2));
        assert_eq!(sent[1].0.body, portal_response_body(RESPONSE_OTHER, vec![]));
    }
}
