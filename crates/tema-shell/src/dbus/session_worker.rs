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
        server::ObjectServer,
        DbusError, ReceivedMessage,
    },
    tema_runner::{
        io_uring::model::IoUringState, DefaultShutdown, Dispatcher, Model, ModelAction,
        ModelFailure, Redispatcher, Runner, RunnerState, ShutdownReason,
    },
};

use {
    super::{mpris, notifications, tray, DbusSnapshot},
    crate::{mpris::MediaCommand, notifications::NotificationCommand, tray::TrayCommand},
};

pub(super) const SESSION_CONN_ID: DbusConnectionId<SessionState> = DbusConnectionId::new(1);
pub(super) const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const NAME_OWNER_CHANGED_MATCH: &str =
    "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'";

pub(super) struct SessionState {
    pub(super) snapshot: Arc<Mutex<DbusSnapshot>>,
    pub(super) wakeup_write_fd: Option<Arc<OwnedFd>>,
}

impl RunnerState for SessionState {
    type Shutdown = DefaultShutdown;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SessionCommand {
    Notifications(NotificationCommand),
    Media(MediaCommand),
    Tray(TrayCommand),
    Shutdown,
}

#[derive(Debug)]
pub(super) enum SessionWorkerAction {
    Start,
    Command(SessionCommand),
    InboundMethodCall(ReceivedMessage),
    InboundSignal(ReceivedMessage),
    Disconnected(DbusError),
    RequestNameReply { name: &'static str, result: CallResult },
    Mpris(mpris::MprisAction),
    Tray(tray::TrayAction),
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
    server: ObjectServer<SessionState>,
    mpris: mpris::MprisManager,
    tray: tray::TrayManager,
    conn_id: DbusConnectionId<SessionState>,
    connected: bool,
    stopped: bool,
}

impl SessionWorkerModel {
    fn new(conn_id: DbusConnectionId<SessionState>, connected: bool) -> Self {
        Self {
            server: ObjectServer::new(conn_id),
            mpris: mpris::MprisManager::default(),
            tray: tray::TrayManager::default(),
            conn_id,
            connected,
            stopped: false,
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
                if self.connected {
                    notifications::setup_notifications(&mut self.server, self.conn_id, dispatcher);
                    dispatcher.dispatch_to(
                        self.conn_id,
                        DbusAction::Call {
                            msg: bus::add_match(NAME_OWNER_CHANGED_MATCH),
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<SessionWorkerModel>(|result| {
                                SessionWorkerAction::Mpris(mpris::MprisAction::MatchRuleReply(
                                    result,
                                ))
                            }),
                        },
                    );
                    self.mpris.start(self.conn_id, dispatcher);
                    self.tray.setup(&mut self.server, self.conn_id, dispatcher);
                }
            }
            SessionWorkerAction::Command(SessionCommand::Shutdown) => {
                self.stopped = true;
                if self.connected {
                    dispatcher.dispatch_to(self.conn_id, DbusAction::Stop);
                }
                dispatcher.dispatch(CommandBridgeAction::<SessionCommand>::Stop);
                dispatcher.request_shutdown(ShutdownReason::Quit);
            }
            SessionWorkerAction::Command(SessionCommand::Notifications(cmd)) => {
                let emitter = self.connected.then(|| self.server.signal_emitter());
                notifications::handle_notification_command(state, emitter, dispatcher, cmd);
            }
            SessionWorkerAction::Command(SessionCommand::Media(cmd)) => {
                if !self.stopped && self.connected {
                    self.mpris
                        .handle_command(state, self.conn_id, dispatcher, cmd);
                }
            }
            SessionWorkerAction::Command(SessionCommand::Tray(cmd)) => {
                if !self.stopped {
                    self.tray.handle_command(
                        state,
                        self.connected.then_some(self.conn_id),
                        dispatcher,
                        cmd,
                    );
                }
            }
            SessionWorkerAction::InboundMethodCall(received) => {
                if !self.stopped && self.connected {
                    self.server
                        .dispatch_method_call(state, received, dispatcher);
                }
            }
            SessionWorkerAction::InboundSignal(received) => {
                if !self.stopped && self.connected {
                    if let Some(noc) = bus::decode_name_owner_changed(&received.msg) {
                        self.mpris
                            .handle_name_owner_changed(self.conn_id, dispatcher, &noc);
                        let emitter = self.server.signal_emitter();
                        self.tray
                            .handle_name_owner_changed(state, emitter, dispatcher, &noc);
                    } else if received.msg.interface() == Some("org.freedesktop.DBus.Properties")
                        && received.msg.member() == Some("PropertiesChanged")
                    {
                        self.mpris.handle_properties_changed(
                            state,
                            self.conn_id,
                            dispatcher,
                            &received.msg,
                        );
                    } else if received.msg.interface() == Some(tray::SNI_IFACE) {
                        self.tray
                            .handle_sni_signal(state, self.conn_id, dispatcher, &received.msg);
                    } else if received.msg.interface() == Some(tray::DBUSMENU_IFACE) {
                        self.tray.handle_dbusmenu_signal(
                            state,
                            self.conn_id,
                            dispatcher,
                            &received.msg,
                        );
                    }
                }
            }
            SessionWorkerAction::Mpris(action) => {
                if !self.stopped && self.connected {
                    self.mpris
                        .handle_action(state, self.conn_id, dispatcher, action);
                }
            }
            SessionWorkerAction::Tray(action) => {
                if !self.stopped && self.connected {
                    let emitter = self.server.signal_emitter();
                    self.tray
                        .handle_action(state, self.conn_id, emitter, dispatcher, action);
                }
            }
            SessionWorkerAction::Disconnected(err) => {
                log::warn!("session D-Bus disconnected: {err}");
                self.connected = false;
            }
            SessionWorkerAction::RequestNameReply { name, result } => match result {
                Ok(reply) => match bus::decode_u32_reply(&reply.msg) {
                    Ok(code)
                        if code == bus::REQUEST_NAME_REPLY_PRIMARY_OWNER
                            || code == bus::REQUEST_NAME_REPLY_ALREADY_OWNER => {}
                    Ok(code) => {
                        log::warn!(
                            "D-Bus RequestName({name}) returned unexpected reply code {code}"
                        );
                    }
                    Err(err) => {
                        log::warn!("D-Bus RequestName({name}) reply decode failed: {err}");
                    }
                },
                Err(err) => {
                    log::warn!("D-Bus RequestName({name}) failed: {err}");
                }
            },
            SessionWorkerAction::Stop => {
                self.stopped = true;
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

pub(super) fn start_session_worker(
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
            if ready_tx.send(Some(cmd_tx)).is_err() {
                return;
            }
            run_session_worker(snapshot, wakeup_write_fd, bridge_model);
        })
        .ok()?;

    let Some(cmd_tx) = ready_rx.recv().ok().flatten() else {
        let _ = thread.join();
        return None;
    };

    Some(SessionWorkerHandle { cmd_tx, thread: Some(thread) })
}

fn run_session_worker(
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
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
    run_session_worker_with_conn(snapshot, wakeup_write_fd, bridge_model, conn);
}

fn run_session_worker_with_conn(
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    bridge_model: CommandBridgeModel<SessionState, SessionCommand>,
    conn: Option<DbusConnection<SessionState>>,
) {
    let ring = match IoUringState::<SessionState>::try_new() {
        Ok(ring) => ring,
        Err(err) => {
            log::warn!("failed to initialize io_uring for tema-session-dbus worker: {err}");
            return;
        }
    };

    let connected = conn.is_some();
    let mut runner = Runner::with_state(SessionState { snapshot, wakeup_write_fd });
    runner.add_model(Box::new(ring));
    runner.add_model(Box::new(SessionWorkerModel::new(SESSION_CONN_ID, connected)));
    runner.add_model(Box::new(bridge_model));
    if let Some(c) = conn {
        runner.add_instance(SESSION_CONN_ID, c);
    }

    let mut dispatcher = Dispatcher::default();
    dispatcher.dispatch(SessionWorkerAction::Start);
    dispatcher.dispatch(CommandBridgeAction::<SessionCommand>::Start);
    if connected {
        dispatcher.dispatch_to(SESSION_CONN_ID, DbusAction::Start);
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
            tx.send(cmd_tx).unwrap();
            run_session_worker_with_conn(snapshot, None, bridge_model, Some(conn));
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
            tx.send(cmd_tx).unwrap();
            run_session_worker_with_conn(snapshot, None, bridge_model, None);
        });
        let cmd_tx = rx.recv().unwrap();

        let shutdown_start = Instant::now();
        cmd_tx.send(SessionCommand::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(shutdown_start.elapsed() < Duration::from_secs(1));
    }
}
