use std::{
    collections::{HashMap, HashSet},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use {
    futures_lite::{future, stream::StreamExt},
    zbus::{
        fdo::{DBusProxy, NameOwnerChangedStream, PropertiesChangedStream},
        Connection, Variant,
    },
};

use crate::{
    battery::{apply_upower_properties, BatteryState},
    bluetooth::{BluetoothCommand, BluetoothState},
    mpris::{apply_mpris_properties, MediaCommand, MediaState, PlaybackStatus, MPRIS_PREFIX},
    network::{NetworkCommand, WifiState},
    notifications::{
        InternalNotificationSpec, NotificationCommand, NotificationPolicy, NotificationState,
    },
    polkit::{PolkitCommand, PolkitHelperEvent, PolkitState},
    printers::{PrinterCommand, PrintersState},
    storage::{StorageCommand, StorageFeedbackKind, StorageOpFeedback, StorageState},
    system::{
        apply_upower_root_properties, BrightnessState, DateTimeState, PowerAction,
        PowerProfileState, SystemCommand,
    },
    tray::{TrayCommand, TrayState},
    vpn::{VpnCommand, VpnServicesState},
};

mod bluetooth;
pub mod firewall;
pub mod fprintd;
pub mod fwupd;
pub mod locale;
mod mpris;
mod network;
mod notifications;
pub mod permissions;
mod polkit;
mod printers;
mod session_worker;
pub mod sharing;
mod storage;
mod system;
mod tray;
mod vpn;

pub use {
    crate::system::{PowerCapabilities, UpowerRootState, SD_LOGIND_SKIP_INHIBITORS},
    firewall::{
        validate_firewall_port, FirewallCommand, FirewallPort, FirewallProtocol, FirewallState,
        FirewallZoneInfo, COMMON_FIREWALL_SERVICES,
    },
    fprintd::{FingerprintCommand, FingerprintEnrollPhase, FingerprintState},
    fwupd::{FirmwareCommand, FirmwareDevice, FirmwareRelease, FirmwareState},
    locale::{ImeFramework, ImeStatus, LocaleCommand, LocaleState},
    permissions::{
        AppPermissionEntry, PermissionCategory, PermissionCommand, PermissionDecision,
        PermissionsState,
    },
    polkit::{
        PolkitError, POLKIT_AGENT_PATH, POLKIT_AUTHORITY_IFACE, POLKIT_AUTHORITY_PATH, POLKIT_DEST,
    },
    sharing::{
        SharingCategory, SharingCommand, SharingServiceEntry, SharingState, SharingUnitScope,
    },
};

/// Battery info for a UPower peripheral gaming input device.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PeripheralBattery {
    pub model: String,
    pub percentage: u8,
}

/// Lightweight `Clone + Send` handle for waking the shell's `poll()` loop via the D-Bus wakeup pipe.
#[derive(Clone, Default)]
pub struct DbusWakeupHandle {
    write_fd: Option<std::sync::Weak<OwnedFd>>,
}

impl DbusWakeupHandle {
    pub fn wake(&self) {
        let fd = self.write_fd.as_ref().and_then(std::sync::Weak::upgrade);
        notify_wakeup(fd.as_deref());
    }
}

/// Combined snapshot of D-Bus-backed shell state published to the UI thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbusSnapshot {
    pub battery: BatteryState,
    pub upower_root: UpowerRootState,
    pub power_capabilities: PowerCapabilities,
    pub last_power_error: Option<(u64, PowerAction, String)>,
    pub media: MediaState,
    pub tray: TrayState,
    pub notifications: NotificationState,
    pub polkit: PolkitState,
    pub brightness: BrightnessState,
    pub power_profile: PowerProfileState,
    pub datetime: DateTimeState,
    pub wifi: WifiState,
    pub bluetooth: BluetoothState,
    pub storage: StorageState,
    pub gaming_batteries: Vec<PeripheralBattery>,
    pub printers: PrintersState,
    pub vpn: VpnServicesState,
    pub locale: LocaleState,
    pub fingerprint: FingerprintState,
    pub permissions: PermissionsState,
    pub firmware: FirmwareState,
    pub firewall: FirewallState,
    pub sharing: SharingState,
    pub network_online: bool,
    pub network_reconnect_seq: u64,
}

enum RuntimeCommand {
    Media(MediaCommand),
    Tray(TrayCommand),
    Polkit(PolkitCommand),
    System(SystemCommand),
    Network(NetworkCommand),
    Bluetooth(BluetoothCommand),
    Storage(StorageCommand),
    Printers(PrinterCommand),
    Vpn(VpnCommand),
    Locale(LocaleCommand),
    Fingerprint(FingerprintCommand),
    Permissions(PermissionCommand),
    Firmware(FirmwareCommand),
    Firewall(FirewallCommand),
    Sharing(SharingCommand),
    Shutdown,
}

enum LoopEvent {
    Cmd(Result<RuntimeCommand, async_channel::RecvError>),
    SniReg(Option<(String, String)>),
    SniSignal(Option<Result<zbus::Message, zbus::Error>>),
    DbusMenuSignal(Option<Result<zbus::Message, zbus::Error>>),
    PolkitHelper(Result<(String, u64, PolkitHelperEvent), async_channel::RecvError>),
    Upower(Option<zbus::fdo::PropertiesChanged>),
    UpowerRoot(Option<zbus::fdo::PropertiesChanged>),
    NameOwner(Option<zbus::fdo::NameOwnerChanged>),
    Mpris(Option<zbus::fdo::PropertiesChanged>),
    Network(Option<zbus::fdo::PropertiesChanged>),
    WifiDevice(Option<zbus::fdo::PropertiesChanged>),
    WifiStateChanged(Option<zbus::Message>),
    NmVpnStateChanged(Option<Result<zbus::Message, zbus::Error>>),
    NmActiveConnStateChanged(Option<Result<zbus::Message, zbus::Error>>),
    WiredDevice(Option<zbus::fdo::PropertiesChanged>),
    BtAdded(Option<zbus::fdo::InterfacesAdded>),
    BtRemoved(Option<zbus::fdo::InterfacesRemoved>),
    BtProps(Option<Result<zbus::Message, zbus::Error>>),
    SystemNameOwner(Option<zbus::fdo::NameOwnerChanged>),
    BtCoalesceTick(Result<(), async_channel::RecvError>),
    UpowerDevices(Option<Result<zbus::Message, zbus::Error>>),
    PowerProfiles(Option<zbus::fdo::PropertiesChanged>),
    Fwupd(Option<zbus::fdo::PropertiesChanged>),
    Storage(Option<storage::StorageLoopEvent>),
    FprintEnroll(Option<Result<zbus::Message, zbus::Error>>),
    PermissionChanged(Option<Result<zbus::Message, zbus::Error>>),
}

/// Operating mode for [`DbusRuntime`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbusMode {
    /// Full shell daemon mode (owns Notifications, StatusNotifierWatcher, Polkit agent,
    /// and tracks MPRIS players in addition to hardware backends).
    Daemon,
    /// Lightweight settings client mode (connects only to system hardware backends:
    /// UPower, login1 backlight, NetworkManager, BlueZ — never claims daemon-only names).
    SettingsClient,
}

impl DbusMode {
    /// Returns `true` when this mode owns daemon-only session services
    /// (Notifications, StatusNotifierWatcher, Polkit agent, MPRIS).
    pub fn owns_daemon_services(self) -> bool {
        matches!(self, Self::Daemon)
    }

    /// Returns `true` when this mode runs the printers backend (`SettingsClient` only).
    pub fn supports_printers(self) -> bool {
        matches!(self, Self::SettingsClient)
    }

    /// Returns `true` when this mode runs standalone VPN backends (`SettingsClient` only).
    pub fn supports_vpn(self) -> bool {
        matches!(self, Self::SettingsClient)
    }

    /// Returns `true` when this mode runs the lazy locale & IME backend (`SettingsClient` only).
    pub fn supports_locale(self) -> bool {
        matches!(self, Self::SettingsClient)
    }

    /// Returns `true` when this mode runs the `fprintd` fingerprint enrollment backend (`SettingsClient` only).
    pub fn supports_fingerprint(self) -> bool {
        matches!(self, Self::SettingsClient)
    }

    /// Returns `true` when this mode runs the lazy portal permission store client (`SettingsClient` only).
    pub fn supports_permissions(self) -> bool {
        matches!(self, Self::SettingsClient)
    }

    /// Returns `true` when this mode runs the lazy fwupd firmware updates backend (`SettingsClient` only).
    pub fn supports_firmware(self) -> bool {
        matches!(self, Self::SettingsClient)
    }

    /// Returns `true` when this mode runs the lazy `firewalld` backend (`SettingsClient` only).
    pub fn supports_firewall(self) -> bool {
        matches!(self, Self::SettingsClient)
    }

    /// Returns `true` when this mode runs the lazy systemd screen & file sharing backend (`SettingsClient` only).
    pub fn supports_sharing(self) -> bool {
        matches!(self, Self::SettingsClient)
    }
}

/// Shared single-thread `zbus` async D-Bus runtime with a non-blocking `poll()` wakeup pipe.
pub struct DbusRuntime {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_read_fd: Option<OwnedFd>,
    wakeup_write_fd: Option<std::sync::Weak<OwnedFd>>,
    wakeup_closed: AtomicBool,
    cmd_tx: async_channel::Sender<RuntimeCommand>,
    pending_pairing_replies: bluetooth::PendingPairingReplies,
    session_worker: Option<session_worker::SessionWorkerHandle>,
    thread: Option<JoinHandle<()>>,
}

impl DbusRuntime {
    /// Start the background D-Bus runtime in full daemon mode (used by `tema-shell`).
    pub fn start() -> Self {
        Self::start_with_notification_policy(NotificationPolicy::default())
    }

    /// Start the background D-Bus runtime in full daemon mode with an initial [`NotificationPolicy`].
    pub fn start_with_notification_policy(policy: NotificationPolicy) -> Self {
        Self::start_with_mode(DbusMode::Daemon, Some(policy))
    }

    /// Start the background D-Bus runtime in lightweight settings client mode
    /// (used by `tema-settings`, skipping Notifications/Tray/Polkit/MPRIS ownership).
    pub fn start_settings_client() -> Self {
        Self::start_with_mode(DbusMode::SettingsClient, None)
    }

    fn start_with_mode(mode: DbusMode, initial_policy: Option<NotificationPolicy>) -> Self {
        let mut initial_snapshot = DbusSnapshot::default();
        if let Some(policy) = initial_policy {
            initial_snapshot.notifications.policy = policy;
        }
        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let (wakeup_read_fd, wakeup_write_fd) = match create_wakeup_pipe() {
            Ok((r, w)) => (Some(r), Some(Arc::new(w))),
            Err(err) => {
                log::warn!("failed to create dbus wakeup pipe: {err}");
                (None, None)
            }
        };
        let wakeup_write_weak = wakeup_write_fd.as_ref().map(Arc::downgrade);
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        let pending_pairing_replies = bluetooth::PendingPairingReplies::new();
        let replies_bg = pending_pairing_replies.clone();

        let session_worker = if mode == DbusMode::Daemon {
            session_worker::start_session_worker(Arc::clone(&snapshot), wakeup_write_fd.clone())
        } else {
            None
        };

        let thread_name = match mode {
            DbusMode::Daemon => "tema-dbus",
            DbusMode::SettingsClient => "tema-settings-dbus",
        };
        let snap_bg = Arc::clone(&snapshot);
        let thread = match thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                zbus::block_on(run_dbus_loop(mode, snap_bg, wakeup_write_fd, cmd_rx, replies_bg));
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                log::warn!("failed to spawn {thread_name} thread: {err}");
                None
            }
        };

        let wakeup_closed = AtomicBool::new(thread.is_none() && session_worker.is_none());

        Self {
            snapshot,
            wakeup_read_fd,
            wakeup_write_fd: wakeup_write_weak,
            wakeup_closed,
            cmd_tx,
            pending_pairing_replies,
            session_worker,
            thread,
        }
    }

    /// Return the read end of the wakeup pipe for registration with `poll()`.
    pub fn wakeup_fd(&self) -> Option<RawFd> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Return a lightweight handle for waking the `poll()` loop from background threads.
    pub fn wakeup_handle(&self) -> DbusWakeupHandle {
        DbusWakeupHandle { write_fd: self.wakeup_write_fd.clone() }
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
    ///
    /// `Dismiss` updates `DbusSnapshot` synchronously and wakes the UI immediately so
    /// expired or clicked toasts never get stuck behind slow D-Bus operations; only
    /// `NotificationClosed` signal emission is queued to the D-Bus runtime thread.
    pub fn send_notification(&self, cmd: NotificationCommand) {
        if let NotificationCommand::Dismiss { id, reason } = cmd {
            let (removed, was_internal) = {
                let mut snap = self
                    .snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let was_internal = snap.notifications.is_internal(id);
                let removed = snap.notifications.dismiss(id);
                (removed, was_internal)
            };
            if removed {
                self.wakeup_handle().wake();
                if !was_internal {
                    if let Some(worker) = self.session_worker.as_ref() {
                        worker.send(session_worker::SessionCommand::Notifications(
                            NotificationCommand::EmitClosed { id, reason },
                        ));
                    }
                }
            }
            return;
        }
        if let Some(worker) = self.session_worker.as_ref() {
            worker.send(session_worker::SessionCommand::Notifications(cmd));
        }
    }

    /// Synchronously post or replace an internal shell notification toast, waking the UI loop.
    pub fn push_internal_notification(
        &self,
        spec: InternalNotificationSpec,
        session_locked: bool,
    ) -> Option<u32> {
        let id = {
            let mut snap = self
                .snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            snap.notifications
                .push_internal(spec, session_locked, Instant::now())
        };
        if id.is_some() {
            self.wakeup_handle().wake();
        }
        id
    }

    /// Synchronously dismiss an internal shell notification toast by `id`, waking the UI loop.
    pub fn dismiss_internal_notification(&self, id: u32) -> bool {
        let removed = {
            let mut snap = self
                .snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !snap.notifications.is_internal(id) {
                return false;
            }
            snap.notifications.dismiss(id)
        };
        if removed {
            self.wakeup_handle().wake();
        }
        removed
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
        if let BluetoothCommand::RespondPairing { request_id, accepted, pin } = cmd {
            let wakeup = self
                .wakeup_write_fd
                .as_ref()
                .and_then(std::sync::Weak::upgrade);
            self.pending_pairing_replies.respond(
                request_id,
                accepted,
                pin,
                &self.snapshot,
                wakeup.as_deref(),
            );
            return;
        }
        let _ = self.cmd_tx.try_send(RuntimeCommand::Bluetooth(cmd));
    }

    /// Queue a UDisks2 removable storage command for execution on a background worker thread.
    pub fn send_storage(&self, cmd: StorageCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Storage(cmd));
    }

    /// Queue a CUPS / `cups-pk-helper` printer command (handled in `SettingsClient` mode).
    pub fn send_printer(&self, cmd: PrinterCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Printers(cmd));
    }

    /// Queue a standalone VPN command (handled in `SettingsClient` mode).
    pub fn send_vpn(&self, cmd: VpnCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Vpn(cmd));
    }

    /// Queue a lazy locale / IME command (handled in `SettingsClient` mode).
    pub fn send_locale(&self, cmd: LocaleCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Locale(cmd));
    }

    /// Queue a `fprintd` fingerprint enrollment or management command (handled in `SettingsClient` mode).
    pub fn send_fingerprint(&self, cmd: FingerprintCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Fingerprint(cmd));
    }

    /// Queue a lazy portal permission store command (handled in `SettingsClient` mode).
    pub fn send_permission(&self, cmd: PermissionCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Permissions(cmd));
    }

    /// Queue a lazy firmware update command (handled in `SettingsClient` mode).
    pub fn send_firmware(&self, cmd: FirmwareCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Firmware(cmd));
    }

    /// Queue a lazy `firewalld` command (handled in `SettingsClient` mode).
    pub fn send_firewall(&self, cmd: FirewallCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Firewall(cmd));
    }

    /// Queue a lazy systemd screen or file sharing command (handled in `SettingsClient` mode).
    pub fn send_sharing(&self, cmd: SharingCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Sharing(cmd));
    }
}

impl Drop for DbusRuntime {
    fn drop(&mut self) {
        self.pending_pairing_replies
            .cancel_all(&self.snapshot, None);
        if let Some(mut worker) = self.session_worker.take() {
            worker.shutdown_and_join();
        }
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

async fn recv_opt<T>(rx: &Option<async_channel::Receiver<T>>) -> Option<T> {
    match rx.as_ref() {
        Some(rx) => rx.recv().await.ok(),
        None => std::future::pending().await,
    }
}

fn extract_signal_target(
    msg: &zbus::Message,
    is_relevant: fn(&str) -> bool,
) -> Option<(String, String)> {
    let header = msg.header();
    let member = header.member()?;
    if !is_relevant(member.as_str()) {
        return None;
    }
    let sender = header.sender()?.as_str().to_string();
    let path = header.path()?.as_str().to_string();
    Some((sender, path))
}

async fn drain_signal_targets(
    first: Result<zbus::Message, zbus::Error>,
    stream_opt: &mut Option<zbus::MessageStream>,
    max_extra: usize,
    is_relevant: fn(&str) -> bool,
    label: &str,
) -> HashSet<(String, String)> {
    let mut dirty = HashSet::new();
    match first {
        Ok(msg) => {
            if let Some(target) = extract_signal_target(&msg, is_relevant) {
                dirty.insert(target);
            }
        }
        Err(err) => {
            log::debug!("{label} signal stream error: {err}");
        }
    }
    for _ in 0..max_extra {
        let Some(stream) = stream_opt.as_mut() else {
            break;
        };
        match future::poll_once(stream.next()).await {
            Some(Some(Ok(extra))) => {
                if let Some(target) = extract_signal_target(&extra, is_relevant) {
                    dirty.insert(target);
                }
            }
            Some(Some(Err(err))) => {
                log::debug!("{label} signal stream error: {err}");
            }
            Some(None) => {
                *stream_opt = None;
                break;
            }
            None => break,
        }
    }
    dirty
}

/// Upper bound on any outbound D-Bus method call made on `tema-dbus` connections
/// so a hung peer (e.g. a frozen MPRIS player or tray app) cannot stall the loop.
const DBUS_METHOD_TIMEOUT: Duration = Duration::from_secs(5);

async fn connect_system_bus() -> zbus::Result<Connection> {
    zbus::connection::Builder::system()
        .method_timeout(DBUS_METHOD_TIMEOUT)
        .build()
        .await
}

/// Upper bound on interactive/long-running system D-Bus method calls (Polkit
/// prompts, `cups-pk-helper` device discovery, cold `fwupd` probes, `UDisks2`
/// unlock/unmount flush, `fprintd` claim/enroll). Never `.await`ed inline on
/// `Daemon`'s `run_dbus_loop`.
const DBUS_INTERACTIVE_METHOD_TIMEOUT: Duration = Duration::from_secs(120);

const BT_SIGNAL_REFRESH_COALESCE: Duration = Duration::from_millis(250);

/// Trailing-edge coalescing decision for non-critical BlueZ signals.
/// Returns `None` if we can refresh immediately (updating `*last = Some(now)`),
/// or `Some(remaining)` if a refresh ran recently and a trailing refresh should
/// be scheduled after `remaining`.
fn bt_signal_refresh_delay(last: &mut Option<Instant>, now: Instant) -> Option<Duration> {
    if let Some(prev) = *last {
        let elapsed = now.duration_since(prev);
        if elapsed < BT_SIGNAL_REFRESH_COALESCE {
            return Some(BT_SIGNAL_REFRESH_COALESCE - elapsed);
        }
    }
    *last = Some(now);
    None
}

fn schedule_bt_coalesce_tick(
    bt_refresh_pending: &mut bool,
    bt_coalesce_tx: &async_channel::Sender<()>,
    delay: Duration,
) {
    if !*bt_refresh_pending {
        *bt_refresh_pending = true;
        let tx = bt_coalesce_tx.clone();
        let _ = thread::Builder::new()
            .name("tema-bt-coalesce".to_string())
            .spawn(move || {
                thread::sleep(delay);
                let _ = tx.try_send(());
            });
    }
}

async fn connect_system_interactive_bus() -> zbus::Result<Connection> {
    zbus::connection::Builder::system()
        .method_timeout(DBUS_INTERACTIVE_METHOD_TIMEOUT)
        .build()
        .await
}

async fn connect_session_bus() -> zbus::Result<Connection> {
    zbus::connection::Builder::session()
        .method_timeout(DBUS_METHOD_TIMEOUT)
        .build()
        .await
}

async fn run_dbus_loop(
    mode: DbusMode,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd_rx: async_channel::Receiver<RuntimeCommand>,
    pending_pairing_replies: bluetooth::PendingPairingReplies,
) {
    let daemon = mode.owns_daemon_services();

    let system_conn = match connect_system_bus().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("system D-Bus unavailable: {err}");
            None
        }
    };
    let system_interactive_conn = match connect_system_interactive_bus().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("interactive system D-Bus unavailable: {err}");
            system_conn.clone()
        }
    };
    let mut session_conn = if daemon {
        match connect_session_bus().await {
            Ok(conn) => Some(conn),
            Err(err) => {
                log::debug!("session D-Bus unavailable: {err}");
                None
            }
        }
    } else {
        None
    };

    let polkit_pending: polkit::PendingPolkitMap = Arc::new(Mutex::new(HashMap::new()));
    let polkit_helpers: polkit::ActivePolkitHelpers = Arc::new(Mutex::new(HashMap::new()));
    let (polkit_helper_tx, polkit_helper_rx) =
        async_channel::unbounded::<(String, u64, PolkitHelperEvent)>();

    let polkit_session_id = if daemon {
        match system_conn.as_ref() {
            Some(conn) => {
                polkit::setup_polkit_agent(
                    conn,
                    &snapshot,
                    wakeup_write_fd.clone(),
                    &polkit_pending,
                    &polkit_helpers,
                    &polkit_helper_tx,
                )
                .await
            }
            None => None,
        }
    } else {
        None
    };

    let mut bluez_agent_registered = if mode == DbusMode::SettingsClient {
        bluetooth::register_bluez_agent(
            system_interactive_conn.as_ref().or(system_conn.as_ref()),
            &snapshot,
            wakeup_write_fd.clone(),
            pending_pairing_replies.clone(),
        )
        .await
    } else {
        false
    };

    let mut upower_stream = match system_conn.as_ref() {
        Some(conn) => system::setup_upower(conn, &snapshot, wakeup_write_fd.as_deref()).await,
        None => None,
    };
    let mut upower_root_stream = match system_conn.as_ref() {
        Some(conn) => system::setup_upower_root(conn, &snapshot, wakeup_write_fd.as_deref()).await,
        None => None,
    };
    if let Some(conn) = system_conn.as_ref() {
        let caps = system::query_power_capabilities(conn).await;
        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
            if snap.power_capabilities != caps {
                snap.power_capabilities = caps;
                true
            } else {
                false
            }
        });
    }
    let mut lid_inhibitor: Option<zbus::OwnedFd> = None;
    let mut nm_stream = match system_conn.as_ref() {
        Some(conn) => network::setup_network_stream(conn).await,
        None => None,
    };
    let mut nm_vpn_stream = match system_conn.as_ref() {
        Some(conn) => network::setup_nm_vpn_signal_stream(conn).await,
        None => None,
    };
    let mut nm_ac_stream = match system_conn.as_ref() {
        Some(conn) => network::setup_nm_active_conn_signal_stream(conn).await,
        None => None,
    };
    let (mut bt_added_stream, mut bt_removed_stream) = match system_conn.as_ref() {
        Some(conn) => bluetooth::setup_bluetooth_streams(conn).await,
        None => (None, None),
    };
    let mut bt_props_stream = match system_conn.as_ref() {
        Some(conn) => bluetooth::setup_bluetooth_props_stream(conn).await,
        None => None,
    };
    let sys_dbus_proxy = match system_conn.as_ref() {
        Some(conn) => DBusProxy::new(conn).await.ok(),
        None => None,
    };
    let mut sys_name_owner_stream: Option<NameOwnerChangedStream> = match sys_dbus_proxy.as_ref() {
        Some(proxy) => proxy.receive_name_owner_changed().await.ok(),
        None => None,
    };
    let (bt_coalesce_tx, bt_coalesce_rx) = async_channel::bounded::<()>(1);
    let mut last_bt_signal_refresh: Option<Instant> = None;
    let mut bt_refresh_pending = false;
    let mut bt_gaming_battery_pending = false;
    let mut upower_devices_stream = if daemon {
        match system_conn.as_ref() {
            Some(conn) => system::setup_upower_devices_stream(conn).await,
            None => None,
        }
    } else {
        None
    };
    let mut ppd_stream = match system_conn.as_ref() {
        Some(conn) => {
            system::setup_power_profiles(conn, &snapshot, wakeup_write_fd.as_deref()).await
        }
        None => None,
    };

    let dbus_proxy = if daemon {
        match session_conn.as_ref() {
            Some(conn) => DBusProxy::new(conn).await.ok(),
            None => None,
        }
    } else {
        None
    };
    let mut name_owner_stream: Option<NameOwnerChangedStream> = if daemon {
        match dbus_proxy.as_ref() {
            Some(proxy) => proxy.receive_name_owner_changed().await.ok(),
            None => None,
        }
    } else {
        None
    };

    let mut sni_reg_rx = if daemon {
        match session_conn.as_ref() {
            Some(conn) => Some(tray::setup_status_notifier_watcher(conn, &snapshot).await),
            None => None,
        }
    } else {
        None
    };
    let mut tray_owner_senders: HashMap<(String, String), String> = HashMap::new();
    let mut sni_signal_stream: Option<zbus::MessageStream> = if daemon {
        match session_conn.as_ref() {
            Some(conn) => tray::setup_sni_signal_stream(conn).await,
            None => None,
        }
    } else {
        None
    };
    let mut dbusmenu_signal_stream: Option<zbus::MessageStream> = if daemon {
        match session_conn.as_ref() {
            Some(conn) => tray::setup_dbusmenu_signal_stream(conn).await,
            None => None,
        }
    } else {
        None
    };

    let mut preferred_player: Option<String> = None;
    let mut mpris_stream: Option<PropertiesChangedStream> = if daemon {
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
        }
    } else {
        None
    };

    system::refresh_brightness(&snapshot, wakeup_write_fd.as_deref());
    system::refresh_datetime(system_conn.as_ref(), &snapshot, wakeup_write_fd.as_deref()).await;
    let mut wifi_tracker = network::WifiTracker::default();
    network::refresh_wifi(
        system_conn.as_ref(),
        &snapshot,
        wakeup_write_fd.as_deref(),
        &mut wifi_tracker,
        true,
    )
    .await;
    if let Some(conn) = system_conn.as_ref() {
        let online = network::query_nm_online(conn).await;
        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
            if snap.network_online != online {
                snap.network_online = online;
                true
            } else {
                false
            }
        });
    }
    let mut wifi_dev_stream: Option<PropertiesChangedStream> = None;
    let mut wifi_state_stream: Option<zbus::proxy::SignalStream<'static>> = None;
    let mut wired_dev_stream: Option<PropertiesChangedStream> = None;
    sync_wifi_device_streams(
        system_conn.as_ref(),
        &snapshot,
        &mut wifi_tracker,
        &mut wifi_dev_stream,
        &mut wifi_state_stream,
        &mut wired_dev_stream,
    )
    .await;
    let bt_op_state = bluetooth::BluetoothOpState::default();
    bluetooth::refresh_bluetooth(
        system_conn.as_ref(),
        &snapshot,
        wakeup_write_fd.as_deref(),
        &bt_op_state,
    )
    .await;
    if daemon {
        system::refresh_gaming_batteries(
            system_conn.as_ref(),
            &snapshot,
            wakeup_write_fd.as_deref(),
        )
        .await;
    }

    let (storage_tx, mut storage_rx) = if daemon {
        if let Some(sys) = system_conn.as_ref() {
            let (tx, rx) = async_channel::unbounded::<storage::StorageLoopEvent>();
            match storage::refresh_storage(sys).await {
                Ok((drives, volumes)) => {
                    update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                        snap.storage.drives = drives;
                        snap.storage.volumes = volumes;
                        snap.storage.initial_sync_done = true;
                        true
                    });
                }
                Err(err) => {
                    log::debug!("udisks2 initial refresh failed: {err}");
                    update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                        if !snap.storage.initial_sync_done {
                            snap.storage.initial_sync_done = true;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            storage::spawn_storage_watcher(sys.clone(), tx.clone());
            (Some(tx), Some(rx))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let mut storage_feedback_seq: u64 = 0;
    let mut fprint_actor = fprintd::FprintSettingsActor::new();
    let mut permission_stream: Option<zbus::MessageStream> = None;
    let mut fwupd_stream: Option<PropertiesChangedStream> = None;

    'main: loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                RuntimeCommand::Shutdown => break 'main,
                RuntimeCommand::Media(media_cmd) => {
                    if !daemon {
                        log::debug!("ignoring media command in settings-client mode");
                    } else {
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
                }
                RuntimeCommand::Tray(tray_cmd) => {
                    if !daemon {
                        log::debug!("ignoring tray command in settings-client mode");
                    } else {
                        tray::handle_tray_command(
                            session_conn.as_ref(),
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            tray_cmd,
                        )
                        .await;
                    }
                }
                RuntimeCommand::Polkit(mut polkit_cmd) => {
                    if !daemon {
                        log::debug!("ignoring polkit command in settings-client mode");
                    } else {
                        polkit::handle_polkit_command(
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &polkit_pending,
                            &polkit_helpers,
                            &polkit_helper_tx,
                            &mut polkit_cmd,
                        );
                    }
                }
                RuntimeCommand::System(sys_cmd) => {
                    system::handle_system_command(
                        system_conn.as_ref(),
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_ref(),
                        daemon,
                        &mut lid_inhibitor,
                        sys_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Network(net_cmd) => {
                    network::handle_network_command(
                        system_conn.as_ref(),
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_ref(),
                        &mut wifi_tracker,
                        net_cmd,
                    )
                    .await;
                    sync_wifi_device_streams(
                        system_conn.as_ref(),
                        &snapshot,
                        &mut wifi_tracker,
                        &mut wifi_dev_stream,
                        &mut wifi_state_stream,
                        &mut wired_dev_stream,
                    )
                    .await;
                }
                RuntimeCommand::Bluetooth(bt_cmd) => {
                    bluetooth::dispatch_bluetooth_command(
                        system_conn.as_ref(),
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_ref(),
                        &pending_pairing_replies,
                        &bt_op_state,
                        bt_cmd,
                    );
                }
                RuntimeCommand::Storage(storage_cmd) => {
                    dispatch_storage_command(
                        daemon,
                        system_interactive_conn.as_ref(),
                        storage_tx.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        &mut storage_feedback_seq,
                        storage_cmd,
                    );
                }
                RuntimeCommand::Printers(printer_cmd) => {
                    if !mode.supports_printers() {
                        log::debug!("ignoring printer command in daemon mode");
                    } else {
                        printers::spawn_printer_command(
                            system_interactive_conn.clone(),
                            Arc::clone(&snapshot),
                            wakeup_write_fd.clone(),
                            printer_cmd,
                        );
                    }
                }
                RuntimeCommand::Vpn(vpn_cmd) => {
                    if !mode.supports_vpn() {
                        log::debug!("ignoring vpn command in daemon mode");
                    } else {
                        vpn::spawn_vpn_command(
                            Arc::clone(&snapshot),
                            wakeup_write_fd.clone(),
                            vpn_cmd,
                        );
                    }
                }
                RuntimeCommand::Locale(locale_cmd) => {
                    dispatch_locale_command(
                        mode,
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_ref(),
                        locale_cmd,
                    );
                }
                RuntimeCommand::Fingerprint(fprint_cmd) => {
                    dispatch_fingerprint_command(
                        mode,
                        &mut fprint_actor,
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        fprint_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Permissions(perm_cmd) => {
                    handle_permission_runtime_command(
                        mode,
                        &mut session_conn,
                        &mut permission_stream,
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        perm_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Firmware(fw_cmd) => {
                    dispatch_firmware_command(
                        mode,
                        system_conn.as_ref(),
                        system_interactive_conn.as_ref(),
                        &mut fwupd_stream,
                        &snapshot,
                        wakeup_write_fd.as_ref(),
                        fw_cmd,
                    )
                    .await;
                }
                RuntimeCommand::Firewall(firewall_cmd) => {
                    dispatch_firewall_command(
                        mode,
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_ref(),
                        firewall_cmd,
                    );
                }
                RuntimeCommand::Sharing(sharing_cmd) => {
                    dispatch_sharing_command(
                        mode,
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_ref(),
                        sharing_cmd,
                    );
                }
            }
        }
        if let Some(rx) = sni_reg_rx.as_ref() {
            while let Ok((sender, service)) = rx.try_recv() {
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
        }

        while let Ok((cookie, session_id, event)) = polkit_helper_rx.try_recv() {
            polkit::handle_polkit_helper_event(
                &polkit_pending,
                &polkit_helpers,
                &snapshot,
                wakeup_write_fd.as_deref(),
                &polkit_helper_tx,
                cookie,
                Some(session_id),
                event,
            );
        }

        let event = future::or(
            async { LoopEvent::Cmd(cmd_rx.recv().await) },
            future::or(
                future::or(
                    async { LoopEvent::SniReg(recv_opt(&sni_reg_rx).await) },
                    future::or(
                        async { LoopEvent::SniSignal(next_opt(&mut sni_signal_stream).await) },
                        async {
                            LoopEvent::DbusMenuSignal(next_opt(&mut dbusmenu_signal_stream).await)
                        },
                    ),
                ),
                future::or(
                    async { LoopEvent::PolkitHelper(polkit_helper_rx.recv().await) },
                    future::or(
                        async { LoopEvent::Upower(next_opt(&mut upower_stream).await) },
                        future::or(
                            async {
                                LoopEvent::UpowerRoot(next_opt(&mut upower_root_stream).await)
                            },
                            future::or(
                                async {
                                    LoopEvent::NameOwner(next_opt(&mut name_owner_stream).await)
                                },
                                future::or(
                                    async { LoopEvent::Mpris(next_opt(&mut mpris_stream).await) },
                                    future::or(
                                        async {
                                            LoopEvent::Network(next_opt(&mut nm_stream).await)
                                        },
                                        future::or(
                                            future::or(
                                                future::or(
                                                    async {
                                                        LoopEvent::WifiDevice(
                                                            next_opt(&mut wifi_dev_stream).await,
                                                        )
                                                    },
                                                    async {
                                                        LoopEvent::WifiStateChanged(
                                                            next_opt(&mut wifi_state_stream).await,
                                                        )
                                                    },
                                                ),
                                                future::or(
                                                    async {
                                                        LoopEvent::NmVpnStateChanged(
                                                            next_opt(&mut nm_vpn_stream).await,
                                                        )
                                                    },
                                                    future::or(
                                                        async {
                                                            LoopEvent::NmActiveConnStateChanged(
                                                                next_opt(&mut nm_ac_stream).await,
                                                            )
                                                        },
                                                        async {
                                                            LoopEvent::WiredDevice(
                                                                next_opt(&mut wired_dev_stream)
                                                                    .await,
                                                            )
                                                        },
                                                    ),
                                                ),
                                            ),
                                            future::or(
                                                async {
                                                    LoopEvent::BtAdded(
                                                        next_opt(&mut bt_added_stream).await,
                                                    )
                                                },
                                                future::or(
                                                    async {
                                                        LoopEvent::BtRemoved(
                                                            next_opt(&mut bt_removed_stream).await,
                                                        )
                                                    },
                                                    future::or(
                                                        async {
                                                            LoopEvent::BtProps(
                                                                next_opt(&mut bt_props_stream)
                                                                    .await,
                                                            )
                                                        },
                                                        future::or(
                                                            future::or(
                                                                async {
                                                                    LoopEvent::SystemNameOwner(
                                                                        next_opt(
                                                                            &mut sys_name_owner_stream,
                                                                        )
                                                                        .await,
                                                                    )
                                                                },
                                                                async {
                                                                    LoopEvent::BtCoalesceTick(
                                                                        bt_coalesce_rx.recv().await,
                                                                    )
                                                                },
                                                            ),
                                                            future::or(
                                                                async {
                                                                    LoopEvent::UpowerDevices(
                                                                        next_opt(
                                                                            &mut upower_devices_stream,
                                                                        )
                                                                        .await,
                                                                    )
                                                                },
                                                            future::or(
                                                                async {
                                                                    LoopEvent::PowerProfiles(
                                                                        next_opt(&mut ppd_stream)
                                                                            .await,
                                                                    )
                                                                },
                                                                future::or(
                                                                    future::or(
                                                                        async {
                                                                            LoopEvent::Fwupd(
                                                                                next_opt(&mut fwupd_stream)
                                                                                    .await,
                                                                            )
                                                                        },
                                                                        async {
                                                                            LoopEvent::Storage(
                                                                                recv_opt(&storage_rx)
                                                                                    .await,
                                                                            )
                                                                        },
                                                                    ),
                                                                    future::or(
                                                                        async {
                                                                            LoopEvent::FprintEnroll(
                                                                                fprint_actor
                                                                                    .next_enroll_signal()
                                                                                    .await,
                                                                            )
                                                                        },
                                                                        async {
                                                                            LoopEvent::PermissionChanged(
                                                                                next_opt(
                                                                                    &mut permission_stream,
                                                                                )
                                                                                .await,
                                                                            )
                                                                        },
                                                                    ),
                                                                ),
                                                            ),
                                                        ),
                                                        ),
                                                    ),
                                                ),
                                            ),
                                        ),
                                    ),
                                ),
                            ),
                        ),
                    ),
                ),
            ),
        )
        .await;

        match event {
            LoopEvent::Cmd(Ok(RuntimeCommand::Shutdown)) | LoopEvent::Cmd(Err(_)) => break 'main,
            LoopEvent::Cmd(Ok(RuntimeCommand::Media(media_cmd))) => {
                if !daemon {
                    log::debug!("ignoring media command in settings-client mode");
                } else {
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
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Tray(tray_cmd))) => {
                if !daemon {
                    log::debug!("ignoring tray command in settings-client mode");
                } else {
                    tray::handle_tray_command(
                        session_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        tray_cmd,
                    )
                    .await;
                }
            }
            LoopEvent::SniReg(Some((sender, service))) => {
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
            LoopEvent::SniReg(None) => {
                sni_reg_rx = None;
            }
            LoopEvent::SniSignal(None) => {
                sni_signal_stream = None;
            }
            LoopEvent::SniSignal(Some(msg_res)) => {
                let dirty = drain_signal_targets(
                    msg_res,
                    &mut sni_signal_stream,
                    64,
                    tray::is_relevant_sni_signal,
                    "sni",
                )
                .await;
                if let Some(conn) = session_conn.as_ref() {
                    for (sender, object_path) in dirty {
                        tray::refresh_sni_item_from_signal(
                            conn,
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &tray_owner_senders,
                            &sender,
                            &object_path,
                        )
                        .await;
                    }
                }
            }
            LoopEvent::DbusMenuSignal(None) => {
                dbusmenu_signal_stream = None;
            }
            LoopEvent::DbusMenuSignal(Some(msg_res)) => {
                let dirty = drain_signal_targets(
                    msg_res,
                    &mut dbusmenu_signal_stream,
                    32,
                    tray::is_relevant_dbusmenu_signal,
                    "dbusmenu",
                )
                .await;
                if let Some(conn) = session_conn.as_ref() {
                    for (sender, object_path) in dirty {
                        tray::handle_dbusmenu_signal(
                            conn,
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &tray_owner_senders,
                            &sender,
                            &object_path,
                        )
                        .await;
                    }
                }
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Polkit(mut polkit_cmd))) => {
                if !daemon {
                    log::debug!("ignoring polkit command in settings-client mode");
                } else {
                    polkit::handle_polkit_command(
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        &polkit_pending,
                        &polkit_helpers,
                        &polkit_helper_tx,
                        &mut polkit_cmd,
                    );
                }
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::System(sys_cmd))) => {
                system::handle_system_command(
                    system_conn.as_ref(),
                    system_interactive_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_ref(),
                    daemon,
                    &mut lid_inhibitor,
                    sys_cmd,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Network(net_cmd))) => {
                network::handle_network_command(
                    system_conn.as_ref(),
                    system_interactive_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_ref(),
                    &mut wifi_tracker,
                    net_cmd,
                )
                .await;
                sync_wifi_device_streams(
                    system_conn.as_ref(),
                    &snapshot,
                    &mut wifi_tracker,
                    &mut wifi_dev_stream,
                    &mut wifi_state_stream,
                    &mut wired_dev_stream,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Bluetooth(bt_cmd))) => {
                bluetooth::dispatch_bluetooth_command(
                    system_conn.as_ref(),
                    system_interactive_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_ref(),
                    &pending_pairing_replies,
                    &bt_op_state,
                    bt_cmd,
                );
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Storage(storage_cmd))) => {
                dispatch_storage_command(
                    daemon,
                    system_interactive_conn.as_ref(),
                    storage_tx.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut storage_feedback_seq,
                    storage_cmd,
                );
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Printers(printer_cmd))) => {
                if !mode.supports_printers() {
                    log::debug!("ignoring printer command in daemon mode");
                } else {
                    printers::spawn_printer_command(
                        system_interactive_conn.clone(),
                        Arc::clone(&snapshot),
                        wakeup_write_fd.clone(),
                        printer_cmd,
                    );
                }
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Vpn(vpn_cmd))) => {
                if !mode.supports_vpn() {
                    log::debug!("ignoring vpn command in daemon mode");
                } else {
                    vpn::spawn_vpn_command(Arc::clone(&snapshot), wakeup_write_fd.clone(), vpn_cmd);
                }
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Locale(locale_cmd))) => {
                dispatch_locale_command(
                    mode,
                    system_interactive_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_ref(),
                    locale_cmd,
                );
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Fingerprint(fprint_cmd))) => {
                dispatch_fingerprint_command(
                    mode,
                    &mut fprint_actor,
                    system_interactive_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    fprint_cmd,
                )
                .await;
            }
            LoopEvent::FprintEnroll(None) => {
                fprint_actor
                    .handle_enroll_stream_closed(
                        system_interactive_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                    )
                    .await;
            }
            LoopEvent::FprintEnroll(Some(Err(err))) => {
                log::debug!("fprintd EnrollStatus stream error: {err}");
            }
            LoopEvent::FprintEnroll(Some(Ok(msg))) => {
                if let Some(conn) = system_interactive_conn.as_ref() {
                    fprint_actor
                        .handle_enroll_signal(msg, conn, &snapshot, wakeup_write_fd.as_deref())
                        .await;
                }
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Permissions(perm_cmd))) => {
                handle_permission_runtime_command(
                    mode,
                    &mut session_conn,
                    &mut permission_stream,
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    perm_cmd,
                )
                .await;
            }
            LoopEvent::PermissionChanged(None) => {
                permission_stream = None;
            }
            LoopEvent::PermissionChanged(Some(Err(err))) => {
                log::debug!("permission store signal error: {err}");
            }
            LoopEvent::PermissionChanged(Some(Ok(msg))) => {
                permissions::apply_changed_signal(msg, &snapshot, wakeup_write_fd.as_deref());
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Firmware(fw_cmd))) => {
                dispatch_firmware_command(
                    mode,
                    system_conn.as_ref(),
                    system_interactive_conn.as_ref(),
                    &mut fwupd_stream,
                    &snapshot,
                    wakeup_write_fd.as_ref(),
                    fw_cmd,
                )
                .await;
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Firewall(firewall_cmd))) => {
                dispatch_firewall_command(
                    mode,
                    system_interactive_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_ref(),
                    firewall_cmd,
                );
            }
            LoopEvent::Cmd(Ok(RuntimeCommand::Sharing(sharing_cmd))) => {
                dispatch_sharing_command(
                    mode,
                    system_interactive_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_ref(),
                    sharing_cmd,
                );
            }
            LoopEvent::PolkitHelper(Ok((cookie, session_id, event))) => {
                polkit::handle_polkit_helper_event(
                    &polkit_pending,
                    &polkit_helpers,
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &polkit_helper_tx,
                    cookie,
                    Some(session_id),
                    event,
                );
            }
            LoopEvent::PolkitHelper(Err(_)) => {}
            LoopEvent::Upower(None) => {
                upower_stream = None;
            }
            LoopEvent::Upower(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.interface_name == system::UPOWER_IFACE_NAME {
                        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                            apply_upower_properties(
                                &mut snap.battery,
                                args.changed_properties.iter().map(|(k, v)| (*k, v)),
                            )
                        });
                    }
                }
            }
            LoopEvent::UpowerRoot(None) => {
                upower_root_stream = None;
            }
            LoopEvent::UpowerRoot(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.interface_name == system::UPOWER_ROOT_IFACE_NAME {
                        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                            apply_upower_root_properties(
                                &mut snap.upower_root,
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
            LoopEvent::Network(None) => {
                nm_stream = None;
            }
            LoopEvent::Network(Some(_)) => {
                network::refresh_wifi(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut wifi_tracker,
                    false,
                )
                .await;
                if let Some(conn) = system_conn.as_ref() {
                    let online = network::query_nm_online(conn).await;
                    update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                        let was_online = snap.network_online;
                        if was_online != online {
                            snap.network_online = online;
                            if !was_online && online {
                                snap.network_reconnect_seq =
                                    snap.network_reconnect_seq.wrapping_add(1);
                            }
                            true
                        } else {
                            false
                        }
                    });
                }
                sync_wifi_device_streams(
                    system_conn.as_ref(),
                    &snapshot,
                    &mut wifi_tracker,
                    &mut wifi_dev_stream,
                    &mut wifi_state_stream,
                    &mut wired_dev_stream,
                )
                .await;
            }
            LoopEvent::WifiDevice(None) => {
                wifi_dev_stream = None;
            }
            LoopEvent::WifiDevice(Some(signal)) => {
                let clear_scanning = signal
                    .args()
                    .ok()
                    .is_some_and(|args| args.changed_properties().contains_key("LastScan"));
                network::refresh_wifi(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut wifi_tracker,
                    clear_scanning,
                )
                .await;
            }
            LoopEvent::WifiStateChanged(None) => {
                wifi_state_stream = None;
            }
            LoopEvent::WifiStateChanged(Some(msg)) => {
                if network::handle_wifi_state_changed_signal(
                    &msg,
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut wifi_tracker,
                ) {
                    network::refresh_wifi(
                        system_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                        &mut wifi_tracker,
                        false,
                    )
                    .await;
                }
            }
            LoopEvent::NmVpnStateChanged(None) => {
                nm_vpn_stream = None;
            }
            LoopEvent::NmVpnStateChanged(Some(Err(err))) => {
                log::debug!("nm vpn signal stream error: {err}");
            }
            LoopEvent::NmVpnStateChanged(Some(Ok(msg))) => {
                network::handle_nm_vpn_state_changed_signal(
                    &msg,
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                );
                network::refresh_wifi(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut wifi_tracker,
                    false,
                )
                .await;
            }
            LoopEvent::NmActiveConnStateChanged(None) => {
                nm_ac_stream = None;
            }
            LoopEvent::NmActiveConnStateChanged(Some(Err(err))) => {
                log::debug!("nm active conn signal stream error: {err}");
            }
            LoopEvent::NmActiveConnStateChanged(Some(Ok(msg))) => {
                network::handle_nm_active_conn_state_changed_signal(
                    &msg,
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                );
                network::refresh_wifi(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut wifi_tracker,
                    false,
                )
                .await;
            }
            LoopEvent::WiredDevice(None) => {
                wired_dev_stream = None;
            }
            LoopEvent::WiredDevice(Some(_)) => {
                network::refresh_wifi(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                    &mut wifi_tracker,
                    false,
                )
                .await;
            }
            LoopEvent::BtAdded(None) => {
                bt_added_stream = None;
            }
            LoopEvent::BtAdded(Some(_)) => {
                match bt_signal_refresh_delay(&mut last_bt_signal_refresh, Instant::now()) {
                    None => {
                        bt_refresh_pending = false;
                        bluetooth::refresh_bluetooth(
                            system_conn.as_ref(),
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &bt_op_state,
                        )
                        .await;
                    }
                    Some(delay) => {
                        schedule_bt_coalesce_tick(&mut bt_refresh_pending, &bt_coalesce_tx, delay);
                    }
                }
            }
            LoopEvent::BtRemoved(None) => {
                bt_removed_stream = None;
            }
            LoopEvent::BtRemoved(Some(_)) => {
                match bt_signal_refresh_delay(&mut last_bt_signal_refresh, Instant::now()) {
                    None => {
                        bt_refresh_pending = false;
                        bluetooth::refresh_bluetooth(
                            system_conn.as_ref(),
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &bt_op_state,
                        )
                        .await;
                    }
                    Some(delay) => {
                        schedule_bt_coalesce_tick(&mut bt_refresh_pending, &bt_coalesce_tx, delay);
                    }
                }
            }
            LoopEvent::BtProps(None) => {
                bt_props_stream = None;
            }
            LoopEvent::BtProps(Some(Err(err))) => {
                log::debug!("bluez properties stream error: {err}");
            }
            LoopEvent::BtProps(Some(Ok(msg))) => {
                if bluetooth::should_refresh_bluetooth_for_props_msg(&msg) {
                    let needs_gaming = daemon && bluetooth::is_gaming_battery_bt_props_msg(&msg);
                    if bluetooth::is_critical_bt_props_msg(&msg) {
                        last_bt_signal_refresh = Some(Instant::now());
                        bt_refresh_pending = false;
                        bluetooth::refresh_bluetooth(
                            system_conn.as_ref(),
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &bt_op_state,
                        )
                        .await;
                        if needs_gaming || bt_gaming_battery_pending {
                            bt_gaming_battery_pending = false;
                            system::refresh_gaming_batteries(
                                system_conn.as_ref(),
                                &snapshot,
                                wakeup_write_fd.as_deref(),
                            )
                            .await;
                        }
                    } else {
                        match bt_signal_refresh_delay(&mut last_bt_signal_refresh, Instant::now()) {
                            None => {
                                bt_refresh_pending = false;
                                bluetooth::refresh_bluetooth(
                                    system_conn.as_ref(),
                                    &snapshot,
                                    wakeup_write_fd.as_deref(),
                                    &bt_op_state,
                                )
                                .await;
                                if needs_gaming || bt_gaming_battery_pending {
                                    bt_gaming_battery_pending = false;
                                    system::refresh_gaming_batteries(
                                        system_conn.as_ref(),
                                        &snapshot,
                                        wakeup_write_fd.as_deref(),
                                    )
                                    .await;
                                }
                            }
                            Some(delay) => {
                                bt_gaming_battery_pending |= needs_gaming;
                                schedule_bt_coalesce_tick(
                                    &mut bt_refresh_pending,
                                    &bt_coalesce_tx,
                                    delay,
                                );
                            }
                        }
                    }
                }
            }
            LoopEvent::SystemNameOwner(None) => {
                sys_name_owner_stream = None;
            }
            LoopEvent::SystemNameOwner(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.name().as_str() == crate::bluetooth::BLUEZ_DEST {
                        if args.new_owner().is_some() {
                            if let Some(conn) = system_conn.as_ref() {
                                let (added, removed) =
                                    bluetooth::setup_bluetooth_streams(conn).await;
                                bt_added_stream = added;
                                bt_removed_stream = removed;
                                bt_props_stream =
                                    bluetooth::setup_bluetooth_props_stream(conn).await;
                            }
                            bt_op_state.clear_discovery_owned();
                            if mode == DbusMode::SettingsClient {
                                bluez_agent_registered = bluetooth::register_bluez_agent(
                                    system_interactive_conn.as_ref().or(system_conn.as_ref()),
                                    &snapshot,
                                    wakeup_write_fd.clone(),
                                    pending_pairing_replies.clone(),
                                )
                                .await;
                            }
                            bluetooth::refresh_bluetooth(
                                system_conn.as_ref(),
                                &snapshot,
                                wakeup_write_fd.as_deref(),
                                &bt_op_state,
                            )
                            .await;
                            last_bt_signal_refresh = Some(Instant::now());
                            bt_refresh_pending = false;
                        } else {
                            pending_pairing_replies
                                .cancel_all(&snapshot, wakeup_write_fd.as_deref());
                            bt_op_state.clear_discovery_owned();
                            bt_refresh_pending = false;
                            bt_gaming_battery_pending = false;
                            bluetooth::refresh_bluetooth(
                                system_conn.as_ref(),
                                &snapshot,
                                wakeup_write_fd.as_deref(),
                                &bt_op_state,
                            )
                            .await;
                        }
                    }
                }
            }
            LoopEvent::BtCoalesceTick(Ok(())) => {
                if bt_refresh_pending || bt_gaming_battery_pending {
                    if bt_refresh_pending {
                        bt_refresh_pending = false;
                        last_bt_signal_refresh = Some(Instant::now());
                        bluetooth::refresh_bluetooth(
                            system_conn.as_ref(),
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                            &bt_op_state,
                        )
                        .await;
                    }
                    if bt_gaming_battery_pending {
                        bt_gaming_battery_pending = false;
                        system::refresh_gaming_batteries(
                            system_conn.as_ref(),
                            &snapshot,
                            wakeup_write_fd.as_deref(),
                        )
                        .await;
                    }
                }
            }
            LoopEvent::BtCoalesceTick(Err(_)) => {}
            LoopEvent::UpowerDevices(None) => {
                upower_devices_stream = None;
            }
            LoopEvent::UpowerDevices(Some(Err(err))) => {
                log::debug!("upower devices stream error: {err}");
            }
            LoopEvent::UpowerDevices(Some(Ok(msg))) => {
                if system::should_refresh_gaming_batteries(&msg) {
                    system::refresh_gaming_batteries(
                        system_conn.as_ref(),
                        &snapshot,
                        wakeup_write_fd.as_deref(),
                    )
                    .await;
                }
            }
            LoopEvent::PowerProfiles(None) => {
                ppd_stream = None;
            }
            LoopEvent::PowerProfiles(Some(_)) => {
                system::refresh_power_profile(
                    system_conn.as_ref(),
                    &snapshot,
                    wakeup_write_fd.as_deref(),
                )
                .await;
            }
            LoopEvent::Fwupd(None) => {
                fwupd_stream = None;
            }
            LoopEvent::Fwupd(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.interface_name == fwupd::FWUPD_IFACE_NAME {
                        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                            fwupd::apply_fwupd_properties(
                                &mut snap.firmware,
                                args.changed_properties.iter().map(|(k, v)| (*k, v)),
                            )
                        });
                    }
                }
            }
            LoopEvent::Storage(None) => {
                storage_rx = None;
            }
            LoopEvent::Storage(Some(storage::StorageLoopEvent::ObjectsChanged)) => {
                if let Some(sys) = system_conn.as_ref() {
                    match storage::refresh_storage(sys).await {
                        Ok((drives, volumes)) => {
                            update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                                if snap.storage.drives != drives || snap.storage.volumes != volumes
                                {
                                    snap.storage.drives = drives;
                                    snap.storage.volumes = volumes;
                                    true
                                } else {
                                    false
                                }
                            });
                        }
                        Err(err) => {
                            log::debug!("udisks2 refresh failed: {err}");
                        }
                    }
                }
            }
            LoopEvent::Storage(Some(storage::StorageLoopEvent::OpFinished(kind))) => {
                let refreshed = match system_conn.as_ref() {
                    Some(sys) => match storage::refresh_storage(sys).await {
                        Ok(res) => Some(res),
                        Err(err) => {
                            log::debug!("udisks2 post-op refresh failed: {err}");
                            None
                        }
                    },
                    None => None,
                };
                storage_feedback_seq += 1;
                let seq = storage_feedback_seq;
                update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
                    if let Some((drives, volumes)) = refreshed {
                        snap.storage.drives = drives;
                        snap.storage.volumes = volumes;
                    }
                    snap.storage.push_feedback(StorageOpFeedback { seq, kind });
                    true
                });
            }
        }
    }

    fprint_actor
        .shutdown(system_interactive_conn.as_ref())
        .await;
    drop(lid_inhibitor);
    if bt_op_state.take_discovery_owned() {
        let adapter_path = snapshot
            .lock()
            .map(|s| s.bluetooth.adapter_path.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone());
        if let (Some(conn), Some(path)) = (system_conn.as_ref(), adapter_path.as_deref()) {
            let _ = conn
                .call_method(
                    Some(crate::bluetooth::BLUEZ_DEST),
                    path,
                    Some(crate::bluetooth::BLUEZ_ADAPTER_IFACE),
                    "StopDiscovery",
                    &(),
                )
                .await;
        }
    }
    if bluez_agent_registered {
        bluetooth::unregister_bluez_agent(
            system_interactive_conn.as_ref().or(system_conn.as_ref()),
            &pending_pairing_replies,
            &snapshot,
            wakeup_write_fd.as_deref(),
        )
        .await;
    } else {
        pending_pairing_replies.cancel_all(&snapshot, wakeup_write_fd.as_deref());
    }
    polkit::cancel_all_pending_polkit(
        &polkit_pending,
        &polkit_helpers,
        &snapshot,
        wakeup_write_fd.as_deref(),
    );
    if let (Some(conn), Some(session_id)) = (system_conn.as_ref(), polkit_session_id.as_deref()) {
        polkit::unregister_polkit_agent(conn, session_id).await;
    }
}

async fn sync_wifi_device_streams(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wifi_tracker: &mut network::WifiTracker,
    wifi_dev_stream: &mut Option<PropertiesChangedStream>,
    wifi_state_stream: &mut Option<zbus::proxy::SignalStream<'static>>,
    wired_dev_stream: &mut Option<PropertiesChangedStream>,
) {
    let (current_dev_path, current_wired_path) = snapshot
        .lock()
        .map(|s| (s.wifi.device_path.clone(), s.wifi.wired.device_path.clone()))
        .unwrap_or_else(|poisoned| {
            let guard = poisoned.into_inner();
            (guard.wifi.device_path.clone(), guard.wifi.wired.device_path.clone())
        });
    if current_dev_path != wifi_tracker.device_path {
        wifi_tracker.device_path = current_dev_path.clone();
        *wifi_dev_stream = None;
        *wifi_state_stream = None;
    }
    if let (Some(conn), Some(dev_path)) = (system_conn, current_dev_path.as_deref()) {
        if wifi_dev_stream.is_none() {
            *wifi_dev_stream = network::setup_wifi_device_stream(conn, dev_path).await;
        }
        if wifi_state_stream.is_none() {
            *wifi_state_stream = network::setup_wifi_state_stream(conn, dev_path).await;
        }
    } else {
        *wifi_dev_stream = None;
        *wifi_state_stream = None;
    }
    if current_wired_path != wifi_tracker.wired_device_path {
        wifi_tracker.wired_device_path = current_wired_path.clone();
        *wired_dev_stream = None;
    }
    if let (Some(conn), Some(wired_path)) = (system_conn, current_wired_path.as_deref()) {
        if wired_dev_stream.is_none() {
            *wired_dev_stream = network::setup_wired_device_stream(conn, wired_path).await;
        }
    } else {
        *wired_dev_stream = None;
    }
}

fn dispatch_storage_command(
    daemon: bool,
    system_conn: Option<&Connection>,
    storage_tx: Option<&async_channel::Sender<storage::StorageLoopEvent>>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    storage_feedback_seq: &mut u64,
    cmd: StorageCommand,
) {
    if !daemon {
        log::debug!("ignoring storage command in settings-client mode");
        return;
    }
    let (Some(sys), Some(tx)) = (system_conn, storage_tx) else {
        if matches!(cmd, StorageCommand::Refresh) {
            return;
        }
        *storage_feedback_seq += 1;
        let seq = *storage_feedback_seq;
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            let Some((err_obj, err_name)) = storage::storage_command_error_target(
                &cmd,
                &snap.storage.drives,
                &snap.storage.volumes,
            ) else {
                return false;
            };
            snap.storage.push_feedback(StorageOpFeedback {
                seq,
                kind: StorageFeedbackKind::Error {
                    object_path: err_obj,
                    target_name: err_name,
                    message: "System D-Bus unavailable".to_string(),
                },
            });
            true
        });
        return;
    };
    let (drives, volumes) = snapshot
        .lock()
        .map(|s| (s.storage.drives.clone(), s.storage.volumes.clone()))
        .unwrap_or_else(|poisoned| {
            let guard = poisoned.into_inner();
            (guard.storage.drives.clone(), guard.storage.volumes.clone())
        });
    storage::spawn_storage_command(sys.clone(), cmd, drives, volumes, tx.clone());
}

fn dispatch_locale_command(
    mode: DbusMode,
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    cmd: LocaleCommand,
) {
    if !mode.supports_locale() {
        log::debug!("ignoring locale command in daemon mode");
    } else {
        locale::spawn_locale_command(
            system_conn.cloned(),
            Arc::clone(snapshot),
            wakeup_write_fd.cloned(),
            cmd,
        );
    }
}

async fn dispatch_fingerprint_command(
    mode: DbusMode,
    actor: &mut fprintd::FprintSettingsActor,
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: FingerprintCommand,
) {
    if !mode.supports_fingerprint() {
        log::debug!("ignoring fingerprint command in daemon mode");
        return;
    }
    actor
        .handle_command(system_conn, snapshot, wakeup_write_fd, cmd)
        .await;
}

async fn handle_permission_runtime_command(
    mode: DbusMode,
    session_conn: &mut Option<Connection>,
    permission_stream: &mut Option<zbus::MessageStream>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: PermissionCommand,
) {
    if !mode.supports_permissions() {
        log::debug!("ignoring permission command in daemon mode");
        return;
    }
    if session_conn.is_none() {
        match connect_session_bus().await {
            Ok(conn) => *session_conn = Some(conn),
            Err(err) => {
                log::debug!("session D-Bus unavailable for permission store: {err}");
            }
        }
    }
    let Some(conn) = session_conn.as_ref() else {
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            let prev = snap.permissions.clone();
            snap.permissions.initialized = true;
            snap.permissions.available = false;
            snap.permissions.busy = false;
            snap.permissions.last_error = None;
            snap.permissions != prev
        });
        return;
    };
    if permission_stream.is_none() {
        *permission_stream = permissions::setup_changed_stream(conn).await;
    }
    permissions::handle_command(conn, snapshot, wakeup_write_fd, cmd).await;
}

async fn dispatch_firmware_command(
    mode: DbusMode,
    system_conn: Option<&Connection>,
    system_interactive_conn: Option<&Connection>,
    fwupd_stream: &mut Option<PropertiesChangedStream>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    cmd: FirmwareCommand,
) {
    if !mode.supports_firmware() {
        log::debug!("ignoring firmware command in daemon mode");
        return;
    }
    if fwupd_stream.is_none() {
        if let Some(conn) = system_conn {
            *fwupd_stream = fwupd::setup_fwupd_stream(conn).await;
        }
    }
    fwupd::spawn_fwupd_command(
        system_interactive_conn.cloned(),
        Arc::clone(snapshot),
        wakeup_write_fd.cloned(),
        cmd,
    );
}

fn dispatch_firewall_command(
    mode: DbusMode,
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    cmd: FirewallCommand,
) {
    if !mode.supports_firewall() {
        log::debug!("ignoring firewall command in daemon mode");
    } else {
        firewall::spawn_firewall_command(
            system_conn.cloned(),
            Arc::clone(snapshot),
            wakeup_write_fd.cloned(),
            cmd,
        );
    }
}

fn dispatch_sharing_command(
    mode: DbusMode,
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    cmd: SharingCommand,
) {
    if !mode.supports_sharing() {
        log::debug!("ignoring sharing command in daemon mode");
    } else {
        sharing::spawn_sharing_command(
            system_conn.cloned(),
            Arc::clone(snapshot),
            wakeup_write_fd.cloned(),
            cmd,
        );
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

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{battery::BatteryStatus, pam::current_username, polkit::PolkitRequest},
        mpris::assemble_selected_mpris_state,
        polkit::{
            cancel_all_pending_polkit, extract_unix_user_uid, handle_polkit_command,
            handle_polkit_helper_event, resolve_identity_username, ActivePolkitHelpers,
            PendingPolkitMap,
        },
        tray::pick_best_icon_pixmap,
    };

    #[test]
    fn dbus_snapshot_defaults_are_empty_and_absent() {
        let snap = DbusSnapshot::default();
        assert!(!snap.battery.is_present);
        assert_eq!(snap.battery.status, BatteryStatus::Unknown);
        assert_eq!(snap.upower_root, UpowerRootState::default());
        assert!(!snap.upower_root.synced);
        assert_eq!(snap.power_capabilities, PowerCapabilities::default());
        assert_eq!(snap.last_power_error, None);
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
        assert_eq!(snap.power_profile, PowerProfileState::default());
        assert!(!snap.power_profile.available);
        assert!(snap.power_profile.active.is_empty());
        assert!(snap.power_profile.profiles.is_empty());
        assert_eq!(snap.datetime, DateTimeState::default());
        assert_eq!(snap.wifi, WifiState::default());
        assert!(!snap.wifi.available);
        assert!(!snap.wifi.enabled);
        assert_eq!(snap.wifi.device_path, None);
        assert_eq!(snap.wifi.active_ssid, None);
        assert!(snap.wifi.saved_ssids.is_empty());
        assert!(snap.wifi.access_points.is_empty());
        assert_eq!(snap.wifi.last_error, None);
        assert_eq!(snap.bluetooth, BluetoothState::default());
        assert!(!snap.bluetooth.available);
        assert!(!snap.bluetooth.powered);
        assert!(!snap.bluetooth.discovering);
        assert_eq!(snap.bluetooth.adapter_path, None);
        assert!(snap.bluetooth.devices.is_empty());
        assert_eq!(snap.bluetooth.last_error, None);
        assert_eq!(snap.bluetooth.pending_pairing, None);
        assert_eq!(snap.storage, StorageState::default());
        assert!(!snap.storage.initial_sync_done);
        assert!(snap.storage.drives.is_empty());
        assert!(snap.storage.volumes.is_empty());
        assert!(snap.storage.recent_feedback.is_empty());
        assert!(snap.gaming_batteries.is_empty());
        assert_eq!(snap.permissions, PermissionsState::default());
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
        let helpers: ActivePolkitHelpers = Arc::new(Mutex::new(HashMap::new()));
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

        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-1".to_string(),
            None,
            PolkitHelperEvent::Finished(Err(Some("Authentication failure".to_string()))),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.polkit.active.is_some());
            assert_eq!(snap.polkit.last_error.as_deref(), Some("Authentication failure"));
            assert_eq!(snap.polkit.error_seq, 1);
        }
        assert!(rx1.try_recv().is_err());

        // Second identical error still increments error_seq.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-1".to_string(),
            None,
            PolkitHelperEvent::Finished(Err(Some("Authentication failure".to_string()))),
        );
        assert_eq!(snapshot.lock().unwrap().polkit.error_seq, 2);

        // Success clears active & last_error and resolves BeginAuthentication.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-1".to_string(),
            None,
            PolkitHelperEvent::Finished(Ok(())),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.polkit.active, None);
            assert_eq!(snap.polkit.prompt, None);
            assert_eq!(snap.polkit.info_message, None);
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
        handle_polkit_command(&snapshot, None, &pending, &helpers, &helper_tx, &mut cancel_cmd);
        assert_eq!(snapshot.lock().unwrap().polkit.active, None);
        assert_eq!(snapshot.lock().unwrap().polkit.prompt, None);
        assert_eq!(snapshot.lock().unwrap().polkit.info_message, None);
        assert!(matches!(rx2.try_recv(), Ok(Err(PolkitError::Cancelled(_)))));
    }

    #[test]
    fn polkit_helper_event_updates_prompt_info_and_error_seq() {
        use crate::polkit::PolkitPrompt;

        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let pending: PendingPolkitMap = Arc::new(Mutex::new(HashMap::new()));
        let helpers: ActivePolkitHelpers = Arc::new(Mutex::new(HashMap::new()));
        let (helper_tx, _helper_rx) = async_channel::unbounded();

        let (tx, rx) = async_channel::bounded(1);
        pending
            .lock()
            .unwrap()
            .insert("cookie-stream".to_string(), tx);
        snapshot.lock().unwrap().polkit.active = Some(PolkitRequest {
            cookie: "cookie-stream".to_string(),
            action_id: "org.example.action".to_string(),
            message: "Authenticate".to_string(),
            username: "alice".to_string(),
        });
        snapshot.lock().unwrap().polkit.last_error = Some("Stale error".to_string());

        // Info sets info_message and clears previous last_error.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Info("Touch security key".to_string()),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.polkit.info_message.as_deref(), Some("Touch security key"));
            assert_eq!(snap.polkit.last_error, None);
            assert_eq!(snap.polkit.prompt_seq, 0);
            assert_eq!(snap.polkit.error_seq, 0);
        }

        // Prompt sets prompt with allow_empty_submit = true and bumps prompt_seq.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Prompt {
                message: "Verification code: ".to_string(),
                echo_visible: true,
            },
        );
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(
                snap.polkit.prompt,
                Some(PolkitPrompt {
                    message: "Verification code: ".to_string(),
                    echo_visible: true,
                    allow_empty_submit: true,
                })
            );
            assert_eq!(snap.polkit.prompt_seq, 1);
            assert_eq!(snap.polkit.info_message.as_deref(), Some("Touch security key"));
        }

        // Error sets last_error and increments error_seq.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Error("Invalid code".to_string()),
        );
        assert_eq!(snapshot.lock().unwrap().polkit.last_error.as_deref(), Some("Invalid code"));
        assert_eq!(snapshot.lock().unwrap().polkit.error_seq, 1);

        // Finished(Err(None)) clears prompt and info_message without double-incrementing error_seq.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Finished(Err(None)),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert!(snap.polkit.active.is_some());
            assert_eq!(snap.polkit.prompt, None);
            assert_eq!(snap.polkit.info_message, None);
            assert_eq!(snap.polkit.last_error.as_deref(), Some("Invalid code"));
            assert_eq!(snap.polkit.error_seq, 1);
        }

        // Mismatched cookie and stale session_id are ignored.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "other-cookie".to_string(),
            None,
            PolkitHelperEvent::Info("Ignored".to_string()),
        );
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-stream".to_string(),
            Some(42),
            PolkitHelperEvent::Error("Stale session".to_string()),
        );
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.polkit.info_message, None);
            assert_eq!(snap.polkit.last_error.as_deref(), Some("Invalid code"));
            assert_eq!(snap.polkit.error_seq, 1);
        }

        // cancel_all_pending_polkit clears prompt/info/error/active and cancels pending rx.
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Info("Waiting...".to_string()),
        );
        handle_polkit_helper_event(
            &pending,
            &helpers,
            &snapshot,
            None,
            &helper_tx,
            "cookie-stream".to_string(),
            None,
            PolkitHelperEvent::Prompt { message: "Password: ".to_string(), echo_visible: false },
        );
        cancel_all_pending_polkit(&pending, &helpers, &snapshot, None);
        {
            let snap = snapshot.lock().unwrap();
            assert_eq!(snap.polkit.active, None);
            assert_eq!(snap.polkit.prompt, None);
            assert_eq!(snap.polkit.info_message, None);
            assert_eq!(snap.polkit.last_error, None);
        }
        assert!(matches!(rx.try_recv(), Ok(Err(PolkitError::Cancelled(_)))));
    }

    #[test]
    fn wakeup_pipe_notifies_and_drains() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_read_fd: Some(read_fd),
            wakeup_write_fd: None,
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            pending_pairing_replies: bluetooth::PendingPairingReplies::new(),
            session_worker: None,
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
            wakeup_write_fd: None,
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            pending_pairing_replies: bluetooth::PendingPairingReplies::new(),
            session_worker: None,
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
            wakeup_write_fd: None,
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            pending_pairing_replies: bluetooth::PendingPairingReplies::new(),
            session_worker: None,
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

    #[test]
    fn dbus_mode_settings_client_distinguishes_daemon_features() {
        assert_ne!(DbusMode::Daemon, DbusMode::SettingsClient);
        assert!(DbusMode::Daemon.owns_daemon_services());
        assert!(!DbusMode::SettingsClient.owns_daemon_services());
    }

    #[test]
    fn dbus_snapshot_default_printers_is_uninitialized() {
        let snap = DbusSnapshot::default();
        assert_eq!(snap.printers, PrintersState::default());
        assert_eq!(
            snap.printers.service_status,
            crate::printers::PrintersServiceStatus::Uninitialized
        );
        assert_eq!(snap.printers.cups_pk_helper_available, None);
        assert!(snap.printers.printers.is_empty());
        assert!(snap.printers.jobs.is_empty());
        assert!(!snap.printers.discovering);
        assert!(!snap.printers.ppds_loading);
        assert!(!snap.printers.busy);
        assert_eq!(snap.printers.last_error, None);
        assert_eq!(snap.printers.last_notice, None);
    }

    #[test]
    fn dbus_mode_supports_printers_only_in_settings_client() {
        assert!(DbusMode::SettingsClient.supports_printers());
        assert!(!DbusMode::Daemon.supports_printers());
    }

    #[test]
    fn settings_client_mode_supports_vpn_and_daemon_does_not() {
        assert!(DbusMode::SettingsClient.supports_vpn());
        assert!(!DbusMode::Daemon.supports_vpn());
        assert_eq!(DbusSnapshot::default().vpn, VpnServicesState::default());
    }

    #[test]
    fn dbus_mode_supports_locale_only_in_settings_client() {
        assert!(DbusMode::SettingsClient.supports_locale());
        assert!(!DbusMode::Daemon.supports_locale());
        assert_eq!(DbusSnapshot::default().locale, LocaleState::default());
    }

    #[test]
    fn dbus_mode_supports_fingerprint_only_in_settings_client() {
        assert!(DbusMode::SettingsClient.supports_fingerprint());
        assert!(!DbusMode::Daemon.supports_fingerprint());
        assert_eq!(DbusSnapshot::default().fingerprint, FingerprintState::default());
    }

    #[test]
    fn dbus_mode_supports_permissions_only_in_settings_client() {
        assert!(DbusMode::SettingsClient.supports_permissions());
        assert!(!DbusMode::Daemon.supports_permissions());
        assert_eq!(DbusSnapshot::default().permissions, PermissionsState::default());
    }

    #[test]
    fn dbus_mode_supports_firmware_only_in_settings_client() {
        assert!(DbusMode::SettingsClient.supports_firmware());
        assert!(!DbusMode::Daemon.supports_firmware());
        assert_eq!(DbusSnapshot::default().firmware, FirmwareState::default());
    }

    #[test]
    fn dbus_mode_supports_firewall_only_in_settings_client() {
        assert!(DbusMode::SettingsClient.supports_firewall());
        assert!(!DbusMode::Daemon.supports_firewall());
        assert_eq!(DbusSnapshot::default().firewall, FirewallState::default());
    }

    #[test]
    fn dbus_mode_supports_sharing_only_in_settings_client() {
        assert!(DbusMode::SettingsClient.supports_sharing());
        assert!(!DbusMode::Daemon.supports_sharing());
        assert_eq!(DbusSnapshot::default().sharing, SharingState::default());
    }

    #[test]
    fn bluetooth_pending_pairing_respond_and_cancel_update_snapshot() {
        use crate::bluetooth::{BluetoothPairingKind, BluetoothPairingPrompt};

        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_arc = Arc::new(write_fd);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let replies = bluetooth::PendingPairingReplies::new();
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::clone(&snapshot),
            wakeup_read_fd: Some(read_fd),
            wakeup_write_fd: Some(Arc::downgrade(&write_arc)),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx,
            pending_pairing_replies: replies.clone(),
            session_worker: None,
            thread: None,
        };

        // Accepting a pending request resolves directly via send_bluetooth without cmd_tx
        // and wakes the UI pipe.
        let (req1, _tx1, rx1) = replies.insert();
        snapshot.lock().unwrap().bluetooth.pending_pairing = Some(BluetoothPairingPrompt {
            request_id: req1,
            device_path: "/org/bluez/hci0/dev_11_22".to_string(),
            device_name: "Keychron K2".to_string(),
            kind: BluetoothPairingKind::RequestPasskey,
        });
        runtime_stub.send_bluetooth(BluetoothCommand::RespondPairing {
            request_id: req1,
            accepted: true,
            pin: Some("123456".to_string()),
        });
        assert!(cmd_rx.try_recv().is_err());
        assert!(runtime_stub.drain_wakeup());
        assert_eq!(snapshot.lock().unwrap().bluetooth.pending_pairing, None);
        assert!(matches!(
            rx1.try_recv(),
            Ok(bluetooth::PairingReply::Accepted(Some(ref pin))) if pin == "123456"
        ));

        // Rejecting a pending request sends PairingReply::Rejected and clears pending_pairing.
        let (req2, _tx2, rx2) = replies.insert();
        snapshot.lock().unwrap().bluetooth.pending_pairing = Some(BluetoothPairingPrompt {
            request_id: req2,
            device_path: "/org/bluez/hci0/dev_AA_BB".to_string(),
            device_name: "WH-1000XM5".to_string(),
            kind: BluetoothPairingKind::ConfirmPasskey(42),
        });
        replies.respond(req2, false, None, &snapshot, None);
        assert_eq!(snapshot.lock().unwrap().bluetooth.pending_pairing, None);
        assert!(matches!(rx2.try_recv(), Ok(bluetooth::PairingReply::Rejected)));

        // cancel_all drains remaining pending requests with Canceled and clears pending_pairing.
        let (req3, _tx3, rx3) = replies.insert();
        snapshot.lock().unwrap().bluetooth.pending_pairing = Some(BluetoothPairingPrompt {
            request_id: req3,
            device_path: "/org/bluez/hci0/dev_CC_DD".to_string(),
            device_name: "Speaker".to_string(),
            kind: BluetoothPairingKind::Authorize,
        });
        replies.cancel_all(&snapshot, None);
        assert_eq!(snapshot.lock().unwrap().bluetooth.pending_pairing, None);
        assert!(matches!(rx3.try_recv(), Ok(bluetooth::PairingReply::Canceled)));
    }

    #[test]
    fn internal_notifications_push_dismiss_and_wakeup() {
        use crate::notifications::Urgency;

        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_arc = Arc::new(write_fd);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let runtime_stub = DbusRuntime {
            snapshot: Arc::clone(&snapshot),
            wakeup_read_fd: Some(read_fd),
            wakeup_write_fd: Some(Arc::downgrade(&write_arc)),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            pending_pairing_replies: bluetooth::PendingPairingReplies::new(),
            session_worker: None,
            thread: None,
        };

        let make_spec =
            |replaces_id, summary: &str, suppress_when_locked| InternalNotificationSpec {
                replaces_id,
                app_name: "tema-shell".to_string(),
                summary: summary.to_string(),
                body: String::new(),
                urgency: Urgency::Normal,
                resident: false,
                actions: vec![],
                expire_timeout_ms: -1,
                suppress_when_locked,
            };

        // Suppressed toast does not wake UI.
        assert_eq!(
            runtime_stub.push_internal_notification(make_spec(0, "Locked", true), true),
            None
        );
        assert!(!runtime_stub.drain_wakeup());

        // Posting internal toast returns ID and signals wakeup pipe.
        let id = runtime_stub
            .push_internal_notification(make_spec(0, "Mounted", true), false)
            .expect("internal toast should post");
        assert!(runtime_stub.drain_wakeup());
        assert_eq!(runtime_stub.snapshot().notifications.active.len(), 1);

        // External notification cannot be dismissed via dismiss_internal_notification.
        let ext_id = snapshot.lock().unwrap().notifications.push_or_replace(
            0,
            "ext".to_string(),
            "External".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            Instant::now(),
        );
        assert!(!runtime_stub.dismiss_internal_notification(ext_id));
        assert!(!runtime_stub.drain_wakeup());

        // Dismissing internal toast removes it and wakes UI.
        assert!(runtime_stub.dismiss_internal_notification(id));
        assert!(runtime_stub.drain_wakeup());
        assert_eq!(runtime_stub.snapshot().notifications.active.len(), 1);
        assert_eq!(runtime_stub.snapshot().notifications.active[0].id, ext_id);

        // Dropping the Arc write end causes EOF on read end despite Weak in DbusRuntime.
        drop(write_arc);
        assert!(!runtime_stub.drain_wakeup());
        assert_eq!(runtime_stub.wakeup_fd(), None);
    }

    #[test]
    fn dbus_connections_configure_bounded_method_timeout() {
        assert_eq!(DBUS_METHOD_TIMEOUT, Duration::from_secs(5));
        if let Ok(conn) = zbus::block_on(connect_session_bus()) {
            assert_eq!(conn.method_timeout(), Some(DBUS_METHOD_TIMEOUT));
        }
    }

    #[test]
    fn dbus_interactive_connection_configures_120s_method_timeout() {
        assert_eq!(DBUS_INTERACTIVE_METHOD_TIMEOUT, Duration::from_secs(120));
        assert!(DBUS_INTERACTIVE_METHOD_TIMEOUT > DBUS_METHOD_TIMEOUT);
        if let Ok(conn) = zbus::block_on(connect_system_interactive_bus()) {
            assert_eq!(conn.method_timeout(), Some(DBUS_INTERACTIVE_METHOD_TIMEOUT));
        }
    }

    #[test]
    fn send_notification_dismiss_updates_snapshot_synchronously_and_queues_emit_closed() {
        use {
            tema_dbus::bridge::{command_bridge, CommandBridgeAction},
            tema_runner::{io_uring::ring::PollCompleted, Dispatcher, Model, Redispatcher},
        };

        use crate::notifications::{Urgency, CLOSE_REASON_DISMISSED, CLOSE_REASON_EXPIRED};

        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_arc = Arc::new(write_fd);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (session_tx, mut bridge) =
            command_bridge::<session_worker::SessionState, session_worker::SessionCommand>(
                Redispatcher::to::<session_worker::SessionWorkerModel>(
                    session_worker::SessionWorkerAction::Command,
                ),
            )
            .unwrap();
        let mut state =
            session_worker::SessionState { snapshot: Arc::clone(&snapshot), wakeup_write_fd: None };
        let mut dispatcher = Dispatcher::default();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::clone(&snapshot),
            wakeup_read_fd: Some(read_fd),
            wakeup_write_fd: Some(Arc::downgrade(&write_arc)),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            pending_pairing_replies: bluetooth::PendingPairingReplies::new(),
            session_worker: Some(session_worker::SessionWorkerHandle::new_for_test(session_tx)),
            thread: None,
        };

        // External notification: Dismiss removes it synchronously, wakes UI, and queues EmitClosed.
        let ext_id = snapshot.lock().unwrap().notifications.push_or_replace(
            0,
            "ext".to_string(),
            "External".to_string(),
            String::new(),
            Urgency::Normal,
            false,
            vec![],
            None,
            -1,
            Instant::now(),
        );
        runtime_stub.send_notification(NotificationCommand::Dismiss {
            id: ext_id,
            reason: CLOSE_REASON_EXPIRED,
        });
        assert!(runtime_stub.snapshot().notifications.active.is_empty());
        assert!(runtime_stub.drain_wakeup());
        bridge
            .process(&mut state, CommandBridgeAction::Start, &mut dispatcher)
            .unwrap();
        let queued = dispatcher.test_take_queued_actions::<session_worker::SessionWorkerAction>();
        assert_eq!(queued.len(), 1);
        assert!(matches!(
            &queued[0],
            session_worker::SessionWorkerAction::Command(
                session_worker::SessionCommand::Notifications(NotificationCommand::EmitClosed {
                    id,
                    reason: CLOSE_REASON_EXPIRED,
                })
            ) if *id == ext_id
        ));

        // Second Dismiss for the same ID is a no-op (no wakeup, no duplicate EmitClosed).
        runtime_stub.send_notification(NotificationCommand::Dismiss {
            id: ext_id,
            reason: CLOSE_REASON_DISMISSED,
        });
        assert!(!runtime_stub.drain_wakeup());
        bridge
            .process(&mut state, CommandBridgeAction::Wake(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();
        assert!(dispatcher
            .test_take_queued_actions::<session_worker::SessionWorkerAction>()
            .is_empty());

        // Internal notification: Dismiss removes it synchronously and wakes UI without EmitClosed.
        let int_id = runtime_stub
            .push_internal_notification(
                InternalNotificationSpec {
                    replaces_id: 0,
                    app_name: "tema-shell".to_string(),
                    summary: "Internal".to_string(),
                    body: String::new(),
                    urgency: Urgency::Normal,
                    resident: false,
                    actions: vec![],
                    expire_timeout_ms: -1,
                    suppress_when_locked: false,
                },
                false,
            )
            .expect("internal toast should post");
        assert!(runtime_stub.drain_wakeup());

        runtime_stub.send_notification(NotificationCommand::Dismiss {
            id: int_id,
            reason: CLOSE_REASON_DISMISSED,
        });
        assert!(runtime_stub.snapshot().notifications.active.is_empty());
        assert!(runtime_stub.drain_wakeup());
        bridge
            .process(&mut state, CommandBridgeAction::Wake(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();
        assert!(dispatcher
            .test_take_queued_actions::<session_worker::SessionWorkerAction>()
            .is_empty());
    }

    #[test]
    fn bt_signal_refresh_coalescing_throttles_bursts() {
        let mut last = None;
        let t0 = Instant::now();
        assert_eq!(bt_signal_refresh_delay(&mut last, t0), None);
        assert_eq!(last, Some(t0));

        assert_eq!(
            bt_signal_refresh_delay(&mut last, t0 + Duration::from_millis(50)),
            Some(Duration::from_millis(200))
        );
        assert_eq!(last, Some(t0));

        assert_eq!(
            bt_signal_refresh_delay(&mut last, t0 + Duration::from_millis(200)),
            Some(Duration::from_millis(50))
        );
        assert_eq!(last, Some(t0));

        let t_next = t0 + Duration::from_millis(250);
        assert_eq!(bt_signal_refresh_delay(&mut last, t_next), None);
        assert_eq!(last, Some(t_next));
    }
}
