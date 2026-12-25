use std::{
    collections::HashMap,
    ffi::CStr,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        raw::c_char,
    },
    path::Path,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use {
    futures_lite::{future, stream::StreamExt},
    zbus::{
        fdo::{
            DBusProxy, NameOwnerChangedStream, ObjectManagerProxy, PropertiesChangedStream,
            PropertiesProxy, RequestNameFlags, RequestNameReply,
        },
        names::InterfaceName,
        object_server::{InterfaceRef, SignalEmitter},
        Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
    },
};

use crate::{
    battery::{
        apply_upower_properties, BatteryState, UPOWER_DEST, UPOWER_DEVICE_IFACE,
        UPOWER_DISPLAY_PATH,
    },
    bluetooth::{
        sort_bt_devices, BluetoothCommand, BluetoothDevice, BluetoothState, BLUEZ_ADAPTER_IFACE,
        BLUEZ_DEST, BLUEZ_DEVICE_IFACE, BLUEZ_ROOT_PATH,
    },
    icons,
    mpris::{
        apply_mpris_properties, extract_mpris_position, player_display_name, MediaCommand,
        MediaPlayerSummary, MediaState, PlaybackStatus, MPRIS_PATH, MPRIS_PLAYER_IFACE,
        MPRIS_PREFIX,
    },
    network::{
        ap_is_secured, decode_ssid, dedup_and_sort_aps, NetworkCommand, WifiAccessPoint, WifiState,
        NM_AP_IFACE, NM_DEST, NM_DEVICE_IFACE, NM_DEVICE_TYPE_WIFI, NM_IFACE, NM_PATH,
        NM_SETTINGS_CONN_IFACE, NM_SETTINGS_IFACE, NM_SETTINGS_PATH, NM_WIRELESS_IFACE,
    },
    notifications::{
        extract_hints, parse_action_pairs, NotificationCommand, NotificationState,
        CLOSE_REASON_CLOSED, CLOSE_REASON_DISMISSED,
    },
    pam::current_username,
    polkit::{
        find_helper_binary, resolve_session_id, run_helper_auth, PolkitCommand, PolkitRequest,
        PolkitState,
    },
    system::{
        read_system_backlight, BrightnessState, SystemCommand, LOGIN1_DEST, LOGIN1_MANAGER_IFACE,
        LOGIN1_MANAGER_PATH, LOGIN1_SESSION_AUTO_PATH, LOGIN1_SESSION_IFACE,
    },
    tray::{
        parse_dbusmenu_node, parse_sni_service, OpenTrayMenu, TrayCommand, TrayItem, TrayState,
    },
};

const UPOWER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(UPOWER_DEVICE_IFACE);
const MPRIS_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(MPRIS_PLAYER_IFACE);
const SNW_BUS_NAME: &str = "org.kde.StatusNotifierWatcher";
const SNW_PATH: &str = "/StatusNotifierWatcher";
const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
const SNI_IFACE_NAME: InterfaceName<'static> = InterfaceName::from_static_str_unchecked(SNI_IFACE);
const DBUSMENU_IFACE: &str = "com.canonical.dbusmenu";
const NOTIFICATIONS_IFACE: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const NM_IFACE_NAME: InterfaceName<'static> = InterfaceName::from_static_str_unchecked(NM_IFACE);
const NM_DEVICE_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_DEVICE_IFACE);
const NM_WIRELESS_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_WIRELESS_IFACE);
const NM_AP_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_AP_IFACE);
const BLUEZ_ADAPTER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(BLUEZ_ADAPTER_IFACE);

/// PolicyKit D-Bus destination service name.
pub const POLKIT_DEST: &str = "org.freedesktop.PolicyKit1";

/// PolicyKit Authority D-Bus object path.
pub const POLKIT_AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";

/// PolicyKit Authority D-Bus interface name.
pub const POLKIT_AUTHORITY_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";

/// Object path where `tema-shell` exports `org.freedesktop.PolicyKit1.AuthenticationAgent`.
pub const POLKIT_AGENT_PATH: &str = "/org/tema/PolkitAgent";

/// D-Bus error returned by the Polkit AuthenticationAgent interface.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error", impl_display = true)]
pub enum PolkitError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Cancelled(String),
    Failed(String),
}

type PendingPolkitMap = Arc<Mutex<HashMap<String, async_channel::Sender<Result<(), PolkitError>>>>>;

/// Combined snapshot of D-Bus-backed shell state published to the UI thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbusSnapshot {
    pub battery: BatteryState,
    pub media: MediaState,
    pub tray: TrayState,
    pub notifications: NotificationState,
    pub polkit: PolkitState,
    pub brightness: BrightnessState,
    pub wifi: WifiState,
    pub bluetooth: BluetoothState,
}

enum RuntimeCommand {
    Media(MediaCommand),
    Tray(TrayCommand),
    Notifications(NotificationCommand),
    Polkit(PolkitCommand),
    System(SystemCommand),
    Network(NetworkCommand),
    Bluetooth(BluetoothCommand),
    Shutdown,
}

enum LoopEvent {
    Cmd(Result<RuntimeCommand, async_channel::RecvError>),
    SniReg(Result<(String, String), async_channel::RecvError>),
    PolkitHelper(Result<(String, Result<(), String>), async_channel::RecvError>),
    Upower(Option<zbus::fdo::PropertiesChanged>),
    NameOwner(Option<zbus::fdo::NameOwnerChanged>),
    Mpris(Option<zbus::fdo::PropertiesChanged>),
}

/// Shared single-thread `zbus` async D-Bus runtime with a non-blocking `poll()` wakeup pipe.
pub struct DbusRuntime {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_read_fd: Option<OwnedFd>,
    wakeup_closed: AtomicBool,
    cmd_tx: async_channel::Sender<RuntimeCommand>,
    thread: Option<JoinHandle<()>>,
}

impl DbusRuntime {
    /// Start the background D-Bus runtime thread and wakeup pipe.
    pub fn start() -> Self {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (wakeup_read_fd, wakeup_write_fd) = match create_wakeup_pipe() {
            Ok((r, w)) => (Some(r), Some(Arc::new(w))),
            Err(err) => {
                log::warn!("failed to create dbus wakeup pipe: {err}");
                (None, None)
            }
        };
        let (cmd_tx, cmd_rx) = async_channel::unbounded();

        let snap_bg = Arc::clone(&snapshot);
        let thread = match thread::Builder::new()
            .name("tema-dbus".to_string())
            .spawn(move || {
                zbus::block_on(run_dbus_loop(snap_bg, wakeup_write_fd, cmd_rx));
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                log::warn!("failed to spawn tema-dbus thread: {err}");
                None
            }
        };

        let wakeup_closed = AtomicBool::new(thread.is_none());

        Self { snapshot, wakeup_read_fd, wakeup_closed, cmd_tx, thread }
    }

    /// Return the read end of the wakeup pipe for registration with `poll()`.
    pub fn wakeup_fd(&self) -> Option<RawFd> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Drain any pending wakeup bytes, returning `true` if at least one byte was read.
    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(fd) = self.wakeup_read_fd.as_ref() else {
            return false;
        };
        let mut buf = [0u8; 64];
        let mut drained = false;
        loop {
            let rc = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                drained = true;
                continue;
            }
            if rc == 0 {
                self.wakeup_closed.store(true, Ordering::Release);
                break;
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => break,
                _ => break,
            }
        }
        drained
    }

    /// Return a cloned snapshot of the latest battery and media state.
    pub fn snapshot(&self) -> DbusSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Queue an MPRIS transport command for the active media player.
    pub fn send_media(&self, cmd: MediaCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Media(cmd));
    }

    /// Queue a system tray / DBusMenu command for execution on the D-Bus runtime thread.
    pub fn send_tray(&self, cmd: TrayCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Tray(cmd));
    }

    /// Queue a notification action, dismissal, DND, or history command.
    pub fn send_notification(&self, cmd: NotificationCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Notifications(cmd));
    }

    /// Queue a Polkit authentication command for the active Polkit request.
    pub fn send_polkit(&self, cmd: PolkitCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Polkit(cmd));
    }

    /// Queue a system brightness or power command.
    pub fn send_system(&self, cmd: SystemCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::System(cmd));
    }

    /// Queue a NetworkManager Wi-Fi command for execution on the D-Bus runtime thread.
    pub fn send_network(&self, cmd: NetworkCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Network(cmd));
    }

    /// Queue a BlueZ Bluetooth command for execution on the D-Bus runtime thread.
    pub fn send_bluetooth(&self, cmd: BluetoothCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Bluetooth(cmd));
    }
}

impl Drop for DbusRuntime {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn create_wakeup_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn notify_wakeup(write_fd: Option<&OwnedFd>) {
    let Some(fd) = write_fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if rc >= 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

fn update_snapshot(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
    update: impl FnOnce(&mut DbusSnapshot) -> bool,
) {
    let changed = match snapshot.lock() {
        Ok(mut guard) => update(&mut guard),
        Err(poisoned) => update(&mut poisoned.into_inner()),
    };
    if changed {
        notify_wakeup(write_fd);
    }
}

async fn next_opt<S>(stream: &mut Option<S>) -> Option<S::Item>
where
    S: futures_lite::Stream + Unpin,
{
    match stream.as_mut() {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

async fn setup_upower(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
) -> Option<PropertiesChangedStream> {
    let proxy = match PropertiesProxy::builder(conn)
        .destination(UPOWER_DEST)
        .path(UPOWER_DISPLAY_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("upower properties proxy unavailable: {err}");
            return None;
        }
    };

    match proxy.get_all(UPOWER_IFACE_NAME).await {
        Ok(props) => {
            update_snapshot(snapshot, write_fd, |snap| {
                apply_upower_properties(
                    &mut snap.battery,
                    props.iter().map(|(k, v)| (k.as_str(), &**v)),
                )
            });
        }
        Err(err) => {
            log::debug!("upower DisplayDevice get_all failed: {err}");
        }
    }

    match proxy.receive_properties_changed().await {
        Ok(stream) => Some(stream),
        Err(err) => {
            log::debug!("upower receive_properties_changed failed: {err}");
            None
        }
    }
}

async fn fetch_mpris_position(conn: &Connection, bus_name: &str) -> Option<u64> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(bus_name)
        .path(MPRIS_PATH)
        .build()
        .await
        .ok()?;
    let val = proxy.get(MPRIS_IFACE_NAME, "Position").await.ok()?;
    extract_mpris_position(&val)
}

async fn refresh_mpris_position(
    conn: &Connection,
    bus_name: &str,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    if let Some(pos_us) = fetch_mpris_position(conn, bus_name).await {
        let now = Instant::now();
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap.media.player_name.as_deref() == Some(bus_name) {
                snap.media.position_us = pos_us;
                snap.media.position_sampled_at = Some(now);
                true
            } else {
                false
            }
        });
    }
}

async fn fetch_mpris_candidate(conn: &Connection, bus_name: &str) -> Option<MediaState> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(bus_name)
        .path(MPRIS_PATH)
        .build()
        .await
        .ok()?;
    let props = proxy.get_all(MPRIS_IFACE_NAME).await.ok()?;
    let mut state = MediaState {
        player_name: Some(bus_name.to_string()),
        ..MediaState::default()
    };
    apply_mpris_properties(&mut state, props.iter().map(|(k, v)| (k.as_str(), &**v)));
    if !props.contains_key("Position") {
        if let Ok(pos_val) = proxy.get(MPRIS_IFACE_NAME, "Position").await {
            if let Some(pos_us) = extract_mpris_position(&pos_val) {
                state.position_us = pos_us;
            }
        }
    }
    state.position_sampled_at = Some(Instant::now());
    Some(state)
}

fn assemble_selected_mpris_state(
    mut candidates: Vec<MediaState>,
    preferred: Option<&str>,
) -> MediaState {
    if candidates.is_empty() {
        return MediaState::default();
    }

    let mut players: Vec<MediaPlayerSummary> = candidates
        .iter()
        .map(|c| {
            let bus_name = c.player_name.clone().unwrap_or_default();
            MediaPlayerSummary {
                display_name: player_display_name(&bus_name),
                bus_name,
                status: c.status,
                title: c.title.clone(),
            }
        })
        .collect();
    players.sort_by(|a, b| {
        (a.status != PlaybackStatus::Playing, &a.display_name, &a.bus_name).cmp(&(
            b.status != PlaybackStatus::Playing,
            &b.display_name,
            &b.bus_name,
        ))
    });

    let preferred_idx = preferred.and_then(|pref| {
        candidates
            .iter()
            .position(|c| c.player_name.as_deref() == Some(pref))
    });
    let selected_idx = preferred_idx.unwrap_or_else(|| {
        let top_bus = &players[0].bus_name;
        candidates
            .iter()
            .position(|c| c.player_name.as_deref() == Some(top_bus.as_str()))
            .unwrap_or(0)
    });

    let mut state = candidates.swap_remove(selected_idx);
    state.players = players;
    state
}

async fn select_mpris_player(
    conn: &Connection,
    dbus_proxy: &DBusProxy<'_>,
    preferred: Option<&str>,
) -> (MediaState, Option<PropertiesChangedStream>) {
    let names = match dbus_proxy.list_names().await {
        Ok(names) => names,
        Err(err) => {
            log::debug!("dbus list_names failed: {err}");
            return (MediaState::default(), None);
        }
    };

    let mut candidates = Vec::new();
    for bus_name in names {
        let name = bus_name.as_str();
        if !name.starts_with(MPRIS_PREFIX) {
            continue;
        }
        if let Some(candidate) = fetch_mpris_candidate(conn, name).await {
            candidates.push(candidate);
        }
    }

    let state = assemble_selected_mpris_state(candidates, preferred);
    if state.player_name.is_none() {
        return (state, None);
    }

    let stream = match state.player_name.as_deref() {
        Some(player) => match PropertiesProxy::builder(conn)
            .destination(player)
            .path(MPRIS_PATH)
            .build()
            .await
        {
            Ok(proxy) => proxy.receive_properties_changed().await.ok(),
            Err(err) => {
                log::debug!("mpris properties proxy failed for {player}: {err}");
                None
            }
        },
        None => None,
    };

    (state, stream)
}

struct StatusNotifierWatcher {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    reg_tx: async_channel::Sender<(String, String)>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl StatusNotifierWatcher {
    async fn register_status_notifier_item(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        service: String,
    ) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let _ = self.reg_tx.try_send((sender, service));
    }

    async fn register_status_notifier_host(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        _service: String,
    ) {
        let _ = Self::status_notifier_host_registered(&emitter).await;
    }

    #[zbus(property)]
    async fn registered_status_notifier_items(&self) -> Vec<String> {
        self.snapshot
            .lock()
            .map(|s| s.tray.items.iter().map(|i| i.service.clone()).collect())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    async fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

async fn setup_status_notifier_watcher(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
) -> async_channel::Receiver<(String, String)> {
    let (reg_tx, reg_rx) = async_channel::unbounded();
    let watcher = StatusNotifierWatcher { snapshot: Arc::clone(snapshot), reg_tx };

    match conn.object_server().at(SNW_PATH, watcher).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            log::warn!("object already exported at {SNW_PATH}");
        }
        Err(err) => {
            log::warn!("failed to export {SNW_PATH}: {err}");
            return reg_rx;
        }
    }

    if let Err(err) = conn
        .request_name_with_flags(
            SNW_BUS_NAME,
            RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE,
        )
        .await
    {
        log::warn!("failed to acquire {SNW_BUS_NAME}: {err}");
    }

    reg_rx
}

struct NotificationsServer {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl NotificationsServer {
    fn get_capabilities(&self) -> Vec<String> {
        vec![
            "body".to_string(),
            "actions".to_string(),
            "icon-static".to_string(),
            "persistence".to_string(),
        ]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("tema-shell".to_string(), "tema".to_string(), "0.1.0".to_string(), "1.2".to_string())
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> u32 {
        let (urgency, resident, icon_rgba) = extract_hints(&hints, &app_icon);
        let parsed_actions = parse_action_pairs(&actions);
        let now = Instant::now();
        let mut assigned_id = 0;
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            assigned_id = snap.notifications.push_or_replace(
                replaces_id,
                app_name,
                summary,
                body,
                urgency,
                resident,
                parsed_actions,
                icon_rgba,
                expire_timeout,
                now,
            );
            true
        });
        assigned_id
    }

    async fn close_notification(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        id: u32,
    ) {
        let mut removed = false;
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            removed = snap.notifications.dismiss(id);
            removed
        });
        if removed {
            if let Err(err) = Self::notification_closed(&emitter, id, CLOSE_REASON_CLOSED).await {
                log::debug!("failed to emit NotificationClosed({id}): {err}");
            }
        }
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

async fn setup_notifications(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
) {
    let server = NotificationsServer { snapshot: Arc::clone(snapshot), wakeup_write_fd };
    if let Err(err) = conn.object_server().at(NOTIFICATIONS_PATH, server).await {
        log::warn!("failed to export {NOTIFICATIONS_PATH}: {err}");
        return;
    }
    match conn
        .request_name_with_flags(
            NOTIFICATIONS_IFACE,
            RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE,
        )
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
        Ok(reply) => {
            log::warn!("did not acquire {NOTIFICATIONS_IFACE}: {reply:?}");
        }
        Err(err) => {
            log::warn!("failed to acquire {NOTIFICATIONS_IFACE}: {err}");
        }
    }
}

struct PolkitAgent {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    pending: PendingPolkitMap,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl PolkitAgent {
    async fn begin_authentication(
        &self,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<(String, HashMap<String, zbus::OwnedVariant>)>,
    ) -> Result<(), PolkitError> {
        let _ = (icon_name, details);
        let username = resolve_identity_username(&identities);
        let request = PolkitRequest { cookie: cookie.clone(), action_id, message, username };

        let (tx, rx) = async_channel::bounded(1);
        let prev_tx = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(cookie.clone(), tx.clone())
        };
        if let Some(old_tx) = prev_tx {
            let _ = old_tx.try_send(Err(PolkitError::Cancelled(
                "Replaced by new authentication request".to_string(),
            )));
        }

        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            snap.polkit.active = Some(request);
            snap.polkit.last_error = None;
            true
        });

        let result = rx.recv().await.unwrap_or_else(|_| {
            Err(PolkitError::Cancelled("Authentication agent shutting down".to_string()))
        });

        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = guard.get(&cookie) {
                if existing.same_channel(&tx) {
                    guard.remove(&cookie);
                }
            }
        }

        result
    }

    async fn cancel_authentication(&self, cookie: String) -> Result<(), PolkitError> {
        resolve_pending_polkit(
            &self.pending,
            &self.snapshot,
            self.wakeup_write_fd.as_deref(),
            &cookie,
            Err(PolkitError::Cancelled("Cancelled by polkitd".to_string())),
        );
        Ok(())
    }
}

fn extract_unix_user_uid(
    identities: &[(String, HashMap<String, zbus::OwnedVariant>)],
) -> Option<u32> {
    identities.iter().find_map(|(kind, props)| {
        if kind == "unix-user" {
            props.get("uid").and_then(|v| u32::try_from(v).ok())
        } else {
            None
        }
    })
}

fn username_for_uid(uid: u32) -> Option<String> {
    let initial = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if initial > 0 { (initial as usize).clamp(1024, 16384) } else { 4096 };

    loop {
        let mut buf = vec![0u8; buf_len];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if !result.is_null() {
                let pwd = unsafe { pwd.assume_init() };
                if !pwd.pw_name.is_null() {
                    let name = unsafe { CStr::from_ptr(pwd.pw_name) }
                        .to_string_lossy()
                        .into_owned();
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
            }
            return None;
        }
        if rc == libc::ERANGE && buf_len < 65536 {
            buf_len *= 2;
            continue;
        }
        return None;
    }
}

fn resolve_identity_username(
    identities: &[(String, HashMap<String, zbus::OwnedVariant>)],
) -> String {
    extract_unix_user_uid(identities)
        .and_then(username_for_uid)
        .unwrap_or_else(current_username)
}

fn resolve_pending_polkit(
    pending: &PendingPolkitMap,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
    cookie: &str,
    result: Result<(), PolkitError>,
) {
    let tx = {
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(cookie)
    };
    if let Some(tx) = tx {
        let _ = tx.try_send(result);
    }
    update_snapshot(snapshot, write_fd, |snap| {
        if snap
            .polkit
            .active
            .as_ref()
            .is_some_and(|req| req.cookie == cookie)
        {
            snap.polkit.active = None;
            snap.polkit.last_error = None;
            true
        } else {
            false
        }
    });
}

fn cancel_all_pending_polkit(
    pending: &PendingPolkitMap,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
) {
    let txs: Vec<_> = {
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for tx in txs {
        let _ = tx.try_send(Err(PolkitError::Cancelled(
            "Authentication agent shutting down".to_string(),
        )));
    }
    update_snapshot(snapshot, write_fd, |snap| {
        if snap.polkit.active.is_some() || snap.polkit.last_error.is_some() {
            snap.polkit.active = None;
            snap.polkit.last_error = None;
            true
        } else {
            false
        }
    });
}

async fn setup_polkit_agent(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    pending: &PendingPolkitMap,
) -> Option<String> {
    let Some(session_id) = resolve_session_id() else {
        log::debug!("polkit agent skipped: no session ID available");
        return None;
    };

    let agent = PolkitAgent {
        snapshot: Arc::clone(snapshot),
        wakeup_write_fd,
        pending: Arc::clone(pending),
    };

    if let Err(err) = conn.object_server().at(POLKIT_AGENT_PATH, agent).await {
        log::warn!("failed to export polkit agent at {POLKIT_AGENT_PATH}: {err}");
        return None;
    }

    let subject =
        ("unix-session", HashMap::from([("session-id", zbus::Variant::from(session_id.as_str()))]));
    match conn
        .call_method(
            Some(POLKIT_DEST),
            POLKIT_AUTHORITY_PATH,
            Some(POLKIT_AUTHORITY_IFACE),
            "RegisterAuthenticationAgent",
            &(subject, "", POLKIT_AGENT_PATH),
        )
        .await
    {
        Ok(_) => {
            log::info!("registered polkit authentication agent for session {session_id}");
            Some(session_id)
        }
        Err(err) => {
            log::warn!("RegisterAuthenticationAgent failed for session {session_id}: {err}");
            let _ = conn
                .object_server()
                .remove::<PolkitAgent, _>(POLKIT_AGENT_PATH)
                .await;
            None
        }
    }
}

async fn unregister_polkit_agent(conn: &Connection, session_id: &str) {
    let subject =
        ("unix-session", HashMap::from([("session-id", zbus::Variant::from(session_id))]));
    if let Err(err) = conn
        .call_method(
            Some(POLKIT_DEST),
            POLKIT_AUTHORITY_PATH,
            Some(POLKIT_AUTHORITY_IFACE),
            "UnregisterAuthenticationAgent",
            &(subject, POLKIT_AGENT_PATH),
        )
        .await
    {
        log::debug!("UnregisterAuthenticationAgent failed for session {session_id}: {err}");
    }
    let _ = conn
        .object_server()
        .remove::<PolkitAgent, _>(POLKIT_AGENT_PATH)
        .await;
}

async fn run_dbus_loop(
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd_rx: async_channel::Receiver<RuntimeCommand>,
) {
    let system_conn = match Connection::system().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("system D-Bus unavailable: {err}");
            None
        }
    };
    let session_conn = match Connection::session().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("session D-Bus unavailable: {err}");
            None
        }
    };

    if let Some(conn) = session_conn.as_ref() {
        setup_notifications(conn, &snapshot, wakeup_write_fd.clone()).await;
    }

    let polkit_pending: PendingPolkitMap = Arc::new(Mutex::new(HashMap::new()));
    let (polkit_helper_tx, polkit_helper_rx) =
        async_channel::unbounded::<(String, Result<(), String>)>();

    let polkit_session_id = match system_conn.as_ref() {
        Some(conn) => {
            setup_polkit_agent(conn, &snapshot, wakeup_write_fd.clone(), &polkit_pending).await
        }
        None => None,
    };

    let mut upower_stream = match system_conn.as_ref() {
        Some(conn) => setup_upower(conn, &snapshot, wakeup_write_fd.as_deref()).await,
        None => None,
    };

    let dbus_proxy = match session_conn.as_ref() {
        Some(conn) => DBusProxy::new(conn).await.ok(),
        None => None,
    };
    let mut name_owner_stream: Option<NameOwnerChangedStream> = match dbus_proxy.as_ref() {
        Some(proxy) => proxy.receive_name_owner_changed().await.ok(),
        None => None,
    };

    let sni_reg_rx = match session_conn.as_ref() {
        Some(conn) => setup_status_notifier_watcher(conn, &snapshot).await,
        None => async_channel::unbounded().1,
    };
    let mut tray_owner_senders: HashMap<(String, String), String> = HashMap::new();

    let mut preferred_player: Option<String> = None;
    let mut mpris_stream: Option<PropertiesChangedStream> =
        match (session_conn.as_ref(), dbus_proxy.as_ref()) {
            (Some(conn), Some(proxy)) => {
                let (initial_media, stream) =
                    select_mpris_player(conn, proxy, preferred_player.as_deref()).await;
                update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                    if snap.media != initial_media {
                        snap.media = initial_media;
                        true
                    } else {
                        false
                    }
                });
                stream
            }
            _ => None,
        };

    refresh_brightness(&snapshot, wakeup_write_fd.as_deref());
    refresh_wifi(system_conn.as_ref(), &snapshot, wakeup_write_fd.as_deref()).await;
    refresh_bluetooth(system_conn.as_ref(), &snapshot, wakeup_write_fd.as_deref()).await;

    'main: loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                RuntimeCommand::Shutdown => break 'main,
                RuntimeCommand::Media(media_cmd) => {
                    handle_media_command(
                        session_conn.as_ref(),
                        dbus_proxy.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        &mut preferred_player,
                        &mut mpris_stream,
                        media_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Tray(tray_cmd) => {
                    handle_tray_command(
                        session_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        tray_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Notifications(notif_cmd) => {
                    handle_notification_command(
                        session_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        notif_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Polkit(mut polkit_cmd) => {
                    handle_polkit_command(
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        &polkit_pending,
                        &polkit_helper_tx,
                        &mut polkit_cmd,
                    );
                }
                RuntimeCommand::System(sys_cmd) => {
                    handle_system_command(
                        system_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        sys_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Network(net_cmd) => {
                    handle_network_command(
                        system_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        net_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Bluetooth(bt_cmd) => {
                    handle_bluetooth_command(
                        system_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        bt_cmd,
                    )
                    .await;
                }
            }
        }
        while let Ok((sender, service)) = sni_reg_rx.try_recv() {
            if let Some(conn) = session_conn.as_ref() {
                handle_sni_registration(
                    conn,
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut tray_owner_senders,
                    sender,
                    service,
                )
                .await;
            }
        }

        while let Ok((cookie, res)) = polkit_helper_rx.try_recv() {
            handle_polkit_helper_result(
                &polkit_pending,
                &snapshot,
                wakeup_write_fd.as_deref(),
                cookie,
                res,
            );
        }

        let event = future::or(
            async { LoopEvent::Cmd(cmd_rx.recv().await) },
            future::or(
                async { LoopEvent::SniReg(sni_reg_rx.recv().await) },
                future::or(
                    async { LoopEvent::PolkitHelper(polkit_helper_rx.recv().await) },
                    future::or(
                        async { LoopEvent::Upower(next_opt(&mut upower_stream).await) },
                        future::or(
                            async { LoopEvent::NameOwner(next_opt(&mut name_owner_stream).await) },
                            async { LoopEvent::Mpris(next_opt(&mut mpris_stream).await) },
                        ),
                    ),
                ),
            ),
        )
        .await;

        match event {
            LoopEvent::Cmd(Ok(RuntimeCommand::Shutdown)) | LoopEvent::Cmd(Err(_)) => break 'main,
            LoopEvent::Cmd(Ok(RuntimeCommand::Media(media_cmd))) => {
                handle_media_command(
                    session_conn.as_ref(),
                    dbus_proxy.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut preferred_player,
                    &mut mpris_stream,
                    media_cmd,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Tray(tray_cmd))) => {
                handle_tray_command(
                    session_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    tray_cmd,
                )
                .await;
            }
            LoopEvent::SniReg(Ok((sender, service))) => {
                if let Some(conn) = session_conn.as_ref() {
                    handle_sni_registration(
                        conn,
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        &mut tray_owner_senders,
                        sender,
                        service,
                    )
                    .await;
                }
            }
            LoopEvent::SniReg(Err(_)) => {}
            LoopEvent::Cmd(Ok(RuntimeCommand::Notifications(notif_cmd))) => {
                handle_notification_command(
                    session_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    notif_cmd,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Polkit(mut polkit_cmd))) => {
                handle_polkit_command(
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &polkit_pending,
                    &polkit_helper_tx,
                    &mut polkit_cmd,
                );
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::System(sys_cmd))) => {
                handle_system_command(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    sys_cmd,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Network(net_cmd))) => {
                handle_network_command(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    net_cmd,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Bluetooth(bt_cmd))) => {
                handle_bluetooth_command(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    bt_cmd,
                )
                .await;
            }
            LoopEvent::PolkitHelper(Ok((cookie, res))) => {
                handle_polkit_helper_result(
                    &polkit_pending,
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    cookie,
                    res,
                );
            }
            LoopEvent::PolkitHelper(Err(_)) => {}
            LoopEvent::Upower(None) => {
                upower_stream = None;
            }
            LoopEvent::Upower(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.interface_name == UPOWER_IFACE_NAME {
                        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                            apply_upower_properties(
                                &mut snap.battery,
                                args.changed_properties.iter().map(|(k, v)| (*k, v)),
                            )
                        });
                    }
                }
            }
            LoopEvent::NameOwner(None) => {
                name_owner_stream = None;
            }
            LoopEvent::NameOwner(Some(signal)) => {
                if let (Some(conn), Some(proxy), Ok(args)) =
                    (session_conn.as_ref(), dbus_proxy.as_ref(), signal.args())
                {
                    let name = args.name().as_str();
                    if name.starts_with(MPRIS_PREFIX) {
                        if args.new_owner().is_none() && preferred_player.as_deref() == Some(name) {
                            preferred_player = None;
                        }
                        let (new_media, new_stream) =
                            select_mpris_player(conn, proxy, preferred_player.as_deref()).await;
                        mpris_stream = new_stream;
                        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                            if snap.media != new_media {
                                snap.media = new_media;
                                true
                            } else {
                                false
                            }
                        });
                    }

                    if args.new_owner().is_none() {
                        remove_vanished_tray_items(
                            conn,
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &mut tray_owner_senders,
                            name,
                        )
                        .await;
                    }
                }
            }
            LoopEvent::Mpris(None) => {
                mpris_stream = None;
            }
            LoopEvent::Mpris(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.interface_name == MPRIS_IFACE_NAME {
                        let metadata_changed = args.changed_properties.contains_key("Metadata");
                        let position_in_signal = args.changed_properties.contains_key("Position");
                        let mut active_player_for_pos: Option<String> = None;

                        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                            let now = Instant::now();
                            let old_status = snap.media.status;
                            let old_title = snap.media.title.clone();
                            let old_interp_pos = snap.media.interpolated_position_us(now);

                            let mut changed = apply_mpris_properties(
                                &mut snap.media,
                                args.changed_properties.iter().map(|(k, v)| (*k, v)),
                            );

                            if !position_in_signal
                                && !metadata_changed
                                && snap.media.status != old_status
                            {
                                if old_status == PlaybackStatus::Playing
                                    && snap.media.status == PlaybackStatus::Paused
                                {
                                    snap.media.position_us = old_interp_pos;
                                    snap.media.position_sampled_at = Some(now);
                                    changed = true;
                                } else if snap.media.status == PlaybackStatus::Playing {
                                    snap.media.position_sampled_at = Some(now);
                                    changed = true;
                                }
                            }

                            if snap.media.status != old_status || snap.media.title != old_title {
                                if let Some(active_name) = snap.media.player_name.as_deref() {
                                    if let Some(entry) = snap
                                        .media
                                        .players
                                        .iter_mut()
                                        .find(|p| p.bus_name == active_name)
                                    {
                                        entry.status = snap.media.status;
                                        entry.title = snap.media.title.clone();
                                        changed = true;
                                    }
                                }
                            }

                            let transitioned = snap.media.status != old_status
                                && matches!(
                                    snap.media.status,
                                    PlaybackStatus::Playing | PlaybackStatus::Paused
                                );
                            if !position_in_signal && (transitioned || metadata_changed) {
                                active_player_for_pos = snap.media.player_name.clone();
                            }

                            changed
                        });

                        if let (Some(conn), Some(player)) =
                            (session_conn.as_ref(), active_player_for_pos.as_deref())
                        {
                            refresh_mpris_position(
                                conn,
                                player,
                                &snapshot,
                                wakeup_write_fd.as_deref(),
                            )
                            .await;
                        }
                    }
                }
            }
        }
    }

    cancel_all_pending_polkit(&polkit_pending, &snapshot, wakeup_write_fd.as_deref());
    if let (Some(conn), Some(session_id)) = (system_conn.as_ref(), polkit_session_id.as_deref()) {
        unregister_polkit_agent(conn, session_id).await;
    }
}

fn handle_polkit_command(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    pending: &PendingPolkitMap,
    helper_tx: &async_channel::Sender<(String, Result<(), String>)>,
    cmd: &mut PolkitCommand,
) {
    match cmd {
        PolkitCommand::Cancel { cookie } => {
            resolve_pending_polkit(
                pending,
                snapshot,
                wakeup_write_fd,
                cookie,
                Err(PolkitError::Cancelled("Authentication cancelled".to_string())),
            );
        }
        PolkitCommand::Submit { cookie, password } => {
            let pw = std::mem::take(password);
            let active_username = snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .polkit
                .active
                .as_ref()
                .filter(|req| req.cookie == *cookie)
                .map(|req| req.username.clone());
            let Some(username) = active_username else {
                *password = pw;
                return;
            };

            let Some(helper) = find_helper_binary() else {
                *password = pw;
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    if snap
                        .polkit
                        .active
                        .as_ref()
                        .is_some_and(|req| req.cookie == *cookie)
                    {
                        snap.polkit.last_error =
                            Some("polkit-agent-helper-1 not found".to_string());
                        snap.polkit.error_seq = snap.polkit.error_seq.wrapping_add(1);
                        true
                    } else {
                        false
                    }
                });
                return;
            };

            let cookie_owned = cookie.clone();
            let tx = helper_tx.clone();
            if let Err(err) = thread::Builder::new()
                .name("tema-polkit-helper".to_string())
                .spawn(move || {
                    let result = run_helper_auth(&helper, &username, &cookie_owned, pw);
                    let _ = tx.try_send((cookie_owned, result));
                })
            {
                log::warn!("failed to spawn polkit helper thread: {err}");
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    if snap
                        .polkit
                        .active
                        .as_ref()
                        .is_some_and(|req| req.cookie == *cookie)
                    {
                        snap.polkit.last_error =
                            Some(format!("failed to start polkit helper: {err}"));
                        snap.polkit.error_seq = snap.polkit.error_seq.wrapping_add(1);
                        true
                    } else {
                        false
                    }
                });
            }
        }
    }
}

fn handle_polkit_helper_result(
    pending: &PendingPolkitMap,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cookie: String,
    res: Result<(), String>,
) {
    match res {
        Ok(()) => {
            resolve_pending_polkit(pending, snapshot, wakeup_write_fd, &cookie, Ok(()));
        }
        Err(msg) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap
                    .polkit
                    .active
                    .as_ref()
                    .is_some_and(|req| req.cookie == cookie)
                {
                    snap.polkit.last_error = Some(msg);
                    snap.polkit.error_seq = snap.polkit.error_seq.wrapping_add(1);
                    true
                } else {
                    false
                }
            });
        }
    }
}

async fn notifications_iface_ref(
    session_conn: Option<&Connection>,
) -> Option<InterfaceRef<NotificationsServer>> {
    let conn = session_conn?;
    match conn
        .object_server()
        .interface::<_, NotificationsServer>(NOTIFICATIONS_PATH)
        .await
    {
        Ok(iface_ref) => Some(iface_ref),
        Err(err) => {
            log::debug!("notifications interface lookup failed: {err}");
            None
        }
    }
}

async fn emit_notification_closed(session_conn: Option<&Connection>, id: u32, reason: u32) {
    let Some(iface_ref) = notifications_iface_ref(session_conn).await else {
        return;
    };
    if let Err(err) =
        NotificationsServer::notification_closed(iface_ref.signal_emitter(), id, reason).await
    {
        log::debug!("failed to emit NotificationClosed({id}, {reason}): {err}");
    }
}

async fn emit_action_invoked(session_conn: Option<&Connection>, id: u32, action_key: &str) {
    let Some(iface_ref) = notifications_iface_ref(session_conn).await else {
        return;
    };
    if let Err(err) =
        NotificationsServer::action_invoked(iface_ref.signal_emitter(), id, action_key).await
    {
        log::debug!("failed to emit ActionInvoked({id}, {action_key}): {err}");
    }
}

async fn handle_notification_command(
    session_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: NotificationCommand,
) {
    match cmd {
        NotificationCommand::Dismiss { id, reason } => {
            let mut removed = false;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                removed = snap.notifications.dismiss(id);
                removed
            });
            if removed {
                emit_notification_closed(session_conn, id, reason).await;
            }
        }
        NotificationCommand::InvokeAction { id, action_key } => {
            let mut matched = false;
            let mut should_dismiss = false;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if let Some(notif) = snap.notifications.active.iter().find(|n| n.id == id) {
                    matched = true;
                    should_dismiss = !notif.resident;
                }
                if should_dismiss {
                    snap.notifications.dismiss(id)
                } else {
                    false
                }
            });
            if matched {
                emit_action_invoked(session_conn, id, &action_key).await;
            }
            if should_dismiss {
                emit_notification_closed(session_conn, id, CLOSE_REASON_DISMISSED).await;
            }
        }
        NotificationCommand::SetDnd(dnd) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.notifications.dnd == dnd {
                    false
                } else {
                    snap.notifications.dnd = dnd;
                    true
                }
            });
        }
        NotificationCommand::ToggleDnd => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.notifications.dnd = !snap.notifications.dnd;
                true
            });
        }
        NotificationCommand::ClearHistory => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.notifications.history.is_empty() {
                    false
                } else {
                    snap.notifications.history.clear();
                    true
                }
            });
        }
    }
}

fn unwrap_variant<'a, 'b>(mut v: &'a Variant<'b>) -> &'a Variant<'b> {
    while let Variant::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn extract_str(v: &Variant<'_>) -> Option<String> {
    match unwrap_variant(v) {
        Variant::Str(s) => Some(s.as_str().to_string()),
        Variant::ObjectPath(p) => Some(p.as_str().to_string()),
        _ => None,
    }
}

fn extract_bytes(v: &Variant<'_>) -> Option<Vec<u8>> {
    let inner = unwrap_variant(v);
    if let Ok(owned) = inner.try_to_owned() {
        if let Ok(bytes) = Vec::<u8>::try_from(owned) {
            return Some(bytes);
        }
    }
    if let Variant::Array(arr) = inner {
        let mut out = Vec::with_capacity(arr.len());
        for elem in arr.iter() {
            if let Ok(b) = u8::try_from(elem) {
                out.push(b);
            } else {
                return None;
            }
        }
        return Some(out);
    }
    None
}

fn pick_best_icon_pixmap(entries: &[(i32, i32, Vec<u8>)]) -> Option<(u32, u32, Vec<u8>)> {
    let mut candidates: Vec<&(i32, i32, Vec<u8>)> = entries
        .iter()
        .filter(|(w, h, _)| *w > 0 && *h > 0)
        .collect();
    candidates.sort_by_key(|(w, h, _)| {
        let size = (*w).max(*h) as u32;
        (size.abs_diff(24), std::cmp::Reverse(size))
    });
    for (w, h, bytes) in candidates {
        if let Some(decoded) = icons::decode_argb32_pixmap(*w, *h, bytes) {
            return Some((decoded.width, decoded.height, decoded.rgba));
        }
    }
    None
}

async fn fetch_sni_item(conn: &Connection, bus_name: &str, object_path: &str) -> Option<TrayItem> {
    let proxy = match PropertiesProxy::builder(conn)
        .destination(bus_name)
        .path(object_path)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("sni properties proxy failed for {bus_name}{object_path}: {err}");
            return None;
        }
    };

    let props = match proxy.get_all(SNI_IFACE_NAME).await {
        Ok(p) => p,
        Err(err) => {
            log::debug!("sni get_all failed for {bus_name}{object_path}: {err}");
            return None;
        }
    };

    let id = props
        .get("Id")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let title = props
        .get("Title")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let icon_name = props
        .get("IconName")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let icon_theme_path = props
        .get("IconThemePath")
        .and_then(|v| extract_str(v))
        .filter(|s| !s.is_empty());
    let menu_path = props
        .get("Menu")
        .and_then(|v| extract_str(v))
        .filter(|s| !s.is_empty());
    let passive = props
        .get("Status")
        .and_then(|v| extract_str(v))
        .is_some_and(|s| s.eq_ignore_ascii_case("passive"));

    let pixmap_entries: Vec<(i32, i32, Vec<u8>)> = props
        .get("IconPixmap")
        .and_then(|v| unwrap_variant(v).try_to_owned().ok())
        .and_then(|ov| Vec::<(i32, i32, Vec<u8>)>::try_from(ov).ok())
        .unwrap_or_default();

    let icon_pixmap = pick_best_icon_pixmap(&pixmap_entries).or_else(|| {
        if icon_name.is_empty() {
            None
        } else {
            icons::load_icon(&icon_name, 24, icon_theme_path.as_deref().map(Path::new))
                .map(|d| (d.width, d.height, d.rgba))
        }
    });

    Some(TrayItem {
        service: format!("{bus_name}{object_path}"),
        bus_name: bus_name.to_string(),
        object_path: object_path.to_string(),
        id,
        title,
        icon_name,
        icon_theme_path,
        icon_pixmap,
        menu_path,
        passive,
    })
}

async fn handle_sni_registration(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    owner_senders: &mut HashMap<(String, String), String>,
    sender: String,
    service: String,
) {
    let (bus_name, object_path) = parse_sni_service(&service, &sender);
    if bus_name.is_empty() {
        return;
    }

    let Some(item) = fetch_sni_item(conn, &bus_name, &object_path).await else {
        return;
    };

    if !sender.is_empty() {
        owner_senders.insert((bus_name.clone(), object_path.clone()), sender);
    }

    let service_id = item.service.clone();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if let Some(existing) = snap
            .tray
            .items
            .iter_mut()
            .find(|i| i.bus_name == bus_name && i.object_path == object_path)
        {
            if *existing != item {
                *existing = item;
                true
            } else {
                false
            }
        } else {
            snap.tray.items.push(item);
            true
        }
    });

    if let Ok(iface) = conn
        .object_server()
        .interface::<_, StatusNotifierWatcher>(SNW_PATH)
        .await
    {
        let _ = StatusNotifierWatcher::status_notifier_item_registered(
            iface.signal_emitter(),
            &service_id,
        )
        .await;
    }
}

async fn remove_vanished_tray_items(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    owner_senders: &mut HashMap<(String, String), String>,
    vanished_name: &str,
) {
    let mut removed_services = Vec::new();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let mut changed = false;
        snap.tray.items.retain(|item| {
            let matches_bus = item.bus_name == vanished_name;
            let matches_sender = owner_senders
                .get(&(item.bus_name.clone(), item.object_path.clone()))
                .is_some_and(|s| s == vanished_name);
            if matches_bus || matches_sender {
                removed_services.push(item.service.clone());
                changed = true;
                false
            } else {
                true
            }
        });
        if snap
            .tray
            .open_menu
            .as_ref()
            .is_some_and(|m| m.bus_name == vanished_name)
        {
            snap.tray.open_menu = None;
            changed = true;
        }
        changed
    });

    owner_senders.retain(|(bus, _), sender| bus != vanished_name && sender != vanished_name);

    if !removed_services.is_empty() {
        if let Ok(iface) = conn
            .object_server()
            .interface::<_, StatusNotifierWatcher>(SNW_PATH)
            .await
        {
            for service_id in &removed_services {
                let _ = StatusNotifierWatcher::status_notifier_item_unregistered(
                    iface.signal_emitter(),
                    service_id,
                )
                .await;
            }
        }
    }
}

async fn handle_tray_command(
    session_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: TrayCommand,
) {
    match cmd {
        TrayCommand::CloseMenu => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| snap.tray.open_menu.take().is_some());
        }
        TrayCommand::Activate { bus_name, object_path, x, y } => {
            let Some(conn) = session_conn else {
                return;
            };
            if let Err(err) = conn
                .call_method(
                    Some(bus_name.as_str()),
                    object_path.as_str(),
                    Some(SNI_IFACE),
                    "Activate",
                    &(x, y),
                )
                .await
            {
                log::debug!("sni Activate on {bus_name}{object_path} failed: {err}");
            }
        }
        TrayCommand::OpenMenu { bus_name, menu_path } => {
            let Some(conn) = session_conn else {
                return;
            };
            if let Err(err) = conn
                .call_method(
                    Some(bus_name.as_str()),
                    menu_path.as_str(),
                    Some(DBUSMENU_IFACE),
                    "AboutToShow",
                    &(0i32,),
                )
                .await
            {
                log::debug!("dbusmenu AboutToShow on {bus_name}{menu_path} failed: {err}");
            }

            let reply = match conn
                .call_method(
                    Some(bus_name.as_str()),
                    menu_path.as_str(),
                    Some(DBUSMENU_IFACE),
                    "GetLayout",
                    &(0i32, -1i32, Vec::<&str>::new()),
                )
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    log::debug!("dbusmenu GetLayout on {bus_name}{menu_path} failed: {err}");
                    return;
                }
            };

            let (revision, (root_id, root_props, root_children)): (
                u32,
                (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>),
            ) = match reply.body().deserialize() {
                Ok(parsed) => parsed,
                Err(err) => {
                    log::debug!("dbusmenu GetLayout deserialize failed: {err}");
                    return;
                }
            };

            let root = parse_dbusmenu_node(root_id, &root_props, &root_children);
            let menu = OpenTrayMenu { bus_name, menu_path, revision, items: root.children };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.tray.open_menu.as_ref() != Some(&menu) {
                    snap.tray.open_menu = Some(menu);
                    true
                } else {
                    false
                }
            });
        }
        TrayCommand::ClickMenuItem { bus_name, menu_path, id } => {
            if let Some(conn) = session_conn {
                if let Err(err) = conn
                    .call_method(
                        Some(bus_name.as_str()),
                        menu_path.as_str(),
                        Some(DBUSMENU_IFACE),
                        "Event",
                        &(id, "clicked", Variant::from(""), 0u32),
                    )
                    .await
                {
                    log::debug!("dbusmenu Event on {bus_name}{menu_path} id={id} failed: {err}");
                }
            }
            update_snapshot(snapshot, wakeup_write_fd, |snap| snap.tray.open_menu.take().is_some());
        }
    }
}

async fn handle_media_command(
    session_conn: Option<&Connection>,
    dbus_proxy: Option<&DBusProxy<'_>>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    preferred_player: &mut Option<String>,
    mpris_stream: &mut Option<PropertiesChangedStream>,
    cmd: MediaCommand,
) {
    let Some(conn) = session_conn else {
        return;
    };

    if let MediaCommand::SelectPlayer(bus_name) = cmd {
        *preferred_player = Some(bus_name);
        if let Some(proxy) = dbus_proxy {
            let (new_media, new_stream) =
                select_mpris_player(conn, proxy, preferred_player.as_deref()).await;
            if new_media.player_name.as_deref() != preferred_player.as_deref() {
                *preferred_player = None;
            }
            *mpris_stream = new_stream;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.media != new_media {
                    snap.media = new_media;
                    true
                } else {
                    false
                }
            });
        }
        return;
    }

    let (player_name, track_id, interp_pos_us, length_us) = {
        let guard = snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            guard.media.player_name.clone(),
            guard.media.track_id.clone(),
            guard.media.interpolated_position_us(Instant::now()),
            guard.media.length_us,
        )
    };
    let Some(player) = player_name else {
        return;
    };

    match cmd {
        MediaCommand::PlayPause | MediaCommand::Next | MediaCommand::Previous => {
            if let Some(method) = cmd.dbus_method() {
                if let Err(err) = conn
                    .call_method(
                        Some(player.as_str()),
                        MPRIS_PATH,
                        Some(MPRIS_PLAYER_IFACE),
                        method,
                        &(),
                    )
                    .await
                {
                    log::debug!("mpris {method} on {player} failed: {err}");
                } else {
                    refresh_mpris_position(conn, &player, snapshot, wakeup_write_fd).await;
                }
            }
        }
        MediaCommand::SetPosition(pos_us) => {
            let clamped_pos_us = match length_us {
                Some(len) => pos_us.min(len),
                None => pos_us,
            };
            let pos_i64 = i64::try_from(clamped_pos_us).unwrap_or(i64::MAX);
            let sent = if let Some(obj_path) = track_id
                .as_deref()
                .and_then(|p| ObjectPath::try_from(p).ok())
            {
                conn.call_method(
                    Some(player.as_str()),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "SetPosition",
                    &(obj_path, pos_i64),
                )
                .await
                .map_err(|err| log::debug!("mpris SetPosition on {player} failed: {err}"))
                .is_ok()
            } else {
                let cur_i64 = i64::try_from(interp_pos_us).unwrap_or(i64::MAX);
                let delta = pos_i64.saturating_sub(cur_i64);
                conn.call_method(
                    Some(player.as_str()),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "Seek",
                    &(delta,),
                )
                .await
                .map_err(|err| log::debug!("mpris Seek on {player} failed: {err}"))
                .is_ok()
            };
            if sent {
                let now = Instant::now();
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    if snap.media.player_name.as_deref() == Some(player.as_str()) {
                        snap.media.position_us = clamped_pos_us;
                        snap.media.position_sampled_at = Some(now);
                        true
                    } else {
                        false
                    }
                });
            }
        }
        MediaCommand::RefreshPosition => {
            refresh_mpris_position(conn, &player, snapshot, wakeup_write_fd).await;
        }
        MediaCommand::SelectPlayer(_) => {}
    }
}

fn refresh_brightness(snapshot: &Arc<Mutex<DbusSnapshot>>, wakeup_write_fd: Option<&OwnedFd>) {
    let next = read_system_backlight();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.brightness != next {
            snap.brightness = next;
            true
        } else {
            false
        }
    });
}

async fn handle_system_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: SystemCommand,
) {
    match cmd {
        SystemCommand::RefreshBrightness => {
            refresh_brightness(snapshot, wakeup_write_fd);
        }
        SystemCommand::SetBrightnessPct(pct) => {
            let current_brightness = snapshot
                .lock()
                .map(|s| s.brightness.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().brightness.clone());
            let Some(device) = current_brightness.device.as_deref() else {
                return;
            };
            let value = current_brightness.value_for_percent(pct);
            if let Some(conn) = system_conn {
                if let Err(err) = conn
                    .call_method(
                        Some(LOGIN1_DEST),
                        LOGIN1_SESSION_AUTO_PATH,
                        Some(LOGIN1_SESSION_IFACE),
                        "SetBrightness",
                        &("backlight", device, value),
                    )
                    .await
                {
                    log::warn!("login1 SetBrightness({device}, {value}) failed: {err}");
                }
            } else {
                log::warn!("login1 SetBrightness skipped: system D-Bus unavailable");
            }
            refresh_brightness(snapshot, wakeup_write_fd);
        }
        SystemCommand::Power(action) => {
            let Some(method) = action.login1_method() else {
                return;
            };
            let Some(conn) = system_conn else {
                log::warn!("login1 {method} skipped: system D-Bus unavailable");
                return;
            };
            if let Err(err) = conn
                .call_method(
                    Some(LOGIN1_DEST),
                    LOGIN1_MANAGER_PATH,
                    Some(LOGIN1_MANAGER_IFACE),
                    method,
                    &(false,),
                )
                .await
            {
                log::warn!("login1 Manager.{method}(false) failed: {err}");
            }
        }
    }
}

async fn fetch_wifi_state(conn: &Connection) -> WifiState {
    let nm_props = match PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(NM_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("networkmanager properties proxy unavailable: {err}");
            return WifiState::default();
        }
    };

    let enabled = match nm_props.get(NM_IFACE_NAME, "WirelessEnabled").await {
        Ok(val) => bool::try_from(&*val).unwrap_or(false),
        Err(err) => {
            log::debug!("networkmanager WirelessEnabled unavailable: {err}");
            return WifiState::default();
        }
    };

    let devices_reply = match conn
        .call_method(Some(NM_DEST), NM_PATH, Some(NM_IFACE), "GetDevices", &())
        .await
    {
        Ok(r) => r,
        Err(err) => {
            log::debug!("networkmanager GetDevices failed: {err}");
            return WifiState::default();
        }
    };

    let device_paths: Vec<OwnedObjectPath> = match devices_reply.body().deserialize() {
        Ok(paths) => paths,
        Err(err) => {
            log::debug!("networkmanager GetDevices deserialize failed: {err}");
            return WifiState::default();
        }
    };

    let mut wifi_device_path: Option<OwnedObjectPath> = None;
    for dev_path in device_paths {
        let Ok(dev_props) = PropertiesProxy::builder(conn)
            .destination(NM_DEST)
            .path(dev_path.as_str())
            .build()
            .await
        else {
            continue;
        };
        let Ok(dev_type) = dev_props.get(NM_DEVICE_IFACE_NAME, "DeviceType").await else {
            continue;
        };
        if u32::try_from(&*dev_type).ok() == Some(NM_DEVICE_TYPE_WIFI) {
            wifi_device_path = Some(dev_path);
            break;
        }
    }

    let Some(dev_path) = wifi_device_path else {
        return WifiState::default();
    };

    if !enabled {
        return WifiState {
            available: true,
            enabled: false,
            device_path: Some(dev_path.to_string()),
            active_ssid: None,
            access_points: Vec::new(),
        };
    }

    let active_ap_path = match PropertiesProxy::builder(conn)
        .destination(NM_DEST)
        .path(dev_path.as_str())
        .build()
        .await
    {
        Ok(wireless_props) => wireless_props
            .get(NM_WIRELESS_IFACE_NAME, "ActiveAccessPoint")
            .await
            .ok()
            .and_then(|v| extract_str(&v))
            .filter(|p| !p.is_empty() && p != "/"),
        Err(_) => None,
    };

    let ap_paths: Vec<OwnedObjectPath> = match conn
        .call_method(
            Some(NM_DEST),
            dev_path.as_str(),
            Some(NM_WIRELESS_IFACE),
            "GetAllAccessPoints",
            &(),
        )
        .await
    {
        Ok(reply) => reply.body().deserialize().unwrap_or_default(),
        Err(err) => {
            log::debug!("networkmanager GetAllAccessPoints failed: {err}");
            Vec::new()
        }
    };

    let mut raw_aps = Vec::with_capacity(ap_paths.len());
    let mut active_ssid: Option<String> = None;

    for ap_path in ap_paths {
        let Ok(ap_props_proxy) = PropertiesProxy::builder(conn)
            .destination(NM_DEST)
            .path(ap_path.as_str())
            .build()
            .await
        else {
            continue;
        };
        let Ok(props) = ap_props_proxy.get_all(NM_AP_IFACE_NAME).await else {
            continue;
        };
        let Some(raw_ssid) = props.get("Ssid").and_then(|v| extract_bytes(v)) else {
            continue;
        };
        let Some(ssid) = decode_ssid(&raw_ssid) else {
            continue;
        };
        let strength = props
            .get("Strength")
            .and_then(|v| u8::try_from(&**v).ok())
            .unwrap_or(0)
            .min(100);
        let flags = props
            .get("Flags")
            .and_then(|v| u32::try_from(&**v).ok())
            .unwrap_or(0);
        let wpa_flags = props
            .get("WpaFlags")
            .and_then(|v| u32::try_from(&**v).ok())
            .unwrap_or(0);
        let rsn_flags = props
            .get("RsnFlags")
            .and_then(|v| u32::try_from(&**v).ok())
            .unwrap_or(0);
        let secured = ap_is_secured(flags, wpa_flags, rsn_flags);
        let active = active_ap_path.as_deref() == Some(ap_path.as_str());
        if active && active_ssid.is_none() {
            active_ssid = Some(ssid.clone());
        }
        raw_aps.push(WifiAccessPoint { ssid, strength, secured, active });
    }

    WifiState {
        available: true,
        enabled: true,
        device_path: Some(dev_path.to_string()),
        active_ssid,
        access_points: dedup_and_sort_aps(raw_aps),
    }
}

async fn refresh_wifi(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = match system_conn {
        Some(conn) => fetch_wifi_state(conn).await,
        None => WifiState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.wifi != next {
            snap.wifi = next;
            true
        } else {
            false
        }
    });
}

async fn handle_network_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: NetworkCommand,
) {
    match cmd {
        NetworkCommand::Refresh => {}
        NetworkCommand::SetWifiEnabled(enabled) => {
            if let Some(conn) = system_conn {
                match PropertiesProxy::builder(conn)
                    .destination(NM_DEST)
                    .path(NM_PATH)
                    .build()
                    .await
                {
                    Ok(proxy) => {
                        if let Err(err) = proxy
                            .set(NM_IFACE_NAME, "WirelessEnabled", &Variant::from(enabled))
                            .await
                        {
                            log::warn!(
                                "networkmanager set WirelessEnabled={enabled} failed: {err}"
                            );
                        }
                    }
                    Err(err) => {
                        log::warn!("networkmanager properties proxy failed: {err}");
                    }
                }
            }
        }
        NetworkCommand::Scan => {
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path)) = (system_conn, device_path.as_deref()) {
                let options: HashMap<&str, Variant<'_>> = HashMap::new();
                if let Err(err) = conn
                    .call_method(
                        Some(NM_DEST),
                        dev_path,
                        Some(NM_WIRELESS_IFACE),
                        "RequestScan",
                        &(&options,),
                    )
                    .await
                {
                    log::debug!("networkmanager RequestScan on {dev_path} failed: {err}");
                }
            }
        }
        NetworkCommand::ConnectSsid(ssid) => {
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path_str)) = (system_conn, device_path.as_deref()) {
                match ObjectPath::try_from(dev_path_str) {
                    Ok(dev_path) => {
                        let list_reply = conn
                            .call_method(
                                Some(NM_DEST),
                                NM_SETTINGS_PATH,
                                Some(NM_SETTINGS_IFACE),
                                "ListConnections",
                                &(),
                            )
                            .await;
                        let conn_paths: Vec<OwnedObjectPath> = match list_reply {
                            Ok(r) => r.body().deserialize().unwrap_or_default(),
                            Err(err) => {
                                log::warn!("networkmanager ListConnections failed: {err}");
                                Vec::new()
                            }
                        };

                        let mut matched_conn: Option<OwnedObjectPath> = None;
                        for conn_path in conn_paths {
                            let Ok(reply) = conn
                                .call_method(
                                    Some(NM_DEST),
                                    conn_path.as_str(),
                                    Some(NM_SETTINGS_CONN_IFACE),
                                    "GetSettings",
                                    &(),
                                )
                                .await
                            else {
                                continue;
                            };
                            let Ok(settings) = reply
                                .body()
                                .deserialize::<HashMap<String, HashMap<String, OwnedVariant>>>()
                            else {
                                continue;
                            };
                            let is_match = settings
                                .get("802-11-wireless")
                                .and_then(|wireless| wireless.get("ssid"))
                                .and_then(|v| extract_bytes(v))
                                .is_some_and(|bytes| bytes == ssid.as_bytes());
                            if is_match {
                                matched_conn = Some(conn_path);
                                break;
                            }
                        }

                        if let Some(conn_path) = matched_conn {
                            if let Err(err) = conn
                                .call_method(
                                    Some(NM_DEST),
                                    NM_PATH,
                                    Some(NM_IFACE),
                                    "ActivateConnection",
                                    &(
                                        &conn_path,
                                        &dev_path,
                                        ObjectPath::from_static_str_unchecked("/"),
                                    ),
                                )
                                .await
                            {
                                log::warn!(
                                    "networkmanager ActivateConnection for SSID {ssid:?} failed: {err}"
                                );
                            }
                        } else {
                            log::debug!(
                                "no saved NetworkManager connection found for SSID {ssid:?}"
                            );
                        }
                    }
                    Err(err) => {
                        log::warn!("invalid Wi-Fi device path {dev_path_str:?}: {err}");
                    }
                }
            }
        }
        NetworkCommand::Disconnect => {
            let device_path = snapshot
                .lock()
                .map(|s| s.wifi.device_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().wifi.device_path.clone());
            if let (Some(conn), Some(dev_path)) = (system_conn, device_path.as_deref()) {
                if let Err(err) = conn
                    .call_method(Some(NM_DEST), dev_path, Some(NM_DEVICE_IFACE), "Disconnect", &())
                    .await
                {
                    log::warn!("networkmanager Device.Disconnect on {dev_path} failed: {err}");
                }
            }
        }
    }

    refresh_wifi(system_conn, snapshot, wakeup_write_fd).await;
}

async fn fetch_bluetooth_state(conn: &Connection) -> BluetoothState {
    let obj_mgr = match ObjectManagerProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(BLUEZ_ROOT_PATH)
        .build()
        .await
    {
        Ok(proxy) => proxy,
        Err(err) => {
            log::debug!("bluez ObjectManagerProxy unavailable: {err}");
            return BluetoothState::default();
        }
    };

    let objects = match obj_mgr.get_managed_objects().await {
        Ok(objs) => objs,
        Err(err) => {
            log::debug!("bluez GetManagedObjects failed: {err}");
            return BluetoothState::default();
        }
    };

    let mut selected_adapter: Option<(String, bool, bool)> = None;
    let mut devices = Vec::new();

    for (obj_path, ifaces) in &objects {
        let path_str = obj_path.as_str();
        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_ADAPTER_IFACE)
        {
            let powered = props
                .get("Powered")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let discovering = props
                .get("Discovering")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            if selected_adapter
                .as_ref()
                .is_none_or(|(best_path, _, _)| path_str < best_path.as_str())
            {
                selected_adapter = Some((path_str.to_string(), powered, discovering));
            }
        }

        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_DEVICE_IFACE)
        {
            let address = props
                .get("Address")
                .and_then(|v| extract_str(v))
                .unwrap_or_default();
            let alias = props
                .get("Alias")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let dev_name = props
                .get("Name")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let name = alias.or(dev_name).unwrap_or_else(|| address.clone());
            let paired = props
                .get("Paired")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let connected = props
                .get("Connected")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            devices.push(BluetoothDevice {
                object_path: path_str.to_string(),
                address,
                name,
                paired,
                connected,
            });
        }
    }

    let Some((adapter_path, powered, discovering)) = selected_adapter else {
        return BluetoothState::default();
    };

    sort_bt_devices(&mut devices);

    BluetoothState {
        available: true,
        powered,
        discovering,
        adapter_path: Some(adapter_path),
        devices,
    }
}

async fn refresh_bluetooth(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let next = match system_conn {
        Some(conn) => fetch_bluetooth_state(conn).await,
        None => BluetoothState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if snap.bluetooth != next {
            snap.bluetooth = next;
            true
        } else {
            false
        }
    });
}

async fn handle_bluetooth_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: BluetoothCommand,
) {
    match cmd {
        BluetoothCommand::Refresh => {}
        BluetoothCommand::SetPowered(powered) => {
            let adapter_path = snapshot
                .lock()
                .map(|s| s.bluetooth.adapter_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone());
            if let (Some(conn), Some(path)) = (system_conn, adapter_path.as_deref()) {
                match PropertiesProxy::builder(conn)
                    .destination(BLUEZ_DEST)
                    .path(path)
                    .build()
                    .await
                {
                    Ok(proxy) => {
                        if let Err(err) = proxy
                            .set(BLUEZ_ADAPTER_IFACE_NAME, "Powered", &Variant::from(powered))
                            .await
                        {
                            log::warn!("bluez set Powered={powered} on {path} failed: {err}");
                        }
                    }
                    Err(err) => {
                        log::warn!("bluez properties proxy failed for {path}: {err}");
                    }
                }
            }
        }
        BluetoothCommand::ToggleDiscovery => {
            let (adapter_path, discovering) = snapshot
                .lock()
                .map(|s| (s.bluetooth.adapter_path.clone(), s.bluetooth.discovering))
                .unwrap_or_else(|poisoned| {
                    let guard = poisoned.into_inner();
                    (guard.bluetooth.adapter_path.clone(), guard.bluetooth.discovering)
                });
            if let (Some(conn), Some(path)) = (system_conn, adapter_path.as_deref()) {
                let method = if discovering { "StopDiscovery" } else { "StartDiscovery" };
                if let Err(err) = conn
                    .call_method(Some(BLUEZ_DEST), path, Some(BLUEZ_ADAPTER_IFACE), method, &())
                    .await
                {
                    log::warn!("bluez Adapter1.{method} on {path} failed: {err}");
                }
            }
        }
        BluetoothCommand::Connect(path) => {
            call_bt_device_method(system_conn, &path, "Connect").await;
        }
        BluetoothCommand::Disconnect(path) => {
            call_bt_device_method(system_conn, &path, "Disconnect").await;
        }
    }

    refresh_bluetooth(system_conn, snapshot, wakeup_write_fd).await;
}

async fn call_bt_device_method(system_conn: Option<&Connection>, path: &str, method: &str) {
    let Some(conn) = system_conn else {
        return;
    };
    match ObjectPath::try_from(path) {
        Ok(dev_path) => {
            if let Err(err) = conn
                .call_method(Some(BLUEZ_DEST), dev_path, Some(BLUEZ_DEVICE_IFACE), method, &())
                .await
            {
                log::warn!("bluez Device1.{method} on {path} failed: {err}");
            }
        }
        Err(err) => {
            log::warn!("invalid BlueZ device object path {path:?}: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::battery::BatteryStatus};

    #[test]
    fn dbus_snapshot_defaults_are_empty_and_absent() {
        let snap = DbusSnapshot::default();
        assert!(!snap.battery.is_present);
        assert_eq!(snap.battery.status, BatteryStatus::Unknown);
        assert_eq!(snap.media.player_name, None);
        assert_eq!(snap.media.status, PlaybackStatus::Stopped);
        assert!(snap.media.title.is_empty());
        assert!(snap.media.artist.is_empty());
        assert!(snap.media.album.is_empty());
        assert_eq!(snap.media.art_url, None);
        assert_eq!(snap.media.track_id, None);
        assert_eq!(snap.media.length_us, None);
        assert_eq!(snap.media.position_us, 0);
        assert_eq!(snap.media.position_sampled_at, None);
        assert!(!snap.media.can_seek);
        assert!(snap.media.players.is_empty());
        assert!(snap.tray.items.is_empty());
        assert_eq!(snap.tray.open_menu, None);
        assert!(snap.notifications.active.is_empty());
        assert!(snap.notifications.history.is_empty());
        assert!(!snap.notifications.dnd);
        assert_eq!(snap.polkit, PolkitState::default());
        assert_eq!(snap.brightness, BrightnessState::default());
        assert_eq!(snap.wifi, WifiState::default());
        assert!(!snap.wifi.available);
        assert!(!snap.wifi.enabled);
        assert_eq!(snap.wifi.device_path, None);
        assert_eq!(snap.wifi.active_ssid, None);
        assert!(snap.wifi.access_points.is_empty());
        assert_eq!(snap.bluetooth, BluetoothState::default());
        assert!(!snap.bluetooth.available);
        assert!(!snap.bluetooth.powered);
        assert!(!snap.bluetooth.discovering);
        assert_eq!(snap.bluetooth.adapter_path, None);
        assert!(snap.bluetooth.devices.is_empty());
    }

    #[test]
    fn pick_best_icon_pixmap_prefers_closest_to_24px() {
        let p16 = (16, 16, vec![0xFFu8; 16 * 16 * 4]);
        let p32 = (32, 32, vec![0xAAu8; 32 * 32 * 4]);
        let p22 = (22, 22, vec![0xBBu8; 22 * 22 * 4]);
        let invalid = (24, 24, vec![0u8; 4]);

        let picked = pick_best_icon_pixmap(&[p16.clone(), invalid, p32.clone(), p22])
            .expect("should pick valid 22x22 closest to 24px");
        assert_eq!((picked.0, picked.1), (22, 22));

        // Tie between 16 and 32 (both distance 8 from 24) prefers larger (32).
        let tie = pick_best_icon_pixmap(&[p16, p32]).expect("should pick 32x32 on tie");
        assert_eq!((tie.0, tie.1), (32, 32));
    }

    #[test]
    fn polkit_error_name_and_unix_user_identity_extraction() {
        use zbus::DBusError;

        let cancelled = PolkitError::Cancelled("user dismissed".to_string());
        assert_eq!(cancelled.name().as_str(), "org.freedesktop.PolicyKit1.Error.Cancelled");
        assert!(cancelled.to_string().contains("user dismissed"));

        let failed = PolkitError::Failed("helper failed".to_string());
        assert_eq!(failed.name().as_str(), "org.freedesktop.PolicyKit1.Error.Failed");
        assert!(failed.to_string().contains("helper failed"));

        let euid = unsafe { libc::geteuid() };
        let identities = vec![
            (
                "unix-group".to_string(),
                HashMap::from([("gid".to_string(), zbus::OwnedVariant::from(100u32))]),
            ),
            (
                "unix-user".to_string(),
                HashMap::from([("uid".to_string(), zbus::OwnedVariant::from(euid))]),
            ),
            (
                "unix-user".to_string(),
                HashMap::from([("uid".to_string(), zbus::OwnedVariant::from(0u32))]),
            ),
        ];
        assert_eq!(extract_unix_user_uid(&identities), Some(euid));
        assert_eq!(resolve_identity_username(&identities), current_username());

        let missing_uid = vec![(
            "unix-group".to_string(),
            HashMap::from([("gid".to_string(), zbus::OwnedVariant::from(100u32))]),
        )];
        assert_eq!(extract_unix_user_uid(&missing_uid), None);
        assert_eq!(resolve_identity_username(&missing_uid), current_username());
    }

    #[test]
    fn polkit_command_cancel_and_helper_result_update_state() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let pending: PendingPolkitMap = Arc::new(Mutex::new(HashMap::new()));
        let (helper_tx, _helper_rx) = async_channel::unbounded();

        // Wrong password keeps BeginAuthentication pending and bumps error_seq.
        let (tx1, rx1) = async_channel::bounded(1);
        pending.lock().unwrap().insert("cookie-1".to_string(), tx1);
        snapshot.lock().unwrap().polkit.active = Some(PolkitRequest {
            cookie: "cookie-1".to_string(),
            action_id: "org.example.action".to_string(),
            message: "Authenticate".to_string(),
            username: "alice".to_string(),
        });

        handle_polkit_helper_result(
            &pending,
            &snapshot,
            None,
            "cookie-1".to_string(),
            Err("Authentication failure".to_string()),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.polkit.active.is_some());
            assert_eq!(snap.polkit.last_error.as_deref(), Some("Authentication failure"));
            assert_eq!(snap.polkit.error_seq, 1);
        }
        assert!(rx1.try_recv().is_err());

        // Second identical error still increments error_seq.
        handle_polkit_helper_result(
            &pending,
            &snapshot,
            None,
            "cookie-1".to_string(),
            Err("Authentication failure".to_string()),
        );
        assert_eq!(snapshot.lock().unwrap().polkit.error_seq, 2);

        // Success clears active & last_error and resolves BeginAuthentication.
        handle_polkit_helper_result(&pending, &snapshot, None, "cookie-1".to_string(), Ok(()));
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.polkit.active, None);
            assert_eq!(snap.polkit.last_error, None);
        }
        assert!(matches!(rx1.try_recv(), Ok(Ok(()))));

        // Cancel command resolves BeginAuthentication with PolkitError::Cancelled.
        let (tx2, rx2) = async_channel::bounded(1);
        pending.lock().unwrap().insert("cookie-2".to_string(), tx2);
        snapshot.lock().unwrap().polkit.active = Some(PolkitRequest {
            cookie: "cookie-2".to_string(),
            action_id: "org.example.action".to_string(),
            message: "Authenticate".to_string(),
            username: "alice".to_string(),
        });

        let mut cancel_cmd = PolkitCommand::Cancel { cookie: "cookie-2".to_string() };
        handle_polkit_command(&snapshot, None, &pending, &helper_tx, &mut cancel_cmd);
        assert_eq!(snapshot.lock().unwrap().polkit.active, None);
        assert!(matches!(rx2.try_recv(), Ok(Err(PolkitError::Cancelled(_)))));
    }

    #[test]
    fn wakeup_pipe_notifies_and_drains() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_read_fd: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            thread: None,
        };
        assert!(!runtime_stub.drain_wakeup());
        notify_wakeup(Some(&write_fd));
        notify_wakeup(Some(&write_fd));
        assert!(runtime_stub.drain_wakeup());
        assert!(!runtime_stub.drain_wakeup());
    }

    #[test]
    fn wakeup_pipe_eof_disables_wakeup_fd_without_spinning() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_read_fd: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            thread: None,
        };
        assert!(runtime_stub.wakeup_fd().is_some());
        notify_wakeup(Some(&write_fd));
        drop(write_fd);

        assert!(runtime_stub.drain_wakeup());
        assert_eq!(runtime_stub.wakeup_fd(), None);
        assert!(!runtime_stub.drain_wakeup());
    }

    #[test]
    fn wakeup_pipe_immediate_eof_disables_wakeup_fd() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_read_fd: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            thread: None,
        };
        assert!(runtime_stub.wakeup_fd().is_some());
        drop(write_fd);

        assert!(!runtime_stub.drain_wakeup());
        assert_eq!(runtime_stub.wakeup_fd(), None);
    }

    #[test]
    fn assemble_selected_mpris_state_sorts_players_and_respects_preferred() {
        let mpv = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.mpv".into()),
            title: "Clip".into(),
            status: PlaybackStatus::Paused,
            ..MediaState::default()
        };
        let spotify = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.spotify".into()),
            title: "Track".into(),
            status: PlaybackStatus::Playing,
            ..MediaState::default()
        };
        let firefox = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.firefox.instance_1".into()),
            title: "Video".into(),
            status: PlaybackStatus::Playing,
            ..MediaState::default()
        };

        // Without preferred: picks first Playing sorted by display_name ("Firefox" < "Spotify").
        let selected = assemble_selected_mpris_state(
            vec![mpv.clone(), spotify.clone(), firefox.clone()],
            None,
        );
        assert_eq!(
            selected.player_name.as_deref(),
            Some("org.mpris.MediaPlayer2.firefox.instance_1")
        );
        assert_eq!(selected.players.len(), 3);
        assert_eq!(selected.players[0].display_name, "Firefox");
        assert_eq!(selected.players[1].display_name, "Spotify");
        assert_eq!(selected.players[2].display_name, "mpv");

        // With preferred paused player present: keeps preferred active while listing all players.
        let selected_pref = assemble_selected_mpris_state(
            vec![mpv.clone(), spotify.clone(), firefox.clone()],
            Some("org.mpris.MediaPlayer2.mpv"),
        );
        assert_eq!(selected_pref.player_name.as_deref(), Some("org.mpris.MediaPlayer2.mpv"));
        assert_eq!(selected_pref.players.len(), 3);

        // Missing preferred falls back to top sorted player.
        let fallback = assemble_selected_mpris_state(
            vec![mpv, spotify, firefox],
            Some("org.mpris.MediaPlayer2.vlc"),
        );
        assert_eq!(
            fallback.player_name.as_deref(),
            Some("org.mpris.MediaPlayer2.firefox.instance_1")
        );

        // Empty candidates yields default.
        assert_eq!(assemble_selected_mpris_state(Vec::new(), None), MediaState::default());
    }
}
