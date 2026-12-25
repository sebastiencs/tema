use std::{
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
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
            PropertiesProxy,
        },
        names::InterfaceName,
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
    mpris::{apply_mpris_properties, MediaCommand, MediaState, PlaybackStatus, MPRIS_PREFIX},
    network::{
        ap_is_secured, decode_ssid, dedup_and_sort_aps, NetworkCommand, WifiAccessPoint, WifiState,
        NM_AP_IFACE, NM_DEST, NM_DEVICE_IFACE, NM_DEVICE_TYPE_WIFI, NM_IFACE, NM_PATH,
        NM_SETTINGS_CONN_IFACE, NM_SETTINGS_IFACE, NM_SETTINGS_PATH, NM_WIRELESS_IFACE,
    },
    notifications::{NotificationCommand, NotificationState},
    polkit::{PolkitCommand, PolkitState},
    system::{
        read_system_backlight, BrightnessState, SystemCommand, LOGIN1_DEST, LOGIN1_MANAGER_IFACE,
        LOGIN1_MANAGER_PATH, LOGIN1_SESSION_AUTO_PATH, LOGIN1_SESSION_IFACE,
    },
    tray::{TrayCommand, TrayState},
};

mod mpris;
mod notifications;
mod polkit;
mod tray;

pub use polkit::{
    PolkitError, POLKIT_AGENT_PATH, POLKIT_AUTHORITY_IFACE, POLKIT_AUTHORITY_PATH, POLKIT_DEST,
};

const UPOWER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(UPOWER_DEVICE_IFACE);
const NM_IFACE_NAME: InterfaceName<'static> = InterfaceName::from_static_str_unchecked(NM_IFACE);
const NM_DEVICE_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_DEVICE_IFACE);
const NM_WIRELESS_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_WIRELESS_IFACE);
const NM_AP_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(NM_AP_IFACE);
const BLUEZ_ADAPTER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(BLUEZ_ADAPTER_IFACE);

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
        notifications::setup_notifications(conn, &snapshot, wakeup_write_fd.clone()).await;
    }

    let polkit_pending: polkit::PendingPolkitMap = Arc::new(Mutex::new(HashMap::new()));
    let (polkit_helper_tx, polkit_helper_rx) =
        async_channel::unbounded::<(String, Result<(), String>)>();

    let polkit_session_id = match system_conn.as_ref() {
        Some(conn) => {
            polkit::setup_polkit_agent(conn, &snapshot, wakeup_write_fd.clone(), &polkit_pending)
                .await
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
        Some(conn) => tray::setup_status_notifier_watcher(conn, &snapshot).await,
        None => async_channel::unbounded().1,
    };
    let mut tray_owner_senders: HashMap<(String, String), String> = HashMap::new();

    let mut preferred_player: Option<String> = None;
    let mut mpris_stream: Option<PropertiesChangedStream> =
        match (session_conn.as_ref(), dbus_proxy.as_ref()) {
            (Some(conn), Some(proxy)) => {
                let (initial_media, stream) =
                    mpris::select_mpris_player(conn, proxy, preferred_player.as_deref()).await;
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
                    mpris::handle_media_command(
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
                    tray::handle_tray_command(
                        session_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        tray_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Notifications(notif_cmd) => {
                    notifications::handle_notification_command(
                        session_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        notif_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Polkit(mut polkit_cmd) => {
                    polkit::handle_polkit_command(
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
                tray::handle_sni_registration(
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
            polkit::handle_polkit_helper_result(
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
                mpris::handle_media_command(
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
                tray::handle_tray_command(
                    session_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    tray_cmd,
                )
                .await;
            }
            LoopEvent::SniReg(Ok((sender, service))) => {
                if let Some(conn) = session_conn.as_ref() {
                    tray::handle_sni_registration(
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
                notifications::handle_notification_command(
                    session_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    notif_cmd,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Polkit(mut polkit_cmd))) => {
                polkit::handle_polkit_command(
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
                polkit::handle_polkit_helper_result(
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
                            mpris::select_mpris_player(conn, proxy, preferred_player.as_deref())
                                .await;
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
                        tray::remove_vanished_tray_items(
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
                    if args.interface_name == mpris::MPRIS_IFACE_NAME {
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
                            mpris::refresh_mpris_position(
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

    polkit::cancel_all_pending_polkit(&polkit_pending, &snapshot, wakeup_write_fd.as_deref());
    if let (Some(conn), Some(session_id)) = (system_conn.as_ref(), polkit_session_id.as_deref()) {
        polkit::unregister_polkit_agent(conn, session_id).await;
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
    use {
        super::*,
        crate::{battery::BatteryStatus, pam::current_username, polkit::PolkitRequest},
        mpris::assemble_selected_mpris_state,
        polkit::{
            extract_unix_user_uid, handle_polkit_command, handle_polkit_helper_result,
            resolve_identity_username, PendingPolkitMap,
        },
        tray::pick_best_icon_pixmap,
    };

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
