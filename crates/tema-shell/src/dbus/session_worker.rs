use std::{
    os::fd::OwnedFd,
    sync::{mpsc, Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use {
    tema_dbus::{
        address::BusKind,
        bridge::{command_bridge, CommandBridgeAction, CommandBridgeModel, CommandSender},
        bus,
        connection::{CallResult, DbusAction, DbusCallbacks, DbusConnection, DbusConnectionId},
        server::{ObjectServer, SignalEmitter},
        DbusError, ReceivedMessage,
    },
    tema_runner::{
        io_uring::model::{IoUringAction, IoUringState},
        Dispatcher, Model, ModelAction, ModelFailure, Redispatcher, Runner, RunnerState,
        ShutdownDriver, ShutdownReason,
    },
};

use {
    super::{
        bluetooth, fprintd, fwupd, mpris, network, notifications, permissions, polkit, storage,
        system, tray, DbusMode, DbusSnapshot,
    },
    crate::{
        bluetooth::BluetoothCommand,
        mpris::MediaCommand,
        network::NetworkCommand,
        notifications::NotificationCommand,
        polkit::{PolkitCommand, PolkitHelperEvent},
        storage::StorageCommand,
        system::SystemCommand,
        tray::TrayCommand,
    },
};

pub(super) const SESSION_CONN_ID: DbusConnectionId<SessionState> = DbusConnectionId::new(1);
pub(super) const SYSTEM_CONN_ID: DbusConnectionId<SessionState> = DbusConnectionId::new(2);
pub(super) const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const DBUS_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(120);
const NAME_OWNER_CHANGED_MATCH: &str =
    "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'";

pub(super) struct SessionState {
    pub(super) mode: DbusMode,
    pub(super) snapshot: Arc<Mutex<DbusSnapshot>>,
    pub(super) wakeup_write_fd: Option<Arc<OwnedFd>>,
    pub(super) session_connected: bool,
    pub(super) system_connected: bool,
    pub(super) cmd_tx: Option<CommandSender<SessionCommand>>,
    pub(super) session_server: Option<ObjectServer<SessionState>>,
    pub(super) system_server: Option<ObjectServer<SessionState>>,
}

impl SessionState {
    pub(super) fn session_conn_id(&self) -> Option<DbusConnectionId<Self>> {
        self.session_connected.then_some(SESSION_CONN_ID)
    }

    pub(super) fn system_conn_id(&self) -> Option<DbusConnectionId<Self>> {
        self.system_connected.then_some(SYSTEM_CONN_ID)
    }

    pub(super) fn session_signal_emitter(&self) -> Option<SignalEmitter<Self>> {
        self.session_connected
            .then(|| SignalEmitter::new(SESSION_CONN_ID))
    }

    pub(super) fn with_session_server(&mut self, f: impl FnOnce(&mut ObjectServer<Self>)) {
        if let Some(server) = self.session_server.as_mut() {
            f(server);
        }
    }

    pub(super) fn with_session_server_and_state<R>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut ObjectServer<Self>) -> R,
    ) -> Option<R> {
        let mut server = self.session_server.take()?;
        let out = f(self, &mut server);
        self.session_server = Some(server);
        Some(out)
    }

    pub(super) fn with_system_server_and_state<R>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut ObjectServer<Self>) -> R,
    ) -> Option<R> {
        let mut server = self.system_server.take()?;
        let out = f(self, &mut server);
        self.system_server = Some(server);
        Some(out)
    }

    #[cfg(test)]
    pub(super) fn new_for_test(
        snapshot: Arc<Mutex<DbusSnapshot>>,
        wakeup_write_fd: Option<Arc<OwnedFd>>,
    ) -> Self {
        Self {
            mode: DbusMode::Daemon,
            snapshot,
            wakeup_write_fd,
            session_connected: false,
            system_connected: false,
            cmd_tx: None,
            session_server: None,
            system_server: None,
        }
    }
}

#[derive(Default)]
pub(super) enum SessionShutdown {
    #[default]
    StopSubsystems,
    StopTransports,
    DrainIoUring,
}

impl ShutdownDriver<SessionState> for SessionShutdown {
    fn step(
        self,
        runner: &mut Runner<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Option<Self> {
        match self {
            Self::StopSubsystems => {
                runner.stop_loaded_singleton::<notifications::NotificationsModel>(dispatcher);
                runner.stop_loaded_singleton::<mpris::MprisModel>(dispatcher);
                runner.stop_loaded_singleton::<tray::TrayModel>(dispatcher);
                // Phases 2–4 add PolkitModel, SystemModel, StorageModel, NetworkModel,
                // BluetoothModel, PermissionsModel, FprintModel, FwupdModel here.
                runner.maybe_remove_models(dispatcher);
                Some(Self::StopTransports)
            }
            Self::StopTransports => {
                runner.stop_loaded_singleton::<SessionWorkerModel>(dispatcher);
                runner.maybe_remove_models(dispatcher);
                Some(Self::DrainIoUring)
            }
            Self::DrainIoUring => {
                runner.dispatch_loaded::<IoUringState<SessionState>>(
                    dispatcher,
                    IoUringAction::Drain,
                );
                None
            }
        }
    }
}

impl RunnerState for SessionState {
    type Shutdown = SessionShutdown;
}

pub(super) fn log_request_name_reply(name: &str, result: CallResult) {
    match result {
        Ok(reply) => match bus::decode_u32_reply(&reply.msg) {
            Ok(code)
                if code == bus::REQUEST_NAME_REPLY_PRIMARY_OWNER
                    || code == bus::REQUEST_NAME_REPLY_ALREADY_OWNER => {}
            Ok(code) => {
                log::warn!("D-Bus RequestName({name}) returned unexpected reply code {code}");
            }
            Err(err) => {
                log::warn!("D-Bus RequestName({name}) reply decode failed: {err}");
            }
        },
        Err(err) => {
            log::warn!("D-Bus RequestName({name}) failed: {err}");
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SessionCommand {
    Notifications(NotificationCommand),
    Media(MediaCommand),
    Tray(TrayCommand),
    Polkit(PolkitCommand),
    PolkitHelper(String, u64, PolkitHelperEvent),
    System(SystemCommand),
    Storage(StorageCommand),
    Network(NetworkCommand),
    NetworkNmcliFinished { err_msg: Option<String> },
    Bluetooth(BluetoothCommand),
    Permission(permissions::PermissionCommand),
    Fingerprint(fprintd::FingerprintCommand),
    Firmware(fwupd::FirmwareCommand),
    Shutdown,
}

#[derive(Debug)]
pub(super) enum SessionWorkerAction {
    Start,
    Command(SessionCommand),
    InboundMethodCall(ReceivedMessage),
    InboundSignal(ReceivedMessage),
    Disconnected(DbusError),
    SystemInboundMethodCall(ReceivedMessage),
    SystemInboundSignal(ReceivedMessage),
    SystemDisconnected(DbusError),
    Polkit(polkit::PolkitAction),
    System(system::SystemAction),
    Storage(storage::StorageAction),
    Network(network::NetworkAction),
    Bluetooth(bluetooth::BluetoothAction),
    Permissions(permissions::PermissionsAction),
    Fprint(fprintd::FprintAction),
    FwupdMatchReply(CallResult),
    Stop,
}

impl ModelAction for SessionWorkerAction {}

pub(super) struct SessionWorkerHandle {
    cmd_tx: CommandSender<SessionCommand>,
    thread: Option<JoinHandle<()>>,
}

impl SessionWorkerHandle {
    pub(super) fn send(&self, cmd: SessionCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub(super) fn shutdown_and_join(&mut self) {
        let _ = self.cmd_tx.send(SessionCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(super) fn new_for_test(cmd_tx: CommandSender<SessionCommand>) -> Self {
        Self { cmd_tx, thread: None }
    }
}

pub(super) struct SessionWorkerModel {
    polkit: polkit::PolkitManager,
    system: system::SystemManager,
    storage: storage::StorageManager,
    network: network::NetworkManager,
    bluetooth: bluetooth::BluetoothManager,
    permissions: permissions::PermissionsManager,
    fprint: fprintd::FprintManager,
    fwupd: fwupd::FwupdManager,
    stopped: bool,
}

impl SessionWorkerModel {
    fn new() -> Self {
        Self {
            polkit: polkit::PolkitManager::default(),
            system: system::SystemManager::default(),
            storage: storage::StorageManager::default(),
            network: network::NetworkManager::default(),
            bluetooth: bluetooth::BluetoothManager::default(),
            permissions: permissions::PermissionsManager::default(),
            fprint: fprintd::FprintManager::new(),
            fwupd: fwupd::FwupdManager::default(),
            stopped: false,
        }
    }

    fn shutdown_legacy(
        &mut self,
        state: &mut SessionState,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.system.shutdown();
        let system_conn_id = state.system_conn_id();
        state.with_system_server_and_state(|state, srv| {
            self.bluetooth
                .shutdown(state, system_conn_id, srv, dispatcher);
        });
        self.fprint.shutdown(system_conn_id, dispatcher);
        if state.mode.owns_daemon_services() {
            state.with_system_server_and_state(|state, srv| {
                self.polkit.shutdown(state, srv, dispatcher);
            });
        }
    }
}

impl Model for SessionWorkerModel {
    type State = SessionState;
    type Action = SessionWorkerAction;
    const START: Option<Self::Action> = Some(SessionWorkerAction::Start);
    const STOP: Option<Self::Action> = Some(SessionWorkerAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            SessionWorkerAction::Start => {
                if self.stopped {
                    return Ok(());
                }
                if state.mode.owns_daemon_services() && state.session_connected {
                    dispatcher.dispatch_to(
                        SESSION_CONN_ID,
                        DbusAction::Call {
                            msg: bus::add_match(NAME_OWNER_CHANGED_MATCH),
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<mpris::MprisModel>(
                                mpris::MprisAction::MatchRuleReply,
                            ),
                        },
                    );
                }
                if state.mode.owns_daemon_services() {
                    if state.system_connected {
                        if let Some(srv) = state.system_server.as_mut() {
                            self.polkit.setup(srv, SYSTEM_CONN_ID, dispatcher);
                        }
                    }
                    self.storage
                        .setup(state, state.system_conn_id(), dispatcher);
                }
                self.system
                    .setup(state, state.mode, state.system_conn_id(), dispatcher);
                self.network
                    .setup(state, state.system_conn_id(), dispatcher);
                let mode = state.mode;
                let system_conn_id = state.system_conn_id();
                state.with_system_server_and_state(|state, srv| {
                    self.bluetooth
                        .setup(state, mode, system_conn_id, srv, dispatcher);
                });
            }
            SessionWorkerAction::Command(SessionCommand::Shutdown) => {
                self.stopped = true;
                self.shutdown_legacy(state, dispatcher);
                dispatcher.request_shutdown(ShutdownReason::Quit);
            }
            SessionWorkerAction::Command(SessionCommand::Notifications(cmd)) => {
                if !state.mode.owns_daemon_services() {
                    return Ok(());
                }
                if !self.stopped {
                    dispatcher.dispatch(notifications::NotificationsAction::Command(cmd));
                }
            }
            SessionWorkerAction::Command(SessionCommand::Media(cmd)) => {
                if !state.mode.owns_daemon_services() {
                    return Ok(());
                }
                if !self.stopped && state.session_connected {
                    dispatcher.dispatch(mpris::MprisAction::Command(cmd));
                }
            }
            SessionWorkerAction::Command(SessionCommand::Tray(cmd)) => {
                if !state.mode.owns_daemon_services() {
                    return Ok(());
                }
                if !self.stopped {
                    dispatcher.dispatch(tray::TrayAction::Command(cmd));
                }
            }
            SessionWorkerAction::Command(SessionCommand::Polkit(cmd)) => {
                if !state.mode.owns_daemon_services() {
                    return Ok(());
                }
                if !self.stopped {
                    if let Some(ref cmd_tx) = state.cmd_tx {
                        self.polkit.handle_command(state, cmd_tx, dispatcher, cmd);
                    }
                }
            }
            SessionWorkerAction::Command(SessionCommand::PolkitHelper(
                cookie,
                session_id,
                event,
            )) => {
                if !state.mode.owns_daemon_services() {
                    return Ok(());
                }
                if !self.stopped {
                    if let Some(ref cmd_tx) = state.cmd_tx {
                        self.polkit.handle_helper_event(
                            state,
                            cmd_tx,
                            dispatcher,
                            cookie,
                            Some(session_id),
                            event,
                        );
                    }
                }
            }
            SessionWorkerAction::Command(SessionCommand::System(cmd)) => {
                if !self.stopped {
                    self.system.handle_command(
                        state,
                        state.mode,
                        state.system_conn_id(),
                        dispatcher,
                        cmd,
                    );
                }
            }
            SessionWorkerAction::Command(SessionCommand::Bluetooth(cmd)) => {
                if !self.stopped {
                    self.bluetooth
                        .handle_command(state, state.system_conn_id(), dispatcher, cmd);
                }
            }
            SessionWorkerAction::Command(SessionCommand::Permission(cmd)) => {
                if !state.mode.supports_permissions() {
                    log::debug!("ignoring permission command in daemon mode");
                    return Ok(());
                }
                if !self.stopped {
                    self.permissions.handle_command(
                        state,
                        state.session_conn_id(),
                        dispatcher,
                        cmd,
                    );
                }
            }
            SessionWorkerAction::Command(SessionCommand::Fingerprint(cmd)) => {
                if !state.mode.supports_fingerprint() {
                    log::debug!("ignoring fingerprint command in daemon mode");
                    return Ok(());
                }
                if !self.stopped {
                    self.fprint
                        .handle_command(state, state.system_conn_id(), dispatcher, cmd);
                }
            }
            SessionWorkerAction::Command(SessionCommand::Firmware(cmd)) => {
                if !state.mode.supports_firmware() {
                    log::debug!("ignoring firmware command in daemon mode");
                    return Ok(());
                }
                if !self.stopped {
                    self.fwupd
                        .handle_command(state, state.system_conn_id(), dispatcher, cmd);
                }
            }
            SessionWorkerAction::Command(SessionCommand::Storage(cmd)) => {
                if !state.mode.owns_daemon_services() {
                    log::debug!("ignoring storage command in settings-client mode");
                    return Ok(());
                }
                if !self.stopped {
                    self.storage
                        .handle_command(state, state.system_conn_id(), dispatcher, cmd);
                }
            }
            SessionWorkerAction::Command(SessionCommand::Network(cmd)) => {
                if !self.stopped {
                    if let Some(ref cmd_tx) = state.cmd_tx {
                        self.network.handle_command(
                            state,
                            state.system_conn_id(),
                            cmd_tx,
                            dispatcher,
                            cmd,
                        );
                    }
                }
            }
            SessionWorkerAction::Command(SessionCommand::NetworkNmcliFinished { err_msg }) => {
                if !self.stopped {
                    self.network.handle_nmcli_finished(
                        state,
                        state.system_conn_id(),
                        dispatcher,
                        err_msg,
                    );
                }
            }
            SessionWorkerAction::InboundMethodCall(received) => {
                if !self.stopped && state.session_connected {
                    state.with_session_server_and_state(|state, srv| {
                        srv.dispatch_method_call(state, received, dispatcher);
                    });
                }
            }
            SessionWorkerAction::InboundSignal(received) => {
                if !self.stopped && state.session_connected {
                    if state.mode.supports_permissions() {
                        self.permissions.handle_signal(state, &received.msg);
                    }
                    if state.mode.owns_daemon_services() {
                        if let Some(noc) = bus::decode_name_owner_changed(&received.msg) {
                            dispatcher.dispatch(mpris::MprisAction::NameOwnerChanged(noc.clone()));
                            dispatcher.dispatch(tray::TrayAction::NameOwnerChanged(noc));
                        } else if received.msg.interface()
                            == Some("org.freedesktop.DBus.Properties")
                            && received.msg.member() == Some("PropertiesChanged")
                        {
                            dispatcher.dispatch(mpris::MprisAction::PropertiesChanged(Arc::new(
                                received.msg,
                            )));
                        } else if received.msg.interface() == Some(tray::SNI_IFACE) {
                            dispatcher
                                .dispatch(tray::TrayAction::SniSignal(Arc::new(received.msg)));
                        } else if received.msg.interface() == Some(tray::DBUSMENU_IFACE) {
                            dispatcher
                                .dispatch(tray::TrayAction::DbusMenuSignal(Arc::new(received.msg)));
                        }
                    }
                }
            }
            SessionWorkerAction::Polkit(action) => {
                if !self.stopped && state.mode.owns_daemon_services() {
                    state.with_system_server_and_state(|state, srv| {
                        if let Some(ref cmd_tx) = state.cmd_tx {
                            self.polkit
                                .handle_action(state, cmd_tx, srv, dispatcher, action);
                        }
                    });
                }
            }
            SessionWorkerAction::System(action) => {
                if !self.stopped {
                    self.system
                        .handle_action(state, state.system_conn_id(), dispatcher, action);
                }
            }
            SessionWorkerAction::Storage(action) => {
                if !self.stopped && state.mode.owns_daemon_services() {
                    self.storage
                        .handle_action(state, state.system_conn_id(), dispatcher, action);
                }
            }
            SessionWorkerAction::Network(action) => {
                if !self.stopped {
                    self.network
                        .handle_action(state, state.system_conn_id(), dispatcher, action);
                }
            }
            SessionWorkerAction::Bluetooth(action) => {
                if !self.stopped {
                    let system_conn_id = state.system_conn_id();
                    state.with_system_server_and_state(|state, srv| {
                        self.bluetooth.handle_action(
                            state,
                            system_conn_id,
                            srv,
                            dispatcher,
                            action,
                        );
                    });
                }
            }
            SessionWorkerAction::Permissions(action) => {
                if !self.stopped && state.mode.supports_permissions() {
                    self.permissions.handle_action(
                        state,
                        state.session_conn_id(),
                        dispatcher,
                        action,
                    );
                }
            }
            SessionWorkerAction::Fprint(action) => {
                if !self.stopped && state.mode.supports_fingerprint() {
                    self.fprint
                        .handle_action(state, state.system_conn_id(), dispatcher, action);
                }
            }
            SessionWorkerAction::FwupdMatchReply(result) => {
                if !self.stopped && state.mode.supports_firmware() {
                    self.fwupd.handle_match_reply(result);
                }
            }
            SessionWorkerAction::Disconnected(err) => {
                log::warn!("session D-Bus disconnected: {err}");
                state.session_connected = false;
                self.permissions.handle_disconnect(state);
            }
            SessionWorkerAction::SystemInboundMethodCall(received) => {
                if !self.stopped && state.system_connected {
                    state.with_system_server_and_state(|state, srv| {
                        srv.dispatch_method_call(state, received, dispatcher);
                    });
                }
            }
            SessionWorkerAction::SystemInboundSignal(received) => {
                if !self.stopped && state.system_connected {
                    self.system.handle_signal(
                        state,
                        state.mode,
                        Some(SYSTEM_CONN_ID),
                        dispatcher,
                        &received.msg,
                    );
                    if state.mode.owns_daemon_services() {
                        self.storage
                            .handle_signal(SYSTEM_CONN_ID, dispatcher, &received.msg);
                    }
                    self.network
                        .handle_signal(state, SYSTEM_CONN_ID, dispatcher, &received.msg);
                    let mode = state.mode;
                    if state.with_system_server_and_state(|state, srv| {
                        self.bluetooth.handle_signal(
                            state,
                            mode,
                            SYSTEM_CONN_ID,
                            srv,
                            dispatcher,
                            &received.msg,
                        )
                    }) == Some(true)
                    {
                        self.system
                            .refresh_gaming_batteries(SYSTEM_CONN_ID, dispatcher);
                    }
                    if state.mode.supports_fingerprint() {
                        self.fprint.handle_signal(
                            state,
                            Some(SYSTEM_CONN_ID),
                            dispatcher,
                            &received.msg,
                        );
                    }
                    if state.mode.supports_firmware() {
                        self.fwupd.handle_signal(state, &received.msg);
                    }
                }
            }
            SessionWorkerAction::SystemDisconnected(err) => {
                log::warn!("system D-Bus disconnected: {err}");
                state.system_connected = false;
                self.network.handle_disconnect();
                state.with_system_server_and_state(|state, srv| {
                    self.bluetooth.handle_disconnect(state, srv, dispatcher);
                });
                if state.mode.supports_fingerprint() {
                    self.fprint.handle_disconnect(state);
                }
                if state.mode.supports_firmware() {
                    self.fwupd.handle_disconnect();
                }
            }
            SessionWorkerAction::Stop => {
                if !self.stopped {
                    self.stopped = true;
                    self.shutdown_legacy(state, dispatcher);
                }
                if state.session_connected {
                    dispatcher.dispatch_to(SESSION_CONN_ID, DbusAction::Stop);
                }
                if state.system_connected {
                    dispatcher.dispatch_to(SYSTEM_CONN_ID, DbusAction::Stop);
                }
                dispatcher.dispatch(CommandBridgeAction::<SessionCommand>::Stop);
            }
        }
        Ok(())
    }
}

fn session_callbacks() -> DbusCallbacks {
    DbusCallbacks {
        on_signal: Redispatcher::to::<SessionWorkerModel>(SessionWorkerAction::InboundSignal),
        on_method_call: Redispatcher::to::<SessionWorkerModel>(
            SessionWorkerAction::InboundMethodCall,
        ),
        on_disconnect: Redispatcher::to::<SessionWorkerModel>(SessionWorkerAction::Disconnected),
    }
}

fn system_callbacks() -> DbusCallbacks {
    DbusCallbacks {
        on_signal: Redispatcher::to::<SessionWorkerModel>(SessionWorkerAction::SystemInboundSignal),
        on_method_call: Redispatcher::to::<SessionWorkerModel>(
            SessionWorkerAction::SystemInboundMethodCall,
        ),
        on_disconnect: Redispatcher::to::<SessionWorkerModel>(
            SessionWorkerAction::SystemDisconnected,
        ),
    }
}

pub(super) fn start_session_worker(
    mode: DbusMode,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
) -> Option<SessionWorkerHandle> {
    // `CommandBridgeModel` holds a `!Send` `Redispatcher` (`Rc`), so it must be
    // constructed on the worker thread and only the `Send` `CommandSender` crosses back.
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<CommandSender<SessionCommand>>>(1);

    let thread = thread::Builder::new()
        .name("tema-session-dbus".to_string())
        .spawn(move || {
            let Ok((cmd_tx, bridge_model)) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
            else {
                let _ = ready_tx.send(None);
                return;
            };
            if ready_tx.send(Some(cmd_tx.clone())).is_err() {
                return;
            }
            run_session_worker(mode, snapshot, wakeup_write_fd, cmd_tx, bridge_model);
        })
        .ok()?;

    let Some(cmd_tx) = ready_rx.recv().ok().flatten() else {
        let _ = thread.join();
        return None;
    };

    Some(SessionWorkerHandle { cmd_tx, thread: Some(thread) })
}

fn run_session_worker(
    mode: DbusMode,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd_tx: CommandSender<SessionCommand>,
    bridge_model: CommandBridgeModel<SessionState, SessionCommand>,
) {
    let conn = match DbusConnection::connect(
        SESSION_CONN_ID,
        BusKind::Session,
        DBUS_CALL_TIMEOUT,
        session_callbacks(),
    ) {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("session D-Bus unavailable for tema-session-dbus worker: {err}");
            None
        }
    };
    let sys_conn = match DbusConnection::connect(
        SYSTEM_CONN_ID,
        BusKind::System,
        DBUS_CALL_TIMEOUT,
        system_callbacks(),
    ) {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("system D-Bus unavailable for tema-session-dbus worker: {err}");
            None
        }
    };
    run_session_worker_with_conn(
        mode,
        snapshot,
        wakeup_write_fd,
        cmd_tx,
        bridge_model,
        conn,
        sys_conn,
    );
}

fn run_session_worker_with_conn(
    mode: DbusMode,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd_tx: CommandSender<SessionCommand>,
    bridge_model: CommandBridgeModel<SessionState, SessionCommand>,
    conn: Option<DbusConnection<SessionState>>,
    sys_conn: Option<DbusConnection<SessionState>>,
) {
    let ring = match IoUringState::<SessionState>::try_new() {
        Ok(ring) => ring,
        Err(err) => {
            log::warn!("failed to initialize io_uring for tema-session-dbus worker: {err}");
            return;
        }
    };

    let session_connected = conn.is_some();
    let system_connected = sys_conn.is_some();
    let mut runner = Runner::with_state(SessionState {
        mode,
        snapshot,
        wakeup_write_fd,
        session_connected,
        system_connected,
        cmd_tx: Some(cmd_tx),
        session_server: Some(ObjectServer::new(SESSION_CONN_ID)),
        system_server: Some(ObjectServer::new(SYSTEM_CONN_ID)),
    });
    runner.add_model(Box::new(ring));
    runner.add_model(Box::new(SessionWorkerModel::new()));
    if mode.owns_daemon_services() {
        runner.add_model(Box::new(notifications::NotificationsModel));
        runner.add_model(Box::new(mpris::MprisModel::default()));
        runner.add_model(Box::new(tray::TrayModel::default()));
    }
    runner.add_model(Box::new(bridge_model));
    if let Some(c) = conn {
        runner.add_instance(SESSION_CONN_ID, c);
    }
    if let Some(c) = sys_conn {
        runner.add_instance(SYSTEM_CONN_ID, c);
    }

    let mut dispatcher = Dispatcher::default();
    dispatcher.dispatch(SessionWorkerAction::Start);
    if mode.owns_daemon_services() {
        dispatcher.dispatch(notifications::NotificationsAction::Start);
        dispatcher.dispatch(mpris::MprisAction::Start);
        dispatcher.dispatch(tray::TrayAction::Start);
    }
    dispatcher.dispatch(CommandBridgeAction::<SessionCommand>::Start);
    if session_connected {
        dispatcher.dispatch_to(SESSION_CONN_ID, DbusAction::Start);
    }
    if system_connected {
        dispatcher.dispatch_to(SYSTEM_CONN_ID, DbusAction::Start);
    }

    let outcome = runner.run(dispatcher);
    if outcome.code != 0 {
        log::warn!("tema-session-dbus worker exited with {outcome}");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        io::{Read, Write},
        os::unix::net::UnixStream,
        time::Instant,
    };

    use tema_dbus::{
        handshake::HandshakeResult,
        wire::{Message, MessageType, Value},
    };

    use super::*;

    fn read_frame(stream: &mut UnixStream) -> Message {
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr).unwrap();
        let frame_len = Message::peek_frame_len(&hdr).unwrap().unwrap();
        let mut full = vec![0u8; frame_len];
        full[..16].copy_from_slice(&hdr);
        stream.read_exact(&mut full[16..]).unwrap();
        let (msg, consumed) = Message::decode(&full).unwrap();
        assert_eq!(consumed, frame_len);
        msg
    }

    #[test]
    fn session_worker_starts_dispatches_method_call_and_shuts_down_cleanly() {
        if IoUringState::<SessionState>::try_new().is_err() {
            return;
        }

        let (client_stream, mut peer_stream) = UnixStream::pair().unwrap();
        peer_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let hs = HandshakeResult {
            stream: client_stream,
            unique_name: ":1.50".to_string(),
            unix_fds_supported: true,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        };

        let (tx, rx) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));

        let handle = thread::spawn(move || {
            let conn =
                DbusConnection::from_handshake(SESSION_CONN_ID, hs, session_callbacks()).unwrap();
            let (cmd_tx, bridge_model) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
                .unwrap();
            tx.send(cmd_tx.clone()).unwrap();
            run_session_worker_with_conn(
                DbusMode::Daemon,
                snapshot,
                None,
                cmd_tx,
                bridge_model,
                Some(conn),
                None,
            );
        });
        let cmd_tx = rx.recv().unwrap();

        let mut req_names = 0usize;
        let mut add_matches = 0usize;
        let mut list_names = 0usize;
        while !(req_names == 2 && add_matches == 3 && list_names == 1) {
            let req = read_frame(&mut peer_stream);
            assert_eq!(req.kind, MessageType::MethodCall);
            let reply = match req.member.as_deref() {
                Some("RequestName") => {
                    req_names += 1;
                    Message::method_return(req.serial, req.sender)
                        .arg(bus::REQUEST_NAME_REPLY_PRIMARY_OWNER)
                }
                Some("AddMatch") => {
                    add_matches += 1;
                    Message::method_return(req.serial, req.sender)
                }
                Some("ListNames") => {
                    list_names += 1;
                    Message::method_return(req.serial, req.sender)
                        .arg(Value::string_array(Vec::new()))
                }
                other => panic!("unexpected startup method call: {other:?}"),
            };
            peer_stream.write_all(&reply.encode().unwrap()).unwrap();
        }

        let ping = Message::method_call(":1.50", "/", "org.freedesktop.DBus.Peer", "Ping")
            .with_serial(10)
            .with_sender(":1.99");
        peer_stream.write_all(&ping.encode().unwrap()).unwrap();

        let reply = read_frame(&mut peer_stream);
        assert_eq!(reply.kind, MessageType::MethodReturn);
        assert_eq!(reply.reply_serial, Some(10));
        assert_eq!(reply.destination.as_deref(), Some(":1.99"));

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn session_worker_without_bus_connection_still_handles_shutdown_cleanly() {
        if IoUringState::<SessionState>::try_new().is_err() {
            return;
        }

        let (tx, rx) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));

        let handle = thread::spawn(move || {
            let (cmd_tx, bridge_model) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
                .unwrap();
            tx.send(cmd_tx.clone()).unwrap();
            run_session_worker_with_conn(
                DbusMode::Daemon,
                snapshot,
                None,
                cmd_tx,
                bridge_model,
                None,
                None,
            );
        });
        let cmd_tx = rx.recv().unwrap();

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn settings_client_worker_dispatches_system_method_call_and_shuts_down_cleanly() {
        if IoUringState::<SessionState>::try_new().is_err() {
            return;
        }

        let (client_stream, mut peer_stream) = UnixStream::pair().unwrap();
        peer_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let hs = HandshakeResult {
            stream: client_stream,
            unique_name: ":1.60".to_string(),
            unix_fds_supported: true,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        };

        let (tx, rx) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));

        let handle = thread::spawn(move || {
            let sys_conn =
                DbusConnection::from_handshake(SYSTEM_CONN_ID, hs, system_callbacks()).unwrap();
            let (cmd_tx, bridge_model) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
                .unwrap();
            tx.send(cmd_tx.clone()).unwrap();
            run_session_worker_with_conn(
                DbusMode::SettingsClient,
                snapshot,
                None,
                cmd_tx,
                bridge_model,
                None,
                Some(sys_conn),
            );
        });
        let cmd_tx = rx.recv().unwrap();

        let ping = Message::method_call(
            ":1.60",
            "/org/tema/NonExistent",
            "org.freedesktop.DBus.Peer",
            "Ping",
        )
        .with_serial(20)
        .with_sender(":1.88");
        peer_stream.write_all(&ping.encode().unwrap()).unwrap();

        let reply = loop {
            let msg = read_frame(&mut peer_stream);
            if msg.kind == MessageType::MethodCall {
                let err_reply = Message::error(
                    msg.serial,
                    "org.freedesktop.DBus.Error.ServiceUnknown",
                    msg.sender,
                );
                peer_stream.write_all(&err_reply.encode().unwrap()).unwrap();
                continue;
            }
            if msg.reply_serial == Some(20) {
                break msg;
            }
        };
        assert_eq!(reply.kind, MessageType::Error);
        assert_eq!(reply.error_name.as_deref(), Some(tema_dbus::server::ERR_UNKNOWN_OBJECT));
        assert_eq!(reply.reply_serial, Some(20));
        assert_eq!(reply.destination.as_deref(), Some(":1.88"));

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn session_worker_starts_network_manager_and_dispatches_command() {
        use std::collections::HashSet;

        if IoUringState::<SessionState>::try_new().is_err() {
            return;
        }

        let (client_stream, mut peer_stream) = UnixStream::pair().unwrap();
        peer_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let hs = HandshakeResult {
            stream: client_stream,
            unique_name: ":1.70".to_string(),
            unix_fds_supported: true,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        };

        let (tx, rx) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));

        let handle = thread::spawn(move || {
            let sys_conn =
                DbusConnection::from_handshake(SYSTEM_CONN_ID, hs, system_callbacks()).unwrap();
            let (cmd_tx, bridge_model) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
                .unwrap();
            tx.send(cmd_tx.clone()).unwrap();
            run_session_worker_with_conn(
                DbusMode::SettingsClient,
                snapshot,
                None,
                cmd_tx,
                bridge_model,
                None,
                Some(sys_conn),
            );
        });
        let cmd_tx = rx.recv().unwrap();

        let mut seen_matches = HashSet::new();
        let mut saw_get_devices = false;
        while !(seen_matches.len() == 3 && saw_get_devices) {
            let req = read_frame(&mut peer_stream);
            assert_eq!(req.kind, MessageType::MethodCall);
            let reply = match (req.interface.as_deref(), req.member.as_deref()) {
                (Some("org.freedesktop.DBus"), Some("AddMatch")) => {
                    if let Some(Value::String(rule)) = req.body().first() {
                        if rule.contains("NetworkManager") {
                            seen_matches.insert(rule.clone());
                        }
                    }
                    Message::method_return(req.serial, req.sender)
                }
                (Some(crate::network::NM_IFACE), Some("GetDevices")) => {
                    saw_get_devices = true;
                    Message::method_return(req.serial, req.sender)
                        .arg(Value::Array { elem_sig: "o".to_string(), items: Vec::new() })
                }
                _ => Message::error(
                    req.serial,
                    "org.freedesktop.DBus.Error.ServiceUnknown",
                    req.sender,
                ),
            };
            peer_stream.write_all(&reply.encode().unwrap()).unwrap();
        }
        assert!(seen_matches.contains(super::super::network_wire::MATCH_NM_ROOT_PROPS));
        assert!(seen_matches.contains(super::super::network_wire::MATCH_NM_VPN_STATE));
        assert!(seen_matches.contains(super::super::network_wire::MATCH_NM_ACTIVE_CONN_STATE));

        cmd_tx
            .send(SessionCommand::Network(NetworkCommand::SetWifiEnabled(true)))
            .unwrap();

        let mut saw_set_wireless_enabled = false;
        while !saw_set_wireless_enabled {
            let req = read_frame(&mut peer_stream);
            assert_eq!(req.kind, MessageType::MethodCall);
            let reply = match (req.path.as_deref(), req.interface.as_deref(), req.member.as_deref())
            {
                (
                    Some(crate::network::NM_PATH),
                    Some("org.freedesktop.DBus.Properties"),
                    Some("Set"),
                ) => {
                    assert_eq!(req.body().len(), 3);
                    assert_eq!(req.body()[0], Value::String(crate::network::NM_IFACE.to_string()));
                    assert_eq!(req.body()[1], Value::String("WirelessEnabled".to_string()));
                    assert_eq!(req.body()[2], Value::Variant(Box::new(Value::Boolean(true))));
                    saw_set_wireless_enabled = true;
                    Message::method_return(req.serial, req.sender)
                }
                (Some(crate::network::NM_IFACE), Some("GetDevices"), _)
                | (_, Some(crate::network::NM_IFACE), Some("GetDevices")) => {
                    Message::method_return(req.serial, req.sender)
                        .arg(Value::Array { elem_sig: "o".to_string(), items: Vec::new() })
                }
                _ => Message::error(
                    req.serial,
                    "org.freedesktop.DBus.Error.ServiceUnknown",
                    req.sender,
                ),
            };
            peer_stream.write_all(&reply.encode().unwrap()).unwrap();
        }

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn session_worker_starts_bluetooth_registers_agent_in_settings_mode_and_dispatches_command() {
        use std::collections::HashSet;

        if IoUringState::<SessionState>::try_new().is_err() {
            return;
        }

        let (client_stream, mut peer_stream) = UnixStream::pair().unwrap();
        peer_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let hs = HandshakeResult {
            stream: client_stream,
            unique_name: ":1.75".to_string(),
            unix_fds_supported: true,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        };

        let (tx, rx) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let snapshot_check = Arc::clone(&snapshot);

        let handle = thread::spawn(move || {
            let sys_conn =
                DbusConnection::from_handshake(SYSTEM_CONN_ID, hs, system_callbacks()).unwrap();
            let (cmd_tx, bridge_model) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
                .unwrap();
            tx.send(cmd_tx.clone()).unwrap();
            run_session_worker_with_conn(
                DbusMode::SettingsClient,
                snapshot,
                None,
                cmd_tx,
                bridge_model,
                None,
                Some(sys_conn),
            );
        });
        let cmd_tx = rx.recv().unwrap();

        let mut seen_matches = HashSet::new();
        let mut saw_register_agent = false;
        let mut saw_request_default_agent = false;
        let mut saw_get_managed_objects = false;

        let managed_objects_payload = Value::Array {
            elem_sig: "{oa{sa{sv}}}".to_string(),
            items: vec![Value::DictEntry(
                Box::new(Value::ObjectPath("/org/bluez/hci0".to_string())),
                Box::new(Value::Array {
                    elem_sig: "{sa{sv}}".to_string(),
                    items: vec![Value::DictEntry(
                        Box::new(Value::String(crate::bluetooth::BLUEZ_ADAPTER_IFACE.to_string())),
                        Box::new(Value::dict_sv(vec![
                            ("Powered".to_string(), Value::Boolean(true)),
                            ("PowerState".to_string(), Value::String("on".to_string())),
                        ])),
                    )],
                }),
            )],
        };

        while !(seen_matches.len() == 4
            && saw_register_agent
            && saw_request_default_agent
            && saw_get_managed_objects)
        {
            let req = read_frame(&mut peer_stream);
            assert_eq!(req.kind, MessageType::MethodCall);
            let reply = match (req.interface.as_deref(), req.member.as_deref()) {
                (Some("org.freedesktop.DBus"), Some("AddMatch")) => {
                    if let Some(Value::String(rule)) = req.body().first() {
                        if rule.contains("bluez") || rule.contains("org.bluez") {
                            seen_matches.insert(rule.clone());
                        }
                    }
                    Message::method_return(req.serial, req.sender)
                }
                (Some(crate::bluetooth::BLUEZ_AGENT_MANAGER_IFACE), Some("RegisterAgent")) => {
                    assert_eq!(
                        req.body().first(),
                        Some(&Value::ObjectPath(crate::bluetooth::BLUEZ_AGENT_PATH.to_string()))
                    );
                    saw_register_agent = true;
                    Message::method_return(req.serial, req.sender)
                }
                (
                    Some(crate::bluetooth::BLUEZ_AGENT_MANAGER_IFACE),
                    Some("RequestDefaultAgent"),
                ) => {
                    assert_eq!(
                        req.body().first(),
                        Some(&Value::ObjectPath(crate::bluetooth::BLUEZ_AGENT_PATH.to_string()))
                    );
                    saw_request_default_agent = true;
                    Message::method_return(req.serial, req.sender)
                }
                (Some("org.freedesktop.DBus.ObjectManager"), Some("GetManagedObjects")) => {
                    saw_get_managed_objects = true;
                    Message::method_return(req.serial, req.sender)
                        .arg(managed_objects_payload.clone())
                }
                _ => Message::error(
                    req.serial,
                    "org.freedesktop.DBus.Error.ServiceUnknown",
                    req.sender,
                ),
            };
            peer_stream.write_all(&reply.encode().unwrap()).unwrap();
        }
        assert!(seen_matches.contains(super::super::bluetooth_wire::MATCH_BLUEZ_INTERFACES_ADDED));
        assert!(seen_matches.contains(super::super::bluetooth_wire::MATCH_BLUEZ_INTERFACES_REMOVED));
        assert!(seen_matches.contains(super::super::bluetooth_wire::MATCH_BLUEZ_PROPS_CHANGED));
        assert!(seen_matches.contains(super::super::bluetooth_wire::MATCH_BLUEZ_NAME_OWNER));

        // Inbound Agent1.RequestConfirmation is handled by exported BluezAgentHandler and defers reply.
        let agent_call = Message::method_call(
            ":1.75",
            crate::bluetooth::BLUEZ_AGENT_PATH,
            super::super::bluetooth_wire::BLUEZ_AGENT_IFACE,
            "RequestConfirmation",
        )
        .with_serial(300)
        .with_sender(":1.10")
        .arg(Value::ObjectPath("/org/bluez/hci0/dev_AA_BB".to_string()))
        .arg(Value::Uint32(654321));
        peer_stream
            .write_all(&agent_call.encode().unwrap())
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let req_id = loop {
            let guard = snapshot_check.lock().unwrap();
            if guard.bluetooth.available {
                if let Some(prompt) = guard.bluetooth.pending_pairing.as_ref() {
                    break prompt.request_id;
                }
            }
            drop(guard);
            assert!(Instant::now() < deadline, "timed out waiting for BlueZ snapshot & prompt");
            thread::sleep(Duration::from_millis(5));
        };

        cmd_tx
            .send(SessionCommand::Bluetooth(BluetoothCommand::RespondPairing {
                request_id: req_id,
                accepted: true,
                pin: None,
            }))
            .unwrap();
        cmd_tx
            .send(SessionCommand::Bluetooth(BluetoothCommand::SetDiscoverable(true)))
            .unwrap();

        let mut saw_agent_reply = false;
        let mut saw_set_discoverable = false;
        while !(saw_agent_reply && saw_set_discoverable) {
            let msg = read_frame(&mut peer_stream);
            match msg.kind {
                MessageType::MethodReturn if msg.reply_serial == Some(300) => {
                    assert_eq!(msg.destination.as_deref(), Some(":1.10"));
                    saw_agent_reply = true;
                }
                MessageType::MethodCall
                    if msg.path.as_deref() == Some("/org/bluez/hci0")
                        && msg.interface.as_deref() == Some("org.freedesktop.DBus.Properties")
                        && msg.member.as_deref() == Some("Set") =>
                {
                    assert_eq!(
                        msg.body(),
                        &[
                            Value::String(crate::bluetooth::BLUEZ_ADAPTER_IFACE.to_string()),
                            Value::String("Discoverable".to_string()),
                            Value::Variant(Box::new(Value::Boolean(true))),
                        ]
                    );
                    saw_set_discoverable = true;
                    let reply = Message::method_return(msg.serial, msg.sender);
                    peer_stream.write_all(&reply.encode().unwrap()).unwrap();
                }
                MessageType::MethodCall => {
                    let reply = Message::error(
                        msg.serial,
                        "org.freedesktop.DBus.Error.ServiceUnknown",
                        msg.sender,
                    );
                    peer_stream.write_all(&reply.encode().unwrap()).unwrap();
                }
                _ => {}
            }
        }

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn settings_client_session_worker_skips_daemon_services_and_runs_permissions() {
        if IoUringState::<SessionState>::try_new().is_err() {
            return;
        }

        let (client_stream, mut peer_stream) = UnixStream::pair().unwrap();
        peer_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let hs = HandshakeResult {
            stream: client_stream,
            unique_name: ":1.80".to_string(),
            unix_fds_supported: true,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        };

        let (tx, rx) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let snapshot_check = Arc::clone(&snapshot);

        let handle = thread::spawn(move || {
            let conn =
                DbusConnection::from_handshake(SESSION_CONN_ID, hs, session_callbacks()).unwrap();
            let (cmd_tx, bridge_model) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
                .unwrap();
            tx.send(cmd_tx.clone()).unwrap();
            run_session_worker_with_conn(
                DbusMode::SettingsClient,
                snapshot,
                None,
                cmd_tx,
                bridge_model,
                Some(conn),
                None,
            );
        });
        let cmd_tx = rx.recv().unwrap();

        cmd_tx
            .send(SessionCommand::Permission(permissions::PermissionCommand::Refresh))
            .unwrap();

        let mut saw_add_match = false;
        let mut lookups = 0usize;
        let mut saw_list = false;
        while !(saw_add_match && lookups == 7 && saw_list) {
            let req = read_frame(&mut peer_stream);
            assert_eq!(req.kind, MessageType::MethodCall);
            let reply = match req.member.as_deref() {
                Some("AddMatch") => {
                    assert_eq!(
                        req.body(),
                        &[Value::String(
                            "type='signal',sender='org.freedesktop.impl.portal.PermissionStore',path='/org/freedesktop/impl/portal/PermissionStore',interface='org.freedesktop.impl.portal.PermissionStore',member='Changed'".to_string()
                        )]
                    );
                    saw_add_match = true;
                    Message::method_return(req.serial, req.sender)
                }
                Some("Lookup") => {
                    lookups += 1;
                    Message::error(req.serial, "org.freedesktop.portal.Error.NotFound", req.sender)
                }
                Some("List") => {
                    saw_list = true;
                    Message::method_return(req.serial, req.sender)
                        .arg(Value::string_array(vec!["tok-init".to_string()]))
                }
                other => panic!(
                    "SettingsClient must not emit daemon startup call on session bus: {other:?}"
                ),
            };
            peer_stream.write_all(&reply.encode().unwrap()).unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let guard = snapshot_check.lock().unwrap();
            if guard.permissions.initialized {
                assert!(guard.permissions.available);
                assert_eq!(guard.permissions.screencast_token_ids, vec!["tok-init"]);
                break;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "timed out waiting for permissions Refresh");
            thread::sleep(Duration::from_millis(5));
        }

        // Inbound Changed signal from unique sender updates snapshot.permissions.
        let sig = Message::signal(
            permissions::PERMISSION_STORE_PATH,
            permissions::PERMISSION_STORE_IFACE,
            "Changed",
        )
        .with_sender(":1.42")
        .arg("screencast")
        .arg("tok-new")
        .arg(false)
        .arg(Value::Variant(Box::new(Value::Boolean(false))))
        .arg(Value::Array { elem_sig: "{sas}".to_string(), items: Vec::new() });
        peer_stream.write_all(&sig.encode().unwrap()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let guard = snapshot_check.lock().unwrap();
            if guard
                .permissions
                .screencast_token_ids
                .iter()
                .any(|t| t == "tok-new")
            {
                break;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "timed out waiting for Changed signal");
            thread::sleep(Duration::from_millis(5));
        }

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn settings_client_session_worker_runs_fingerprint_and_shuts_down_cleanly() {
        if IoUringState::<SessionState>::try_new().is_err() {
            return;
        }

        let (client_stream, mut peer_stream) = UnixStream::pair().unwrap();
        peer_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let hs = HandshakeResult {
            stream: client_stream,
            unique_name: ":1.85".to_string(),
            unix_fds_supported: true,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        };

        let (tx, rx) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let snapshot_check = Arc::clone(&snapshot);

        let handle = thread::spawn(move || {
            let sys_conn =
                DbusConnection::from_handshake(SYSTEM_CONN_ID, hs, system_callbacks()).unwrap();
            let (cmd_tx, bridge_model) =
                command_bridge::<SessionState, SessionCommand>(Redispatcher::to::<
                    SessionWorkerModel,
                >(
                    SessionWorkerAction::Command
                ))
                .unwrap();
            tx.send(cmd_tx.clone()).unwrap();
            run_session_worker_with_conn(
                DbusMode::SettingsClient,
                snapshot,
                None,
                cmd_tx,
                bridge_model,
                None,
                Some(sys_conn),
            );
        });
        let cmd_tx = rx.recv().unwrap();

        cmd_tx
            .send(SessionCommand::Fingerprint(fprintd::FingerprintCommand::StartEnroll(
                "right-index-finger".to_string(),
            )))
            .unwrap();

        let dev_path = "/net/reactivated/Fprint/Device/0";
        let mut saw_enroll_start = false;
        while !saw_enroll_start {
            let req = read_frame(&mut peer_stream);
            assert_eq!(req.kind, MessageType::MethodCall);
            let reply = match (req.interface.as_deref(), req.member.as_deref()) {
                (Some("org.freedesktop.DBus"), Some("AddMatch")) => {
                    Message::method_return(req.serial, req.sender)
                }
                (Some(crate::fprintd::FPRINT_MANAGER_IFACE), Some("GetDefaultDevice")) => {
                    Message::method_return(req.serial, req.sender)
                        .arg(Value::ObjectPath(dev_path.to_string()))
                }
                (Some(crate::fprintd::FPRINT_DEVICE_IFACE), Some("Claim")) => {
                    Message::method_return(req.serial, req.sender)
                }
                (Some("org.freedesktop.DBus.Properties"), Some("Get"))
                    if req.path.as_deref() == Some(dev_path) =>
                {
                    match req.body().get(1) {
                        Some(Value::String(prop)) if prop == "num-enroll-stages" => {
                            Message::method_return(req.serial, req.sender)
                                .arg(Value::Variant(Box::new(Value::Int32(3))))
                        }
                        _ => Message::method_return(req.serial, req.sender)
                            .arg(Value::Variant(Box::new(Value::String("press".to_string())))),
                    }
                }
                (Some(crate::fprintd::FPRINT_DEVICE_IFACE), Some("EnrollStart")) => {
                    saw_enroll_start = true;
                    Message::method_return(req.serial, req.sender)
                }
                _ => Message::error(
                    req.serial,
                    "org.freedesktop.DBus.Error.ServiceUnknown",
                    req.sender,
                ),
            };
            peer_stream.write_all(&reply.encode().unwrap()).unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let guard = snapshot_check.lock().unwrap();
            if matches!(guard.fingerprint.enroll, fprintd::FingerprintEnrollPhase::Enrolling { .. })
            {
                break;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "timed out waiting for Enrolling phase");
            thread::sleep(Duration::from_millis(5));
        }

        // Emit EnrollStatus(enroll-completed, true) from a unique sender name.
        let sig = Message::signal(dev_path, crate::fprintd::FPRINT_DEVICE_IFACE, "EnrollStatus")
            .with_sender(":1.91")
            .arg("enroll-completed")
            .arg(true);
        peer_stream.write_all(&sig.encode().unwrap()).unwrap();

        let mut saw_enroll_stop = false;
        let mut saw_release = false;
        let mut saw_remove_match = false;
        let mut saw_list_fingers = false;
        while !(saw_enroll_stop && saw_release && saw_remove_match && saw_list_fingers) {
            let req = read_frame(&mut peer_stream);
            if req.kind != MessageType::MethodCall {
                continue;
            }
            let reply = match (req.interface.as_deref(), req.member.as_deref()) {
                (Some(crate::fprintd::FPRINT_DEVICE_IFACE), Some("EnrollStop")) => {
                    saw_enroll_stop = true;
                    Message::method_return(req.serial, req.sender)
                }
                (Some(crate::fprintd::FPRINT_DEVICE_IFACE), Some("Release")) => {
                    saw_release = true;
                    Message::method_return(req.serial, req.sender)
                }
                (Some("org.freedesktop.DBus"), Some("RemoveMatch")) => {
                    saw_remove_match = true;
                    Message::method_return(req.serial, req.sender)
                }
                (Some(crate::fprintd::FPRINT_DEVICE_IFACE), Some("ListEnrolledFingers")) => {
                    saw_list_fingers = true;
                    Message::method_return(req.serial, req.sender)
                        .arg(Value::string_array(vec!["right-index-finger".to_string()]))
                }
                _ => Message::error(
                    req.serial,
                    "org.freedesktop.DBus.Error.ServiceUnknown",
                    req.sender,
                ),
            };
            peer_stream.write_all(&reply.encode().unwrap()).unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let guard = snapshot_check.lock().unwrap();
            if matches!(
                guard.fingerprint.enroll,
                fprintd::FingerprintEnrollPhase::Completed { ref finger }
                    if finger == "right-index-finger"
            ) && guard.fingerprint.enrolled_fingers == ["right-index-finger"]
            {
                break;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "timed out waiting for Completed phase");
            thread::sleep(Duration::from_millis(5));
        }

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }
}
